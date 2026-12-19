use gate_ipc::{Buffer, Listener, Packet, Role, Socket, image, matches_response, response};
use serde_json::{Value, json};
use std::{
    env, fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(3);
const QUIET: Duration = Duration::from_millis(120);
const YAML: &str = "version: 1\naudit:\n  id: door\n  revision: 3\n  prompt: 'test-only prompt'\n";
const VALID: &str = r#"{"verdict":"pass","reason":"door is closed"}"#;
// Frames 101–103 arrive just before KST midnight.
const RECEIVED_MS: u64 = 1_797_605_999_890;

fn launch(root: &Path, settings: &[(&str, &str)]) -> (Child, Socket, Value) {
    let (management, child) = Socket::pair().unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_gate-audit"))
        .stdin(child.into_stdio())
        .stderr(Stdio::piped())
        .env_clear()
        .env("GATE_CONFIG_DIR", root)
        .env("AUDIT_SPOOL_DIR", root.join("spool"))
        .env("AUDIT_STATE_DIR", root.join("state"))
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

fn pass((socket, msg): (Socket, Value)) {
    socket.send_msg(&reply(&msg, VALID)).unwrap();
}

fn results(packet: &Packet) -> Vec<Value> {
    serde_json::from_slice(packet.buffers[1].bytes()).unwrap()
}

fn started(socket: &Socket, msg: &Value) {
    assert_eq!(msg["notify_start"], true);
    socket
        .send_msg(&json!({"type":"infer_started","request_id":msg["request_id"]}))
        .unwrap();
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
        assert_eq!(ready["list_version"], 1);
        Self {
            path,
            child,
            management,
            vlm,
            storage,
        }
    }

    fn shutdown(&mut self) {
        let start = self.begin_shutdown();
        self.wait_stopped(start);
    }

    fn begin_shutdown(&self) -> Instant {
        let start = Instant::now();
        self.management
            .send_msg(&json!({"type":"shutdown"}))
            .unwrap();
        // The listener is dropped when the management loop accepts shutdown.
        while self.path.join("in").exists() {
            assert!(start.elapsed() < LIMIT);
            thread::sleep(Duration::from_millis(4));
        }
        start
    }

    fn wait_stopped(&mut self, start: Instant) {
        assert!(matches_response(
            &json!({"type":"shutdown"}),
            &self.management.recv().unwrap().msg
        ));
        assert!(self.child.wait().unwrap().success());
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(!self.path.join("in").exists());
        let mut logs = String::new();
        io::Read::read_to_string(&mut self.child.stderr.take().unwrap(), &mut logs).unwrap();
        assert!(!logs.contains("test-only prompt"));
        assert!(!logs.contains("private prompt"));
        assert!(!logs.contains("door is closed"));
    }

    fn spool(&self) -> Vec<PathBuf> {
        fs::read_dir(self.path.join("spool"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect()
    }

    fn image_fds(&self) -> Vec<u64> {
        let mut inodes = Vec::new();
        for entry in fs::read_dir(format!("/proc/{}/fd", self.child.id())).unwrap() {
            let path = entry.unwrap().path();
            if fs::read_link(&path)
                .is_ok_and(|link| link.to_string_lossy().starts_with("/memfd:vg:"))
            {
                inodes.push(fs::metadata(&path).unwrap().ino());
            }
        }
        inodes.sort_unstable();
        inodes
    }

    fn command(&self, audit: Value) -> Value {
        let request = json!({"type":"audit_command","management_id":gate_ipc::monotonic_ns().to_string(),"audit":audit});
        self.management.send_msg(&request).unwrap();
        let msg = self.management.recv().unwrap().msg;
        assert!(matches_response(&request, &msg));
        assert!(
            msg["audits"]
                .as_array()
                .is_none_or(|items| items.iter().all(|item| item.get("prompt").is_none()))
        );
        msg
    }

    fn apply(&self, audit: Value) -> Value {
        let msg = self.command(audit);
        assert_eq!(msg["ok"], true, "{msg}");
        msg
    }

    fn clear(&self) -> u64 {
        let msg = self.apply(json!({"op":"audit_queue_clear"}));
        assert!(msg.get("list_version").is_none() && msg.get("audits").is_none());
        msg["cleared_frames"].as_u64().unwrap()
    }

    fn set_paused(&self, paused: bool) {
        let op = if paused {
            "audit_pause"
        } else {
            "audit_resume"
        };
        let msg = self.apply(json!({"op":op}));
        assert_eq!(msg["paused"], paused);
        for key in ["list_version", "audits", "cleared_frames"] {
            assert!(msg.get(key).is_none());
        }
    }

    fn rejected_while_paused(&self, session: u64, id: u64) {
        let ack = self.register("front", session, id);
        assert_eq!(ack["ok"], false);
        assert_eq!(ack["error"], "audit_paused");
        assert!(ack.get("request_id").is_none() && ack.get("list_version").is_none());
    }

    fn send_frame(&self, source: &str, session: u64, id: u64) -> (Socket, Value) {
        let msg = json!({"type":"enqueue","source_id":source,"session_id":session.to_string(),
            "selected_ns":gate_ipc::monotonic_ns(),
            "received_at_unix_ms": RECEIVED_MS + id,
            "frame_id":id,"pts_ns":id*100,"original":image(16,8,50),"inference":image(16,8,48)});
        let original = Buffer::new(&msg, Role::Original, &[id as u8; 400]).unwrap();
        let small = Buffer::new(&msg, Role::Inference, &[100 + id as u8; 384]).unwrap();
        let socket = Socket::connect(self.path.join("in")).unwrap();
        socket.set_read_timeout(Some(LIMIT)).unwrap();
        socket.send(&msg, &[&original, &small]).unwrap();
        (socket, msg)
    }

    fn register(&self, source: &str, session: u64, id: u64) -> Value {
        let (socket, msg) = self.send_frame(source, session, id);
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
        self.infer_for(ack, 1, "test-only prompt")
    }

    fn infer_for(&self, ack: &Value, call: usize, prompt: &str) -> (Socket, Value) {
        let s = accept(&self.vlm, LIMIT).expect("missing infer");
        let p = s.recv().unwrap();
        let id = ack["frame_id"].as_u64().unwrap();
        assert_eq!(p.msg["type"], "infer");
        for key in ["source_id", "session_id", "frame_id"] {
            assert_eq!(p.msg[key], ack[key]);
        }
        let base = ack["request_id"].as_str().unwrap();
        let request_id = if call == 1 {
            base.to_owned()
        } else {
            format!("{base}-{call}")
        };
        assert_eq!(p.msg["request_id"], request_id);
        assert_eq!(p.msg["prompt"], prompt);
        assert_eq!(p.msg["pts_ns"], id * 100);
        assert_eq!(p.msg["stride_bytes"], 48);
        assert_eq!(p.buffers[0].bytes(), &[100 + id as u8; 384]);
        started(&s, &p.msg);
        (s, p.msg)
    }

    fn stored(&self, ack: &Value) -> (Socket, Packet) {
        self.stored_for(ack, &[(1, "door", 3)])
    }

    fn stored_for(&self, ack: &Value, expected: &[(usize, &str, u64)]) -> (Socket, Packet) {
        let s = accept(&self.storage, LIMIT).expect("missing store");
        let p = s.recv().unwrap();
        let id = ack["frame_id"].as_u64().unwrap();
        assert_eq!(p.msg["type"], "store");
        for key in ["source_id", "session_id", "frame_id", "request_id"] {
            assert_eq!(p.msg[key], ack[key]);
        }
        assert_eq!(p.msg["received_at_unix_ms"], RECEIVED_MS + id);
        assert_eq!(p.msg["pts_ns"], id * 100);
        assert_eq!(p.msg["stride_bytes"], 50);
        assert_eq!(p.buffers.len(), 2);
        assert_eq!(p.buffers[0].bytes(), &[id as u8; 400]);
        assert_eq!(p.msg["results_bytes"], p.buffers[1].bytes().len());
        for key in [
            "prompt", "audit_id", "revision", "status", "verdict", "reason", "results",
        ] {
            assert!(p.msg.get(key).is_none(), "unexpected header field {key}");
        }
        let rows = results(&p);
        assert_eq!(rows.len(), expected.len());
        let base = ack["request_id"].as_str().unwrap();
        for (row, &(call, audit_id, revision)) in rows.iter().zip(expected) {
            let request = if call == 1 {
                base.to_owned()
            } else {
                format!("{base}-{call}")
            };
            assert_eq!(row["request_id"], request);
            assert_eq!(row["audit_id"], audit_id);
            assert_eq!(row["revision"], revision);
            assert_eq!(row["status"], "ok");
            assert!(matches!(
                row["verdict"].as_str(),
                Some("pass" | "fail" | "unknown")
            ));
            assert!(!row["reason"].as_str().unwrap().trim().is_empty());
            assert_eq!(row.as_object().unwrap().len(), 6);
        }
        (s, p)
    }

    fn saved(&self, ack: &Value, expected: &[(usize, &str, u64)]) {
        let (socket, packet) = self.stored_for(ack, expected);
        socket.send_msg(&response(&packet.msg, None)).unwrap();
    }

    fn finish(&self, (socket, msg): (Socket, Value), audit_id: &str, revision: u64) {
        socket.send_msg(&reply(&msg, VALID)).unwrap();
        self.saved(&msg, &[(1, audit_id, revision)]);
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
    assert_eq!(results(&p)[0]["verdict"], "fail");
    store
        .send_msg(&response(&stored.msg, Some("write_error")))
        .unwrap();
    second.send_msg(&response(&p.msg, None)).unwrap();
    let _busy = h.infer(&d);
    h.shutdown();
}

#[test]
fn preparation_does_not_shorten_the_http_timeout() {
    let mut h = Harness::start(&[("VLM_TIMEOUT_SECONDS", "1")]);
    let ack = h.enqueue(1);
    let socket = accept(&h.vlm, LIMIT).unwrap();
    let query = socket.recv().unwrap().msg;
    assert_eq!(query["request_id"], ack["request_id"]);
    socket
        .send_msg(&json!({"type":"infer_started","request_id":"stale"}))
        .unwrap();
    // Preparation and HTTP together exceed the old IPC watchdog's 1.5s.
    // Only time after the matching start notice counts against the HTTP call.
    thread::sleep(Duration::from_millis(1000));
    started(&socket, &query);
    thread::sleep(Duration::from_millis(750));
    h.finish((socket, query), "door", 3);
    h.shutdown();
}

#[test]
fn full_size_valid_answer_keeps_reason_and_metadata_when_stored() {
    let mut h = Harness::start(&[]);
    let id = "\u{1}".repeat(64);
    h.apply(json!({"op":"audit_delete","audit_id":"door","revision":3}));
    h.apply(json!({"op":"audit_add","audit_id":id,"prompt":"test-only prompt"}));
    let ack = h.enqueue(1);
    let (socket, msg) = h.infer(&ack);
    let answer = |reason: &str| reply(&msg, &json!({"verdict":"pass","reason":reason}).to_string());
    let reason = "x".repeat(gate_ipc::MAX_PACKET - answer("").to_string().len());
    let full = answer(&reason);
    assert_eq!(full.to_string().len(), gate_ipc::MAX_PACKET);
    socket.send_msg(&full).unwrap();
    let (store, packet) = h.stored_for(&ack, &[(1, &id, 1)]);
    assert!(packet.msg.to_string().len() < gate_ipc::MAX_PACKET);
    assert!(packet.buffers[1].bytes().len() > gate_ipc::MAX_PACKET);
    assert_eq!(results(&packet)[0]["reason"], reason);
    store.send_msg(&response(&packet.msg, None)).unwrap();
    h.shutdown();
}

#[test]
fn first_failure_keeps_registration_id_and_all_failures_skip_storage() {
    let mut h = Harness::start(&[]);
    h.apply(json!({"op":"audit_add","audit_id":"B","prompt":"B"}));
    let ack = h.enqueue(1);
    let (s, first) = h.infer(&ack);
    s.send_msg(&response(&first, Some("http_error"))).unwrap();
    let (s, second) = h.infer_for(&ack, 2, "B");
    s.send_msg(&reply(
        &second,
        r#"{"verdict":"unknown","reason":"가려짐"}"#,
    ))
    .unwrap();
    let (store, packet) = h.stored_for(&ack, &[(2, "B", 1)]);
    let rows = results(&packet);
    assert_eq!(rows[0]["verdict"], "unknown");
    assert_eq!(rows[0]["reason"], "가려짐");
    store.send_msg(&response(&packet.msg, None)).unwrap();

    let failed = h.enqueue(2);
    let (s, first) = h.infer(&failed);
    s.send_msg(&reply(&first, "invalid")).unwrap();
    let (s, second) = h.infer_for(&failed, 2, "B");
    s.send_msg(&response(&second, Some("http_error"))).unwrap();
    let next = h.enqueue(3);
    pass(h.infer(&next));
    pass(h.infer_for(&next, 2, "B"));
    h.saved(&next, &[(1, "door", 3), (2, "B", 1)]);
    assert!(accept(&h.storage, QUIET).is_none());
    h.shutdown();
}

#[test]
fn thirty_two_long_answers_share_one_original_and_one_result_buffer() {
    let mut h = Harness::start(&[]);
    let ids: Vec<_> = (2..=gate_ipc::MAX_AUDITS)
        .map(|i| format!("p{i}"))
        .collect();
    for id in &ids {
        h.apply(json!({"op":"audit_add","audit_id":id,"prompt":id}));
    }
    let ack = h.enqueue(1);
    let mut expected = vec![(1, "door", 3)];
    expected.extend(
        ids.iter()
            .enumerate()
            .map(|(i, id)| (i + 2, id.as_str(), 1)),
    );
    let reason = "가".repeat(20_000);
    let text = json!({"verdict":"pass", "reason":reason}).to_string();
    for &(call, id, _) in &expected {
        let prompt = if call == 1 { "test-only prompt" } else { id };
        let (s, query) = h.infer_for(&ack, call, prompt);
        s.send_msg(&reply(&query, &text)).unwrap();
    }
    let (store, packet) = h.stored_for(&ack, &expected);
    assert!(packet.buffers[1].bytes().len() > gate_ipc::MAX_PACKET);
    assert!(results(&packet).iter().all(|row| row["reason"] == reason));
    store.send_msg(&response(&packet.msg, None)).unwrap();
    assert!(accept(&h.storage, QUIET).is_none());
    assert!(h.image_fds().is_empty());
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
    assert_eq!(results(&p)[0]["reason"], "door is closed");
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
            assert_eq!(results(&p)[0]["verdict"], "unknown");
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
    h.apply(json!({"op":"audit_delete","audit_id":"door","revision":3}));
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
    assert_eq!(ack["list_version"], 2);
    assert_eq!(h.spool(), vec![foreign]);
    assert_eq!(fs::read(stored).unwrap(), b"keep");
    assert_eq!(h.register("front", 7, 4)["error"], "no_prompts");
    h.apply(json!({"op":"audit_add","audit_id":"door","prompt":"private prompt"}));
    h.finish(h.infer_for(&h.enqueue(5), 1, "private prompt"), "door", 4);
    assert!(accept(&h.storage, QUIET).is_none());
    h.shutdown();
}

#[test]
fn bad_configuration_cannot_start_audit() {
    let path = root();
    let state = path.join("state");
    let nested = path.join("spool/subdir");
    for settings in [
        vec![("AUDIT_QUEUE_MAX_ITEMS", "0")],
        vec![("AUDIT_QUEUE_MAX_BYTES", "-1")],
        vec![
            ("AUDIT_QUEUE_MEMORY_BYTES", "2"),
            ("AUDIT_QUEUE_MAX_BYTES", "1"),
        ],
        vec![("VLM_TIMEOUT_SECONDS", "zero")],
        vec![("AUDIT_STATE_DIR", "")],
        vec![("AUDIT_STATE_DIR", nested.to_str().unwrap())],
        vec![("AUDIT_STORAGE_DIR", state.to_str().unwrap())],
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
fn save_failure_leaves_list_and_frame_registration_unchanged() {
    let mut h = Harness::start(&[]);
    fs::write(h.path.join("state"), b"cannot create a directory").unwrap();
    let rejected = h.command(
        json!({"op":"audit_update","audit_id":"door","revision":3,"prompt":"private prompt"}),
    );
    assert_eq!(rejected["ok"], false);
    assert_eq!(rejected["error"], "state_write_failed");
    let list = h.apply(json!({"op":"audit_list"}));
    assert_eq!(list["list_version"], 1);
    assert_eq!(list["audits"], json!([{"audit_id":"door","revision":3}]));
    h.finish(h.infer(&h.enqueue(1)), "door", 3);
    h.shutdown();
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
fn shutdown_stores_completed_frame_once_even_if_last_call_fails() {
    for fail_last in [false, true] {
        let mut h = Harness::start(&[]);
        if fail_last {
            h.apply(json!({"op":"audit_add","audit_id":"B","prompt":"private prompt"}));
        }
        let ack = h.enqueue(1);
        let (socket, request) = if fail_last {
            pass(h.infer(&ack));
            h.infer_for(&ack, 2, "private prompt")
        } else {
            h.infer(&ack)
        };
        h.enqueue(2);
        let start = h.begin_shutdown();
        thread::sleep(Duration::from_millis(80));
        if fail_last {
            socket
                .send_msg(&response(&request, Some("http_error")))
                .unwrap();
        } else {
            pass((socket, request));
        }
        h.saved(&ack, &[(1, "door", 3)]);
        h.wait_stopped(start);
        assert!(accept(&h.storage, QUIET).is_none());
        assert!(accept(&h.vlm, QUIET).is_none());
    }
}

#[test]
fn shutdown_during_first_call_does_not_start_second_or_store_partial_results() {
    let mut h = Harness::start(&[]);
    h.apply(json!({"op":"audit_add","audit_id":"B","prompt":"private prompt"}));
    let active = h.infer(&h.enqueue(1));
    let start = h.begin_shutdown();
    thread::sleep(Duration::from_millis(80));
    pass(active);
    h.wait_stopped(start);
    assert!(accept(&h.storage, QUIET).is_none());
    assert!(accept(&h.vlm, QUIET).is_none());
}

#[test]
fn shutdown_drops_partial_results_and_does_not_start_another_inference() {
    let mut h = Harness::start(&[("AUDIT_QUEUE_MEMORY_BYTES", "1")]);
    h.apply(json!({"op":"audit_add","audit_id":"B","prompt":"private prompt"}));
    let ack = h.enqueue(1);
    pass(h.infer(&ack));
    let _active = h.infer_for(&ack, 2, "private prompt");
    h.enqueue(2);
    h.shutdown();
    assert!(h.spool().is_empty());
    assert!(accept(&h.storage, QUIET).is_none());
    assert!(accept(&h.vlm, QUIET).is_none());
}

#[test]
fn all_calls_use_snapshot_from_registration_across_memory_disk_and_empty_catalog() {
    let mut h = Harness::start(&[("AUDIT_QUEUE_MEMORY_BYTES", "1800")]);
    let b = "private prompt B";
    let changed = "private prompt 문이 닫혀 있니?";
    let list = h.apply(json!({"op":"audit_add","audit_id":"B","prompt":b}));
    assert_eq!(list["list_version"], 2);
    assert_eq!(
        list["audits"],
        json!([{"audit_id":"door","revision":3},{"audit_id":"B","revision":1}])
    );
    let a = h.enqueue(101);
    let active = h.infer(&a);
    let memory = h.enqueue(102);
    assert_eq!(a["list_version"], 2);
    assert_eq!(memory["list_version"], 2);
    assert!(h.spool().is_empty());
    h.apply(json!({"op":"audit_update","audit_id":"door","revision":3,"prompt":changed}));
    h.apply(json!({"op":"audit_reorder","list_version":3,"order":["B","door"]}));
    let disk = h.enqueue(103);
    assert_eq!(disk["list_version"], 4);
    assert_eq!(h.spool().len(), 1);
    h.apply(json!({"op":"audit_delete","audit_id":"door","revision":4}));
    let list = h.apply(json!({"op":"audit_delete","audit_id":"B","revision":1}));
    assert_eq!(list["audits"], json!([]));
    let rejected = h.register("front", 7, 104);
    assert_eq!(rejected["error"], "no_prompts");
    assert!(rejected.get("list_version").is_none());
    assert!(accept(&h.vlm, QUIET).is_none());

    let original_list = [(1, "door", 3), (2, "B", 1)];
    pass(active);
    pass(h.infer_for(&a, 2, b));
    h.saved(&a, &original_list);
    pass(h.infer(&memory));
    pass(h.infer_for(&memory, 2, b));
    h.saved(&memory, &original_list);
    pass(h.infer_for(&disk, 1, b));
    assert!(h.spool().is_empty());
    pass(h.infer_for(&disk, 2, changed));
    h.saved(&disk, &[(1, "B", 1), (2, "door", 4)]);
    assert!(accept(&h.vlm, QUIET).is_none());
    h.apply(json!({"op":"audit_add","audit_id":"door","prompt":changed}));
    let resumed = h.enqueue(105);
    assert_eq!(resumed["list_version"], 7);
    h.finish(h.infer_for(&resumed, 1, changed), "door", 5);
    h.shutdown();
}

#[test]
fn pause_drains_memory_and_disk_with_their_prompts_but_releases_new_frames() {
    let mut h = Harness::start(&[("AUDIT_QUEUE_MEMORY_BYTES", "1800")]);
    let b = "private prompt B";
    h.apply(json!({"op":"audit_add","audit_id":"B","prompt":b}));
    let first = h.enqueue(101);
    let active = h.infer(&first);
    let memory = h.enqueue(102);
    assert!(h.spool().is_empty());
    let disk = h.enqueue(103);
    let files = h.spool();
    let fds = h.image_fds();
    assert_eq!(files.len(), 1);
    assert_eq!(fds.len(), 4);
    h.set_paused(true);
    h.rejected_while_paused(7, 104);
    assert_eq!(h.spool(), files);
    assert_eq!(h.image_fds(), fds);
    assert_eq!(h.apply(json!({"op":"audit_list"}))["list_version"], 2);
    h.apply(json!({"op":"audit_delete","audit_id":"B","revision":1}));
    h.rejected_while_paused(8, 1);
    assert!(accept(&h.vlm, QUIET).is_none());

    let expected = [(1, "door", 3), (2, "B", 1)];
    pass(active);
    pass(h.infer_for(&first, 2, b));
    h.saved(&first, &expected);
    for ack in [memory, disk] {
        pass(h.infer(&ack));
        pass(h.infer_for(&ack, 2, b));
        h.saved(&ack, &expected);
    }
    assert!(h.spool().is_empty());
    h.rejected_while_paused(8, 2);
    assert!(h.image_fds().is_empty());
    h.set_paused(false);
    let after = h.register("front", 8, 3);
    assert_eq!(after["list_version"], 3);
    h.finish(h.infer(&after), "door", 3);
    assert!(accept(&h.vlm, QUIET).is_none());
    h.shutdown();
}

#[test]
fn clear_and_repeated_commands_preserve_pause_and_resume_obeys_existing_limits() {
    let mut h = Harness::start(&[
        ("AUDIT_QUEUE_MAX_ITEMS", "2"),
        ("AUDIT_QUEUE_MEMORY_BYTES", "1"),
    ]);
    let active = h.infer(&h.enqueue(1));
    h.enqueue(2);
    h.set_paused(true);
    assert_eq!(h.clear(), 1);
    assert!(h.spool().is_empty());
    h.rejected_while_paused(7, 3);
    h.set_paused(true);
    h.apply(json!({"op":"audit_delete","audit_id":"door","revision":3}));
    h.rejected_while_paused(7, 4);
    h.set_paused(false);
    h.set_paused(false);
    assert_eq!(h.register("front", 7, 5)["error"], "no_prompts");
    h.apply(json!({"op":"audit_add","audit_id":"door","prompt":"test-only prompt"}));
    let earlier = h.enqueue(6);
    h.set_paused(true);
    h.rejected_while_paused(7, 7);
    h.set_paused(false);
    let later = h.enqueue(8);
    assert_eq!(h.register("front", 7, 9)["error"], "queue_full");
    h.finish(active, "door", 3);
    h.finish(h.infer(&earlier), "door", 4);
    h.finish(h.infer(&later), "door", 4);
    assert!(accept(&h.vlm, QUIET).is_none());
    h.shutdown();
}

#[test]
fn resume_rejects_delayed_selections_and_repeated_resume_keeps_the_same_cutoff() {
    let mut h = Harness::start(&[("AUDIT_QUEUE_MEMORY_BYTES", "1")]);
    let active = h.infer(&h.enqueue(1));
    let fds = h.image_fds();
    h.set_paused(true);

    // Hold the first connection open so neither enqueue can be read until
    // both management commands have been applied.
    let hold = Socket::connect(h.path.join("in")).unwrap();
    let (before, old) = h.send_frame("front", 7, 2);
    h.set_paused(false);
    let (after, new) = h.send_frame("front", 7, 3);
    h.set_paused(false);
    drop(hold);

    let rejected = before.recv().unwrap().msg;
    assert!(matches_response(&old, &rejected));
    assert_eq!(rejected["error"], "audit_paused");
    assert!(rejected.get("request_id").is_none());
    assert!(h.spool().is_empty());
    assert_eq!(h.image_fds(), fds);
    drop(before);

    let accepted = after.recv().unwrap().msg;
    assert!(matches_response(&new, &accepted));
    assert_eq!(accepted["ok"], true);
    assert_eq!(h.spool().len(), 1);
    h.finish(active, "door", 3);
    h.finish(h.infer(&accepted), "door", 3);
    h.shutdown();
}

#[test]
fn racing_registration_and_pause_or_resume_process_only_accepted_frames_in_order() {
    let mut h = Harness::start(&[]);
    let active = h.infer(&h.enqueue(1));
    let mut accepted = vec![h.enqueue(2)];
    for id in 3..11 {
        // Registration can beat a pause, but a frame selected while paused
        // cannot be admitted even if the resume is processed first.
        let (socket, msg) = h.send_frame("front", 7, id);
        let paused = id % 2 == 1;
        h.set_paused(paused);
        let ack = socket.recv().unwrap().msg;
        assert!(matches_response(&msg, &ack));
        if ack["ok"] == true {
            assert!(paused, "pre-resume selection was registered");
            accepted.push(ack);
        } else {
            assert_eq!(ack["error"], "audit_paused");
        }
        drop(socket);
        if paused {
            h.rejected_while_paused(7, id + 20);
        } else {
            accepted.push(h.enqueue(id + 20));
        }
    }
    h.finish(active, "door", 3);
    for ack in accepted {
        h.finish(h.infer(&ack), "door", 3);
    }
    assert!(accept(&h.vlm, QUIET).is_none());
    h.shutdown();
}

#[test]
fn clear_detaches_only_waiting_frames_and_keeps_the_active_fd_pair() {
    let mut h = Harness::start(&[
        ("AUDIT_QUEUE_MAX_ITEMS", "2"),
        ("AUDIT_QUEUE_MAX_BYTES", "3600"),
        ("AUDIT_QUEUE_MEMORY_BYTES", "1800"),
    ]);
    let b = "private prompt B";
    let c = "private prompt C";
    h.apply(json!({"op":"audit_add","audit_id":"B","prompt":b}));
    let before = h.apply(json!({"op":"audit_add","audit_id":"C","prompt":c}));
    let a = h.enqueue(101);
    let (first, query) = h.infer(&a);
    let active = h.image_fds();
    assert_eq!(active.len(), 2);
    first.send_msg(&reply(&query, VALID)).unwrap();
    let second = h.infer_for(&a, 2, b);
    assert_eq!(h.image_fds(), active);
    h.enqueue(102);
    assert!(h.spool().is_empty());
    h.enqueue(103);
    assert_eq!(h.spool().len(), 1);
    assert_eq!(h.image_fds().len(), 4);
    assert_eq!(h.register("front", 7, 104)["error"], "queue_full");
    // A startup sweep would mistakenly remove this unqueued, matching name.
    let other = h.path.join("spool/gate-audit-req-100-100.pending");
    fs::write(&other, b"keep").unwrap();
    assert_eq!(h.clear(), 2);
    assert_eq!(h.image_fds(), active);
    assert_eq!(h.spool(), vec![other.clone()]);
    assert_eq!(fs::read(&other).unwrap(), b"keep");
    assert_eq!(h.clear(), 0);
    assert_eq!(h.clear(), 0);
    let after = h.apply(json!({"op":"audit_list"}));
    for key in ["list_version", "audits"] {
        assert_eq!(after[key], before[key]);
    }
    assert!(accept(&h.vlm, QUIET).is_none());
    assert!(accept(&h.storage, QUIET).is_none());
    let d = h.enqueue(104);
    assert_eq!(h.spool(), vec![other]);
    let expected = [(1, "door", 3), (2, "B", 1), (3, "C", 1)];
    pass(second);
    pass(h.infer_for(&a, 3, c));
    let (store, handed_off) = h.stored_for(&a, &expected);
    let next = h.infer(&d);
    assert_eq!(h.clear(), 0);
    store.send_msg(&response(&handed_off.msg, None)).unwrap();
    pass(next);
    pass(h.infer_for(&d, 2, b));
    pass(h.infer_for(&d, 3, c));
    h.saved(&d, &expected);
    assert!(accept(&h.vlm, QUIET).is_none());
    assert!(h.image_fds().is_empty());
    h.shutdown();
}

#[test]
fn failed_unlink_counts_all_detached_frames_and_releases_all_reservations() {
    let mut h = Harness::start(&[
        ("AUDIT_QUEUE_MAX_ITEMS", "2"),
        ("AUDIT_QUEUE_MAX_BYTES", "3000"),
        ("AUDIT_QUEUE_MEMORY_BYTES", "1"),
    ]);
    let active = h.infer(&h.enqueue(1));
    h.enqueue(2);
    let blocked = h.spool().pop().unwrap();
    fs::remove_file(&blocked).unwrap();
    fs::create_dir(&blocked).unwrap();
    h.enqueue(3);
    let reply = h.command(json!({"op":"audit_queue_clear"}));
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"], "spool_cleanup_failed");
    assert_eq!(reply["cleared_frames"], 2);
    assert_eq!(h.spool(), vec![blocked]);
    assert_eq!(h.clear(), 0);
    let next = h.enqueue(4);
    let last = h.enqueue(5);
    h.finish(active, "door", 3);
    h.finish(h.infer(&next), "door", 3);
    h.finish(h.infer(&last), "door", 3);
    h.shutdown();
}

#[test]
fn outstanding_registration_and_clear_remove_each_frame_exactly_once() {
    let mut h = Harness::start(&[("AUDIT_QUEUE_MAX_ITEMS", "1")]);
    let active = h.infer(&h.enqueue(1));
    for id in 2..10 {
        let (socket, msg) = h.send_frame("front", 7, id);
        let cleared = h.clear();
        let ack = socket.recv().unwrap().msg;
        assert!(matches_response(&msg, &ack) && ack["ok"] == true);
        assert_eq!(cleared + h.clear(), 1);
    }
    h.finish(active, "door", 3);
    assert!(accept(&h.vlm, QUIET).is_none());
    h.shutdown();
}

#[test]
fn prompt_timeout_stale_reply_and_bad_json_keep_other_results_in_call_order() {
    let mut h = Harness::start(&[("VLM_TIMEOUT_SECONDS", "1")]);
    for id in ["B", "C", "D"] {
        h.apply(json!({"op":"audit_add","audit_id":id,"prompt":id}));
    }
    let ack = h.enqueue(1);
    let (first, m) = h.infer(&ack);
    first.send_msg(&reply(&m, VALID)).unwrap();
    let (late, old) = h.infer_for(&ack, 2, "B");
    let (third, current) = h.infer_for(&ack, 3, "C");
    let _ = late.send_msg(&reply(&old, VALID));
    third.send_msg(&reply(&old, VALID)).unwrap();
    third.send_msg(&reply(&current, "bad json")).unwrap();
    pass(h.infer_for(&ack, 4, "D"));
    let (store, sent) = h.stored_for(&ack, &[(1, "door", 3), (4, "D", 1)]);
    store
        .send_msg(&response(&sent.msg, Some("write_error")))
        .unwrap();
    assert!(accept(&h.storage, QUIET).is_none());
    assert!(accept(&h.vlm, QUIET).is_none());
    h.shutdown();
}

#[test]
fn registration_charges_all_encoded_prompts_or_rejects_the_whole_frame() {
    let mut h = Harness::start(&[("AUDIT_QUEUE_MAX_BYTES", "1800")]);
    h.apply(json!({"op":"audit_add","audit_id":"B","prompt":"한글".repeat(200)}));
    assert_eq!(h.register("front", 7, 1)["error"], "queue_full");
    assert_eq!(h.clear(), 0);
    h.apply(json!({"op":"audit_delete","audit_id":"B","revision":1}));
    h.finish(h.infer(&h.enqueue(2)), "door", 3);
    h.shutdown();
}

#[test]
fn damaged_but_parseable_disk_prompt_is_rejected_before_inference() {
    let mut h = Harness::start(&[("AUDIT_QUEUE_MEMORY_BYTES", "1")]);
    let active = h.infer(&h.enqueue(1));
    h.enqueue(2);
    let file = h.spool().pop().unwrap();
    let mut bytes = fs::read(&file).unwrap();
    let prompt = b"test-only prompt";
    let start = bytes
        .windows(prompt.len())
        .position(|s| s == prompt)
        .unwrap();
    bytes[start] = b'z';
    fs::write(file, bytes).unwrap();
    let next = h.enqueue(3);
    h.finish(active, "door", 3);
    h.finish(h.infer(&next), "door", 3);
    assert!(h.spool().is_empty());
    h.shutdown();
}
