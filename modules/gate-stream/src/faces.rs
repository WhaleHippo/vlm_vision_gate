use crate::{Control, video::Size};
use gate_ipc::{Packet, Socket, matches_response, monotonic_ns};
use image::{RgbImage, imageops};
use serde_json::json;
use std::{io, sync::Arc, time::Duration};

type Face = [u32; 4];
const DETECT_NS: u64 = 85_000_000;

fn detect(path: &str, frame: &Packet, control: &Control) -> Result<Vec<Face>, &'static str> {
    let start = monotonic_ns();
    let deadline = start + DETECT_NS;
    let mut req = frame.msg.clone();
    req["type"] = json!("detect");
    req["purpose"] = json!("stream");
    req["detection_id"] = json!(format!("stream-{}-{start}", std::process::id()));
    req["deadline_ns"] = json!(deadline);
    let socket = Arc::new(Socket::connect(path).map_err(|_| "detector_unavailable")?);
    control.watch_detector(&socket)?;
    socket
        .set_write_timeout(Some(Duration::from_millis(5)))
        .map_err(|_| "detector_io")?;
    socket
        .send(&req, &[&frame.buffers[0]])
        .map_err(|_| "detector_io")?;
    loop {
        let remaining = deadline.saturating_sub(monotonic_ns());
        if remaining == 0 {
            return Err("detector_timeout");
        }
        socket
            .set_read_timeout(Some(Duration::from_nanos(remaining)))
            .map_err(|_| "detector_io")?;
        let reply = socket
            .recv()
            .map_err(|err| match err.kind() {
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => "detector_timeout",
                io::ErrorKind::InvalidData => "invalid_response",
                _ => "detector_io",
            })?
            .msg;
        if monotonic_ns() >= deadline {
            return Err("detector_timeout");
        }
        if !matches_response(&req, &reply) {
            continue;
        }
        if reply["ok"] != true {
            return Err("detector_error");
        }
        return serde_json::from_value(reply["faces"].clone()).map_err(|_| "invalid_coordinates");
    }
}

fn blur(base: &RgbImage, (iw, ih): Size, faces: &[Face]) -> Result<RgbImage, &'static str> {
    let (ow, oh) = base.dimensions();
    let mut copy = base.clone();
    let mut budget = 4 * u64::from(ow) * u64::from(oh);
    let project = |a: u32, length: u32, input: u32, output: u32| {
        let b = a
            .checked_add(length)
            .filter(|&b| b > a && b <= input)
            .ok_or("invalid_coordinates")?;
        let first = (u64::from(a) * u64::from(output) / u64::from(input)) as u32;
        let end = (u64::from(b) * u64::from(output)).div_ceil(u64::from(input)) as u32;
        Ok::<_, &'static str>((first, end - first))
    };
    for &[x, y, w, h] in faces {
        let (left, width) = project(x, w, iw, ow)?;
        let (top, height) = project(y, h, ih, oh)?;
        if width < 2 || height < 2 {
            return Err("blur_failed");
        }
        budget = budget
            .checked_sub(u64::from(width) * u64::from(height))
            .ok_or("blur_failed")?;
        let roi = imageops::crop_imm(&copy, left, top, width, height).to_image();
        let blurred = imageops::fast_blur(&roi, (width.min(height) as f32 / 6.).max(2.));
        imageops::replace(&mut copy, &blurred, left.into(), top.into());
    }
    Ok(copy)
}

#[derive(Default)]
pub struct Faces {
    detector_epoch: u64,
    regions: Vec<Face>,
    detections: u64,
    empty: u64,
    failures: u64,
}

impl Faces {
    pub fn process(
        &mut self,
        frame: &Packet,
        input: Size,
        base: RgbImage,
        fresh: bool,
        path: &str,
        control: &Control,
    ) -> RgbImage {
        let start = monotonic_ns();
        let epoch = control.detector_epoch();
        let result = (|| {
            if self.detector_epoch != epoch {
                self.detector_epoch = epoch;
                self.regions.clear();
                if !fresh {
                    return Err("detector_reset");
                }
            }
            if fresh {
                self.regions.clear();
                self.detections += 1;
                self.regions = detect(path, frame, control)?;
                if self.regions.is_empty() {
                    self.empty += 1;
                }
            }
            if self.regions.is_empty() {
                return Ok(None);
            }
            let blurred = blur(&base, input, &self.regions)?;
            if control.detector_epoch() != epoch {
                return Err("detector_reset");
            }
            Ok(Some(blurred))
        })();
        if fresh || result.is_err() {
            let status = match &result {
                Ok(None) => "no_face",
                Ok(Some(_)) => "blurred",
                Err(_) => {
                    self.failures += 1;
                    self.regions.clear();
                    "fallback"
                }
            };
            eprintln!(
                "gate-stream source={} session={} frame={} face={status} error={} elapsed_us={} detections={} no_face={} failures={}",
                frame.msg["source_id"],
                frame.msg["session_id"],
                frame.msg["frame_id"],
                result.as_ref().err().copied().unwrap_or("none"),
                (monotonic_ns() - start) / 1000,
                self.detections,
                self.empty,
                self.failures
            );
        }
        result.ok().flatten().unwrap_or(base)
    }
}
