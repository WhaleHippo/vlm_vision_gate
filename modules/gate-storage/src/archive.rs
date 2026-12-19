use crate::{
    delivery::{Delivery, Pair},
    photo::{ImageInfo, Photo},
};
use gate_ipc::{MAX_STORE_PACKET, monotonic_ns};
use rustix::{
    fs::{self, AtFlags, Dir, Mode, OFlags, RenameFlags, ResolveFlags},
    io::Errno,
};
use serde::{Deserialize, Serialize};
use std::{
    env,
    fs::File,
    io::{self, Read, Write},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

const IMAGE: &str = "image.webp";
const RESULT: &str = "result.json";
const WRITING: &str = ".gate-writing-";
const DELETING: &str = ".gate-deleting-";

#[derive(Deserialize, Serialize)]
pub struct Decision {
    source_id: String,
    session_id: String,
    request_id: String,
    frame_id: u64,
    audit_id: String,
    revision: u64,
    status: String,
    verdict: String,
    reason: String,
}

impl Decision {
    pub fn valid(&self) -> bool {
        id(&self.source_id)
            && id(&self.session_id)
            && id(&self.request_id)
            && !self.audit_id.trim().is_empty()
            && self.status == "ok"
            && matches!(self.verdict.as_str(), "pass" | "fail" | "unknown")
            && !self.reason.trim().is_empty()
    }
}

fn id(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[derive(Deserialize, Serialize)]
struct Record {
    #[serde(flatten)]
    decision: Decision,
    saved_at: String,
    image: ImageInfo,
}

pub struct Archive {
    root: PathBuf,
    require_mount: bool,
    // There is exactly one writer. Recovery must never touch its work in progress.
    writing: AtomicU64,
}

fn mount_id(dir: &File) -> io::Result<u64> {
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", dir.as_raw_fd()))?;
    info.lines()
        .find_map(|s| s.strip_prefix("mnt_id:")?.trim().parse().ok())
        .ok_or(io::ErrorKind::InvalidData.into())
}

fn open(dir: &File, name: &str, flags: OFlags) -> io::Result<File> {
    let mode = if flags.contains(OFlags::CREATE) {
        Mode::RUSR | Mode::WUSR
    } else {
        Mode::empty()
    };
    Ok(fs::openat2(
        dir,
        name,
        flags | OFlags::CLOEXEC,
        mode,
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?
    .into())
}

fn subdir(dir: &File, name: &str) -> io::Result<File> {
    match fs::mkdirat(dir, name, Mode::RWXU) {
        Ok(()) | Err(Errno::EXIST) => (),
        Err(e) => return Err(e.into()),
    }
    open(dir, name, OFlags::DIRECTORY)
}

fn write_file(dir: &File, name: &str, bytes: &[u8]) -> io::Result<()> {
    let mut file = open(dir, name, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn rename(dir: &File, old: &str, new: &str) -> io::Result<()> {
    Ok(fs::renameat_with(
        dir,
        old,
        dir,
        new,
        RenameFlags::NOREPLACE,
    )?)
}

fn remove_pending(parent: &File, name: &str, dir: &File) -> io::Result<()> {
    for file in [IMAGE, RESULT] {
        match fs::unlinkat(dir, file, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => (),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(fs::unlinkat(parent, name, AtFlags::REMOVEDIR)?)
}

fn storage_error(e: io::Error) -> &'static str {
    match e.kind() {
        io::ErrorKind::StorageFull => "storage_full",
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => "permission_denied",
        io::ErrorKind::AlreadyExists => "record_exists",
        _ => "write_failed",
    }
}

// A staged directory is only made visible when both files are complete.
fn write_pair(stage: &File, decision: Decision, photo: Photo) -> Result<Pair, &'static str> {
    write_file(stage, IMAGE, &photo.webp).map_err(storage_error)?;
    let saved_at = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .map_err(|_| "time_failed")?;
    let record = Record {
        decision,
        saved_at,
        image: photo.info,
    };
    let json = serde_json::to_vec(&record).map_err(|_| "json_failed")?;
    write_file(stage, RESULT, &json).map_err(storage_error)?;
    stage.sync_all().map_err(storage_error)?;
    Ok(Pair::new(json, photo.webp))
}

impl Archive {
    pub fn from_env() -> Self {
        let test = env::var_os("GATE_TEST_STORAGE_DIR");
        let require_mount = test.is_none();
        let root = test
            .or_else(|| env::var_os("AUDIT_STORAGE_DIR"))
            .unwrap_or_else(|| "/var/lib/vision-gate/audit".into());
        Self {
            root: root.into(),
            require_mount,
            writing: AtomicU64::new(0),
        }
    }

    // Pin the actual mount for all later operations, including rename and deletion.
    // The mount ID works for bind mounts that share a device with their parent.
    pub fn root(&self) -> io::Result<File> {
        if !self.root.is_absolute() || self.root == Path::new("/") {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let flags = OFlags::DIRECTORY | OFlags::CLOEXEC;
        let dir = File::from(fs::openat2(
            fs::CWD,
            &self.root,
            flags,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )?);
        if self.require_mount {
            let parent = File::from(fs::openat(&dir, "..", flags | OFlags::PATH, Mode::empty())?);
            if mount_id(&dir)? == mount_id(&parent)? {
                return Err(io::ErrorKind::NotFound.into());
            }
        }
        Ok(dir)
    }

    pub fn save(
        &self,
        root: &File,
        decision: Decision,
        photo: Photo,
        delivery: &Delivery,
    ) -> Result<(), &'static str> {
        let source = subdir(root, &decision.source_id).map_err(storage_error)?;
        let session = subdir(&source, &decision.session_id).map_err(storage_error)?;
        let number = monotonic_ns();
        let name = format!("{WRITING}{number}");
        self.writing.store(number, Ordering::SeqCst);
        let result = (|| {
            fs::mkdirat(&session, &name, Mode::RWXU).map_err(|e| storage_error(e.into()))?;
            let stage = open(&session, &name, OFlags::DIRECTORY).map_err(storage_error)?;
            let request = decision.request_id.clone();
            let result = write_pair(&stage, decision, photo).and_then(|pair| {
                delivery
                    .commit(pair, || rename(&session, &name, &request))
                    .map_err(storage_error)
            });
            if result.is_err() {
                let _ = remove_pending(&session, &name, &stage);
            } else if let Err(e) = session.sync_all() {
                // Already published. Never repeat a committed request.
                eprintln!("gate-storage directory_sync_failed kind={:?}", e.kind());
            }
            result
        })();
        self.writing.store(0, Ordering::SeqCst);
        result
    }

    pub fn sweep(
        &self,
        root: &File,
        retention: Option<Duration>,
        now: OffsetDateTime,
    ) -> io::Result<()> {
        directories(root, |source_id, source| {
            directories(source, |session_id, session| {
                for entry in Dir::read_from(session)? {
                    let entry = entry?;
                    let Ok(name) = entry.file_name().to_str() else {
                        continue;
                    };
                    let staged = name
                        .strip_prefix(WRITING)
                        .and_then(|n| n.parse::<u64>().ok());
                    let deleting = name.strip_prefix(DELETING).is_some_and(id);
                    if staged.is_none() && !deleting && !id(name) {
                        continue;
                    }
                    // Check before opening. An FD opened before rename would still
                    // address the final directory once the writer cleared its marker.
                    if let Some(n) = staged
                        && self.writing.load(Ordering::SeqCst) == n
                    {
                        continue;
                    }
                    let Ok(dir) = open(session, name, OFlags::DIRECTORY) else {
                        continue;
                    };
                    let pending = staged.is_some() || deleting;
                    if !pending && !expired(&dir, (source_id, session_id, name), retention, now) {
                        continue;
                    }
                    if let Err(e) = cleanup(session, name, &dir, pending) {
                        eprintln!("gate-storage cleanup_failed kind={:?}", e.kind());
                    }
                }
                Ok(())
            })
        })
    }
}

fn directories(
    parent: &File,
    mut visit: impl FnMut(&str, &File) -> io::Result<()>,
) -> io::Result<()> {
    for entry in Dir::read_from(parent)? {
        let entry = entry?;
        if let Ok(name) = entry.file_name().to_str()
            && id(name)
            && let Ok(dir) = open(parent, name, OFlags::DIRECTORY)
        {
            visit(name, &dir)?;
        }
    }
    Ok(())
}

fn expired(
    dir: &File,
    key: (&str, &str, &str),
    retention: Option<Duration>,
    now: OffsetDateTime,
) -> bool {
    let Some(retention) = retention else {
        return false;
    };
    let Some(record) = read_record(dir) else {
        return false;
    };
    let d = &record.decision;
    let path = (
        d.source_id.as_str(),
        d.session_id.as_str(),
        d.request_id.as_str(),
    );
    d.valid()
        && key == path
        && OffsetDateTime::parse(&record.saved_at, &Rfc3339)
            .is_ok_and(|saved| now - saved >= retention)
}

fn read_record(dir: &File) -> Option<Record> {
    let file = open(dir, RESULT, OFlags::RDONLY | OFlags::NONBLOCK).ok()?;
    let info = file.metadata().ok()?;
    // Include saved_at and image metadata appended to a full store request.
    let limit = (MAX_STORE_PACKET + 1024) as u64;
    if !info.is_file() || info.len() > limit {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn cleanup(session: &File, name: &str, dir: &File, pending: bool) -> io::Result<()> {
    if !only_pair_files(dir, !pending)? {
        return Ok(());
    }
    if pending {
        return remove_pending(session, name, dir);
    }
    let marker = format!("{DELETING}{name}");
    rename(session, name, &marker)?;
    remove_pending(session, &marker, dir)
}

fn only_pair_files(dir: &File, complete: bool) -> io::Result<bool> {
    let mut files = 0;
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        match entry.file_name().to_str() {
            Ok("." | "..") => (),
            Ok(name @ (RESULT | IMAGE)) => {
                let file = open(dir, name, OFlags::PATH)?;
                let info = file.metadata()?;
                if !info.is_file() || (complete && info.len() == 0) {
                    return Ok(false);
                }
                files += 1;
            }
            _ => return Ok(false),
        }
    }
    Ok(!complete || files == 2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn exact_expiration_and_interrupted_operations() {
        let root = env::temp_dir().join(format!(
            "vg-retention-{}-{}",
            std::process::id(),
            monotonic_ns()
        ));
        let session = root.join("front/s7");
        fs::create_dir_all(&session).unwrap();
        let archive = Archive {
            root: root.clone(),
            require_mount: false,
            writing: AtomicU64::new(7),
        };
        let dir = archive.root().unwrap();
        let saved = OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let week = Duration::hours(168);
        let pair = |name: &str, days: i64| {
            let path = session.join(name);
            fs::create_dir(&path).unwrap();
            let row = serde_json::json!({
                "source_id": "front", "session_id":"s7", "request_id":name, "frame_id":1,
                "audit_id":"audit", "revision":1, "status":"ok", "verdict":"fail", "reason":"open",
                "saved_at": (saved + Duration::days(days)).format(&Rfc3339).unwrap(),
                "image":{"width":2,"height":2,"face_status":"no_face"}
            });
            fs::write(path.join(IMAGE), b"image").unwrap();
            fs::write(path.join(RESULT), row.to_string()).unwrap();
            path
        };
        let seven = pair("seven", 0);
        let four = pair("four", 3);
        let two = pair("two", 5);
        let unrelated = pair("unrelated", 0);
        fs::write(unrelated.join("note"), "keep").unwrap();
        fs::write(session.join("note"), "keep").unwrap();
        for name in [".gate-writing-7", ".gate-writing-8", ".gate-deleting-old"] {
            let pending = session.join(name);
            fs::create_dir(&pending).unwrap();
            fs::write(pending.join(IMAGE), b"incomplete").unwrap();
        }
        archive.sweep(&dir, None, saved + week).unwrap();
        assert!(seven.join(IMAGE).exists());
        assert!(session.join(".gate-writing-7/image.webp").exists());
        assert!(!session.join(".gate-writing-8").exists());
        assert!(!session.join(".gate-deleting-old").exists());
        archive
            .sweep(&dir, Some(week), saved + week - Duration::NANOSECOND)
            .unwrap();
        assert!(seven.join(RESULT).exists());
        archive.sweep(&dir, Some(week), saved + week).unwrap();
        assert!(!seven.exists());
        assert!(four.join(IMAGE).exists());
        archive
            .sweep(&dir, Some(Duration::days(3)), saved + week)
            .unwrap();
        assert!(!four.exists());
        assert!(two.join(IMAGE).exists());
        archive
            .sweep(&dir, Some(week), saved + week + Duration::days(2))
            .unwrap();
        assert!(two.join(RESULT).exists());
        assert!(unrelated.join("note").exists());
        assert!(session.join("note").exists());
        fs::remove_dir_all(&root).unwrap();
    }
}
