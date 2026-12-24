mod audio;
mod controls;
mod decoder;
mod waveform;

use std::sync::Arc;

use bevy::{
    audio::AddAudioSource, prelude::*, window::RequestRedraw, winit::EventLoopProxyWrapper,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    board_images::{BoardImages, SyncVisibleImages},
    images::BoardImage,
    window_waker,
};
use audio::{AudioOutput, AudioTrack, StreamAudio};
use controls::{CONTROL_COUNT, sync_media_controls};
use decoder::{DecodeEnd, FrameDecoder};

pub(super) use controls::{
    MediaControl, control_at, control_icon, control_reach, controls_bounds, pause_distance,
    play_distance,
};
pub(super) use decoder::{
    AUDIO, MediaClip, MediaPreview, VIDEOS, audio_extension, clip_extension, is_audio, is_clip,
    is_video, video_extension,
};
#[cfg(test)]
pub(super) use decoder::{write_test_audio, write_test_video};

pub(super) struct VideoPlugin;

impl Plugin for VideoPlugin {
    fn build(&self, app: &mut App) {
        app.add_audio_source::<StreamAudio>().add_systems(
            Update,
            (update_players, sync_media_controls)
                .chain()
                .after(SyncVisibleImages),
        );
    }
}

#[derive(Message)]
pub(super) enum MediaAction {
    Toggle(Uuid),
    Seek(Uuid, f32),
    Volume(Uuid, f32),
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub(super) struct MediaPlayback {
    #[serde(rename = "position_seconds")]
    pub position: f64,
    pub volume: f32,
    /// Plays continuously without sound or controls, like a GIF.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub looping: bool,
}

impl Default for MediaPlayback {
    fn default() -> Self {
        Self {
            position: 0.0,
            volume: 1.0,
            looping: false,
        }
    }
}

impl MediaPlayback {
    pub(super) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub(super) fn normalized(self) -> Self {
        Self {
            position: if self.position.is_finite() {
                self.position.max(0.0)
            } else {
                0.0
            },
            volume: if self.volume.is_finite() {
                self.volume.clamp(0.0, 1.0)
            } else {
                1.0
            },
            looping: self.looping,
        }
    }
}

#[derive(Component)]
pub(super) struct MediaPlayer {
    clip: Arc<MediaClip>,
    position: f64,
    volume: f32,
    looping: bool,
    session: Option<Session>,
    texture: Option<Handle<Image>>,
    controls: Option<[Entity; CONTROL_COUNT]>,
}

struct Session {
    decoder: Option<FrameDecoder>,
    playing: bool,
    audio: Option<AudioTrack>,
    speaker: Option<Entity>,
}

impl Session {
    fn start_speaker(
        &mut self,
        parent: Entity,
        commands: &mut Commands,
        assets: &mut Assets<StreamAudio>,
    ) {
        if let Some(track) = &mut self.audio
            && let Some(source) = track.source.take()
        {
            self.speaker = Some(
                commands
                    .spawn((AudioPlayer(assets.add(source)), ChildOf(parent)))
                    .id(),
            );
        }
    }
}

impl MediaPlayer {
    pub(super) fn new(clip: Arc<MediaClip>) -> Self {
        Self {
            clip,
            position: 0.0,
            volume: 1.0,
            looping: false,
            session: None,
            texture: None,
            controls: None,
        }
    }

    pub(super) fn playback(&self) -> MediaPlayback {
        MediaPlayback {
            position: self.position,
            volume: self.volume,
            looping: self.looping,
        }
    }

    pub(super) fn is_playing(&self) -> bool {
        self.session.as_ref().is_some_and(|session| session.playing)
    }

    fn stop(&mut self, commands: &mut Commands) {
        if let Some(session) = self.session.take()
            && let Some(speaker) = session.speaker
        {
            commands.entity(speaker).despawn();
        }
    }

