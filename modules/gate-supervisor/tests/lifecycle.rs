// Re-exec this test binary in place of each sibling. The observer link lets
// the test drive and inspect v1 packets without using another module's code.
use gate_ipc::{Listener, MAX_PROMPT_BYTES, Socket, response};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    env, fs,
    io::ErrorKind,
    os::unix::{
        fs::{PermissionsExt, symlink},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(5);

fn state(config: &Value) -> Value {
    json!({"type":"stream_state","ok":true, "generation":config["generation"],
        "source_id":config["source_id"],"path":format!("/{}",config["source_id"].as_str().unwrap()),
        "long_edge_px":config["long_edge_px"],"bitrate_bps":config["bitrate_bps"],"fps":config["fps"]})
}

fn mock_child(observer: &str) {
    let peer = Socket::connect(observer).unwrap();
    let arg = env::args().next().unwrap();
    let name = Path::new(&arg).file_name().unwrap().to_str().unwrap();
    assert_eq!(
        env::var_os("VLM_API_KEY").is_some(),
        name == "gate-vlm-client"
    );
    assert_eq!(
        env::var_os("GATE_PUBLISH_PASSWORD").is_some(),
        name == "gate-stream"
    );
    if name == "mock-media" {
        let name = "mediamtx";
        assert_eq!(
            env::var("MTX_AUTHINTERNALUSERS_1_USER").unwrap(),
            "publisher"
        );
        assert_eq!(
            env::var("MTX_AUTHINTERNALUSERS_1_PASS").unwrap(),
            "mock_password"
        );
        assert_eq!(
            env::var("MTX_AUTHINTERNALUSERS_1_PERMISSIONS_0_ACTION").unwrap(),
            "publish"
        );
        peer.send_msg(&json!({"type":"configure","name":name,"pid":std::process::id()}))
            .unwrap();
        let _ = peer.recv();
        return;
    }
    let sock = Socket::management().unwrap();
    let mut config = sock.recv().unwrap().msg;
    config["name"] = json!(name);
    config["pid"] = json!(std::process::id());
    peer.send_msg(&config).unwrap();
    if name == "gate-vlm-client"
        && env::var("MOCK_TRANSIENT").as_deref() == Ok("yes")
        && fs::File::create_new(Path::new(observer).with_file_name("failed-once")).is_ok()
    {
        sock.send_msg(&response(&config, Some("unavailable")))
            .unwrap();
        return;
    }
    if name != "gate-stream" {
        let mut ready = response(&config, None);
        if name == "gate-audit" && config["cleanup_only"] != true {
            let version = fs::read_to_string(Path::new(observer).with_file_name("mock-version"))
                .map(|s| s.parse::<u64>().unwrap())
                .unwrap_or(0);
            ready["list_version"] = json!(version);
        }
        sock.send_msg(&ready).unwrap();
    }
    let write = sock.try_clone().unwrap();
    let read = peer.try_clone().unwrap();
    thread::spawn(move || {
        while let Ok(packet) = read.recv() {
            if write.send_msg(&packet.msg).is_err() {
                break;
            }
        }
        let _ = write.shutdown();
    });
    while let Ok(packet) = sock.recv() {
        let msg = packet.msg;
        if msg["type"] == "shutdown" {
            if name == "gate-stream" {
                // A late publication success must not resurrect a cancelled channel.
                let _ = sock.send_msg(&state(&config));
            }
            let _ = sock.send_msg(&response(&msg, None));
            let _ = peer.send_msg(&msg);
            return;
        }
        peer.send_msg(&msg).unwrap();
    }
}

fn signal(pid: u32, sig: &str) {
    assert!(
        Command::new("kill")
            .arg(sig)
            .arg(pid.to_string())
            .status()
            .unwrap()
            .success()
    );
}

struct Fixture {
    root: PathBuf,
    child: Child,
    listener: Listener,
    peers: HashMap<String, Socket>,
    pids: Vec<u32>,
    configs: HashMap<String, Value>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    fn launch(root: PathBuf, audit: &str, fail_once: bool) -> Self {
        // Concurrent forks can temporarily inherit another fixture's open
        // executable for writing and cause ETXTBSY on its first exec.
        static LAUNCH: Mutex<()> = Mutex::new(());
        let _launch = LAUNCH.lock().unwrap();
        fs::create_dir(&root).unwrap();
        let observer = root.join("observe");
        let listener = Listener::bind(&observer).unwrap();
        listener.set_nonblocking(true).unwrap();
        fs::write(
            root.join("sources.yaml"),
            r#"version: 1
sources:
  - {source_id: front, kind: video, adapter: file, endpoint: /mock.mp4}
  - {source_id: side, kind: camera, adapter: v4l2, endpoint: /dev/mock}
"#,
        )
        .unwrap();
        for name in [
            "gate-control",
            "gate-ingest",
            "gate-filter",
            "gate-audit",
            "gate-vlm-client",
            "gate-storage",
            "gate-yunet",
            "gate-stream",
            "mock-media",
        ] {
            symlink(env::current_exe().unwrap(), root.join(name)).unwrap();
        }
        let media = root.join("mediamtx");
        fs::write(
            &media,
            r#"#!/bin/sh
test "$1" = "$GATE_CONFIG_DIR/mediamtx.yml" && exec mock-media
"#,
        )
        .unwrap();
        fs::set_permissions(media, fs::Permissions::from_mode(0o700)).unwrap();
        let bin = root.join("gate-supervisor");
        fs::copy(env!("CARGO_BIN_EXE_gate-supervisor"), &bin).unwrap();
        let child = Command::new(bin)
            .env("PATH", &root)
            .env("MOCK_OBSERVER", observer)
            .env("MOCK_TRANSIENT", if fail_once { "yes" } else { "no" })
            .env("AUDIT_SOURCE_ID", audit)
            .env("GATE_CONFIG_DIR", &root)
            .env("GATE_RUN_DIR", root.join("run"))
            .env("GATE_TUNNEL_SOCKET", root.join("register"))
            .env("GATE_PUBLISH_USER", "publisher")
            .env("GATE_PUBLISH_PASSWORD", "mock_password")
            .env("VLM_API_KEY", "mock_key")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        Self {
            root,
            child,
            listener,
            peers: HashMap::new(),
            pids: Vec::new(),
            configs: HashMap::new(),
        }
    }

    fn accept(&mut self) -> String {
        let limit = Instant::now() + WAIT;
        let sock = loop {
            match self.listener.accept() {
                Ok(sock) => break sock,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < limit => {
                    thread::sleep(Duration::from_millis(10))
                }
                Err(e) => panic!("missing child, {e}"),
            }
        };
        sock.set_read_timeout(Some(WAIT)).unwrap();
        let msg = sock.recv().unwrap().msg;
        let mut key = msg["name"]
            .as_str()
            .unwrap()
            .trim_start_matches("gate-")
            .to_string();
        if matches!(key.as_str(), "stream" | "ingest") {
            key += msg["source_id"].as_str().unwrap();
        }
        self.pids.push(msg["pid"].as_u64().unwrap() as u32);
        self.peers.insert(key.clone(), sock);
        self.configs.insert(key.clone(), msg);
        key
    }

    fn recv(&self, key: &str, kind: &str) -> Value {
        let msg = self.peers[key]
            .recv()
            .unwrap_or_else(|e| panic!("{key}: expected {kind}, {e}"))
            .msg;
        assert_eq!(msg["type"], kind, "{key}");
        msg
    }

    fn send(&self, key: &str, msg: &Value) {
        self.peers[key].send_msg(msg).unwrap();
    }

    fn quiet(&self, key: &str) {
        let sock = &self.peers[key];
        sock.set_read_timeout(Some(Duration::from_millis(90)))
            .unwrap();
        assert_eq!(
            sock.recv().unwrap_err().kind(),
            ErrorKind::WouldBlock,
            "{key}"
        );
        sock.set_read_timeout(Some(WAIT)).unwrap();
    }

    fn crash(&self, key: &str) {
        signal(self.configs[key]["pid"].as_u64().unwrap() as u32, "-KILL");
    }

    fn connection(&self, id: &str, open: bool) {
        self.send(
            "control",
            &json!({"type":if open {"control_open"} else {"control_close"},"connection_id":id}),
        );
    }

    fn with_audit(test: &str) -> Self {
        let root = env::temp_dir().join(format!("gate-supervisor-{test}-{}", std::process::id()));
        let mut rig = Fixture::launch(root, "front", false);
        for _ in 0..9 {
            rig.accept();
        }
        assert_eq!(rig.recv("ingestfront", "subscribe")["route"], "audit");
        rig
    }

    fn audit(&self, client: &str, num: u32, cmd: &Value) {
        self.send(
            "control",
            &json!({"type":"command","connection_id":client,
            "command_id":num.to_string(),"audit":cmd}),
        );
    }

    fn forwarded(&self, cmd: &Value) -> Value {
        let req = self.recv("audit", "audit_command");
        assert_eq!(&req["audit"], cmd);
        assert!(req.get("connection_id").is_none() && req.get("command_id").is_none());
        req
    }

    fn command(&self, client: &str, num: u32, id: &str, op: &str) {
        let mut msg = json!({"type":"command","op":op,"source_id":id,"connection_id":client,"command_id":num.to_string()});
        if op == "start" {
            msg["long_edge_px"] = json!(640);
            msg["bitrate_bps"] = json!(1000000);
            msg["fps"] = json!(30);
        }
        if op == "update" {
            msg["fps"] = json!(20);
        }
        self.send("control", &msg);
    }

    fn result(&self, num: u32, ok: bool) -> Value {
        let msg = self.recv("control", "command_result");
        assert_eq!(msg["command_id"], num.to_string());
        assert_eq!(msg["ok"], ok, "{msg}");
        msg
    }

    fn ready(&mut self, id: &str) -> Value {
        let key = format!("stream{id}");
        assert_eq!(self.accept(), key);
        self.ready_accepted(id)
    }
    fn ready_accepted(&self, id: &str) -> Value {
        let key = format!("stream{id}");
        let input = format!("ingest{id}");
        let config = self.configs[&key].clone();
        self.quiet(&input);
        self.send(&key, &response(&config, None));
        let sub = self.recv(&input, "subscribe");
        assert_eq!(sub["socket"], config["listen"]);
        assert_eq!(sub["route"], "stream");
        config
    }

    fn start(&mut self, id: &str, num: u32) {
        self.command("a", num, id, "start");
        let config = self.ready(id);
        self.quiet("control");
        self.send(&format!("stream{id}"), &state(&config));
        let msg = self.result(num, true);
        assert_eq!(msg["path"], format!("/{id}"));
    }

    fn stopped(&self, id: &str) {
        assert_eq!(
            self.recv(&format!("ingest{id}"), "unsubscribe")["route"],
            "stream"
        );
        self.recv(&format!("stream{id}"), "shutdown");
    }

    fn finish(self) {
        signal(self.child.id(), "-TERM");
        self.wait_for_exit();
    }

    fn wait_for_exit(mut self) {
        let limit = Instant::now() + WAIT;
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < limit, "shutdown timed out");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(self.child.wait().unwrap().success());
        for pid in &self.pids {
            assert!(!Path::new(&format!("/proc/{pid}")).exists());
        }
        assert!(!self.root.join("register").exists());
    }
}

