use base64::{Engine, engine::general_purpose::STANDARD};
use gate_ipc::{Buffer, MAX_PACKET, Role, Socket, image, response};
use image::{ExtendedColorType, ImageFormat, codecs::jpeg::JpegEncoder};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(4);
const PROMPT: &str = "판정 \"문\" 1장\n판독하세요.";
const ANSWER: &str = " {\"verdict\":\"unknown\",\"reason\":\"가림\"}\n";
const PIXELS: [u8; 12] = [120, 3, 55, 7, 110, 40, 4, 90, 255, 7, 4, 65];

struct Node {
    child: Child,
    management: Socket,
    path: PathBuf,
    http: TcpListener,
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir(self.path.parent().unwrap());
    }
}

impl Node {
    fn launch(configure: impl FnOnce(&mut Command), valid: bool) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let dir = std::env::temp_dir().join(format!(
            "gate-vlm-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let path = dir.join("vlm.sock");
        let http = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        http.set_nonblocking(true).unwrap();
        let (management, child) = Socket::pair().unwrap();
        management.set_read_timeout(Some(WAIT)).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_gate-vlm-client"));
        cmd.env_clear()
            .env(
                "VLM_BASE_URL",
                format!("http://{}/v1", http.local_addr().unwrap()),
            )
            .env("VLM_MODEL_ID", "local/test")
            .env("HTTP_PROXY", "http://127.0.0.1:1")
            .stdin(child.into_stdio())
            .stderr(Stdio::piped());
        configure(&mut cmd);
        let child = cmd.spawn().unwrap();
        let node = Self {
            child,
            management,
            path,
            http,
        };
        let msg = json!({"type":"configure","listen":node.path});
        node.management.send_msg(&msg).unwrap();
        assert_eq!(
            node.management.recv().unwrap().msg,
            response(&msg, (!valid).then_some("invalid_configuration"))
        );
        node
    }

    fn connect(&self) -> Socket {
        let peer = Socket::connect(&self.path).unwrap();
        peer.set_read_timeout(Some(WAIT)).unwrap();
        peer
    }

    fn request(&self) -> (TcpStream, String, Vec<String>, Value) {
        let deadline = Instant::now() + WAIT;
        let stream = loop {
            match self.http.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("expected one HTTP request, got {e}"),
            }
        };
        stream.set_read_timeout(Some(WAIT)).unwrap();
        stream.set_write_timeout(Some(WAIT)).unwrap();
        let mut reader = BufReader::new(stream);
        let mut headers = reader.by_ref().lines().map(Result::unwrap);
        let request = headers.next().unwrap();
        let mut auth = vec![];
        let mut len = None;
        for header in headers.take_while(|s| !s.is_empty()) {
            let (key, value) = header.split_once(':').unwrap();
            match key.to_ascii_lowercase().as_str() {
                "authorization" => auth.push(value.trim().to_owned()),
                "content-length" => len = Some(value.trim().parse::<usize>().unwrap()),
                "content-type" => assert!(value.trim().starts_with("application/json")),
                _ => {}
            }
        }
        let mut bytes = vec![0; len.unwrap()];
        reader.read_exact(&mut bytes).unwrap();
        (
            reader.into_inner(),
            request,
            auth,
            serde_json::from_slice(&bytes).unwrap(),
        )
    }

    fn stop(mut self) {
        let shutdown = json!({"type":"shutdown"});
        self.management.send_msg(&shutdown).unwrap();
        assert_eq!(
            self.management.recv().unwrap().msg,
            response(&shutdown, None)
        );
        self.finished(true);
    }

    fn finished(&mut self, success: bool) {
        assert_eq!(self.child.wait().unwrap().success(), success);
        assert!(!self.path.exists());
        assert_eq!(
            self.http.accept().unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        let mut log = String::new();
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut log)
            .unwrap();
        for secret in [
            "test-token",
            "Bearer",
            "Authorization",
            "data:image/",
            "판독하세요",
            "가림",
        ] {
            assert!(!log.contains(secret));
        }
    }
}

