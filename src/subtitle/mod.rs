//! In-process subtitle store and text formatting parsers (SRT / ASS).
//!
//! Subtitle packets are decoded directly by `VideoDecoder` via FFmpeg's
//! `libavcodec` and pushed into [`SubtitleStore`], so subtitles work across
//! local files, pipes, and network streams without `ffprobe`/`ffmpeg` CLI tools.
//! Tracks that aren't part of the media (YouTube's captions) are loaded as a whole
//! instead, when they are first shown.
mod parser;

pub use parser::{SubtitleEntry, parse_ass_dialogue, strip_formatting};

use std::collections::HashSet;
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};

/// Maximum cached cues per track so infinite live streams stay bounded.
const MAX_ENTRIES_PER_TRACK: usize = 5_000;
/// How long a cue may be, and how many are shown at once. No real ones come near, but a
/// damaged or malicious file shouldn't fill the memory or hold up the picture.
const MAX_CUE_CHARS: usize = 2_000;
const MAX_SHOWN_AT_ONCE: usize = 50;

/// How long the name of a track is shown after switching to it.
const NOTICE_TIME: Duration = Duration::from_millis(1500);

struct Track {
    /// Its language, or a name that says more.
    language: Option<String>,
    entries: Vec<SubtitleEntry>,
    loaded: Loaded,
}

/// Whether a track has its cues. (One that the decoder feeds counts as loaded.)
#[derive(Clone, Copy, PartialEq)]
enum Loaded {
    No,
    Now,
    Yes,
}

/// Gets all cues of the track with this number; `None` if it can't.
type Loader = dyn Fn(usize) -> Option<Vec<SubtitleEntry>> + Send + Sync;

/// Shown in place of the subtitles, until then (`None`: until it is replaced).
struct Notice {
    text: String,
    until: Option<Instant>,
}

struct SubtitleState {
    tracks: Vec<Track>,
    current_track: usize,
    enabled: bool,
    notice: Option<Notice>,
}

/// Thread-safe store of decoded subtitle cues fed by the video decoder and
/// queried by the terminal renderer.
pub struct SubtitleStore {
    state: Arc<RwLock<SubtitleState>>,
    loader: Option<Arc<Loader>>,
}

impl SubtitleStore {
    /// Creates a store with one empty track per language slot.
    pub fn new(languages: Vec<Option<String>>) -> Self {
        Self::with_tracks(languages, Loaded::Yes, None)
    }

    /// Creates a store whose tracks `load` gets, each when it is first shown. That
    /// happens in the background. The viewer is told the name of the track, as there
    /// can be dozens, and it can take a while until somebody speaks.
    pub fn with_loader(
        names: Vec<String>,
        load: impl Fn(usize) -> Option<Vec<SubtitleEntry>> + Send + Sync + 'static,
    ) -> Self {
        let names = names.into_iter().map(Some).collect();
        Self::with_tracks(names, Loaded::No, Some(Arc::new(load)))
    }

    fn with_tracks(
        languages: Vec<Option<String>>,
        loaded: Loaded,
        loader: Option<Arc<Loader>>,
    ) -> Self {
        let tracks = languages
            .into_iter()
            .map(|language| Track {
                language,
                entries: Vec::new(),
                loaded,
            })
            .collect();
        Self {
            state: Arc::new(RwLock::new(SubtitleState {
                tracks,
                current_track: 0,
                enabled: false,
                notice: None,
            })),
            loader,
        }
    }

    /// Whether the tracks come from a loader, so that they can change at any time.
    pub fn downloads(&self) -> bool {
        self.loader.is_some()
    }

    /// Announces the current track, and starts to load it if that hasn't been done.
    fn show_current(&self, state: &mut SubtitleState) {
        let Some(loader) = &self.loader else {
            return;
        };
        let number = state.current_track;
        let Some(track) = state.tracks.get_mut(number) else {
            state.notice = Some(Notice::brief("No subtitles found".to_string()));
            return;
        };
        let name = track.announced();
        if track.loaded == Loaded::Yes {
            state.notice = Some(Notice::brief(name));
            return;
        }
        state.notice = Some(Notice {
            text: name,
            until: None,
        });
        if track.loaded == Loaded::Now {
            return;
        }
        track.loaded = Loaded::Now;
        let (state, loader) = (Arc::clone(&self.state), Arc::clone(loader));
        thread::spawn(move || {
            let entries = loader(number);
            let Ok(mut state) = state.write() else {
                return;
            };
            let state = &mut *state;
            let Some(track) = state.tracks.get_mut(number) else {
                return;
            };
            let mut text = track.announced();
            match entries {
                Some(entries) => {
                    track.entries = entries.into_iter().filter_map(cleaned).collect();
                    track.loaded = Loaded::Yes;
                }
                // Showing it again tries again.
                None => {
                    track.loaded = Loaded::No;
                    text.push_str(" could not be loaded");
                }
            }
            if state.current_track == number {
                state.notice = Some(Notice::brief(text));
            }
        });
    }

