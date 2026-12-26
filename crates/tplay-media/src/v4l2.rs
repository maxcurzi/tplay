//! Minimal pure-Rust Linux V4L2 webcam capture via `libc::ioctl` + `mmap`.
//! Zero `bindgen` or `libv4l` C library dependencies.

use crate::convert::FrameConverter;
use crate::{ERROR_OPENING_VIDEO, MediaError, StopFn};
use image::DynamicImage;
use std::ffi::CString;
use std::ptr;
use std::time::{Duration, Instant};

/// How long a camera may take until its first picture.
const FIRST_PICTURE_WAIT: Duration = Duration::from_secs(10);
/// How long to wait for the next one before showing the last one again, so that a
/// camera that stalls doesn't hold up the controls.
const PICTURE_WAIT: Duration = Duration::from_millis(200);

const V4L2_BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
const V4L2_MEMORY_MMAP: u32 = 1;
const V4L2_PIX_FMT_MJPG: u32 = u32::from_le_bytes(*b"MJPG");
const V4L2_PIX_FMT_YUYV: u32 = u32::from_le_bytes(*b"YUYV");

const IOC_NRBITS: u32 = 8;
const IOC_TYPEBITS: u32 = 8;
const IOC_SIZEBITS: u32 = 14;
const IOC_NRSHIFT: u32 = 0;
const IOC_TYPESHIFT: u32 = IOC_NRSHIFT + IOC_NRBITS;
const IOC_SIZESHIFT: u32 = IOC_TYPESHIFT + IOC_TYPEBITS;
const IOC_DIRSHIFT: u32 = IOC_SIZESHIFT + IOC_SIZEBITS;
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

const fn ioc(dir: u32, ty: u8, nr: u8, size: usize) -> libc::Ioctl {
    ((dir << IOC_DIRSHIFT)
        | ((ty as u32) << IOC_TYPESHIFT)
        | ((nr as u32) << IOC_NRSHIFT)
        | ((size as u32) << IOC_SIZESHIFT)) as libc::Ioctl
}

const fn iow<T>(ty: u8, nr: u8) -> libc::Ioctl {
    ioc(IOC_WRITE, ty, nr, std::mem::size_of::<T>())
}

const fn iowr<T>(ty: u8, nr: u8) -> libc::Ioctl {
    ioc(IOC_READ | IOC_WRITE, ty, nr, std::mem::size_of::<T>())
}

#[repr(C)]
#[derive(Copy, Clone)]
struct V4l2PixFormat {
    width: u32,
    height: u32,
    pixelformat: u32,
    field: u32,
    bytesperline: u32,
    sizeimage: u32,
    colorspace: u32,
    priv_field: u32,
    flags: u32,
    encoding: u32,
    quantization: u32,
    xfer_func: u32,
}

#[repr(C)]
union V4l2FormatFmt {
    pix: V4l2PixFormat,
    /// Forces pointer alignment (8 bytes on 64-bit Linux) to match C `v4l2_window`.
    _align: *mut libc::c_void,
    raw_data: [u8; 200],
}

#[repr(C)]
struct V4l2Format {
    buf_type: u32,
    fmt: V4l2FormatFmt,
}

#[repr(C)]
struct V4l2RequestBuffers {
    count: u32,
    buf_type: u32,
    memory: u32,
    capabilities: u32,
    flags: u8,
    reserved: [u8; 3],
}

