#[cfg(target_os = "macos")]
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use cpal::{
    FromSample, SampleFormat, SizedSample,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};

pub(super) enum Permission {
    Granted,
    #[cfg(target_os = "macos")]
    Denied,
    #[cfg(target_os = "macos")]
    Pending(mpsc::Receiver<bool>),
}

#[cfg(target_os = "macos")]
pub(super) fn permission(wake: impl Fn() + Send + 'static) -> Permission {
    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaTypeAudio};

    // AVMediaTypeAudio is the supported identifier for microphone access. AVFoundation
    // copies the completion block and may call it on a different queue.
    unsafe {
        let Some(audio) = AVMediaTypeAudio else {
            return Permission::Denied;
        };
        match AVCaptureDevice::authorizationStatusForMediaType(audio) {
            AVAuthorizationStatus::Authorized => Permission::Granted,
            AVAuthorizationStatus::NotDetermined => {
                let (response, permission) = mpsc::channel();
                let completion = RcBlock::new(move |granted: Bool| {
                    let _ = response.send(granted.as_bool());
                    wake();
                });
                AVCaptureDevice::requestAccessForMediaType_completionHandler(audio, &completion);
                Permission::Pending(permission)
            }
            _ => Permission::Denied,
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub(super) fn permission(_wake: impl Fn() + Send + 'static) -> Permission {
    Permission::Granted
}

#[derive(Default)]
struct Samples {
    mono: Vec<i16>,
    failed: bool,
    too_long: bool,
}

pub(super) struct Recorder {
    stream: cpal::Stream,
    samples: Arc<Mutex<Samples>>,
    rate: u32,
}

pub(super) struct Recording {
    samples: Vec<i16>,
    rate: u32,
}

const MIC_ERROR: &str = "Could not record from the default microphone.";

impl Recorder {
    pub(super) fn start(wake: impl Fn() + Send + 'static) -> Result<Self, &'static str> {
        let device = cpal::default_host()
            .default_input_device()
            .ok_or("No microphone found.")?;
        let supported = device.default_input_config().map_err(|_| MIC_ERROR)?;
        let config = supported.config();
        if config.channels == 0 || config.sample_rate == 0 || config.sample_rate > 384_000 {
            return Err(MIC_ERROR);
        }
        let samples = Arc::new(Mutex::new(Samples::default()));
        let input = Arc::clone(&samples);
        let on_error = move |_| {
            input.lock().unwrap().failed = true;
            wake();
        };
        let stream = match supported.sample_format() {
            SampleFormat::I8 => input_stream::<i8>(&device, &config, &samples, on_error),
            SampleFormat::I16 => input_stream::<i16>(&device, &config, &samples, on_error),
            SampleFormat::I24 => input_stream::<cpal::I24>(&device, &config, &samples, on_error),
            SampleFormat::I32 => input_stream::<i32>(&device, &config, &samples, on_error),
            SampleFormat::I64 => input_stream::<i64>(&device, &config, &samples, on_error),
            SampleFormat::U8 => input_stream::<u8>(&device, &config, &samples, on_error),
            SampleFormat::U16 => input_stream::<u16>(&device, &config, &samples, on_error),
            SampleFormat::U24 => input_stream::<cpal::U24>(&device, &config, &samples, on_error),
            SampleFormat::U32 => input_stream::<u32>(&device, &config, &samples, on_error),
            SampleFormat::U64 => input_stream::<u64>(&device, &config, &samples, on_error),
            SampleFormat::F32 => input_stream::<f32>(&device, &config, &samples, on_error),
            SampleFormat::F64 => input_stream::<f64>(&device, &config, &samples, on_error),
            _ => return Err("Unsupported microphone sample format."),
        }
        .map_err(|_| MIC_ERROR)?;
        stream.play().map_err(|_| MIC_ERROR)?;
        Ok(Self {
            stream,
            samples,
            rate: config.sample_rate,
        })
    }

    pub(super) fn failed(&self) -> bool {
        self.samples.lock().unwrap().failed
    }

    pub(super) fn stop(self) -> Result<Recording, &'static str> {
        drop(self.stream);
        let mut samples = self.samples.lock().unwrap();
        if samples.failed {
            return Err(MIC_ERROR);
        }
        if samples.too_long {
            return Err("Recording too long.");
        }
        Ok(Recording {
            samples: std::mem::take(&mut samples.mono),
            rate: self.rate,
        })
    }
}

fn input_stream<T: SizedSample>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    samples: &Arc<Mutex<Samples>>,
    on_error: impl FnMut(cpal::StreamError) + Send + 'static,
) -> Result<cpal::Stream, cpal::BuildStreamError>
where
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels);
    // At two bytes per sample this leaves room for the WAV and multipart headers
    // below the API's 25 MB limit.
    const CAPACITY: usize = 12_000_000;
    let samples = Arc::clone(samples);
    device.build_input_stream(
        config,
        move |data: &[T], _| {
            let mut captured = samples.lock().unwrap();
            let frames = data.chunks_exact(channels);
            let remaining = CAPACITY - captured.mono.len();
            captured.too_long |= frames.len() > remaining;
            captured.mono.extend(frames.take(remaining).map(|frame| {
                let mean = frame
                    .iter()
                    .map(|&value| value.to_sample::<f32>())
                    .sum::<f32>()
                    / channels as f32;
                (mean.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16
            }));
        },
        on_error,
        None,
    )
}

impl Recording {
    pub(super) fn into_wav(self) -> Option<Vec<u8>> {
        // Ignore taps and digital silence before making a paid transcription request.
        if self.samples.len() < self.rate as usize / 8 || self.samples.iter().all(|&s| s == 0) {
            return None;
        }
        let length = self.samples.len() as u32 * 2;
        let mut wav = Vec::with_capacity(length as usize + 44);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + length).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1_u16.to_le_bytes()); // Mono
        wav.extend_from_slice(&self.rate.to_le_bytes());
        wav.extend_from_slice(&(self.rate * 2).to_le_bytes());
        wav.extend_from_slice(&2_u16.to_le_bytes()); // Frame size in bytes
        wav.extend_from_slice(&16_u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&length.to_le_bytes());
        for sample in self.samples {
            wav.extend_from_slice(&sample.to_le_bytes());
        }
        Some(wav)
    }
}

#[cfg(test)]
mod tests {
    use super::Recording;

    #[test]
    fn encodes_mono_pcm_and_skips_empty_recordings() {
        assert!(
            Recording {
                samples: vec![0; 2_000],
                rate: 16_000
            }
            .into_wav()
            .is_none()
        );
        assert!(
            Recording {
                samples: vec![1; 1],
                rate: 16_000
            }
            .into_wav()
            .is_none()
        );
        let wav = Recording {
            samples: vec![0x1234; 2_000],
            rate: 16_000,
        }
        .into_wav()
        .unwrap();
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[4..8], &4036_u32.to_le_bytes());
        assert_eq!(&wav[20..24], &[1, 0, 1, 0]);
        assert_eq!(&wav[24..28], &16_000_u32.to_le_bytes());
        assert_eq!(&wav[36..44], &[b'd', b'a', b't', b'a', 160, 15, 0, 0]);
        assert_eq!(&wav[44..46], &[0x34, 0x12]);
    }
}
