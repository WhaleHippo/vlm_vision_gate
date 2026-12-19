mod v4l2;

use crate::{Input, InputResult, Layout, h264::Matrix, route::MAX_BYTES};
use image::{ImageFormat, ImageReader, Limits};
use rscam::{Camera, Config, IntervalInfo, ResolutionInfo};
use std::io::Cursor;

type Size = (u32, u32);

fn modes(camera: &Camera) -> Vec<Config<'static>> {
    let mut modes = Vec::new();
    let formats: Vec<_> = camera
        .formats()
        .map_while(Result::ok)
        .map(|f| f.format)
        .collect();
    for format in [b"RGB3", b"MJPG", b"YUYV"] {
        if !formats.contains(format) {
            continue;
        }
        let resolutions = match camera.resolutions(format) {
            Ok(ResolutionInfo::Discretes(sizes)) => sizes,
            Ok(ResolutionInfo::Stepwise { min, max, .. }) => vec![max, min],
            Err(_) => continue,
        };
        for (w, h) in resolutions {
            if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_BYTES as u64 / 3 {
                continue;
            }
            let intervals = match camera.intervals(format, (w, h)) {
                Ok(IntervalInfo::Discretes(times)) => times,
                Ok(IntervalInfo::Stepwise { min, .. }) => vec![min],
                Err(_) => vec![(1, 30)],
            };
            for (n, d) in intervals {
                if n != 0 && d != 0 {
                    modes.push(Config {
                        format,
                        resolution: (w, h),
                        interval: (n, d),
                        ..Config::default()
                    });
                }
            }
        }
    }
    modes.sort_by_key(|mode| {
        let (w, h) = mode.resolution;
        let (n, d) = mode.interval;
        std::cmp::Reverse((w * h, (d / n).min(30)))
    });
    modes
}

fn unpack(
    (width, height): Size,
    format: [u8; 4],
    step: usize,
    bytes: &[u8],
) -> InputResult<(Layout, Vec<u8>)> {
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_BYTES as u64 / 3 {
        return Err("camera_size");
    }
    let w = width as usize;
    let h = height as usize;
    let mut layout = Layout {
        width,
        height,
        stride: w * 3,
        format,
    };
    let rgb = if &format == b"MJPG" {
        let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Jpeg);
        let mut limits = Limits::default();
        limits.max_image_width = Some(width);
        limits.max_image_height = Some(height);
        limits.max_alloc = Some(MAX_BYTES as u64);
        reader.limits(limits);
        let decoded = reader.decode().map_err(|_| "camera_jpeg")?;
        if decoded.width() != width || decoded.height() != height {
            return Err("camera_dimensions");
        }
        decoded.into_rgb8().into_raw()
    } else {
        // Use negotiated bytesperline. A truncated payload can still be
        // divisible by height, giving an incorrect start for every later row.
        if step.checked_mul(h) != Some(bytes.len()) || bytes.len() > MAX_BYTES {
            return Err("camera_stride");
        }
        match &format {
            b"RGB3" if step >= w * 3 => {
                layout.stride = step;
                bytes.to_vec()
            }
            b"YUYV" if step >= w * 2 && w.is_multiple_of(2) => {
                let mut rgb = Vec::with_capacity(w * h * 3);
                for row in bytes.chunks_exact(step) {
                    for pair in row[..w * 2].chunks_exact(4) {
                        rgb.extend(Matrix::SD.rgb(pair[0], pair[1], pair[3]));
                        rgb.extend(Matrix::SD.rgb(pair[2], pair[1], pair[3]));
                    }
                }
                rgb
            }
            _ => return Err("camera_format"),
        }
    };
    Ok((layout, rgb))
}