#[repr(C)]
#[derive(Copy, Clone)]
struct V4l2TimeVal {
    tv_sec: libc::c_long,
    tv_usec: libc::c_long,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct V4l2TimeCode {
    tc_type: u32,
    flags: u32,
    frames: u8,
    seconds: u8,
    minutes: u8,
    hours: u8,
    userbits: [u8; 4],
}

#[repr(C)]
union V4l2BufferM {
    offset: u32,
    userptr: libc::c_ulong,
    planes: *mut libc::c_void,
    fd: i32,
}

#[repr(C)]
struct V4l2Buffer {
    index: u32,
    buf_type: u32,
    bytesused: u32,
    flags: u32,
    field: u32,
    timestamp: V4l2TimeVal,
    timecode: V4l2TimeCode,
    sequence: u32,
    memory: u32,
    m: V4l2BufferM,
    length: u32,
    reserved2: u32,
    request_fd: i32,
}

const VIDIOC_S_FMT: libc::Ioctl = iowr::<V4l2Format>(b'V', 5);
const VIDIOC_REQBUFS: libc::Ioctl = iowr::<V4l2RequestBuffers>(b'V', 8);
const VIDIOC_QUERYBUF: libc::Ioctl = iowr::<V4l2Buffer>(b'V', 9);
const VIDIOC_QBUF: libc::Ioctl = iowr::<V4l2Buffer>(b'V', 15);
const VIDIOC_DQBUF: libc::Ioctl = iowr::<V4l2Buffer>(b'V', 17);
const VIDIOC_STREAMON: libc::Ioctl = iow::<i32>(b'V', 18);
const VIDIOC_STREAMOFF: libc::Ioctl = iow::<i32>(b'V', 19);

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
const _: () = {
    assert!(std::mem::size_of::<V4l2PixFormat>() == 48);
    assert!(std::mem::size_of::<V4l2Format>() == 208);
    assert!(std::mem::offset_of!(V4l2Format, fmt) == 8);
    assert!(std::mem::size_of::<V4l2Buffer>() == 88);
    assert!(std::mem::offset_of!(V4l2Buffer, m) == 64);
    assert!(std::mem::offset_of!(V4l2Buffer, length) == 72);
    assert!(std::mem::size_of::<V4l2RequestBuffers>() == 20);
};

struct MmapBuffer {
    ptr: *mut libc::c_void,
    len: usize,
}

/// Pure-Rust V4L2 video capture device (supports `MJPG` and `YUYV`).
pub struct V4l2Capture {
    fd: libc::c_int,
    buffers: Vec<MmapBuffer>,
    width: u32,
    height: u32,
    bytesperline: u32,
    pixelformat: u32,
    converter: FrameConverter,
    output_size: Option<(u32, u32)>,
    smooth: bool,
    /// As it came from the camera.
    last_frame: Option<Vec<u8>>,
    frame_index: i64,
    fps: f64,
}

// SAFETY: `V4l2Capture` owns its fd and mmap regions uniquely and is moved into
// a single playback thread without `Clone`.
unsafe impl Send for V4l2Capture {}

impl V4l2Capture {
    /// Returns true if `path` looks like a Linux V4L2 capture device (`/dev/video*`).
    pub fn is_device_path(path: &str) -> bool {
        path.starts_with("/dev/video")
    }

    /// Opens a camera and waits for its first picture, until `stop` says to give up.
    pub fn open(path: &str, stop: &StopFn) -> Result<Self, MediaError> {
        let c_path = CString::new(path)
            .map_err(|e| MediaError::Open(format!("{ERROR_OPENING_VIDEO}: {path} ({e})")))?;
        // SAFETY: `c_path` is a valid NUL-terminated string.
        let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDWR | libc::O_NONBLOCK) };
        if fd < 0 {
            return Err(MediaError::Open(format!(
                "{ERROR_OPENING_VIDEO}: {path} ({})",
                std::io::Error::last_os_error()
            )));
        }

