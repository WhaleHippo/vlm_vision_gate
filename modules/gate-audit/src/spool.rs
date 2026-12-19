use gate_ipc::{Buffer, Role};
use serde_json::Value;
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    hash::{DefaultHasher, Hasher},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

// Partial and finished writes use the same private names. Files become
// visible to the FIFO only after the complete write has succeeded.
fn owned_name(name: &str) -> bool {
    name.strip_prefix("gate-audit-req-")
        .and_then(|s| s.strip_suffix(".pending"))
        .and_then(|s| s.split_once('-'))
        .is_some_and(|(run, n)| run.parse::<u128>().is_ok() && n.parse::<u64>().is_ok())
}

fn mount_id(path: &Path) -> io::Result<u64> {
    let dir = File::open(path)?;
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", dir.as_raw_fd()))?;
    info.lines()
        .find_map(|s| s.strip_prefix("mnt_id:")?.trim().parse().ok())
        .ok_or(io::ErrorKind::InvalidData.into())
}

pub fn prepare(dir: &Path) -> io::Result<()> {
    if std::env::var_os("GATE_CONTAINER").is_some() {
        // The image already contains this directory. Check before creating
        // or deleting anything, including when a parent is a bind mount.
        if dir != Path::new("/var/spool/vision-gate/audit")
            || mount_id(dir)? != mount_id(Path::new("/"))?
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let parent = dir.parent().unwrap().symlink_metadata()?;
        if !parent.is_dir()
            || parent.uid() != 0
            || parent.gid() != 60001
            || parent.permissions().mode() & 0o777 != 0o710
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
    } else {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    let metadata = dir.symlink_metadata()?;
    if !metadata.is_dir()
        || metadata.permissions().mode() & 0o077 != 0
        || dir.canonicalize()?.parent().is_none()
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let actual = dir.canonicalize()?;
    let storage = std::env::var_os("AUDIT_STORAGE_DIR")
        .unwrap_or_else(|| "/var/lib/vision-gate/audit".into());
    for path in [Some(storage), std::env::var_os("GATE_TEST_STORAGE_DIR")]
        .into_iter()
        .flatten()
    {
        if fs::canonicalize(path).is_ok_and(|mounted| actual.starts_with(mounted)) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file() && entry.file_name().to_str().is_some_and(owned_name) {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

pub struct Pending {
    path: Option<PathBuf>,
    header_len: usize,
    checksum: u64,
}

impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(path) = self.path.take()
            && let Err(e) = fs::remove_file(path)
            && e.kind() != io::ErrorKind::NotFound
        {
            eprintln!("gate-audit spool_cleanup_failed {:?}", e.kind());
        }
    }
}

impl Pending {
    pub fn write(
        dir: &Path,
        request_id: &str,
        header: &[u8],
        buffers: &[Buffer],
    ) -> io::Result<Self> {
        let path = dir.join(format!("gate-audit-{request_id}.pending"));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let mut guard = Self {
            path: Some(path),
            header_len: header.len(),
            checksum: 0,
        };
        file.write_all(header)?;
        let mut checksum = DefaultHasher::new();
        checksum.write(header);
        for buffer in buffers {
            file.write_all(buffer.bytes())?;
            checksum.write(buffer.bytes());
        }
        file.sync_data()?;
        guard.checksum = checksum.finish();
        Ok(guard)
    }

    // Clearing is explicit so the caller can report cleanup failures. Do not
    // retry on drop, even if another file later appears at the same path.
    pub fn discard(mut self) -> io::Result<()> {
        fs::remove_file(self.path.take().unwrap())
    }

    pub fn restore(self, msg: &Value, bytes: usize) -> io::Result<(Vec<u8>, [Buffer; 2])> {
        let path = self.path.as_ref().unwrap();
        if !path.symlink_metadata()?.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut file = File::open(path)?;
        if file.metadata()?.len() != bytes as u64 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut header = vec![0; self.header_len];
        file.read_exact(&mut header)?;
        let mut checksum = DefaultHasher::new();
        checksum.write(&header);
        // Lengths are from the validated request retained by the FIFO.
        let mut read = |role, field: &str| {
            let n = msg[field]["size_bytes"].as_u64().unwrap() as usize;
            let mut data = Vec::new();
            data.try_reserve_exact(n).map_err(io::Error::other)?;
            data.resize(n, 0);
            file.read_exact(&mut data)?;
            checksum.write(&data);
            Buffer::new(msg, role, &data)
        };
        let buffers = [
            read(Role::Original, "original")?,
            read(Role::Inference, "inference")?,
        ];
        if checksum.finish() != self.checksum {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok((header, buffers))
    }
}
