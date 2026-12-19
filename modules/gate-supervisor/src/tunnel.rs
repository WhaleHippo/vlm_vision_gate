use std::{
    fs::{self, Permissions},
    io::{self, ErrorKind, Read},
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
};

pub struct Tunnels {
    listener: UnixListener,
    path: PathBuf,
    inode: u64,
    sessions: Vec<UnixStream>,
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

    // sshd probes the actual SSH transport. An idle forwarding session has
    // no application traffic, so expire it only when its registration closes.
    pub fn lost_last(&mut self) -> bool {
        fn connected(socket: &mut UnixStream) -> bool {
            match socket.read(&mut [0; 4096]) {
                Ok(n) => n > 0,
                Err(err) => matches!(err.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock),
            }
        }

        // A new registration must not erase the transition to zero. Record
        // it before admitting any replacements waiting in the listen queue.
        let active = !self.empty();
        self.sessions.retain_mut(connected);
        let mut lost = active && self.empty();
        for _ in 0..64 {
            match self.listener.accept() {
                Ok((mut socket, _)) if socket.set_nonblocking(true).is_ok() => {
                    if connected(&mut socket) {
                        self.sessions.push(socket);
                    } else if self.empty() {
                        lost = true;
                    }
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                _ => {
                    eprintln!("gate-supervisor tunnel accept failed");
                    break;
                }
            }
        }
        lost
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

    #[test]
    fn idle_sessions_are_counted_until_sshd_closes_each_registration() {
        let path = std::env::temp_dir().join(format!("gate-tunnels-{}.sock", std::process::id()));
        let mut sessions = Tunnels::bind(&path).unwrap();
        let first = UnixStream::connect(&path).unwrap();
        let second = UnixStream::connect(&path).unwrap();
        assert!(!sessions.lost_last());
        assert_eq!(sessions.sessions.len(), 2);
        drop(first);
        assert!(!sessions.lost_last());
        assert_eq!(sessions.sessions.len(), 1);
        assert!(!sessions.lost_last());
        drop(second);
        let replacement = UnixStream::connect(&path).unwrap();
        assert!(sessions.lost_last());
        assert_eq!(sessions.sessions.len(), 1);
        assert!(!sessions.lost_last());
        drop(replacement);
        assert!(sessions.lost_last());
        assert!(!sessions.lost_last());
    }
}
