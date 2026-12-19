use std::{
    fs::{self, Permissions},
    io::{self, ErrorKind, Read},
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub struct Tunnels {
    listener: UnixListener,
    path: PathBuf,
    inode: u64,
    sessions: Vec<(UnixStream, Instant)>,
}

impl Tunnels {
    pub fn bind(path: &Path) -> io::Result<Self> {
        fs::create_dir_all(path.parent().ok_or(ErrorKind::InvalidInput)?)?;
        if path
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_socket())
        {
            fs::remove_file(path)?;
        }
        let listener = UnixListener::bind(path)?;
        listener.set_nonblocking(true)?;
        fs::set_permissions(path, Permissions::from_mode(0o660))?;
        Ok(Self {
            listener,
            path: path.to_owned(),
            inode: path.symlink_metadata()?.ino(),
            sessions: Vec::new(),
        })
    }

    pub fn empty(&self) -> bool {
        self.sessions.is_empty()
    }

    // Each dedicated SSH session holds one connection. Only bytes relayed from
    // that session count as heartbeats. Control and playback activity is irrelevant.
    pub fn lost_last(&mut self, now: Instant) -> bool {
        for _ in 0..64 {
            match self.listener.accept() {
                Ok((socket, _)) if socket.set_nonblocking(true).is_ok() => {
                    self.sessions.push((socket, now))
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                _ => {
                    eprintln!("gate-supervisor tunnel accept failed");
                    break;
                }
            }
        }
        let active = !self.empty();
        self.sessions.retain_mut(|(socket, last)| {
            if now.duration_since(*last) >= Duration::from_secs(30) {
                return false;
            }
            match socket.read(&mut [0; 4096]) {
                Ok(0) => false,
                Ok(_) => {
                    *last = now;
                    true
                }
                Err(err) => matches!(err.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock),
            }
        });
        active && self.empty()
    }
}

impl Drop for Tunnels {
    fn drop(&mut self) {
        if self
            .path
            .symlink_metadata()
            .is_ok_and(|m| m.ino() == self.inode)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn independent_ssh_heartbeats() {
        let path = std::env::temp_dir().join(format!("gate-tunnels-{}.sock", std::process::id()));
        let mut sessions = Tunnels::bind(&path).unwrap();
        let _silent = UnixStream::connect(&path).unwrap();
        let mut active = UnixStream::connect(&path).unwrap();
        let start = Instant::now();
        let tick = |secs| start + Duration::from_secs(secs);
        assert!(!sessions.lost_last(start));
        active.write_all(b"1").unwrap();
        assert!(!sessions.lost_last(tick(29)));
        assert!(!sessions.lost_last(tick(30)));
        assert_eq!(sessions.sessions.len(), 1);
        assert!(!sessions.lost_last(tick(58)));
        assert!(sessions.lost_last(tick(59)));
        assert!(!sessions.lost_last(tick(60)));
    }
}
