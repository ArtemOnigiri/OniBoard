use std::{
    env,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Child, ChildStdout, Command, Stdio},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, Thread},
    time::{Duration, Instant},
};

use bevy::{
    asset::RenderAssetUsages,
    prelude::*,
    render::render_resource::{Extent3d, TextureDimension, TextureFormat},
};
use serde::Deserialize;
use uuid::Uuid;

const MEDIA_CONTAINERS: &str =
    "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm,avi,mpegts,mpeg,flv,ogg,mp3,wav,aac,flac,aiff,caf,asf";
const MAX_VIDEO_EDGE: u32 = 1280;
/// Samples quieter than -60 dBFS are treated as silence, so encoder noise in an empty track
/// does not count as sound.
const SILENCE_LEVEL: i16 = 33;

pub(in crate::canvas) const AUDIO: &str = "assets/audio";
pub(in crate::canvas) const VIDEOS: &str = "assets/video";

// Apps opened from Finder or the Dock get only /usr/bin:/bin:/usr/sbin:/sbin in PATH,
// so FFmpeg installed by Homebrew or MacPorts is looked up in their directories too.
#[cfg(target_os = "macos")]
const MEDIA_TOOL_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin"];
#[cfg(not(target_os = "macos"))]
const MEDIA_TOOL_DIRS: &[&str] = &[];

#[derive(Clone, Copy)]
enum MediaTool {
    Ffmpeg,
    Ffprobe,
}

impl MediaTool {
    fn name(self) -> &'static str {
        match self {
            Self::Ffmpeg => "ffmpeg",
            Self::Ffprobe => "ffprobe",
        }
    }

    fn command(self) -> Command {
        static FFMPEG: OnceLock<PathBuf> = OnceLock::new();
        static FFPROBE: OnceLock<PathBuf> = OnceLock::new();
        let path = match self {
            Self::Ffmpeg => &FFMPEG,
            Self::Ffprobe => &FFPROBE,
        };
        Command::new(path.get_or_init(|| self.find()))
    }

    // Falls back to the bare name, so a missing tool still fails with "not found".
    fn find(self) -> PathBuf {
        let file_name = format!("{}{}", self.name(), env::consts::EXE_SUFFIX);
        let search_path = env::var_os("PATH").unwrap_or_default();
        env::split_paths(&search_path)
            .chain(MEDIA_TOOL_DIRS.iter().map(PathBuf::from))
            .map(|directory| directory.join(&file_name))
            .find(|path| path.is_file())
            .unwrap_or_else(|| PathBuf::from(self.name()))
    }
}

pub(in crate::canvas) fn video_extension(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?;
    [
        "mp4", "mov", "m4v", "webm", "mkv", "avi", "mts", "m2ts", "mpg", "mpeg", "flv", "ogv",
    ]
    .into_iter()
    .find(|known| extension.eq_ignore_ascii_case(known))
}

pub(in crate::canvas) fn audio_extension(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?;
    [
        "mp3", "wav", "wave", "m4a", "m4b", "aac", "flac", "ogg", "oga", "opus", "aif", "aiff",
        "caf", "wma", "weba",
    ]
    .into_iter()
    .find(|known| extension.eq_ignore_ascii_case(known))
}

pub(in crate::canvas) fn clip_extension(path: &Path) -> Option<&'static str> {
    video_extension(path).or_else(|| audio_extension(path))
}

pub(in crate::canvas) fn is_audio(asset: &str) -> bool {
    asset
        .strip_prefix(AUDIO)
        .is_some_and(|name| name.starts_with('/'))
}

pub(in crate::canvas) fn is_clip(asset: &str) -> bool {
    is_video(asset) || is_audio(asset)
}

pub(in crate::canvas) fn is_video(asset: &str) -> bool {
    asset
        .strip_prefix(VIDEOS)
        .is_some_and(|name| name.starts_with('/'))
}

#[derive(Clone)]
pub(super) enum MediaFile {
    Staged(Arc<StagedMedia>),
    Saved(PathBuf),
}

impl MediaFile {
    fn stage(path: &Path, extension: &str) -> io::Result<Self> {
        let location = std::env::temp_dir().join(format!("board-{}.{extension}", Uuid::new_v4()));
        let mut source = File::open(path)?;
        let mut target = File::create_new(&location)?;
        let staged = Arc::new(StagedMedia(location));
        let copied = io::copy(&mut source, &mut target);
        drop(target);
        copied?;
        Ok(Self::Staged(staged))
    }

