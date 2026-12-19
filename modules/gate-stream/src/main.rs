mod faces;
mod rtsp;
mod video;

use faces::Faces;
use gate_ipc::{Listener, Packet, Socket, monotonic_ns, response};
use rtsp::{Endpoint, Publisher};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    io,
    net::{Shutdown, TcpStream},
    process::ExitCode,
    sync::{Arc, Mutex, Weak},
    thread,
    time::Duration,
};
use video::Size;

#[derive(Deserialize, Clone)]
struct Settings {
    source_id: String,
    listen: String,
    yunet_socket: String,
    generation: u64,
    long_edge_px: u32,
    bitrate_bps: u32,
    fps: u32,
}

impl Settings {
    fn parse(msg: &Value) -> Result<Self, &'static str> {
        let s: Settings = serde_json::from_value(msg.clone()).map_err(|_| "invalid_settings")?;
        if msg["type"] != "configure"
            || s.listen.is_empty()
            || s.yunet_socket.is_empty()
            || s.source_id.is_empty()
            || s.source_id.len() > 64
            || !s
                .source_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            || !(10..=30).contains(&s.fps)
            || s.long_edge_px < 2
            || s.bitrate_bps == 0
        {
            return Err("invalid_settings");
        }
        Ok(s)
    }

    fn state(&self, error: Option<&str>, restored: bool) -> Value {
        let mut state = json!({"type":"stream_state","generation":self.generation,"source_id":self.source_id,"ok":error.is_none()});
        if let Some(err) = error {
            state["error"] = json!(err);
            state["restored"] = json!(restored);
        } else {
            state["long_edge_px"] = json!(self.long_edge_px);
            state["bitrate_bps"] = json!(self.bitrate_bps);
            state["fps"] = json!(self.fps);
            state["path"] = json!(format!("/{}", self.source_id));
        }
        state
    }
}

#[derive(Default)]
struct Commands {
    pending: Option<Settings>,
    stopped: bool,
    shutdown: bool,
    detector: Weak<Socket>,
    detector_epoch: u64,
    publisher: Weak<TcpStream>,
}

// The management reader can interrupt blocking detector or publisher I/O.
// Weak handles must never extend a connection's lifetime.
#[derive(Default)]
struct Control(Mutex<Commands>);

impl Control {
    fn read(&self, management: &Socket, initial: &Settings) {
        let mut generation = initial.generation;
        while let Ok(packet) = management.recv() {
            let msg = &packet.msg;
            if msg["type"] == "shutdown" {
                self.stop(true);
                return;
            }
            if msg["type"] == "detector_reset" {
                let mut c = self.0.lock().unwrap();
                c.detector_epoch += 1;
                if let Some(socket) = c.detector.upgrade() {
                    let _ = socket.shutdown();
                }
                continue;
            }
            if msg["type"] != "configure" || msg["source_id"] != initial.source_id {
                continue;
            }
            let Some(next) = msg["generation"].as_u64().filter(|&g| g > generation) else {
                continue;
            };
            generation = next;
            let mut commands = self.0.lock().unwrap();
            match Settings::parse(msg) {
                Ok(s) if s.listen == initial.listen => {
                    commands.pending = Some(s);
                    if let Some(socket) = commands.detector.upgrade() {
                        let _ = socket.shutdown();
                    }
                }
                _ => {
                    let mut state = initial.state(Some("invalid_settings"), true);
                    state["generation"] = json!(next);
                    if management.send_msg(&state).is_err() {
                        break;
                    }
                }
            }
        }
        self.stop(false);
    }

    fn stop(&self, shutdown: bool) {
        let mut c = self.0.lock().unwrap();
        c.stopped = true;
        c.shutdown = shutdown;
        c.pending = None;
        if let Some(socket) = c.detector.upgrade() {
            let _ = socket.shutdown();
        }
        if let Some(socket) = c.publisher.upgrade() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }

