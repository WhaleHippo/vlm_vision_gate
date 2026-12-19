use gate_ipc::{Packet, Socket, image, matches_response, monotonic_ns};
use image::{ExtendedColorType, RgbImage, codecs::webp::WebPEncoder, imageops};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{io, time::Duration};

#[derive(Serialize, Deserialize)]
pub struct ImageInfo {
    pub width: u32,
    pub height: u32,
    pub face_status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub face_error: Option<String>,
}

pub struct Photo {
    pub info: ImageInfo,
    pub webp: Vec<u8>,
}

fn detection_error(e: io::Error) -> &'static str {
    match e.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => "detection_timeout",
        io::ErrorKind::InvalidData => "invalid_detection",
        _ => "detector_unavailable",
    }
}

fn detect(
    packet: &Packet,
    path: &str,
    mut request: serde_json::Value,
) -> Result<Vec<[u32; 4]>, &'static str> {
    let msg = &packet.msg;
    for key in ["source_id", "session_id", "frame_id", "pts_ns"] {
        request[key] = msg[key].clone();
    }
    let start = monotonic_ns();
    let deadline = start + 1_000_000_000;
    request["type"] = json!("detect");
    request["purpose"] = json!("storage");
    request["detection_id"] = json!(format!("photo-{start}"));
    request["deadline_ns"] = json!(deadline);

    let socket = Socket::connect(path).map_err(detection_error)?;
    socket
        .set_write_timeout(Some(Duration::from_secs(1)))
        .map_err(detection_error)?;
    socket
        .send(&request, &[&packet.buffers[0]])
        .map_err(detection_error)?;
    let remaining = deadline
        .checked_sub(monotonic_ns())
        .filter(|n| *n != 0)
        .ok_or("detection_timeout")?;
    socket
        .set_read_timeout(Some(Duration::from_nanos(remaining)))
        .map_err(detection_error)?;
    let mut reply = socket.recv().map_err(detection_error)?.msg;
    if monotonic_ns() >= deadline {
        return Err("detection_timeout");
    }
    if !matches_response(&request, &reply) {
        return Err("mismatched_detection");
    }
    if reply["ok"] != true {
        return Err(match reply["error"].as_str() {
            Some("timeout" | "deadline_exceeded" | "detection_timeout") => "detection_timeout",
            _ => "detection_failed",
        });
    }
    serde_json::from_value(reply["faces"].take()).map_err(|_| "invalid_coordinates")
}

// Work exclusively on a packed copy. A failed later box invalidates all earlier changes.
fn blur(image: &mut RgbImage, faces: Vec<[u32; 4]>) -> Result<(), &'static str> {
    for [x, y, w, h] in faces {
        if w == 0
            || h == 0
            || x.checked_add(w).is_none_or(|right| right > image.width())
            || y.checked_add(h)
                .is_none_or(|bottom| bottom > image.height())
        {
            return Err("invalid_coordinates");
        }
        if w == 1 && h == 1 {
            return Err("blur_failed");
        }
        let face = imageops::crop_imm(image, x, y, w, h).to_image();
        let blurred = imageops::fast_blur(&face, (w.min(h) as f32 / 5.0).max(1.0));
        imageops::replace(image, &blurred, x.into(), y.into());
    }
    Ok(())
}

pub fn encode(packet: &Packet, path: &str) -> Result<Photo, &'static str> {
    // gate-ipc has already validated RGB8, both dimensions, row size and mapping length.
    let dimension = |field: &str| packet.msg[field].as_u64().unwrap() as u32;
    let (width, height) = (dimension("width"), dimension("height"));
    let stride = dimension("stride_bytes") as usize;
    let row_len = width as usize * 3;
    let original = packet.buffers[0].bytes();
    let unpack = |image: &mut RgbImage| {
        for (row, padded) in image
            .as_mut()
            .chunks_exact_mut(row_len)
            .zip(original.chunks_exact(stride))
        {
            row.copy_from_slice(&padded[..row_len]);
        }
    };
    let mut pixels = RgbImage::new(width, height);
    unpack(&mut pixels);
    let result = detect(packet, path, image(width, height, stride)).and_then(|faces| {
        if faces.is_empty() {
            return Ok("no_face");
        }
        blur(&mut pixels, faces)?;
        Ok("blurred")
    });
    let (face_status, face_error) = match result {
        Ok(status) => (status, None),
        Err(reason) => {
            unpack(&mut pixels);
            eprintln!(
                "gate-storage request_id={} face_error={reason}",
                packet.msg["request_id"]
            );
            ("fallback", Some(reason.into()))
        }
    };
    let mut webp = Vec::new();
    WebPEncoder::new_lossless(&mut webp)
        .encode(&pixels, width, height, ExtendedColorType::Rgb8)
        .map_err(|_| "webp_encode_failed")?;
    Ok(Photo {
        info: ImageInfo {
            width,
            height,
            face_status: face_status.into(),
            face_error,
        },
        webp,
    })
}