    pub(super) fn path(&self) -> &Path {
        match self {
            Self::Staged(staged) => &staged.0,
            Self::Saved(path) => path,
        }
    }
}

pub(super) struct StagedMedia(PathBuf);

impl Drop for StagedMedia {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(in crate::canvas) struct MediaClip {
    file: Mutex<MediaFile>,
    pub(super) video: Option<VideoTrack>,
    pub(super) duration: f64,
    pub(super) has_audio: bool,
}

pub(super) struct VideoTrack {
    size: UVec2,
    frame_rate: f64,
}

#[derive(Clone)]
pub(in crate::canvas) struct MediaPreview {
    pub clip: Arc<MediaClip>,
    pub poster: Arc<Image>,
}

impl MediaPreview {
    pub(in crate::canvas) fn import(
        path: &Path,
        extension: &str,
        max_size: u32,
    ) -> io::Result<Self> {
        if !fs::metadata(path)?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected a regular media file",
            ));
        }
        Self::read(MediaFile::stage(path, extension)?, max_size, None)
    }

    pub(in crate::canvas) fn restore(
        path: PathBuf,
        max_size: u32,
        waveform: Option<Image>,
    ) -> io::Result<Self> {
        Self::read(MediaFile::Saved(path), max_size, waveform)
    }

    fn read(file: MediaFile, max_size: u32, waveform: Option<Image>) -> io::Result<Self> {
        let info = probe(file.path())?;
        let audio = info
            .streams
            .iter()
            .find(|stream| stream.codec_type == "audio");
        let (video, duration, poster) = if audio_extension(file.path()).is_some() {
            // Album artwork is an attached picture, not a video to play.
            let stream = audio.ok_or_else(|| io::Error::other("No audio stream found"))?;
            let duration = info.duration(stream)?;
            let poster = match waveform {
                Some(image) => image,
                None => super::waveform::decode(file.clone(), duration, max_size)?,
            };
            (None, duration, poster)
        } else {
            let stream = info
                .streams
                .iter()
                .find(|stream| stream.codec_type == "video" && stream.disposition.attached_pic == 0)
                .ok_or_else(|| io::Error::other("No video stream found"))?;
            let duration = info.duration(stream)?;
            let track = VideoTrack::new(stream, max_size)?;
            let pixels =
                checked_output(track.video_command(file.path(), 0.0, true, false), "ffmpeg")?;
            if pixels.len() != track.size.x as usize * track.size.y as usize * 4 {
                return Err(io::Error::other(
                    "FFmpeg could not decode the first video frame",
                ));
            }
            let poster = track.image(pixels);
            (Some(track), duration, poster)
        };
        Ok(Self {
            poster: Arc::new(poster),
            clip: Arc::new(MediaClip {
                file: Mutex::new(file),
                video,
                duration,
                has_audio: audio.is_some(),
            }),
        })
    }
}

impl MediaClip {
    pub(in crate::canvas) fn copy_to(&self, target: &mut File) -> io::Result<()> {
        let file = self.file();
        io::copy(&mut File::open(file.path())?, target)?;
        Ok(())
    }

    pub(in crate::canvas) fn audio_only(&self) -> bool {
        self.video.is_none()
    }

    /// Whether the audio track that playback uses has anything audible. Stops decoding at the
    /// first audible sample; a track that cannot be decoded counts as sound.
    pub(in crate::canvas) fn has_sound(&self) -> bool {
        if !self.has_audio {
            return false;
        }
        let file = self.file();
        let mut command = ffmpeg_input(file.path(), 0.0);
        command.args([
            "-map",
            "0:a:0",
            "-f",
            "s16le",
            "-acodec",
            "pcm_s16le",
            "pipe:1",
        ]);
        let Ok((_process, mut reader)) = MediaProcess::spawn(command, file) else {
            return true;
        };
        let mut bytes = vec![0; 64 * 1024];
        let mut decoded = false;
        // A read can end inside a sample: its first byte waits at the front of the buffer.
        let mut carried = 0;
        loop {
            let count = match reader.read(&mut bytes[carried..]) {
                Ok(0) => return !decoded,
                Ok(count) => carried + count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return true,
            };
            decoded = true;
            let (samples, rest) = bytes[..count].as_chunks::<2>();
            if samples.iter().any(|&sample| {
                i16::from_le_bytes(sample).unsigned_abs() >= SILENCE_LEVEL.unsigned_abs()
            }) {
                return true;
            }
            carried = rest.len();
            bytes.copy_within(count - carried..count, 0);
        }
    }

