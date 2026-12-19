use gate_ipc::{Buffer, Listener, Packet, Role, Socket, image, matches_response, response};
use serde_json::{Value, json};
use std::{
    env, fs, io,
    path::PathBuf,
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(2);
const RECEIVED_MS: u64 = 1_797_605_999_990;

struct Harness {
    child: Child,
    management: Socket,
    input: Socket,
    audit: Listener,
    path: PathBuf,
    source: &'static str,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.path);
    }
}

impl Harness {
    fn start(source: &'static str) -> Self {
        let path = env::temp_dir().join(format!(
            "filter-{}-{}",
            std::process::id(),
            gate_ipc::monotonic_ns()
        ));
        fs::create_dir(&path).unwrap();
        let audit = Listener::bind(path.join("audit")).unwrap();
        audit.set_nonblocking(true).unwrap();
        let (management, child) = Socket::pair().unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_gate-filter"))
            .stdin(child.into_stdio())
            .spawn()
            .unwrap();
        let config = json!({"type":"configure", "source_id":source,"listen":path.join("in"), "audit_socket":path.join("audit")});
        management.set_read_timeout(Some(LIMIT)).unwrap();
        management.send_msg(&config).unwrap();
        assert!(matches_response(&config, &management.recv().unwrap().msg));
        let input = Socket::connect(path.join("in")).unwrap();
        Self {
            child,
            management,
            input,
            audit,
            path,
            source,
        }
    }

    fn frame(&self, session: u64, id: u64, color: u8) {
        self.send(self.source, session, id, 8, 4, color);
    }

    fn audit_changed(&self, version: u64) {
        self.management
            .send_msg(&json!({"type":"audit_changed", "list_version":version}))
            .unwrap();
    }

    fn send(&self, source: &str, session: u64, id: u64, w: u32, h: u32, value: u8) {
        let stride = w as usize * 3 + 3;
        let mut msg = image(w, h, stride);
        msg.as_object_mut().unwrap().extend(
            json!({"type":"frame","source_id":source,
            "received_at_unix_ms": RECEIVED_MS + id,
            "session_id":session.to_string(), "frame_id":id,"pts_ns":-2})
            .as_object()
            .unwrap()
            .clone(),
        );
        let mut bytes = vec![value; stride * h as usize];
        for row in bytes.chunks_exact_mut(stride) {
            row[stride - 3..].fill(0xee);
        }
        let original = Buffer::new(&msg, Role::Original, &bytes).unwrap();
        self.input.send(&msg, &[&original]).unwrap();
    }

