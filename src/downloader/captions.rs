//! YouTube's captions: which ones a video has, according to yt-dlp, and their text.
use crate::subtitle::{SubtitleEntry, SubtitleStore};
use serde_json::{Map, Value};
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

/// What yt-dlp has to `--print` for [`listed`]: the captions that people wrote,
/// those that YouTube made by listening, and the language that is spoken.
pub const YT_DLP_PRINTS: [&str; 3] = [
    "tplay-manual-captions %(subtitles)j",
    "tplay-automatic-captions %(automatic_captions)j",
    "tplay-spoken-language %(language)s",
];

/// YouTube's own format. In the others, each automatic caption repeats the one
/// before it.
const FORMAT: &str = "json3";

/// More than any real captions take (12 hours of speech are about 10 MB).
const MAX_BYTES: u64 = 32 * 1024 * 1024;

/// One of the captions of a video.
#[derive(Debug, Clone, PartialEq)]
pub struct Caption {
    /// For the viewer, such as `English (auto-generated)`.
    name: String,
    /// Such as `en` or `pt-BR`.
    language: String,
    /// Made by YouTube by listening to the video.
    automatic: bool,
    url: String,
}

/// Whether this line of yt-dlp's output comes from [`YT_DLP_PRINTS`].
pub fn is_listing(line: &str) -> bool {
    let mut prints = YT_DLP_PRINTS.iter();
    prints.any(|print| printed(line, print).is_some())
}

/// What yt-dlp put on this line for `print`, if the line comes from that one.
fn printed<'a>(line: &'a str, print: &str) -> Option<&'a str> {
    let label = print.split('%').next()?;
    line.strip_prefix(label).map(str::trim)
}

/// The captions in yt-dlp's output, the one that suits the viewer best first: in
/// their `language` if there is one, or else in the one that is spoken; rather
/// written by people than automatic.
pub fn listed(output: &str, language: &str) -> Vec<Caption> {
    let [manual, automatic, spoken] =
        YT_DLP_PRINTS.map(|print| output.lines().find_map(|line| printed(line, print)));
    let mut captions: Vec<Caption> = Vec::new();
    for (json, automatic) in [(manual, false), (automatic, true)] {
        // (`NA` if yt-dlp knows of none.)
        let Some(tracks) = json.and_then(|json| serde_json::from_str::<Map<_, _>>(json).ok())
        else {
            continue;
        };
        for (code, formats) in &tracks {
            if let Some(caption) = caption(code, formats, automatic)
                // The original automatic ones are listed under two names.
                && !captions.iter().any(|other| other.url == caption.url)
            {
                captions.push(caption);
            }
        }
    }
    // Not every video says what is spoken, but automatic captions are always in that.
    let heard = captions.iter().find(|c| c.automatic);
    let heard = heard.map(|c| c.language.clone());
    let spoken = spoken.filter(|language| !["", "NA"].contains(language));
    let spoken = spoken.map(str::to_string).or(heard);
    captions.sort_by_cached_key(|caption| {
        let its = primary(&caption.language);
        let rank = if its == primary(language) {
            0
        } else if spoken.as_deref().map(primary) == Some(its) {
            1
        } else {
            2
        };
        let other_region = !caption.language.eq_ignore_ascii_case(language);
        (rank, caption.automatic, other_region)
    });
    captions
}

/// `formats` is what yt-dlp lists for one language: the same captions, once per format.
fn caption(code: &str, formats: &Value, automatic: bool) -> Option<Caption> {
    let is_ours = |format: &&Value| format["ext"] == FORMAT;
    let format = formats.as_array()?.iter().find(is_ours)?;
    let url = format["url"].as_str()?;
    // Machine translations into every language there is: YouTube soon refuses them.
    if automatic
        && url::Url::parse(url)
            .ok()?
            .query_pairs()
            .any(|(key, _)| key == "tlang")
    {
        return None;
    }
    let language = code.strip_suffix("-orig").unwrap_or(code);
    let name = format["name"].as_str().filter(|name| !name.is_empty());
    let mut name = name.unwrap_or(language).to_string();
    if automatic {
        for remark in [" (Original)", " (auto-generated)"] {
            name.truncate(name.trim_end_matches(remark).len());
        }
        name.push_str(" (auto-generated)");
    }
    Some(Caption {
        name,
        language: language.to_string(),
        automatic,
        url: url.to_string(),
    })
}

