//! Single-plane Linux V4L2 capture for 64-bit hosts and Jetson.
//! rscam enumerates modes but does not expose bytesperline or its file
//! descriptor. Keep negotiation, buffer setup and reads on the same handle.
use super::{Config, Input, InputResult, MAX_BYTES, unpack};
use std::{
    fs::File,
    io,
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    time::{Duration, Instant},
};

const CAPTURE: u32 = 1; // V4L2_BUF_TYPE_VIDEO_CAPTURE
const MMAP: u32 = 1; // V4L2_MEMORY_MMAP
const ERROR: u32 = 0x0040; // V4L2_BUF_FLAG_ERROR
const VIDEO: u32 = b'V' as u32;

// Linux UAPI layouts. Use only the single-plane members of each union.
#[repr(C, align(8))]
struct Format {
    kind: u32,
    alignment: u32,
    width: u32,
    height: u32,
    fourcc: u32,
    field: u32,
    stride: u32,
    size: u32,
    remaining: [u32; 44],
}

#[repr(C)]
#[derive(Default)]
struct Buffer {
    index: u32,
    kind: u32,
    used: u32,
    flags: u32,
    field: u32,
    alignment: u32,
    sec: i64,
    usec: i64,
    timecode: [u32; 4],
    sequence: u32,
    memory: u32,
    offset: u32,
    rest_of_union: u32,
    length: u32,
    reserved: [u32; 3],
}

const _: () = {
    assert!(size_of::<usize>() == 8);
    assert!(size_of::<Format>() == 208);
    assert!(size_of::<Buffer>() == 88);
};

impl Buffer {
    fn new(index: u32) -> Self {
        Self {
            index,
            kind: CAPTURE,
            memory: MMAP,
            ..Self::default()
        }
    }

    fn pts(&self) -> Option<i64> {
        if self.sec < 0 || !(0..1_000_000).contains(&self.usec) {
            return None;
        }
        self.sec
            .checked_mul(1_000_000_000)?
            .checked_add(self.usec * 1000)
            .filter(|t| *t != 0)
    }
}

// All callers pass V4L2 UAPI integer fields, with no userspace pointers.
// Derive the ioctl size directly from the supplied argument.
fn exchange<T>(file: &File, nr: u32, arg: &mut T) -> InputResult {
    let request = match nr {
        18 | 19 => libc::_IOW::<T>(VIDEO, nr),
        _ => libc::_IOWR::<T>(VIDEO, nr),
    };
    loop {
        // SAFETY: arg stays exclusively borrowed for this synchronous call.
        if unsafe { libc::ioctl(file.as_raw_fd(), request, std::ptr::from_mut(arg)) } >= 0 {
            return Ok(());
        }
        match io::Error::last_os_error().kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return Err("camera_wait"),
            _ => return Err("camera_ioctl"),
        }
    }
}

struct Mapping {
    ptr: *mut libc::c_void,
    length: usize,
}

impl Mapping {
    fn new(file: &File, buf: &Buffer, required: u32) -> InputResult<Self> {
        let length = buf.length as usize;
        if buf.length < required || length > MAX_BYTES {
            return Err("camera_buffer");
        }
        // SAFETY: QUERYBUF returned this buffer's offset and length on file.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                buf.offset.into(),
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err("camera_mmap");
        }
        let region = Self { ptr, length };
        if ptr.is_null() {
            return Err("camera_mmap");
        }
        Ok(region)
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: this object owns exactly this successful mapping.
        unsafe {
            libc::munmap(self.ptr, self.length);
        }
    }
}

pub(super) struct Capture {
    file: File,
    format: Format,
    buffers: Vec<Mapping>,
}

impl Capture {
    pub(super) fn start(path: &str, mode: &Config<'_>) -> InputResult<Self> {
        let file = File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .map_err(|_| "camera_open")?;
        let fourcc = u32::from_le_bytes(mode.format.try_into().map_err(|_| "camera_format")?);
        let mut format = Format {
            kind: CAPTURE,
            alignment: 0,
            width: mode.resolution.0,
            height: mode.resolution.1,
            fourcc,
            field: mode.field,
            stride: 0,
            size: 0,
            remaining: [0; 44],
        };
        exchange(&file, 5, &mut format)?; // S_FMT
        let mut params = [0u32; 51]; // streamparm
        params[0] = CAPTURE;
        params[3] = mode.interval.0;
        params[4] = mode.interval.1;
        exchange(&file, 22, &mut params)?; // S_PARM
        exchange(&file, 4, &mut format)?; // G_FMT after final negotiation
        if mode.resolution != (format.width, format.height)
            || format.fourcc != fourcc
            || format.field != mode.field
            || format.size == 0
            || format.size as usize > MAX_BYTES
            || (mode.format != b"MJPG"
                && (format.stride == 0
                    || format
                        .stride
                        .checked_mul(format.height)
                        .is_none_or(|n| n > format.size)))
        {
            return Err("camera_format");
        }
        let mut request = [mode.nbuffers, CAPTURE, MMAP, 0, 0];
        exchange(&file, 8, &mut request)?; // REQBUFS
        if !(1..=4).contains(&request[0]) {
            return Err("camera_buffers");
        }
        let mut buffers = Vec::new();
        for i in 0..request[0] {
            let mut buf = Buffer::new(i);
            exchange(&file, 9, &mut buf)?; // QUERYBUF
            buffers.push(Mapping::new(&file, &buf, format.size)?);
            exchange(&file, 15, &mut Buffer::new(i))?; // QBUF
        }
        let mut kind = CAPTURE;
        exchange(&file, 18, &mut kind)?; // STREAMON
        Ok(Self {
            file,
            format,
            buffers,
        })
    }

    pub(super) fn run(&self, input: &mut Input) -> InputResult {
        let mut ready = libc::pollfd {
            fd: self.file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let mut last = Instant::now();
        loop {
            input.routes.running()?;
            if last.elapsed() > Duration::from_secs(5) {
                return Err("camera_timeout");
            }
            // SAFETY: one live pollfd for this call. Wake often for shutdown.
            match unsafe { libc::poll(&mut ready, 1, 100) } {
                0 => continue,
                -1 if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => continue,
                1 if ready.revents & libc::POLLIN != 0 => {}
                _ => return Err("camera_poll"),
            }
            let mut buf = Buffer::new(0);
            match exchange(&self.file, 17, &mut buf) {
                // DQBUF
                Err("camera_wait") => continue,
                other => other?,
            }
            let region = self.buffers.get(buf.index as usize).ok_or("camera_index")?;
            let used = buf.used as usize;
            if buf.flags & ERROR != 0 || used == 0 || used > region.length {
                return Err("camera_frame");
            }
            // SAFETY: the dequeued buffer belongs to us until QBUF. The
            // checked byte range is mapped, and unpack creates owned pixels.
            let frame = unsafe { std::slice::from_raw_parts(region.ptr.cast(), used) };
            let fmt = &self.format;
            let (layout, rgb) = unpack(
                (fmt.width, fmt.height),
                fmt.fourcc.to_le_bytes(),
                fmt.stride as usize,
                frame,
            )?;
            exchange(&self.file, 15, &mut Buffer::new(buf.index))?;
            input.deliver(layout, &rgb, buf.pts())?;
            last = Instant::now();
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let mut kind = CAPTURE;
        let _ = exchange(&self.file, 19, &mut kind); // STREAMOFF
    }
}
