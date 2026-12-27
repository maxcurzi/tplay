//! Experimental: video frames as real pixels, with the kitty graphics
//! protocol (kitty, Ghostty, WezTerm). Each frame replaces one image,
//! placed over the video's cells; the terminal scales it to them.
//!
//! How frames reach the terminal is chosen with `TPLAY_PIXELS_VIA`: `shm`
//! (default on unix; shared memory the terminal maps and unlinks: 720p at
//! 30 fps for under 1 ms a frame), `file` (default elsewhere; a temporary
//! file the terminal reads and deletes; same smoothness, but 80 MB/s of
//! disk writes at 720p) or `direct` (zlib + base64 through the terminal's
//! input: works over ssh, but slow at 720p). Without it, [`supported`] finds out
//! which one works, if the host asks. (On Windows, naming one also says that the
//! terminal shows pictures: it isn't asked then.)

use std::collections::VecDeque;
use std::io::Write;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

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
    /// The one that `TPLAY_PIXELS_VIA` names, if any.
    fn from_env() -> Option<Self> {
        match std::env::var("TPLAY_PIXELS_VIA").as_deref() {
            Ok("direct") => Some(Medium::Direct),
            Ok("file") => Some(Medium::TempFile),
            #[cfg(unix)]
            Ok("shm") => Some(Medium::SharedMemory),
            _ => None,
        }
    }

    /// The one to use: as asked for, else the one found to work, else the
    /// platform's default.
    fn choose() -> Self {
        #[cfg(unix)]
        let default = Medium::SharedMemory;
        // No POSIX shared memory: a temp file instead.
        #[cfg(not(unix))]
        let default = Medium::TempFile;
        let found = SUPPORT.get().copied().flatten();
        Self::from_env().or(found).unwrap_or(default)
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

/// What [`supported`] found out: how pictures can reach the terminal.
static SUPPORT: OnceLock<Option<Medium>> = OnceLock::new();

/// Whether the terminal shows pictures. Asks it once, and remembers how they
/// reach it.
pub fn supported() -> bool {
    SUPPORT.get_or_init(ask_terminal).is_some()
}

/// How long the terminal may take to answer (over ssh, that takes a while).
const ANSWER_WITHIN: Duration = Duration::from_secs(1);
/// How long to wait for more after the answer that should be the last. On Windows, that
/// one comes from the console, which sits between here and the terminal: what the
/// terminal says itself takes longer.
const ANSWERS_MAY_FOLLOW: Duration = Duration::from_millis(if cfg!(windows) { 250 } else { 0 });

/// Sends a tiny picture by each medium, only to be checked, and then a request
/// that every terminal answers: after that, nothing more is coming.
fn ask_terminal() -> Option<Medium> {
    #[cfg(unix)]
    let local = Medium::SharedMemory;
    #[cfg(not(unix))]
    let local = Medium::TempFile;
    let candidates = match Medium::from_env() {
        // An older console keeps the answer to itself, so there it's taken on trust.
        Some(medium) if cfg!(windows) => return Some(medium),
        Some(medium) => vec![medium],
        None => vec![local, Medium::Direct],
    };
    let input = input::Input::open().ok()?;
    let pixel = [0; 3];
    let mut query = Vec::new();
    let mut sent = Vec::new();
    for (i, &medium) in candidates.iter().enumerate() {
        let name = format!("probe-{i}");
        let keys = format!("a=q,f=24,s=1,v=1,i={}", i + 1);
        // (One that can't be sent gets no answer, so it isn't used.)
        if let Ok(leftover) = transmit(medium, &name, &keys, &pixel, &mut query) {
            sent.extend(leftover);
        }
    }
    query.extend_from_slice(b"\x1b[c");
    let asked = {
        let mut out = std::io::stdout().lock();
        out.write_all(&query).and_then(|()| out.flush())
    };
    let answer = asked.map(|()| read_answer(&input)).unwrap_or_default();
    sent.into_iter().for_each(remove);
    accepted(&answer).and_then(|i| candidates.get(i).copied())
}

/// Reads what the terminal answers, up to the end of its last answer.
fn read_answer(input: &input::Input) -> Vec<u8> {
    let mut deadline = Instant::now() + ANSWER_WITHIN;
    let mut answer = Vec::new();
    let mut complete = false;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        // (With no time left, it would still read what is there: keys, for example.)
        let more = (!left.is_zero()).then(|| input.read(left)).flatten();
        let Some(more) = more else {
            return answer;
        };
        answer.extend(more);
        if !complete && is_complete(&answer) {
            complete = true;
            deadline = deadline.min(Instant::now() + ANSWERS_MAY_FOLLOW);
        }
    }
}

