use crate::Settings;
use gate_ipc::Packet;
use h264r::{AvccConfig, Config, Encoder, FrameView, Preset, Profile, RateControl};
use image::RgbImage;

pub type Size = (u32, u32);

pub fn output((w, h): Size, limit: u32) -> Result<Size, &'static str> {
    // 4:2:0 requires even dimensions. Never round up past the input or the cap.
    let longest = w.max(h);
    let edge = longest.min(limit) & !1;
    let scale = |v: u32| {
        let rounded =
            (u64::from(v) * u64::from(edge) + u64::from(longest)) / (2 * u64::from(longest));
        (rounded as u32 * 2).max(2).min(v & !1)
    };
    let out = (scale(w), scale(h));
    if edge < 2
        || out.0 == 0
        || out.1 == 0
        || out.0.max(out.1) > 16_384
        || out.0.saturating_mul(out.1) > 4096 * 2160
    {
        return Err("unsupported_resolution");
    }
    Ok(out)
}

// Sample the immutable RGB8 mapping directly, including when the input rows
// are padded. Working memory scales with the published image.
pub fn resize(frame: &Packet, (iw, ih): Size, (w, h): Size) -> RgbImage {
    let stride = frame.msg["stride_bytes"].as_u64().unwrap() as usize;
    let pixels = frame.buffers[0].bytes();
    let mut data = Vec::with_capacity((w * h * 3) as usize);
    if (iw, ih) == (w, h) {
        for row in pixels.chunks_exact(stride) {
            data.extend_from_slice(&row[..w as usize * 3]);
        }
    } else {
        // Bilinear interpolation at each output pixel's center in 8.8 fixed point.
        let position = |i: u32, input: u32, output: u32| {
            let p = (2 * i as u64 + 1) * input as u64 * 128 / output as u64 - 128;
            let a = (p >> 8) as usize;
            (a, (a + 1).min(input as usize - 1), (p & 255) as u32)
        };
        let columns: Vec<_> = (0..w).map(|x| position(x, iw, w)).collect();
        for y in 0..h {
            let (a, b, fy) = position(y, ih, h);
            let top = &pixels[a * stride..];
            let bottom = &pixels[b * stride..];
            for &(x0, x1, fx) in &columns {
                for c in 0..3 {
                    let sample = |row: &[u8]| {
                        u32::from(row[x0 * 3 + c]) * (256 - fx) + u32::from(row[x1 * 3 + c]) * fx
                    };
                    data.push(
                        ((sample(top) * (256 - fy) + sample(bottom) * fy + 32768) >> 16) as u8,
                    );
                }
            }
        }
    }
    RgbImage::from_raw(w, h, data).unwrap()
}

pub fn encoder(
    settings: &Settings,
    (width, height): Size,
    bitrate_kbps: u32,
) -> Result<Encoder, &'static str> {
    let mut cfg = Config::new(width, height);
    cfg.profile = Profile::ConstrainedBaseline;
    cfg.annexb = false;
    cfg.gop_length = settings.fps;
    cfg.b_frames = 0;
    cfg.num_refs = 1;
    cfg.preset = Preset::FastScreen;
    cfg.fps_num = settings.fps;
    cfg.fixed_frame_rate = false;
    cfg.rate_control = RateControl::Abr { bitrate_kbps };
    Encoder::new(cfg).map_err(|_| "encoder_config")
}

pub fn config_record(encoder: &Encoder) -> Result<AvccConfig, &'static str> {
    encoder
        .config_record()
        .and_then(|d| AvccConfig::parse(&d))
        .map_err(|_| "encoder_config")
}

pub fn encode(
    encoder: &mut Encoder,
    image: &RgbImage,
    pts: i64,
) -> Result<h264r::Packet, &'static str> {
    let (width, height) = image.dimensions();
    let stride = width as usize;
    let size = stride * height as usize;
    let mut y = Vec::with_capacity(size);
    let mut u = Vec::with_capacity(size / 4);
    let mut v = Vec::with_capacity(size / 4);
    // BT.709 limited-range YCbCr, box-filtered chroma for each 2x2 block.
    for rgb in image.as_raw().chunks_exact(3) {
        y.push(
            (16 + ((47 * rgb[0] as i32 + 157 * rgb[1] as i32 + 16 * rgb[2] as i32 + 128) >> 8))
                as u8,
        );
    }
    for block in image.as_raw().chunks_exact(stride * 6) {
        let (a, b) = block.split_at(stride * 3);
        for (top, bot) in a.chunks_exact(6).zip(b.chunks_exact(6)) {
            let sum =
                |c: usize| top[c] as i32 + top[c + 3] as i32 + bot[c] as i32 + bot[c + 3] as i32;
            let (r, g, b) = (sum(0), sum(1), sum(2));
            u.push((128 + ((-26 * r - 86 * g + 112 * b + 512) >> 10)) as u8);
            v.push((128 + ((112 * r - 102 * g - 10 * b + 512) >> 10)) as u8);
        }
    }
    let view = FrameView::I420 {
        width,
        height,
        y: &y,
        y_stride: stride,
        u: &u,
        u_stride: stride / 2,
        v: &v,
        v_stride: stride / 2,
    };
    encoder.send(view, pts).map_err(|_| "encode_failed")?;
    encoder.receive().ok_or("encode_failed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserve_aspect_and_do_not_upscale() {
        assert_eq!(output((1080, 1920), 640), Ok((360, 640)));
        assert_eq!(output((480, 320), 640), Ok((480, 320)));
        assert_eq!(output((1920, 1080), 640), Ok((640, 360)));
        assert_eq!(output((639, 479), 640), Ok((638, 478)));
        assert!(output((2, 1), 640).is_err());
        assert_eq!(output((4096, 2160), 4096), Ok((4096, 2160)));
        assert!(output((4096, 2162), 4096).is_err());
        assert!(output((16_386, 32), 16_386).is_err());
        assert_eq!(output((640, 480), u32::MAX), Ok((640, 480)));
    }
}
