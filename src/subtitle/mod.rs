//! In-process subtitle store and text formatting parsers (SRT / ASS).
//!
//! Subtitle packets are decoded directly by `VideoDecoder` via FFmpeg's
//! `libavcodec` and pushed into [`SubtitleStore`], so subtitles work across
//! local files, pipes, and network streams without `ffprobe`/`ffmpeg` CLI tools.
mod parser;

pub use parser::{SubtitleEntry, parse_ass_dialogue, strip_formatting};

use std::sync::RwLock;
use std::time::Duration;

/// Maximum cached cues per track so infinite live streams stay bounded.
const MAX_ENTRIES_PER_TRACK: usize = 5_000;
/// How long a cue may be, and how many are shown at once. No real ones come near, but a
/// damaged or malicious file shouldn't fill the memory or hold up the picture.
const MAX_CUE_CHARS: usize = 2_000;
const MAX_SHOWN_AT_ONCE: usize = 50;

struct Track {
    #[allow(dead_code)]
    language: Option<String>,
    entries: Vec<SubtitleEntry>,
}

struct SubtitleState {
    tracks: Vec<Track>,
    current_track: usize,
    enabled: bool,
}

/// Thread-safe store of decoded subtitle cues fed by the video decoder and
/// queried by the terminal renderer.
pub struct SubtitleStore {
    state: RwLock<SubtitleState>,
}

impl SubtitleStore {
    /// Creates a store with one empty track per language slot.
    pub fn new(languages: Vec<Option<String>>) -> Self {
        let tracks = languages
            .into_iter()
            .map(|language| Track {
                language,
                entries: Vec::new(),
            })
            .collect();
        Self {
            state: RwLock::new(SubtitleState {
                tracks,
                current_track: 0,
                enabled: false,
            }),
        }
    }

    /// Appends a decoded cue to `track_idx`, ignoring empty/invalid cues and
    /// exact duplicates across the entire track (e.g., after seeking backward
    /// or looping). Entries stay sorted by `(start, end, text)`.
    ///
    /// The text goes to the terminal, so a file or a stream mustn't be able to put
    /// commands for it there.
    pub fn push_entry(&self, track_idx: usize, mut entry: SubtitleEntry) {
        entry.text.retain(|c| !c.is_control());
        if let Some((end, _)) = entry.text.char_indices().nth(MAX_CUE_CHARS) {
            entry.text.truncate(end);
        }
        if entry.text.is_empty() || entry.end <= entry.start {
            return;
        }
        let Ok(mut state) = self.state.write() else {
            return;
        };
        let Some(track) = state.tracks.get_mut(track_idx) else {
            return;
        };
        let pos = track.entries.partition_point(|e| {
            (e.start, e.end, e.text.as_str()) < (entry.start, entry.end, entry.text.as_str())
        });
        if track
            .entries
            .get(pos)
            .is_some_and(|e| e.start == entry.start && e.end == entry.end && e.text == entry.text)
        {
            return;
        }
        if track.entries.len() >= MAX_ENTRIES_PER_TRACK {
            // Evict from the end furthest from the newly inserted cue, but rather a cue
            // that is over than one that is still on the screen.
            if pos > track.entries.len() / 2 {
                let over = track.entries[..pos]
                    .iter()
                    .position(|e| e.end <= entry.start);
                track.entries.remove(over.unwrap_or(0));
                track.entries.insert(pos - 1, entry);
            } else {
                track.entries.pop();
                track.entries.insert(pos, entry);
            }
        } else {
            track.entries.insert(pos, entry);
        }
    }

