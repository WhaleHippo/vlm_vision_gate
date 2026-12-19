use gate_ipc::{Buffer, Role, Socket, image, matches_response, monotonic_ns};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::Write,
    os::fd::{AsRawFd, BorrowedFd},
    path::PathBuf,
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};

struct Node {
    child: Child,
    control: Socket,
    dir: PathBuf,
}

impl Node {
    fn start() -> Self {
        let dir = env::temp_dir().join(format!(
            "gate-yunet-{}-{}",
            std::process::id(),
            monotonic_ns()
        ));
        fs::create_dir(&dir).unwrap();
        let (control, stdin) = Socket::pair().unwrap();
        control
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_gate-yunet"))
            .stdin(stdin.into_stdio())
            .env("GATE_CONFIG_DIR", &dir)
            .stderr(fs::File::create(dir.join("errors.log")).unwrap())
            .spawn()
            .unwrap();
        let node = Self {
            child,
            control,
            dir,
        };
        let configure = json!({"type":"configure", "listen":node.dir.join("detect.sock")});
        node.control.send_msg(&configure).unwrap();
        let ready = node.control.recv().unwrap().msg;
        assert!(matches_response(&configure, &ready));
        assert_eq!(ready["ok"], true);
        node
    }

    fn connect(&self) -> Socket {
        let socket = Socket::connect(self.dir.join("detect.sock")).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        socket
    }

    fn fd_count(&self) -> usize {
        fs::read_dir(format!("/proc/{}/fd", self.child.id()))
            .unwrap()
            .count()
    }