/// What the terminal sends, before it is taken for keys.
#[cfg(unix)]
mod input {
    use std::time::Duration;

    pub struct Input;

    impl Input {
        pub fn open() -> std::io::Result<Self> {
            Ok(Self)
        }

        /// What comes next, or `None` if nothing does `within` that time.
        pub fn read(&self, within: Duration) -> Option<Vec<u8>> {
            let mut chunk = [0u8; 256];
            // SAFETY: `select` gets a valid set with an open descriptor, and `read` a
            // buffer of the given length. (Not `poll`: macOS can't use it on terminals.)
            let read = unsafe {
                let mut set: libc::fd_set = std::mem::zeroed();
                libc::FD_SET(libc::STDIN_FILENO, &mut set);
                let mut timeout = libc::timeval {
                    tv_sec: within.as_secs() as libc::time_t,
                    tv_usec: within.subsec_micros() as libc::suseconds_t,
                };
                let none = std::ptr::null_mut();
                if libc::select(libc::STDIN_FILENO + 1, &mut set, none, none, &mut timeout) <= 0 {
                    return None;
                }
                libc::read(libc::STDIN_FILENO, chunk.as_mut_ptr().cast(), chunk.len())
            };
            (read > 0).then(|| chunk[..read as usize].to_vec())
        }
    }
}

/// What the terminal sends, before it is taken for keys.
#[cfg(windows)]
mod input {
    use std::fs::File;
    use std::os::windows::io::AsRawHandle;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Console::{
        ENABLE_VIRTUAL_TERMINAL_INPUT, GetConsoleMode, INPUT_RECORD, KEY_EVENT, ReadConsoleInputW,
        SetConsoleMode,
    };
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    /// The console's input. As long as this exists, answers come through as they are.
    pub struct Input {
        console: File,
        mode_before: u32,
    }

    impl Input {
        pub fn open() -> std::io::Result<Self> {
            // (Not the standard input: that can be a pipe.)
            let console = File::options().read(true).write(true).open("CONIN$")?;
            let mut mode_before = 0;
            // SAFETY: the handle is open, and `mode_before` can be written to.
            let changed = unsafe {
                GetConsoleMode(console.as_raw_handle(), &mut mode_before) != 0
                    && SetConsoleMode(
                        console.as_raw_handle(),
                        mode_before | ENABLE_VIRTUAL_TERMINAL_INPUT,
                    ) != 0
            };
            if !changed {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self {
                console,
                mode_before,
            })
        }

        /// What comes next, or `None` if nothing does `within` that time.
        pub fn read(&self, within: Duration) -> Option<Vec<u8>> {
            let handle = self.console.as_raw_handle();
            // SAFETY: an array of plain numbers, for which zeros are fine.
            let mut events: [INPUT_RECORD; 128] = unsafe { std::mem::zeroed() };
            let mut count = 0;
            // SAFETY: the handle is open, and there is room for as many events as it says.
            let read = unsafe {
                WaitForSingleObject(handle, within.as_millis() as u32) == WAIT_OBJECT_0
                    && ReadConsoleInputW(
                        handle,
                        events.as_mut_ptr(),
                        events.len() as u32,
                        &mut count,
                    ) != 0
            };
            let text = events[..count as usize].iter().filter_map(|event| {
                if u32::from(event.EventType) != KEY_EVENT {
                    return None;
                }
                // SAFETY: it is about a key, so that is what the unions hold.
                let (key, character) = unsafe {
                    let key = event.Event.KeyEvent;
                    (key, key.uChar.UnicodeChar)
                };
                // (Answers are ASCII.)
                u8::try_from(character)
                    .ok()
                    .filter(|c| key.bKeyDown != 0 && *c != 0)
            });
            read.then(|| text.collect())
        }
    }

    impl Drop for Input {
        fn drop(&mut self) {
            // SAFETY: the handle is still open.
            unsafe { SetConsoleMode(self.console.as_raw_handle(), self.mode_before) };
        }
    }
}

/// Whether the answer to the last request is there: `ESC [ ? numbers c`.
fn is_complete(answer: &[u8]) -> bool {
    let start = answer.windows(3).position(|w| w == b"\x1b[?");
    start.is_some_and(|start| answer[start..].contains(&b'c'))
}

