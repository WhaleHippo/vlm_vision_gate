use gate_ipc::{MAX_CONTROL_LINE, MAX_PROMPT_BYTES, Socket, response};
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
    for private in [
        "connection_id",
        "command_id",
        "type",
        "version",
        "management_id",
        "prompt",
    ] {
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
fn disconnect_precedes_replacement_waiting_in_the_same_poll() {
    let mock = Mock::launch();
    let pid = mock.child.id() as libc::pid_t;
    for trailing in [0, 8192] {
        let (mut a, aid) = mock.client();
        // SAFETY: this is our own live child and status is writable. Stop it
        // before queuing both sockets so the test doesn't depend on timing.
        let mut status = 0;
        unsafe {
            assert_eq!(libc::kill(pid, libc::SIGSTOP), 0);
            assert_eq!(libc::waitpid(pid, &mut status, libc::WUNTRACED), pid);
        }
        assert!(libc::WIFSTOPPED(status));
        a.write_all(&vec![b' '; trailing]).unwrap();
        drop(a);
        let b = TcpStream::connect(mock.addr).unwrap();
        // SAFETY: resume the same stopped child.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);

        assert_eq!(mock.recv("control_close")["connection_id"], aid);
        let bid = mock.recv("control_open")["connection_id"].clone();
        assert_ne!(aid, bid);
        drop(b);
        assert_eq!(mock.recv("control_close")["connection_id"], bid);
    }
    mock.shutdown();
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
        r#"{"op":"update","source_id":"front","long_edge_px":1}"#,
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
    writeln!(b, r#"{{"op":"update","source_id":"front","fps":10}}"#).unwrap();
    mock.send(&success(&mock.recv("command"), 30));
    assert_eq!(read(&b)["error"], "invalid_result");
    drop(b);
    mock.recv("control_close");
    mock.quiet();
    mock.shutdown();
}

#[test]
fn audit_commands_validate_each_reply_and_hide_private_fields() {
    let mock = Mock::launch();
    let (mut tcp, id) = mock.client();
    let snapshot = |version, revision| {
        json!({"ok":true,"list_version":version,
        "audits":[{"audit_id":"A","revision":revision}]})
    };
    for (cmd, expected) in [
        (
            json!({"op":"audit_add","audit_id":"A","prompt":"점검하세요."}),
            snapshot(1, 1),
        ),
        (json!({"op":"audit_list"}), snapshot(1, 1)),
        (
            json!({"op":"audit_update","audit_id":"A","revision":1,"prompt":"두 번째 검사"}),
            snapshot(2, 2),
        ),
        (
            json!({"op":"audit_reorder","list_version":2,"order":["A"]}),
            snapshot(3, 2),
        ),
        (
            json!({"op":"audit_delete","audit_id":"A","revision":2}),
            json!({"ok":true,"list_version":4,"audits":[]}),
        ),
        (
            json!({"op":"audit_queue_clear"}),
            json!({"ok":true,"cleared_frames":2}),
        ),
        (
            json!({"op":"audit_queue_clear"}),
            json!({"ok":false,"error":"spool_cleanup_failed","cleared_frames":1}),
        ),
        (
            json!({"op":"audit_pause"}),
            json!({"ok":true,"paused":true}),
        ),
        (
            json!({"op":"audit_resume"}),
            json!({"ok":true,"paused":false}),
        ),
    ] {
        writeln!(tcp, "{cmd}").unwrap();
        let req = mock.recv("command");
        assert_eq!(req["connection_id"], id);
        assert_eq!(req["audit"], cmd);
        assert!(req.get("op").is_none() && req.get("source_id").is_none());
        let mut reply = response(&req, None);
        reply
            .as_object_mut()
            .unwrap()
            .extend(expected.as_object().unwrap().clone());
        reply["prompt"] = json!("private");
        reply["management_id"] = json!("private");
        mock.send(&reply);
        assert_eq!(read(&tcp), expected);
    }

    for (op, bad) in [
        ("audit_pause", json!({"paused":false})),
        ("audit_resume", json!({"paused":true})),
        ("audit_queue_clear", json!({"cleared_frames":-1})),
        (
            "audit_list",
            json!({"list_version":2,"audits":[{"audit_id":"A","revision":1,"prompt":"private"}]}),
        ),
    ] {
        writeln!(tcp, "{}", json!({"op":op})).unwrap();
        let mut msg = response(&mock.recv("command"), None);
        msg.as_object_mut()
            .unwrap()
            .extend(bad.as_object().unwrap().clone());
        mock.send(&msg);
        assert_eq!(read(&tcp), json!({"ok":false,"error":"invalid_result"}));
    }
    drop(tcp);
    mock.recv("control_close");
    mock.shutdown();
}

#[test]
fn audit_rejects_mixed_duplicate_and_oversized_fields_before_ipc() {
    let mock = Mock::launch();
    let (mut tcp, _) = mock.client();
    for line in [
        r#"{"op":"audit_list","op":"audit_queue_clear"}"#,
        r#"{"op":"audit_list","source_id":"front"}"#,
        r#"{"op":"audit_queue_clear","audit_id":"A"}"#,
        r#"{"op":"audit_queue_clear","source_id":"front"}"#,
        r#"{"op":"audit_pause","source_id":"front"}"#,
        r#"{"op":"audit_resume","paused":false}"#,
        r#"{"op":"audit_add","audit_id":"A","prompt":" "}"#,
        r#"{"op":"audit_add","audit_id":"A","prompt":"p","prompt":"q"}"#,
        r#"{"op":"audit_update","audit_id":"A","prompt":"p"}"#,
        r#"{"op":"audit_update","audit_id":"A","revision":1.5,"prompt":"p"}"#,
        r#"{"op":"audit_delete","audit_id":"A","revision":-1}"#,
        r#"{"op":"audit_reorder","list_version":0,"order":["A","A"]}"#,
        r#"{"op":"start","source_id":"front","prompt":"p"}"#,
    ] {
        writeln!(tcp, "{line}").unwrap();
        assert_eq!(read(&tcp)["ok"], false, "{line}");
    }
    let add = |prompt| json!({"op":"audit_add","audit_id":"A","prompt":prompt});
    for prompt in [
        "한".repeat(MAX_PROMPT_BYTES / 3 + 1),
        "\"".repeat(MAX_PROMPT_BYTES / 2),
    ] {
        writeln!(tcp, "{}", add(prompt)).unwrap();
        assert_eq!(read(&tcp)["error"], "prompt_too_long");
    }
    let cmd = add("한".repeat((MAX_PROMPT_BYTES - 2) / 3));
    let mut line = cmd.to_string().into_bytes();
    line.resize(MAX_CONTROL_LINE - 1, b' ');
    tcp.write_all(&line).unwrap();
    mock.quiet();
    tcp.write_all(b"\n").unwrap();
    let req = mock.recv("command");
    assert_eq!(req["audit"], cmd);
    mock.send(&response(&req, Some("busy")));
    assert_eq!(read(&tcp), json!({"ok":false,"error":"busy"}));

    line.push(b' ');
    line.extend_from_slice(b"{\"op\":\"audit_queue_clear\"}\n");
    tcp.write_all(&line).unwrap();
    assert_eq!(read(&tcp)["error"], "request_too_long");
    mock.recv("control_close");
    mock.quiet();
    mock.shutdown();
}
