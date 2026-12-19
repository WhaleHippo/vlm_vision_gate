use gate_ipc::{Buffer, Listener, Packet, Role, Socket, image, monotonic_ns, response};
use rust_h264::{
    decoder::{Frame, OrderedDecoder},
    nal::parse_annex_b,
};
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(3);

fn wait<T>(poll: impl Fn() -> io::Result<T>) -> T {
    let start = Instant::now();
    loop {
        match poll() {
            Ok(res) => return res,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && start.elapsed() < TIMEOUT => {
                thread::sleep(Duration::from_millis(1))
            }
            Err(e) => panic!("accept: {e}"),
        }
    }
}

struct Fixture {
    child: Child,
    mgmt: Socket,
    config: Value,
    ingest: Socket,
    detector: Listener,
    media: TcpListener,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Fixture {
    fn new() -> Self {
        let media = TcpListener::bind("127.0.0.1:0").unwrap();
        media.set_nonblocking(true).unwrap();
        let dir = format!("/tmp/vg-stream-{}-{}", std::process::id(), monotonic_ns());
        let config = json!({"type":"configure","source_id":"front","generation":1,"listen":dir,
            "yunet_socket":format!("{dir}-detect"),"fps":30,"bitrate_bps":1000000,"long_edge_px":640});
        let detector = Listener::bind(config["yunet_socket"].as_str().unwrap()).unwrap();
        detector.set_nonblocking(true).unwrap();
        let (mgmt, child_end) = Socket::pair().unwrap();
        mgmt.set_read_timeout(Some(TIMEOUT)).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_gate-stream"))
            .stdin(child_end.into_stdio())
            .stderr(Stdio::piped())
            .env("GATE_RTSP_ADDR", media.local_addr().unwrap().to_string())
            .env("GATE_PUBLISH_USER", "test")
            .env("GATE_PUBLISH_PASSWORD", "test")
            .spawn()
            .unwrap();
        mgmt.send_msg(&config).unwrap();
        let ready = mgmt.recv().unwrap().msg;
        assert_eq!(ready["type"], "ready");
        assert_eq!(ready["ok"], true);
        let ingest = Socket::connect(&dir).unwrap();
        assert!(media.accept().is_err());
        Self {
            child,
            mgmt,
            config,
            ingest,
            detector,
            media,
        }
    }

    fn frame(&self, session: u64, id: u64, pts: u64, (width, height): (u32, u32)) -> Buffer {
        let stride = 3 * width as usize + 13;
        let mut msg = image(width, height, stride);
        msg.as_object_mut().unwrap().extend(json!({
            "type":"frame","source_id":"front","session_id":session.to_string(),"frame_id":id,"pts_ns":pts,
            "received_at_unix_ms":1_797_639_332_123_u64
        }).as_object().unwrap().clone());
        let mut pixels = vec![99; stride * height as usize];
        for row in pixels.chunks_exact_mut(stride) {
            for (x, pixel) in row.chunks_exact_mut(3).enumerate() {
                pixel.fill(if x % 16 < 8 { 0 } else { 255 });
            }
        }
        let buffer = Buffer::new(&msg, Role::Original, &pixels).unwrap();
        self.ingest.send(&msg, &[&buffer]).unwrap();
        buffer
    }

    fn detect(&self, id: u64) -> (Socket, Packet) {
        let socket = wait(|| self.detector.accept());
        socket.set_read_timeout(Some(TIMEOUT)).unwrap();
        let req = socket.recv().unwrap();
        assert_eq!(req.msg["type"], "detect");
        assert_eq!(req.msg["source_id"], "front");
        assert_eq!(req.msg["frame_id"], id);
        assert_eq!(req.msg["purpose"], "stream");
        assert!(req.msg["deadline_ns"].as_u64().unwrap() > monotonic_ns());
        (socket, req)
    }

    fn respond(&self, id: u64, faces: Value) {
        let (socket, req) = self.detect(id);
        let mut reply = response(&req.msg, None);
        reply["faces"] = faces;
        socket.send_msg(&reply).unwrap();
    }

    fn state(&self, generation: u64) -> Value {
        let state = self.mgmt.recv().unwrap().msg;
        assert_eq!(state["type"], "stream_state");
        assert_eq!(state["source_id"], "front");
        assert_eq!(state["generation"], generation);
        state
    }

    fn update(&mut self, generation: u64, size: u32) {
        self.config["generation"] = json!(generation);
        self.config["long_edge_px"] = json!(size);
        self.mgmt.send_msg(&self.config).unwrap();
        thread::sleep(Duration::from_millis(15));
    }

    fn stop(mut self) -> String {
        self.mgmt.send_msg(&json!({"type":"shutdown"})).unwrap();
        assert_eq!(self.mgmt.recv().unwrap().msg["type"], "stopped");
        assert!(self.child.wait().unwrap().success());
        assert!(Socket::connect(self.config["listen"].as_str().unwrap()).is_err());
        let mut log = String::new();
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut log)
            .unwrap();
        assert!(!log.contains("dGVzdDp0ZXN0"));
        log
    }

