use gate_ipc::{
    Buffer, Listener, MAX_AUDITS, MAX_PACKET, MAX_RESULTS_BYTES, Packet, Role, Socket, image,
    matches_response, monotonic_ns, response,
};
use image::{ImageFormat, RgbImage, imageops};
use serde_json::{Value, json};
use std::{
    fmt::Display,
    fs,
    io::Read,
    net::{SocketAddr, TcpListener, TcpStream},
    os::unix::fs::symlink,
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const TIMEOUT: Duration = Duration::from_secs(5);
// 2020-12-31 23:59:59.999 KST, independent of the host timezone and save time.
const RECEIVED_MS: u64 = 1_609_426_799_999;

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

    fn detector(&self) -> Listener {
        let listener = Listener::bind(self.base.join("detect.sock")).unwrap();
        listener.set_nonblocking(true).unwrap();
        listener
    }

    fn day(&self) -> PathBuf {
        self.base.join("records/2020-12-31")
    }

    fn path(&self, n: impl Display, ext: &str) -> PathBuf {
        self.day().join(format!("23-59-59.999_front_{n}.{ext}"))
    }

    fn saved(&self, n: impl Display) -> Value {
        serde_json::from_slice(&fs::read(self.path(n, "json")).unwrap()).unwrap()
    }

    fn assert_absent(&self, n: u64) {
        for ext in ["json", "webp"] {
            assert!(!self.path(n, ext).exists());
        }
    }

    // Move both clocks for a synthetic, already-published record.
    fn backdate(&self, n: impl Display, record: &Value) {
        let saved = OffsetDateTime::parse(record["saved_at"].as_str().unwrap(), &Rfc3339).unwrap();
        let path = self.path(n, "json");
        fs::write(&path, record.to_string()).unwrap();
        fs::File::open(path)
            .unwrap()
            .set_modified(saved.into())
            .unwrap();
    }

    fn wait_deleted(&self, n: impl Display) {
        let start = Instant::now();
        while self.path(&n, "json").exists() || self.path(&n, "webp").exists() {
            assert!(start.elapsed() < TIMEOUT, "frame {n} did not expire");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn assert_released(&self) {
        let proc = PathBuf::from(format!("/proc/{}", self.child.id()));
        assert!(
            !fs::read_to_string(proc.join("maps"))
                .unwrap()
                .contains("memfd:vg:")
        );
        for file in fs::read_dir(proc.join("fd")).unwrap() {
            if let Ok(path) = fs::read_link(file.unwrap().path()) {
                assert!(!path.to_string_lossy().contains("memfd:vg:"), "{path:?}");
            }
        }
    }

    fn received(&self, socket: &mut TcpStream, n: impl Display) -> usize {
        let mut received = 0;
        let mut header = [0; 8];
        socket.read_exact(&mut header[..3]).unwrap();
        socket.read_exact(&mut header[3..]).unwrap();
        for (length, name) in header.chunks_exact(4).zip(["json", "webp"]) {
            let expected = fs::read(self.path(&n, name)).unwrap();
            assert_eq!(
                u32::from_be_bytes(length.try_into().unwrap()) as usize,
                expected.len()
            );
            let mut data = vec![0; expected.len()];
            socket.read_exact(&mut data).unwrap();
            assert!(data == expected, "different {name} for frame {n}");
            received += data.len();
        }
        received
    }

    fn submit(&self, header: &Value, original: &Buffer, results: &Buffer) -> Socket {
        let socket = Socket::connect(self.base.join("store.sock")).unwrap();
        socket.set_read_timeout(Some(TIMEOUT)).unwrap();
        socket.send(header, &[original, results]).unwrap();
        socket
    }

    // Keep the array in the test fixture, then send only its length in the header.
    fn send(&self, msg: &Value, bytes: &[u8]) -> Socket {
        self.send_raw(msg, bytes, &serde_json::to_vec(&msg["results"]).unwrap())
    }

    fn send_raw(&self, msg: &Value, bytes: &[u8], results: &[u8]) -> Socket {
        let mut header = msg.clone();
        header.as_object_mut().unwrap().remove("results");
        header["results_bytes"] = json!(results.len());
        let original = Buffer::new(&header, Role::Original, bytes).unwrap();
        let results = Buffer::new(&header, Role::Results, results).unwrap();
        self.submit(&header, &original, &results)
    }

    fn save(&self, n: u64) {
        let msg = request(n);
        reply(self.send(&msg, &portrait()), &msg, None);
    }
}

fn request(n: u64) -> Value {
    request_with_results(n, 1)
}

fn request_with_results(n: u64, count: usize) -> Value {
    let id = format!("req-{n}");
    let results: Vec<_> = (1..=count)
        .map(|i| {
            let request_id = if i == 1 {
                id.clone()
            } else {
                format!("{id}-{i}")
            };
            json!({
                "request_id":request_id, "audit_id":format!("door-{i}"), "revision":3,
                "status":"ok", "verdict":"unknown", "reason":"가림"
            })
        })
        .collect();
    let mut message = json!({
        "type":"store", "source_id":"front", "session_id":"7", "frame_id":n, "pts_ns":null,
        "request_id":id, "received_at_unix_ms":RECEIVED_MS, "results":results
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
            assert_eq!(packet.buffers.len(), 1);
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
    let listener = store.detector();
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
        let mut msg = request_with_results(n, if n <= 3 { 3 } else { 1 });
        if n <= 3 {
            msg["results"][0]["verdict"] = json!("pass");
            msg["results"][1]["verdict"] = json!("fail");
            if n == 2 || n == 3 {
                // Failed first or middle call. Keep each surviving call's original ID.
                msg["results"]
                    .as_array_mut()
                    .unwrap()
                    .remove((n - 2) as usize);
            }
        }
        let started = OffsetDateTime::now_utc();
        let socket = store.send(&msg, &portrait());
        let (detector, packet) = detect(&listener);
        assert_eq!(packet.buffers[0].bytes(), portrait());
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
        assert_eq!(result.as_object().unwrap().len(), 7);
        for field in ["source_id", "session_id", "frame_id", "results"] {
            assert_eq!(result[field], msg[field]);
        }
        assert_eq!(result["received_at"], "2020-12-31T23:59:59.999+09:00");
        assert_eq!(result["image"]["face_status"], status);
        assert_eq!(result["image"]["face_error"], json!(failure));
        assert_eq!(result["image"]["width"], 6);
        assert_eq!(result["image"]["height"], 10);
        let saved = OffsetDateTime::parse(result["saved_at"].as_str().unwrap(), &Rfc3339).unwrap();
        assert!(saved.offset().is_utc());
        assert!(saved >= started && saved <= OffsetDateTime::now_utc());
        let bytes = fs::read(store.path(n, "webp")).unwrap();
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
        assert!(matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
        store.assert_released();
    }
    assert_eq!(fs::read_dir(store.day()).unwrap().count(), 2 * 8);
    store.shutdown();
    assert_eq!(tcp.unwrap().read(&mut [0]).unwrap(), 0);
}

#[test]
fn long_results_are_saved_delivered_and_expired_as_one_record() {
    let mut store = Store::new();
    let mut tcp = store.receiver();
    let mut msg = request_with_results(1, MAX_AUDITS);
    for row in msg["results"].as_array_mut().unwrap() {
        row["reason"] = json!("가".repeat(21_000));
    }
    reply(store.send(&msg, &portrait()), &msg, None);
    store.received(&mut tcp, 1);
    let mut record = store.saved(1);
    assert!(record["results"] == msg["results"]);
    let size = fs::metadata(store.path(1, "json")).unwrap().len() as usize;
    assert!(size > MAX_PACKET && size <= MAX_RESULTS_BYTES);
    record["saved_at"] = json!("2021-01-01T00:00:00Z");
    store.backdate(1, &record);
    fs::write(store.base.join("storage.yaml"), "retention_days: 1").unwrap();
    store.wait_deleted(1);

    // The list fits in its FD but leaves no space for frame and image metadata.
    let mut big = request(2);
    big["results"][0]["reason"] = json!("");
    let remaining = MAX_RESULTS_BYTES - big["results"].to_string().len();
    big["results"][0]["reason"] = json!("x".repeat(remaining));
    reply(
        store.send(&big, &portrait()),
        &big,
        Some("result_too_large"),
    );
    store.assert_absent(2);
    store.assert_released();
    store.save(3);
    store.received(&mut tcp, 3);
    store.shutdown();
}

#[test]
fn received_time_selects_the_kst_day_even_after_delayed_storage() {
    let mut store = Store::new();
    store.save(42);
    assert_eq!(
        store.saved(42)["received_at"],
        "2020-12-31T23:59:59.999+09:00"
    );
    let mut next = request(43);
    next["received_at_unix_ms"] = json!(RECEIVED_MS + 1);
    next["source_id"] = json!("north_door-1");
    reply(store.send(&next, &portrait()), &next, None);
    let day = store.base.join("records/2021-01-01");
    let result: Value =
        serde_json::from_slice(&fs::read(day.join("00-00-00.000_north_door-1_43.json")).unwrap())
            .unwrap();
    assert_eq!(result["received_at"], "2021-01-01T00:00:00.000+09:00");
    assert!(day.join("00-00-00.000_north_door-1_43.webp").is_file());
    assert_eq!(fs::read_dir(day).unwrap().count(), 2);
    assert_eq!(fs::read_dir(store.day()).unwrap().count(), 2);
    store.shutdown();
}

#[test]
fn failed_writes_never_publish() {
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
    msg["results"][0]["reason"] = json!("x".repeat(8192));
    reply(store.send(&msg, &portrait()), &msg, Some("write_failed"));
    store.assert_absent(1);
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
    store.assert_absent(2);

    store.save(4);
    store.received(&mut tcp, 4);
    assert_eq!(fs::read_dir(store.day()).unwrap().count(), 2);
    store.assert_released();
    store.shutdown();
}

#[test]
fn webp_limits_apply_to_each_axis_without_resizing() {
    let mut store = Store::new();
    let mut tcp = store.receiver();
    for (n, w, h) in [(1, 16385, 2), (2, 16384, 2), (3, 2, 16385), (4, 2, 16384)] {
        let mut msg = request(n);
        let stride = w as usize * 3;
        msg.as_object_mut()
            .unwrap()
            .extend(image(w, h, stride).as_object().unwrap().clone());
        let bytes = noise(stride * h as usize);
        let pending = store.send(&msg, &bytes);
        if w.max(h) > 16384 {
            reply(pending, &msg, Some("webp_dimension_exceeded"));
            store.assert_absent(n);
        } else {
            reply(pending, &msg, None);
            store.received(&mut tcp, n);
            let webp = fs::read(store.path(n, "webp")).unwrap();
            let image = image::load_from_memory_with_format(&webp, ImageFormat::WebP)
                .unwrap()
                .to_rgb8();
            assert_eq!(image.dimensions(), (w, h));
            assert_eq!(image.into_raw(), bytes);
        }
    }
    store.assert_released();
    store.shutdown();
}

#[test]
fn shutdown_drains_stores_already_sent_on_the_listener() {
    let mut store = Store::new();
    let pending: Vec<_> = (1..=3)
        .map(|n| store.send(&request(n), &portrait()))
        .collect();
    store.shutdown();
    for (n, socket) in (1..=3).zip(pending) {
        reply(socket, &request(n), None);
        assert!(store.path(n, "webp").is_file() && store.path(n, "json").is_file());
    }
}

#[test]
fn collisions_never_replace_or_mix_files() {
    let mut store = Store::new();
    let mut tcp = store.receiver();
    store.save(1);
    store.received(&mut tcp, 1);
    let before = store.saved(1);
    let original = fs::read(store.path(1, "webp")).unwrap();
    let mut next = request(1);
    next["session_id"] = json!("8");
    reply(store.send(&next, &noise(210)), &next, None);
    store.received(&mut tcp, "1~1");
    assert_eq!(store.saved(1), before);
    assert_eq!(store.saved("1~1")["session_id"], "8");
    assert_eq!(fs::read(store.path(1, "webp")).unwrap(), original);
    assert_ne!(fs::read(store.path("1~1", "webp")).unwrap(), original);

    // A WebP alone blocks the base name. A JSON symlink alone blocks ~1.
    fs::write(store.path(2, "webp"), b"unrelated").unwrap();
    let outside = store.base.join("outside");
    fs::write(&outside, b"keep").unwrap();
    symlink(&outside, store.path("2~1", "json")).unwrap();
    store.save(2);
    store.received(&mut tcp, "2~2");
    assert_eq!(fs::read(store.path(2, "webp")).unwrap(), b"unrelated");
    assert!(!store.path(2, "json").exists());
    assert!(store.path("2~1", "json").is_symlink());
    assert!(!store.path("2~1", "webp").exists());
    assert_eq!(fs::read(outside).unwrap(), b"keep");
    fs::create_dir(store.path(3, "json")).unwrap();
    store.save(3);
    store.received(&mut tcp, "3~1");
    assert_eq!(fs::read_dir(store.path(3, "json")).unwrap().count(), 0);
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
        store.assert_released();
        total += store.received(&mut fast, n);
    }
    let mut partial = Vec::new();
    slow.read_to_end(&mut partial).unwrap();
    assert!(partial.len() < total);
    store.shutdown();
}

#[test]
fn sender_disconnect_after_handoff_keeps_the_frame() {
    let mut store = Store::new();
    let mut tcp = store.receiver();
    let listener = store.detector();
    let msg = request_with_results(1, 3);
    let socket = store.send(&msg, &portrait());
    let (detector, packet) = detect(&listener);
    drop(socket);
    drop(listener);
    let mut empty = response(&packet.msg, None);
    empty["faces"] = json!([]);
    detector.send_msg(&empty).unwrap();
    store.received(&mut tcp, 1);
    assert_eq!(store.saved(1)["results"], msg["results"]);
    store.save(2);
    store.received(&mut tcp, 2);
    store.assert_released();
    store.shutdown();
}

#[test]
fn saturation_rejects_only_the_new_request() {
    let mut store = Store::new();
    let listener = store.detector();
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
    store.assert_absent(9);
    store.save(10);
    store.assert_released();
    store.shutdown();
}

#[test]
fn storage_byte_limit_includes_the_results_fd() {
    let mut store = Store::new();
    let listener = store.detector();
    // Two 64 MiB padded originals fit exactly. Their result lists put them over 128 MiB.
    let mut msg = request(1);
    let records =
        serde_json::to_vec(&msg.as_object_mut().unwrap().remove("results").unwrap()).unwrap();
    let stride = 64 * 1024 * 1024;
    msg.as_object_mut()
        .unwrap()
        .extend(image(1, 1, stride).as_object().unwrap().clone());
    msg["results_bytes"] = json!(records.len());
    let original = Buffer::new(&msg, Role::Original, &vec![0; stride]).unwrap();
    let results = Buffer::new(&msg, Role::Results, &records).unwrap();
    let first = store.submit(&msg, &original, &results);
    let (detector, packet) = detect(&listener);
    reply(
        store.submit(&msg, &original, &results),
        &msg,
        Some("storage_queue_full"),
    );
    let mut empty = response(&packet.msg, None);
    empty["faces"] = json!([]);
    detector.send_msg(&empty).unwrap();
    reply(first, &msg, None);
    assert_eq!(store.saved(1)["image"]["face_status"], "no_face");
    store.assert_released();
    store.shutdown();
}

#[test]
fn requires_a_mount() {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gate-storage"));
    command.env_remove("GATE_TEST_STORAGE_DIR");
    let mut store = Store::start(command, None);
    reply(
        store.send(&request(1), &portrait()),
        &request(1),
        Some("mount_unavailable"),
    );
    assert_eq!(fs::read_dir(store.base.join("records")).unwrap().count(), 0);
    store.shutdown();
}

#[test]
fn invalid_arrays_reject_the_entire_frame_before_detection_or_delivery() {
    let mut store = Store::new();
    let mut tcp = store.receiver();
    let listener = store.detector();
    let reject = |msg: Value| {
        reply(store.send(&msg, &portrait()), &msg, Some("invalid_result"));
    };
    for key in ["source_id", "request_id"] {
        let mut msg = request(2);
        msg[key] = json!("..");
        reject(msg);
    }
    for (key, value) in [
        ("request_id", "req-2"),
        ("request_id", "req-3-2"),
        ("request_id", "req-2-1"),
        ("request_id", "req-2-02"),
        ("request_id", "req-2-33"),
        ("audit_id", "door-1"),
        ("audit_id", " "),
        ("reason", "  "),
        ("status", "error"),
        ("verdict", "maybe"),
        ("prompt", "unexpected"),
    ] {
        let mut msg = request_with_results(2, 2);
        msg["results"][1][key] = json!(value);
        reject(msg);
    }
    let mut wrong_order = request_with_results(2, 3);
    wrong_order["results"].as_array_mut().unwrap().swap(1, 2);
    reject(wrong_order);
    let mut bad_time = request(2);
    bad_time["received_at_unix_ms"] = json!(u64::MAX);
    reject(bad_time);
    reject(request_with_results(2, MAX_AUDITS + 1));
    reject(request_with_results(2, 0));
    let msg = request(2);
    for raw in [
        b"\xff".as_slice(),
        b"{",
        b"{}",
        br#"[["req-2","door-1",3,"ok","pass","clear"]]"#,
    ] {
        reply(
            store.send_raw(&msg, &portrait(), raw),
            &msg,
            Some("invalid_result"),
        );
    }
    assert!(matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
    drop(listener);
    assert_eq!(fs::read_dir(store.base.join("records")).unwrap().count(), 0);
    store.assert_released();
    store.save(3);
    store.received(&mut tcp, 3);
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
    store.assert_absent(2);
    store.shutdown();
}

#[test]
fn live_retention_uses_saved_at_and_preserves_unrelated_files() {
    let mut store = Store::new();
    let config = store.base.join("storage.yaml");
    for days in [2, 4, 5, 6, 7, 8, 15] {
        store.save(days);
        let mut value = store.saved(days);
        let saved = OffsetDateTime::now_utc() - time::Duration::days(days as i64);
        value["saved_at"] = json!(saved.format(&Rfc3339).unwrap());
        if days == 7 {
            value["frame_id"] = json!(70); // Same layout, unrelated path.
        }
        store.backdate(days, &value);
    }
    for (n, ext) in [(5, "webp"), (6, "json")] {
        let outside = store.base.join(format!("outside.{ext}"));
        fs::rename(store.path(n, ext), &outside).unwrap();
        symlink(&outside, store.path(n, ext)).unwrap();
    }
    store.save(2);
    let mut old = store.saved("2~1");
    old["saved_at"] = store.saved(4)["saved_at"].clone();
    store.backdate("2~1", &old);
    fs::write(store.day().join("notes"), b"keep").unwrap();
    // Each expired frame serves as a signal that the new setting took effect.
    fs::write(&config, "retention_days: 14").unwrap();
    store.wait_deleted(15);
    assert!(store.path(8, "json").exists());
    fs::remove_file(&config).unwrap();
    store.wait_deleted(8); // Default seven days.
    assert!(store.path(4, "json").exists());
    fs::write(&config, "retention_days: 3").unwrap();
    store.wait_deleted(4);
    store.wait_deleted("2~1");
    for n in [2, 5, 6, 7] {
        assert!(store.path(n, "json").is_file());
        assert!(store.path(n, "webp").is_file());
    }
    assert!(store.path(5, "webp").is_symlink());
    assert!(store.path(6, "json").is_symlink());
    assert_eq!(fs::read(store.day().join("notes")).unwrap(), b"keep");
    store.shutdown();
}
