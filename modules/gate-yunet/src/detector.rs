//! OpenCV Zoo YuNet (2023mar). Only the three detection heads are needed.
use gate_ipc::{Packet, monotonic_ns};
use rten::{Model, NodeId, RunOptions, ThreadPool, Value};
use rten_tensor::NdTensor;
use std::{path::Path, sync::Arc};

const SIDE: usize = 640;
const STRIDES: [usize; 3] = [8, 16, 32];
const SCORE_THRESHOLD: f32 = 0.8;
const NMS_THRESHOLD: f64 = 0.3;

pub type Face = [u32; 4];
pub type Detection = Result<Vec<Face>, &'static str>;

pub struct Detector {
    model: Model,
    input: NodeId,
    outputs: Vec<NodeId>,
    options: RunOptions,
}

impl Detector {
    pub fn load(path: &Path) -> Result<Self, &'static str> {
        let model = Model::load_file(path).map_err(|_| "model_unavailable")?;
        let input = model.node_id("input").map_err(|_| "invalid_model")?;
        let mut outputs = Vec::new();
        for stride in STRIDES {
            for name in ["cls", "obj", "bbox"] {
                outputs.push(
                    model
                        .node_id(&format!("{name}_{stride}"))
                        .map_err(|_| "invalid_model")?,
                );
            }
        }
        // Each purpose gets its own CPU pool. Neither waits in RTen's global pool.
        let pool = Arc::new(ThreadPool::with_num_threads(2));
        let options = RunOptions::default().with_thread_pool(Some(pool));
        Ok(Self {
            model,
            input,
            outputs,
            options,
        })
    }

    pub fn detect(&self, packet: Arc<Packet>, deadline: u64) -> Detection {
        // Socket::recv validated the entire RGB8 layout, FD identity and seals.
        let layout = Layout::new(
            packet.msg["width"].as_u64().unwrap() as usize,
            packet.msg["height"].as_u64().unwrap() as usize,
        );
        let stride = packet.msg["stride_bytes"].as_u64().unwrap() as usize;
        let input = layout.prepare(packet.buffers[0].bytes(), stride);
        drop(packet);
        if monotonic_ns() >= deadline {
            return Err("deadline_exceeded");
        }
        let outputs = self
            .model
            .run(
                vec![(self.input, input.into())],
                &self.outputs,
                Some(self.options.clone()),
            )
            .map_err(|_| "inference_failed")?;
        decode(outputs, &layout)
    }
}

/// Letterbox the image in the fixed ONNX input. Use the actual rounded
/// dimensions for the inverse transform, including for odd-sized frames.
struct Layout {
    width: usize,
    height: usize,
    scaled_w: usize,
    scaled_h: usize,
    left: usize,
    top: usize,
}

impl Layout {
    fn new(width: usize, height: usize) -> Self {
        let longest = width.max(height);
        let scale = |n: usize| ((n * SIDE + longest / 2) / longest).max(1);
        let scaled_w = scale(width);
        let scaled_h = scale(height);
        Self {
            width,
            height,
            scaled_w,
            scaled_h,
            left: (SIDE - scaled_w) / 2,
            top: (SIDE - scaled_h) / 2,
        }
    }

    fn prepare(&self, rgb: &[u8], stride: usize) -> NdTensor<f32, 4> {
        // Sample RGB8 directly with bilinear interpolation, skipping row
        // padding. YuNet expects unnormalized BGR planes.
        fn sample(i: usize, from: usize, to: usize) -> (usize, usize, f32) {
            let x = ((i as f64 + 0.5) * from as f64 / to as f64 - 0.5).max(0.);
            let a = x as usize;
            (a, (a + 1).min(from - 1), x.fract() as f32)
        }
        let xs: Vec<_> = (0..self.scaled_w)
            .map(|x| sample(x, self.width, self.scaled_w))
            .collect();
        let mut planes = vec![0.; 3 * SIDE * SIDE];
        for y in 0..self.scaled_h {
            let (y0, y1, dy) = sample(y, self.height, self.scaled_h);
            for (x, &(x0, x1, dx)) in xs.iter().enumerate() {
                let index = (self.top + y) * SIDE + self.left + x;
                for c in 0..3 {
                    let row = |j: usize| {
                        let a = rgb[stride * j + 3 * x0 + c] as f32;
                        let b = rgb[stride * j + 3 * x1 + c] as f32;
                        a + (b - a) * dx
                    };
                    let a = row(y0);
                    planes[(2 - c) * SIDE * SIDE + index] = a + (row(y1) - a) * dy;
                }
            }
        }
        NdTensor::from_data([1, 3, SIDE, SIDE], planes)
    }

    fn face(&self, cx: f32, cy: f32, w: f32, h: f32) -> Result<Face, &'static str> {
        if ![cx, cy, w, h].iter().all(|v| v.is_finite()) || w <= 0. || h <= 0. {
            return Err("invalid_coordinates");
        }
        let bounds = |c: f32, size: f32, offset, scaled, extent: usize| {
            let inverse = |v: f64| {
                ((v - offset as f64) * extent as f64 / scaled as f64).clamp(0., extent as f64)
            };
            let lo = inverse(c as f64 - size as f64 * 0.5);
            let hi = inverse(c as f64 + size as f64 * 0.5);
            let start = lo.floor() as u32;
            if hi <= lo {
                return Err("invalid_coordinates");
            }
            Ok((start, hi.ceil() as u32 - start))
        };
        let (x, width) = bounds(cx, w, self.left, self.scaled_w, self.width)?;
        let (y, height) = bounds(cy, h, self.top, self.scaled_h, self.height)?;
        Ok([x, y, width, height])
    }
}

