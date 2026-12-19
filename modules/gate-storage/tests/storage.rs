use gate_ipc::{
    Buffer, Listener, Packet, Role, Socket, image, matches_response, monotonic_ns, response,
};
use image::{ImageFormat, RgbImage, imageops};
use serde_json::{Value, json};
use std::{
    fs,
    io::Read,
    net::{SocketAddr, TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const TIMEOUT: Duration = Duration::from_secs(5);

struct Store {
    base: PathBuf,
    child: Child,
    manage: Socket,
    address: SocketAddr,
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        fs::remove_dir_all(&self.base).unwrap();
    }
}

impl Store {
    fn start(mut cmd: Command, occupied: Option<&TcpListener>) -> Self {
        let base = std::env::temp_dir().join(format!(
            "vg-store-{}-{}",
            std::process::id(),
            monotonic_ns()
        ));
        fs::create_dir(&base).unwrap();
        let root = base.join("records");
        fs::create_dir(&root).unwrap();
        let address = occupied
            .map(|l| l.local_addr().unwrap())
            .unwrap_or_else(|| {
                TcpListener::bind("127.0.0.1:0")
                    .unwrap()
                    .local_addr()
                    .unwrap()
            });
        let (manage, child) = Socket::pair().unwrap();
        manage.set_read_timeout(Some(TIMEOUT)).unwrap();
        if !cmd.get_envs().any(|(k, _)| k == "GATE_TEST_STORAGE_DIR") {
            cmd.env("GATE_TEST_STORAGE_DIR", &root);
        }
        cmd.env_remove("AUDIT_RETENTION_DAYS");
        let child = cmd
            .env("GATE_CONFIG_DIR", &base)
            .env("AUDIT_STORAGE_DIR", &root)
            .env("GATE_RESULT_ADDR", address.to_string())
            .stdin(child.into_stdio())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let store = Self {
            base,
            child,
            manage,
            address,
        };
        let config = json!({"type":"configure", "listen":store.base.join("store.sock"),
            "yunet_socket":store.base.join("detect.sock")});
        store.manage.send_msg(&config).unwrap();
        let ready = store.manage.recv().unwrap().msg;
        assert!(matches_response(&config, &ready) && ready["ok"] == true);
        store
    }

    fn new() -> Self {
        Self::start(Command::new(env!("CARGO_BIN_EXE_gate-storage")), None)
    }

    fn shutdown(&mut self) {
        self.manage.send_msg(&json!({"type":"shutdown"})).unwrap();
        let reply = self.manage.recv().unwrap().msg;
        assert_eq!(reply["type"], "stopped");
        assert!(self.child.wait().unwrap().success());
        assert!(!self.base.join("store.sock").exists());
    }

    fn receiver(&self) -> TcpStream {
        let socket = TcpStream::connect(self.address).unwrap();
        socket.set_read_timeout(Some(TIMEOUT)).unwrap();
        socket
    }

    fn dir(&self, n: u64) -> PathBuf {
        self.base.join(format!("records/front/s7/req-{n}"))
    }

    fn saved(&self, n: u64) -> Value {
        serde_json::from_slice(&fs::read(self.dir(n).join("result.json")).unwrap()).unwrap()
    }

    fn received(&self, socket: &mut TcpStream, n: u64) -> usize {
        let mut received = 0;
        let mut header = [0; 8];
        socket.read_exact(&mut header[..3]).unwrap();
        socket.read_exact(&mut header[3..]).unwrap();
        for (length, name) in header.chunks_exact(4).zip(["result.json", "image.webp"]) {
            let expected = fs::read(self.dir(n).join(name)).unwrap();
            assert_eq!(
                u32::from_be_bytes(length.try_into().unwrap()) as usize,
                expected.len()
            );
            let mut data = vec![0; expected.len()];
            socket.read_exact(&mut data).unwrap();
            assert!(data == expected, "different {name} for request {n}");
            received += data.len();
        }
        received
    }

    fn send(&self, msg: &Value, bytes: &[u8]) -> Socket {
        let socket = Socket::connect(self.base.join("store.sock")).unwrap();
        socket.set_read_timeout(Some(TIMEOUT)).unwrap();
        let buffer = Buffer::new(msg, Role::Original, bytes).unwrap();
        socket.send(msg, &[&buffer]).unwrap();
        socket
    }

    fn save(&self, n: u64) {
        let msg = request(n);
        reply(self.send(&msg, &portrait()), &msg, None);
    }
}

fn request(n: u64) -> Value {
    let mut message = json!({
        "type":"store", "source_id":"front", "session_id":"s7", "frame_id":n, "pts_ns":null,
        "request_id":format!("req-{n}"), "audit_id":"door", "revision":3,
        "status":"ok","verdict":"unknown","reason":"가림"
    });
    message
        .as_object_mut()
        .unwrap()
        .extend(image(6, 10, 21).as_object().unwrap().clone());
    message
}

fn portrait() -> Vec<u8> {
    (0..210).map(|n| (n * 37) as u8).collect()
}

fn reply(socket: Socket, msg: &Value, error: Option<&str>) {
    let reply = socket.recv().unwrap().msg;
    assert!(matches_response(msg, &reply));
    assert_eq!(reply, response(msg, error));
}

fn detect(listener: &Listener) -> (Socket, Packet) {
    let start = Instant::now();
    loop {
        if let Ok(socket) = listener.accept() {
            socket.set_read_timeout(Some(TIMEOUT)).unwrap();
            let packet = socket.recv().unwrap();
            assert_eq!(packet.msg["type"], "detect");
            assert_eq!(packet.msg["purpose"], "storage");
            assert_eq!(packet.buffers[0].bytes(), portrait());
            return (socket, packet);
        }
        assert!(start.elapsed() < TIMEOUT, "missing detection");
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn portrait_faces_fallback_and_new_pairs_only() {
    let mut store = Store::new();
    store.save(0);
    let listener = Listener::bind(store.base.join("detect.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let packed: Vec<_> = portrait()
        .chunks_exact(21)
        .flat_map(|row| row[..18].iter().copied())
        .collect();
    let original = RgbImage::from_raw(6, 10, packed).unwrap();
    let mut detection_ids = std::collections::HashSet::new();
    let mut tcp = None;
    for (n, status, failure) in [
        (1, "blurred", None),
        (2, "no_face", None),
        (3, "fallback", Some("blur_failed")),
        (4, "fallback", Some("invalid_coordinates")),
        (5, "fallback", Some("mismatched_detection")),
        (6, "fallback", Some("detection_failed")),
        (7, "fallback", Some("detection_timeout")),
    ] {
        let mut msg = request(n);
        msg["verdict"] = json!(match n {
            1 => "pass",
            2 => "fail",
            _ => "unknown",
        });
        let socket = store.send(&msg, &portrait());
        let (detector, packet) = detect(&listener);
        assert_eq!(packet.msg["frame_id"], n);
        assert!(detection_ids.insert(packet.msg["detection_id"].as_str().unwrap().to_owned()));
        let remaining = packet.msg["deadline_ns"].as_u64().unwrap() - monotonic_ns();
        assert!((1..=1_000_000_000).contains(&remaining));
        if n == 1 || n == 4 {
            tcp = Some(store.receiver()); // connected after the request, before commit
        } else if n == 3 {
            tcp = None;
        }
        let mut detected = response(&packet.msg, (n == 6).then_some("model_error"));
        detected["faces"] = match n {
            1 => json!([[0, 0, 3, 4], [2, 5, 4, 5]]),
            3 => json!([[0, 0, 3, 4], [2, 5, 1, 1]]),
            4 => json!([[0, 0, 3, 4], [2, 5, 5, 5]]),
            _ => json!([]),
        };
        if n == 5 {
            detected["purpose"] = json!("stream");
        }
        if n != 7 {
            detector.send_msg(&detected).unwrap();
        }
        reply(socket, &msg, None);
        if n == 7 {
            assert!(detector.send_msg(&detected).is_err());
        }
        if let Some(ref mut tcp) = tcp {
            store.received(tcp, n);
        }
        let result = store.saved(n);
        for field in [
            "request_id",
            "source_id",
            "session_id",
            "frame_id",
            "audit_id",
            "revision",
            "status",
            "verdict",
            "reason",
        ] {
            assert_eq!(result[field], msg[field]);
        }
        assert_eq!(result["image"]["face_status"], status);
        assert_eq!(result["image"]["face_error"], json!(failure));
        assert_eq!(result["image"]["width"], 6);
        assert_eq!(result["image"]["height"], 10);
        OffsetDateTime::parse(result["saved_at"].as_str().unwrap(), &Rfc3339).unwrap();
        let bytes = fs::read(store.dir(n).join("image.webp")).unwrap();
        assert_eq!(&bytes[12..16], b"VP8L");
        let decoded = image::load_from_memory_with_format(&bytes, ImageFormat::WebP)
            .unwrap()
            .to_rgb8();
        let mut expected = original.clone();
        if n == 1 {
            for [x, y, w, h] in [[0, 0, 3, 4], [2, 5, 4, 5]] {
                let face = imageops::crop_imm(&original, x, y, w, h).to_image();
                let blurred = imageops::fast_blur(&face, 1.0);
                assert_ne!(face, blurred);
                imageops::replace(&mut expected, &blurred, x.into(), y.into());
            }
        }
        assert_eq!(decoded, expected);
    }
    store.shutdown();
}

#[test]
fn full_store_packet_is_saved_delivered_and_expired() {
    let mut store = Store::new();
    let mut tcp = store.receiver();
    let mut msg = request(1);
    msg["version"] = json!(1);
    msg["reason"] = json!("");
    msg["reason"] = json!("x".repeat(gate_ipc::MAX_STORE_PACKET - msg.to_string().len()));
    reply(store.send(&msg, &portrait()), &msg, None);
    store.received(&mut tcp, 1);
    let mut record = store.saved(1);
    assert_eq!(record["reason"], msg["reason"]);
    assert!(record.to_string().len() > gate_ipc::MAX_STORE_PACKET);
    record["saved_at"] = json!("2001-01-01T00:00:00Z");
    fs::write(store.dir(1).join("result.json"), record.to_string()).unwrap();
    fs::write(store.base.join("storage.yaml"), "retention_days: 1").unwrap();
    let start = Instant::now();
    while store.dir(1).exists() {
        assert!(start.elapsed() < TIMEOUT);
        thread::sleep(Duration::from_millis(20));
    }
    store.shutdown();
}

#[test]
fn failed_writes_and_collisions_never_publish() {
    // A per-file cap fails the JSON write after the small WebP succeeded.
    let mut command = Command::new("sh");
    command.args([
        "-c",
        "trap '' XFSZ && ulimit -f 2 && exec \"$0\"",
        env!("CARGO_BIN_EXE_gate-storage"),
    ]);
    let mut store = Store::start(command, None);
    let mut tcp = store.receiver();
    let mut msg = request(1);
    msg["reason"] = json!("x".repeat(8192));
    reply(store.send(&msg, &portrait()), &msg, Some("write_failed"));
    assert_eq!(
        fs::read_dir(store.dir(1).parent().unwrap())
            .unwrap()
            .count(),
        0
    );
    let mut large = request(2);
    large
        .as_object_mut()
        .unwrap()
        .extend(image(128, 128, 384).as_object().unwrap().clone());
    reply(
        store.send(&large, &noise(128 * 384)),
        &large,
        Some("write_failed"),
    );
    assert!(!store.dir(2).exists());
    let mut wide = request(3);
    wide.as_object_mut()
        .unwrap()
        .extend(image(16385, 1, 16385 * 3).as_object().unwrap().clone());
    reply(
        store.send(&wide, &vec![0; 16385 * 3]),
        &wide,
        Some("webp_encode_failed"),
    );
    assert!(!store.dir(3).exists());

    store.save(4);
    store.received(&mut tcp, 4);
    let before = store.saved(4);
    reply(
        store.send(&request(4), &portrait()),
        &request(4),
        Some("record_exists"),
    );
    assert_eq!(store.saved(4), before);
    fs::create_dir(store.dir(5)).unwrap();
    reply(
        store.send(&request(5), &portrait()),
        &request(5),
        Some("record_exists"),
    );
    assert_eq!(fs::read_dir(store.dir(5)).unwrap().count(), 0);
    store.save(6);
    store.received(&mut tcp, 6);
    store.shutdown();
}

fn noise(count: usize) -> Vec<u8> {
    let mut state = 5u32;
    (0..count)
        .map(|_| {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            (state >> 24) as u8
        })
        .collect()
}

#[test]
fn slow_receiver_is_disconnected_while_another_gets_every_pair() {
    let mut store = Store::new();
    let mut slow = store.receiver();
    let mut fast = store.receiver();
    let bytes = noise(768 * 768 * 3);
    let mut total = 0;
    for n in 1..=9 {
        let mut msg = request(n);
        msg.as_object_mut()
            .unwrap()
            .extend(image(768, 768, 768 * 3).as_object().unwrap().clone());
        reply(store.send(&msg, &bytes), &msg, None);
        total += store.received(&mut fast, n);
    }
    let mut partial = Vec::new();
    slow.read_to_end(&mut partial).unwrap();
    assert!(partial.len() < total);
    store.shutdown();
}

#[test]
fn saturation_rejects_only_the_new_request() {
    let mut store = Store::new();
    let listener = Listener::bind(store.base.join("detect.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let queued = (1..=9)
        .map(|n| store.send(&request(n), &portrait()))
        .collect::<Vec<_>>();
    let mut jobs = queued.into_iter();
    let (detector, packet) = detect(&listener);
    reply(
        jobs.next_back().unwrap(),
        &request(9),
        Some("storage_queue_full"),
    );
    let mut empty = response(&packet.msg, None);
    empty["faces"] = json!([]);
    detector.send_msg(&empty).unwrap();
    drop(listener);
    for (index, socket) in jobs.enumerate() {
        reply(socket, &request(index as u64 + 1), None);
    }
    assert!(!store.dir(9).exists());
    store.save(10);
    store.shutdown();
}

#[test]
fn requires_a_mount_and_rejects_malformed_decisions() {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gate-storage"));
    command.env_remove("GATE_TEST_STORAGE_DIR");
    let mut store = Store::start(command, None);
    reply(
        store.send(&request(1), &portrait()),
        &request(1),
        Some("mount_unavailable"),
    );
    for (key, value) in [
        ("request_id", "../other"),
        ("reason", "  "),
        ("status", "error"),
        ("verdict", "maybe"),
    ] {
        let mut msg = request(2);
        msg[key] = json!(value);
        reply(store.send(&msg, &portrait()), &msg, Some("invalid_result"));
    }
    assert_eq!(fs::read_dir(store.base.join("records")).unwrap().count(), 0);
    store.shutdown();
}

#[test]
fn occupied_port_and_unavailable_directory_recover_for_new_requests() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut store = Store::start(
        Command::new(env!("CARGO_BIN_EXE_gate-storage")),
        Some(&listener),
    );
    store.save(1);
    let root = store.base.join("records");
    let moved = store.base.join("offline");
    fs::rename(&root, &moved).unwrap();
    reply(
        store.send(&request(2), &portrait()),
        &request(2),
        Some("mount_unavailable"),
    );
    assert!(!root.exists());
    fs::rename(&moved, &root).unwrap();
    drop(listener);
    let client = Instant::now();
    let mut socket = loop {
        if let Ok(tcp) = TcpStream::connect(store.address) {
            break tcp;
        }
        assert!(client.elapsed() < TIMEOUT);
        thread::sleep(Duration::from_millis(10));
    };
    socket.set_read_timeout(Some(TIMEOUT)).unwrap();
    store.save(3);
    store.received(&mut socket, 3);
    assert!(!store.dir(2).exists());
    store.shutdown();
}

#[test]
fn live_retention_changes_apply_to_existing_records() {
    let mut store = Store::new();
    for days in [2, 4, 5] {
        store.save(days);
        let mut value = store.saved(days);
        let saved = OffsetDateTime::now_utc() - time::Duration::days(days as i64);
        value["saved_at"] = json!(saved.format(&Rfc3339).unwrap());
        fs::write(
            store.dir(days).join("result.json"),
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
    }
    let outside = store.base.join("outside");
    fs::rename(store.dir(5), &outside).unwrap();
    std::os::unix::fs::symlink(&outside, store.dir(5)).unwrap();
    fs::write(store.base.join("storage.yaml"), "retention_days: 3").unwrap();
    let start = Instant::now();
    while store.dir(4).exists() {
        assert!(start.elapsed() < TIMEOUT);
        thread::sleep(Duration::from_millis(20));
    }
    assert!(store.dir(2).join("image.webp").exists());
    assert!(outside.join("image.webp").exists());
    store.shutdown();
}
