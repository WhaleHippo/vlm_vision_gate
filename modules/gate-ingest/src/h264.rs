use crate::{Input, InputResult, Layout, route::MAX_BYTES};
use rust_h264::{
    decoder::{ChromaFormat, Decoder, Frame},
    nal::{NalUnit, NalUnitType, SpsInfo, parse_avcc, parse_sps_info},
};
use std::{
    fs::File,
    time::{Duration, Instant},
};

pub const MAX_UNIT: usize = 32 << 20;

// Fixed-point YCbCr to RGB conversion. Camera YUYV uses limited-range BT.601.
pub struct Matrix(i32, i32, i32, i32, i32, i32);

impl Matrix {
    pub const SD: Self = Self(16, 298, 409, 100, 208, 516);

    fn from_sps(info: &SpsInfo) -> Self {
        match (info.full_range, info.matrix) {
            (true, 1) => Self(0, 256, 403, 48, 120, 475),
            (true, _) => Self(0, 256, 359, 88, 183, 454),
            (false, 1) => Self(16, 298, 459, 55, 136, 541),
            (false, _) => Self::SD,
        }
    }

    pub fn rgb(&self, y: u8, u: u8, v: u8) -> [u8; 3] {
        let luminance = self.1 * (y as i32 - self.0) + 128;
        let u = u as i32 - 128;
        let v = v as i32 - 128;
        let channel = |x: i32| ((luminance + x) >> 8).clamp(0, 255) as u8;
        [
            channel(self.2 * v),
            channel(-self.3 * u - self.4 * v),
            channel(self.5 * u),
        ]
    }
}

fn output(input: &mut Input, frame: Frame, pts: i64, info: SpsInfo) -> InputResult {
    let (w, h) = (frame.width, frame.height);
    let cw = frame.chroma_width() as usize;
    let y_step = if frame.chroma_format == ChromaFormat::Yuv420 {
        2
    } else {
        1
    };
    if (w, h) != (info.width, info.height) || w % 2 != 0 || h % y_step != 0 || frame.bit_depth < 8 {
        return Err("h264_layout");
    }
    let stride = w as usize * 3;
    let mut rgb = Vec::with_capacity(stride * h as usize);
    let matrix = Matrix::from_sps(&info);
    let read = |plane: &[u8], i| (frame.sample(plane, i) >> (frame.bit_depth - 8)) as u8;
    for row in 0..h {
        for col in 0..cw {
            let c = (row / y_step) as usize * cw + col;
            let (u, v) = (read(&frame.u, c), read(&frame.v, c));
            let y = row as usize * w as usize + col * 2;
            rgb.extend(matrix.rgb(read(&frame.y, y), u, v));
            rgb.extend(matrix.rgb(read(&frame.y, y + 1), u, v));
        }
    }
    let layout = Layout {
        width: w,
        height: h,
        stride,
        format: [
            frame.bit_depth,
            y_step as u8,
            info.matrix,
            u8::from(info.full_range),
        ],
    };
    if let Some((base, start)) = input.playback {
        let time = Duration::from_nanos(pts.saturating_sub(base).max(0) as u64);
        input.routes.pause(time.saturating_sub(start.elapsed()))?;
    }
    input.deliver(layout, &rgb, Some(pts))
}

/// Both MP4 samples and RTP marker-terminated units delimit a complete picture.
/// Finalize it at that boundary so the last picture does not need a future packet.
pub struct Video {
    decoder: Decoder,
    info: Option<SpsInfo>,
    pending: Vec<(i64, Frame, SpsInfo)>,
    started: bool,
    file: bool,
}

impl Video {
    pub fn new(file: bool) -> Self {
        Self {
            decoder: Decoder::new(),
            info: None,
            pending: Vec::new(),
            started: false,
            file,
        }
    }

    fn decode(&mut self, nal: &NalUnit<'_>) -> InputResult {
        if nal.nal_unit_type == NalUnitType::Sps {
            let info = parse_sps_info(nal).map_err(|_| "h264_sps")?;
            let area = u64::from(info.coded_width) * u64::from(info.coded_height);
            if info.width == 0
                || info.height == 0
                || area > MAX_BYTES as u64 / 3
                || info.reference_frames > 16
                || info.max_reorder_frames.unwrap_or(0) > 16
            {
                return Err("h264_limits");
            }
            self.info = Some(info);
        }
        if self
            .decoder
            .decode_nal(nal)
            .map_err(|_| "h264_decode")?
            .is_some()
        {
            return Err("multiple_pictures");
        }
        Ok(())
    }