    fn watch_detector(&self, socket: &Arc<Socket>) -> Result<(), &'static str> {
        let mut c = self.0.lock().unwrap();
        if c.stopped || c.pending.is_some() {
            return Err("cancelled");
        }
        c.detector = Arc::downgrade(socket);
        Ok(())
    }

    fn detector_epoch(&self) -> u64 {
        self.0.lock().unwrap().detector_epoch
    }

    fn watch_publisher(&self, socket: &Arc<TcpStream>) -> io::Result<()> {
        let mut c = self.0.lock().unwrap();
        if c.stopped || c.pending.is_some() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        c.publisher = Arc::downgrade(socket);
        Ok(())
    }

    fn cancelled(&self) -> bool {
        let c = self.0.lock().unwrap();
        c.stopped || c.pending.is_some()
    }

    fn notify(&self, management: &Socket, state: &Value) -> Result<(), &'static str> {
        let c = self.0.lock().unwrap();
        if !c.stopped && c.pending.is_none() {
            management.send_msg(state).map_err(|_| "management_io")?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Input {
    socket: Option<Socket>,
    last: Option<(u64, u64)>,
}

impl Input {
    fn next(&mut self, listener: &Listener, source: &str) -> io::Result<Option<Packet>> {
        if self.socket.is_none() {
            match listener.accept() {
                Ok(s) => {
                    s.set_nonblocking(true)?;
                    self.socket = Some(s);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(e) => return Err(e),
            }
        }
        // Keep only the newest valid frame, bounding work per turn so control
        // and RTSP liveness checks still run under continuous overload.
        let mut latest = None;
        for _ in 0..128 {
            let packet = match self.socket.as_ref().unwrap().recv() {
                Ok(packet) if packet.msg["type"] == "frame" => packet,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                _ => {
                    self.socket = None;
                    break;
                }
            };
            let m = &packet.msg;
            if m["source_id"] != source || packet.buffers[0].bytes().len() > 128 * 1024 * 1024 {
                continue;
            }
            let Ok(session) = m["session_id"].as_str().unwrap().parse::<u64>() else {
                continue;
            };
            let key = (session, m["frame_id"].as_u64().unwrap());
            if self.last.is_none_or(|last| key > last) {
                self.last = Some(key);
                latest = Some(packet);
            }
        }
        Ok(latest)
    }
}

#[derive(Default)]
struct Clock {
    start: Option<(Option<i64>, u64)>,
    last_slot: Option<u64>,
    last_idr: u64,
    // One second of published media time, with one timestamp at its left edge.
    times: VecDeque<u64>,
}

const SECOND: u64 = 1_000_000_000;
const JITTER: u64 = 5_000_000;

impl Clock {
    // Media time follows the paced input. Fall back to the local monotonic
    // clock for sources without PTS. Empty presentation slots stay empty.
    fn sample(&mut self, pts: Option<i64>, now: u64, fps: u32) -> Option<(u64, bool)> {
        let (base, wall) = *self.start.get_or_insert((pts, now));
        let ns = match pts.zip(base) {
            Some((t, t0)) if t >= t0 => t.abs_diff(t0),
            _ => now.saturating_sub(wall),
        };
        let slot =
            (u128::from(ns.saturating_add(JITTER)) * u128::from(fps) / u128::from(SECOND)) as u64;
        if self.last_slot.is_some_and(|last| slot <= last) {
            return None;
        }
        self.last_slot = Some(slot);
        while self
            .times
            .get(1)
            .is_some_and(|&t| ns.saturating_sub(t) >= SECOND)
        {
            self.times.pop_front();
        }
        // Estimate actual FPS after capping. Apply jitter once to the entire
        // span so a 99/101 ms cadence still gets one detection per picture.
        let slow = fps <= 10
            || self.times.front().is_none_or(|&t| {
                ns.saturating_sub(t).saturating_add(JITTER)
                    >= self.times.len() as u64 * (SECOND / 10)
            });
        let window = |t: u64| t.saturating_add(1_000) / (SECOND / 10);
        let detect = slow || self.times.back().is_none_or(|&t| window(t) != window(ns));
        self.times.push_back(ns);
        Some((ns, detect))
    }

    // h264r divides its ABR setting by the nominal FPS in the SPS. Compensate
    // for a slower observed cadence without changing the advertised VFR timing.
    fn abr_kbps(&self, settings: &Settings) -> u32 {
        if self.times.len() < 2 {
            return settings.bitrate_bps.div_ceil(1000);
        }
        let span = self.times.back().unwrap() - self.times.front().unwrap();
        let intervals = (self.times.len() - 1) as u128;
        let nominal = u128::from(SECOND) * intervals;
        let actual = u128::from(span) * u128::from(settings.fps);
        let kbps =
            (u128::from(settings.bitrate_bps) * actual.max(nominal)).div_ceil(nominal * 1000);
        kbps.min(u128::from(u32::MAX)) as u32
    }
}

struct Live {
    session: String,
    input: Size,
    output: Size,
    clock: Clock,
    encoder: h264r::Encoder,
    abr_kbps: u32,
    publisher: Publisher,
}

impl Live {
    fn start(
        settings: &Settings,
        endpoint: &Endpoint,
        frame: &Packet,
        control: &Control,
    ) -> Result<Self, &'static str> {
        let input = dimensions(frame);
        let output = video::output(input, settings.long_edge_px)?;
        let clock = Clock::default();
        let abr_kbps = clock.abr_kbps(settings);
        let encoder = video::encoder(settings, output, abr_kbps)?;
        let record = video::config_record(&encoder)?;
        let publisher = Publisher::open(endpoint, &settings.source_id, record, control)
            .map_err(|_| "publish_failed")?;
        Ok(Self {
            session: frame.msg["session_id"].as_str().unwrap().to_owned(),
            input,
            output,
            clock,
            encoder,
            abr_kbps,
            publisher,
        })
    }

    fn publish(
        &mut self,
        settings: &Settings,
        frame: &Packet,
        faces: &mut Faces,
        control: &Control,
    ) -> Result<(), &'static str> {
        let Some((ns, detect)) =
            self.clock
                .sample(frame.msg["pts_ns"].as_i64(), monotonic_ns(), settings.fps)
        else {
            return Ok(());
        };
        let base = video::resize(frame, self.input, self.output);
        let image = faces.process(
            frame,
            self.input,
            base,
            detect,
            &settings.yunet_socket,
            control,
        );
        if control.cancelled() {
            return Err("cancelled");
        }
        // Keep late viewers close to an IDR even when the camera is slow.
        if ns.saturating_sub(self.clock.last_idr) >= SECOND {
            let target = self.clock.abr_kbps(settings);
            // ABR is immutable in h264r. Switch at an IDR, keeping the same
            // RTSP publication and parameter sets. Ignore minor cadence noise.
            if self.abr_kbps.abs_diff(target) > self.abr_kbps / 20 {
                self.encoder = video::encoder(settings, self.output, target)?;
                self.abr_kbps = target;
            } else {
                self.encoder.request_keyframe();
            }
        }
        let pts = ((u128::from(ns) * 90_000 + 500_000_000) / 1_000_000_000) as i64;
        let packet = video::encode(&mut self.encoder, &image, pts)?;
        if packet.is_keyframe {
            self.clock.last_idr = ns;
        }
        if control.cancelled() {
            return Err("cancelled");
        }
        self.publisher.send(packet).map_err(|_| "publish_failed")
    }
}