    fn start(
        &mut self,
        playing: bool,
        commands: &mut Commands,
        proxy: Option<&EventLoopProxyWrapper>,
    ) {
        self.stop(commands);
        let decoder = if self.clip.audio_only() {
            // A paused sound already has its waveform. Seeking needs no decoder.
            if !playing {
                return;
            }
            None
        } else {
            match FrameDecoder::start(
                &self.clip,
                self.position,
                playing,
                self.looping,
                window_waker(proxy),
            ) {
                Ok(decoder) => Some(decoder),
                Err(error) => {
                    warn!("Could not start video playback: {error}");
                    return;
                }
            }
        };
        let audio = if playing && self.clip.has_audio && !self.looping {
            AudioTrack::start(&self.clip, self.position)
                .inspect_err(|error| warn!("Could not start audio: {error}"))
                .ok()
        } else {
            None
        };
        if decoder.is_some() || audio.is_some() {
            self.session = Some(Session {
                decoder,
                playing,
                audio,
                speaker: None,
            });
        }
    }
}

fn update_players(
    mut commands: Commands,
    mut actions: MessageReader<MediaAction>,
    (proxy, mut redraw): (
        Option<Res<EventLoopProxyWrapper>>,
        MessageWriter<RequestRedraw>,
    ),
    mut board: ResMut<BoardImages>,
    mut textures: ResMut<Assets<Image>>,
    mut output: AudioOutput,
    mut players: Query<(Entity, &BoardImage, &mut Sprite, &mut MediaPlayer)>,
) {
    let actions: Vec<_> = actions.read().collect();
    for (entity, object, mut sprite, mut player) in &mut players {
        let mut checkpoint = false;
        if player.is_added()
            && let Some(item) = board.get(object.id)
        {
            player.position = item.playback.position.min(player.clip.duration);
            player.volume = item.playback.volume;
            player.looping = item.playback.looping;
            if player.looping {
                // Like a GIF, it plays whenever it is on screen.
                player.start(true, &mut commands, proxy.as_deref());
            } else if player.position > 0.0 {
                player.start(false, &mut commands, proxy.as_deref());
            }
        }
        let update = player
            .session
            .as_ref()
            .and_then(|session| session.decoder.as_ref())
            .map(FrameDecoder::take_update);
        if let Some(update) = update {
            let has_frame = update.frame.is_some();
            if let Some(frame) = update.frame {
                let player = &mut *player;
                player.position = frame.position;
                if let Some(texture) = player.texture.as_ref()
                    && let Some(mut image) = textures.get_mut(texture)
                {
                    image.data = Some(frame.pixels);
                } else {
                    let texture =
                        textures.add(player.clip.video.as_ref().unwrap().image(frame.pixels));
                    sprite.image = texture.clone();
                    player.texture = Some(texture);
                }
            }
            if has_frame
                && update.completion.is_none()
                && let Some(session) = player.session.as_mut()
            {
                session.start_speaker(entity, &mut commands, &mut output.assets);
            }
            if let Some(completion) = update.completion {
                match completion {
                    // The decoder loops by itself, so it ends only when FFmpeg fails.
                    DecodeEnd::Finished if player.looping => {}
                    DecodeEnd::Finished if player.is_playing() => {
                        player.position = player.clip.duration;
                        checkpoint = true;
                    }
                    DecodeEnd::NoFrames => {
                        warn!("Could not decode video frame for {}", object.asset);
                        checkpoint |= player.is_playing() && !player.looping;
                    }
                    _ => {}
                }
                player.stop(&mut commands);
            }
        }

        if player.clip.audio_only()
            && let Some(session) = &player.session
            && let Some(audio) = &session.audio
        {
            if session
                .speaker
                .is_some_and(|speaker| output.unavailable(speaker))
            {
                warn!("No audio output available for {}", object.asset);
                player.stop(&mut commands);
            } else if let Some(position) = audio.position() {
                player.position = position.min(player.clip.duration);
            } else {
                player.position = player.clip.duration;
                player.stop(&mut commands);
                checkpoint = true;
            }
        }

        // A looping video has no controls to act on.
        let looping = player.looping;
        for action in actions.iter().filter(|_| !looping) {
            let playing = player.is_playing();
            match **action {
                MediaAction::Toggle(id) if id == object.id => {
                    if playing {
                        player.stop(&mut commands);
                        checkpoint = true;
                    } else {
                        if player.position >= player.clip.duration {
                            player.position = 0.0;
                            checkpoint = true;
                        }
                        player.start(true, &mut commands, proxy.as_deref());
                    }
                }
                MediaAction::Seek(id, fraction) if id == object.id => {
                    player.position = f64::from(fraction) * player.clip.duration;
                    let continue_playing = playing && fraction < 1.0;
                    player.start(continue_playing, &mut commands, proxy.as_deref());
                    checkpoint = true;
                }
                MediaAction::Volume(id, level) if id == object.id && player.volume != level => {
                    player.volume = level;
                    checkpoint = true;
                }
                _ => {}
            }
        }

        if player.clip.audio_only() && player.is_playing() {
            if let Some(session) = &mut player.session
                && session.speaker.is_none()
            {
                session.start_speaker(entity, &mut commands, &mut output.assets);
            }
            // There are no video frames to wake a reactive window.
            redraw.write(RequestRedraw);
        }
        if player.is_changed() {
            board.bypass_change_detection().update_playback(
                object.id,
                player.playback(),
                checkpoint,
            );
            if let Some(speaker) = player.session.as_ref().and_then(|session| session.speaker) {
                output.set_volume(speaker, player.volume, &mut commands);
            }
        }
    }
}

#[cfg(test)]
pub(super) fn add_headless_players(app: &mut App) {
    app.init_resource::<Assets<StreamAudio>>()
        .add_message::<RequestRedraw>()
        .add_systems(
            Update,
            (update_players, sync_media_controls)
                .chain()
                .after(SyncVisibleImages),
        );
}

#[cfg(test)]
mod tests {
    use std::{
        fs, thread,
        time::{Duration, Instant},
    };