    fn announce(&self) -> BufReader<TcpStream> {
        let (peer, _) = wait(|| self.media.accept());
        peer.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut connection = BufReader::new(peer);
        let headers = request(&mut connection, "ANNOUNCE", 1);
        let length: usize = headers
            .lines()
            .find_map(|l| l.strip_prefix("Content-Length: "))
            .unwrap()
            .parse()
            .unwrap();
        let mut body = vec![0; length];
        connection.read_exact(&mut body).unwrap();
        let sdp = std::str::from_utf8(&body).unwrap();
        assert!(sdp.contains("H264/90000"));
        assert!(sdp.contains("sprop-parameter-sets="));
        connection
    }

    fn record(&self) -> BufReader<TcpStream> {
        let mut conn = self.announce();
        conn.get_mut()
            .write_all(b"RTSP/1.0 200 OK\r\nCSeq: 1\r\n\r\n")
            .unwrap();
        assert!(
            request(&mut conn, "SETUP", 2)
                .contains("RTP/AVP/TCP;unicast;interleaved=0-1;mode=record")
        );
        conn.get_mut().write_all(b"RTSP/1.0 200 OK\r\nCSeq: 2\r\nSession: abc;timeout=60\r\nTransport: RTP/AVP/TCP;interleaved=0-1\r\n\r\n").unwrap();
        assert!(request(&mut conn, "RECORD", 3).contains("Session: abc\r\n"));
        conn.get_mut()
            .write_all(b"RTSP/1.0 200 OK\r\nCSeq: 3\r\n\r\n")
            .unwrap();
        conn
    }
}

fn request(conn: &mut BufReader<TcpStream>, method: &str, seq: u32) -> String {
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        assert!(conn.read_line(&mut headers).unwrap() > 0);
    }
    let suffix = if seq == 2 { "/trackID=0" } else { "" };
    assert!(headers.starts_with(&format!(
        "{method} rtsp://{}/front{suffix} RTSP/1.0\r\n",
        conn.get_ref().local_addr().unwrap()
    )));
    assert!(headers.contains(&format!("CSeq: {seq}\r\n")));
    assert!(headers.contains("Authorization: Basic dGVzdDp0ZXN0\r\n"));
    headers
}

