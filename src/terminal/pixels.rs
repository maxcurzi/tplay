//! Experimental: video frames as real pixels, with the kitty graphics
//! protocol (kitty, Ghostty, WezTerm). Each frame replaces one image,
//! placed over the video's cells; the terminal scales it to them.
//!
//! How frames reach the terminal is chosen with `TPLAY_PIXELS_VIA`: `shm`
//! (default on unix; shared memory the terminal maps and unlinks: 720p at
//! 30 fps for under 1 ms a frame), `file` (default elsewhere; a temporary
//! file the terminal reads and deletes; same smoothness, but 80 MB/s of
//! disk writes at 720p) or `direct` (zlib + base64 through the terminal's
//! input: works over ssh, but too slow for 720p video).

use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;

use crate::Picture;

/// The image every frame replaces (any id unlikely to clash with a host's).
const IMAGE_ID: u32 = 0x7EC0_0001;
/// Under the background of cells that have one, so a host's popups (solid
/// backgrounds) cover the video; above the default background, so it shows.
const Z_INDEX: i64 = -1_073_741_825;
/// Base64 payload per escape sequence, as the protocol asks.
const CHUNK: usize = 4096;
/// Frames whose temp file or shared memory we clean up ourselves if the
/// terminal hasn't (it should, once it has read them).
const KEEP: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Medium {
    Direct,
    TempFile,
    #[cfg(unix)]
    SharedMemory,
}

impl Medium {
    pub fn from_env() -> Self {
        match std::env::var("TPLAY_PIXELS_VIA").as_deref() {
            Ok("direct") => Medium::Direct,
            Ok("file") => Medium::TempFile,
            #[cfg(unix)]
            _ => Medium::SharedMemory,
            // No POSIX shared memory: a temp file instead.
            #[cfg(not(unix))]
            _ => Medium::TempFile,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Medium::Direct => "direct",
            Medium::TempFile => "file",
            #[cfg(unix)]
            Medium::SharedMemory => "shm",
        }
    }
}

static FRAMES: AtomicU64 = AtomicU64::new(0);
static RAW_BYTES: AtomicU64 = AtomicU64::new(0);
static SENT_BYTES: AtomicU64 = AtomicU64::new(0);
static MICROS: AtomicU64 = AtomicU64::new(0);
static FIRST_US: AtomicU64 = AtomicU64::new(0);
static LAST_US: AtomicU64 = AtomicU64::new(0);
static MEDIUM: AtomicU64 = AtomicU64::new(0);

fn now_us() -> u64 {
    use std::sync::OnceLock;
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_micros() as u64
}

/// Records one frame: raw size, bytes written to the terminal, time spent.
pub fn record(medium: Medium, raw: usize, sent: usize, took: Duration) {
    let t = now_us();
    if FRAMES.fetch_add(1, Ordering::Relaxed) == 0 {
        FIRST_US.store(t, Ordering::Relaxed);
    }
    LAST_US.store(t, Ordering::Relaxed);
    RAW_BYTES.fetch_add(raw as u64, Ordering::Relaxed);
    SENT_BYTES.fetch_add(sent as u64, Ordering::Relaxed);
    MICROS.fetch_add(took.as_micros() as u64, Ordering::Relaxed);
    MEDIUM.store(medium as u64, Ordering::Relaxed);
}

pub fn stats() -> Option<String> {
    let frames = FRAMES.load(Ordering::Relaxed);
    if frames < 2 {
        return None;
    }
    let secs = (LAST_US.load(Ordering::Relaxed) - FIRST_US.load(Ordering::Relaxed)) as f64 / 1e6;
    let medium = match MEDIUM.load(Ordering::Relaxed) {
        0 => Medium::Direct,
        1 => Medium::TempFile,
        #[cfg(unix)]
        _ => Medium::SharedMemory,
        #[cfg(not(unix))]
        _ => Medium::TempFile,
    };
    Some(format!(
        "pixels via {}: {frames} frames, {:.1} fps, {:.0} KB per frame ({:.0} KB through the terminal), {:.1} ms to send each",
        medium.label(),
        (frames - 1) as f64 / secs.max(0.001),
        RAW_BYTES.load(Ordering::Relaxed) as f64 / frames as f64 / 1024.0,
        SENT_BYTES.load(Ordering::Relaxed) as f64 / frames as f64 / 1024.0,
        MICROS.load(Ordering::Relaxed) as f64 / frames as f64 / 1000.0,
    ))
}

/// Encodes frames for the terminal and cleans up after the mediums that
/// leave something behind.
pub struct Encoder {
    pub medium: Medium,
    seq: u64,
    leftovers: VecDeque<Leftover>,
}

enum Leftover {
    File(std::path::PathBuf),
    #[cfg(unix)]
    Shm(std::ffi::CString),
}