    use bevy::{
        audio::{Decodable, Volume},
        input::{
            ButtonState,
            keyboard::{Key, KeyboardInput},
            mouse::MouseButtonInput,
        },
        window::{CursorMoved, PrimaryWindow, WindowEvent},
    };

    use super::controls::PLAYBACK_ICON;
    use super::*;
    use crate::canvas::{
        CanvasCamera,
        board_images::{BoardImagesPlugin, ImageGeometry, ImageSnapshot},
        image_editing::{ImageEditingPlugin, ImageSelection},
        images::PreparedImage,
    };

    fn pointer(app: &mut App, window: Entity, position: Vec2) {
        app.world_mut()
            .write_message(WindowEvent::CursorMoved(CursorMoved {
                window,
                position,
                delta: None,
            }));
    }

    fn button(app: &mut App, window: Entity, state: ButtonState) {
        app.world_mut()
            .write_message(WindowEvent::MouseButtonInput(MouseButtonInput {
                window,
                button: MouseButton::Left,
                state,
            }));
    }

    fn click(app: &mut App, window: Entity, position: Vec2) {
        pointer(app, window, position);
        button(app, window, ButtonState::Pressed);
        button(app, window, ButtonState::Released);
        app.update();
    }

    fn press_space(app: &mut App, window: Entity, repeat: bool) {
        for state in [ButtonState::Pressed, ButtonState::Released] {
            app.world_mut()
                .write_message(WindowEvent::KeyboardInput(KeyboardInput {
                    key_code: KeyCode::Space,
                    logical_key: Key::Space,
                    state,
                    text: None,
                    repeat: repeat && state.is_pressed(),
                    window,
                }));
        }
        app.update();
    }

    fn player(app: &mut App) -> &MediaPlayer {
        let world = app.world_mut();
        world.query::<&MediaPlayer>().single(world).unwrap()
    }

