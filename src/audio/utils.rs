//! This module contains utilities for working with audio files. It uses the
//! `ffmpeg` command line tool to extract the audio from the video file, and
//! convert it to mp3 format.
//! The `extract_audio` function uses the `ffmpeg` command line tool to extract
//! the audio stream from the video file, and convert it to mp3 format.
use std::path::PathBuf;
use std::process::{Command, Stdio};
use tempfile::NamedTempFile;

pub fn extract_audio(input_path: &str) -> std::io::Result<NamedTempFile> {
    let output_temp = tempfile::Builder::new()
        .prefix("my_temp_file_")
        .suffix(".mp3")
        .tempfile()?;
    let output_path: PathBuf = output_temp.path().to_path_buf();

    let status = Command::new("ffmpeg")
        // The screen and the keyboard are in use.
        .arg("-nostdin")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .arg("-i")
        .arg(input_path)
        .arg("-vn") // Disable video
        .arg("-acodec")
        .arg("mp3") // Use the mp3 codec
        .arg("-y") // Overwrite output file if it exists
        .arg(&output_path)
        .status()?;

    if status.success() {
        Ok(output_temp)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            "Failed to extract audio track",
        ))
    }
}