        let negotiate = |pixfmt: u32| -> Option<V4l2PixFormat> {
            // SAFETY: zero-initialized C struct filled immediately before ioctl.
            let mut fmt: V4l2Format = unsafe { std::mem::zeroed() };
            fmt.buf_type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            fmt.fmt.pix = V4l2PixFormat {
                width: 640,
                height: 480,
                pixelformat: pixfmt,
                field: 0,
                bytesperline: 0,
                sizeimage: 0,
                colorspace: 0,
                priv_field: 0,
                flags: 0,
                encoding: 0,
                quantization: 0,
                xfer_func: 0,
            };
            // SAFETY: valid fd and properly sized `V4l2Format` pointer.
            let rc = unsafe { libc::ioctl(fd, VIDIOC_S_FMT, &mut fmt) };
            if rc < 0 {
                return None;
            }
            // SAFETY: kernel wrote the `pix` union arm for VIDEO_CAPTURE.
            let pix = unsafe { fmt.fmt.pix };
            (pix.pixelformat == pixfmt && pix.width > 0 && pix.height > 0).then_some(pix)
        };

        let Some(pix) = negotiate(V4L2_PIX_FMT_MJPG).or_else(|| negotiate(V4L2_PIX_FMT_YUYV))
        else {
            // SAFETY: `fd` is owned here and not yet wrapped in `Self`.
            unsafe { libc::close(fd) };
            return Err(MediaError::Open(format!(
                "{ERROR_OPENING_VIDEO}: {path} (unsupported V4L2 pixel format; build with --features ffmpeg)"
            )));
        };

        // Request 4 mmap buffers.
        let mut req: V4l2RequestBuffers = unsafe { std::mem::zeroed() };
        req.count = 4;
        req.buf_type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        req.memory = V4L2_MEMORY_MMAP;
        // SAFETY: valid fd and properly initialized `V4l2RequestBuffers`.
        if unsafe { libc::ioctl(fd, VIDIOC_REQBUFS, &mut req) } < 0 || req.count == 0 {
            unsafe { libc::close(fd) };
            return Err(MediaError::Open(format!(
                "{ERROR_OPENING_VIDEO}: {path} (VIDIOC_REQBUFS failed)"
            )));
        }