pub fn capture(path: &str, input: &mut Input) -> InputResult {
    let modes = modes(&Camera::new(path).map_err(|_| "camera_open")?);
    let mut last_error = "camera_mode";
    for mode in modes {
        input.routes.running()?;
        match v4l2::Capture::start(path, &mode) {
            Ok(camera) => return camera.run(input),
            Err(reason) => last_error = reason,
        }
    }
    Err(last_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn yuyv_ignores_row_padding_and_rejects_truncated_rows() {
        let bytes = [16, 128, 235, 128, 9, 9, 235, 128, 16, 128, 9, 9];
        let (layout, rgb) = unpack((2, 2), *b"YUYV", 6, &bytes).unwrap();
        assert_eq!(layout.stride, 6);
        assert_eq!(rgb, [0, 0, 0, 255, 255, 255, 255, 255, 255, 0, 0, 0]);
        assert!(unpack((2, 2), *b"YUYV", 6, &bytes[..7]).is_err());
        assert!(unpack((2, 2), *b"YUYV", 6, &bytes[..10]).is_err());
        assert!(unpack((2, 2), *b"RGB3", 8, &[0; 14]).is_err());
    }

    #[test]
    fn padded_rgb_stalled_audit_and_mid_session_rotation() {
        use crate::Routes;
        use gate_ipc::{Listener, Socket, monotonic_ns};
        use std::{
            sync::Arc,
            thread,
            time::{Duration, Instant},
        };
        let _guard = crate::route::FD_TEST_LOCK.lock().unwrap();
        let (control, state) = Socket::pair().unwrap();
        let routes = Arc::new(Routes::default());
        let mut input = Input {
            routes: routes.clone(),
            control,
            source: "test".into(),
            audit: true,
            layout: None,
            session: 0,
            id: 0,
            playback: Some((0, Instant::now())),
        };
        let receiver = |route: &crate::route::Route| {
            let path = std::env::temp_dir().join(format!(
                "ingest-{}-{}",
                std::process::id(),
                monotonic_ns()
            ));
            let listener = Listener::bind(&path).unwrap();
            route.subscribe(path.to_str().unwrap());
            let socket = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            socket
        };
        let fd_count = || std::fs::read_dir("/proc/self/fd").unwrap().count();
        let initial = fd_count();
        let (wide, pixels) = unpack((4, 2), *b"RGB3", 16, &[99; 32]).unwrap();
        struct Cleanup<'a>(&'a Routes);
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                self.0.stream.close();
                self.0.audit.close();
            }
        }
        thread::scope(|scope| {
            let _cleanup = Cleanup(&routes);
            scope.spawn(|| routes.audit.send_loop("test", "audit"));
            scope.spawn(|| routes.stream.send_loop("test", "stream"));
            let audit = receiver(&routes.audit);
            let stream = receiver(&routes.stream);
            let initial = fd_count();
            for i in 0..100i64 {
                input.deliver(wide, &pixels, Some(i * 500_000_000)).unwrap();
                let pkt = stream.recv().unwrap();
                assert_eq!(pkt.msg["frame_id"], i + 1);
                assert_eq!(pkt.msg["stride_bytes"], 16);
                assert_eq!(pkt.buffers[0].bytes(), pixels);
                assert!(fd_count() <= initial + 6);
            }
            let old = state.recv().unwrap().msg["session_id"].clone();
            let mut received = Vec::new();
            while received.last() != Some(&100) {
                received.push(audit.recv().unwrap().msg["frame_id"].as_u64().unwrap());
            }
            assert!(received.len() <= 3, "{received:?}");
            assert!(received.ends_with(&[99, 100]), "{received:?}");
            let (tall, pixels) = unpack((2, 4), *b"RGB3", 6, &[27; 24]).unwrap();
            input.deliver(tall, &pixels, None).unwrap();
            let new = state.recv().unwrap().msg["session_id"].clone();
            assert_ne!(old, new);
            for s in [&audit, &stream] {
                let pkt = s.recv().unwrap();
                assert_eq!(pkt.msg["session_id"], new);
                assert_eq!(pkt.msg["frame_id"], 1);
                assert!(pkt.msg["pts_ns"].is_null());
                assert!(pkt.msg["received_at_unix_ms"].is_u64());
                assert_eq!(pkt.msg["width"], 2);
                assert_eq!(pkt.msg["height"], 4);
                assert_eq!(pkt.msg["stride_bytes"], 6);
                assert_eq!(pkt.buffers[0].bytes(), pixels);
            }
            // WebP limits apply only to storage. Preserve the full RGB image
            // and deliver it on both routes at and beyond each axis limit.
            for side in [16_384, 16_385] {
                for (width, height) in [(side, 2), (2, side)] {
                    let stride = width as usize * 3;
                    let pixels = vec![63; stride * height as usize];
                    let (layout, _) = unpack((width, height), *b"RGB3", stride, &pixels).unwrap();
                    input.deliver(layout, &pixels, None).unwrap();
                    let ready = state.recv().unwrap().msg;
                    assert_eq!(ready["state"], "ready");
                    for s in [&audit, &stream] {
                        let pkt = s.recv().unwrap();
                        assert_eq!(pkt.msg["session_id"], ready["session_id"]);
                        assert_eq!(pkt.msg["width"], width);
                        assert_eq!(pkt.msg["height"], height);
                        assert_eq!(pkt.buffers[0].bytes(), pixels);
                    }
                }
            }
        });
        assert!(fd_count() <= initial);
    }
}