impl Encoder {
    pub fn new() -> Self {
        Self {
            medium: Medium::from_env(),
            seq: 0,
            leftovers: VecDeque::new(),
        }
    }

    /// Appends the escape sequences that show `picture` over its cells,
    /// starting at the cursor (which doesn't move).
    pub fn encode(&mut self, picture: &Picture, buf: &mut Vec<u8>) -> std::io::Result<()> {
        self.seq += 1;
        let keys = format!(
            "a=T,f=24,s={},v={},i={IMAGE_ID},p=1,c={},r={},C=1,q=2,z={Z_INDEX}",
            picture.width, picture.height, picture.cols, picture.rows
        );
        match self.medium {
            Medium::Direct => {
                let mut z = flate2::write::ZlibEncoder::new(
                    Vec::with_capacity(picture.rgb.len() / 2),
                    flate2::Compression::fast(),
                );
                z.write_all(&picture.rgb)?;
                let payload = BASE64.encode(z.finish()?);
                let chunks: Vec<&[u8]> = payload.as_bytes().chunks(CHUNK).collect();
                for (i, chunk) in chunks.iter().enumerate() {
                    let more = u8::from(i + 1 < chunks.len());
                    if i == 0 {
                        write!(buf, "\x1b_G{keys},o=z,m={more};")?;
                    } else {
                        write!(buf, "\x1b_Gm={more};")?;
                    }
                    buf.extend_from_slice(chunk);
                    buf.extend_from_slice(b"\x1b\\");
                }
            }
            Medium::TempFile => {
                // kitty reads only temp files whose name says what they are.
                let path = std::env::temp_dir().join(format!(
                    "tty-graphics-protocol-tplay-{}-{}.rgb",
                    std::process::id(),
                    self.seq
                ));
                std::fs::write(&path, &picture.rgb)?;
                let payload = BASE64.encode(path.to_string_lossy().as_bytes());
                write!(buf, "\x1b_G{keys},t=t;{payload}\x1b\\")?;
                self.remember(Leftover::File(path));
            }
            #[cfg(unix)]
            Medium::SharedMemory => {
                let name = format!("/tplay-{}-{}", std::process::id(), self.seq);
                let cname = std::ffi::CString::new(name.clone()).map_err(std::io::Error::other)?;
                write_shared_memory(&cname, &picture.rgb)?;
                let payload = BASE64.encode(name.as_bytes());
                write!(
                    buf,
                    "\x1b_G{keys},t=s,S={};{payload}\x1b\\",
                    picture.rgb.len()
                )?;
                self.remember(Leftover::Shm(cname));
            }
        }
        Ok(())
    }

    /// Keeps the last few files/segments; removes older ones if the
    /// terminal left them (it normally removes them after reading).
    fn remember(&mut self, leftover: Leftover) {
        self.leftovers.push_back(leftover);
        while self.leftovers.len() > KEEP {
            if let Some(old) = self.leftovers.pop_front() {
                remove(old);
            }
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // Give the terminal a moment to read the last frames first.
        std::thread::sleep(Duration::from_millis(100));
        for old in self.leftovers.drain(..) {
            remove(old);
        }
    }
}

fn remove(leftover: Leftover) {
    match leftover {
        Leftover::File(path) => {
            let _ = std::fs::remove_file(path);
        }
        #[cfg(unix)]
        Leftover::Shm(name) => unsafe {
            libc::shm_unlink(name.as_ptr());
        },
    }
}

/// Appends the sequence that removes the image (leaving pixel mode).
pub fn delete(buf: &mut Vec<u8>) {
    let _ = write!(buf, "\x1b_Ga=d,d=I,i={IMAGE_ID},q=2\x1b\\");
}

#[cfg(unix)]
fn write_shared_memory(name: &std::ffi::CStr, data: &[u8]) -> std::io::Result<()> {
    // SAFETY: plain POSIX calls on a fresh, private segment; every pointer
    // and length below comes from `data` or the segment just sized for it.
    unsafe {
        let flags = libc::O_CREAT | libc::O_RDWR | libc::O_EXCL;
        #[cfg(target_os = "macos")]
        let fd = libc::shm_open(name.as_ptr(), flags, 0o600 as libc::c_uint);
        #[cfg(not(target_os = "macos"))]
        let fd = libc::shm_open(name.as_ptr(), flags, 0o600 as libc::mode_t);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let result = (|| {
            if libc::ftruncate(fd, data.len() as libc::off_t) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let map = libc::mmap(
                std::ptr::null_mut(),
                data.len(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            );
            if map == libc::MAP_FAILED {
                return Err(std::io::Error::last_os_error());
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), map as *mut u8, data.len());
            libc::munmap(map, data.len());
            Ok(())
        })();
        libc::close(fd);
        if result.is_err() {
            libc::shm_unlink(name.as_ptr());
        }
        result
    }
}
