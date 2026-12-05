use std::{
    io::{self, Cursor, Read},
    time::{Duration, Instant},
};

use bevy::prelude::*;
use image::{AnimationDecoder, ImageDecoder, Limits, RgbaImage, codecs::gif::GifDecoder};

use super::image_from_rgba;

pub(super) const MAX_GIF_BYTES: usize = 64 * 1024 * 1024;
const MAX_FRAME_BYTES: u64 = 128 * 1024 * 1024;
const MAX_FRAMES: usize = 4096;

pub(in crate::canvas) struct GifAnimation {
    frames: Vec<GifFrame>,
}

struct GifFrame {
    pixels: RgbaImage,
    end_ms: u64,
}

impl GifAnimation {
    pub(in crate::canvas) fn decode(bytes: &[u8], max_size: u32) -> image::ImageResult<Self> {
        if bytes.len() > MAX_GIF_BYTES {
            return Err(too_large().into());
        }

        let mut decoder = GifDecoder::new(Cursor::new(bytes))?;
        let mut limits = Limits::default();
        limits.max_image_width = Some(max_size);
        limits.max_image_height = Some(max_size);
        limits.max_alloc = Some(MAX_FRAME_BYTES);
        decoder.set_limits(limits)?;
        let frame_size = decoder.total_bytes();
        if frame_size == 0 || frame_size > MAX_FRAME_BYTES {
            return Err(too_large().into());
        }
        let mut remaining = MAX_FRAME_BYTES;
        let mut frames = Vec::new();
        let mut end_ms = 0;
        for frame in decoder.into_frames() {
            remaining = remaining
                .checked_sub(frame_size)
                .filter(|_| frames.len() < MAX_FRAMES)
                .ok_or_else(too_large)?;
            let frame = frame?;
            let (numerator, denominator) = frame.delay().numer_denom_ms();
            let delay_ms = u64::from(numerator) / u64::from(denominator);
            end_ms += if delay_ms == 0 { 100 } else { delay_ms };
            frames.push(GifFrame {
                pixels: frame.into_buffer(),
                end_ms,
            });
        }
        if frames.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "GIF has no frames").into());
        }
        Ok(Self { frames })
    }

    pub(in crate::canvas) fn size(&self) -> UVec2 {
        let (width, height) = self.frames[0].pixels.dimensions();
        UVec2::new(width, height)
    }

    pub(in crate::canvas) fn first_image(&self) -> Image {
        image_from_rgba(self.frames[0].pixels.clone())
    }

    pub(in crate::canvas) fn pixels(&self, frame: usize) -> &[u8] {
        self.frames[frame].pixels.as_raw()
    }

    pub(in crate::canvas) fn frame_at(
        &self,
        start: Instant,
        now: Instant,
    ) -> (usize, Option<Instant>) {
        if self.frames.len() == 1 {
            return (0, None);
        }

        let duration_ms = self.frames.last().unwrap().end_ms;
        let elapsed = now.saturating_duration_since(start);
        let phase_ms = (elapsed.as_millis() % u128::from(duration_ms)) as u64;
        let frame = self
            .frames
            .partition_point(|frame| frame.end_ms <= phase_ms);
        let remaining = Duration::from_millis(self.frames[frame].end_ms - phase_ms)
            - Duration::from_nanos(u64::from(elapsed.subsec_nanos() % 1_000_000));
        (frame, Some(now + remaining))
    }
}

pub(in crate::canvas) fn read_gif_bytes(reader: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_GIF_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_GIF_BYTES {
        return Err(too_large());
    }
    Ok(bytes)
}

fn too_large() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "GIF exceeds the animation size limit",
    )
}

#[cfg(test)]
pub(in crate::canvas) fn test_gif() -> Vec<u8> {
    use image::{Delay, Frame, Rgba, codecs::gif::GifEncoder};

    let mut bytes = Vec::new();
    let frames = [[255, 0, 0, 255], [0, 255, 0, 255]]
        .into_iter()
        .zip([40, 110])
        .map(|(pixel, delay)| {
            Frame::from_parts(
                RgbaImage::from_pixel(2, 1, Rgba(pixel)),
                0,
                0,
                Delay::from_numer_denom_ms(delay, 1),
            )
        });
    GifEncoder::new(&mut bytes).encode_frames(frames).unwrap();
    bytes
}