fn infer(peer: &Socket, id: &str, timeout: u64) -> Value {
    infer_with_notice(peer, id, timeout, false)
}

fn infer_with_notice(peer: &Socket, id: &str, timeout: u64, notify: bool) -> Value {
    let mut msg = json!({
        "type":"infer", "request_id":id, "prompt":PROMPT, "timeout_seconds":timeout,
        "source_id":"front", "session_id":"1", "frame_id":10, "pts_ns":null
    });
    if notify {
        msg["notify_start"] = json!(true);
    }
    msg.as_object_mut()
        .unwrap()
        .extend(image(2, 2, 8).as_object().unwrap().clone());
    let mut padded = Vec::new();
    for row in PIXELS.chunks_exact(6) {
        padded.extend_from_slice(row);
        padded.extend_from_slice(&[99, 100]);
    }
    let buffer = Buffer::new(&msg, Role::Inference, &padded).unwrap();
    peer.send(&msg, &[&buffer]).unwrap();
    msg
}

fn answer(responses: bool, text: &str) -> Value {
    if responses {
        json!({"id":"server","status":"completed","output":[
            {"type":"reasoning","summary":[]},
            {"type":"message","role":"assistant","status":"completed",
             "content":[{"type":"output_text","text":text}]}
        ]})
    } else {
        json!({"id":"server","choices":[
            {"finish_reason":"stop","message":{"role":"assistant","content":text}},
            {"finish_reason":"stop","message":{"role":"assistant","content":"wrong"}}
        ]})
    }
}

fn reply(mut stream: TcpStream, status: &str, content: &str) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{content}",
        content.len()
    )
}

fn expect_answer(peer: &Socket, msg: &Value) {
    let mut expected = response(msg, None);
    expected["text"] = json!(ANSWER);
    assert_eq!(peer.recv().unwrap().msg, expected);
}

#[test]
fn http_start_notice_precedes_only_the_requested_result() {
    let node = Node::launch(|_| {}, true);
    let peer = node.connect();
    let msg = infer_with_notice(&peer, "first", 5, true);
    let stream = node.request().0;
    let packet = peer.recv().unwrap();
    assert!(packet.buffers.is_empty());
    assert_eq!(
        packet.msg,
        json!({"version":1,"type":"infer_started","request_id":"first"})
    );
    reply(stream, "200 OK", &answer(false, ANSWER).to_string()).unwrap();
    expect_answer(&peer, &msg);
    let next = infer(&peer, "second", 5);
    reply(
        node.request().0,
        "200 OK",
        &answer(false, ANSWER).to_string(),
    )
    .unwrap();
    expect_answer(&peer, &next);
    node.stop();
}

