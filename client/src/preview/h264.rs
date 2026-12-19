use super::{Input, InputResult};
use image::{ExtendedColorType, codecs::jpeg::JpegEncoder};
use rust_h264::{
    decoder::{ChromaFormat, Decoder, Frame},
    nal::{NalUnit, NalUnitType, parse_avcc, parse_sps_info},
};

pub const MAX_UNIT: usize = 32 << 20;

// gate-stream publishes constrained baseline, one reference picture,
// no B frames. Wait for a keyframe when joining a publication mid-GOP.
pub struct Video {
    decoder: Decoder,
    started: bool,
}

impl Video {
    pub fn new(_file: bool) -> Self {
        Self {
            decoder: Decoder::new(),
            started: false,
        }
    }

    fn decode(&mut self, nal: &NalUnit<'_>) -> InputResult {
        if nal.nal_unit_type == NalUnitType::Sps {
            let sps = parse_sps_info(nal).map_err(|_| "h264_sps")?;
            if sps.profile != 66
                || sps.reference_frames > 1
                || sps.width == 0
                || sps.height == 0
                || sps.width.max(sps.height) > 16_384
                || sps.width.saturating_mul(sps.height) > 4096 * 2160
                || sps.coded_width != sps.width.next_multiple_of(16)
                || sps.coded_height != sps.height.next_multiple_of(16)
            {
                return Err("h264_limits");
            }
        }
        if self
            .decoder
            .decode_nal(nal)
            .map_err(|_| "h264_decode")?
            .is_some()
        {
            return Err("h264_multiple_pictures");
        }
        Ok(())
    }

    pub fn parameter(&mut self, bytes: &[u8]) -> InputResult {
        if !matches!(bytes.first().map(|b| b & 31), Some(7 | 8)) {
            return Err("h264_parameter");
        }
        let mut avcc = (bytes.len() as u32).to_be_bytes().to_vec();
        avcc.extend_from_slice(bytes);
        self.decode(parse_avcc(&avcc, 4).first().ok_or("h264_parameter")?)
    }

    pub fn picture(
        &mut self,
        input: &mut Input,
        bytes: &[u8],
        prefix: usize,
        _: i64,
    ) -> InputResult {
        let mut picture = false;
        for nal in parse_avcc(bytes, prefix) {
            match nal.nal_unit_type {
                NalUnitType::SliceIdr => {
                    self.started = true;
                    picture = true;
                }
                NalUnitType::Slice if !self.started => continue,
                NalUnitType::Slice => picture = true,
                _ => {}
            }
            self.decode(&nal)?;
        }
        if picture {
            let frame = self.decoder.flush().ok_or("h264_missing_picture")?;
            input.deliver(jpeg(frame)?)?;
        }
        Ok(())
    }

    pub fn drain(&mut self, _input: &mut Input, _depth: usize) -> InputResult {
        // Every picture is flushed at its RTP marker.
        Ok(())
    }
}

fn jpeg(frame: Frame) -> InputResult<Vec<u8>> {
    if frame.chroma_format != ChromaFormat::Yuv420
        || frame.bit_depth != 8
        || !frame.width.is_multiple_of(2)
        || !frame.height.is_multiple_of(2)
    {
        return Err("h264_layout");
    }
    // Inverse of gate-stream's BT.709 limited-range RGB -> I420 matrix.
    let stride = frame.width as usize;
    let mut rgb = Vec::with_capacity(frame.y.len() * 3);
    for (row, line) in frame.y.chunks_exact(stride).enumerate() {
        for (col, &y) in line.iter().enumerate() {
            let i = row / 2 * (stride / 2) + col / 2;
            let u = frame.u[i] as i32 - 128;
            let v = frame.v[i] as i32 - 128;
            let luma = 298 * (y as i32 - 16) + 128;
            let channel = |c: i32| ((luma + c) >> 8).clamp(0, 255) as u8;
            rgb.extend([
                channel(459 * v),
                channel(-55 * u - 136 * v),
                channel(541 * u),
            ]);
        }
    }
    let mut bytes = Vec::new();
    JpegEncoder::new_with_quality(&mut bytes, 85)
        .encode(&rgb, frame.width, frame.height, ExtendedColorType::Rgb8)
        .map_err(|_| "jpeg_encode")?;
    Ok(bytes)
}
