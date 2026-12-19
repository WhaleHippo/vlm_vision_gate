//! One MediaMTX reader. Reuse gate-ingest's RTSP handshake, keepalive and
//! RFC 6184 depacketizer, supplying a desktop sink instead of the Linux IPC sink.
use std::{
    sync::{Arc, Mutex, Weak},
    thread,
};

pub(crate) mod h264;
#[path = "../../modules/gate-ingest/src/rtsp.rs"]
mod rtsp;
#[cfg(test)]
mod tests;

pub(crate) type InputResult<T = ()> = Result<T, &'static str>;

#[derive(Default)]
struct Output {
    jpeg: Vec<u8>,
    error: Option<&'static str>,
}

pub struct Preview {
    output: Arc<Mutex<Output>>,
    worker: thread::JoinHandle<()>,
}

impl Preview {
    pub fn start(port: u16, source: String) -> Result<Self, String> {
        if port == 0
            || source.is_empty()
            || source.len() > 64
            || !source
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        {
            return Err("invalid_rtsp_path".into());
        }
        let url = format!("rtsp://127.0.0.1:{port}/{source}");
        let output = Arc::new(Mutex::new(Output::default()));
        let mut input = Input {
            routes: Routes(Arc::downgrade(&output)),
        };
        let worker = thread::Builder::new()
            .name("rtsp-preview".into())
            .spawn(move || {
                let error = rtsp::play(&url, &mut input).err().unwrap_or("rtsp_bye");
                if let Some(output) = input.routes.0.upgrade() {
                    output.lock().unwrap().error = Some(error);
                }
            })
            .map_err(|_| "rtsp_worker")?;
        Ok(Self { output, worker })
    }

    pub fn frame(&self) -> Result<Vec<u8>, String> {
        let mut output = self.output.lock().map_err(|_| "rtsp_worker")?;
        if output.jpeg.is_empty() {
            if let Some(error) = output.error {
                return Err(error.into());
            }
            if self.worker.is_finished() {
                return Err("rtsp_worker".into());
            }
        }
        Ok(std::mem::take(&mut output.jpeg))
    }
}

// Dropping Preview releases the only persistent strong reference. The reader
// checks this at every packet and has a socket timeout for stalled sources.
struct Routes(Weak<Mutex<Output>>);

impl Routes {
    fn running(&self) -> InputResult {
        self.0.upgrade().map(|_| ()).ok_or("shutdown")
    }
}

pub(crate) struct Input {
    routes: Routes,
}

impl Input {
    fn deliver(&self, jpeg: Vec<u8>) -> InputResult {
        let output = self.routes.0.upgrade().ok_or("shutdown")?;
        output.lock().map_err(|_| "rtsp_worker")?.jpeg = jpeg;
        Ok(())
    }
}