    pub(in crate::canvas) fn mark_saved(&self, path: PathBuf) {
        *self.file.lock().unwrap() = MediaFile::Saved(path);
    }

    pub(super) fn file(&self) -> MediaFile {
        self.file.lock().unwrap().clone()
    }

    pub(super) fn decode_start(&self, position: f64) -> f64 {
        // A seek at the end still needs a timestamp before the final frame.
        self.video.as_ref().map_or(position, |track| {
            position.min((self.duration - 1.0 / track.frame_rate).max(0.0))
        })
    }
}

impl VideoTrack {
    fn new(video: &Stream, max_size: u32) -> io::Result<Self> {
        let dimensions = video
            .width
            .zip(video.height)
            .filter(|&(width, height)| width != 0 && height != 0)
            .ok_or_else(|| io::Error::other("Invalid video dimensions"))?;
        let pixel_aspect = ratio(video.sample_aspect_ratio.as_deref(), ':').unwrap_or(1.0);
        let (mut width, mut height) = (
            f64::from(dimensions.0) * pixel_aspect,
            f64::from(dimensions.1),
        );
        let rotation = video
            .side_data_list
            .iter()
            .find_map(|side_data| side_data.rotation)
            .unwrap_or_default()
            .to_radians();
        (width, height) = (
            width * rotation.cos().abs() + height * rotation.sin().abs(),
            width * rotation.sin().abs() + height * rotation.cos().abs(),
        );
        let scale = (f64::from(max_size.min(MAX_VIDEO_EDGE)) / width.max(height)).min(1.0);
        Ok(Self {
            size: UVec2::new(
                (width * scale).round().max(1.0) as u32,
                (height * scale).round().max(1.0) as u32,
            ),
            frame_rate: ratio(video.avg_frame_rate.as_deref(), '/')
                .unwrap_or(30.0)
                .clamp(1.0, 30.0),
        })
    }

    pub(super) fn image(&self, pixels: Vec<u8>) -> Image {
        Image::new(
            Extent3d {
                width: self.size.x,
                height: self.size.y,
                depth_or_array_layers: 1,
            },
            TextureDimension::D2,
            pixels,
            TextureFormat::Rgba8UnormSrgb,
            RenderAssetUsages::default(),
        )
    }

    fn video_command(&self, path: &Path, position: f64, still: bool, looping: bool) -> Command {
        let mut command = ffmpeg_command(path, position, looping);
        let mut filter = format!(
            "scale={}:{}:flags=bilinear,setsar=1",
            self.size.x, self.size.y
        );
        if still {
            command.args(["-frames:v", "1"]);
        } else {
            filter.push_str(&format!(
                ",fps=fps={}:start_time=0:eof_action=pass",
                self.frame_rate
            ));
        }
        command.args([
            "-map", "0:V:0", "-vf", &filter, "-threads", "1", "-pix_fmt", "rgba", "-f", "rawvideo",
            "pipe:1",
        ]);
        command
    }
}

#[derive(Deserialize)]
struct Probe {
    streams: Vec<Stream>,
    format: Container,
}

#[derive(Deserialize)]
struct Stream {
    codec_type: String,
    width: Option<u32>,
    height: Option<u32>,
    sample_aspect_ratio: Option<String>,
    avg_frame_rate: Option<String>,
    duration: Option<String>,
    disposition: Disposition,
    #[serde(default)]
    side_data_list: Vec<SideData>,
}

#[derive(Deserialize)]
struct SideData {
    rotation: Option<f64>,
}

#[derive(Deserialize)]
struct Disposition {
    attached_pic: u32,
}

#[derive(Deserialize)]
struct Container {
    duration: Option<String>,
}

