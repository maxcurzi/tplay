//! This module provides a function to download a video from a given URL.
//!
//! The main function `download_video` uses the `yt-dlp` tool to download a video
//! from a given URL and stores it in a temporary file.
//! The function returns a temporary file path to the downloaded video.
//! The temporary file is deleted when the file is closed.
//! The temporary file is created in a temporary directory (OS dependent).
use super::captions::{self, Caption};
use crate::common::{errors::MyError, sync::Cancel};
use std::fs::File;
use std::io::{ErrorKind, Read, Seek};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tempfile::{self, TempPath};

/// Direct URLs for a YouTube video, as returned by `yt-dlp -g`.
///
/// YouTube rarely offers pre-muxed formats above 360p, so the video and audio
/// tracks usually live at separate URLs. The video decoder opens `video` while
/// the audio player opens `audio`, so there is no need to download and mux
/// anything up front.
pub struct StreamUrls {
    /// URL of the video track (or of a muxed stream, when one is available).
    pub video: String,
    /// URL of the separate audio track, if the selected format is not muxed.
    pub audio: Option<String>,
}

/// Format selection for streaming playback.
///
/// Prefers a 720p H.264 track (cheapest to decode, and far more resolution than
/// a terminal can show) and falls back progressively so that videos without a
/// matching format still stream instead of being downloaded in full.
const STREAM_FORMAT: &str =
    "bv*[height<=?720][vcodec^=avc1]+ba/b[height<=?720]/bv*[height<=?720]+ba/bv*+ba/b";

/// Extracts direct streaming URLs from a YouTube video using `yt-dlp -g`.
///
/// Returns URLs that can be passed straight to FFmpeg without downloading
/// the entire video first, and the captions that the video has.
///
/// # Arguments
///
/// * `url` - The YouTube URL.
/// * `browser` - The browser to use for cookie extraction, if configured.
///
/// # Returns
///
/// * `Ok((StreamUrls, Vec<Caption>))` - The direct streaming URLs, and the captions.
/// * `Err(MyError)` - An error if URL extraction fails.
pub fn get_streaming_url(
    url: &str,
    browser: Option<&str>,
    cancel: &Cancel,
) -> Result<(StreamUrls, Vec<Caption>), MyError> {
    let mut stdout = tempfile::tempfile()?;
    let [manual, automatic, spoken] = captions::YT_DLP_PRINTS;
    let arguments = [
        "-g",
        "-f",
        STREAM_FORMAT,
        "--print",
        manual,
        "--print",
        automatic,
        "--print",
        spoken,
        url,
    ];
    let (status, stderr) = yt_dlp(&arguments, browser, &stdout, cancel)?;
    if !status.success() {
        return Err(MyError::Application(format!(
            "yt-dlp failed to extract URL: {}",
            reason(&stderr)
        )));
    }

    let stdout = read_back(&mut stdout)?;
    let captions = captions::listed(&stdout, &captions::viewers_language());
    // With a `video+audio` selection yt-dlp prints the video URL first, then
    // the audio URL. A muxed selection prints a single line.
    let mut urls = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !captions::is_listing(l));

    match urls.next() {
        Some(video) => Ok((
            StreamUrls {
                video: video.to_string(),
                audio: urls.next().map(str::to_string),
            },
            captions,
        )),
        None => Err(MyError::Application(
            "yt-dlp returned empty URL".to_string(),
        )),
    }
}

/// Downloads a video from the given URL using `yt-dlp` and saves it to a temporary file.
///
/// # Arguments
///
/// * `url` - The URL of the video to download.
///
/// # Returns
///
/// * `Ok(TempPath)` - The path to the downloaded temporary video file.
/// * `Err(MyError)` - An error if the video download fails or if `yt-dlp` is not installed.
///
/// # Errors
///
/// This function can return an error in the following situations:
///
/// * `yt-dlp` is not installed on the system.
/// * The video download fails for any reason.
/// * There is an issue with creating or writing to the temporary file.
pub fn download_video(
    url: &str,
    browser: Option<&str>,
    cancel: &Cancel,
) -> Result<TempPath, MyError> {
    // Create a temporary file in the current working directory with the prefix "my_temp_file_" and the suffix ".mp4"
    let temp_file = tempfile::Builder::new()
        .prefix("my_temp_file_")
        .suffix(".webm")
        .tempfile()?;

    let arguments = [url, "-o", "-"];
    let (status, stderr) = yt_dlp(&arguments, browser, temp_file.as_file(), cancel)?;

    if status.success() {
        // Flush the buffer to ensure that all the data is written to disk
        temp_file
            .as_file()
            .sync_all()
            .map_err(|e| MyError::Application(e.to_string()))?;

        // Get the path to the temporary file
        let temp_file_path = temp_file.into_temp_path();

        Ok(temp_file_path)
    } else {
        Err(MyError::Application(format!(
            "can't open this YouTube video.\nyt-dlp says: {}\n{}",
            reason(&stderr),
            advice(
                &stderr,
                version(cancel).as_deref(),
                days_since_1970(),
                getter().as_deref()
            )
        )))
    }
}