/// The language without region or variant: `pt` for `pt-BR`.
fn primary(language: &str) -> &str {
    language.split('-').next().unwrap_or_default()
}

/// The language that the viewer's system is set to, such as `it-IT`; English if it
/// doesn't say.
pub fn viewers_language() -> String {
    let set = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"].into_iter().find_map(set);
    language_of(locale.as_deref().unwrap_or_default())
}

/// The language of a locale such as `it_IT.UTF-8`.
fn language_of(locale: &str) -> String {
    let language = locale.split(['.', '@']).next().unwrap_or_default();
    match language {
        "" | "C" | "POSIX" => "en".to_string(),
        language => language.replace('_', "-"),
    }
}

/// A store that downloads each of the captions when it is first shown.
pub fn store(captions: Vec<Caption>) -> Arc<SubtitleStore> {
    let names = captions
        .iter()
        .map(|caption| caption.name.clone())
        .collect();
    let load = move |track: usize| captions.get(track).and_then(download);
    Arc::new(SubtitleStore::with_loader(names, load))
}

fn download(caption: &Caption) -> Option<Vec<SubtitleEntry>> {
    let response = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .and_then(|client| client.get(&caption.url).send())
        .and_then(|response| response.error_for_status())
        .ok()?;
    let mut json = Vec::new();
    response.take(MAX_BYTES).read_to_end(&mut json).ok()?;
    cues(&json, caption.automatic)
}

