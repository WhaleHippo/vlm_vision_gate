use crate::{
    delivery::{Delivery, Pair},
    photo::Photo,
    record::{Frame, Record},
};
use gate_ipc::MAX_RESULTS_BYTES;
use rustix::{
    fs::{self, AtFlags, Dir, Mode, OFlags, RenameFlags, ResolveFlags},
    io::Errno,
};
use serde::{Deserialize, Serialize};
use std::{
    env,
    fs::{File, Metadata},
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

const OWNER: &str = ".gate-owner-v1";
const IMAGE: &str = "image.webp";
const RESULT: &str = "result.json";
const WRITING: &str = ".gate-writing-";
const DELETING: &str = ".gate-deleting-";

pub struct Archive {
    root: PathBuf,
    require_mount: bool,
    // Serialize changes to the same namespace, not the whole retention scan.
    mutation: Mutex<()>,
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
        Ok(()) => dir.sync_all()?,
        Err(Errno::EXIST) => (),
        Err(e) => return Err(e.into()),
    }
    open(dir, name, OFlags::DIRECTORY)
}

fn write_file(mut file: &File, bytes: &[u8]) -> io::Result<()> {
    file.write_all(bytes)?;
    file.sync_all()
}

// Hard links change ctime, so bind the write to the inode and to its birth
// time when available. All of these paths are confined to the same mount.
#[derive(Clone, Copy, Serialize, Deserialize, PartialEq)]
struct Identity {
    inode: u64,
    created: Option<SystemTime>,
}