impl Probe {
    fn duration(&self, stream: &Stream) -> io::Result<f64> {
        [&stream.duration, &self.format.duration]
            .into_iter()
            .filter_map(|duration| duration.as_ref()?.parse::<f64>().ok())
            .find(|duration| {
                duration.is_finite()
                    && *duration > 0.0
                    && Duration::try_from_secs_f64(*duration).is_ok()
            })
            .ok_or_else(|| io::Error::other("Media duration is unavailable"))
    }
}

fn probe(path: &Path) -> io::Result<Probe> {
    let mut command = MediaTool::Ffprobe.command();
    command
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            MEDIA_CONTAINERS,
            "-show_streams",
            "-show_format",
            "-of",
            "json",
            "-i",
        ])
        .arg(path);
    Ok(serde_json::from_slice(&checked_output(
        command, "ffprobe",
    )?)?)
}

fn ratio(value: Option<&str>, separator: char) -> Option<f64> {
    let (numerator, denominator) = value?.split_once(separator)?;
    let value = numerator.parse::<f64>().ok()? / denominator.parse::<f64>().ok()?;
    (value.is_finite() && value > 0.0).then_some(value)
}

fn checked_output(mut command: Command, name: &str) -> io::Result<Vec<u8>> {
    let output = command
        .stdin(Stdio::null())
        .output()
        .map_err(|error| io::Error::new(error.kind(), format!("Could not run {name}: {error}")))?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "{name}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output.stdout)
}

pub(super) fn ffmpeg_input(path: &Path, position: f64) -> Command {
    ffmpeg_command(path, position, false)
}

/// FFmpeg reading `path` from `position`, and when `looping`, from the start again at its end.
fn ffmpeg_command(path: &Path, position: f64, looping: bool) -> Command {
    let mut command = MediaTool::Ffmpeg.command();
    if looping {
        command.args(["-stream_loop", "-1"]);
    }
    command
        .args([
            "-v",
            "error",
            "-nostdin",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            MEDIA_CONTAINERS,
            "-threads",
            "2",
            "-filter_threads",
            "1",
            "-ss",
            &format!("{position:.6}"),
            "-i",
        ])
        .arg(path);
    command
}

pub(super) struct MediaProcess {
    child: Child,
    // Keep an imported file alive even when its saved copy takes over.
    _file: MediaFile,
}

impl MediaProcess {
    pub(super) fn succeeded(&mut self) -> io::Result<bool> {
        Ok(self.child.wait()?.success())
    }

    pub(super) fn spawn(mut command: Command, file: MediaFile) -> io::Result<(Self, ChildStdout)> {
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdout = child.stdout.take().expect("FFmpeg stdout is piped");
        Ok((Self { child, _file: file }, stdout))
    }
}

impl Drop for MediaProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub(super) struct VideoFrame {
    pub pixels: Vec<u8>,
    pub position: f64,
}

#[derive(Default)]
pub(super) struct FrameUpdate {
    pub frame: Option<VideoFrame>,
    pub completion: Option<DecodeEnd>,
}

pub(super) enum DecodeEnd {
    Finished,
    NoFrames,
}

pub(super) struct FrameDecoder {
    _process: MediaProcess,
    thread: Thread,
    canceled: Arc<AtomicBool>,
    update: Arc<Mutex<FrameUpdate>>,
}