#[test]
fn supervisor_lifecycle() {
    if let Ok(observer) = env::var("MOCK_OBSERVER") {
        return mock_child(&observer);
    }
    let root = env::temp_dir().join(format!("gate-supervisor-{}", std::process::id()));
    let mut rig = Fixture::launch(root.clone(), "front", false);
    for _ in 0..9 {
        rig.accept();
    }
    assert_eq!(rig.configs["ingestfront"]["audit"], true);
    assert_eq!(rig.configs["ingestside"]["audit"], false);
    assert_eq!(
        rig.recv("ingestfront", "subscribe")["socket"],
        rig.configs["filter"]["listen"]
    );
    rig.quiet("ingestside");
    rig.connection("a", true);
    rig.connection("b", true);
    rig.start("front", 1);
    rig.start("side", 2);
    rig.crash("yunet");
    rig.recv("streamfront", "detector_reset");
    rig.recv("streamside", "detector_reset");
    assert_eq!(rig.accept(), "yunet");
    rig.command("b", 3, "front", "start");
    assert_eq!(rig.result(3, false)["error"], "already_started");
    rig.command("b", 4, "side", "stop");
    rig.stopped("side");
    assert_eq!(rig.result(4, true)["state"], "stopped");
    rig.quiet("ingestfront");

    rig.command("a", 5, "front", "update");
    rig.command("b", 6, "front", "update");
    let update = rig.recv("streamfront", "configure");
    assert_eq!(update["fps"], 20);
    assert_eq!(update["bitrate_bps"], 1000000);
    rig.send("streamfront", &state(&rig.configs["streamfront"]));
    rig.quiet("control");
    rig.quiet("streamfront");
    let fail = |config: &Value, restored| {
        json!({"type":"stream_state","ok":false,"source_id":"front",
        "generation":config["generation"],"error":"encode_failed","restored":restored})
    };
    rig.send("streamfront", &fail(&update, true));
    rig.result(5, false);
    let second = rig.recv("streamfront", "configure");
    rig.send("streamfront", &fail(&second, false));
    rig.result(6, false);
    rig.stopped("front");

    rig.start("front", 7);
    rig.connection("a", false);
    rig.quiet("ingestfront");
    rig.connection("b", false);
    rig.connection("a", true);
    rig.stopped("front");
    rig.command("a", 16, "front", "update");
    assert_eq!(rig.result(16, false)["error"], "not_streaming");
    rig.quiet("audit");
    rig.quiet("storage");
    rig.start("side", 8);
    rig.crash("control");
    rig.stopped("side");
    assert_eq!(rig.accept(), "control");
    rig.connection("a", true);

    let first = UnixStream::connect(root.join("register")).unwrap();
    let last = UnixStream::connect(root.join("register")).unwrap();
    rig.start("front", 9);
    rig.connection("a", false);
    drop(first);
    rig.crash("control");
    assert_eq!(rig.accept(), "control");
    rig.quiet("ingestfront");
    rig.crash("mediamtx");
    rig.stopped("front");
    let mut relaunched = [rig.accept(), rig.accept()];
    relaunched.sort();
    assert_eq!(relaunched, ["mediamtx", "streamfront"]);
    let recovery = rig.ready_accepted("front");
    assert!(recovery["generation"].as_u64().unwrap() > 1);
    rig.send("streamfront", &state(&recovery));
    rig.connection("a", true);
    rig.command("a", 10, "side", "start");
    rig.ready("side");
    signal(rig.child.id(), "-STOP");
    drop(last);
    let replacement = UnixStream::connect(root.join("register")).unwrap();
    signal(rig.child.id(), "-CONT");
    rig.stopped("front");
    rig.stopped("side");
    rig.result(10, false);
    rig.crash("mediamtx");
    assert_eq!(rig.accept(), "mediamtx");
    rig.quiet("ingestfront");
    rig.quiet("ingestside");
    rig.quiet("audit");
    rig.quiet("storage");
    rig.start("side", 17);
    drop(replacement);
    rig.stopped("side");

    rig.crash("filter");
    assert_eq!(rig.recv("ingestfront", "unsubscribe")["route"], "audit");
    assert_eq!(rig.accept(), "filter");
    assert_eq!(rig.recv("ingestfront", "subscribe")["route"], "audit");
    rig.send(
        "ingestfront",
        &json!({"type":"input_state","source_id":"front","state":"ended"}),
    );
    assert_eq!(rig.recv("ingestfront", "unsubscribe")["route"], "audit");
    rig.recv("ingestfront", "shutdown");
    rig.command("a", 11, "front", "start");
    assert_eq!(rig.result(11, false)["error"], "input_ended");
    rig.quiet("audit");
    assert_eq!(
        rig.listener.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
    rig.finish();

    let mut rig = Fixture::launch(root.clone(), "missing", false);
    for _ in 0..7 {
        rig.accept();
    }
    assert_eq!(rig.configs["audit"]["cleanup_only"], true);
    rig.recv("audit", "shutdown");
    assert!(!rig.configs.contains_key("filter"));
    assert!(!rig.configs.contains_key("vlm-client"));
    assert!(rig.configs.contains_key("storage"));
    assert_eq!(rig.configs["ingestside"]["audit"], false);
    assert_eq!(rig.configs["ingestfront"]["audit"], false);
    rig.connection("a", true);
    rig.start("side", 12);
    rig.audit("a", 13, &json!({"op":"audit_list"}));
    assert_eq!(rig.result(13, false)["error"], "audit_disabled");
    rig.audit("a", 14, &json!({"op":"audit_pause"}));
    assert_eq!(rig.result(14, false)["error"], "audit_disabled");
    rig.audit("a", 15, &json!({"op":"audit_resume"}));
    assert_eq!(rig.result(15, false)["error"], "audit_disabled");
    rig.finish();

    let mut rig = Fixture::launch(root.clone(), "front", true);
    for _ in 0..10 {
        rig.accept();
    }
    assert_eq!(rig.configs["ingestfront"]["audit"], true);
    assert_eq!(rig.recv("ingestfront", "unsubscribe")["route"], "audit");
    assert_eq!(rig.recv("ingestfront", "subscribe")["route"], "audit");
    rig.connection("a", true);
    rig.start("front", 13);
    rig.crash("streamfront");
    assert_eq!(rig.recv("ingestfront", "unsubscribe")["route"], "stream");
    let recovery = rig.ready("front");
    assert_eq!(recovery["fps"], 30);
    rig.command("a", 14, "front", "stop");
    rig.stopped("front");
    rig.result(14, true);
    rig.finish();

    fs::create_dir(&root).unwrap();
    fs::write(
        root.join("sources.yaml"),
        r#"version: 1
sources:
  - {source_id: dup, kind: video, adapter: file, endpoint: /mock.mp4}
  - {source_id: dup, kind: camera, adapter: v4l2, endpoint: /dev/mock}
"#,
    )
    .unwrap();
    let invalid = Command::new(env!("CARGO_BIN_EXE_gate-supervisor"))
        .env("GATE_CONFIG_DIR", &root)
        .env("GATE_RUN_DIR", root.join("run"))
        .env("GATE_TUNNEL_SOCKET", root.join("register"))
        .output()
        .unwrap();
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("duplicate"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn new_tunnel_cannot_hide_the_last_control_disconnect() {
    if env::var_os("MOCK_OBSERVER").is_some() {
        return;
    }
    let mut rig = Fixture::with_audit("handoff");
    rig.connection("a", true);
    rig.start("front", 1);
    signal(rig.child.id(), "-STOP");
    rig.connection("a", false);
    rig.quiet("ingestfront"); // Allow the mock control to forward the close.
    let tunnel = UnixStream::connect(rig.root.join("register")).unwrap();
    signal(rig.child.id(), "-CONT");
    rig.stopped("front");
    rig.quiet("ingestfront");

    // The same tunnel now protects a fresh start even after control closes.
    rig.connection("a", true);
    rig.start("front", 2);
    rig.connection("a", false);
    rig.quiet("ingestfront");
    drop(tunnel);
    rig.stopped("front");
    rig.finish();
}

#[test]
fn audit_shutdown_does_not_wait_for_a_stalled_input() {
    if env::var_os("MOCK_OBSERVER").is_some() {
        return;
    }
    let rig = Fixture::with_audit("shutdown");
    let ingest = rig.configs["ingestfront"]["pid"].as_u64().unwrap() as u32;
    signal(ingest, "-STOP");
    signal(rig.child.id(), "-TERM");
    // A stopped input cannot acknowledge shutdown. Audit must receive its
    // request without waiting for the supervisor's two-second kill timeout.
    let audit = &rig.peers["audit"];
    audit
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let stopped = audit.recv();
    signal(ingest, "-CONT");
    assert_eq!(stopped.unwrap().msg["type"], "shutdown");
    rig.recv("ingestfront", "shutdown");
    rig.recv("vlm-client", "shutdown");
    rig.recv("storage", "shutdown");
    rig.recv("yunet", "shutdown");
    rig.wait_for_exit();
}

fn listed(req: &Value, version: u64) -> Value {
    let mut msg = response(req, None);
    msg["list_version"] = json!(version);
    msg["audits"] = json!([{"audit_id":"A","revision":version}]);
    msg
}

#[test]
fn audit_rollback_replaces_the_filter_before_resubscribing() {
    if env::var_os("MOCK_OBSERVER").is_some() {
        return;
    }
    let mut rig = Fixture::with_audit("rollback");
    rig.connection("a", true);
    rig.start("front", 1);
    let original = rig.configs["filter"]["pid"].clone();
    for (index, version) in [5, 5, 1].into_iter().enumerate() {
        fs::write(rig.root.join("mock-version"), version.to_string()).unwrap();
        rig.crash("audit");
        assert_eq!(rig.recv("ingestfront", "unsubscribe")["route"], "audit");
        assert_eq!(rig.accept(), "audit");
        if index == 0 {
            assert_eq!(rig.recv("filter", "audit_changed")["list_version"], 5);
        } else if version == 1 {
            rig.recv("filter", "shutdown");
            assert_eq!(rig.accept(), "filter");
            assert_ne!(rig.configs["filter"]["pid"], original);
        } else {
            rig.quiet("filter");
        }
        assert_eq!(rig.recv("ingestfront", "subscribe")["route"], "audit");
    }
    rig.quiet("streamfront");
    rig.quiet("storage");
    rig.finish();
}

#[test]
fn audit_serialization_disconnect_and_restart() {
    if env::var_os("MOCK_OBSERVER").is_some() {
        return;
    }
    let mut rig = Fixture::with_audit("restart");
    for id in ["a", "b", "c"] {
        rig.connection(id, true);
    }
    let add = json!({"op":"audit_add","audit_id":"A","prompt":"private"});
    let list = json!({"op":"audit_list"});
    let clear = json!({"op":"audit_queue_clear"});
    rig.audit("b", 1, &add);
    let first = rig.forwarded(&add);
    rig.audit("c", 2, &clear);
    rig.start("front", 3); // Publication need not wait for the audit result.
    let mut wrong = listed(&first, 1);
    wrong["management_id"] = json!("unrelated");
    rig.send("audit", &wrong);
    rig.quiet("audit");
    rig.quiet("filter");
    rig.quiet("control");
    rig.connection("b", false);
    rig.quiet("control");
    rig.send("audit", &listed(&first, 1));
    assert_eq!(rig.recv("filter", "audit_changed")["list_version"], 1);
    let second = rig.forwarded(&clear);
    assert_ne!(first["management_id"], second["management_id"]);
    rig.send("audit", &listed(&first, 1));
    let mut failed = response(&second, Some("spool_cleanup_failed"));
    failed["cleared_frames"] = json!(2);
    rig.send("audit", &failed);
    let reply = rig.result(2, false);
    assert_eq!(reply["connection_id"], "c");
    assert_eq!(reply["cleared_frames"], 2);
    assert!(reply.get("management_id").is_none());

    rig.audit("a", 4, &add);
    let rejected = rig.forwarded(&add);
    rig.send("audit", &response(&rejected, Some("duplicate_audit_id")));
    assert_eq!(rig.result(4, false)["error"], "duplicate_audit_id");
    rig.quiet("filter");
    rig.quiet("ingestfront");

    // A restarted control child can generate exactly the same pair of IDs.
    let update = json!({"op":"audit_update","audit_id":"A","revision":1,"prompt":"private"});
    rig.audit("a", 5, &update);
    let old = rig.forwarded(&update);
    rig.crash("control");
    rig.stopped("front");
    assert_eq!(rig.accept(), "control");
    rig.connection("a", true);
    rig.audit("a", 5, &list);
    rig.send("audit", &listed(&old, 2));
    assert_eq!(rig.recv("filter", "audit_changed")["list_version"], 2);
    let new = rig.forwarded(&list);
    rig.quiet("control");
    let mut reply = listed(&new, 2);
    reply["prompt"] = json!("private");
    rig.send("audit", &reply);
    let result = rig.result(5, true);
    assert_eq!(result["list_version"], 2);
    assert!(result.get("prompt").is_none());
    rig.quiet("filter");

    // Crash after saving, before reporting. The new ready must repair the
    // filter baseline without sending either request to the new process.
    rig.connection("b", true);
    let update = json!({"op":"audit_update","audit_id":"A","revision":2,"prompt":"private"});
    rig.audit("a", 6, &update);
    let lost = rig.forwarded(&update);
    rig.audit("b", 7, &clear);
    rig.audit("a", 8, &json!({"op":"audit_resume"}));
    rig.quiet("audit");
    fs::write(rig.root.join("mock-version"), "3").unwrap();
    rig.crash("audit");
    assert_eq!(rig.result(6, false)["error"], "audit_unavailable");
    assert_eq!(rig.result(7, false)["error"], "audit_unavailable");
    assert_eq!(rig.result(8, false)["error"], "audit_unavailable");
    assert_eq!(rig.recv("ingestfront", "unsubscribe")["route"], "audit");
    assert_eq!(rig.accept(), "audit");
    assert_eq!(rig.recv("filter", "audit_changed")["list_version"], 3);
    assert_eq!(rig.recv("ingestfront", "subscribe")["route"], "audit");
    rig.quiet("audit");
    rig.audit("a", 9, &list);
    let next = rig.forwarded(&list);
    rig.send("audit", &listed(&lost, 3));
    rig.quiet("control");
    rig.send("audit", &listed(&next, 3));
    assert_eq!(rig.result(9, true)["list_version"], 3);
    rig.quiet("filter");
    rig.finish();
}

#[test]
fn timed_out_waiters_leave_no_replay_or_late_reply() {
    if env::var_os("MOCK_OBSERVER").is_some() {
        return;
    }
    let rig = Fixture::with_audit("timeout");
    rig.peers["control"]
        .set_read_timeout(Some(WAIT * 2))
        .unwrap();
    rig.connection("a", true);
    rig.connection("b", true);
    let add = json!({"op":"audit_add","audit_id":"A","prompt":"private"});
    rig.audit("a", 1, &add);
    let first = rig.forwarded(&add);
    rig.audit("b", 2, &json!({"op":"audit_queue_clear"}));
    assert_eq!(rig.result(1, false)["error"], "audit_timeout");
    assert_eq!(rig.result(2, false)["error"], "audit_timeout");
    let list = json!({"op":"audit_list"});
    rig.audit("a", 3, &list);
    rig.quiet("audit");
    rig.send("audit", &listed(&first, 1));
    assert_eq!(rig.recv("filter", "audit_changed")["list_version"], 1);
    let last = rig.forwarded(&list);
    rig.send("audit", &listed(&last, 1));
    assert_eq!(rig.result(3, true)["list_version"], 1);
    rig.quiet("audit");
    rig.finish();
}

#[test]
fn audit_admission_counts_in_flight_bytes_and_reclaims_disconnected_requests() {
    if env::var_os("MOCK_OBSERVER").is_some() {
        return;
    }
    let rig = Fixture::with_audit("limits");
    let list = json!({"op":"audit_list"});
    for i in 1..=129 {
        rig.connection(&i.to_string(), true);
        rig.audit(&i.to_string(), i, &list);
    }
    let first = rig.forwarded(&list);
    assert_eq!(rig.result(129, false)["error"], "busy");
    for i in 2..129 {
        rig.connection(&i.to_string(), false);
    }
    rig.command("129", 130, "side", "stop");
    rig.result(130, true);
    rig.send("audit", &listed(&first, 1));
    rig.result(1, true);
    rig.quiet("audit");

    let large = json!({"op":"audit_add","audit_id":"A","prompt":"x".repeat(MAX_PROMPT_BYTES - 2)});
    for i in 1..=64 {
        let client = format!("large-{i}");
        rig.connection(&client, true);
        rig.audit(&client, i, &large);
    }
    rig.forwarded(&large);
    assert_eq!(rig.result(64, false)["error"], "busy");
    rig.quiet("audit");
    rig.finish();
}