    fn accept(&self, timeout: Duration) -> Option<Socket> {
        let start = Instant::now();
        while start.elapsed() < timeout {
            match self.audit.accept() {
                Ok(s) => {
                    s.set_read_timeout(Some(LIMIT)).unwrap();
                    return Some(s);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("{e}"),
            }
        }
        None
    }

    fn request(&self, id: u64) -> (Socket, Packet) {
        let s = self.accept(LIMIT).expect("missing registration");
        let p = s.recv().unwrap();
        assert_eq!(p.msg["type"], "enqueue");
        assert_eq!(p.msg["source_id"], self.source);
        assert_eq!(p.msg["frame_id"], id);
        assert_eq!(p.msg["pts_ns"], -2);
        assert_eq!(p.msg["received_at_unix_ms"], RECEIVED_MS + id);
        (s, p)
    }

    fn quiet(&self) {
        assert!(self.accept(Duration::from_millis(120)).is_none());
    }

    fn shutdown(&mut self) {
        let request = json!({"type":"shutdown"});
        self.management.send_msg(&request).unwrap();
        assert!(matches_response(
            &request,
            &self.management.recv().unwrap().msg
        ));
        assert!(self.child.wait().unwrap().success());
        assert!(!self.path.join("in").exists());
    }
}

fn success(p: &Packet) -> Value {
    let mut reply = response(&p.msg, None);
    reply["request_id"] = json!("req-1");
    reply
}

#[test]
fn repeats_use_only_the_last_accepted_scene() {
    for source in ["camera", "clip", "feed"] {
        let mut h = Harness::start(source);
        for (i, color) in [60, 60, 160, 160, 60].into_iter().enumerate() {
            h.frame(1, i as u64 + 1, color);
        }
        for id in [1, 3, 5] {
            let (s, p) = h.request(id);
            s.send_msg(&success(&p)).unwrap();
        }
        h.quiet();
        h.shutdown();
    }
}

#[test]
fn pause_rejection_keeps_the_last_success_and_does_not_replay_the_candidate() {
    let mut h = Harness::start("front");
    h.frame(1, 1, 60);
    let (s, p) = h.request(1);
    s.send_msg(&success(&p)).unwrap();
    h.frame(1, 2, 160);
    let (s, p) = h.request(2);
    s.send_msg(&response(&p.msg, Some("audit_paused"))).unwrap();
    h.frame(1, 3, 60);
    h.quiet();
    h.frame(1, 4, 160);
    let (s, p) = h.request(4);
    s.send_msg(&success(&p)).unwrap();
    h.quiet();
    h.shutdown();
}

#[test]
fn ack_rejection_disconnect_and_session_fencing() {
    let mut h = Harness::start("front");
    h.frame(7, 1, 50);
    let (s, p) = h.request(1);
    s.send_msg(&success(&p)).unwrap();

    h.frame(7, 2, 100);
    let (s, p) = h.request(2);
    h.frame(7, 3, 52);
    h.frame(7, 4, 100);
    h.quiet();
    let before_ack = gate_ipc::monotonic_ns();
    s.send_msg(&response(&p.msg, Some("queue_full"))).unwrap();
    let (s, p) = h.request(4);
    // The candidate was already waiting, but selection follows the ACK.
    let selected = p.msg["selected_ns"].as_u64().unwrap();
    assert!((before_ack..=gate_ipc::monotonic_ns()).contains(&selected));
    h.frame(7, 5, 100);
    h.quiet();
    drop(s);
    let (s, next) = h.request(5);
    s.send_msg(&success(&p)).unwrap();
    h.frame(7, 6, 100);
    h.quiet();
    s.send_msg(&success(&next)).unwrap();
    h.quiet();

    h.send("other", 100, 7, 8, 4, 130);
    h.frame(8, 1, 0);
    h.frame(7, 8, 200);
    h.frame(8, 2, 255);
    h.frame(8, 3, 100);
    let (s, p) = h.request(3);
    assert_eq!(p.msg["session_id"], "8");
    h.frame(9, 1, 100);
    let (new, new_packet) = h.request(1);
    let _ = s.send_msg(&success(&p));
    new.send_msg(&success(&new_packet)).unwrap();
    h.frame(9, 2, 100);
    h.quiet();
    h.shutdown();
}

#[test]
fn audit_changes_recheck_static_frames_and_fence_delayed_acknowledgements() {
    let mut h = Harness::start("front");
    h.frame(1, 1, 80);
    let (s, p) = h.request(1);
    s.send_msg(&success(&p)).unwrap();
    h.frame(1, 2, 80);
    h.quiet();

    h.audit_changed(2);
    h.frame(1, 3, 0);
    h.frame(1, 4, 80);
    let (old, pending) = h.request(4);
    h.audit_changed(3);
    h.frame(1, 5, 80);
    h.quiet();
    let mut stale = success(&pending);
    stale["list_version"] = json!(2);
    old.send_msg(&stale).unwrap();
    let (s, p) = h.request(5);
    s.send_msg(&response(&p.msg, Some("no_prompts"))).unwrap();

    h.audit_changed(4);
    h.quiet();
    h.frame(1, 6, 80);
    let (s, p) = h.request(6);
    s.send_msg(&success(&p)).unwrap();
    h.frame(1, 7, 80);
    h.quiet();
    h.audit_changed(3);
    h.audit_changed(4);
    h.quiet();
    h.frame(1, 8, 80);
    h.quiet();
    h.shutdown();
}

#[test]
fn restarted_filter_rebuilds_the_baseline_after_catalog_rollback() {
    let mut old = Harness::start("front");
    old.frame(1, 1, 60);
    let (s, p) = old.request(1);
    let mut ack = success(&p);
    ack["list_version"] = json!(5);
    s.send_msg(&ack).unwrap();
    old.frame(1, 2, 160);
    let (pending, stale) = old.request(2);
    old.shutdown();

    let mut restored = Harness::start("front");
    for (id, value) in [(3, 60), (4, 60), (5, 160), (6, 160)] {
        restored.frame(1, id, value);
    }
    let mut late = success(&stale);
    late["list_version"] = json!(5);
    assert!(pending.send_msg(&late).is_err());
    for id in [3, 5] {
        let (s, p) = restored.request(id);
        let mut ack = success(&p);
        ack["list_version"] = json!(1);
        s.send_msg(&ack).unwrap();
    }
    restored.quiet();
    restored.shutdown();
}

#[test]
fn registration_under_the_new_list_is_the_baseline_in_either_delivery_order() {
    for notice_first in [true, false] {
        let mut h = Harness::start("front");
        h.frame(1, 1, 80);
        let (s, p) = h.request(1);
        let mut ack = success(&p);
        ack["list_version"] = json!(4);
        if notice_first {
            h.audit_changed(4);
            h.quiet();
            s.send_msg(&ack).unwrap();
        } else {
            s.send_msg(&ack).unwrap();
            h.quiet();
            h.audit_changed(4);
        }
        h.quiet();
        h.frame(1, 2, 80);
        h.quiet();

        // A genuinely newer list must still recheck the same scene.
        h.audit_changed(5);
        h.quiet();
        h.frame(1, 3, 80);
        let (s, p) = h.request(3);
        h.audit_changed(6);
        h.quiet();
        // An older peer's unversioned ACK belongs to the submitted version.
        s.send_msg(&success(&p)).unwrap();
        h.frame(1, 4, 80);
        let _pending = h.request(4);
        h.shutdown();
    }
}

#[test]
fn padded_pixels_are_preserved_and_only_long_edges_over_960_are_scaled() {
    let mut h = Harness::start("front");
    for (session, w, height, iw, ih) in [
        (1, 1080, 1920, 540, 960),
        (2, 640, 480, 640, 480),
        (3, 1920, 1080, 960, 540),
    ] {
        h.send("front", session, 1, w, height, 80);
        let (s, p) = h.request(1);
        let stride = w as usize * 3 + 3;
        assert_eq!(p.msg["original"], image(w, height, stride));
        assert_eq!(p.msg["inference"], image(iw, ih, iw as usize * 3));
        for line in p.buffers[0].bytes().chunks_exact(stride) {
            assert!(line[..stride - 3].iter().all(|&v| v == 80));
            assert_eq!(&line[stride - 3..], &[0xee; 3]);
        }
        assert!(p.buffers[1].bytes().iter().all(|&v| v == 80));
        s.send_msg(&success(&p)).unwrap();
    }
    h.shutdown();
}

#[test]
fn candidate_limit_discards_oldest_and_shutdown_interrupts_pending_ack() {
    let mut h = Harness::start("front");
    h.frame(1, 0, 30);
    let (s, p) = h.request(0);
    for id in 1..=12 {
        h.frame(1, id, 90);
    }
    h.quiet();
    s.send_msg(&success(&p)).unwrap();
    let _pending = h.request(5);
    h.shutdown();
}

#[test]
fn gradual_changes_accumulate_and_geometry_changes_reset_comparison() {
    let mut h = Harness::start("clip");
    h.frame(1, 1, 50);
    let (s, p) = h.request(1);
    s.send_msg(&success(&p)).unwrap();
    for (id, value) in [(2, 55), (3, 60), (4, 65), (5, 70), (6, 75)] {
        h.frame(1, id, value);
    }
    let (s, p) = h.request(6);
    s.send_msg(&success(&p)).unwrap();
    h.quiet();
    h.send("clip", 1, 7, 4, 8, 75);
    let (s, p) = h.request(7);
    s.send_msg(&response(&p.msg, Some("queue_full"))).unwrap();
    h.frame(1, 8, 75);
    let _busy = h.request(8);
    h.shutdown();
}