    fn audio_samples(app: &App, speaker: Entity) -> audio::PcmStream {
        let audio = app
            .world()
            .get::<AudioPlayer<StreamAudio>>(speaker)
            .unwrap();
        app.world()
            .resource::<Assets<StreamAudio>>()
            .get(&audio.0)
            .unwrap()
            .decoder()
    }

    fn wait_for(app: &mut App, condition: impl Fn(&MediaPlayer) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(4);
        while !condition(player(app)) {
            assert!(
                Instant::now() < deadline,
                "video playback did not reach the expected state"
            );
            thread::sleep(Duration::from_millis(5));
            app.update();
        }
    }

    fn app_with_clip(clip: PreparedImage, size: Vec2) -> (App, Entity, Entity, Uuid) {
        let mut app = App::new();
        app.init_resource::<Assets<Image>>()
            .init_resource::<Assets<Mesh>>()
            .init_resource::<Assets<ColorMaterial>>()
            .add_message::<WindowEvent>()
            .add_plugins((BoardImagesPlugin, ImageEditingPlugin));
        add_headless_players(&mut app);
        let window = app
            .world_mut()
            .spawn((
                PrimaryWindow,
                Window {
                    focused: true,
                    resolution: (800, 600).into(),
                    ..default()
                },
            ))
            .id();
        let camera = app
            .world_mut()
            .spawn((
                CanvasCamera,
                Transform::IDENTITY,
                Projection::Orthographic(OrthographicProjection::default_2d()),
            ))
            .id();
        let id = Uuid::new_v4();
        app.world_mut()
            .resource_mut::<BoardImages>()
            .insert(ImageSnapshot {
                id,
                content: super::super::board_images::ImageContent::Media(clip.into_asset()),
                playback: Default::default(),
                orbit: Default::default(),
                code_hidden: false,
                geometry: ImageGeometry {
                    translation: Vec3::ZERO,
                    size,
                },
            });
        app.update();
        (app, window, camera, id)
    }

    #[test]
    fn audio_plays_from_seek_position_pauses_and_restarts_after_eof() {
        let path = std::env::temp_dir().join(format!("board-audio-{}.wav", Uuid::new_v4()));
        if !write_test_audio(&path) {
            return;
        }
        let clip = PreparedImage::clip(&path, "wav", 1024).unwrap();
        fs::remove_file(path).unwrap();
        let (mut app, window, _, id) = app_with_clip(clip, Vec2::new(384.0, 88.0));
        assert!(player(&mut app).clip.audio_only());
        assert!(!player(&mut app).is_playing());
        click(&mut app, window, Vec2::new(400.0, 300.0));
        click(&mut app, window, Vec2::new(400.0, 360.0));
        assert_eq!(player(&mut app).position, 1.0);
        assert!(player(&mut app).session.is_none());
        app.world_mut().write_message(MediaAction::Volume(id, 0.25));
        press_space(&mut app, window, false);
        let speaker = player(&mut app).session.as_ref().unwrap().speaker.unwrap();
        assert_eq!(
            app.world().get::<PlaybackSettings>(speaker).unwrap().volume,
            Volume::Linear(0.25)
        );

        // Drain the same decoder Bevy would use, without opening an audio device.
        let mut samples = audio_samples(&app, speaker);
        let deadline = Instant::now() + Duration::from_secs(4);
        while player(&mut app).position == 1.0 {
            assert!(Instant::now() < deadline);
            assert_eq!(samples.by_ref().take(4096).count(), 4096);
            thread::sleep(Duration::from_millis(1));
            app.update();
        }
        assert!((1.0..1.1).contains(&player(&mut app).position));
        press_space(&mut app, window, false);
        assert!(!player(&mut app).is_playing());
        assert!(app.world().get_entity(speaker).is_err());
        drop(samples);

        let play_button = Vec2::new(220.0, 360.0);
        click(&mut app, window, play_button);
        assert!(player(&mut app).is_playing());
        app.world_mut().write_message(MediaAction::Seek(id, 0.75));
        app.update();
        assert_eq!(player(&mut app).position, 1.5);
        let speaker = player(&mut app).session.as_ref().unwrap().speaker.unwrap();
        let mut samples = audio_samples(&app, speaker);
        while samples.by_ref().take(4096).count() == 4096 {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        }
        app.update();
        assert!(!player(&mut app).is_playing());
        assert_eq!(player(&mut app).position, 2.0);
        assert_eq!(
            app.world()
                .resource::<BoardImages>()
                .get(id)
                .unwrap()
                .playback
                .position,
            2.0
        );
        click(&mut app, window, play_button);
        assert_eq!(player(&mut app).position, 0.0);
        assert!(player(&mut app).is_playing());
    }