    fn stop(mut self) -> String {
        let shutdown = json!({"type":"shutdown"});
        self.control.send_msg(&shutdown).unwrap();
        let stopped = self.control.recv().unwrap().msg;
        assert!(matches_response(&shutdown, &stopped));
        assert_eq!(stopped["ok"], true);
        assert!(!self.dir.join("detect.sock").exists());
        assert!(self.child.wait().unwrap().success());
        fs::read_to_string(self.dir.join("errors.log")).unwrap()
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn request(purpose: &str, id: &str, w: u32, h: u32) -> Value {
    let mut req = json!({
        "version":1, "type":"detect", "source_id":"cam", "session_id":"12", "frame_id":44,
        "pts_ns": null, "purpose": purpose, "detection_id":id, "deadline_ns": monotonic_ns() + 4_000_000_000_u64,
    });
    req.as_object_mut().unwrap().extend(
        image(w, h, w as usize * 3 + 11)
            .as_object()
            .unwrap()
            .clone(),
    );
    req
}

fn result(socket: &Socket, request: &Value) -> Value {
    let packet = socket.recv().unwrap();
    assert!(packet.buffers.is_empty());
    assert!(matches_response(request, &packet.msg), "{:?}", packet.msg);
    packet.msg
}

fn error(socket: &Socket, request: &Value, reason: &str) {
    let msg = result(socket, request);
    assert_eq!(msg["ok"], false);
    assert_eq!(msg["error"], reason);
    assert!(msg.get("faces").is_none());
}

#[test]
fn missing_model_expiration_and_damaged_fd_are_distinct_failures() {
    let node = Node::start();
    let socket = node.connect();
    let mut req = request("stream", "expired", 3, 2);
    let buffer = Buffer::new(&req, Role::Original, &[17; 40]).unwrap();
    req["deadline_ns"] = json!(0);
    socket.send(&req, &[&buffer]).unwrap();
    error(&socket, &req, "deadline_exceeded");

    let req = request("storage", "offline", 3, 2);
    socket.send(&req, &[&buffer]).unwrap();
    error(&socket, &req, "model_unavailable");
    fs::write(node.dir.join("yunet.onnx"), b"malformed").unwrap();
    socket.send(&req, &[&buffer]).unwrap();
    error(&socket, &req, "model_unavailable");

    // Bypass sender validation to simulate an identifiable message missing its FD.
    // SAFETY: socket stays alive while duplicating its descriptor.
    let borrowed = unsafe { BorrowedFd::borrow_raw(socket.as_raw_fd()) };
    let mut raw = fs::File::from(borrowed.try_clone_to_owned().unwrap());
    raw.write_all(&serde_json::to_vec(&req).unwrap()).unwrap();
    error(&socket, &req, "invalid_buffer");

    let log = node.stop();
    assert!(log.contains("deadline_exceeded") && log.contains("expired"));
    assert!(log.contains("model_unavailable") && log.contains("offline"));
    assert!(log.contains("invalid_packet"));
}

#[test]
fn repeated_disconnects_release_sockets_and_frames() {
    let node = Node::start();
    let before = node.fd_count();
    let req = request("stream", "cancel", 3, 2);
    let buffer = Buffer::new(&req, Role::Original, &[1; 40]).unwrap();
    for _ in 0..16 {
        for _ in 0..8 {
            let socket = node.connect();
            socket.send(&req, &[&buffer]).unwrap();
        }
        // A new connection remains usable even while others are cancelled.
        let other = node.connect();
        let storage = request("storage", "other", 3, 2);
        other.send(&storage, &[&buffer]).unwrap();
        error(&other, &storage, "model_unavailable");
    }
    let until = Instant::now() + Duration::from_secs(1);
    while node.fd_count() > before && Instant::now() < until {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(node.fd_count(), before);
    node.stop();
}

#[test]
fn management_eof_releases_listener_and_idle_clients() {
    let mut node = Node::start();
    let idle = node.connect();
    node.control.shutdown().unwrap();
    assert!(idle.recv().is_err());
    assert!(node.child.wait().unwrap().success());
    assert!(!node.dir.join("detect.sock").exists());
}

// Run once per OpenCV Zoo model (2023mar and 2026may). YUNET_TEST_DIR
// contains the selected yunet.onnx and scikit-image's 512x512 NASA astronaut.png.
#[test]
#[ignore = "requires YUNET_TEST_DIR with model and NASA astronaut test photo"]
fn cpu_yunet_inverts_portrait_and_landscape_and_isolates_purposes() {
    let fixtures = PathBuf::from(env::var_os("YUNET_TEST_DIR").unwrap());
    let astronaut = ::image::open(fixtures.join("astronaut.png"))
        .unwrap()
        .into_rgb8();
    assert_eq!(astronaut.dimensions(), (512, 512));
    let node = Node::start();
    let storage = node.connect();
    let blank = request("storage", "blank", 256, 196);
    let black = Buffer::new(
        &blank,
        Role::Original,
        &vec![0; blank["size_bytes"].as_u64().unwrap() as usize],
    )
    .unwrap();
    storage.send(&blank, &[&black]).unwrap();
    error(&storage, &blank, "model_unavailable");
    fs::copy(fixtures.join("yunet.onnx"), node.dir.join("yunet.onnx")).unwrap();
    storage.send(&blank, &[&black]).unwrap();
    let empty = result(&storage, &blank);
    assert_eq!(empty["ok"], true, "{empty}");
    assert_eq!(empty["faces"], json!([]));

    // Change geometry on the same workers. The smaller frames require 31
    // pixels of padding on each axis for the dynamic model, without scaling.
    for (w, h, x, y) in [
        (1024, 640, 400, 48),
        (513, 577, 1, 63),
        (640, 1024, 64, 400),
        (577, 513, 63, 1),
        (997, 529, 459, 13),
        (1920, 1080, 1320, 540),
    ] {
        let stream = node.connect();
        let photo = request("storage", "photo", w, h);
        let stride = photo["stride_bytes"].as_u64().unwrap() as usize;
        let mut pixels = vec![0; stride * h as usize];
        for (row, data) in pixels.chunks_exact_mut(stride).enumerate() {
            data[stride - 11..].fill(255);
            if (y..y + 512).contains(&row) {
                let src = (row - y) * 512 * 3;
                data[x * 3..(x + 512) * 3].copy_from_slice(&astronaut.as_raw()[src..src + 512 * 3]);
            }
        }
        let buffer = Buffer::new(&photo, Role::Original, &pixels).unwrap();
        let mut expired = request("stream", "late", w, h);
        expired["deadline_ns"] = json!(0);
        storage.send(&photo, &[&buffer]).unwrap();
        stream.send(&expired, &[&buffer]).unwrap();
        error(&stream, &expired, "deadline_exceeded");
        drop(stream);
        let stream = node.connect();
        let live = request("stream", "live", w, h);
        stream.send(&live, &[&buffer]).unwrap();
        // Do not drain the storage response until the new stream has responded.
        for reply in [result(&stream, &live), result(&storage, &photo)] {
            assert_eq!(reply["ok"], true, "{reply}");
            let boxes: Vec<[usize; 4]> = serde_json::from_value(reply["faces"].clone()).unwrap();
            eprintln!("{w}x{h} {} {boxes:?}", reply["purpose"]);
            assert_eq!(boxes.len(), 1);
            let [left, top, width, height] = boxes[0];
            // Merely containing the face center can hide a padding offset.
            assert!((left + width / 2).abs_diff(x + 225) <= 12);
            assert!((top + height / 2).abs_diff(y + 114) <= 12);
            assert!((60..150).contains(&width) && (65..155).contains(&height));
        }
        assert_eq!(buffer.bytes(), pixels);
    }
    node.stop();
}

#[test]
fn unread_storage_replies_do_not_block_stream_or_shutdown() {
    let node = Node::start();
    let blocked = node.connect();
    let mut request_to_skip = request("storage", "skip", 3, 2);
    request_to_skip["deadline_ns"] = json!(0);
    let buffer = Buffer::new(&request_to_skip, Role::Original, &[2; 40]).unwrap();
    // Saturate the writer without ever reading its responses.
    for i in 0..700 {
        request_to_skip["detection_id"] = json!(format!("skip-{i}"));
        if blocked.send(&request_to_skip, &[&buffer]).is_err() {
            break;
        }
    }
    let stream = node.connect();
    let req = request("stream", "new", 3, 2);
    stream.send(&req, &[&buffer]).unwrap();
    error(&stream, &req, "model_unavailable");
    node.stop();
}