    /// Appends a decoded cue to `track_idx`, ignoring empty/invalid cues and
    /// exact duplicates across the entire track (e.g., after seeking backward
    /// or looping). Entries stay sorted by `(start, end, text)`.
    pub fn push_entry(&self, track_idx: usize, entry: SubtitleEntry) {
        let Some(entry) = cleaned(entry) else {
            return;
        };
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
            if enabled {
                self.show_current(&mut state);
            }
        }
    }

    pub fn cycle_track(&self) {
        if let Ok(mut state) = self.state.write() {
            if !state.tracks.is_empty() {
                state.current_track = (state.current_track + 1) % state.tracks.len();
            }
            if state.enabled {
                self.show_current(&mut state);
            }
        }
    }

    pub fn get_subtitle_at(&self, position: Duration) -> Option<String> {
        let state = self.state.read().ok()?;
        if !state.enabled {
            return None;
        }
        if let Some(notice) = &state.notice
            && notice.until.is_none_or(|until| Instant::now() < until)
        {
            return Some(notice.text.clone());
        }
        let track = state.tracks.get(state.current_track)?;
        // A text is shown once, however often it is there: some authors put it there
        // several times, in different styles, to give it an outline or a shadow.
        let mut active: Vec<&str> = Vec::new();
        let mut seen = HashSet::new();
        for entry in &track.entries {
            let due = position >= entry.start && position <= entry.end;
            if due && seen.insert(entry.text.as_str()) {
                active.push(&entry.text);
                if active.len() == MAX_SHOWN_AT_ONCE {
                    break;
                }
            }
        }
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

impl Track {
    fn announced(&self) -> String {
        let name = self.language.as_deref().unwrap_or("unnamed");
        let name: String = name.chars().filter(|c| !c.is_control()).take(80).collect();
        format!("Subtitles: {name}")
    }
}

impl Notice {
    fn brief(text: String) -> Self {
        Self {
            text,
            until: Some(Instant::now() + NOTICE_TIME),
        }
    }
}

/// The cue as it can be stored, if there is anything in it. The text goes to the
/// terminal, so a file or a stream mustn't be able to put commands for it there.
fn cleaned(mut entry: SubtitleEntry) -> Option<SubtitleEntry> {
    entry.text.retain(|c| !c.is_control());
    if let Some((end, _)) = entry.text.char_indices().nth(MAX_CUE_CHARS) {
        entry.text.truncate(end);
    }
    (!entry.text.is_empty() && entry.end > entry.start).then_some(entry)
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
    fn test_a_text_is_shown_once() {
        let entry = |start, text: &str| SubtitleEntry {
            start: Duration::from_secs(start),
            end: Duration::from_secs(5),
            text: text.to_string(),
        };
        // As a downloaded track comes, with every copy.
        let cues = vec![
            entry(1, "Bold"),
            entry(1, "Bold"),
            entry(2, "Red"),
            entry(2, "Bold"),
        ];
        let store = SubtitleStore::with_loader(vec!["en".into()], move |_| Some(cues.clone()));
        store.set_enabled(true);
        // (First comes the name of the track, unless the test is slow to look.)
        let name = shown_after(&store, 3, "");
        if name != "Bold Red" {
            assert_eq!(shown_after(&store, 3, &name), "Bold Red");
        }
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

    /// What `store` shows at `second`, once that is something else than `not`.
    fn shown_after(store: &SubtitleStore, second: u64, not: &str) -> String {
        let started = Instant::now();
        loop {
            let shown = store.get_subtitle_at(Duration::from_secs(second));
            let shown = shown.unwrap_or_default();
            if shown != not {
                return shown;
            }
            assert!(started.elapsed() < Duration::from_secs(10), "still {not:?}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn test_tracks_are_loaded_when_first_shown() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let asked: Arc<[AtomicUsize; 3]> = Arc::default();
        let counts = Arc::clone(&asked);
        let names = ["English", "Ital\u{1b}iano", "Broken"].map(String::from);
        let store = SubtitleStore::with_loader(names.to_vec(), move |track| {
            asked[track].fetch_add(1, Ordering::SeqCst);
            let entry = SubtitleEntry {
                start: Duration::ZERO,
                end: Duration::from_secs(5),
                text: format!("Cue\u{1b} of {track}"),
            };
            (track < 2).then(|| vec![entry])
        });
        let asked = || counts.each_ref().map(|count| count.load(Ordering::SeqCst));
        assert_eq!(asked(), [0, 0, 0]);
        store.set_enabled(true);
        assert_eq!(shown_after(&store, 1, ""), "Subtitles: English");
        assert_eq!(shown_after(&store, 1, "Subtitles: English"), "Cue of 0");
        store.cycle_track();
        assert_eq!(shown_after(&store, 1, ""), "Subtitles: Italiano");
        assert_eq!(shown_after(&store, 1, "Subtitles: Italiano"), "Cue of 1");
        store.cycle_track();
        let failed = shown_after(&store, 1, "Subtitles: Broken");
        assert_eq!(failed, "Subtitles: Broken could not be loaded");
        assert_eq!(shown_after(&store, 1, &failed), "");
        assert_eq!(asked(), [1, 1, 1]);

        // Once around: what is there isn't loaded again, what failed is.
        store.cycle_track();
        assert_eq!(shown_after(&store, 1, "Subtitles: English"), "Cue of 0");
        store.cycle_track();
        store.cycle_track();
        shown_after(&store, 1, "Subtitles: Broken");
        assert_eq!(asked(), [1, 1, 2]);
    }

    #[test]
    fn test_says_that_there_are_none() {
        let store = SubtitleStore::with_loader(Vec::new(), |_| None);
        store.set_enabled(true);
        store.cycle_track();
        assert_eq!(shown_after(&store, 1, ""), "No subtitles found");
        assert_eq!(shown_after(&store, 1, "No subtitles found"), "");
    }
}
