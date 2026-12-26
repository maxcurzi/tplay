//! The `pipeline` module contains the necessary components for processing images and creating ASCII art animations.
//!
//! It consists of the following sub-modules:
//! - `char_maps`: Provides character lookup tables used for converting image pixels to ASCII characters.
//! - `frames`: Defines a `Frame` struct and related functionality for representing individual frames in an ASCII animation.
//! - `image_pipeline`: Contains a pipeline for processing images, resizing them, and converting them to ASCII art.
//! - `music`: Draws something for media that is only sound: its cover, or bars that follow it.
//! - `piped`: Keeps what comes through a pipe, so that it can be played while it arrives.
//! - `pure`: Pure-Rust I/O, demuxers, video codecs, YUV conversion, and Linux V4L2 webcam capture.
//! - `runner`: Implements the main functionality for running the ASCII animation, including frame rate control and output.
pub mod char_maps;
#[cfg(feature = "ffmpeg")]
pub mod ffmpeg_video;
pub mod frames;
pub mod image_pipeline;
pub mod music;
pub mod piped;
pub mod pure;
pub mod runner;
pub mod video_decoder;