impl Identity {
    fn new(info: &Metadata) -> Self {
        Self {
            inode: info.ino(),
            created: info.created().ok(),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Owner {
    marker: String,
    parent: u64,
    stage: u64,
    owner: Identity,
    image: Identity,
    result: Identity,
}

impl Owner {
    fn verify(&self, parent: &File, marker: &str, stage: &File) -> io::Result<()> {
        let invalid = io::ErrorKind::InvalidData;
        if self.marker != marker
            || self.parent != parent.metadata()?.ino()
            || self.stage != stage.metadata()?.ino()
            || self.stage != open(parent, marker, OFlags::DIRECTORY)?.metadata()?.ino()
        {
            return Err(invalid.into());
        }
        // Check every entry before unlinking anything, including the final
        // WebP. A previous cleanup may already have removed one staged link.
        for entry in Dir::read_from(stage)? {
            let entry = entry?;
            let name = entry.file_name().to_str().map_err(|_| invalid)?;
            let expected = match name {
                "." | ".." => continue,
                OWNER => &self.owner,
                IMAGE => &self.image,
                RESULT => &self.result,
                _ => return Err(invalid.into()),
            };
            if regular(stage, name)?.is_none_or(|info| Identity::new(&info) != *expected) {
                return Err(invalid.into());
            }
        }
        Ok(())
    }
}

fn remove_pending(parent: &File, name: &str, dir: &File) -> io::Result<()> {
    for file in [IMAGE, RESULT, OWNER] {
        match fs::unlinkat(dir, file, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => (),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(fs::unlinkat(parent, name, AtFlags::REMOVEDIR)?)
}

fn mark_published(file: &File, published: OffsetDateTime) -> io::Result<()> {
    file.set_modified(published.into())?;
    file.sync_all()
}

fn storage_error(e: io::Error) -> &'static str {
    match e.kind() {
        io::ErrorKind::StorageFull => "storage_full",
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => "permission_denied",
        io::ErrorKind::AlreadyExists => "record_exists",
        _ => "write_failed",
    }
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
            mutation: Mutex::new(()),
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
        frame: Frame,
        photo: Photo,
        delivery: &Delivery,
    ) -> Result<(), &'static str> {
        self.save_with_clock(root, frame, photo, delivery, OffsetDateTime::now_utc)
    }

    fn save_with_clock(
        &self,
        root: &File,
        frame: Frame,
        photo: Photo,
        delivery: &Delivery,
        clock: impl Fn() -> OffsetDateTime,
    ) -> Result<(), &'static str> {
        let (date, base) = frame.path().ok_or("time_failed")?;
        let _lock = self.mutation.lock().unwrap();
        let dir = subdir(root, &date).map_err(storage_error)?;
        let stem = available(&dir, &base).map_err(storage_error)?;
        let marker = format!("{WRITING}{stem}");
        let (stage, image, record, owner) = create_stage(&dir, &marker).map_err(storage_error)?;

        let result = (|| {
            write_file(&image, &photo.webp).map_err(storage_error)?;
            link(&stage, IMAGE, &dir, &format!("{stem}.webp")).map_err(storage_error)?;
            dir.sync_all().map_err(storage_error)?;
            // Timestamp only after the photo is durable. The JSON's mtime
            // below also covers a stall between serialization and publication.
            let json = frame.encode(photo.info, clock())?;
            write_file(&record, &json).map_err(storage_error)?;
            delivery
                .commit(Pair::new(json, photo.webp), || {
                    link(&stage, RESULT, &dir, &format!("{stem}.json"))
                })
                .map_err(storage_error)
        })();

        // Once published, the pair is complete even if syncing the directory
        // fails. Leave the marker for recovery in that case.
        let cleanup = (|| {
            if result.is_ok() {
                mark_published(&record, clock())?;
                dir.sync_all()?;
            }
            owner.verify(&dir, &marker, &stage)?;
            if result.is_err() {
                rollback_photo(&dir, &stage, &stem)?;
            }
            remove_pending(&dir, &marker, &stage)
        })();
        if let Err(e) = cleanup {
            eprintln!("gate-storage cleanup_failed kind={:?}", e.kind());
        }
        result
    }

    pub fn sweep(
        &self,
        root: &File,
        retention: Option<Duration>,
        now: OffsetDateTime,
    ) -> io::Result<()> {
        for entry in Dir::read_from(root)? {
            let entry = entry?;
            let Ok(day) = entry.file_name().to_str() else {
                continue;
            };
            if day.len() != 10
                || OffsetDateTime::parse(&format!("{day}T00:00:00Z"), &Rfc3339).is_err()
            {
                continue;
            }
            let Ok(dir) = open(root, day, OFlags::DIRECTORY) else {
                continue;
            };
            let mut cleaned = false;
            for file in Dir::read_from(&dir)? {
                let file = file?;
                let Ok(name) = file.file_name().to_str() else {
                    continue;
                };
                let result = if let Some(stem) =
                    name.strip_prefix(WRITING).filter(|s| valid_stem(s))
                {
                    let _lock = self.mutation.lock().unwrap();
                    match recover_write(&dir, name, stem) {
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            eprintln!("gate-storage recovery_skipped reason=write_active");
                            continue;
                        }
                        Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                            eprintln!("gate-storage recovery_skipped reason=unverified_ownership");
                            continue;
                        }
                        result => result,
                    }
                } else if let Some((photo_id, stem)) = name
                    .strip_prefix(DELETING)
                    .and_then(|v| v.split_once('_'))
                    .filter(|(id, s)| valid_file_id(id) && valid_stem(s))
                {
                    let Some((record, _)) = read_record(&dir, name) else {
                        continue;
                    };
                    if !record.matches(day, stem) {
                        continue;
                    }
                    let _lock = self.mutation.lock().unwrap();
                    finish_delete(&dir, name, stem, photo_id)
                } else if let (Some(stem), Some(period)) = (name.strip_suffix(".json"), retention) {
                    if !valid_stem(stem) {
                        continue;
                    }
                    let Some((record, identity)) = read_record(&dir, name) else {
                        continue;
                    };
                    if !record.matches(day, stem)
                        || !OffsetDateTime::parse(&record.saved_at, &Rfc3339)
                            .is_ok_and(|t| now - t >= period)
                        || !identity
                            .modified()
                            .is_ok_and(|t| now - OffsetDateTime::from(t) >= period)
                    {
                        continue;
                    }
                    let _lock = self.mutation.lock().unwrap();
                    expire(&dir, stem, &identity)
                } else {
                    continue;
                };
                match result {
                    Ok(()) => cleaned = true,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    Err(e) => eprintln!("gate-storage cleanup_failed kind={:?}", e.kind()),
                }
            }
            if cleaned {
                let _lock = self.mutation.lock().unwrap();
                // rmdir succeeds only if no other record or unrelated entry remains.
                match fs::unlinkat(root, day, AtFlags::REMOVEDIR) {
                    Ok(()) | Err(Errno::NOTEMPTY | Errno::NOENT) => (),
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(())
    }
}

fn link(from: &File, old: &str, to: &File, new: &str) -> io::Result<()> {
    Ok(fs::linkat(from, old, to, new, AtFlags::empty())?)
}

fn create_stage(dir: &File, marker: &str) -> io::Result<(File, File, File, Owner)> {
    fs::mkdirat(dir, marker, Mode::RWXU)?;
    let stage = open(dir, marker, OFlags::DIRECTORY)?;
    stage.try_lock()?;
    let mut created = Vec::new();
    let mut reserve = |name| -> io::Result<_> {
        let file = open(&stage, name, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL)?;
        let id = Identity::new(&file.metadata()?);
        created.push((name, id));
        Ok((file, id))
    };
    let setup = (|| {
        let (photo, image) = reserve(IMAGE)?;
        let (record, result) = reserve(RESULT)?;
        let (manifest, owner) = reserve(OWNER)?;
        let proof = Owner {
            marker: marker.to_owned(),
            parent: dir.metadata()?.ino(),
            stage: stage.metadata()?.ino(),
            owner,
            image,
            result,
        };
        write_file(&manifest, &serde_json::to_vec(&proof)?)?;
        stage.sync_all()?;
        dir.sync_all()?;
        Ok((photo, record, proof))
    })();
    match setup {
        Ok((photo, record, proof)) => Ok((stage, photo, record, proof)),
        Err(error) => {
            // A partial manifest cannot authorize cleanup. Use the identities
            // captured when this attempt exclusively created each file.
            for (name, id) in created {
                if regular(&stage, name)?.is_some_and(|info| Identity::new(&info) == id) {
                    fs::unlinkat(&stage, name, AtFlags::empty())?;
                }
            }
            fs::unlinkat(dir, marker, AtFlags::REMOVEDIR)?;
            Err(error)
        }
    }
}

fn available(dir: &File, base: &str) -> io::Result<String> {
    for index in 0u64.. {
        let stem = if index == 0 {
            base.to_owned()
        } else {
            format!("{base}~{index}")
        };
        let mut free = true;
        for name in [
            format!("{stem}.json"),
            format!("{stem}.webp"),
            format!("{WRITING}{stem}"),
        ] {
            match fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
                Err(Errno::NOENT) => (),
                Ok(_) => {
                    free = false;
                    break;
                }
                Err(e) => return Err(e.into()),
            }
        }
        if free {
            return Ok(stem);
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

// Only interpret transaction markers and records in the generated namespace.
fn valid_stem(stem: &str) -> bool {
    let base = match stem.split_once('~') {
        Some((base, suffix))
            if suffix
                .parse::<u64>()
                .is_ok_and(|n| n > 0 && n.to_string() == suffix) =>
        {
            base
        }
        Some(_) => return false,
        None => stem,
    };
    let Some((clock, key)) = base.split_once('_') else {
        return false;
    };
    let Some((source, frame)) = key.rsplit_once('_') else {
        return false;
    };
    clock.len() == 12
        && clock.bytes().enumerate().all(|(i, b)| match i {
            2 | 5 => b == b'-',
            8 => b == b'.',
            _ => b.is_ascii_digit(),
        })
        && (1..=64).contains(&source.len())
        && source
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && frame.parse::<u64>().is_ok_and(|n| n.to_string() == frame)
}

fn read_record(dir: &File, name: &str) -> Option<(Record, Metadata)> {
    let file = open(dir, name, OFlags::RDONLY | OFlags::NONBLOCK).ok()?;
    let info = file.metadata().ok()?;
    if !info.is_file() || info.len() > MAX_RESULTS_BYTES as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_RESULTS_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 != info.len() {
        return None;
    }
    Some((serde_json::from_slice(&bytes).ok()?, info))
}

fn regular(dir: &File, name: &str) -> io::Result<Option<Metadata>> {
    match open(dir, name, OFlags::PATH) {
        Ok(file) => {
            let info = file.metadata()?;
            if !info.is_file() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(Some(info))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn linked(dir: &File, name: &str, stage: &File, tmp: &str) -> io::Result<bool> {
    let Some(a) = regular(stage, tmp)? else {
        return Ok(false);
    };
    let Some(b) = regular(dir, name)? else {
        return Ok(false);
    };
    Ok(a.dev() == b.dev() && a.ino() == b.ino())
}

fn rollback_photo(dir: &File, stage: &File, stem: &str) -> io::Result<()> {
    let webp = format!("{stem}.webp");
    if linked(dir, &webp, stage, IMAGE)? {
        fs::unlinkat(dir, webp, AtFlags::empty())?;
    }
    Ok(())
}

// Reuse the expired JSON as the delete marker. Reclaiming space does not
// require allocating a staging directory or a new inode on a full disk.
fn file_id(info: &Metadata) -> String {
    format!("{}.{}.{}", info.ino(), info.ctime(), info.ctime_nsec())
}

fn valid_file_id(value: &str) -> bool {
    let mut parts = value.split('.');
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(ino), Some(sec), Some(ns), None)
            if ino.parse::<u64>().is_ok()
                && sec.parse::<i64>().is_ok()
                && ns.parse::<u32>().is_ok_and(|n| n < 1_000_000_000)
    )
}

fn expire(dir: &File, stem: &str, identity: &Metadata) -> io::Result<()> {
    let json = format!("{stem}.json");
    let Some(photo) = regular(dir, &format!("{stem}.webp"))? else {
        return Ok(());
    };
    // A writer or recovery may still be recording the completion time.
    if !matches!(
        fs::statat(dir, format!("{WRITING}{stem}"), AtFlags::SYMLINK_NOFOLLOW),
        Err(Errno::NOENT)
    ) || photo.len() == 0
        || regular(dir, &json)?.is_none_or(|info| file_id(&info) != file_id(identity))
    {
        return Ok(());
    }
    let photo_id = file_id(&photo);
    let marker = format!("{DELETING}{photo_id}_{stem}");
    fs::renameat_with(dir, json, dir, marker.as_str(), RenameFlags::NOREPLACE)?;
    dir.sync_all()?;
    finish_delete(dir, &marker, stem, &photo_id)
}

fn finish_delete(dir: &File, marker: &str, stem: &str, photo_id: &str) -> io::Result<()> {
    let webp = format!("{stem}.webp");
    if let Some(photo) = regular(dir, &webp)?
        && file_id(&photo) == photo_id
        && regular(dir, &format!("{stem}.json"))?.is_none()
    {
        fs::unlinkat(dir, webp, AtFlags::empty())?;
    }
    fs::unlinkat(dir, marker, AtFlags::empty())?;
    Ok(())
}

fn recover_write(dir: &File, marker: &str, stem: &str) -> io::Result<()> {
    let stage = open(dir, marker, OFlags::DIRECTORY)?;
    stage.try_lock()?;
    let invalid = io::ErrorKind::InvalidData;
    let info = regular(&stage, OWNER)?.ok_or(invalid)?;
    if info.len() > 1024 || info.nlink() != 1 {
        return Err(invalid.into());
    }
    let file = open(&stage, OWNER, OFlags::RDONLY | OFlags::NONBLOCK)?;
    let owner: Owner = serde_json::from_reader(file.take(1025)).map_err(|_| invalid)?;
    owner.verify(dir, marker, &stage)?;
    let json = format!("{stem}.json");
    if linked(dir, &json, &stage, RESULT)? {
        // If a crash intervened between linking and marking the result, the
        // link's ctime is at least as late as publication.
        let record = open(&stage, RESULT, OFlags::RDONLY)?;
        let info = record.metadata()?;
        let linked_at = OffsetDateTime::from_unix_timestamp_nanos(
            i128::from(info.ctime()) * 1_000_000_000 + i128::from(info.ctime_nsec()),
        )
        .map_err(|_| invalid)?;
        mark_published(&record, linked_at.max(info.modified()?.into()))?;
    } else if regular(dir, &json)?.is_none() {
        rollback_photo(dir, &stage, stem)?;
    }
    remove_pending(dir, marker, &stage)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    const DATE: &str = "2026-12-19";

    fn fixture() -> (Archive, File, PathBuf) {
        let root = env::temp_dir().join(format!(
            "vg-retention-{}-{}",
            std::process::id(),
            gate_ipc::monotonic_ns()
        ));
        let day = root.join(DATE);
        fs::create_dir_all(&day).unwrap();
        let archive = Archive {
            root,
            require_mount: false,
            mutation: Mutex::new(()),
        };
        let dir = archive.root().unwrap();
        (archive, dir, day)
    }

    fn stem(n: u64) -> String {
        format!("23-59-59.999_front_left_{n}")
    }

    fn record(n: u64, saved_at: OffsetDateTime) -> serde_json::Value {
        serde_json::json!({
            "source_id":"front_left", "session_id":"123", "frame_id":n,
            "received_at":"2026-12-19T23:59:59.999+09:00",
            "saved_at":saved_at.format(&Rfc3339).unwrap(),
            "results":[{"request_id":format!("r{n}"), "audit_id":"door", "revision":1,
                "status":"ok", "verdict":"fail", "reason":"open"}],
            "image":{"width":2,"height":2,"face_status":"no_face"}
        })
    }

    fn pair(day: &Path, n: u64, saved_at: OffsetDateTime) {
        let json = day.join(format!("{}.json", stem(n)));
        fs::write(&json, record(n, saved_at).to_string()).unwrap();
        mark_published(&File::open(&json).unwrap(), saved_at).unwrap();
        fs::write(day.join(format!("{}.webp", stem(n))), b"image").unwrap();
    }

    #[test]
    fn expiration_uses_saved_at_and_leaves_unrelated_files() {
        let (archive, root, day) = fixture();
        let saved = OffsetDateTime::parse("2026-12-19T15:02:00Z", &Rfc3339).unwrap();
        let week = Duration::hours(168);
        let now = saved + week;
        for (id, age) in [(1, 7), (2, 4), (3, 2), (4, 7), (5, 7), (6, 7)] {
            pair(&day, id, now - Duration::days(age));
        }
        let path = |n, ext: &str| day.join(format!("{}.{ext}", stem(n)));
        // Crossed frame keys, malformed sessions, missing images and symlinks
        // never authorize removal.
        let mut malformed = record(7, saved);
        malformed["session_id"] = serde_json::json!("abc");
        fs::write(path(7, "json"), malformed.to_string()).unwrap();
        mark_published(&File::open(path(7, "json")).unwrap(), saved).unwrap();
        fs::write(path(7, "webp"), b"foreign").unwrap();
        fs::rename(path(4, "json"), path(40, "json")).unwrap();
        fs::remove_file(path(5, "webp")).unwrap();
        fs::write(day.join("note"), b"unrelated").unwrap();
        fs::rename(path(6, "webp"), day.join("other.webp")).unwrap();
        symlink("other.webp", path(6, "webp")).unwrap();
        fs::create_dir(archive.root.join("2026-12-20")).unwrap();
        symlink(&day, archive.root.join("2026-12-21")).unwrap();
        for (period, when) in [(None, now), (Some(week), now - Duration::NANOSECOND)] {
            archive.sweep(&root, period, when).unwrap();
            assert!(path(1, "json").is_file() && path(1, "webp").is_file());
        }
        archive.sweep(&root, Some(week), now).unwrap();
        assert!(!path(1, "json").exists() && !path(1, "webp").exists());
        assert!(path(2, "json").is_file());
        archive.sweep(&root, Some(Duration::days(3)), now).unwrap();
        assert!(!path(2, "json").exists() && !path(2, "webp").exists());
        archive
            .sweep(&root, Some(week), now + Duration::days(2))
            .unwrap();
        assert!(path(3, "json").is_file() && path(3, "webp").is_file());
        assert!(path(40, "json").is_file() && path(4, "webp").is_file());
        assert!(path(5, "json").is_file());
        assert!(path(7, "json").is_file() && path(7, "webp").is_file());
        assert!(path(6, "webp").is_symlink() && path(6, "json").is_file());
        assert_eq!(fs::read(day.join("other.webp")).unwrap(), b"image");
        assert_eq!(fs::read(day.join("note")).unwrap(), b"unrelated");
        assert!(archive.root.join("2026-12-20").is_dir());
        assert!(archive.root.join("2026-12-21").is_symlink());
        fs::remove_dir_all(archive.root).unwrap();
    }

    #[test]
    fn retention_waits_a_full_week_after_delayed_publication() {
        let (archive, root, day) = fixture();
        let saved = OffsetDateTime::parse("2026-12-19T15:02:00Z", &Rfc3339).unwrap();
        let published = saved + Duration::minutes(10);
        let mut value = record(1, saved);
        let photo = Photo {
            info: serde_json::from_value(value["image"].take()).unwrap(),
            webp: b"image".to_vec(),
        };
        let frame: Frame = serde_json::from_value(value).unwrap();
        let json = day.join(format!("{}.json", stem(1)));
        let webp = day.join(format!("{}.webp", stem(1)));
        archive
            .save_with_clock(&root, frame, photo, &Delivery::default(), || {
                assert!(webp.is_file());
                if json.is_file() { published } else { saved }
            })
            .unwrap();
        let data: Record = serde_json::from_slice(&fs::read(&json).unwrap()).unwrap();
        assert_eq!(data.saved_at, saved.format(&Rfc3339).unwrap());
        let week = Duration::hours(168);
        archive
            .sweep(&root, Some(week), published + week - Duration::NANOSECOND)
            .unwrap();
        assert!(json.is_file() && webp.is_file());
        archive.sweep(&root, Some(week), published + week).unwrap();
        assert!(!json.exists() && !webp.exists());
        fs::remove_dir_all(archive.root).unwrap();
    }

    #[test]
    fn recovery_requires_a_finished_write_and_matching_ownership() {
        let (archive, root, day) = fixture();
        let dir = open(&root, DATE, OFlags::DIRECTORY).unwrap();
        let marker = |n| format!("{WRITING}{}", stem(n));
        let path = |n| day.join(marker(n));
        let now = OffsetDateTime::now_utc();
        // Both expected names alone are insufficient.
        fs::create_dir(path(1)).unwrap();
        fs::write(path(1).join(IMAGE), b"foreign").unwrap();
        fs::write(path(1).join(RESULT), b"unrelated").unwrap();
        for n in 2..=4 {
            let (stage, image, result, _) = create_stage(&dir, &marker(n)).unwrap();
            write_file(&image, b"image").unwrap();
            write_file(&result, b"staged").unwrap();
            link(&stage, IMAGE, &dir, &format!("{}.webp", stem(n))).unwrap();
            let staged = path(n).join(RESULT);
            if n == 4 {
                fs::write(path(n).join(OWNER), b"bad marker").unwrap();
            } else {
                fs::remove_file(&staged).unwrap();
                if n == 2 {
                    fs::write(staged, b"replacement").unwrap();
                } else {
                    symlink(path(1).join(RESULT), staged).unwrap();
                }
            }
        }
        let active = create_stage(&dir, &marker(5)).unwrap();
        archive.sweep(&root, None, now).unwrap();
        assert!(path(5).join(IMAGE).is_file() && path(5).join(RESULT).is_file());
        drop(active);
        archive.sweep(&root, None, now).unwrap();
        assert!(!path(5).exists());
        assert_eq!(fs::read(path(1).join(IMAGE)).unwrap(), b"foreign");
        assert_eq!(fs::read(path(1).join(RESULT)).unwrap(), b"unrelated");
        assert_eq!(fs::read(path(2).join(RESULT)).unwrap(), b"replacement");
        assert!(path(3).join(RESULT).is_symlink());
        assert_eq!(fs::read(path(4).join(OWNER)).unwrap(), b"bad marker");
        for n in 2..=4 {
            assert!(path(n).join(IMAGE).is_file());
            assert!(day.join(format!("{}.webp", stem(n))).is_file());
        }
        fs::remove_dir_all(archive.root).unwrap();
    }

    #[test]
    fn restart_resolves_both_sides_of_each_publication_boundary() {
        let (archive, root, day) = fixture();
        let now = OffsetDateTime::now_utc();
        let stage = |prefix: &str, n| day.join(format!("{prefix}{}", stem(n)));
        let photo = |n| day.join(format!("{}.webp", stem(n)));
        let json = |n| day.join(format!("{}.json", stem(n)));
        let dir = open(&root, DATE, OFlags::DIRECTORY).unwrap();
        for n in 1..=3 {
            let marker = format!("{WRITING}{}", stem(n));
            let (stage, image, result, _) = create_stage(&dir, &marker).unwrap();
            write_file(&image, b"image").unwrap();
            link(&stage, IMAGE, &dir, &format!("{}.webp", stem(n))).unwrap();
            write_file(&result, record(n, now).to_string().as_bytes()).unwrap();
            match n {
                1 => (), // Stopped before publishing the JSON.
                2 => {
                    fs::remove_file(photo(n)).unwrap();
                    fs::write(photo(n), b"replacement").unwrap();
                }
                3 => link(&stage, RESULT, &dir, &format!("{}.json", stem(n))).unwrap(),
                _ => unreachable!(),
            }
        }
        // A scanner must not remove a replacement after examining an older record.
        pair(&day, 4, now);
        let old = json(4).metadata().unwrap();
        fs::rename(json(4), day.join("moved")).unwrap();
        pair(&day, 4, now);
        expire(&dir, &stem(4), &old).unwrap();

        // Simulate a restart after hiding the JSON, after removing the WebP,
        // and after another file has replaced the WebP.
        for n in 5..=7 {
            pair(&day, n, now);
            let key = file_id(&photo(n).metadata().unwrap());
            let marker = day.join(format!("{DELETING}{key}_{}", stem(n)));
            fs::rename(json(n), marker).unwrap();
            if n == 6 {
                fs::remove_file(photo(n)).unwrap();
            }
            if n == 7 {
                fs::rename(photo(n), day.join("moved.webp")).unwrap();
                fs::write(photo(n), b"new").unwrap();
            }
        }
        let foreign = stage(WRITING, 6);
        fs::create_dir(&foreign).unwrap();
        fs::write(foreign.join("keep"), b"keep").unwrap();
        fs::write(foreign.join(IMAGE), b"keep").unwrap();
        let unrelated = day.join(format!("{DELETING}backup_{}", stem(4)));
        fs::copy(json(4), &unrelated).unwrap();
        for _ in 0..2 {
            archive.sweep(&root, None, now).unwrap();
            assert!(!photo(1).exists() && !json(1).exists());
            assert_eq!(fs::read(photo(2)).unwrap(), b"replacement");
            for n in [3, 4] {
                assert!(photo(n).exists() && json(n).exists());
            }
            assert!(!photo(5).exists() && !json(5).exists());
            assert!(!photo(6).exists() && !json(6).exists());
            assert_eq!(fs::read(photo(7)).unwrap(), b"new");
            assert!(unrelated.is_file());
            assert!(!fs::read_dir(&day).unwrap().any(|entry| {
                let entry = entry.unwrap();
                entry.file_name().to_string_lossy().starts_with(DELETING)
                    && entry.path() != unrelated
            }));
            for n in 1..=3 {
                assert!(!stage(WRITING, n).exists());
            }
            assert!(foreign.join("keep").exists() && foreign.join(IMAGE).exists());
        }
        fs::remove_dir_all(archive.root).unwrap();
    }
}
