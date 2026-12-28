//! Shared mono PCM feed written by the audio decoder and read by a
//! visualizer so audio files are opened and decoded once.

/// Ring-like PCM buffer carrying decoded mono samples for music visualization.
#[derive(Default)]
pub(crate) struct AudioTap {
    pub(crate) samples: Vec<f32>,
    /// Time of the first sample (seconds).
    pub(crate) from: f64,
    /// Samples per second.
    pub(crate) rate: f64,
    /// When the audio ends (seconds), once all of it has been played. It stays true
    /// after a seek, so it doesn't matter who hears of the seek first.
    pub(crate) ended_at: Option<f64>,
}

impl AudioTap {
    pub(crate) fn until(&self) -> f64 {
        self.from + self.samples.len() as f64 / self.rate.max(1.0)
    }

    pub(crate) fn add(&mut self, at: Option<f64>, rate: f64, samples: impl Iterator<Item = f32>) {
        let at = at.unwrap_or_else(|| self.until());
        if self.samples.is_empty() || self.rate != rate || (at - self.until()).abs() > 0.1 {
            self.samples.clear();
            (self.from, self.rate) = (at, rate);
        }
        self.samples.extend(samples);
    }

    /// Returns `window` mono samples centered at `at`; silence where none exist.
    pub(crate) fn around(&self, at: f64, window: usize) -> Vec<f32> {
        let first = ((at - self.from) * self.rate) as i64 - window as i64 / 2;
        (first..first + window as i64)
            .map(|i| {
                usize::try_from(i)
                    .ok()
                    .and_then(|i| self.samples.get(i))
                    .copied()
                    .unwrap_or(0.0)
            })
            .collect()
    }

    /// Drops samples well before `at` so memory stays bounded.
    pub(crate) fn forget_before(&mut self, at: f64, window: usize) {
        let over = ((at - self.from) * self.rate) as i64 - window as i64;
        if over > 16 * window as i64 {
            let over = (over as usize).min(self.samples.len());
            self.samples.drain(..over);
            self.from += over as f64 / self.rate;
        }
    }

    /// Clears buffered samples and the EOF marker (used on seek/loop).
    pub(crate) fn reset(&mut self) {
        self.samples.clear();
        self.from = 0.0;
        self.rate = 0.0;
        self.ended_at = None;
    }
}