        let mut buffers = Vec::with_capacity(req.count as usize);
        for i in 0..req.count {
            let mut buf: V4l2Buffer = unsafe { std::mem::zeroed() };
            buf.buf_type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            buf.memory = V4L2_MEMORY_MMAP;
            buf.index = i;
            if unsafe { libc::ioctl(fd, VIDIOC_QUERYBUF, &mut buf) } < 0 {
                cleanup_v4l2(fd, &buffers);
                return Err(MediaError::Open(format!(
                    "{ERROR_OPENING_VIDEO}: {path} (VIDIOC_QUERYBUF failed)"
                )));
            }
            let offset = unsafe { buf.m.offset } as libc::off_t;
            let len = buf.length as usize;
            let ptr = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd,
                    offset,
                )
            };
            if ptr == libc::MAP_FAILED {
                cleanup_v4l2(fd, &buffers);
                return Err(MediaError::Open(format!(
                    "{ERROR_OPENING_VIDEO}: {path} (mmap failed)"
                )));
            }
            buffers.push(MmapBuffer { ptr, len });
            if unsafe { libc::ioctl(fd, VIDIOC_QBUF, &mut buf) } < 0 {
                cleanup_v4l2(fd, &buffers);
                return Err(MediaError::Open(format!(
                    "{ERROR_OPENING_VIDEO}: {path} (VIDIOC_QBUF failed)"
                )));
            }
        }

        let mut buf_type = V4L2_BUF_TYPE_VIDEO_CAPTURE as i32;
        if unsafe { libc::ioctl(fd, VIDIOC_STREAMON, &mut buf_type) } < 0 {
            cleanup_v4l2(fd, &buffers);
            return Err(MediaError::Open(format!(
                "{ERROR_OPENING_VIDEO}: {path} (VIDIOC_STREAMON failed)"
            )));
        }

        let mut capture = Self {
            fd,
            buffers,
            width: pix.width,
            height: pix.height,
            bytesperline: pix
                .width
                .next_multiple_of(2)
                .checked_mul(2)
                .map_or(pix.bytesperline, |min_bpl| pix.bytesperline.max(min_bpl)),
            pixelformat: pix.pixelformat,
            converter: FrameConverter::default(),
            output_size: None,
            smooth: false,
            last_frame: None,
            frame_index: 0,
            fps: 30.0,
        };
        let started = Instant::now();
        while capture.last_frame.is_none() {
            if stop() || started.elapsed() > FIRST_PICTURE_WAIT {
                return Err(MediaError::Open(format!(
                    "{ERROR_OPENING_VIDEO}: {path} (no picture from the camera)"
                )));
            }
            capture
                .capture(PICTURE_WAIT)
                .map_err(|e| MediaError::Open(format!("{ERROR_OPENING_VIDEO}: {path} ({e})")))?;
        }
        Ok(capture)
    }

    pub fn fps(&self) -> f64 {
        self.fps
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn set_output_size(&mut self, width: u32, height: u32, smooth: bool) {
        if width > 0 && height > 0 {
            self.output_size = Some((width, height));
        }
        self.smooth = smooth;
    }

    /// The next picture, or the last one again if the camera has nothing new or
    /// sends a damaged one. `None` once the camera is gone.
    pub fn next_frame(&mut self) -> Option<DynamicImage> {
        match self.capture(PICTURE_WAIT) {
            Ok(Some(image)) => Some(image),
            Ok(None) => self.reconvert_last(),
            Err(_) => None,
        }
    }

    /// Takes a picture from the camera, if it has one within `wait`.
    fn capture(&mut self, wait: Duration) -> std::io::Result<Option<DynamicImage>> {
        if !wait_readable(self.fd, wait)? {
            return Ok(None);
        }
        let mut buf: V4l2Buffer = unsafe { std::mem::zeroed() };
        buf.buf_type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        buf.memory = V4L2_MEMORY_MMAP;
        // SAFETY: valid fd and properly initialized `V4l2Buffer`.
        if unsafe { libc::ioctl(self.fd, VIDIOC_DQBUF, &mut buf) } < 0 {
            return none_if_interrupted();
        }
        let source = self.buffers.get(buf.index as usize).map(|mb| {
            let used = (buf.bytesused as usize).min(mb.len);
            // SAFETY: kernel dequeued this buffer exclusively to userspace until QBUF.
            unsafe { std::slice::from_raw_parts(mb.ptr as *const u8, used) }.to_vec()
        });
        let _ = unsafe { libc::ioctl(self.fd, VIDIOC_QBUF, &mut buf) };
        let Some(source) = source else {
            return Ok(None);
        };
        let image = self.convert(&source);
        if image.is_some() {
            self.last_frame = Some(source);
            self.frame_index += 1;
        }
        Ok(image)
    }

    /// The last picture again, at the current output size.
    pub fn reconvert_last(&mut self) -> Option<DynamicImage> {
        let source = self.last_frame.take()?;
        let image = self.convert(&source);
        self.last_frame = Some(source);
        image
    }

    fn convert(&mut self, source: &[u8]) -> Option<DynamicImage> {
        match self.pixelformat {
            V4L2_PIX_FMT_MJPG => {
                let img = image::load_from_memory(source).ok()?;
                let (width, height) = self.output_size.unwrap_or((img.width(), img.height()));
                if (width, height) == (img.width(), img.height()) {
                    return Some(DynamicImage::ImageRgb8(img.into_rgb8()));
                }
                let filter = if self.smooth {
                    image::imageops::FilterType::CatmullRom
                } else {
                    image::imageops::FilterType::Triangle
                };
                Some(img.resize_exact(width, height, filter))
            }
            V4L2_PIX_FMT_YUYV => self.converter.convert_yuyv(
                source,
                self.width,
                self.height,
                self.bytesperline,
                self.output_size,
                self.smooth,
            ),
            _ => None,
        }
    }

    pub fn get_position_frames(&self) -> i64 {
        self.frame_index
    }

    pub fn position_secs(&self) -> f64 {
        self.frame_index as f64 / self.fps.max(1.0)
    }
}

