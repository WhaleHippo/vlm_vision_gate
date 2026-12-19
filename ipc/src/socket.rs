use crate::{Buffer, buffer::layout, contract::validate, invalid, response};
use rustix::{io::retry_on_intr, net::*};
use serde_json::{Value, json};
use socket2::{Domain, SockAddr, Socket as RawSocket, Type};
use std::{
    fs::File,
    io::{self, IoSlice, IoSliceMut},
    mem::MaybeUninit,
    net::Shutdown,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd},
        unix::fs::{FileTypeExt, MetadataExt},
    },
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

pub const MAX_PACKET: usize = 64 * 1024;

#[derive(Debug)]
pub struct Packet {
    pub msg: Value,
    pub buffers: Vec<Buffer>,
}

#[derive(Debug)]
pub struct Socket(RawSocket);

pub struct Listener {
    socket: RawSocket,
    path: PathBuf,
    ino: u64,
}

impl Listener {
    /// Only for a receiver's exclusive pathname in the private IPC directory.
    pub fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        if let Ok(m) = path.symlink_metadata() {
            if !m.file_type().is_socket() {
                return Err(invalid("path in use"));
            }
            std::fs::remove_file(path)?;
        }
        let socket = RawSocket::new(Domain::UNIX, Type::SEQPACKET, None)?;
        socket.bind(&SockAddr::unix(path)?)?;
        socket.listen(32)?;
        Ok(Self {
            socket,
            path: path.into(),
            ino: path.symlink_metadata()?.ino(),
        })
    }
    pub fn accept(&self) -> io::Result<Socket> {
        Ok(Socket(self.socket.accept()?.0))
    }
    pub fn set_nonblocking(&self, on: bool) -> io::Result<()> {
        self.socket.set_nonblocking(on)
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if self
            .path
            .symlink_metadata()
            .is_ok_and(|m| m.ino() == self.ino)
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl AsRawFd for Socket {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

impl Socket {
    pub fn pair() -> io::Result<(Self, Self)> {
        let (a, b) = RawSocket::pair(Domain::UNIX, Type::SEQPACKET, None)?;
        Ok((Self(a), Self(b)))
    }
    /// Give the child's management endpoint to Command::stdin.
    pub fn into_stdio(self) -> Stdio {
        Stdio::from(OwnedFd::from(self.0))
    }

    pub fn management() -> io::Result<Self> {
        let sock = RawSocket::from(rustix::io::dup(io::stdin())?);
        if sock.r#type()? != Type::SEQPACKET {
            return Err(invalid("missing management socket"));
        }
        Ok(Self(sock))
    }

    pub fn connect(path: impl AsRef<Path>) -> io::Result<Self> {
        let sock = RawSocket::new(Domain::UNIX, Type::SEQPACKET, None)?;
        // Never block a producer on a full Unix listen backlog.
        sock.set_nonblocking(true)?;
        sock.connect(&SockAddr::unix(path)?)?;
        sock.set_nonblocking(false)?;
        Ok(Self(sock))
    }
    pub fn try_clone(&self) -> io::Result<Self> {
        self.0.try_clone().map(Self)
    }
    pub fn shutdown(&self) -> io::Result<()> {
        self.0.shutdown(Shutdown::Both)
    }
    pub fn set_read_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        self.0.set_read_timeout(t)
    }
    pub fn set_write_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        self.0.set_write_timeout(t)
    }
    pub fn set_nonblocking(&self, on: bool) -> io::Result<()> {
        self.0.set_nonblocking(on)
    }
    pub fn send_msg(&self, msg: &Value) -> io::Result<()> {
        self.send(msg, &[])
    }

    pub fn send(&self, msg: &Value, buffers: &[&Buffer]) -> io::Result<()> {
        let mut msg = msg.clone();
        msg.as_object_mut()
            .ok_or_else(|| invalid("expected object"))?
            .entry("version")
            .or_insert(json!(1));
        let roles = validate(&msg)?;
        if roles.len() != buffers.len() {
            return Err(invalid("FD count"));
        }
        let mut fds = Vec::new();
        for (b, &role) in buffers.iter().zip(roles) {
            if layout(&msg, role)?.0 != b.tag {
                return Err(invalid("FD mismatch"));
            }
            fds.push(b.file.as_fd());
        }
        let json = serde_json::to_vec(&msg)?;
        if json.len() > MAX_PACKET {
            return Err(invalid("packet too long"));
        }
        self.send_raw(&json, &fds)
    }

    fn send_raw(&self, bytes: &[u8], fds: &[BorrowedFd<'_>]) -> io::Result<()> {
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(4))];
        let mut ancillary = SendAncillaryBuffer::new(&mut space);
        if !fds.is_empty() && !ancillary.push(SendAncillaryMessage::ScmRights(fds)) {
            return Err(invalid("too many FDs"));
        }
        let n = retry_on_intr(|| {
            sendmsg(
                &self.0,
                &[IoSlice::new(bytes)],
                &mut ancillary,
                SendFlags::NOSIGNAL,
            )
        })?;
        if n != bytes.len() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        Ok(())
    }

    pub fn recv(&self) -> io::Result<Packet> {
        let mut bytes = vec![0; MAX_PACKET];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        // Linux may interrupt a timed receive when a suspended worker
        // resumes. EINTR is neither peer shutdown nor packet delivery.
        let result = retry_on_intr(|| {
            recvmsg(
                &self.0,
                &mut [IoSliceMut::new(&mut bytes)],
                &mut control,
                RecvFlags::CMSG_CLOEXEC,
            )
        })?;
        // Take ownership before any error path, including truncated packets.
        let mut fds = Vec::new();
        for cmsg in control.drain() {
            if let RecvAncillaryMessage::ScmRights(rights) = cmsg {
                fds.extend(rights);
            }
        }
        if result
            .flags
            .intersects(ReturnFlags::TRUNC | ReturnFlags::CTRUNC)
        {
            return Err(invalid("truncated packet"));
        }
        if result.bytes == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let msg: Value =
            serde_json::from_slice(&bytes[..result.bytes]).map_err(|_| invalid("invalid JSON"))?;
        let roles = validate(&msg)?;
        let buffers = (|| {
            if roles.len() != fds.len() {
                return Err(invalid("FD count"));
            }
            fds.into_iter()
                .zip(roles)
                .map(|(fd, &role)| {
                    let (tag, size) = layout(&msg, role)?;
                    Buffer::open(File::from(fd), tag, size)
                })
                .collect::<io::Result<Vec<_>>>()
        })();
        match buffers {
            Ok(buffers) => Ok(Packet { msg, buffers }),
            Err(err) => {
                if matches!(
                    msg["type"].as_str(),
                    Some("detect" | "enqueue" | "infer" | "store")
                ) {
                    let _ = self.send_msg(&response(&msg, Some("invalid_buffer")));
                }
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MAX_AUDITS, MAX_RESULTS_BYTES, Role::*, image, matches_response};
    fn frame() -> Value {
        let mut msg = image(2, 2, 8);
        let header = json!({
            "version":1, "type":"frame", "source_id":"front", "session_id":"7",
            "frame_id":42, "pts_ns":null, "received_at_unix_ms":1797639332123_u64
        });
        msg.as_object_mut()
            .unwrap()
            .extend(header.as_object().unwrap().clone());
        msg
    }

    fn store(size: usize) -> Value {
        let mut msg = frame();
        msg["type"] = json!("store");
        msg["request_id"] = json!("req");
        msg["results_bytes"] = json!(size);
        msg
    }

    #[test]
    fn require_decimal_session_on_frame_requests_and_responses() {
        let mut packets = vec![frame()];
        for kind in ["detect", "enqueue", "store", "infer"] {
            let mut msg = frame();
            msg.as_object_mut().unwrap().extend(
                json!({"type":kind, "request_id":"r", "prompt":"p", "timeout_seconds":1,
                    "purpose":"stream", "detection_id":"d", "deadline_ns":1, "selected_ns":1})
                .as_object()
                .unwrap()
                .clone(),
            );
            let reply = response(&msg, Some("failed"));
            if kind != "infer" {
                packets.push(reply);
            } else {
                // infer_result is keyed by request_id alone.
                assert!(validate(&reply).is_ok());
            }
            packets.push(msg);
        }
        for msg in &mut packets {
            msg.as_object_mut().unwrap().remove("session_id");
            assert!(validate(msg).is_err());
        }
        let state = json!({"version":1,"type":"input_state","source_id":"front","state":"error"});
        assert!(validate(&state).is_ok());
        packets.push(state);
        for mut msg in packets {
            for id in [
                "0".to_owned(),
                u64::MAX.to_string(),
                format!("{:064}", u64::MAX),
            ] {
                msg["session_id"] = json!(id);
                assert!(validate(&msg).is_ok(), "{msg}");
            }
            for id in [
                json!(""),
                json!("abc"),
                json!("+1"),
                json!("-1"),
                json!("１"),
                json!("1 "),
                json!("18446744073709551616"),
                json!("0".repeat(65)),
                json!(1),
                json!(null),
            ] {
                msg["session_id"] = id;
                assert!(validate(&msg).is_err(), "{msg}");
            }
        }
    }

    #[test]
    fn require_frame_receipt_time() {
        let mut enqueue = frame();
        enqueue["type"] = json!("enqueue");
        enqueue["selected_ns"] = json!(42);
        for mut msg in [frame(), enqueue, store(100)] {
            assert!(validate(&msg).is_ok());
            msg.as_object_mut().unwrap().remove("received_at_unix_ms");
            assert!(validate(&msg).is_err());
            for invalid in [json!(-1), json!(0.5), json!(null), json!("42")] {
                msg["received_at_unix_ms"] = invalid;
                assert!(validate(&msg).is_err());
            }
        }
    }

    #[test]
    fn zero_one_two_and_disconnect() -> io::Result<()> {
        let (a, b) = Socket::pair()?;
        a.send_msg(&json!({"type":"configure"}))?;
        b.send_msg(&response(&b.recv()?.msg, None))?;
        assert_eq!(a.recv()?.msg["type"], "ready");
        let mut msg = frame();
        let original = Buffer::new(&msg, Original, &[7; 16])?;
        a.send(&msg, &[&original])?;
        let packet = b.recv()?;
        assert_eq!(packet.msg, msg);
        assert_eq!(packet.buffers[0].bytes(), &[7; 16]);
        msg["type"] = json!("enqueue");
        msg["original"] = image(2, 2, 8);
        msg["inference"] = image(2, 2, 8);
        for key in [
            "pixel_format",
            "width",
            "height",
            "stride_bytes",
            "size_bytes",
        ] {
            msg.as_object_mut().unwrap().remove(key);
        }
        let small = Buffer::new(&msg, Inference, &[9; 16])?;
        assert!(b.send(&msg, &[&packet.buffers[0], &small]).is_err());
        msg["selected_ns"] = json!(-1);
        assert!(b.send(&msg, &[&packet.buffers[0], &small]).is_err());
        msg["selected_ns"] = json!(crate::monotonic_ns());
        b.send(&msg, &[&packet.buffers[0], &small])?;
        drop(packet);
        drop(b);
        let p = a.recv()?;
        assert_eq!(p.buffers[0].bytes(), original.bytes());
        assert_eq!(p.buffers[1].bytes(), small.bytes());
        assert_eq!(a.recv().unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        Ok(())
    }

    #[test]
    fn large_result_list_uses_second_sealed_fd() -> io::Result<()> {
        let (a, b) = Socket::pair()?;
        let records: Vec<_> = (1..=MAX_AUDITS)
            .map(|i| {
                let id = if i == 1 {
                    "req".to_owned()
                } else {
                    format!("req-{i}")
                };
                json!({"request_id":id, "audit_id":format!("prompt-{i}"), "revision":1,
                   "status":"ok", "verdict":"pass", "reason":"가".repeat(21000)})
            })
            .collect();
        let bytes = serde_json::to_vec(&records)?;
        assert!(bytes.len() > MAX_PACKET);
        let msg = store(bytes.len());
        let original = Buffer::new(&msg, Original, &[7; 16])?;
        let results = Buffer::new(&msg, Results, &bytes)?;
        a.send(&msg, &[&original, &results])?;
        drop((original, results));
        let p = b.recv()?;
        assert_eq!(p.msg, msg);
        assert_eq!(p.buffers[0].bytes(), &[7; 16]);
        assert_eq!(p.buffers[1].bytes(), bytes);
        assert!(p.buffers[1].file.set_len(1).is_err());
        b.send_msg(&response(&p.msg, None))?;
        assert!(matches_response(&msg, &a.recv()?.msg));
        Ok(())
    }

    #[test]
    fn results_bound_to_frame_registration_and_size() -> io::Result<()> {
        let mut msg = store(MAX_RESULTS_BYTES);
        msg["source_id"] = json!("s".repeat(64));
        msg["session_id"] = json!(format!("{:064}", u64::MAX));
        msg["request_id"] = json!("r".repeat(64));
        msg["frame_id"] = json!(u64::MAX);
        let (tag, size) = layout(&msg, Results)?;
        assert_eq!(size, MAX_RESULTS_BYTES);
        assert!(tag.len() <= 249);
        for key in [
            "source_id",
            "session_id",
            "request_id",
            "frame_id",
            "results_bytes",
        ] {
            let mut other = msg.clone();
            other[key] = if key == "session_id" {
                json!("8")
            } else if msg[key].is_string() {
                json!("other")
            } else {
                json!(1)
            };
            assert_ne!(layout(&other, Results)?.0, tag);
        }
        for invalid in [
            json!(MAX_RESULTS_BYTES + 1),
            json!(0),
            json!(-1),
            json!(null),
        ] {
            msg["results_bytes"] = invalid;
            assert!(layout(&msg, Results).is_err());
        }
        Ok(())
    }

    #[test]
    fn reject_mismatched_store_fds_and_release_mappings() -> io::Result<()> {
        use rustix::fs::{MemfdFlags, memfd_create};
        let (a, b) = Socket::pair()?;
        let bytes = br#"[{"request_id":"req"}]"#;
        let mut msg = store(bytes.len());
        msg["source_id"] = json!("store-fd-test");
        let original = Buffer::new(&msg, Original, &[7; 16])?;
        let results = Buffer::new(&msg, Results, bytes)?;
        let unsealed = File::from(memfd_create(
            results.tag.as_str(),
            MemfdFlags::ALLOW_SEALING,
        )?);
        unsealed.set_len(bytes.len() as u64)?;
        let mut other = msg.clone();
        other["request_id"] = json!("other");
        let unrelated = Buffer::new(&other, Results, bytes)?;
        assert!(a.send(&msg, &[&original]).is_err());
        assert!(a.send(&msg, &[&original, &unrelated]).is_err());
        let image_fd = original.file.as_fd();
        let results_fd = results.file.as_fd();
        for fds in [
            vec![image_fd],
            vec![results_fd, image_fd],
            vec![image_fd, unrelated.file.as_fd()],
            vec![image_fd, unsealed.as_fd()],
        ] {
            a.send_raw(&serde_json::to_vec(&msg)?, &fds)?;
            assert!(b.recv().is_err());
            let reply = a.recv()?.msg;
            assert!(matches_response(&msg, &reply));
            assert_eq!(reply["error"], "invalid_buffer");
        }
        drop((original, results, unrelated, unsealed));
        assert!(!std::fs::read_to_string("/proc/self/maps")?.contains("store-fd-test"));
        assert!(!std::fs::read_dir("/proc/self/fd")?.flatten().any(|p| {
            std::fs::read_link(p.path())
                .is_ok_and(|x| x.to_string_lossy().contains("store-fd-test"))
        }));
        Ok(())
    }

    #[test]
    fn packet_limit_is_independent_of_external_results() -> io::Result<()> {
        let (a, b) = Socket::pair()?;
        let bytes = br#"[{"request_id":"req"}]"#;
        let mut msg = store(bytes.len());
        let original = Buffer::new(&msg, Original, &[7; 16])?;
        let results = Buffer::new(&msg, Results, bytes)?;
        msg["extra"] = json!("");
        let len = MAX_PACKET - serde_json::to_vec(&msg)?.len();
        msg["extra"] = json!("x".repeat(len));
        a.send(&msg, &[&original, &results])?;
        assert_eq!(b.recv()?.msg, msg);
        msg["extra"] = json!("x".repeat(len + 1));
        assert!(a.send(&msg, &[&original, &results]).is_err());
        a.send_raw(
            &serde_json::to_vec(&msg)?,
            &[original.file.as_fd(), results.file.as_fd()],
        )?;
        assert!(b.recv().is_err());

        let mut reply =
            json!({"version":1,"type":"infer_result","ok":true,"request_id":"r","text":""});
        let len = MAX_PACKET - serde_json::to_vec(&reply)?.len();
        reply["text"] = json!("x".repeat(len));
        a.send_msg(&reply)?;
        assert_eq!(b.recv()?.msg, reply);
        reply["text"] = json!("x".repeat(len + 1));
        assert!(a.send_msg(&reply).is_err());
        a.send_raw(&serde_json::to_vec(&reply)?, &[])?;
        assert!(b.recv().is_err());
        Ok(())
    }

    #[test]
    fn reject_bad_packets_and_drop_rights() -> io::Result<()> {
        let (a, b) = Socket::pair()?;
        let mut f = frame();
        f["source_id"] = json!("invalid-test");
        let original = Buffer::new(&f, Original, &[0; 16])?;
        let fd = original.file.as_fd();
        let name = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))?;
        for (key, n) in [
            ("stride_bytes", 5),
            ("size_bytes", 15),
            ("height", 0),
            ("frame_id", 41),
            ("width", 1),
            ("version", 2),
        ] {
            let mut bad = f.clone();
            bad[key] = json!(n);
            a.send_raw(&serde_json::to_vec(&bad)?, &[fd])?;
            assert!(b.recv().is_err());
        }
        for n in [0, 2, 4] {
            a.send_raw(&serde_json::to_vec(&f)?, &vec![fd; n])?;
            assert!(b.recv().is_err());
        }
        a.send_raw(&vec![b' '; MAX_PACKET + 1], &[fd])?;
        assert!(b.recv().is_err());
        let mut enqueue = f.clone();
        enqueue["type"] = json!("enqueue");
        enqueue["selected_ns"] = json!(crate::monotonic_ns());
        enqueue["original"] = image(2, 2, 8);
        enqueue["inference"] = image(2, 2, 8);
        let small = Buffer::new(&enqueue, Inference, &[0; 16])?;
        a.send_raw(&serde_json::to_vec(&enqueue)?, &[small.file.as_fd(), fd])?;
        assert!(b.recv().is_err());
        let reply = a.recv()?.msg;
        assert!(matches_response(&enqueue, &reply));
        assert_eq!(reply["error"], "invalid_buffer");
        drop(original);
        assert!(
            !std::fs::read_dir("/proc/self/fd")?
                .flatten()
                .any(|p| std::fs::read_link(p.path()).is_ok_and(|x| x == name))
        );
        Ok(())
    }

    #[test]
    fn reject_writable_or_short_memfd() -> io::Result<()> {
        use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};
        let (a, b) = Socket::pair()?;
        let f = frame();
        let (tag, size) = layout(&f, Original)?;
        let bytes = serde_json::to_vec(&f)?;
        for (length, sealed) in [(size, false), (size - 1, true)] {
            let file = File::from(memfd_create(tag.as_str(), MemfdFlags::ALLOW_SEALING)?);
            file.set_len(length as u64)?;
            if sealed {
                fcntl_add_seals(
                    &file,
                    SealFlags::WRITE | SealFlags::SHRINK | SealFlags::GROW | SealFlags::SEAL,
                )?;
            }
            a.send_raw(&bytes, &[file.as_fd()])?;
            assert_eq!(b.recv().unwrap_err().kind(), io::ErrorKind::InvalidData);
        }
        let sealed = Buffer::new(&f, Original, &[0; 16])?;
        use std::os::unix::fs::FileExt;
        assert!(sealed.file.write_at(&[1], 0).is_err());
        assert!(sealed.file.set_len(1).is_err());
        assert!(sealed.file.set_len(32).is_err());
        Ok(())
    }

    #[test]
    fn check_response_keys() {
        let mut req = frame();
        req["type"] = json!("detect");
        req["purpose"] = json!("stream");
        req["detection_id"] = json!("d1");
        let mut reply = response(&req, Some("timeout"));
        assert!(matches_response(&req, &reply));
        for key in [
            "source_id",
            "session_id",
            "frame_id",
            "purpose",
            "detection_id",
            "type",
        ] {
            let mut other = reply.clone();
            other[key] = json!("other");
            assert!(!matches_response(&req, &other));
        }
        reply["ok"] = json!(true);
        assert!(validate(&reply).is_err());
        reply["faces"] = json!([]);
        assert!(validate(&reply).is_ok());
    }
    #[test]
    fn listener_lifetime() -> io::Result<()> {
        let path = std::env::temp_dir().join(format!("vg-test-{}", std::process::id()));
        let listener = Listener::bind(&path)?;
        let a = Socket::connect(&path)?;
        let b = listener.accept()?;
        drop(listener);
        assert!(!path.exists());
        a.send_msg(&json!({"type":"shutdown"}))?;
        assert_eq!(b.recv()?.msg["type"], "shutdown");
        Ok(())
    }
}
