use gate_ipc::{Buffer, Listener, Packet, Role, Socket, image, matches_response, response};
use serde_json::{Value, json};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(3);
const QUIET: Duration = Duration::from_millis(120);
const YAML: &str = "version: 1\naudit:\n  id: door\n  revision: 3\n  prompt: 'test-only prompt'\n";
const VALID: &str = r#"{"verdict":"pass","reason":"door is closed"}"#;

fn launch(root: &Path, settings: &[(&str, &str)]) -> (Child, Socket, Value) {
    let (management, child) = Socket::pair().unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_gate-audit"))
        .stdin(child.into_stdio())
        .stderr(Stdio::piped())
        .env_clear()
        .env("GATE_CONFIG_DIR", root)
        .env("AUDIT_SPOOL_DIR", root.join("spool"))
        .envs(settings.iter().copied())
        .spawn()
        .unwrap();
    management.set_read_timeout(Some(LIMIT)).unwrap();
    let config = json!({"type":"configure","source_id":"front","listen":root.join("in"),"vlm_socket":root.join("vlm"),"storage_socket":root.join("store")});
    management.send_msg(&config).unwrap();
    let ack = management.recv().unwrap().msg;
    assert!(matches_response(&config, &ack));
    (child, management, ack)
}

fn root() -> PathBuf {
    let path = env::temp_dir().join(format!(
        "audit-{}-{}",
        std::process::id(),
        gate_ipc::monotonic_ns()
    ));
    fs::create_dir(&path).unwrap();
    fs::write(path.join("audit.yaml"), YAML).unwrap();
    path
}

struct Harness {
    path: PathBuf,
    child: Child,
    management: Socket,
    vlm: Listener,
    storage: Listener,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn accept(listener: &Listener, wait: Duration) -> Option<Socket> {
    let start = Instant::now();
    while start.elapsed() < wait {
        match listener.accept() {
            Ok(s) => {
                s.set_read_timeout(Some(LIMIT)).unwrap();
                return Some(s);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(4))
            }
            Err(e) => panic!("{e}"),
        }
    }
    None
}

fn reply(msg: &Value, text: &str) -> Value {
    let mut answer = response(msg, None);
    answer["text"] = json!(text);
    answer
}

impl Harness {
    fn start(settings: &[(&str, &str)]) -> Self {
        let path = root();
        let vlm = Listener::bind(path.join("vlm")).unwrap();
        let storage = Listener::bind(path.join("store")).unwrap();
        vlm.set_nonblocking(true).unwrap();
        storage.set_nonblocking(true).unwrap();
        let (child, management, ready) = launch(&path, settings);
        assert_eq!(ready["ok"], true);
        Self {
            path,
            child,
            management,
            vlm,
            storage,
        }
    }

    fn shutdown(&mut self) {
        let start = Instant::now();
        let request = json!({"type":"shutdown"});
        self.management.send_msg(&request).unwrap();
        assert!(matches_response(
            &request,
            &self.management.recv().unwrap().msg
        ));
        assert!(self.child.wait().unwrap().success());
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(!self.path.join("in").exists());
        let mut logs = String::new();
        io::Read::read_to_string(&mut self.child.stderr.take().unwrap(), &mut logs).unwrap();
        assert!(!logs.contains("test-only prompt"));
        assert!(!logs.contains("door is closed"));
    }