// Reassemble the TCP-interleaved RTP stream, including fragmented NALs,
// independently of the encoder and publisher's packetization.
fn receive(conn: &mut impl Read, stream: &mut Vec<u8>) -> u32 {
    let mut timestamp = None;
    let mut seq = None;
    loop {
        let mut header = [0; 16];
        conn.read_exact(&mut header).unwrap();
        assert_eq!(&header[..2], b"$\x00");
        assert_eq!(header[4], 0x80);
        assert_eq!(header[5] & 127, 96);
        let size = u16::from_be_bytes([header[2], header[3]]) as usize - 12;
        let n = u16::from_be_bytes([header[6], header[7]]);
        assert_eq!(seq.unwrap_or(n), n);
        seq = Some(n.wrapping_add(1));
        let ts = u32::from_be_bytes(header[8..12].try_into().unwrap());
        assert_eq!(*timestamp.get_or_insert(ts), ts);
        let mut data = vec![0; size];
        conn.read_exact(&mut data).unwrap();
        if data[0] & 31 == 28 {
            if data[1] & 128 != 0 {
                stream.extend_from_slice(&[0, 0, 0, 1, data[0] & 0xe0 | data[1] & 31]);
            }
            stream.extend_from_slice(&data[2..]);
        } else {
            stream.extend_from_slice(&[0, 0, 0, 1]);
            stream.extend_from_slice(&data);
        }
        if header[5] & 128 != 0 {
            return ts;
        }
    }
}

fn decode(bytes: &[u8]) -> Vec<Frame> {
    let mut decoder = OrderedDecoder::new();
    let mut frames = Vec::new();
    for nal in parse_annex_b(bytes) {
        frames.extend(decoder.decode_nal(&nal).unwrap());
    }
    frames.extend(decoder.flush());
    frames
}

#[test]
fn blur_reuse_expiry_and_whole_frame_fallback() {
    let app = Fixture::new();
    let shape = (160, 96);
    let source = app.frame(1, 0, 0, shape);
    let mut receiver = app.record();
    app.respond(0, json!([[0, 0, 64, 96], [96, 0, 64, 96]]));
    let mut bytes = Vec::new();
    let t0 = receive(&mut receiver, &mut bytes);
    let state = app.state(1);
    assert_eq!(state["ok"], true);
    assert_eq!(state["path"], "/front");
    assert_eq!(state["fps"], 30);
    assert_eq!(source.bytes()[24], 255);
    for i in 1..=3 {
        app.frame(1, i, i * 1_000_000_000 / 30, shape);
        if i == 3 {
            app.respond(i, json!([]));
        }
        assert_eq!(
            receive(&mut receiver, &mut bytes).wrapping_sub(t0),
            i as u32 * 3000
        );
    }
    app.frame(1, 4, 200_000_000, shape);
    app.respond(4, json!([[0, 0, 64, 96], [96, 0, 1, 1]]));
    receive(&mut receiver, &mut bytes);
    app.frame(1, 5, 300_000_000, shape);
    let (_slow, _req) = app.detect(5);
    receive(&mut receiver, &mut bytes);
    app.frame(1, 6, 400_000_000, shape);
    app.respond(6, json!([[159, 40, 3, 4]]));
    receive(&mut receiver, &mut bytes);
    app.frame(1, 7, 500_000_000, shape);
    let (socket, req) = app.detect(7);
    socket.send_msg(&response(&req.msg, Some("busy"))).unwrap();
    receive(&mut receiver, &mut bytes);
    let log = app.stop();
    for status in [
        "face=no_face",
        "face=blurred",
        "error=blur_failed",
        "error=detector_timeout",
        "error=invalid_coordinates",
        "error=detector_error",
    ] {
        assert!(log.contains(status), "{log}");
    }
    let frames = decode(&bytes);
    assert_eq!(frames.len(), 8);
    for (i, frame) in frames.iter().enumerate() {
        assert_eq!((frame.width, frame.height), shape);
        for x in [32, 80, 128] {
            let row = &frame.y[48 * 160 + x..48 * 160 + x + 16];
            let range = row.iter().max().unwrap() - row.iter().min().unwrap();
            if i < 3 && x != 80 {
                assert!(range < 80, "frame {i} x={x} contrast {range}");
            } else {
                assert!(range > 140, "frame {i} x={x} contrast {range}");
            }
        }
    }
}

