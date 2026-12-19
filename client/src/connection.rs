use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

#[derive(Deserialize)]
pub struct Config {
    pub control_port: u16,
    pub rtsp_port: u16,
    pub ssh: Option<Ssh>,
}

#[derive(Deserialize)]
pub struct Ssh {
    pub host: String,
    pub user: String,
    pub port: u16,
    #[serde(default)]
    pub identity: String,
}

const LOOPBACK: Ipv4Addr = Ipv4Addr::LOCALHOST;
const SSH_FAILED: &str = "SSH 연결 실패. 호스트 키(known_hosts), 공개 키 인증, 포워딩과 stream-tunnel 설정을 확인하세요.";
const DISCONNECTED: &str = "제어 연결이 끊겼습니다. 다시 연결한 뒤 적용 결과를 확인하세요.";
const INVALID_REPLY: &str = "제어 응답이 올바른 JSON 한 줄이 아닙니다.";

impl Ssh {
    fn command(&self, forwards: [(u16, u16); 2]) -> Result<Command, String> {
        let valid_name = |s: &str| {
            !s.is_empty()
                && s.len() <= 255
                && !s.starts_with('-')
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        };
        if self.port == 0 || !(valid_name(&self.host) || self.host.parse::<IpAddr>().is_ok()) {
            return Err("SSH 호스트와 포트를 확인하세요.".into());
        }
        if !valid_name(&self.user) {
            return Err("SSH 사용자 이름을 확인하세요.".into());
        }
        let mut cmd = Command::new("ssh");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        }
        // A dedicated session must execute the registration command. Never use -N
        // or inherit another session's forwards, local commands or authentication.
        cmd.args(["-nT", "-a", "-x", "-F", "none", "-S", "none"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for option in [
            "BatchMode=yes",
            "PreferredAuthentications=publickey",
            "StrictHostKeyChecking=yes",
            "UpdateHostKeys=no",
            "ExitOnForwardFailure=yes",
            "ConnectTimeout=8",
            "ServerAliveInterval=5",
            "ServerAliveCountMax=5",
        ] {
            cmd.args(["-o", option]);
        }
        if !self.identity.is_empty() {
            let key = Path::new(&self.identity);
            if !key.is_absolute() || !key.is_file() {
                return Err("SSH 키 파일의 절대 경로를 확인하세요.".into());
            }
            cmd.args(["-o", "IdentitiesOnly=yes", "-i"]).arg(key);
        }
        cmd.arg("-p")
            .arg(self.port.to_string())
            .arg("-l")
            .arg(&self.user);
        for (local, remote) in forwards {
            cmd.arg("-L")
                .arg(format!("{LOOPBACK}:{local}:{LOOPBACK}:{remote}"));
        }
        cmd.args(["--", &self.host, "stream-tunnel"]);
        Ok(cmd)
    }
}

struct Tunnel(Child);

impl Tunnel {
    fn check(&mut self) -> Result<(), String> {
        match self.0.try_wait() {
            Ok(None) => Ok(()),
            _ => Err(SSH_FAILED.into()),
        }
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub struct Connection {
    control: TcpStream,
    pub rtsp_port: u16,
    tunnel: Option<Tunnel>,
}

fn local_connect(port: u16) -> io::Result<TcpStream> {
    TcpStream::connect_timeout(
        &SocketAddr::from((LOOPBACK, port)),
        Duration::from_millis(500),
    )
}

impl Connection {
    pub fn connect(config: Config) -> Result<Self, String> {
        let Config {
            control_port,
            rtsp_port,
            ssh,
        } = config;
        if control_port == 0 || rtsp_port == 0 || control_port == rtsp_port {
            return Err("제어 포트와 RTSP 포트에 서로 다른 양수를 입력하세요.".into());
        }
        let Some(ssh) = ssh else {
            let control = local_connect(control_port).map_err(|_| {
                format!("127.0.0.1:{control_port}에 연결할 수 없습니다. 제어 포트를 확인하세요.")
            })?;
            return Ok(Self {
                control,
                rtsp_port,
                tunnel: None,
            });
        };

        // Hold both ports until launch so the OS assigns two distinct numbers.
        let reserve = || -> io::Result<_> {
            let socket = TcpListener::bind((LOOPBACK, 0))?;
            Ok((socket.local_addr()?.port(), socket))
        };
        let (local_control, control_listener) =
            reserve().map_err(|_| "로컬 제어 포트를 열 수 없습니다.")?;
        let (local_rtsp, rtsp_listener) =
            reserve().map_err(|_| "로컬 RTSP 포트를 열 수 없습니다.")?;
        let mut cmd = ssh.command([(local_control, control_port), (local_rtsp, rtsp_port)])?;
        drop((control_listener, rtsp_listener));
        let mut tunnel = Tunnel(
            cmd.spawn()
                .map_err(|_| "OpenSSH 클라이언트(ssh)를 실행할 수 없습니다.")?,
        );
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            tunnel.check()?;
            if let Ok(control) = local_connect(local_control) {
                tunnel.check()?;
                return Ok(Self {
                    control,
                    rtsp_port: local_rtsp,
                    tunnel: Some(tunnel),
                });
            }
            if Instant::now() >= deadline {
                return Err("SSH 터널 연결 시간이 초과되었습니다.".into());
            }
            thread::sleep(Duration::from_millis(75));
        }
    }

    /// Idle control connections never receive unsolicited data.
    pub fn check(&mut self) -> Result<(), String> {
        if let Some(tunnel) = &mut self.tunnel {
            tunnel.check()?;
        }
        self.control
            .set_nonblocking(true)
            .map_err(|_| DISCONNECTED)?;
        let status = self.control.peek(&mut [0]);
        self.control
            .set_nonblocking(false)
            .map_err(|_| DISCONNECTED)?;
        match status {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(()),
            Ok(0) | Err(_) => Err(DISCONNECTED.into()),
            Ok(_) => Err(INVALID_REPLY.into()),
        }
    }

    /// Exactly one request in flight. Drop the connection on transport errors:
    /// a late response cannot safely be associated with a subsequent request.
    pub fn request(&mut self, command: Value) -> Result<Value, String> {
        let mut bytes =
            serde_json::to_vec(&command).map_err(|_| "제어 요청 형식이 잘못되었습니다.")?;
        bytes.push(b'\n');
        if bytes.len() > 48 * 1024 {
            return Ok(json!({"ok":false,"error":"request_too_long"}));
        }
        self.check()?;
        self.control
            .set_write_timeout(Some(Duration::from_secs(3)))
            .map_err(|_| DISCONNECTED)?;
        self.control.write_all(&bytes).map_err(|_| DISCONNECTED)?;

        // The supervisor may wait up to 15s for the source and 15s for publishing.
        let seconds = match command["op"].as_str() {
            Some("start" | "update" | "stop") => 32,
            _ => 8,
        };
        let deadline = Instant::now() + Duration::from_secs(seconds);
        let mut line = Vec::new();
        let mut buffer = [0; 4096];
        const TIMEOUT: &str =
            "제어 응답 시간이 초과되었습니다. 다시 연결한 뒤 적용 결과를 확인하세요.";
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(TIMEOUT.into());
            }
            self.control
                .set_read_timeout(Some(left))
                .map_err(|_| DISCONNECTED)?;
            let n = self.control.read(&mut buffer).map_err(|e| match e.kind() {
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => TIMEOUT,
                _ => DISCONNECTED,
            })?;
            if n == 0 {
                return Err(DISCONNECTED.into());
            }
            if line.len() + n > 65536 || buffer[..n - 1].contains(&b'\n') {
                return Err(INVALID_REPLY.into());
            }
            line.extend_from_slice(&buffer[..n]);
            if line.ends_with(b"\n") {
                let reply: Value = serde_json::from_slice(&line).map_err(|_| INVALID_REPLY)?;
                if !reply["ok"].is_boolean() {
                    return Err(INVALID_REPLY.into());
                }
                return Ok(reply);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    #[test]
    fn dedicated_ssh_session_registers_and_forwards_both_ports() {
        let mut ssh: Ssh = serde_json::from_value(json!({
            "host":"orin.local","user":"operator","port":2222
        }))
        .unwrap();
        let ports = [(18555, 8555), (18554, 8554)];
        let command = ssh.command(ports).unwrap();
        let args: Vec<_> = command.get_args().map(|s| s.to_str().unwrap()).collect();
        for option in [
            "BatchMode=yes",
            "StrictHostKeyChecking=yes",
            "ExitOnForwardFailure=yes",
        ] {
            assert!(args.contains(&option));
        }
        assert!(!args.contains(&"-N"));
        assert!(args.ends_with(&[
            "-p",
            "2222",
            "-l",
            "operator",
            "-L",
            "127.0.0.1:18555:127.0.0.1:8555",
            "-L",
            "127.0.0.1:18554:127.0.0.1:8554",
            "--",
            "orin.local",
            "stream-tunnel"
        ]));
        for host in ["", "-F", "user@host", "unsuitable host", "host;cmd"] {
            ssh.host = host.into();
            assert!(ssh.command(ports).is_err());
        }
    }

    fn direct() -> (Connection, TcpStream) {
        let listener = TcpListener::bind((LOOPBACK, 0)).unwrap();
        let config = Config {
            ssh: None,
            control_port: listener.local_addr().unwrap().port(),
            rtsp_port: 8554,
        };
        let session = Connection::connect(config).unwrap();
        assert_eq!(session.rtsp_port, 8554);
        let (server, _) = listener.accept().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        (session, server)
    }

    #[test]
    fn errors_keep_one_control_socket_and_fragmented_replies_are_complete() {
        let (mut session, socket) = direct();
        let server = thread::spawn(move || {
            let mut peer = BufReader::new(socket);
            for (op, response) in [
                (
                    "audit_update",
                    json!({"ok":false,"error":"revision_conflict"}),
                ),
                ("audit_pause", json!({"ok":true,"paused":true})),
            ] {
                let mut line = String::new();
                peer.read_line(&mut line).unwrap();
                assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["op"], op);
                for chunk in format!("{response}\n").as_bytes().chunks(6) {
                    peer.get_mut().write_all(chunk).unwrap();
                }
            }
        });
        let huge = json!({"op":"audit_add","prompt":"X".repeat(48 * 1024)});
        assert_eq!(session.request(huge).unwrap()["error"], "request_too_long");
        let update =
            json!({"op":"audit_update","audit_id":"door","revision":1,"prompt":"문\n확인"});
        assert_eq!(
            session.request(update).unwrap()["error"],
            "revision_conflict"
        );
        assert_eq!(
            session.request(json!({"op":"audit_pause"})).unwrap()["paused"],
            true
        );
        server.join().unwrap();
        assert!(session.check().is_err());
    }

    #[test]
    fn partial_reply_is_never_retried() {
        let (mut session, mut socket) = direct();
        let server = thread::spawn(move || {
            let mut line = String::new();
            BufReader::new(&socket).read_line(&mut line).unwrap();
            assert_eq!(line, "{\"op\":\"audit_queue_clear\"}\n");
            socket.write_all(b"{\"ok\":true}").unwrap();
        });
        assert!(session.request(json!({"op":"audit_queue_clear"})).is_err());
        server.join().unwrap();
    }
}
