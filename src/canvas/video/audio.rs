use std::{
    io::{self, Read},
    sync::{Mutex, mpsc},
    thread,
    time::Duration,
};

use bevy::{
    audio::{ChannelCount, Decodable, SampleRate, Source},
    prelude::*,
};

use super::decoder::{MediaProcess, VideoClip, ffmpeg_input};

const CHANNELS: ChannelCount = ChannelCount::new(2).unwrap();
const SAMPLE_RATE: SampleRate = SampleRate::new(48_000).unwrap();
const CHUNK_BYTES: usize = 4096;

#[derive(Asset, TypePath)]
pub(super) struct VideoAudio(Mutex<Option<mpsc::Receiver<Vec<f32>>>>);

impl VideoAudio {
    pub(super) fn start(clip: &VideoClip, position: f64) -> io::Result<(MediaProcess, Self)> {
        let file = clip.file();
        let mut command = ffmpeg_input(file.path(), clip.decode_start(position));
        command.args([
            "-map",
            "0:a:0",
            "-af",
            "aresample=48000:first_pts=0",
            "-ac",
            "2",
            "-f",
            "f32le",
            "pipe:1",
        ]);
        let (process, mut reader) = MediaProcess::spawn(command, file)?;
        let (sender, receiver) = mpsc::sync_channel(16);
        thread::Builder::new()
            .name("board-video-audio".into())
            .spawn(move || {
                let mut bytes = [0; CHUNK_BYTES];
                loop {
                    let mut used = 0;
                    while used < bytes.len() {
                        match reader.read(&mut bytes[used..]) {
                            Ok(0) => break,
                            Ok(count) => used += count,
                            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                            Err(_) => return,
                        }
                    }
                    if used == 0 {
                        break;
                    }
                    let samples = bytes[..used]
                        .chunks_exact(4)
                        .map(|sample| f32::from_le_bytes(sample.try_into().unwrap()))
                        .collect();
                    if sender.send(samples).is_err() {
                        break;
                    }
                }
            })?;
        Ok((process, Self(Mutex::new(Some(receiver)))))
    }
}

impl Decodable for VideoAudio {
    type Decoder = PcmStream;

    fn decoder(&self) -> Self::Decoder {
        PcmStream {
            receiver: self.0.lock().unwrap().take(),
            chunk: Vec::new().into_iter(),
            silence: 0,
        }
    }
}

pub(super) struct PcmStream {
    receiver: Option<mpsc::Receiver<Vec<f32>>>,
    chunk: std::vec::IntoIter<f32>,
    silence: usize,
}

impl Iterator for PcmStream {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        if self.silence > 0 {
            self.silence -= 1;
            return Some(0.0);
        }
        if let Some(sample) = self.chunk.next() {
            return Some(sample);
        }
        match self.receiver.as_ref()?.try_recv() {
            Ok(chunk) => {
                self.chunk = chunk.into_iter();
                self.chunk.next()
            }
            Err(mpsc::TryRecvError::Disconnected) => None,
            Err(mpsc::TryRecvError::Empty) => {
                // Keep the audio callback nonblocking while FFmpeg fills the next chunk.
                self.silence = 255;
                Some(0.0)
            }
        }
    }
}

impl Source for PcmStream {
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> ChannelCount {
        CHANNELS
    }
    fn sample_rate(&self) -> SampleRate {
        SAMPLE_RATE
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}