    #[test]
    fn video_button_and_space_toggle_playback_while_clicking_the_frame_selects_it() {
        let path = std::env::temp_dir().join(format!("board-test-{}.mp4", Uuid::new_v4()));
        if !write_test_video(&path) {
            return;
        }
        let video = PreparedImage::clip(&path, "mp4", 1024).unwrap();
        fs::remove_file(path).unwrap();

        let (mut app, window, camera, id) = app_with_clip(video, Vec2::new(96.0, 54.0));
        assert!(player(&mut app).session.is_none());

        let center = Vec2::new(400.0, 300.0);
        let parts = player(&mut app).controls.unwrap();
        let timeline = parts[0];
        let popup = parts[5];
        let playback = parts[PLAYBACK_ICON];
        let play_icon = app.world().get::<Sprite>(playback).unwrap().image.clone();
        let transform = app.world().get::<Transform>(timeline).unwrap();
        let size = app
            .world()
            .get::<Sprite>(timeline)
            .unwrap()
            .custom_size
            .unwrap();
        assert!(transform.translation.y + size.y * 0.5 < -27.0);
        assert_eq!(
            app.world().get::<Visibility>(timeline),
            Some(&Visibility::Inherited)
        );
        assert_eq!(
            app.world().get::<Visibility>(popup),
            Some(&Visibility::Hidden)
        );

        let speaker_button = center + Vec2::new(36.0, 43.0);
        pointer(&mut app, window, speaker_button);
        app.update();
        assert_eq!(
            app.world().get::<Visibility>(popup),
            Some(&Visibility::Inherited)
        );
        let half_volume = center + Vec2::new(36.0, 99.0);
        click(&mut app, window, half_volume);
        assert_eq!(
            app.world().resource::<ImageSelection>().volume_popup(),
            Some(id)
        );
        assert_eq!(player(&mut app).volume, 0.5);
        assert!(player(&mut app).session.is_none());

        press_space(&mut app, window, false);
        assert!(player(&mut app).session.is_none());
        let play_button = center + Vec2::new(-36.0, 43.0);
        pointer(&mut app, window, play_button);
        button(&mut app, window, ButtonState::Pressed);
        pointer(&mut app, window, center);
        button(&mut app, window, ButtonState::Released);
        app.update();
        assert!(player(&mut app).session.is_none());

        click(&mut app, window, play_button);
        assert!(player(&mut app).is_playing());
        assert_ne!(
            app.world().get::<Sprite>(playback).unwrap().image,
            play_icon
        );
        press_space(&mut app, window, false);
        assert!(player(&mut app).is_playing());
        click(&mut app, window, center);
        assert!(player(&mut app).is_playing());
        assert_eq!(
            app.world().get::<Visibility>(popup),
            Some(&Visibility::Hidden)
        );
        wait_for(&mut app, |player| player.position >= 0.1);
        let speaker = player(&mut app).session.as_ref().unwrap().speaker.unwrap();
        assert_eq!(
            app.world().get::<PlaybackSettings>(speaker).unwrap().volume,
            Volume::Linear(0.5)
        );
        let mut samples = audio_samples(&app, speaker);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !samples
            .by_ref()
            .take(2048)
            .any(|sample| sample.abs() > 0.01)
        {
            assert!(
                Instant::now() < deadline,
                "the audio stream did not return decoded samples"
            );
            thread::sleep(Duration::from_millis(5));
        }
        drop(samples);

        pointer(&mut app, window, speaker_button);
        pointer(&mut app, window, half_volume);
        button(&mut app, window, ButtonState::Pressed);
        pointer(&mut app, window, center + Vec2::new(90.0, 117.0));
        app.update();
        assert_eq!(
            app.world().resource::<ImageSelection>().volume_popup(),
            Some(id)
        );
        assert_eq!(player(&mut app).volume, 0.25);
        assert_eq!(
            app.world().get::<PlaybackSettings>(speaker).unwrap().volume,
            Volume::Linear(0.25)
        );
        button(&mut app, window, ButtonState::Released);
        app.update();
        assert_eq!(
            app.world().get::<Visibility>(popup),
            Some(&Visibility::Hidden)
        );

        press_space(&mut app, window, true);
        assert!(player(&mut app).is_playing());
        press_space(&mut app, window, false);
        assert!(player(&mut app).session.is_none());
        assert_eq!(
            app.world().get::<Sprite>(playback).unwrap().image,
            play_icon
        );
        click(&mut app, window, center);
        assert!(player(&mut app).session.is_none());

        click(&mut app, window, center + Vec2::new(8.0, 43.0));
        wait_for(&mut app, |player| player.session.is_none());
        let paused = player(&mut app);
        assert_eq!(paused.position, 1.5);
        let frame = paused.texture.clone().unwrap();
        let pixels = app
            .world()
            .resource::<Assets<Image>>()
            .get(&frame)
            .unwrap()
            .data
            .as_ref()
            .unwrap();
        assert!(
            pixels[2] > 200 && pixels[0] < 20,
            "expected the blue frame after seeking"
        );

        // The strip is still reachable with the entire video above the viewport.
        app.world_mut()
            .get_mut::<Transform>(camera)
            .unwrap()
            .translation
            .y = -340.0;
        app.update();
        assert_eq!(player(&mut app).controls.unwrap()[0], timeline);
        assert_eq!(
            app.world().get::<Visibility>(timeline),
            Some(&Visibility::Inherited)
        );
        app.world_mut()
            .get_mut::<Transform>(camera)
            .unwrap()
            .translation
            .y = 0.0;
        app.update();

        pointer(&mut app, window, center);
        button(&mut app, window, ButtonState::Pressed);
        pointer(&mut app, window, center + Vec2::X * 25.0);
        button(&mut app, window, ButtonState::Released);
        app.update();
        assert!(player(&mut app).session.is_none());
        assert_eq!(
            app.world()
                .resource::<BoardImages>()
                .get(id)
                .unwrap()
                .geometry
                .translation
                .x,
            25.0
        );

        app.world_mut()
            .get_mut::<Transform>(camera)
            .unwrap()
            .translation
            .x = 900.0;
        app.update();
        let world = app.world_mut();
        assert!(world.query::<&MediaPlayer>().single(world).is_err());
        world.get_mut::<Transform>(camera).unwrap().translation.x = 0.0;
        app.update();
        wait_for(&mut app, |player| player.session.is_none());
        assert_eq!(player(&mut app).position, 1.5);
        assert_eq!(player(&mut app).volume, 0.25);

        press_space(&mut app, window, false);
        assert!(player(&mut app).is_playing());
        wait_for(&mut app, |player| player.session.is_none());
        assert_eq!(player(&mut app).position, 2.0);
        let moved_button = play_button + Vec2::X * 25.0;
        click(&mut app, window, moved_button);
        assert!(player(&mut app).is_playing());
        assert_eq!(player(&mut app).position, 0.0);
        click(&mut app, window, moved_button);
        assert!(!player(&mut app).is_playing());
    }
}