/// Runs yt-dlp with the cookies of `browser`, or without them when it can't read
/// them: most videos need none. (See `run` for the rest.)
fn yt_dlp(
    arguments: &[&str],
    browser: Option<&str>,
    stdout: &File,
    cancel: &Cancel,
) -> Result<(ExitStatus, String), MyError> {
    let command = || {
        let mut command = Command::new("yt-dlp");
        command.args(arguments);
        command
    };
    if let Some(browser) = browser {
        let mut command = command();
        command.args(["--cookies-from-browser", browser]);
        let (status, stderr) = run(&mut command, stdout.try_clone()?, cancel)?;
        if status.success() || !cookies_failed(&stderr) {
            return Ok((status, stderr));
        }
    }
    run(&mut command(), stdout.try_clone()?, cancel)
}

/// Whether yt-dlp gave up because it couldn't read the browser's cookies.
fn cookies_failed(stderr: &str) -> bool {
    let reason = reason(stderr).to_lowercase();
    !reason.contains(UNKNOWN_BROWSER) && (reason.contains("cookie") || reason.contains("decrypt"))
}

const INSTALLATION: &str = "https://github.com/yt-dlp/yt-dlp/wiki/Installation";

/// In yt-dlp's error for a browser that it has never heard of.
const UNKNOWN_BROWSER: &str = "unsupported browser";

/// Why yt-dlp failed, out of all that it wrote to stderr: its last error, without
/// the advice about its own options.
fn reason(stderr: &str) -> &str {
    let lines = || stderr.lines().map(str::trim).filter(|l| !l.is_empty());
    let line = lines()
        .filter_map(|line| line.strip_prefix("ERROR: "))
        .next_back()
        .or_else(|| lines().next_back())
        .unwrap_or("nothing");
    ["; please report this issue", " Use --"]
        .iter()
        .fold(line, |line, tail| line.split(tail).next().unwrap_or(line))
}

/// How to get yt-dlp and Deno with the script that is in the Windows zip, if this
/// is the tplay from there.
fn getter() -> Option<String> {
    const SCRIPT: &str = "get-youtube.cmd";
    let program = std::env::current_exe().ok()?;
    let folder = program.parent()?;
    let there = folder.join(SCRIPT).is_file();
    there.then(|| format!("run {SCRIPT} in {}", folder.display()))
}

/// What the user can do about it. `version` is yt-dlp's, which is its date;
/// `getter` is from the function of that name.
fn advice(stderr: &str, version: Option<&str>, today: u64, getter: Option<&str>) -> String {
    /// yt-dlp itself starts to warn at this age.
    const OLD: u64 = 90;
    /// (It refuses when a package manager installed it, and those are often behind.)
    const UPDATE: &str = "yt-dlp -U\n\
                          If that refuses, get the current one: \
                          https://github.com/yt-dlp/yt-dlp/wiki/Installation";

    let update = getter.unwrap_or(UPDATE);
    let reason = reason(stderr).to_lowercase();
    if reason.contains(UNKNOWN_BROWSER) {
        return "Name another browser with -b, or none: -b none".to_string();
    }
    if let Some(version) = version
        && let Some(date) = days(version)
        && today.saturating_sub(date) > OLD
    {
        return format!(
            "Your yt-dlp is from {version}, probably too old for YouTube. Update it: {update}"
        );
    }
    if reason.contains("sign in") {
        return "Name a browser that is signed in to YouTube, such as: -b chrome".to_string();
    }
    if stderr.contains("JavaScript runtime") {
        let install = getter.unwrap_or("https://deno.com");
        return format!("yt-dlp needs Deno for YouTube. Install it: {install}");
    }
    format!("If other videos fail too, update yt-dlp: {update}")
}

/// yt-dlp's version, such as `2026.12.12`.
fn version(cancel: &Cancel) -> Option<String> {
    let mut stdout = tempfile::tempfile().ok()?;
    let mut command = Command::new("yt-dlp");
    let (status, _) = run(command.arg("--version"), stdout.try_clone().ok()?, cancel).ok()?;
    let version = read_back(&mut stdout).ok()?;
    status.success().then(|| version.trim().to_string())
}

/// The days from 1970 to a version of yt-dlp, give or take a few.
fn days(version: &str) -> Option<u64> {
    let mut parts = version.split('.').map(|part| part.parse::<u64>().ok());
    let (year, month, day) = (parts.next()??, parts.next()??, parts.next()??);
    Some(year.checked_sub(1970)? * 1461 / 4 + month.checked_sub(1)? * 61 / 2 + day)
}

fn days_since_1970() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |now| now.as_secs() / 86400)
}

