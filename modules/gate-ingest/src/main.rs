mod camera;
mod h264;
mod route;
mod rtsp;

use gate_ipc::{Buffer, MAX_WEBP_DIMENSION, Role, Socket, image, monotonic_ns, response};
use route::{Frame, Route};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io,
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

// Input errors are deliberately category codes. Device paths, URIs and decoder
// diagnostics can contain secrets or image data.
type InputResult<T = ()> = Result<T, &'static str>;

#[derive(Deserialize)]
struct Config {
    source_id: String,
    kind: String,
    adapter: String,
    endpoint: String,
    audit: bool,
}

impl Config {
    fn parse(msg: &Value) -> Option<Self> {
        let c: Self = serde_json::from_value(msg.clone()).ok()?;
        (!c.source_id.is_empty()
            && c.source_id.len() <= 64
            && c.source_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            && !c.endpoint.is_empty()
            && !c.endpoint.contains(['\0', '\r', '\n'])
            && matches!(
                (c.kind.as_str(), c.adapter.as_str()),
                ("camera", "v4l2") | ("camera" | "video", "rtsp") | ("video", "file")
            ))
        .then_some(c)
    }
}

#[derive(Default)]
struct Routes {
    stream: Route,
    audit: Route,
    stop: AtomicBool,
}

impl Routes {
    fn reset(&self) {
        self.stream.new_session();
        self.audit.new_session();
    }

    fn running(&self) -> InputResult {
        if self.stop.load(Ordering::Acquire) {
            Err("shutdown")
        } else {
            Ok(())
        }
    }

    fn pause(&self, duration: Duration) -> InputResult {
        let start = Instant::now();
        while let Some(left) = duration.checked_sub(start.elapsed()) {
            self.running()?;
            thread::park_timeout(left);
        }
        self.running()
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Layout {
    width: u32,
    height: u32,
    stride: usize,
    // Track pre-conversion format changes even though all outputs are RGB8.
    format: [u8; 4],
}

struct Input {
    routes: Arc<Routes>,
    control: Socket,
    source: String,
    audit: bool,
    layout: Option<Layout>,
    session: u64,
    id: u64,
    playback: Option<(i64, Instant)>,
}

impl Input {
    fn state(&self, state: &str, reason: Option<&str>) -> InputResult {
        let mut msg = json!({"type":"input_state","source_id":self.source,"state":state});
        if self.layout.is_some() {
            msg["session_id"] = json!(self.session.to_string());
        }
        if let Some(reason) = reason {
            msg["error"] = json!(reason);
        }
        eprintln!(
            "gate-ingest source={} session={} frames={} state={state} reason={}",
            self.source,
            self.session,
            self.id,
            reason.unwrap_or("none")
        );
        self.control.send_msg(&msg).map_err(|_| "management")
    }

    fn deliver(&mut self, layout: Layout, rgb: &[u8], pts: Option<i64>) -> InputResult {
        self.routes.running()?;
        if layout.width == 0
            || layout.height == 0
            || layout.stride < layout.width as usize * 3
            || layout.stride.checked_mul(layout.height as usize) != Some(rgb.len())
            || rgb.len() > route::MAX_BYTES
        {
            return Err("invalid_layout");
        }
        let arrival = monotonic_ns();
        let received_at_unix_ms: u64 = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "invalid_clock")?
            .as_millis()
            .try_into()
            .map_err(|_| "invalid_clock")?;
        let sample_time = match (self.playback, pts) {
            (Some((base, _)), Some(t)) => t.saturating_sub(base).max(0) as u64,
            _ => arrival,
        };
        if self.layout != Some(layout) {
            self.routes.reset();
            self.layout = Some(layout);
            self.session = arrival.max(self.session + 1);
            self.id = 0;
            if self.audit && layout.width.max(layout.height) > MAX_WEBP_DIMENSION {
                eprintln!(
                    "gate-ingest source={} session={} width={} height={} storage_warning=webp_dimension_exceeded",
                    self.source, self.session, layout.width, layout.height
                );
            }
            self.state("ready", None)?;
        }
        self.id += 1;
        let stream = self.routes.stream.wants(arrival, sample_time);
        let audit = self.routes.audit.wants(arrival, sample_time);
        if !stream && !audit {
            return Ok(());
        }

        let mut msg = image(layout.width, layout.height, layout.stride);
        msg["type"] = json!("frame");
        msg["source_id"] = json!(self.source);
        msg["session_id"] = json!(self.session.to_string());
        msg["frame_id"] = json!(self.id);
        msg["pts_ns"] = json!(pts);
        msg["received_at_unix_ms"] = json!(received_at_unix_ms);
        let Ok(original) = Buffer::new(&msg, Role::Original, rgb) else {
            eprintln!(
                "gate-ingest source={} session={} frame={} buffer_error",
                self.source, self.session, self.id
            );
            return Ok(());
        };
        let frame = Arc::new(Frame { msg, original });
        if stream {
            self.routes.stream.push(&frame, arrival, None);
        }
        if audit {
            self.routes.audit.push(&frame, arrival, Some(sample_time));
        }
        Ok(())
    }

    fn run(mut self, config: Config) {
        let mut delay = Duration::from_millis(250);
        while self.routes.running().is_ok() {
            let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                match config.adapter.as_str() {
                    "file" => h264::file(&config.endpoint, &mut self),
                    "rtsp" => {
                        rtsp::play(&config.endpoint, &mut self)?;
                        // An RTCP BYE ends a recording, but a live camera
                        // may be rebooting. Reopen it under a new session.
                        if config.kind == "camera" {
                            Err("rtsp_bye")
                        } else {
                            Ok(())
                        }
                    }
                    _ => camera::capture(&config.endpoint, &mut self),
                }
            }))
            .unwrap_or(Err("decoder_panic"));
            if self.routes.running().is_err() {
                break;
            }
            match attempt {
                Ok(()) => {
                    let _ = self.state("ended", None);
                    break;
                }
                Err("management") => break,
                Err(reason) => {
                    let state = if self.layout.is_some() {
                        "disconnected"
                    } else {
                        "error"
                    };
                    if self.state(state, Some(reason)).is_err() || config.adapter == "file" {
                        break;
                    }
                    if self.layout.take().is_some() {
                        delay = Duration::from_millis(250);
                    }
                    self.routes.reset();
                    if self.routes.pause(delay).is_err() {
                        break;
                    }
                    delay = (delay * 2).min(Duration::from_secs(5));
                }
            }
        }
    }
}

