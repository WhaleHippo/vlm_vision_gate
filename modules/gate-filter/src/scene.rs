use gate_ipc::{Buffer, Packet, Role, image, monotonic_ns};
use image::{ImageBuffer, Rgb, RgbImage, imageops};
use serde_json::{Value, json};
use std::{borrow::Cow, io};

// Average small regions to suppress sensor noise, retaining color-only changes.
pub struct Scene {
    dimensions: (u32, u32),
    sample: RgbImage,
}

impl Scene {
    pub fn inspect(frame: &Packet) -> io::Result<Option<Self>> {
        let pixels = pixels(frame)?;
        let (w, h) = pixels.dimensions();
        let sample = imageops::thumbnail(&pixels, w.min(160), h.min(90));
        let n = sample.as_raw().len() / 3;
        let dark = sample
            .pixels()
            .filter(|p| p.0.iter().all(|&c| c <= 5))
            .count();
        let white = sample
            .pixels()
            .filter(|p| p.0.iter().all(|&c| c >= 250))
            .count();
        // Reject near-complete blackout or clipping without requiring texture.
        if dark.max(white) * 1000 >= n * 995 {
            return Ok(None);
        }
        Ok(Some(Self {
            dimensions: (w, h),
            sample,
        }))
    }

    pub fn similar(&self, last: &Self) -> bool {
        if self.dimensions != last.dimensions {
            return false;
        }
        let pairs = || self.sample.pixels().zip(last.sample.pixels());
        let mut shifts: Vec<i16> = pairs()
            .map(|(a, b)| {
                let luma = |p: &Rgb<u8>| (3 * p[0] as i16 + 6 * p[1] as i16 + p[2] as i16) / 10;
                luma(a) - luma(b)
            })
            .collect();
        let n = shifts.len();
        // Compensate for mild exposure drift, preserving large uniform transitions.
        let offset = (*shifts.select_nth_unstable(n / 2).1).clamp(-8, 8);
        let changed = pairs()
            .filter(|(a, b)| (0..3).any(|i| (a[i] as i16 - b[i] as i16 - offset).abs() >= 16))
            .count();
        // Around 22 cells of a 160 x 90 sample, or one on tiny inputs.
        changed * 10_000 < n * 15
    }
}

fn pixels(frame: &Packet) -> io::Result<ImageBuffer<Rgb<u8>, Cow<'_, [u8]>>> {
    // gate-ipc checked the format, layout and FD bounds. Exclude row padding
    // from both the comparison and resampling while preserving the original FD.
    let m = &frame.msg;
    let w = m["width"].as_u64().unwrap() as u32;
    let h = m["height"].as_u64().unwrap() as u32;
    let stride = m["stride_bytes"].as_u64().unwrap() as usize;
    let row = w as usize * 3;
    let bytes = frame.buffers[0].bytes();
    let rgb = if row == stride {
        Cow::Borrowed(bytes)
    } else {
        let mut packed = Vec::with_capacity(row * h as usize);
        for line in bytes.chunks_exact(stride) {
            packed.extend_from_slice(&line[..row]);
        }
        Cow::Owned(packed)
    };
    ImageBuffer::from_raw(w, h, rgb).ok_or(io::ErrorKind::InvalidData.into())
}

pub fn enqueue(frame: &Packet) -> io::Result<(Value, Buffer)> {
    // Selection has just passed. Resizing and IPC can span a resume.
    let selected_ns = monotonic_ns();
    let m = &frame.msg;
    let pixels = pixels(frame)?;
    let (w, h) = pixels.dimensions();
    let edge = u64::from(w.max(h));
    let scale = |n: u32| ((u64::from(n) * 960 + edge / 2) / edge).max(1) as u32;
    let scaled = (edge > 960)
        .then(|| imageops::resize(&pixels, scale(w), scale(h), imageops::FilterType::Triangle));
    let (iw, ih, bytes) = match &scaled {
        Some(s) => (s.width(), s.height(), s.as_raw().as_slice()),
        None => (w, h, pixels.as_raw().as_ref()),
    };
    let request = json!({
        "type":"enqueue", "source_id":m["source_id"], "session_id":m["session_id"],
        "frame_id":m["frame_id"], "pts_ns":m["pts_ns"], "selected_ns":selected_ns,
        "received_at_unix_ms":m["received_at_unix_ms"],
        "original":image(w,h,m["stride_bytes"].as_u64().unwrap() as usize),
        "inference":image(iw,ih,iw as usize * 3)
    });
    let inference = Buffer::new(&request, Role::Inference, bytes)?;
    Ok((request, inference))
}