    pub fn parameter(&mut self, bytes: &[u8]) -> InputResult {
        if !matches!(bytes.first().map(|b| b & 31), Some(7 | 8)) {
            return Err("h264_parameter");
        }
        let mut packet = (bytes.len() as u32).to_be_bytes().to_vec();
        packet.extend_from_slice(bytes);
        let units = parse_avcc(&packet, 4);
        self.decode(units.first().ok_or("h264_parameter")?)
    }

    pub fn picture(
        &mut self,
        input: &mut Input,
        bytes: &[u8],
        prefix: usize,
        pts: i64,
    ) -> InputResult {
        if bytes.len() > MAX_UNIT {
            return Err("h264_unit_size");
        }
        let mut slice = false;
        let nals = parse_avcc(bytes, prefix);
        if nals.is_empty() {
            return Err("h264_sample");
        }
        for nal in nals {
            match nal.nal_unit_type {
                NalUnitType::SliceIdr => {
                    if !slice {
                        self.drain(input, 0)?;
                    }
                    self.started = true;
                    slice = true;
                }
                NalUnitType::Slice if !self.started && !self.file => continue,
                NalUnitType::Slice => slice = true,
                _ => {}
            }
            self.decode(&nal)?;
        }
        if slice {
            let info = self.info.ok_or("missing_sps")?;
            let frame = self.decoder.flush().ok_or("missing_picture")?;
            self.pending.push((pts, frame, info));
            // SPS may omit VUI reorder depth. Baseline excludes B slices.
            let fallback = if info.profile == 66 {
                0
            } else if self.file {
                16
            } else {
                2
            };
            let depth = info.max_reorder_frames.unwrap_or(fallback) as usize;
            self.drain(input, depth)?;
        }
        Ok(())
    }

    pub fn drain(&mut self, input: &mut Input, depth: usize) -> InputResult {
        while self.pending.len() > depth {
            let i = self
                .pending
                .iter()
                .enumerate()
                .min_by_key(|(_, p)| p.0)
                .unwrap()
                .0;
            let (pts, frame, info) = self.pending.remove(i);
            if self.file && input.playback.is_none() {
                input.playback = Some((pts, Instant::now()));
            }
            output(input, frame, pts, info)?;
        }
        Ok(())
    }
}

pub fn file(path: &str, input: &mut Input) -> InputResult {
    let file = File::open(path).map_err(|_| "open_file")?;
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Err("not_file");
    }
    let mut reader = mp4::read_mp4(file).map_err(|_| "mp4_header")?;
    let track = reader
        .tracks()
        .values()
        .filter(|track| track.trak.mdia.minf.stbl.stsd.avc1.is_some())
        .min_by_key(|t| t.track_id())
        .ok_or("missing_avc")?;
    let (id, count, scale) = (track.track_id(), track.sample_count(), track.timescale());
    let stbl = &track.trak.mdia.minf.stbl;
    let header = stbl.stsd.avc1.as_ref().ok_or("missing_avc")?;
    let avcc = &header.avcc;
    let prefix = (avcc.length_size_minus_one & 3) as usize + 1;
    if count == 0
        || scale == 0
        || prefix == 3
        || avcc.configuration_version != 1
        || stbl.stsz.sample_size as usize > MAX_UNIT
        || stbl
            .stsz
            .sample_sizes
            .iter()
            .any(|&n| n as usize > MAX_UNIT)
    {
        return Err("mp4_track");
    }
    let mut video = Video::new(true);
    for nal in avcc
        .sequence_parameter_sets
        .iter()
        .chain(&avcc.picture_parameter_sets)
    {
        video.parameter(&nal.bytes)?;
    }
    let info = video.info.ok_or("missing_sps")?;
    if info.width != header.width as u32 || info.height != header.height as u32 {
        return Err("mp4_dimensions");
    }
    for index in 1..=count {
        input.routes.running()?;
        let sample = reader
            .read_sample(id, index)
            .map_err(|_| "mp4_read")?
            .ok_or("missing_sample")?;
        let ticks = i128::from(sample.start_time) + i128::from(sample.rendering_offset);
        let pts =
            i64::try_from(ticks * 1_000_000_000 / i128::from(scale)).map_err(|_| "mp4_pts")?;
        video.picture(input, &sample.bytes, prefix, pts)?;
    }
    video.drain(input, 0)?;
    if input.layout.is_none() {
        return Err("no_frames");
    }
    Ok(())
}