fn dimensions(frame: &Packet) -> Size {
    (
        frame.msg["width"].as_u64().unwrap() as u32,
        frame.msg["height"].as_u64().unwrap() as u32,
    )
}

fn stream(
    listener: Listener,
    initial: Settings,
    mgmt: &Socket,
    endpoint: &Endpoint,
    control: &Control,
) -> Result<(), &'static str> {
    let mut input = Input::default();
    let mut faces = Faces::default();
    let mut desired = initial;
    let mut applied: Option<Settings> = None;
    let mut live: Option<Live> = None;
    loop {
        {
            let mut commands = control.0.lock().unwrap();
            if commands.stopped {
                return Ok(());
            }
            if let Some(next) = commands.pending.take() {
                desired = next;
            }
        }
        if let Some(current) = &mut live {
            current.publisher.check().map_err(|_| "publisher_closed")?;
        }
        let Some(frame) = input
            .next(&listener, &desired.source_id)
            .map_err(|_| "input_io")?
        else {
            thread::sleep(Duration::from_millis(2));
            continue;
        };
        if let Some(previous) = &applied
            && previous.generation != desired.generation
            && let Err(error) = video::output(dimensions(&frame), desired.long_edge_px)
        {
            // Keep serving the current publisher on unsupported updates.
            control.notify(mgmt, &desired.state(Some(error), true))?;
            desired = previous.clone();
        }
        let configure = applied
            .as_ref()
            .is_none_or(|s| s.generation != desired.generation);
        if !configure
            && let Some(current) = &mut live
            && current.input == dimensions(&frame)
            && frame.msg["session_id"] == current.session
        {
            if let Err(e) = current.publish(&desired, &frame, &mut faces, control)
                && !control.cancelled()
            {
                return Err(e);
            }
            continue;
        }

        // MediaMTX allows one publisher per path. Close it before switching,
        // then explicitly re-open the last good settings if the update fails.
        drop(live.take());
        let mut begin = |settings: &Settings| {
            let mut current = Live::start(settings, endpoint, &frame, control)?;
            current.publish(settings, &frame, &mut faces, control)?;
            Ok::<_, &'static str>(current)
        };
        let result = begin(&desired);
        if control.cancelled() {
            continue;
        }
        match result {
            Ok(current) => {
                live = Some(current);
                if configure {
                    control.notify(mgmt, &desired.state(None, false))?;
                    applied = Some(desired.clone());
                }
            }
            Err(e) if configure => {
                if let Some(previous) = &applied {
                    live = begin(previous).ok();
                }
                control.notify(mgmt, &desired.state(Some(e), live.is_some()))?;
                if live.is_none() {
                    return Err(e);
                }
                desired = applied.clone().unwrap();
            }
            Err(e) => return Err(e),
        }
    }
}

