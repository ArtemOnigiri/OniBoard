use std::{
    io::{self, Read},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use bevy::{
    audio::{ChannelCount, Decodable, SampleRate, Source, Volume},
    ecs::system::SystemParam,
    prelude::*,
};

use super::decoder::{MediaClip, MediaProcess, ffmpeg_input};

const CHANNELS: ChannelCount = ChannelCount::new(2).unwrap();
const SAMPLE_RATE: SampleRate = SampleRate::new(48_000).unwrap();
const CHUNK_BYTES: usize = 4096;

#[derive(SystemParam)]
pub(super) struct AudioOutput<'w, 's> {
    pub assets: ResMut<'w, Assets<StreamAudio>>,
    speakers: Query<
        'w,
        's,
        (
            &'static mut PlaybackSettings,
            Option<&'static mut AudioSink>,
        ),
    >,
    global: Option<Res<'w, GlobalVolume>>,
}

impl AudioOutput<'_, '_> {
    // Bevy attaches the sink in PostUpdate unless there is no audio device.
    pub(super) fn unavailable(&self, speaker: Entity) -> bool {
        self.global.is_some() && !matches!(self.speakers.get(speaker), Ok((_, Some(_))))
    }

    pub(super) fn set_volume(&mut self, speaker: Entity, level: f32, commands: &mut Commands) {
        let volume = Volume::Linear(level);
        if let Ok((mut settings, sink)) = self.speakers.get_mut(speaker) {
            if settings.volume != volume {
                settings.volume = volume;
                if let Some(mut sink) = sink {
                    let global = self
                        .global
                        .as_deref()
                        .map_or(Volume::default(), |global| global.volume);
                    sink.set_volume(volume * global);
                }
            }
        } else if level != 1.0 {
            commands
                .entity(speaker)
                .insert(PlaybackSettings::ONCE.with_volume(volume));
        }
    }
}

#[derive(Asset, TypePath)]
pub(super) struct StreamAudio {
    receiver: Mutex<Option<mpsc::Receiver<Vec<f32>>>>,
    consumed: Arc<AtomicU64>,
}

pub(super) struct AudioTrack {
    _process: MediaProcess,
    pub source: Option<StreamAudio>,
    start: f64,
    consumed: Arc<AtomicU64>,
}

const FINISHED: u64 = u64::MAX;

impl AudioTrack {
    // Count samples consumed by the audio output, excluding silence during buffering.
    pub(super) fn position(&self) -> Option<f64> {
        let consumed = self.consumed.load(Ordering::Relaxed);
        let rate = f64::from(SAMPLE_RATE.get()) * f64::from(CHANNELS.get());
        (consumed != FINISHED).then(|| self.start + consumed as f64 / rate)
    }

    pub(super) fn start(clip: &MediaClip, position: f64) -> io::Result<Self> {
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
            .name("board-media-audio".into())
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
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|&sample| f32::from_le_bytes(sample))
                        .collect();
                    if sender.send(samples).is_err() {
                        break;
                    }
                }
            })?;
        let consumed = Arc::new(AtomicU64::new(0));
        Ok(Self {
            _process: process,
            source: Some(StreamAudio {
                receiver: Mutex::new(Some(receiver)),
                consumed: Arc::clone(&consumed),
            }),
            start: position,
            consumed,
        })
    }
}

impl Decodable for StreamAudio {
    type Decoder = PcmStream;

    fn decoder(&self) -> Self::Decoder {
        PcmStream {
            receiver: self.receiver.lock().unwrap().take(),
            consumed: Arc::clone(&self.consumed),
            chunk_len: 0,
            chunk: Vec::new().into_iter(),
            silence: 0,
        }
    }
}

pub(super) struct PcmStream {
    receiver: Option<mpsc::Receiver<Vec<f32>>>,
    chunk: std::vec::IntoIter<f32>,
    silence: usize,
    consumed: Arc<AtomicU64>,
    chunk_len: u64,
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
        if self.chunk_len != 0 {
            self.consumed.fetch_add(self.chunk_len, Ordering::Relaxed);
            self.chunk_len = 0;
        }
        match self.receiver.as_ref()?.try_recv() {
            Ok(chunk) => {
                self.chunk_len = chunk.len() as u64;
                self.chunk = chunk.into_iter();
                self.chunk.next()
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.consumed.store(FINISHED, Ordering::Relaxed);
                None
            }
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