    /// Clears cached cues on replay while preserving enabled state and track selection.
    pub fn clear_entries(&self) {
        if let Ok(mut state) = self.state.write() {
            for track in &mut state.tracks {
                track.entries.clear();
            }
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        if let Ok(mut state) = self.state.write() {
            state.enabled = enabled;
        }
    }

    pub fn cycle_track(&self) {
        if let Ok(mut state) = self.state.write() {
            if !state.tracks.is_empty() {
                state.current_track = (state.current_track + 1) % state.tracks.len();
            }
        }
    }

    pub fn get_subtitle_at(&self, position: Duration) -> Option<String> {
        let state = self.state.read().ok()?;
        if !state.enabled || state.tracks.is_empty() {
            return None;
        }
        let track = state.tracks.get(state.current_track)?;
        let active: Vec<&str> = track
            .entries
            .iter()
            .filter(|e| position >= e.start && position <= e.end)
            .map(|e| e.text.as_str())
            .take(MAX_SHOWN_AT_ONCE)
            .collect();
        if active.is_empty() {
            None
        } else {
            Some(active.join(" "))
        }
    }

    #[cfg(test)]
    pub fn track_count(&self) -> usize {
        self.state.read().map_or(0, |s| s.tracks.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_subtitles_hold_no_terminal_commands() {
        let store = SubtitleStore::new(vec![None]);
        store.set_enabled(true);
        for (second, text) in [(0, "\u{1b}]52;c;aGk=\u{7}Hi\u{9b}2J"), (10, "\u{1b}\u{7f}")] {
            let entry = SubtitleEntry {
                start: Duration::from_secs(second),
                end: Duration::from_secs(second + 5),
                text: text.to_string(),
            };
            store.push_entry(0, entry);
        }
        let shown = |second| store.get_subtitle_at(Duration::from_secs(second));
        assert_eq!(shown(1).as_deref(), Some("]52;c;aGk=Hi2J"));
        assert_eq!(shown(11), None);
    }

    #[test]
    fn test_huge_cues_are_cut() {
        let store = SubtitleStore::new(vec![None]);
        store.set_enabled(true);
        for i in 0..100 {
            let entry = SubtitleEntry {
                start: Duration::ZERO,
                end: Duration::from_secs(5 + i),
                text: "\u{e9}".repeat(100_000),
            };
            store.push_entry(0, entry);
        }
        let shown = store.get_subtitle_at(Duration::from_secs(1)).unwrap();
        assert!(shown.chars().count() <= (MAX_CUE_CHARS + 1) * MAX_SHOWN_AT_ONCE);
    }

    #[test]
    fn test_full_store_keeps_a_cue_that_is_still_shown() {
        let store = SubtitleStore::new(vec![None]);
        store.set_enabled(true);
        let push = |start, end, text: &str| {
            store.push_entry(
                0,
                SubtitleEntry {
                    start: Duration::from_secs(start),
                    end: Duration::from_secs(end),
                    text: text.to_string(),
                },
            );
        };
        push(0, 7200, "Live");
        let last = MAX_ENTRIES_PER_TRACK as u64;
        (1..=last).for_each(|second| push(second, second + 1, "Short"));
        let shown = |second| store.get_subtitle_at(Duration::from_secs(second));
        assert_eq!(shown(last + 2).as_deref(), Some("Live"));
        assert_eq!(shown(1).as_deref(), Some("Live"));
    }

    #[test]
    fn test_subtitle_store_cycles_dedups_and_joins_overlaps() {
        let store = SubtitleStore::new(vec![Some("eng".into()), Some("ita".into())]);
        let entry = |s, e, t: &str| SubtitleEntry {
            start: Duration::from_secs(s),
            end: Duration::from_secs(e),
            text: t.to_string(),
        };
        store.push_entry(0, entry(1, 5, "First"));
        store.push_entry(0, entry(1, 5, "First")); // dup ignored
        store.push_entry(0, entry(3, 6, "Overlap"));
        store.push_entry(1, entry(1, 5, "Secondo"));

        assert_eq!(store.get_subtitle_at(Duration::from_secs(2)), None); // disabled
        store.set_enabled(true);
        assert_eq!(
            store.get_subtitle_at(Duration::from_secs(2)).as_deref(),
            Some("First")
        );
        assert_eq!(
            store.get_subtitle_at(Duration::from_secs(4)).as_deref(),
            Some("First Overlap")
        );
        store.cycle_track();
        assert_eq!(
            store.get_subtitle_at(Duration::from_secs(2)).as_deref(),
            Some("Secondo")
        );

        // Dedup works across >64 entries and clear_entries preserves selection/enabled.
        store.cycle_track();
        for i in 10..90 {
            store.push_entry(0, entry(i, i + 1, "Filler"));
        }
        store.push_entry(0, entry(1, 5, "First"));
        assert_eq!(
            store.get_subtitle_at(Duration::from_secs(2)).as_deref(),
            Some("First")
        );
        store.clear_entries();
        assert_eq!(store.get_subtitle_at(Duration::from_secs(2)), None);
        store.push_entry(0, entry(1, 5, "Again"));
        assert_eq!(
            store.get_subtitle_at(Duration::from_secs(2)).as_deref(),
            Some("Again")
        );
    }
}
