use gate_ipc::{Socket, response};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    process::{Child, Command},
    time::Duration,
};

const LIMIT: Option<Duration> = Some(Duration::from_secs(3));

struct Mock {
    child: Child,
    sock: Socket,
    addr: SocketAddr,
}

impl Drop for Mock {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Mock {
    fn launch() -> Self {
        let addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let (sock, stdin) = Socket::pair().unwrap();
        sock.set_read_timeout(LIMIT).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_gate-control"))
            .stdin(stdin.into_stdio())
            .env("GATE_CONTROL_ADDR", addr.to_string())
            .spawn()
            .unwrap();
        let mock = Self { child, sock, addr };
        mock.send(&json!({"type":"configure","sources":["front","side"]}));
        assert_eq!(mock.recv("ready")["ok"], true);
        mock
    }

    fn send(&self, msg: &Value) {
        self.sock.send_msg(msg).unwrap();
    }
    fn recv(&self, kind: &str) -> Value {
        let msg = self.sock.recv().unwrap().msg;
        assert_eq!(msg["type"], kind);
        msg
    }
    fn quiet(&self) {
        self.sock
            .set_read_timeout(Some(Duration::from_millis(80)))
            .unwrap();
        assert_eq!(
            self.sock.recv().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        self.sock.set_read_timeout(LIMIT).unwrap();
    }
    fn client(&self) -> (TcpStream, Value) {
        let tcp = TcpStream::connect(self.addr).unwrap();
        tcp.set_read_timeout(LIMIT).unwrap();
        (tcp, self.recv("control_open")["connection_id"].clone())
    }
    fn shutdown(mut self) {
        self.send(&json!({"type":"shutdown"}));
        self.recv("stopped");
        assert!(self.child.wait().unwrap().success());
    }
}

fn read(tcp: &TcpStream) -> Value {
    let mut line = String::new();
    BufReader::new(tcp).read_line(&mut line).unwrap();
    let msg: Value = serde_json::from_str(&line).unwrap();
    for private in ["connection_id", "command_id", "type", "version"] {
        assert!(msg.get(private).is_none());
    }
    msg
}

fn success(req: &Value, fps: u32) -> Value {
    let mut msg = response(req, None);
    msg["source_id"] = req["source_id"].clone();
    if req["op"] == "stop" {
        msg["state"] = json!("stopped");
    } else {
        msg["state"] = json!("streaming");
        msg["path"] = json!(format!("/{}", req["source_id"].as_str().unwrap()));
        msg["fps"] = json!(fps);
        msg["long_edge_px"] = json!(640);
        msg["bitrate_bps"] = json!(1000000);
    }
    msg
}

#[test]
fn fragmented_lines_shared_channel_and_reverse_delivery() {
    let mock = Mock::launch();
    let (mut a, aid) = mock.client();
    let (idle, idle_id) = mock.client();
    drop(idle);
    assert_eq!(mock.recv("control_close")["connection_id"], idle_id);
    a.write_all(br#"{"op":"start","source_id":"front"}"#)
        .unwrap();
    mock.quiet();
    a.write_all(b"\n").unwrap();
    let start = mock.recv("command");
    assert_eq!(start["connection_id"], aid);
    assert_eq!(start["fps"], 30);
    assert_eq!(start["long_edge_px"], 640);
    assert_eq!(start["bitrate_bps"], 1_000_000);
    mock.send(&success(&start, 30));
    assert_eq!(read(&a)["path"], "/front");

    let (mut b, bid) = mock.client();
    writeln!(b, r#"{{"op":"update","source_id":"front","fps":10}}"#).unwrap();
    let update = mock.recv("command");
    assert_eq!(update["connection_id"], bid);
    assert_eq!(update["fps"], 10);
    assert!(update.get("long_edge_px").is_none() && update.get("bitrate_bps").is_none());
    writeln!(a, r#"{{"op":"start","source_id":"side","fps":30}}"#).unwrap();
    let side = mock.recv("command");
    let mut wrong = success(&side, 30);
    wrong["connection_id"] = bid.clone();
    mock.send(&wrong);
    mock.send(&success(&side, 30));
    mock.send(&success(&update, 10));
    assert_eq!(read(&a)["path"], "/side");
    assert_eq!(read(&b)["fps"], 10);
    writeln!(b, r#"{{"op":"stop","source_id":"front"}}"#).unwrap();
    let stop = mock.recv("command");
    assert_eq!(stop["op"], "stop");
    assert_eq!(stop["connection_id"], bid);
    mock.send(&success(&stop, 0));
    assert_eq!(
        read(&b),
        json!({"ok":true,"source_id":"front","state":"stopped"})
    );
    drop((a, b));
    mock.recv("control_close");
    mock.recv("control_close");
    mock.shutdown();
}

#[test]
fn errors_disconnects_and_late_results() {
    let mock = Mock::launch();
    let (mut a, aid) = mock.client();
    for line in [
        "bad json",
        r#"["start","front",640,1000000,30]"#,
        r#"{"op":"start","source_id":"none"}"#,
        r#"{"op":"start","source_id":"front","fps":9}"#,
        r#"{"op":"start","source_id":"front","fps":31}"#,
        r#"{"op":"start","source_id":"front","fps":null}"#,
        r#"{"op":"start","source_id":"front","fps":20.5}"#,
        r#"{"op":"start","source_id":"front","fps":10,"fps":30}"#,
        r#"{"op":"start","source_id":"front","endpoint":"rtsp://host/"}"#,
        r#"{"op":"update","source_id":"front","bitrate_bps":0}"#,
        r#"{"op":"update","source_id":"front","codec":"h265"}"#,
        r#"{"op":"stop","source_id":"front","fps":20}"#,
    ] {
        writeln!(a, "{line}").unwrap();
        assert_eq!(read(&a)["ok"], false);
    }
    mock.quiet();
    writeln!(a, r#"{{"op":"start","source_id":"front"}}"#).unwrap();
    let stale = mock.recv("command");
    drop(a);
    assert_eq!(mock.recv("control_close")["connection_id"], aid);
    let (mut b, bid) = mock.client();
    assert_ne!(aid, bid);
    writeln!(b, r#"{{"op":"start","source_id":"front"}}"#).unwrap();
    let pending = mock.recv("command");
    mock.send(&success(&stale, 30));
    mock.send(&response(&pending, Some("already_started")));
    assert_eq!(read(&b)["error"], "already_started");
    drop(b);
    mock.recv("control_close");
    mock.quiet();
    mock.shutdown();
}