/// Runs yt-dlp to its end, with its output going to `stdout`; returns how it
/// ended and what it wrote to stderr. When `cancel` is set, kills it instead.
fn run(
    command: &mut Command,
    stdout: File,
    cancel: &Cancel,
) -> Result<(ExitStatus, String), MyError> {
    if cancel.is_cancelled() {
        return Err(MyError::Application("stopped".to_string()));
    }
    // To files rather than pipes: nobody has to read them while it runs.
    let mut stderr = tempfile::tempfile()?;
    command
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr.try_clone()?);
    // Its own process group, so that the ffmpeg it may start goes with it.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(command, 0);
    let mut child = command.spawn().map_err(|e| match e.kind() {
        ErrorKind::NotFound => MyError::Application(format!(
            "YouTube links need yt-dlp, which is not installed.\nGet it: {}",
            getter().as_deref().unwrap_or(INSTALLATION)
        )),
        _ => MyError::Application(format!("Failed to run yt-dlp: {e}")),
    })?;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok((status, read_back(&mut stderr)?));
        }
        if cancel.is_cancelled() {
            kill(&mut child);
            return Err(MyError::Application("stopped".to_string()));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Kills a process started by `run`, and whatever it started.
fn kill(child: &mut Child) {
    // SAFETY: a plain system call; the group is the child's own, and the child
    // hasn't been waited for yet, so its id can't have been reused.
    #[cfg(unix)]
    unsafe {
        libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
    }
    #[cfg(windows)]
    let _ = Command::new("taskkill")
        .args(["/T", "/F", "/PID", &child.id().to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
    let _ = child.wait();
}

/// What a process wrote to `file`.
fn read_back(file: &mut File) -> Result<String, MyError> {
    let mut bytes = Vec::new();
    file.rewind()?;
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod advice_tests {
    use super::*;

    const TODAY: u64 = 20_814; // 2026-12-27
    const FORMAT: &str = "\
[youtube] x: Downloading webpage
WARNING: [youtube] YouTube said: ERROR - Precondition check failed.
WARNING: [youtube] Unable to download API page: HTTP Error 400: Bad Request; please report this
ERROR: [youtube] x: Requested format is not available. Use --list-formats for a list of formats
";

    #[test]
    fn test_reason_is_the_error_alone() {
        assert_eq!(
            reason(FORMAT),
            "[youtube] x: Requested format is not available."
        );
        assert_eq!(
            reason("ERROR: no signature; please report this issue on x"),
            "no signature"
        );
        assert_eq!(reason("Traceback\nKeyError: 1\n"), "KeyError: 1");
        assert_eq!(reason(""), "nothing");
    }

    #[test]
    fn test_advice_fits_the_cause() {
        let advice = |stderr, version| advice(stderr, version, TODAY, None);
        assert!(advice(FORMAT, Some("2023.03.04")).contains("from 2023.03.04, probably too old"));
        for version in [
            Some("2026.12.12"),
            Some("2026.12.12.232323"),
            Some("?"),
            None,
        ] {
            assert!(advice(FORMAT, version).starts_with("If other videos fail too"));
        }
        let no_deno = format!("WARNING: No supported JavaScript runtime could be found.\n{FORMAT}");
        assert!(advice(&no_deno, Some("2026.12.12")).contains("Deno"));
        let getter = Some("run get-youtube.cmd in C:\\tplay");
        for (stderr, version) in [(FORMAT, "2023.03.04"), (&no_deno, "2026.12.12")] {
            let advice = super::advice(stderr, Some(version), TODAY, getter);
            assert!(advice.ends_with(": run get-youtube.cmd in C:\\tplay"));
        }
        let sign_in = "ERROR: [youtube] x: Sign in. Use --cookies-from-browser or --cookies";
        assert!(advice(sign_in, Some("2026.12.12")).contains("-b chrome"));
        assert!(advice(UNKNOWN, Some("2023.03.04")).contains("-b none"));
    }

    const UNKNOWN: &str = "yt-dlp: error: unsupported browser specified for cookies: \"x\"";

    #[test]
    fn test_only_unreadable_cookies_are_done_without() {
        assert!(cookies_failed(
            "Extracting cookies from firefox\nERROR: could not find firefox cookies database in 'x'"
        ));
        assert!(cookies_failed("ERROR: Failed to decrypt with DPAPI"));
        // Here the cookies are only yt-dlp's own advice.
        assert!(!cookies_failed("ERROR: x: Sign in. Use --cookies"));
        assert!(!cookies_failed(UNKNOWN));
        assert!(!cookies_failed(FORMAT));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Instant;

    fn sh(script: &str, cancel: &Cancel) -> (Result<(ExitStatus, String), MyError>, String) {
        let mut out = tempfile::tempfile().unwrap();
        let mut command = Command::new("sh");
        let result = run(
            command.arg("-c").arg(script),
            out.try_clone().unwrap(),
            cancel,
        );
        (result, read_back(&mut out).unwrap())
    }

    #[test]
    fn test_run_collects_output_and_status() {
        let (result, out) = sh("echo url; echo oops >&2; exit 3", &Cancel::default());
        let (status, err) = result.unwrap();
        assert_eq!(
            (status.code(), err.as_str(), out.as_str()),
            (Some(3), "oops\n", "url\n")
        );
    }

    #[test]
    fn test_run_is_killed_when_cancelled() {
        let cancel = Cancel::default();
        let canceller = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            canceller.cancel();
        });
        let started = Instant::now();
        // The inner sleep stands for the ffmpeg that yt-dlp starts.
        let (result, _) = sh("sleep 20 & wait", &cancel);
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