#[test]
fn api_paths_and_codecs_match_the_same_padded_image_and_raw_answer() {
    for responses in [false, true] {
        for format in [None, Some("jpeg"), Some("png"), Some("webp")] {
            let node = Node::launch(
                |cmd| {
                    if responses {
                        cmd.env("VLM_API_MODE", "responses");
                    } else if format.is_some() {
                        cmd.env("VLM_API_MODE", "chat_completions");
                    }
                    if let Some(format) = format {
                        cmd.env("VLM_IMAGE_FORMAT", format);
                        let base = cmd
                            .get_envs()
                            .find(|(k, _)| *k == "VLM_BASE_URL")
                            .unwrap()
                            .1
                            .unwrap();
                        let url = format!("{}/", base.to_str().unwrap());
                        cmd.env("VLM_BASE_URL", url);
                    }
                },
                true,
            );
            let peer = node.connect();
            let msg = infer(&peer, "original", 30);
            let (stream, line, auth, body) = node.request();
            let path = if responses {
                "responses"
            } else {
                "chat/completions"
            };
            assert_eq!(line, format!("POST /v1/{path} HTTP/1.1"));
            assert!(auth.is_empty());
            assert_eq!(body["model"], "local/test");
            assert_eq!(body["stream"], false);
            let output_format = if responses {
                assert!(body.get("response_format").is_none());
                assert_eq!(body["text"]["format"]["type"], "json_schema");
                &body["text"]["format"]
            } else {
                assert!(body.get("text").is_none());
                assert_eq!(body["response_format"]["type"], "json_schema");
                &body["response_format"]["json_schema"]
            };
            assert_eq!(output_format["strict"], true);
            assert_eq!(output_format["name"], "audit_verdict");
            assert_eq!(
                output_format["schema"],
                json!({
                    "type":"object",
                    "properties": {
                        "verdict":{"type":"string", "enum":["pass", "fail", "unknown"]},
                        "reason":{"type":"string"}
                    },
                    "required":["verdict", "reason"],
                    "additionalProperties":false
                })
            );
            let items = &body[if responses { "input" } else { "messages" }];
            assert_eq!(items.as_array().unwrap().len(), 1);
            assert_eq!(items[0]["role"], "user");
            let content = &items[0]["content"];
            assert_eq!(content.as_array().unwrap().len(), 2);
            assert_eq!(content[0]["text"], PROMPT);
            let url = if responses {
                assert_eq!(content[0]["type"], "input_text");
                assert_eq!(content[1]["type"], "input_image");
                &content[1]["image_url"]
            } else {
                assert_eq!(content[0]["type"], "text");
                assert_eq!(content[1]["type"], "image_url");
                &content[1]["image_url"]["url"]
            };
            let mime = format.unwrap_or("jpeg");
            let data = url
                .as_str()
                .unwrap()
                .strip_prefix(&format!("data:image/{mime};base64,"))
                .unwrap();
            let bytes = STANDARD.decode(data).unwrap();
            assert_eq!(
                image::guess_format(&bytes).unwrap(),
                ImageFormat::from_extension(mime).unwrap()
            );
            let rgb = image::load_from_memory(&bytes).unwrap().to_rgb8();
            assert_eq!(rgb.dimensions(), (2, 2));
            if mime == "jpeg" {
                let mut expected = vec![];
                JpegEncoder::new_with_quality(&mut expected, 90)
                    .encode(&PIXELS, 2, 2, ExtendedColorType::Rgb8)
                    .unwrap();
                assert_eq!(expected, bytes);
            } else {
                assert_eq!(rgb.as_raw(), &PIXELS);
            }
            reply(stream, "200 OK", &answer(responses, ANSWER).to_string()).unwrap();
            expect_answer(&peer, &msg);
            node.stop();
        }
    }
}