fn run() -> io::Result<()> {
    let control = Socket::management()?;
    control.set_write_timeout(Some(Duration::from_millis(500)))?;
    let msg = control.recv()?.msg;
    if msg["type"] != "configure" {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let Some(config) = Config::parse(&msg) else {
        control.send_msg(&response(&msg, Some("invalid_input")))?;
        return Err(io::ErrorKind::InvalidData.into());
    };
    let source = config.source_id.clone();
    let audit = config.audit;
    let routes = Arc::new(Routes::default());
    let input = Input {
        routes: routes.clone(),
        control: control.try_clone()?,
        source: source.clone(),
        audit,
        layout: None,
        session: 0,
        id: 0,
        playback: None,
    };
    let mut start = Some(move || thread::spawn(move || input.run(config)));
    let mut decoder = None;
    let senders = ["stream", "audit"].map(|name| {
        let routes = routes.clone();
        let source = source.clone();
        thread::spawn(move || {
            let route = if name == "stream" {
                &routes.stream
            } else {
                &routes.audit
            };
            route.send_loop(&source, name)
        })
    });

    control.send_msg(&response(&msg, None))?;
    if !audit {
        decoder = Some(start.take().unwrap()());
    }
    let result = loop {
        let msg = match control.recv() {
            Ok(packet) => packet.msg,
            Err(err) => break Err(err),
        };
        match msg["type"].as_str() {
            Some("shutdown") => break Ok(msg),
            Some("subscribe" | "unsubscribe") if msg["source_id"] == source => {
                let is_audit = msg["route"] == "audit";
                if is_audit && !audit {
                    continue;
                }
                let route = if is_audit {
                    &routes.audit
                } else {
                    &routes.stream
                };
                if msg["type"] == "unsubscribe" {
                    route.unsubscribe();
                } else if let Some(path) = msg["socket"].as_str() {
                    route.subscribe(path);
                } else {
                    continue;
                }
                // Only the audit decision releases playback of the designated
                // source. An unsubscribe means the filter isn't ready yet.
                if is_audit && let Some(spawn) = start.take() {
                    decoder = Some(spawn());
                }
            }
            Some("subscribe" | "unsubscribe") => continue,
            _ => break Err(io::ErrorKind::InvalidData.into()),
        }
    };
    routes.stop.store(true, Ordering::Release);
    routes.stream.close();
    routes.audit.close();
    for sender in senders {
        let _ = sender.join();
    }
    if let Some(worker) = decoder {
        worker.thread().unpark();
        // Device setup and DNS can outlive a device. Never let them
        // prevent process exit, which releases any stuck kernel handles.
        let deadline = Instant::now() + Duration::from_millis(250);
        while !worker.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        if worker.is_finished() {
            let _ = worker.join();
        }
    }
    match result {
        Ok(stop) => control.send_msg(&response(&stop, None)),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(()),
        Err(e) => Err(e),
    }
}

fn main() -> ExitCode {
    std::panic::set_hook(Box::new(|_| eprintln!("gate-ingest panic")));
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("gate-ingest management_error={:?}", e.kind());
            ExitCode::FAILURE
        }
    }
}
