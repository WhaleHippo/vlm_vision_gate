use base64::{Engine, engine::general_purpose::STANDARD};
use gate_ipc::{Listener, Packet, Socket, monotonic_ns};
use h264r::{Config, Encoder, FrameView, Profile};
use mp4::{AvcConfig, Mp4Config, Mp4Sample, Mp4Writer, TrackConfig};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{self, BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(3);

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("ingest-{}-{}", std::process::id(), monotonic_ns()));
        fs::create_dir(&path).unwrap();
        Temp(path)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Node {
    child: Child,
    control: Socket,
}
impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Node {
    fn start(adapter: &str, endpoint: &str, audit: bool) -> Self {
        let (control, peer) = Socket::pair().unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_gate-ingest"))
            .stdin(peer.into_stdio())
            .spawn()
            .unwrap();
        control.set_read_timeout(Some(WAIT)).unwrap();
        control
            .send_msg(
                &json!({"type":"configure","source_id":"clip","kind":"video",
            "adapter":adapter,"endpoint":endpoint,"audit":audit}),
            )
            .unwrap();
        let ready = control.recv().unwrap().msg;
        assert_eq!(ready["type"], "ready");
        assert_eq!(ready["ok"], true);
        Self { child, control }
    }

    fn state(&self, state: &str) -> Value {
        let msg = self.control.recv().unwrap().msg;
        assert_eq!(msg["type"], "input_state");
        assert_eq!(msg["source_id"], "clip");
        assert_eq!(msg["state"], state, "{msg}");
        msg["session_id"].clone()
    }

    fn subscribe(&self, dir: &Temp, route: &str) -> Socket {
        let path = dir.0.join(route);
        let listener = Listener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        self.control
            .send_msg(&json!({"type":"subscribe","source_id":"clip","route":route,"socket":path}))
            .unwrap();
        let start = Instant::now();
        loop {
            match listener.accept() {
                Ok(s) => {
                    s.set_read_timeout(Some(WAIT)).unwrap();
                    return s;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && start.elapsed() < WAIT => {
                    thread::sleep(Duration::from_millis(2))
                }
                Err(e) => panic!("subscription {e}"),
            }
        }
    }

    fn stop(&mut self) {
        self.control.send_msg(&json!({"type":"shutdown"})).unwrap();
        assert_eq!(self.control.recv().unwrap().msg["type"], "stopped");
        assert!(self.child.wait().unwrap().success());
    }
}

fn encoded(w: u32, h: u32, count: u32) -> (h264r::AvccConfig, Vec<Vec<u8>>) {
    let mut cfg = Config::new(w, h);
    cfg.profile = Profile::ConstrainedBaseline;
    cfg.annexb = false;
    cfg.fps_num = 10;
    let mut encoder = Encoder::new(cfg).unwrap();
    let (w, h) = (w as usize, h as usize);
    let uv = vec![128; w * h / 4];
    let packets = (0..count)
        .map(|i| {
            let y = vec![if i < 5 { 32 } else { 210 }; w * h];
            encoder
                .send(
                    FrameView::I420 {
                        width: w as u32,
                        height: h as u32,
                        y: &y,
                        y_stride: w,
                        u: &uv,
                        u_stride: w / 2,
                        v: &uv,
                        v_stride: w / 2,
                    },
                    i as i64,
                )
                .unwrap();
            encoder.receive().unwrap().data
        })
        .collect();
    (
        h264r::AvccConfig::parse(&encoder.config_record().unwrap()).unwrap(),
        packets,
    )
}
fn nals(mut data: &[u8]) -> Vec<&[u8]> {
    let mut parts = vec![];
    while !data.is_empty() {
        let size = u32::from_be_bytes(data[..4].try_into().unwrap()) as usize;
        parts.push(&data[4..4 + size]);
        data = &data[4 + size..];
    }
    parts
}
fn clip(dir: &Temp, count: u32) -> PathBuf {
    let path = dir.0.join("clip.mp4");
    let (avcc, packets) = encoded(64, 32, count);
    let mut writer = Mp4Writer::write_start(
        File::create(&path).unwrap(),
        &Mp4Config {
            major_brand: "isom".parse().unwrap(),
            minor_version: 0,
            compatible_brands: vec![],
            timescale: 1000,
        },
    )
    .unwrap();
    writer
        .add_track(&TrackConfig::from(AvcConfig {
            width: 64,
            height: 32,
            seq_param_set: avcc.sps_nals[0].clone(),
            pic_param_set: avcc.pps_nals[0].clone(),
        }))
        .unwrap();
    for (i, data) in packets.into_iter().enumerate() {
        writer
            .write_sample(
                1,
                &Mp4Sample {
                    start_time: i as u64 * 100,
                    duration: 100,
                    rendering_offset: 0,
                    is_sync: i == 0,
                    bytes: data.into(),
                },
            )
            .unwrap();
    }
    writer.write_end().unwrap();
    path
}

fn frame(socket: &Socket, session: &Value) -> Packet {
    let pkt = socket.recv().unwrap();
    assert_eq!(pkt.msg["source_id"], "clip");
    assert_eq!(pkt.msg["session_id"], *session);
    assert_eq!(pkt.msg["type"], "frame");
    assert_eq!(pkt.msg["pixel_format"], "RGB8");
    assert_eq!(pkt.buffers.len(), 1);
    assert_eq!(pkt.msg["size_bytes"], pkt.buffers[0].bytes().len());
    pkt
}

#[test]
fn mp4_playback_two_routes_stall_resubscribe_and_eof() {
    let dir = Temp::new();
    let path = clip(&dir, 27);
    let mut node = Node::start("file", path.to_str().unwrap(), true);
    thread::sleep(Duration::from_millis(180));
    let audit = node.subscribe(&dir, "audit");
    let session = node.state("ready");
    let start = Instant::now();
    let a = frame(&audit, &session);
    assert_eq!(a.msg["frame_id"], 1);
    assert_eq!(a.msg["pts_ns"], 0);
    assert_eq!(a.msg["width"], 64);
    assert_eq!(a.msg["height"], 32);
    assert_eq!(a.msg["stride_bytes"], 192);
    assert!(a.buffers[0].bytes()[0] < 40);
    let stream = node.subscribe(&dir, "stream");
    let mut s = frame(&stream, &session);
    assert_ne!(s.msg["frame_id"], 1);
    while s.msg["frame_id"].as_u64().unwrap() < 6 {
        s = frame(&stream, &session);
    }
    let b = frame(&audit, &session);
    assert_eq!(b.msg["frame_id"], 6);
    assert_eq!(b.msg["pts_ns"], 500_000_000u64);
    assert_eq!(s.msg, b.msg);
    assert_eq!(s.buffers[0].bytes(), b.buffers[0].bytes());
    assert!(b.buffers[0].bytes()[0] > 190);
    assert!(start.elapsed() >= Duration::from_millis(350));
    // Stop reading the stream long enough to fill its kernel and application queues.
    for expected in [11, 16, 21] {
        assert_eq!(frame(&audit, &session).msg["frame_id"], expected);
    }
    let mut ids = vec![];
    while ids.last().copied().unwrap_or(0) < 21 {
        ids.push(frame(&stream, &session).msg["frame_id"].as_u64().unwrap());
    }
    assert!(ids.windows(2).any(|w| w[1] > w[0] + 1), "{ids:?}");
    node.control
        .send_msg(&json!({"type":"unsubscribe","source_id":"clip","route":"stream"}))
        .unwrap();
    thread::sleep(Duration::from_millis(150));
    let next = node.subscribe(&dir, "stream");
    assert!(frame(&next, &session).msg["frame_id"].as_u64().unwrap() >= 23);
    assert_eq!(frame(&audit, &session).msg["frame_id"], 26);
    assert_eq!(node.state("ended"), session);
    assert!(start.elapsed() >= Duration::from_millis(2400));
    thread::sleep(Duration::from_millis(150));
    node.stop();
}

#[test]
fn unassigned_audit_is_ignored_and_file_error_is_terminal() {
    let dir = Temp::new();
    let path = clip(&dir, 5);
    let mut node = Node::start("file", path.to_str().unwrap(), false);
    let socket = dir.0.join("audit");
    let listener = Listener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    node.control
        .send_msg(&json!({"type":"subscribe","route":"audit","source_id":"clip","socket":socket}))
        .unwrap();
    let id = node.state("ready");
    assert_eq!(node.state("ended"), id);
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    node.stop();

    fs::write(&path, b"invalid mp4").unwrap();
    let mut node = Node::start("file", path.to_str().unwrap(), false);
    let error = node.control.recv().unwrap().msg;
    assert_eq!(error["state"], "error");
    assert!(error["error"].is_string());
    node.stop();
}

fn request(socket: &mut BufReader<TcpStream>, method: &str, seq: u32, headers: &str, body: &str) {
    let mut line = String::new();
    socket.read_line(&mut line).unwrap();
    assert!(line.starts_with(method));
    assert!(!line.contains("secret"));
    loop {
        line.clear();
        assert!(socket.read_line(&mut line).unwrap() > 0);
        if line == "\r\n" {
            break;
        }
    }
    write!(
        socket.get_mut(),
        "RTSP/1.0 200 OK\r\nCSeq: {seq}\r\n{headers}Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

fn rtsp_server(listener: TcpListener) {
    for (w, h) in [(64, 32), (32, 64)] {
        let mut socket = BufReader::new(listener.accept().unwrap().0);
        socket.get_mut().set_read_timeout(Some(WAIT)).unwrap();
        let (avcc, data) = encoded(w, h, 1);
        let sets = nals(&data[0]);
        let sdp = format!(
            "v=0\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1;sprop-parameter-sets={},{}\r\na=control:trackID=1\r\n",
            STANDARD.encode(&avcc.sps_nals[0]),
            STANDARD.encode(&avcc.pps_nals[0])
        );
        request(&mut socket, "DESCRIBE", 1, "", &sdp);
        request(
            &mut socket,
            "SETUP",
            2,
            "Session: x;timeout=60\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n",
            "",
        );
        request(&mut socket, "PLAY", 3, "Session: x\r\n", "");
        let slice = sets.iter().find(|n| n[0] & 31 == 5).unwrap();
        let halves = (&slice[1..slice.len() / 2], &slice[slice.len() / 2..]);
        for (i, part) in [halves.0, halves.1].into_iter().enumerate() {
            let mut pkt = vec![b'$', 0];
            pkt.extend(((14 + part.len()) as u16).to_be_bytes());
            pkt.extend([
                128,
                96 + 128 * i as u8,
                0,
                i as u8,
                0,
                0,
                1,
                0,
                0,
                0,
                0,
                1,
                124,
                if i == 0 { 133 } else { 69 },
            ]);
            pkt.extend(part);
            socket.get_mut().write_all(&pkt).unwrap();
        }
        thread::sleep(Duration::from_millis(100));
        if w == 32 {
            socket
                .get_mut()
                .write_all(&[b'$', 1, 0, 8, 129, 203, 0, 1, 0, 0, 0, 1])
                .unwrap();
        }
    }
}

#[test]
fn rtsp_fu_a_reconnect_rotated_input_and_normal_bye() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("rtsp://test:secret@{}/clip", server.local_addr().unwrap());
    let server = thread::spawn(move || rtsp_server(server));
    let dir = Temp::new();
    let mut node = Node::start("rtsp", &url, true);
    let audit = node.subscribe(&dir, "audit");
    let first = node.state("ready");
    let pkt = frame(&audit, &first);
    assert_eq!(pkt.msg["width"], 64);
    assert_eq!(pkt.msg["height"], 32);
    assert_eq!(pkt.msg["frame_id"], 1);
    assert_eq!(node.state("disconnected"), first);
    let second = node.state("ready");
    let number = |id: &Value| id.as_str().unwrap().parse::<u64>().unwrap();
    assert!(number(&second) > number(&first));
    let pkt = frame(&audit, &second);
    assert_eq!(pkt.msg["width"], 32);
    assert_eq!(pkt.msg["height"], 64);
    assert_eq!(pkt.msg["stride_bytes"], 96);
    assert_eq!(pkt.msg["frame_id"], 1);
    assert_eq!(node.state("ended"), second);
    server.join().unwrap();
    node.stop();
}

#[test]
fn audit_unavailable_at_start_recovers_without_rewind() {
    let dir = Temp::new();
    let path = clip(&dir, 12);
    let mut node = Node::start("file", path.to_str().unwrap(), true);
    node.control
        .send_msg(&json!({"type":"unsubscribe","route":"audit","source_id":"clip"}))
        .unwrap();
    let session = node.state("ready");
    let stream = node.subscribe(&dir, "stream");
    let active = frame(&stream, &session);
    let audit = node.subscribe(&dir, "audit");
    let candidate = frame(&audit, &session);
    assert!(candidate.msg["frame_id"].as_u64() > active.msg["frame_id"].as_u64());
    node.stop();
}