fn head(
    outputs: &mut impl Iterator<Item = Value>,
    count: usize,
    channels: usize,
) -> Result<Vec<f32>, &'static str> {
    let (shape, values) = outputs
        .next()
        .ok_or("invalid_output")?
        .into_shape_vec::<f32, 3>()
        .map_err(|_| "invalid_output")?;
    if shape != [1, count, channels] || !values.iter().all(|v| v.is_finite()) {
        return Err("invalid_output");
    }
    Ok(values)
}

fn decode(outputs: Vec<Value>, layout: &Layout) -> Detection {
    let mut outputs = outputs.into_iter();
    let mut candidates = Vec::new();
    for stride in STRIDES {
        let cols = SIDE / stride;
        let count = cols * cols;
        let cls = head(&mut outputs, count, 1)?;
        let obj = head(&mut outputs, count, 1)?;
        let boxes = head(&mut outputs, count, 4)?;
        let step = stride as f32;
        for (i, b) in boxes.chunks_exact(4).enumerate() {
            if !(0.0..=1.0).contains(&cls[i]) || !(0.0..=1.0).contains(&obj[i]) {
                return Err("invalid_output");
            }
            let score = (cls[i] * obj[i]).sqrt();
            if score >= SCORE_THRESHOLD {
                let cx = ((i % cols) as f32 + b[0]) * step;
                let cy = ((i / cols) as f32 + b[1]) * step;
                let face = layout.face(cx, cy, b[2].exp() * step, b[3].exp() * step)?;
                candidates.push((score, face));
            }
        }
    }
    candidates.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
    let mut faces = Vec::new();
    for (_, face) in candidates {
        if faces.iter().all(|&other| iou(face, other) <= NMS_THRESHOLD) {
            // Four u32 coordinates need at most 46 bytes of the 64 KiB
            // packet per face. Reject oversized outputs, never truncate.
            if faces.len() == 1024 {
                return Err("too_many_faces");
            }
            faces.push(face);
        }
    }
    Ok(faces)
}

fn iou([x, y, w, h]: Face, [a, b, c, d]: Face) -> f64 {
    let width = (x + w).min(a + c).saturating_sub(x.max(a));
    let height = (y + h).min(b + d).saturating_sub(y.max(b));
    let overlap = width as f64 * height as f64;
    overlap / (w as f64 * h as f64 + c as f64 * d as f64 - overlap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preprocess_uses_rgb_stride_and_pads_bgr_planes() {
        let layout = Layout::new(1, 2);
        let input = layout.prepare(&[4, 5, 6, 255, 9, 10, 11, 255], 4);
        assert_eq!(input[[0, 0, 0, 159]], 0.);
        assert_eq!(input[[0, 0, 0, 160]], 6.);
        assert_eq!(input[[0, 2, 0, 160]], 4.);
        assert_eq!(input[[0, 1, 639, 479]], 10.);
        assert_eq!(input[[0, 1, 639, 480]], 0.);
    }

    #[test]
    fn boxes_are_clipped_and_degenerate_or_nonfinite_results_fail() {
        let layout = Layout::new(1280, 720);
        assert_eq!(layout.face(0., 140., 50., 60.), Ok([0, 0, 50, 60]));
        assert_eq!(layout.face(640., 500., 50., 60.), Ok([1230, 660, 50, 60]));
        assert_eq!(layout.face(320., 80., 20., 25.), Err("invalid_coordinates"));
        assert!(layout.face(320., 320., 0., 20.).is_err());
        assert!(layout.face(320., 320., f32::INFINITY, 20.).is_err());
        assert!(layout.face(320., f32::NAN, 10., 20.).is_err());
    }

    fn outputs(score: f32) -> Vec<Value> {
        let mut out = Vec::new();
        for step in STRIDES {
            let cols = SIDE / step;
            let n = cols * cols;
            let mut cls = vec![0.; n];
            let mut bbox = vec![0.; n * 4];
            // Three overlapping predictions of one face, one disjoint face.
            for x in [128, 512] {
                let index = (cols * 320 + x) / step;
                cls[index] = score;
                bbox[index * 4 + 2..index * 4 + 4].fill((64.0 / step as f32).ln());
            }
            out.push(Value::from_shape([1, n, 1], cls).unwrap());
            out.push(Value::from_shape([1, n, 1], vec![1f32; n]).unwrap());
            out.push(Value::from_shape([1, n, 4], bbox).unwrap());
        }
        out
    }

    #[test]
    fn different_strides_merge_duplicates_and_keep_distinct_faces() {
        let layout = Layout::new(640, 640);
        let mut faces = decode(outputs(1.), &layout).unwrap();
        faces.sort_unstable();
        assert_eq!(faces, [[96, 288, 64, 64], [480, 288, 64, 64]]);
        assert_eq!(decode(outputs(0.), &layout), Ok(vec![]));
        assert_eq!(decode(outputs(f32::NAN), &layout), Err("invalid_output"));
        assert_eq!(decode(Vec::new(), &layout), Err("invalid_output"));
    }
}
