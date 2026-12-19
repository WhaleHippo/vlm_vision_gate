use super::Preview;
use base64::{Engine, engine::general_purpose::STANDARD};
use h264r::{AvccConfig, Config, Encoder, FrameView, Profile};
use std::{
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
    thread,
    time::{Duration, Instant},
};

fn reply(socket: &mut BufReader<TcpStream>, method: &str, seq: u8, extra: &str, body: &str) {
    let mut request = String::new();
    while !request.ends_with("\r\n\r\n") {
        assert_ne!(socket.read_line(&mut request).unwrap(), 0);
    }
    assert!(request.starts_with(method));
    write!(
        socket.get_mut(),
        "RTSP/1.0 200 OK\r\nCSeq: {seq}\r\n{extra}Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

#[test]
fn receives_real_h264_over_tcp_and_releases_reader_on_drop() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let player = Preview::start(listener.local_addr().unwrap().port(), "clip".into()).unwrap();
    let mut socket = BufReader::new(listener.accept().unwrap().0);
    socket
        .get_mut()
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut config = Config::new(32, 18);
    config.profile = Profile::ConstrainedBaseline;
    config.annexb = false;
    config.num_refs = 1;
    let mut encoder = Encoder::new(config).unwrap();
    let avcc = AvccConfig::parse(&encoder.config_record().unwrap()).unwrap();
    let sdp = format!(
        "v=0\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n\
         a=fmtp:96 sprop-parameter-sets={},{}\r\na=control:trackID=0\r\n",
        STANDARD.encode(&avcc.sps_nals[0]),
        STANDARD.encode(&avcc.pps_nals[0])
    );
    reply(&mut socket, "DESCRIBE", 1, "", &sdp);
    reply(
        &mut socket,
        "SETUP",
        2,
        "Session: a\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n",
        "",
    );
    reply(&mut socket, "PLAY", 3, "", "");

    for (seq, y) in [16, 235].into_iter().enumerate() {
        let frame = FrameView::I420 {
            width: 32,
            height: 18,
            y: &[y; 576],
            y_stride: 32,
            u: &[128; 144],
            u_stride: 16,
            v: &[128; 144],
            v_stride: 16,
        };
        encoder.send(frame, seq as i64).unwrap();
        let packet = encoder.receive().unwrap();
        let nal = &packet.data[4..];
        assert_eq!(
            u32::from_be_bytes(packet.data[..4].try_into().unwrap()) as usize,
            nal.len()
        );
        let mut bytes = vec![b'$', 0];
        bytes.extend(((nal.len() + 12) as u16).to_be_bytes());
        bytes.extend([128, 224, 0, seq as u8]);
        bytes.extend((seq as u32 * 3000).to_be_bytes());
        bytes.extend(1u32.to_be_bytes());
        bytes.extend(nal);
        socket.get_mut().write_all(&bytes).unwrap();
        let start = Instant::now();
        let jpeg = loop {
            let data = player.frame().unwrap();
            if !data.is_empty() {
                break data;
            }
            assert!(start.elapsed() < Duration::from_secs(2));
            thread::sleep(Duration::from_millis(5));
        };
        let image = image::load_from_memory(&jpeg).unwrap().to_rgb8();
        assert_eq!(image.dimensions(), (32, 18));
        assert!(image.get_pixel(0, 0)[0].abs_diff(255 * seq as u8) < 10);
        assert!(player.frame().unwrap().is_empty());
    }
    drop(player);
    // Wake the reader with a receiver report.
    let _ = socket
        .get_mut()
        .write_all(&[b'$', 1, 0, 8, 128, 201, 0, 1, 0, 0, 0, 1]);
    match socket.read(&mut [0]) {
        Ok(0) => {}
        Err(e) if e.kind() == ErrorKind::ConnectionReset => {}
        other => panic!("reader did not close: {other:?}"),
    }
}

#[test]
fn missing_publication_reports_a_failure_instead_of_waiting_forever() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let player = Preview::start(listener.local_addr().unwrap().port(), "clip".into()).unwrap();
    let mut socket = listener.accept().unwrap().0;
    socket
        .write_all(b"RTSP/1.0 404 Not Found\r\nCSeq: 1\r\n\r\n")
        .unwrap();
    let start = Instant::now();
    loop {
        match player.frame() {
            Ok(bytes) => assert!(bytes.is_empty()),
            Err(error) => {
                assert_eq!(error, "rtsp_reply");
                break;
            }
        }
        assert!(start.elapsed() < Duration::from_secs(2));
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn only_a_single_source_id_is_allowed() {
    for value in ["", "cam/1", "cam\r\n", "../clip", "cam?a", "@host"] {
        assert!(Preview::start(8554, value.into()).is_err());
    }
}