#[test]
fn authentication_failures_and_redirects_never_resend() {
    let other = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    other.set_nonblocking(true).unwrap();
    let redirect = format!(
        "307 Temporary Redirect\r\nLocation: http://{}/v1/escape",
        other.local_addr().unwrap()
    );
    for mode in ["responses", "chat_completions"] {
        for key in [None, Some(""), Some("test-token")] {
            let node = Node::launch(
                |cmd| {
                    cmd.env("VLM_API_MODE", mode);
                    if let Some(key) = key {
                        cmd.env("VLM_API_KEY", key);
                    }
                },
                true,
            );
            let peer = node.connect();
            for (id, status, error) in [
                ("a", "401 Unauthorized", "authentication"),
                ("b", "403 Forbidden", "authentication"),
                (
                    "c",
                    "307 Temporary Redirect\r\nLocation: /v1/escape",
                    "http_status",
                ),
                ("d", redirect.as_str(), "http_status"),
            ] {
                let msg = infer(&peer, id, 5);
                let (stream, _, auth, _) = node.request();
                if key == Some("test-token") {
                    assert_eq!(auth, ["Bearer test-token"]);
                } else {
                    assert!(auth.is_empty());
                }
                reply(stream, status, "test-token").unwrap();
                assert_eq!(peer.recv().unwrap().msg, response(&msg, Some(error)));
            }
            let msg = infer(&peer, "ok", 5);
            reply(
                node.request().0,
                "200 OK",
                &answer(mode == "responses", ANSWER).to_string(),
            )
            .unwrap();
            expect_answer(&peer, &msg);
            node.stop();
            assert_eq!(other.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        }
    }
}

#[test]
fn slow_connect_times_out_before_the_global_deadline() {
    let node = Node::launch(|_| {}, true);
    let peer = node.connect();
    // Linux permits one queued connection at backlog zero. Keep that
    // connection open so the next handshake stalls entirely on loopback.
    rustix::net::listen(&node.http, 0).unwrap();
    let queued = TcpStream::connect(node.http.local_addr().unwrap()).unwrap();
    let start = Instant::now();
    let msg = infer(&peer, "connect", 30);
    assert_eq!(peer.recv().unwrap().msg, response(&msg, Some("timeout")));
    assert!((Duration::from_millis(900)..WAIT).contains(&start.elapsed()));
    let (_, addr) = node.http.accept().unwrap();
    assert_eq!(addr, queued.local_addr().unwrap());
    drop(queued);
    let next = infer(&peer, "next", 30);
    reply(
        node.request().0,
        "200 OK",
        &answer(false, ANSWER).to_string(),
    )
    .unwrap();
    expect_answer(&peer, &next);
    node.stop();
}

#[test]
fn connection_refusal_fails_one_request_and_the_next_can_connect() {
    // Reserve a port on an outgoing connection so nothing can listen on
    // the configured address while the first request is in flight.
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let mut reserved = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let addr = reserved.local_addr().unwrap();
    let mut node = Node::launch(
        |cmd| {
            cmd.env("VLM_BASE_URL", format!("http://{addr}"));
        },
        true,
    );
    let peer = node.connect();
    let first = infer(&peer, "refused", 5);
    assert_eq!(
        peer.recv().unwrap().msg,
        response(&first, Some("http_error"))
    );

    // Close the opposite end first so the reserved port can be rebound.
    drop(listener.accept().unwrap());
    reserved.set_read_timeout(Some(WAIT)).unwrap();
    assert_eq!(reserved.read(&mut [0]).unwrap(), 0);
    drop(reserved);
    node.http = TcpListener::bind(addr).unwrap();
    node.http.set_nonblocking(true).unwrap();
    let next = infer(&peer, "next", 5);
    let (stream, line, ..) = node.request();
    assert_eq!(line, "POST /v1/chat/completions HTTP/1.1");
    reply(stream, "200 OK", &answer(false, ANSWER).to_string()).unwrap();
    expect_answer(&peer, &next);
    node.stop();
}

#[test]
fn local_and_remote_servers_do_not_need_to_be_reachable_at_startup() {
    for base in [
        "http://localhost:8000/v1",
        "http://[::1]/",
        "http://192.0.2.14:8080",
        "http://[2001:db8::1]:8080/v1/",
        "http://example.org/v1",
        "http://vlm-1.example.invalid:65535/v1",
        "http://vlm:8000",
    ] {
        Node::launch(
            |cmd| {
                cmd.env("VLM_BASE_URL", base);
            },
            true,
        )
        .stop();
    }
}

#[test]
fn invalid_settings_fail_before_ready_and_before_http() {
    for (name, value) in [
        ("VLM_BASE_URL", None),
        ("VLM_BASE_URL", Some("https://example.org/v1")),
        ("VLM_BASE_URL", Some("http://example.org/api/v1")),
        ("VLM_BASE_URL", Some("http://example.org/v1?key=test-token")),
        ("VLM_BASE_URL", Some("http://example.org/v1#fragment")),
        (
            "VLM_BASE_URL",
            Some("http://user:test-token@example.org/v1"),
        ),
        ("VLM_BASE_URL", Some("http://test-token@127.0.0.1/v1")),
        ("VLM_BASE_URL", Some("http://127.0.0.1/v1/v1")),
        ("VLM_BASE_URL", Some("http://127.0.0.1:0/v1")),
        ("VLM_BASE_URL", Some("http://example.org:65536/v1")),
        ("VLM_BASE_URL", Some("http://example.org:+80/v1")),
        ("VLM_BASE_URL", Some("http://example.org:abc/v1")),
        ("VLM_BASE_URL", Some("http://example.org:/v1")),
        ("VLM_BASE_URL", Some("http://:8000/v1")),
        ("VLM_BASE_URL", Some("http://vlm..example.org/v1")),
        ("VLM_BASE_URL", Some("http://999.0.2.1/v1")),
        ("VLM_BASE_URL", Some("http://0.0.0.0/v1")),
        ("VLM_BASE_URL", Some("http://[ff02::1]/v1")),
        ("VLM_MODEL_ID", None),
        ("VLM_MODEL_ID", Some("   ")),
        ("VLM_API_MODE", Some("")),
        ("VLM_API_MODE", Some("chat")),
        ("VLM_IMAGE_FORMAT", Some("")),
        ("VLM_IMAGE_FORMAT", Some("bmp")),
        ("VLM_API_KEY", Some("test-token\r\n")),
    ] {
        let mut node = Node::launch(
            |cmd| {
                if let Some(value) = value {
                    cmd.env(name, value);
                } else {
                    cmd.env_remove(name);
                }
            },
            false,
        );
        node.finished(false);
    }
}

#[test]
fn incomplete_refused_missing_and_oversized_answers_do_not_block_the_next_request() {
    for responses in [false, true] {
        let node = Node::launch(
            |cmd| {
                if responses {
                    cmd.env("VLM_API_MODE", "responses");
                }
            },
            true,
        );
        let peer = node.connect();
        let mut refused = answer(responses, ANSWER);
        let mut incomplete = answer(responses, ANSWER);
        if responses {
            refused["output"][1]["content"][0]["type"] = json!("refusal");
            incomplete["output"][1]["status"] = json!("incomplete");
        } else {
            refused["choices"][0]["message"]["refusal"] = json!("rejected");
            incomplete["choices"][0]["finish_reason"] = json!("length");
        }
        for (status, body, error) in [
            ("200 OK", refused.to_string(), "refused"),
            ("200 OK", incomplete.to_string(), "incomplete"),
            (
                "200 OK",
                answer(responses, "  ").to_string(),
                "missing_text",
            ),
            ("200 OK", String::new(), "invalid_response"),
            (
                "200 OK",
                answer(responses, &"x".repeat(MAX_PACKET)).to_string(),
                "response_too_large",
            ),
            ("503 Unavailable", String::new(), "http_status"),
        ] {
            let msg = infer(&peer, error, 5);
            reply(node.request().0, status, &body).unwrap();
            assert_eq!(peer.recv().unwrap().msg, response(&msg, Some(error)));
        }
        let msg = infer(&peer, "ok", 5);
        reply(
            node.request().0,
            "200 OK",
            &answer(responses, ANSWER).to_string(),
        )
        .unwrap();
        expect_answer(&peer, &msg);
        node.stop();
    }
}

#[test]
fn http_body_and_serialized_infer_result_have_independent_size_limits() {
    const HTTP_LIMIT: usize = 1024 * 1024;
    let node = Node::launch(|_| {}, true);
    let peer = node.connect();
    let mut body = answer(false, ANSWER);
    body["metadata"] = json!("");
    body["metadata"] = json!("x".repeat(HTTP_LIMIT - body.to_string().len()));
    for extra in ["", " "] {
        let msg = infer(&peer, "http", 5);
        let content = format!("{body}{extra}");
        assert_eq!(content.len(), HTTP_LIMIT + extra.len());
        reply(node.request().0, "200 OK", &content).unwrap();
        if extra.is_empty() {
            expect_answer(&peer, &msg);
        } else {
            assert_eq!(
                peer.recv().unwrap().msg,
                response(&msg, Some("response_too_large"))
            );
        }
    }

    // The answer alone fits. Escaping and the request envelope count toward IPC.
    for extra in 0..=1 {
        let msg = infer(&peer, "ipc", 5);
        let mut expected = response(&msg, None);
        expected["text"] = json!(ANSWER);
        let text = format!(
            "{}{}",
            ANSWER,
            " ".repeat(MAX_PACKET + extra - expected.to_string().len())
        );
        assert!(text.len() < MAX_PACKET);
        expected["text"] = json!(text);
        assert_eq!(expected.to_string().len(), MAX_PACKET + extra);
        reply(
            node.request().0,
            "200 OK",
            &answer(false, &text).to_string(),
        )
        .unwrap();
        if extra == 1 {
            expected = response(&msg, Some("response_too_large"));
        }
        assert_eq!(peer.recv().unwrap().msg, expected);
    }
    node.stop();
}

#[test]
fn late_body_cannot_satisfy_a_second_request() {
    for responses in [false, true] {
        let node = Node::launch(
            |cmd| {
                if responses {
                    cmd.env("VLM_API_MODE", "responses");
                }
            },
            true,
        );
        let peer = node.connect();
        let first = infer(&peer, "a", 1);
        let (mut slow, ..) = node.request();
        let late = answer(responses, "late").to_string();
        write!(
            slow,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            late.len()
        )
        .unwrap();
        assert_eq!(peer.recv().unwrap().msg, response(&first, Some("timeout")));
        let next = infer(&peer, "b", 5);
        let stream = node.request().0;
        let _ = slow.write_all(late.as_bytes());
        reply(stream, "200 OK", &answer(responses, ANSWER).to_string()).unwrap();
        expect_answer(&peer, &next);
        node.stop();
    }
}

#[test]
fn disconnect_and_shutdown_cancel_pending_http() {
    let node = Node::launch(|_| {}, true);
    let peer = node.connect();
    infer(&peer, "gone", 30);
    let mut first = node.request().0;
    drop(peer);
    assert_eq!(first.read(&mut [0]).unwrap(), 0);
    let next = node.connect();
    infer(&next, "stop", 30);
    let mut second = node.request().0;
    node.stop();
    assert_eq!(second.read(&mut [0]).unwrap(), 0);
}

#[test]
fn missing_frame_fd_is_rejected_before_http_and_a_new_peer_can_infer() {
    use std::os::fd::{AsRawFd, BorrowedFd};
    let node = Node::launch(|_| {}, true);
    let malformed = node.connect();
    let msg = json!({
        "version":1, "type":"infer", "request_id":"missing", "prompt":PROMPT,
        "timeout_seconds":30, "source_id":"front", "session_id":"1",
        "frame_id":1, "pts_ns":null, "pixel_format":"RGB8", "stride_bytes":6,
        "width":2, "height":2, "size_bytes":12
    });
    // Bypass sender-side validation to exercise the receiver's FD check.
    // SAFETY: malformed owns the live socket for the duration of this borrow.
    let fd = unsafe { BorrowedFd::borrow_raw(malformed.as_raw_fd()) };
    let mut raw = fs::File::from(fd.try_clone_to_owned().unwrap());
    raw.write_all(&serde_json::to_vec(&msg).unwrap()).unwrap();
    assert_eq!(
        malformed.recv().unwrap().msg,
        response(&msg, Some("invalid_buffer"))
    );
    assert_eq!(
        malformed.recv().unwrap_err().kind(),
        ErrorKind::UnexpectedEof
    );
    assert_eq!(
        node.http.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock
    );

    let fresh = node.connect();
    let next = infer(&fresh, "next", 5);
    reply(
        node.request().0,
        "200 OK",
        &answer(false, ANSWER).to_string(),
    )
    .unwrap();
    expect_answer(&fresh, &next);
    node.stop();
}

#[test]
fn management_eof_releases_the_listener_and_http_connection() {
    let mut node = Node::launch(|_| {}, true);
    let peer = node.connect();
    infer(&peer, "active", 30);
    let mut http = node.request().0;
    node.management.shutdown().unwrap();
    assert_eq!(http.read(&mut [0]).unwrap(), 0);
    node.finished(false);
}