impl FrameDecoder {
    pub(super) fn start(
        clip: &MediaClip,
        position: f64,
        playing: bool,
        looping: bool,
        wake: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        let looping = playing && looping;
        let start = clip.decode_start(position);
        let file = clip.file();
        let track = clip
            .video
            .as_ref()
            .expect("video frame decoder needs a video track");
        let command = track.video_command(file.path(), start, !playing, looping);
        let (process, mut reader) = MediaProcess::spawn(command, file)?;
        let size = track.size;
        let duration = clip.duration;
        let frame_rate = track.frame_rate;
        let update = Arc::new(Mutex::new(FrameUpdate::default()));
        let posted = Arc::clone(&update);
        let canceled = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&canceled);
        let thread = thread::Builder::new()
            .name("board-video-frames".into())
            .spawn(move || {
                let mut started = None;
                for index in 0u64.. {
                    let mut pixels = vec![0; size.x as usize * size.y as usize * 4];
                    if reader.read_exact(&mut pixels).is_err() {
                        if playing && let Some(started) = started {
                            wait_until(
                                started,
                                (duration - start).min(index as f64 / frame_rate),
                                &stopping,
                            );
                        }
                        break;
                    }
                    let elapsed = index as f64 / frame_rate;
                    if !looping && start + elapsed >= duration && index > 0 {
                        break;
                    }
                    let start_time = *started.get_or_insert_with(Instant::now);
                    wait_until(start_time, elapsed, &stopping);
                    if stopping.load(Ordering::Relaxed) {
                        return;
                    }
                    // A looping video keeps its position, so it never asks for a save.
                    let position = if playing && !looping {
                        start + elapsed
                    } else {
                        position
                    };
                    posted.lock().unwrap().frame = Some(VideoFrame { pixels, position });
                    wake();
                }
                if !stopping.load(Ordering::Relaxed) {
                    posted.lock().unwrap().completion = Some(if started.is_some() {
                        DecodeEnd::Finished
                    } else {
                        DecodeEnd::NoFrames
                    });
                    wake();
                }
            })?;
        Ok(Self {
            _process: process,
            thread: thread.thread().clone(),
            canceled,
            update,
        })
    }

    pub(super) fn take_update(&self) -> FrameUpdate {
        std::mem::take(&mut *self.update.lock().unwrap())
    }
}

impl Drop for FrameDecoder {
    fn drop(&mut self) {
        self.canceled.store(true, Ordering::Relaxed);
        self.thread.unpark();
    }
}

fn wait_until(start: Instant, elapsed: f64, stopping: &AtomicBool) {
    let elapsed = Duration::from_secs_f64(elapsed);
    while !stopping.load(Ordering::Relaxed) {
        let remaining = elapsed.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            break;
        }
        thread::park_timeout(remaining);
    }
}

#[cfg(test)]
fn media_tools_available() -> bool {
    for tool in [MediaTool::Ffmpeg, MediaTool::Ffprobe] {
        if tool
            .command()
            .arg("-version")
            .output()
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        {
            return false;
        }
    }
    true
}

#[cfg(test)]
pub(in crate::canvas) fn write_test_audio(path: &Path) -> bool {
    if !media_tools_available() {
        return false;
    }
    let mut command = MediaTool::Ffmpeg.command();
    command
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "anullsrc=r=48000:cl=mono",
            "-t",
            "2",
        ])
        .arg(path);
    checked_output(command, "ffmpeg").unwrap();
    true
}

#[cfg(test)]
pub(in crate::canvas) fn write_test_video(path: &Path) -> bool {
    if !media_tools_available() {
        return false;
    }
    let mut command = MediaTool::Ffmpeg.command();
    command
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=red:s=96x54:r=10:d=1",
            "-f",
            "lavfi",
            "-i",
            "color=blue:s=96x54:r=10:d=1",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=2",
            "-filter_complex",
            "[0:v][1:v]concat=n=2:v=1:a=0[v]",
            "-map",
            "[v]",
            "-map",
            "2:a",
            "-c:v",
            "mpeg4",
            "-c:a",
            "aac",
            "-f",
            "mp4",
        ])
        .arg(path);
    checked_output(command, "ffmpeg").unwrap();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_clip(path: &Path, audio: Option<&str>) -> bool {
        if !write_test_video(path) {
            return false;
        }
        let mut command = MediaTool::Ffmpeg.command();
        command.args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=red:s=32x18:r=10:d=1",
        ]);
        if let Some(audio) = audio {
            command.args(["-f", "lavfi", "-i", audio, "-c:a", "aac", "-shortest"]);
        }
        command.args(["-c:v", "mpeg4", "-y", "-f", "mp4"]).arg(path);
        checked_output(command, "ffmpeg").unwrap();
        true
    }

    #[test]
    fn tells_sound_from_a_missing_or_silent_audio_track() {
        let cases = [
            (None, false),
            (Some("anullsrc=r=48000:cl=stereo"), false),
            (Some("sine=frequency=440:duration=1"), true),
        ];
        for (audio, sound) in cases {
            let path = std::env::temp_dir().join(format!("board-sound-{}.mp4", Uuid::new_v4()));
            if !write_clip(&path, audio) {
                return;
            }
            let preview = MediaPreview::restore(path.clone(), 1024, None).unwrap();
            assert_eq!(preview.clip.has_sound(), sound, "{audio:?}");
            fs::remove_file(path).unwrap();
        }
    }
}