/// Waits until there is something to read, or an error to hear of. False if there
/// is nothing after `wait`.
fn wait_readable(fd: libc::c_int, wait: Duration) -> std::io::Result<bool> {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `poll` is one valid `pollfd`.
    match unsafe { libc::poll(&mut poll, 1, wait.as_millis() as libc::c_int) } {
        n if n < 0 => none_if_interrupted::<()>().map(|_| false),
        n => Ok(n > 0),
    }
}

/// The error of the last system call, unless it only says to try again.
fn none_if_interrupted<T>() -> std::io::Result<Option<T>> {
    let error = std::io::Error::last_os_error();
    match error.kind() {
        std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock => Ok(None),
        _ => Err(error),
    }
}

fn cleanup_v4l2(fd: libc::c_int, buffers: &[MmapBuffer]) {
    let mut buf_type = V4L2_BUF_TYPE_VIDEO_CAPTURE as i32;
    // SAFETY: best-effort stream stop, unmap, and close on owned handles.
    unsafe {
        let _ = libc::ioctl(fd, VIDIOC_STREAMOFF, &mut buf_type);
        for mb in buffers {
            libc::munmap(mb.ptr, mb.len);
        }
        libc::close(fd);
    }
}

impl Drop for V4l2Capture {
    fn drop(&mut self) {
        cleanup_v4l2(self.fd, &self.buffers);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stalled_camera_does_not_hold_up_the_controls() {
        let mut ends = [0; 2];
        // SAFETY: `ends` has room for both ends. A pipe in which nothing is written
        // stands in for a camera; `capture` closes the end it reads.
        assert_eq!(
            unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) },
            0
        );
        let mut capture = V4l2Capture {
            fd: ends[0],
            buffers: Vec::new(),
            width: 2,
            height: 2,
            bytesperline: 4,
            pixelformat: V4L2_PIX_FMT_YUYV,
            converter: FrameConverter::default(),
            output_size: None,
            smooth: false,
            last_frame: Some(vec![128; 8]),
            frame_index: 1,
            fps: 30.0,
        };
        let started = Instant::now();
        assert!(capture.next_frame().is_some());
        assert!(started.elapsed() < PICTURE_WAIT * 5);
        assert_eq!(capture.get_position_frames(), 1);

        // Once it is gone, there are no more pictures.
        // SAFETY: the end to write to is still open, and used nowhere else.
        unsafe { libc::close(ends[1]) };
        assert!(capture.next_frame().is_none());
    }

    #[test]
    fn test_last_picture_again_at_another_size() {
        let mut jpeg = std::io::Cursor::new(Vec::new());
        let picture = image::RgbImage::from_pixel(64, 48, image::Rgb([200, 30, 30]));
        picture
            .write_to(&mut jpeg, image::ImageFormat::Jpeg)
            .unwrap();
        let yuyv = [80, 90, 80, 240].repeat(64 * 48 / 2);
        for (pixelformat, frame) in [
            (V4L2_PIX_FMT_MJPG, jpeg.into_inner()),
            (V4L2_PIX_FMT_YUYV, yuyv),
        ] {
            // No camera: only what converting needs.
            let mut capture = V4l2Capture {
                fd: -1,
                buffers: Vec::new(),
                width: 64,
                height: 48,
                bytesperline: 128,
                pixelformat,
                converter: FrameConverter::default(),
                output_size: None,
                smooth: false,
                last_frame: Some(frame),
                frame_index: 1,
                fps: 30.0,
            };
            for (width, height) in [(32, 24), (80, 60)] {
                capture.set_output_size(width, height, false);
                let image = capture.reconvert_last().unwrap();
                assert_eq!((image.width(), image.height()), (width, height));
            }
        }
    }
}