    fn spool(&self) -> Vec<PathBuf> {
        fs::read_dir(self.path.join("spool"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect()
    }

    fn register(&self, source: &str, session: u64, id: u64) -> Value {
        let msg = json!({"type":"enqueue","source_id":source,"session_id":session.to_string(),
            "frame_id":id,"pts_ns":id*100,"original":image(16,8,50),"inference":image(16,8,48)});
        let original = Buffer::new(&msg, Role::Original, &[id as u8; 400]).unwrap();
        let small = Buffer::new(&msg, Role::Inference, &[100 + id as u8; 384]).unwrap();
        let socket = Socket::connect(self.path.join("in")).unwrap();
        socket.set_read_timeout(Some(LIMIT)).unwrap();
        socket.send(&msg, &[&original, &small]).unwrap();
        let ack = socket.recv().unwrap().msg;
        assert!(matches_response(&msg, &ack));
        ack
    }

    fn enqueue(&self, id: u64) -> Value {
        let ack = self.register("front", 7, id);
        assert_eq!(ack["ok"], true, "{ack}");
        ack
    }

    fn infer(&self, ack: &Value) -> (Socket, Value) {
        let s = accept(&self.vlm, LIMIT).expect("missing infer");
        let p = s.recv().unwrap();
        let id = ack["frame_id"].as_u64().unwrap();
        assert_eq!(p.msg["type"], "infer");
        for key in ["source_id", "session_id", "frame_id", "request_id"] {
            assert_eq!(p.msg[key], ack[key]);
        }
        assert_eq!(p.msg["prompt"], "test-only prompt");
        assert_eq!(p.msg["pts_ns"], id * 100);
        assert_eq!(p.msg["stride_bytes"], 48);
        assert_eq!(p.buffers[0].bytes(), &[100 + id as u8; 384]);
        (s, p.msg)
    }

    fn stored(&self, ack: &Value) -> (Socket, Packet) {
        let s = accept(&self.storage, LIMIT).expect("missing store");
        let p = s.recv().unwrap();
        let id = ack["frame_id"].as_u64().unwrap();
        assert_eq!(p.msg["type"], "store");
        for key in ["source_id", "session_id", "frame_id", "request_id"] {
            assert_eq!(p.msg[key], ack[key]);
        }
        assert_eq!(p.msg["audit_id"], "door");
        assert_eq!(p.msg["revision"], 3);
        assert_eq!(p.msg["status"], "ok");
        assert_eq!(p.msg["pts_ns"], id * 100);
        assert_eq!(p.msg["stride_bytes"], 50);
        assert_eq!(p.buffers[0].bytes(), &[id as u8; 400]);
        assert!(p.msg.get("prompt").is_none());
        (s, p)
    }
}

#[test]
fn memory_and_disk_keep_fifo_while_newest_is_rejected() {
    let mut h = Harness::start(&[
        ("AUDIT_QUEUE_MAX_ITEMS", "2"),
        ("AUDIT_QUEUE_MEMORY_BYTES", "1800"),
    ]);
    assert_eq!(h.register("wrong", 1, 3)["error"], "wrong_source");
    let (a, m) = h.infer(&h.enqueue(1));
    assert_eq!(m["timeout_seconds"], 30);
    let b = h.enqueue(2);
    assert!(h.spool().is_empty());
    let c = h.register("front", 8, 0);
    assert_eq!(c["ok"], true);
    assert_eq!(h.spool().len(), 1);
    assert_eq!(h.register("front", 8, 1)["error"], "queue_full");
    assert!(accept(&h.vlm, QUIET).is_none());
    a.send_msg(&response(&m, Some("http_error"))).unwrap();
    let (b_vlm, b_msg) = h.infer(&b);
    let d = h.register("front", 8, 2);
    assert_eq!(d["ok"], true);
    assert_eq!(h.spool().len(), 1);
    b_vlm.send_msg(&reply(&b_msg, VALID)).unwrap();
    let (store, stored) = h.stored(&b);
    let (c_vlm, c_msg) = h.infer(&c);
    assert!(h.spool().is_empty());
    c_vlm
        .send_msg(&reply(&c_msg, r#"{"verdict":"fail","reason":"open"}"#))
        .unwrap();
    let (second, p) = h.stored(&c);
    assert_eq!(p.msg["verdict"], "fail");
    store
        .send_msg(&response(&stored.msg, Some("write_error")))
        .unwrap();
    second.send_msg(&response(&p.msg, None)).unwrap();
    let _busy = h.infer(&d);
    h.shutdown();
}

#[test]
fn timeout_ignores_late_result_and_slow_storage_does_not_block() {
    let mut h = Harness::start(&[("VLM_TIMEOUT_SECONDS", "1")]);
    let (a, first) = h.infer(&h.enqueue(1));
    assert_eq!(first["timeout_seconds"], 1);
    let b = h.enqueue(2);
    let c = h.enqueue(3);
    let (second, m) = h.infer(&b);
    let _ = a.send_msg(&reply(&first, VALID));
    second.send_msg(&reply(&first, VALID)).unwrap();
    second.send_msg(&reply(&m, VALID)).unwrap();
    let (_slow, p) = h.stored(&b);
    assert_eq!(p.msg["reason"], "door is closed");
    let _busy = h.infer(&c);
    assert!(accept(&h.storage, QUIET).is_none());
    h.shutdown();
}

#[test]
fn invalid_verdicts_are_never_stored() {
    let mut h = Harness::start(&[]);
    for (index, text) in [
        r#"{"verdict":"unknown","reason":"occlusion"}"#,
        r#"{"verdict":"pass","reason":"    "}"#,
        r#"{"verdict":"fail","reason":"one","reason":"two"}"#,
        r#"{"verdict":"pass","reason":"x","path":"/tmp"}"#,
        r#"{"verdict":"pass","reason":"x"}{}"#,
    ]
    .into_iter()
    .enumerate()
    {
        let ack = h.enqueue(index as u64);
        let (s, msg) = h.infer(&ack);
        s.send_msg(&reply(&msg, text)).unwrap();
        if index == 0 {
            let (socket, p) = h.stored(&ack);
            assert_eq!(p.msg["verdict"], "unknown");
            socket.send_msg(&response(&p.msg, None)).unwrap();
        }
    }
    let _busy = h.infer(&h.enqueue(9));
    assert!(accept(&h.storage, QUIET).is_none());
    h.shutdown();
}

#[test]
fn spool_write_error_corruption_byte_limit_and_shutdown_release_capacity() {
    let mut h = Harness::start(&[
        ("AUDIT_QUEUE_MEMORY_BYTES", "1"),
        ("AUDIT_QUEUE_MAX_BYTES", "1800"),
    ]);
    let (s, _) = h.infer(&h.enqueue(1));
    let dir = h.path.join("spool");
    fs::remove_dir(&dir).unwrap();
    assert_eq!(h.register("front", 7, 2)["error"], "spool_write_failed");
    fs::create_dir(&dir).unwrap();
    h.enqueue(3);
    assert_eq!(h.register("front", 7, 4)["error"], "queue_full");
    let file = h.spool().pop().unwrap();
    let mut bytes = fs::read(&file).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(file, bytes).unwrap();
    drop(s);
    let start = Instant::now();
    while !h.spool().is_empty() {
        assert!(start.elapsed() < LIMIT);
        thread::sleep(Duration::from_millis(5));
    }
    let _busy = h.infer(&h.enqueue(5));
    h.enqueue(6);
    assert_eq!(h.spool().len(), 1);
    h.shutdown();
    assert!(h.spool().is_empty());
}

#[test]
fn restart_removes_only_spooled_records() {
    let settings = [("AUDIT_QUEUE_MEMORY_BYTES", "1")];
    let mut h = Harness::start(&settings);
    let _busy = h.infer(&h.enqueue(1));
    h.enqueue(2);
    h.enqueue(3);
    h.child.kill().unwrap();
    h.child.wait().unwrap();
    let files = h.spool();
    assert_eq!(files.len(), 2);
    fs::write(&files[0], b"partial").unwrap();
    let foreign = h.path.join("spool").join("unrelated.pending");
    let stored = h.path.join("image.webp");
    for path in [&foreign, &stored] {
        fs::write(path, b"keep").unwrap();
    }
    let (child, management, ack) = launch(&h.path, &settings);
    h.child = child;
    h.management = management;
    assert_eq!(ack["ok"], true);
    assert_eq!(h.spool(), vec![foreign]);
    assert_eq!(fs::read(stored).unwrap(), b"keep");
    let _busy = h.infer(&h.enqueue(4));
    assert!(accept(&h.storage, QUIET).is_none());
    h.shutdown();
}

#[test]
fn bad_configuration_cannot_start_audit() {
    let path = root();
    for settings in [
        vec![("AUDIT_QUEUE_MAX_ITEMS", "0")],
        vec![("AUDIT_QUEUE_MAX_BYTES", "-1")],
        vec![
            ("AUDIT_QUEUE_MEMORY_BYTES", "2"),
            ("AUDIT_QUEUE_MAX_BYTES", "1"),
        ],
        vec![("VLM_TIMEOUT_SECONDS", "zero")],
        vec![],
    ] {
        if settings.is_empty() {
            fs::write(path.join("audit.yaml"), format!("{YAML}  prompt: another")).unwrap();
        }
        let (child, _, ack) = launch(&path, &settings);
        assert_eq!(ack["ok"], false);
        let output = child.wait_with_output().unwrap();
        assert!(!output.status.success());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("test-only prompt"));
    }
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn slow_storage_is_bounded_until_a_matching_ack_releases_capacity() {
    let mut h = Harness::start(&[]);
    let mut busy = Vec::new();
    for id in 1..=8 {
        let ack = h.enqueue(id);
        let (s, m) = h.infer(&ack);
        s.send_msg(&reply(&m, VALID)).unwrap();
        busy.push(h.stored(&ack));
    }
    let (first, p) = &busy[0];
    let mut wrong = response(&p.msg, None);
    wrong["frame_id"] = json!(100);
    first.send_msg(&wrong).unwrap();
    let (s, m) = h.infer(&h.enqueue(9));
    s.send_msg(&reply(&m, VALID)).unwrap();
    assert!(accept(&h.storage, QUIET).is_none());
    first.send_msg(&response(&p.msg, None)).unwrap();
    let ack = h.enqueue(10);
    let (s, m) = h.infer(&ack);
    s.send_msg(&reply(&m, VALID)).unwrap();
    let (storage, packet) = h.stored(&ack);
    storage.send_msg(&response(&packet.msg, None)).unwrap();
    drop(busy);
    h.shutdown();
}

#[test]
fn shutdown_finishes_in_flight_work_without_starting_another_inference() {
    let mut h = Harness::start(&[("AUDIT_QUEUE_MEMORY_BYTES", "1")]);
    let ack = h.enqueue(1);
    let (s, m) = h.infer(&ack);
    h.enqueue(2);
    let shutdown = json!({"type":"shutdown"});
    h.management.send_msg(&shutdown).unwrap();
    thread::sleep(Duration::from_millis(60));
    s.send_msg(&reply(&m, VALID)).unwrap();
    let (storage, packet) = h.stored(&ack);
    storage.send_msg(&response(&packet.msg, None)).unwrap();
    assert!(matches_response(
        &shutdown,
        &h.management.recv().unwrap().msg
    ));
    assert!(h.child.wait().unwrap().success());
    assert!(h.spool().is_empty());
    assert!(accept(&h.vlm, QUIET).is_none());
}
