use std::io::{self, Read};

use bevy::prelude::Image;
use image::{Rgba, RgbaImage};

use super::decoder::{MediaFile, MediaProcess, ffmpeg_input};
use crate::canvas::images::image_from_rgba;

// The bars span the same horizontal range as the timeline at the default scale.
const WIDTH: u32 = 384;
const HEIGHT: u32 = 88;
const MARGIN: u32 = 32;
const PITCH: u32 = 4;
const BARS: usize = ((WIDTH - 2 * MARGIN) / PITCH) as usize;
const SAMPLE_RATE: u32 = 12_000;

pub(super) fn decode(file: MediaFile, duration: f64, max_size: u32) -> io::Result<Image> {
    if max_size < WIDTH {
        return Err(io::Error::other(
            "Audio preview exceeds the texture size limit",
        ));
    }
    let mut command = ffmpeg_input(file.path(), 0.0);
    command.args([
        "-map",
        "0:a:0",
        "-ac",
        "2",
        "-ar",
        &SAMPLE_RATE.to_string(),
        "-f",
        "s16le",
        "pipe:1",
    ]);
    let (mut process, mut reader) = MediaProcess::spawn(command, file)?;
    // Keep only each interval's peak, even for recordings several hours long.
    let mut peaks = [0u16; BARS];
    let mut buffer = Vec::with_capacity(32 * 1024);
    let mut frame = 0u64;
    let frames_per_bar = duration * f64::from(SAMPLE_RATE) / BARS as f64;
    loop {
        buffer.clear();
        if reader.by_ref().take(32 * 1024).read_to_end(&mut buffer)? == 0 {
            break;
        }
        for &[l0, l1, r0, r1] in buffer.as_chunks::<4>().0 {
            let left = i16::from_le_bytes([l0, l1]).unsigned_abs();
            let right = i16::from_le_bytes([r0, r1]).unsigned_abs();
            let index = ((frame as f64 / frames_per_bar) as usize).min(BARS - 1);
            peaks[index] = peaks[index].max(left).max(right);
            frame += 1;
        }
    }
    if frame == 0 || !process.succeeded()? {
        return Err(io::Error::other("FFmpeg could not decode the audio track"));
    }

    let mut pixels = RgbaImage::from_pixel(WIDTH, HEIGHT, Rgba([42, 42, 42, 255]));
    let max = f32::from(peaks.iter().copied().max().unwrap().max(1));
    for (index, peak) in peaks.into_iter().enumerate() {
        let level = (f32::from(peak) / max).sqrt();
        let half = (level * 32.0).round().max(1.0) as u32;
        let x = MARGIN + index as u32 * PITCH + 1;
        for y in HEIGHT / 2 - half..HEIGHT / 2 + half {
            for column in x..x + 2 {
                pixels.put_pixel(column, y, Rgba([222, 222, 222, 255]));
            }
        }
    }
    Ok(image_from_rgba(pixels))
}