#[test]
fn publish_portrait_restore_and_reconfigure() {
    let mut app = Fixture::new();
    let portrait = (1080, 1920);
    app.frame(3, 0, 0, portrait);
    let mut a = app.record();
    app.respond(0, json!([]));
    let mut data = Vec::new();
    receive(&mut a, &mut data);
    assert_eq!(app.state(1)["ok"], true);
    let first = decode(&data).pop().unwrap();
    assert_eq!((first.width, first.height), (360, 640));

    app.update(2, 320);
    app.frame(3, 1, 200_000_000, portrait);
    let mut rejected = app.announce();
    rejected
        .get_mut()
        .write_all(b"RTSP/1.0 403 Forbidden\r\nCSeq: 1\r\n\r\n")
        .unwrap();
    let mut restored = app.record();
    app.respond(1, json!([]));
    data.clear();
    receive(&mut restored, &mut data);
    let result = app.state(2);
    assert_eq!(result["ok"], false);
    assert_eq!(result["restored"], true);
    assert_eq!(decode(&data)[0].width, 360);

    app.update(3, 320);
    app.frame(3, 2, 400_000_000, portrait);
    let mut b = app.record();
    app.respond(2, json!([]));
    data.clear();
    receive(&mut b, &mut data);
    assert_eq!(app.state(3)["long_edge_px"], 320);
    assert_eq!(decode(&data)[0].width, 180);
    app.stop();
}

#[test]
fn stale_detection_and_input_cannot_cross_sessions() {
    let app = Fixture::new();
    let dims = (64, 48);
    app.frame(3, 5, 0, dims);
    let mut a = app.record();
    let (socket, req) = app.detect(5);
    let mut old = response(&req.msg, None);
    old["faces"] = json!([[0, 0, 64, 48]]);
    socket.send_msg(&old).unwrap();
    receive(&mut a, &mut Vec::new());
    assert_eq!(app.state(1)["ok"], true);
    app.frame(4, 0, 0, dims);
    let mut b = app.record();
    let (socket, req) = app.detect(0);
    socket.send_msg(&old).unwrap();
    let mut result = response(&req.msg, None);
    result["faces"] = json!([]);
    socket.send_msg(&result).unwrap();
    let mut data = Vec::new();
    receive(&mut b, &mut data);
    let frame = decode(&data).pop().unwrap();
    assert!(frame.y[12].abs_diff(frame.y[4]) > 150);
    app.frame(3, 100, 200_000_000, dims);
    thread::sleep(Duration::from_millis(20));
    assert!(app.media.accept().is_err());
    app.frame(4, 1, 200_000_000, dims);
    let (pending, _) = app.detect(1);
    app.stop();
    assert!(pending.recv().is_err());
}

#[test]
fn shutdown_cancels_start_before_rtsp_acceptance() {
    let app = Fixture::new();
    app.frame(1, 0, 0, (64, 48));
    let mut stalled = app.announce();
    app.stop();
    assert_eq!(stalled.read(&mut [0]).unwrap(), 0);
}

#[test]
fn each_source_rate_preserves_frame_count_and_limits_detections() {
    for fps in [5, 10, 20, 25, 30] {
        let app = Fixture::new();
        let mut stream = Vec::new();
        let mut connection = None;
        let mut previous = None;
        let mut origin = None;
        let mut detections = 0;
        for i in 0..fps {
            let ns = i * 1_000_000_000 / fps;
            app.frame(1, i, ns, (64, 48));
            let reader = connection.get_or_insert_with(|| app.record());
            let window = ns / 100_000_000;
            if previous != Some(window) {
                app.respond(i, json!([]));
                previous = Some(window);
                detections += 1;
            }
            let ts = receive(reader, &mut stream);
            assert_eq!(
                ts.wrapping_sub(*origin.get_or_insert(ts)),
                (i * 90_000 / fps) as u32
            );
            if i == 0 {
                assert_eq!(app.state(1)["ok"], true);
            }
        }
        assert_eq!(detections, fps.min(10));
        assert_eq!(decode(&stream).len() as u64, fps);
        assert!(app.detector.accept().is_err());
        assert!(app.media.accept().is_err());
        app.stop();
    }
}