/// The cues in captions in [`FORMAT`]; `None` if it is something else.
fn cues(json: &[u8], automatic: bool) -> Option<Vec<SubtitleEntry>> {
    let json: Value = serde_json::from_slice(json).ok()?;
    let mut cues: Vec<SubtitleEntry> = Vec::new();
    for event in json["events"].as_array()? {
        let (Some(start), Some(segments)) = (event["tStartMs"].as_u64(), event["segs"].as_array())
        else {
            continue; // it sets up a window or a style
        };
        let text: String = segments.iter().filter_map(|s| s["utf8"].as_str()).collect();
        // Zero-width spaces are common, as padding.
        let text = text.replace(['\u{200b}', '\u{feff}'], "");
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if text.is_empty() {
            continue; // an automatic line break
        }
        let duration = event["dDurationMs"].as_u64().unwrap_or(5000);
        cues.push(SubtitleEntry {
            start: Duration::from_millis(start),
            end: Duration::from_millis(start.saturating_add(duration)),
            text,
        });
    }
    cues.sort_by_key(|cue| cue.start);
    if automatic {
        // Each line stays while the next one is spoken, as YouTube shows two. Here
        // they would run together into one text that is wrapped anew all the time.
        for i in 1..cues.len() {
            let next = cues[i].start.saturating_sub(Duration::from_millis(1));
            cues[i - 1].end = cues[i - 1].end.min(next);
        }
    }
    Some(cues)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// yt-dlp's output for a video in English, with captions in the languages `manual`.
    fn output(manual: &[&str]) -> String {
        let formats = |query: &str, name: &str| {
            let format = |ext| {
                let url = format!("https://www.youtube.com/api/timedtext?{query}&fmt={ext}");
                serde_json::json!({"ext": ext, "url": url, "name": name})
            };
            Value::from(vec![format("json3"), format("vtt")])
        };
        let mut tracks: Map<_, _> = manual
            .iter()
            .map(|code| (code.to_string(), formats(&format!("lang={code}"), code)))
            .collect();
        let chat = serde_json::json!([{"ext": "json", "url": "https://www.youtube.com/watch"}]);
        tracks.insert("live_chat".to_string(), chat);
        let automatic = serde_json::json!({
            "en-orig": formats("lang=en&kind=asr", "English (Original)"),
            "en": formats("lang=en&kind=asr", "English"),
            "it": formats("lang=en&kind=asr&tlang=it", "Italian"),
        });
        format!(
            "tplay-manual-captions {}\ntplay-automatic-captions {automatic}\nhttps://v\nhttps://a\n",
            Value::from(tracks)
        )
    }

    fn names(output: &str, language: &str) -> Vec<String> {
        let captions = listed(output, language);
        captions.into_iter().map(|caption| caption.name).collect()
    }

    #[test]
    fn test_the_best_captions_come_first() {
        let auto = "English (auto-generated)";
        let output = output(&["de", "en-GB", "pt-BR", "pt-PT"]);
        let first = |language, count| names(&output, language)[..count].to_vec();
        assert_eq!(
            names(&output, "en-US"),
            ["en-GB", auto, "de", "pt-BR", "pt-PT"]
        );
        assert_eq!(first("pt-PT", 3), ["pt-PT", "pt-BR", "en-GB"]);
        assert_eq!(first("it-IT", 3), ["en-GB", auto, "de"]);
        assert_eq!(names(&self::output(&[]), "it-IT"), [auto]);
        // Without automatic ones, what is spoken is known from yt-dlp only.
        let manual = output.lines().next().unwrap();
        let spoken = |line| names(&format!("{manual}\n{line}\nhttps://v\n"), "it-IT");
        assert_eq!(
            spoken("tplay-spoken-language pt-PT")[..2],
            ["pt-BR", "pt-PT"]
        );
        assert_eq!(spoken("tplay-spoken-language NA")[0], "de");
        // A dubbed video has automatic ones for each sound.
        let dubbed = output.replace("https://v", "tplay-spoken-language pt\nhttps://v");
        assert_eq!(names(&dubbed, "it-IT")[..3], ["pt-BR", "pt-PT", "de"]);
    }

    #[test]
    fn test_no_captions() {
        let none = "tplay-manual-captions {}\ntplay-automatic-captions NA\ntplay-spoken-language NA\nhttps://v\n";
        assert_eq!(listed(none, "en"), []);
        assert_eq!(listed("https://v\n", "en"), []);
        let urls = |output: &str| output.lines().filter(|l| !is_listing(l)).count();
        assert_eq!((urls(none), urls(&output(&["de"]))), (1, 2));
    }

    #[test]
    fn test_language_of_a_locale() {
        for (locale, language) in [
            ("it_IT.UTF-8", "it-IT"),
            ("ca_ES@valencia", "ca-ES"),
            ("de", "de"),
            ("C.UTF-8", "en"),
            ("POSIX", "en"),
            ("", "en"),
        ] {
            assert_eq!(language_of(locale), language);
        }
    }

    #[test]
    fn test_automatic_captions_come_one_at_a_time() {
        let json = br#"{"wireMagic": "pb3", "events": [
            {"tStartMs": 0, "dDurationMs": 60000, "id": 1, "wpWinPosId": 1},
            {"tStartMs": 1000, "dDurationMs": 4000, "wWinId": 1,
             "segs": [{"utf8": "never"}, {"utf8": " gonna", "tOffsetMs": 300}]},
            {"tStartMs": 2990, "dDurationMs": 2010, "wWinId": 1, "aAppend": 1, "segs": [{"utf8": "\n"}]},
            {"tStartMs": 3000, "dDurationMs": 4000, "wWinId": 1, "segs": [{"utf8": "give <3 you\u200b\nup"}]}
        ]}"#;
        let times = |automatic| -> Vec<(u128, u128, String)> {
            let cues = cues(json, automatic).unwrap().into_iter();
            cues.map(|c| (c.start.as_millis(), c.end.as_millis(), c.text))
                .collect()
        };
        let second = (3000, 7000, "give <3 you up".to_string());
        assert_eq!(
            times(true),
            [(1000, 2999, "never gonna".to_string()), second.clone()]
        );
        // Those that people wrote may overlap on purpose.
        assert_eq!(
            times(false),
            [(1000, 5000, "never gonna".to_string()), second]
        );
    }

    #[test]
    fn test_not_captions() {
        assert_eq!(cues(b"", false), None);
        assert_eq!(cues(b"<html>Sorry</html>", false), None);
        assert_eq!(cues(b"{}", true), None);
        assert_eq!(cues(br#"{"events": []}"#, true), Some(vec![]));
    }
}
