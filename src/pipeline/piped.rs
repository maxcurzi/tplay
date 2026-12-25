//! Media that comes through a pipe.
//!
//! A pipe can be read only once and only forwards, but the picture and the sound
//! are read separately, some files say at their end what is in them, and viewers
//! skip back. So everything that comes in goes to a temporary file, and playing
//! starts from there while the rest is still arriving.
use crate::common::sync::Cancel;
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
    sync::{Arc, Condvar, Mutex, MutexGuard, Weak},
    time::Duration,
};
use tempfile::{NamedTempFile, TempPath};

/// How often waiting for more looks whether playback was stopped.
const LOOK_UP_EVERY: Duration = Duration::from_millis(50);

/// How much has arrived.
#[derive(Default)]
struct Arrived {
    bytes: u64,
    /// Nothing more will come.
    all: bool,
}

#[derive(Default)]
struct Progress {
    arrived: Mutex<Arrived>,
    more: Condvar,
}

impl Progress {
    fn arrived(&self) -> MutexGuard<'_, Arrived> {
        self.arrived.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn update(&self, change: impl FnOnce(&mut Arrived)) {
        change(&mut self.arrived());
        self.more.notify_all();
    }

    /// Waits a moment for more to arrive.
    fn wait<'a>(&self, arrived: MutexGuard<'a, Arrived>) -> MutexGuard<'a, Arrived> {
        self.more
            .wait_timeout(arrived, LOOK_UP_EVERY)
            .unwrap_or_else(|e| e.into_inner())
            .0
    }
}

/// What comes through a pipe. Dropping it deletes the temporary file.
pub struct Piped {
    path: TempPath,
    progress: Arc<Progress>,
}

impl Piped {
    /// Starts taking in what `source` supplies.
    pub fn new(source: impl Read + Send + 'static) -> io::Result<Self> {
        let (file, path) = NamedTempFile::with_prefix("tplay-")?.into_parts();
        let progress = Arc::new(Progress::default());
        let written = Arc::downgrade(&progress);
        std::thread::spawn(move || take_in(source, file, &written));
        Ok(Self { path, progress })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Waits until everything has arrived.
    pub fn wait_until_complete(&self, cancel: &Cancel) {
        self.wait_for(u64::MAX, cancel);
    }

    /// The first bytes, up to `n`. Waits for them.
    pub fn start(&self, n: u64, cancel: &Cancel) -> io::Result<Vec<u8>> {
        self.wait_for(n, cancel);
        let mut start = Vec::new();
        File::open(&self.path)?.take(n).read_to_end(&mut start)?;
        Ok(start)
    }

    fn wait_for(&self, bytes: u64, cancel: &Cancel) {
        let mut arrived = self.progress.arrived();
        while arrived.bytes < bytes && !arrived.all && !cancel.is_cancelled() {
            arrived = self.progress.wait(arrived);
        }
    }

    /// Reads it from the start, waiting for what hasn't arrived yet.
    pub fn reader(&self, cancel: &Cancel) -> io::Result<PipedReader> {
        // An MP4 or MOV file can have its table of contents at the end, and can't
        // be played without. Other formats do fine without what they keep there.
        let start = self.start(8, cancel)?;
        Ok(PipedReader {
            file: File::open(&self.path)?,
            position: 0,
            waits_for_the_end: matches!(
                start.get(4..8),
                Some(b"ftyp" | b"moov" | b"mdat" | b"wide" | b"free" | b"skip")
            ),
            progress: Arc::clone(&self.progress),
            cancel: cancel.clone(),
        })
    }
}

/// Writes what `source` supplies to `file`, until there is no more or nobody
/// wants it any more.
fn take_in(mut source: impl Read, mut file: File, written: &Weak<Progress>) {
    let mut chunk = vec![0; 64 * 1024];
    loop {
        let n = match source.read(&mut chunk) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            read => read.unwrap_or(0),
        };
        // (A full disk ends it too: what fits is played.)
        let more = n > 0 && file.write_all(&chunk[..n]).is_ok();
        let Some(progress) = written.upgrade() else {
            return;
        };
        progress.update(|arrived| {
            if more {
                arrived.bytes += n as u64;
            } else {
                arrived.all = true;
            }
        });
        if !more {
            return;
        }
    }
}

/// Reads a [`Piped`] while it is still arriving. `Interrupted` means "nothing yet,
/// ask again", which gives FFmpeg the chance to notice that playback was stopped.
pub struct PipedReader {
    file: File,
    position: u64,
    /// Whether to wait when asked for a place far ahead, instead of refusing.
    waits_for_the_end: bool,
    progress: Arc<Progress>,
    cancel: Cancel,
}