#[test]
fn jittered_ten_fps_detects_every_frame_through_bitrate_adjustment() {
    let app = Fixture::new();
    let mut stream = Vec::new();
    let mut connection = None;
    let mut first = None;
    for i in 0..20 {
        let ms = i * 100 - i % 2;
        app.frame(1, i, ms * 1_000_000, (64, 48));
        let reader = connection.get_or_insert_with(|| app.record());
        app.respond(i, json!([]));
        let pts = receive(reader, &mut stream);
        assert_eq!(pts.wrapping_sub(*first.get_or_insert(pts)), ms as u32 * 90);
        if i == 0 {
            assert_eq!(app.state(1)["ok"], true);
        }
    }
    assert_eq!(decode(&stream).len(), 20);
    assert!(app.media.accept().is_err());
    app.stop();
}

#[test]
fn unsupported_update_preserves_the_active_rtsp_connection() {
    let mut app = Fixture::new();
    let dims = (16_386, 128);
    app.frame(1, 0, 0, dims);
    let mut reader = app.record();
    let mut stream = Vec::new();
    app.respond(0, json!([]));
    receive(&mut reader, &mut stream);
    assert_eq!(app.state(1)["ok"], true);
    app.update(2, dims.0);
    app.frame(1, 1, 100_000_000, dims);
    let state = app.state(2);
    assert_eq!(state["error"], "unsupported_resolution");
    assert_eq!(state["restored"], true);
    app.respond(1, json!([]));
    receive(&mut reader, &mut stream);
    assert_eq!(decode(&stream).len(), 2);
    assert!(app.media.accept().is_err());
    app.stop();
}

#[test]
fn detector_restart_invalidates_coordinates_within_the_same_window() {
    let mut app = Fixture::new();
    let dims = (64, 48);
    app.frame(1, 0, 0, dims);
    let mut reader = app.record();
    let mut stream = Vec::new();
    app.respond(0, json!([[0, 0, 64, 48]]));
    receive(&mut reader, &mut stream);
    assert_eq!(app.state(1)["ok"], true);
    app.mgmt
        .send_msg(&json!({"type":"detector_reset"}))
        .unwrap();
    // The management reader rejects this invalid update synchronously. Its
    // response confirms the preceding reset was read before the next picture.
    app.update(2, 1);
    assert_eq!(app.state(2)["error"], "invalid_settings");
    app.frame(1, 1, 34_000_000, dims);
    receive(&mut reader, &mut stream);
    assert!(app.detector.accept().is_err());
    app.frame(1, 2, 100_000_000, dims);
    app.respond(2, json!([[0, 0, 64, 48]]));
    receive(&mut reader, &mut stream);
    let frames = decode(&stream);
    assert_eq!(frames.len(), 3);
    for (i, frame) in frames.iter().enumerate() {
        let contrast = frame.y[24 * 64 + 20].abs_diff(frame.y[24 * 64 + 28]);
        assert_eq!(contrast > 140, i == 1);
    }
    assert!(app.stop().contains("error=detector_reset"));
}

#[test]
fn failed_restore_ends_publication_without_local_retry() {
    let mut app = Fixture::new();
    app.frame(1, 0, 0, (64, 48));
    let mut receiver = app.record();
    app.respond(0, json!([]));
    receive(&mut receiver, &mut Vec::new());
    assert_eq!(app.state(1)["ok"], true);
    app.update(2, 32);
    app.frame(1, 1, 200_000_000, (64, 48));
    for _ in 0..2 {
        app.announce()
            .get_mut()
            .write_all(b"RTSP/1.0 403 Forbidden\r\nCSeq: 1\r\n\r\n")
            .unwrap();
    }
    let result = app.state(2);
    assert_eq!(result["ok"], false);
    assert_eq!(result["restored"], false);
    assert!(app.mgmt.recv().is_err());
    assert!(!app.child.wait().unwrap().success());
    assert!(app.media.accept().is_err());
}
