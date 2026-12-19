use super::invalid;
use memmap2::Mmap;
use rustix::fs::{self, MemfdFlags, SealFlags};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{self, Write},
    os::fd::AsRawFd,
};

/// Maximum size of a frame's serialized result list and its final JSON record.
pub const MAX_RESULTS_BYTES: usize = 3 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Role {
    Original,
    Inference,
    Results,
}

/// The five layout fields to put on the packet or in an enqueue sub-object.
pub fn image(width: u32, height: u32, stride: usize) -> Value {
    json!({"pixel_format":"RGB8", "width":width, "height":height,
           "stride_bytes":stride, "size_bytes":stride.saturating_mul(height as usize)})
}

fn dimension(msg: &Value, name: &str) -> io::Result<usize> {
    msg[name]
        .as_u64()
        .filter(|n| (1..=u32::MAX as u64).contains(n))
        .map(|n| n as usize)
        .ok_or_else(|| invalid("invalid dimensions"))
}

fn image_layout(msg: &Value, role: Role) -> io::Result<(usize, usize, usize, usize)> {
    let desc = match (&msg["type"], role) {
        (v, Role::Original) if v == "enqueue" => &msg["original"],
        (v, Role::Inference) if v == "enqueue" => &msg["inference"],
        _ => msg,
    };
    let w = dimension(desc, "width")?;
    let h = dimension(desc, "height")?;
    let stride = dimension(desc, "stride_bytes")?;
    let size = dimension(desc, "size_bytes")?;
    if desc["pixel_format"] != "RGB8"
        || w.checked_mul(3).is_none_or(|row| row > stride)
        || stride.checked_mul(h) != Some(size)
        || (role == Role::Inference && w.max(h) > 960)
    {
        return Err(invalid("invalid RGB8 layout"));
    }
    Ok((w, h, stride, size))
}

pub(crate) fn layout(msg: &Value, role: Role) -> io::Result<(String, usize)> {
    // Bind identity, role and layout to the immutable FD, even for same-size pairs.
    let source = msg["source_id"]
        .as_str()
        .ok_or_else(|| invalid("source_id"))?;
    let session = msg["session_id"]
        .as_str()
        .filter(|id| super::valid_session_id(id))
        .ok_or_else(|| invalid("session_id"))?;
    let frame = msg["frame_id"]
        .as_u64()
        .ok_or_else(|| invalid("frame_id"))?;
    let (source_len, session_len) = (source.len(), session.len());
    let (tag, size) = match role {
        Role::Results => {
            let size = msg["results_bytes"]
                .as_u64()
                .filter(|n| (1..=MAX_RESULTS_BYTES as u64).contains(n))
                .ok_or_else(|| invalid("invalid results_bytes"))? as usize;
            let request = msg["request_id"]
                .as_str()
                .filter(|id| msg["type"] == "store" && !id.trim().is_empty())
                .ok_or_else(|| invalid("missing store request_id"))?;
            let tag = format!(
                "vg:{role:?}:{source_len}:{source}:{session_len}:{session}:{frame}:{size}:{request}"
            );
            (tag, size)
        }
        Role::Original | Role::Inference => {
            let (w, h, stride, size) = image_layout(msg, role)?;
            let tag = format!(
                "vg:{role:?}:{source_len}:{source}:{session_len}:{session}:{frame}:{w}:{h}:{stride}"
            );
            (tag, size)
        }
    };
    if tag.len() > 249 || tag.contains(['/', '\0']) {
        return Err(invalid("invalid buffer identifier"));
    }
    Ok((tag, size))
}

const SEALS: SealFlags = SealFlags::WRITE
    .union(SealFlags::GROW)
    .union(SealFlags::SHRINK)
    .union(SealFlags::SEAL);

#[derive(Debug)]
pub struct Buffer {
    pub(crate) file: File,
    pub(crate) tag: String,
    map: Mmap,
}

impl Buffer {
    pub fn new(msg: &Value, role: Role, bytes: &[u8]) -> io::Result<Self> {
        let (tag, size) = layout(msg, role)?;
        if size != bytes.len() {
            return Err(invalid("buffer length"));
        }
        let mut file = File::from(fs::memfd_create(
            tag.as_str(),
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )?);
        file.write_all(bytes)?;
        fs::fcntl_add_seals(&file, SEALS)?;
        Self::open(file, tag, size)
    }

    pub(crate) fn open(file: File, tag: String, size: usize) -> io::Result<Self> {
        if !fs::fcntl_get_seals(&file)?.contains(SEALS) || file.metadata()?.len() != size as u64 {
            return Err(invalid("unsealed or incorrectly sized memfd"));
        }
        let name = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
        if name.as_os_str() != std::ffi::OsStr::new(&format!("/memfd:{tag} (deleted)")) {
            return Err(invalid("buffer identity mismatch"));
        }
        // SAFETY: write and resize seals precede the length check and mapping.
        let map = unsafe { memmap2::MmapOptions::new().map_copy_read_only(&file)? };
        Ok(Self { file, tag, map })
    }

    pub fn bytes(&self) -> &[u8] {
        &self.map
    }
}