fn run() -> io::Result<()> {
    let mgmt = Socket::management()?;
    mgmt.set_write_timeout(Some(Duration::from_millis(250)))?;
    let msg = mgmt.recv()?.msg;
    if msg["type"] != "configure" {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let prepare = || {
        let settings = Settings::parse(&msg)?;
        let endpoint = Endpoint::load()?;
        let listener = Listener::bind(&settings.listen).map_err(|_| "listen_failed")?;
        listener
            .set_nonblocking(true)
            .map_err(|_| "listen_failed")?;
        Ok::<_, &'static str>((settings, endpoint, listener))
    };
    let (initial, endpoint, listener) = prepare().map_err(|reason| {
        let _ = mgmt.send_msg(&response(&msg, Some(reason)));
        io::Error::other(reason)
    })?;
    let control = Arc::new(Control::default());
    let reader = mgmt.try_clone()?;
    let commands = Arc::clone(&control);
    let initial_copy = initial.clone();
    thread::spawn(move || commands.read(&reader, &initial_copy));
    mgmt.send_msg(&response(&msg, None))?;
    let result = stream(listener, initial, &mgmt, &endpoint, &control);
    let c = control.0.lock().unwrap();
    if c.shutdown {
        mgmt.send_msg(&json!({"type":"stopped","ok":true}))?;
    }
    if c.stopped {
        Ok(())
    } else {
        result.map_err(io::Error::other)
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("gate-stream error={err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_cap_and_detection_windows() {
        for source in [5, 10, 20, 25, 30, 60] {
            for fps in [10, 20, 25, 30] {
                for pts in [true, false] {
                    let mut clock = Clock::default();
                    let mut detections = Vec::new();
                    for n in 0..source {
                        let ns = n * 1_000_000_000u64 / source;
                        if let Some((_, detect)) = clock.sample(pts.then_some(ns as i64), ns, fps) {
                            detections.push(detect);
                        }
                    }
                    assert_eq!(detections.len(), source.min(fps as u64) as usize);
                    if source == 30 && fps == 30 {
                        assert!(
                            detections
                                .chunks_exact(3)
                                .all(|c| c == [true, false, false])
                        );
                    }
                    assert_eq!(
                        detections.into_iter().filter(|d| *d).count(),
                        source.min(10) as usize
                    );
                }
            }
        }
    }

    #[test]
    fn jittered_ten_fps_is_sampled_and_detected_in_full() {
        for fps in [10, 20, 30] {
            for pts in [true, false] {
                let mut clock = Clock::default();
                for i in 0..40 {
                    let ns = (i * 100 - i % 2) * 1_000_000;
                    assert_eq!(
                        clock.sample(pts.then_some(ns as i64), ns, fps),
                        Some((ns, true))
                    );
                }
            }
        }
        // The requested cap also guarantees at most ten samples per second,
        // even when one accepted picture is late and the next is early.
        let mut clock = Clock::default();
        for ms in [
            0, 170, 240, 340, 414, 511, 632, 765, 864, 916, 1040, 1180, 1260, 1299,
        ] {
            let ns = ms * 1_000_000;
            assert_eq!(clock.sample(None, ns, 10), Some((ns, true)));
        }
    }

    #[test]
    fn abr_tracks_published_rate_and_recovers_at_the_cap() {
        for fps in [10, 30] {
            let settings = Settings {
                source_id: "front".into(),
                listen: "stream".into(),
                yunet_socket: "detect".into(),
                generation: 1,
                long_edge_px: 640,
                bitrate_bps: 1_000_000,
                fps,
            };
            let mut clock = Clock::default();
            assert_eq!(clock.abr_kbps(&settings), 1000);
            for n in 0..=5 {
                clock.sample(None, n * SECOND / 5, fps).unwrap();
            }
            assert_eq!(clock.abr_kbps(&settings), 1000 * fps / 5);
            for n in 1..=60 {
                clock.sample(None, SECOND + n * SECOND / 60, fps);
            }
            assert_eq!(clock.abr_kbps(&settings), 1000);
        }
    }
}