impl PipedReader {
    /// Like `read`, but waits until there is something, or playback is stopped.
    #[cfg(not(feature = "rodio_audio"))]
    pub fn read_waiting(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                read => return read,
            }
        }
    }

    /// How much there is in all, once that is known.
    #[cfg(not(feature = "rodio_audio"))]
    pub fn size(&self) -> Option<u64> {
        let arrived = self.progress.arrived();
        arrived.all.then_some(arrived.bytes)
    }
}

impl Read for PipedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut arrived = self.progress.arrived();
        if arrived.bytes <= self.position && !arrived.all {
            arrived = self.progress.wait(arrived);
        }
        let ready = arrived.bytes.saturating_sub(self.position);
        if ready == 0 && !arrived.all {
            return Err(if self.cancel.is_cancelled() {
                io::Error::other("stopped")
            } else {
                io::ErrorKind::Interrupted.into()
            });
        }
        drop(arrived);
        let n = buf.len().min(usize::try_from(ready).unwrap_or(usize::MAX));
        let n = self.file.read(&mut buf[..n])?;
        self.position += n as u64;
        Ok(n)
    }
}

impl Seek for PipedReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let arrived = self.progress.arrived();
        let target = match to {
            SeekFrom::Start(target) => Some(target),
            SeekFrom::Current(by) => self.position.checked_add_signed(by),
            // Not known before everything is here.
            SeekFrom::End(_) if !arrived.all => return Err(io::ErrorKind::Unsupported.into()),
            SeekFrom::End(by) => arrived.bytes.checked_add_signed(by),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        if target > arrived.bytes && !arrived.all && !self.waits_for_the_end {
            return Err(io::ErrorKind::Unsupported.into());
        }
        drop(arrived);
        self.position = self.file.seek(SeekFrom::Start(target))?;
        Ok(self.position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{Receiver, channel};

    /// Supplies what is sent to it, piece by piece.
    struct Pieces(Receiver<Vec<u8>>);

    impl Read for Pieces {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let piece = self.0.recv().unwrap_or_default();
            buf[..piece.len()].copy_from_slice(&piece);
            Ok(piece.len())
        }
    }

    #[test]
    fn test_reads_what_has_arrived_and_asks_to_wait_for_the_rest() {
        let (tx, rx) = channel();
        let piped = Piped::new(Pieces(rx)).unwrap();
        tx.send(b"0123456789".to_vec()).unwrap();
        let mut reader = piped.reader(&Cancel::default()).unwrap();
        let mut buf = [0; 16];
        assert_eq!(reader.read(&mut buf).unwrap(), 10);
        let nothing_yet = reader.read(&mut buf).unwrap_err();
        assert_eq!(nothing_yet.kind(), io::ErrorKind::Interrupted);

        // Back is fine, ahead of what is here isn't, and the size isn't known.
        assert_eq!(reader.seek(SeekFrom::Start(4)).unwrap(), 4);
        assert!(reader.seek(SeekFrom::Start(100)).is_err());
        assert!(reader.seek(SeekFrom::End(0)).is_err());
        assert_eq!(reader.read(&mut buf).unwrap(), 6);

        tx.send(b"ab".to_vec()).unwrap();
        drop(tx);
        piped.wait_until_complete(&Cancel::default());
        assert_eq!(reader.seek(SeekFrom::End(-3)).unwrap(), 9);
        assert_eq!(reader.read(&mut buf).unwrap(), 3);
        assert_eq!(&buf[..3], b"9ab");
        assert_eq!(reader.read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn test_reading_gives_up_when_playback_ends() {
        let (tx, rx) = channel();
        let piped = Piped::new(Pieces(rx)).unwrap();
        tx.send(b"0123456789".to_vec()).unwrap();
        let cancel = Cancel::default();
        let mut reader = piped.reader(&cancel).unwrap();
        let mut buf = [0; 16];
        assert_eq!(reader.read(&mut buf).unwrap(), 10);
        cancel.playback_ended();
        let gave_up = reader.read(&mut buf).unwrap_err();
        assert_ne!(gave_up.kind(), io::ErrorKind::Interrupted);
        assert!(!cancel.was_stopped());
    }

    #[test]
    fn test_stops_waiting_when_cancelled_and_cleans_up() {
        let (_tx, rx) = channel();
        let piped = Piped::new(Pieces(rx)).unwrap();
        let cancel = Cancel::default();
        cancel.cancel();
        piped.wait_until_complete(&cancel);
        let path = piped.path().to_path_buf();
        assert!(path.exists());
        drop(piped);
        assert!(!path.exists());
    }
}