/// The first picture (from 0) that the terminal accepted.
fn accepted(answer: &[u8]) -> Option<usize> {
    let answer = String::from_utf8_lossy(answer);
    (0..2).find(|i| answer.contains(&format!("\x1b_Gi={};OK", i + 1)))
}

static FRAMES: AtomicU64 = AtomicU64::new(0);
static RAW_BYTES: AtomicU64 = AtomicU64::new(0);
static SENT_BYTES: AtomicU64 = AtomicU64::new(0);
static MICROS: AtomicU64 = AtomicU64::new(0);
static FIRST_US: AtomicU64 = AtomicU64::new(0);
static LAST_US: AtomicU64 = AtomicU64::new(0);
static MEDIUM: AtomicU64 = AtomicU64::new(0);

fn now_us() -> u64 {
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
            medium: Medium::choose(),
            seq: 0,
            leftovers: VecDeque::new(),
        }
    }

    /// Settles how pictures reach the terminal, when pixel mode starts: the host
    /// may have asked the terminal since.
    pub fn choose_medium(&mut self) {
        self.medium = Medium::choose();
    }

    /// Appends the escape sequences that show `picture` over its cells,
    /// starting at the cursor (which doesn't move), in the colors of `rgb`.
    pub fn encode(
        &mut self,
        picture: &Picture,
        rgb: &[u8],
        buf: &mut Vec<u8>,
    ) -> std::io::Result<()> {
        self.seq += 1;
        let keys = format!(
            "a=T,f=24,s={},v={},i={IMAGE_ID},p=1,c={},r={},C=1,q=2,z={Z_INDEX}",
            picture.width, picture.height, picture.cols, picture.rows
        );
        let name = self.seq.to_string();
        if let Some(leftover) = transmit(self.medium, &name, &keys, rgb, buf)? {
            self.remember(leftover);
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

/// Appends the escape sequences that hand `rgb` over by `medium`. Returns what the
/// terminal should remove once it has read it.
fn transmit(
    medium: Medium,
    name: &str,
    keys: &str,
    rgb: &[u8],
    buf: &mut Vec<u8>,
) -> std::io::Result<Option<Leftover>> {
    match medium {
        Medium::Direct => {
            let mut z = flate2::write::ZlibEncoder::new(
                Vec::with_capacity(rgb.len() / 2),
                flate2::Compression::fast(),
            );
            z.write_all(rgb)?;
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
            Ok(None)
        }
        Medium::TempFile => {
            // kitty reads only temp files whose name says what they are.
            let path = std::env::temp_dir().join(format!(
                "tty-graphics-protocol-tplay-{}-{name}.rgb",
                std::process::id()
            ));
            std::fs::write(&path, rgb)?;
            let payload = BASE64.encode(path.to_string_lossy().as_bytes());
            write!(buf, "\x1b_G{keys},t=t;{payload}\x1b\\")?;
            Ok(Some(Leftover::File(path)))
        }
        #[cfg(unix)]
        Medium::SharedMemory => {
            let name = format!("/tplay-{}-{name}", std::process::id());
            let cname = std::ffi::CString::new(name.clone()).map_err(std::io::Error::other)?;
            write_shared_memory(&cname, rgb)?;
            let payload = BASE64.encode(name.as_bytes());
            write!(buf, "\x1b_G{keys},t=s,S={};{payload}\x1b\\", rgb.len())?;
            Ok(Some(Leftover::Shm(cname)))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_understands_what_the_terminal_answers() {
        // On this computer, over ssh (no shared memory), and no pictures at all.
        let both = b"\x1b_Gi=1;OK\x1b\\\x1b_Gi=2;OK\x1b\\\x1b[?62;c";
        let remote = b"\x1b_Gi=1;EBADF:no\x1b\\\x1b_Gi=2;OK\x1b\\\x1b[?62;c";
        let neither = b"\x1b[?1;2c";
        for (answer, expected) in [
            (&both[..], Some(0)),
            (&remote[..], Some(1)),
            (&neither[..], None),
            (b"", None),
        ] {
            assert_eq!(accepted(answer), expected);
            assert_eq!(is_complete(answer), !answer.is_empty());
        }
        // Not yet: the last answer is still on its way.
        assert!(!is_complete(&both[..both.len() - 1]));
    }
}
