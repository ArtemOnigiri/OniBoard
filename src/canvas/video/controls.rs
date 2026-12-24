use bevy::{
    asset::RenderAssetUsages,
    prelude::*,
    render::render_resource::{Extent3d, TextureDimension, TextureFormat},
    window::PrimaryWindow,
};
use uuid::Uuid;

use super::MediaPlayer;
use crate::canvas::{
    CanvasCamera, board_images::BoardImages, image_editing::ImageSelection, images::BoardImage,
    quad_tree::Bounds,
};

const ROW_GAP: f32 = 4.0;
const ROW_HEIGHT: f32 = 24.0;
const POPUP_HEIGHT: f32 = 88.0;
const CONTROL_REACH: f32 = ROW_GAP + ROW_HEIGHT + POPUP_HEIGHT;
const TRACK: Color = Color::srgb_u8(93, 93, 93);
const PANEL: Color = Color::srgb_u8(42, 42, 42);

pub(in crate::canvas) fn control_reach(scale: f32, popup: bool) -> f32 {
    (if popup {
        CONTROL_REACH
    } else {
        ROW_GAP + ROW_HEIGHT
    }) * scale
}

pub(in crate::canvas) fn controls_bounds(
    body: Rect,
    scale: f32,
    bottom: f32,
    popup: bool,
) -> Bounds {
    let layout = ControlLayout::new(body, scale, bottom);
    let row = layout.playback.union(layout.speaker);
    Bounds::from_rect(if popup { row.union(layout.popup) } else { row })
}

fn control_unit(bounds: Rect, scale: f32) -> f32 {
    // Keep both buttons and a usable timeline at small display sizes.
    scale.min(bounds.width() / 88.0)
}

struct ControlLayout {
    playback: Rect,
    timeline_hit: Rect,
    timeline: Rect,
    speaker: Rect,
    popup: Rect,
    volume: Rect,
    unit: f32,
}

impl ControlLayout {
    fn new(body: Rect, scale: f32, viewport_bottom: f32) -> Self {
        let unit = control_unit(body, scale);
        let row_top = body.min.y - ROW_GAP * unit;
        let row_bottom = row_top - ROW_HEIGHT * unit;
        let playback = Rect::from_corners(
            Vec2::new(body.min.x, row_bottom),
            Vec2::new(body.min.x + ROW_HEIGHT * unit, row_top),
        );
        let speaker = Rect::from_corners(
            Vec2::new(body.max.x - ROW_HEIGHT * unit, row_bottom),
            Vec2::new(body.max.x, row_top),
        );
        let timeline_hit = Rect::from_corners(
            Vec2::new(playback.max.x + 4.0 * unit, row_bottom),
            Vec2::new(speaker.min.x - 4.0 * unit, row_top),
        );
        let timeline = Rect::from_center_size(
            timeline_hit.center(),
            Vec2::new(timeline_hit.width() - 8.0 * unit, 4.0 * unit),
        );
        let popup_height = POPUP_HEIGHT * unit;
        let popup_bottom = if row_bottom - popup_height >= viewport_bottom {
            row_bottom - popup_height
        } else {
            row_top
        };
        let popup = Rect::from_corners(
            Vec2::new(speaker.min.x, popup_bottom),
            Vec2::new(speaker.max.x, popup_bottom + popup_height),
        );
        let volume = Rect::from_center_size(
            popup.center(),
            Vec2::new(4.0 * unit, popup_height - 16.0 * unit),
        );
        Self {
            playback,
            timeline_hit,
            timeline,
            speaker,
            popup,
            volume,
            unit,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(in crate::canvas) enum MediaControl {
    Playback,
    Seek(Rect),
    Speaker,
    Volume(Rect),
}

pub(in crate::canvas) fn control_at(
    board: &BoardImages,
    point: Vec2,
    scale: f32,
    viewport_bottom: f32,
    open_volume: Option<Uuid>,
) -> Option<(Uuid, MediaControl)> {
    if !board.has_clips() {
        return None;
    }
    let reach = control_reach(scale, open_volume.is_some());
    let below = if open_volume.is_some() { reach } else { 0.0 };
    let search = Bounds::centered(point, Vec2::ZERO).extend_y(below, reach);
    let (item, control) = board
        .query(search)
        .into_iter()
        .filter(|item| item.has_playback_controls())
        .filter_map(|item| {
            let layout = ControlLayout::new(item.geometry.rect(), scale, viewport_bottom);
            let control = if layout.speaker.contains(point) {
                MediaControl::Speaker
            } else if layout.playback.contains(point) {
                MediaControl::Playback
            } else if open_volume == Some(item.id) && layout.popup.contains(point) {
                MediaControl::Volume(layout.volume)
            } else if layout.timeline_hit.contains(point) {
                MediaControl::Seek(layout.timeline)
            } else {
                return None;
            };
            Some((item, control))
        })
        .max_by(|(left, _), (right, _)| left.compare_depth(right))?;
    if board
        .at(point)
        .is_some_and(|front| front.compare_depth(item).is_gt())
    {
        return None;
    }
    Some((item.id, control))
}

pub(super) const CONTROL_COUNT: usize = 10;
const SPEAKER_ICON: usize = 4;
pub(super) const PLAYBACK_ICON: usize = 9;

pub(super) struct ControlIcons {
    speaker: Handle<Image>,
    play: Handle<Image>,
    pause: Handle<Image>,
}

pub(super) fn sync_media_controls(
    mut commands: Commands,
    camera: Single<(&Transform, &Projection), With<CanvasCamera>>,
    window: Single<&Window, With<PrimaryWindow>>,
    selection: Res<ImageSelection>,
    mut icons: Local<Option<ControlIcons>>,
    mut textures: ResMut<Assets<Image>>,
    mut players: Query<(Entity, &BoardImage, &Transform, &Sprite, &mut MediaPlayer)>,
    mut controls: Query<
        (&mut Transform, &mut Sprite, &mut Visibility),
        (Without<BoardImage>, Without<CanvasCamera>),
    >,
) {
    let (camera, Projection::Orthographic(projection)) = *camera else {
        return;
    };
    let scale = projection.scale;
    let viewport_bottom = camera.translation.y - window.height() * scale * 0.5;
    let seek = selection.media_seek();
    let open_volume = selection.volume_popup();
    for (entity, object, transform, sprite, mut player) in &mut players {
        let Some(size) = sprite.custom_size.filter(|_| !player.looping) else {
            continue;
        };
        let body = Rect::from_center_size(transform.translation.truncate(), size);
        let layout = ControlLayout::new(body, scale, viewport_bottom);
        let depth = transform.translation.z;
        let step = if depth < 100.0 {
            0.001
        } else {
            depth.next_up() - depth
        };
        let progress = seek.filter(|(id, _)| *id == object.id).map_or(
            (player.position / player.clip.duration) as f32,
            |(_, fraction)| fraction,
        );
        let volume = player.volume;
        let timeline = layout.timeline;
        let timeline_x = timeline.min.x + timeline.width() * progress.clamp(0.0, 1.0);
        let timeline_filled =
            Rect::from_corners(timeline.min, Vec2::new(timeline_x, timeline.max.y));
        let volume_y = layout.volume.min.y + layout.volume.height() * volume;
        let volume_filled =
            Rect::from_corners(layout.volume.min, Vec2::new(layout.volume.max.x, volume_y));
        let volume_visible = open_volume == Some(object.id);
        let knob_size = Vec2::splat(7.0 * layout.unit);
        let parts = [
            (timeline, 1.0, TRACK, true),
            (timeline_filled, 2.0, Color::WHITE, progress > 0.0),
            (
                Rect::from_center_size(Vec2::new(timeline_x, timeline.center().y), knob_size),
                3.0,
                Color::WHITE,
                true,
            ),
            (layout.speaker, 1.0, PANEL, volume_visible),
            (
                Rect::from_center_size(layout.speaker.center(), Vec2::splat(18.0 * layout.unit)),
                2.0,
                Color::WHITE,
                true,
            ),
            (layout.popup, 1.0, PANEL, volume_visible),
            (layout.volume, 2.0, TRACK, volume_visible),
            (
                volume_filled,
                3.0,
                Color::WHITE,
                volume_visible && volume > 0.0,
            ),
            (
                Rect::from_center_size(Vec2::new(layout.volume.center().x, volume_y), knob_size),
                3.0,
                Color::WHITE,
                volume_visible,
            ),
            (
                Rect::from_center_size(layout.playback.center(), Vec2::splat(18.0 * layout.unit)),
                2.0,
                Color::WHITE,
                true,
            ),
        ];
        let icons = icons.get_or_insert_with(|| ControlIcons {
            speaker: textures.add(control_icon(speaker_distance)),
            play: textures.add(control_icon(play_distance)),
            pause: textures.add(control_icon(pause_distance)),
        });
        let playback_icon = if player.is_playing() {
            &icons.pause
        } else {
            &icons.play
        };
        let local = transform.translation.truncate();
        if let Some(entities) = player.controls {
            for (index, (part, (rect, layer, _, visible))) in
                entities.into_iter().zip(parts).enumerate()
            {
                if let Ok((transform, mut sprite, mut visibility)) = controls.get_mut(part) {
                    transform
                        .map_unchanged(|transform| &mut transform.translation)
                        .set_if_neq((rect.center() - local).extend(layer * step));
                    if index == PLAYBACK_ICON && sprite.image != *playback_icon {
                        sprite.image = playback_icon.clone();
                    }
                    sprite
                        .map_unchanged(|sprite| &mut sprite.custom_size)
                        .set_if_neq(Some(rect.size()));
                    visibility.set_if_neq(if visible {
                        Visibility::Inherited
                    } else {
                        Visibility::Hidden
                    });
                }
            }
        } else {
            player.controls = Some(std::array::from_fn(|index| {
                let (rect, layer, color, visible) = parts[index];
                let mut sprite = Sprite::from_color(color, rect.size());
                if index == SPEAKER_ICON {
                    sprite.image = icons.speaker.clone();
                } else if index == PLAYBACK_ICON {
                    sprite.image = playback_icon.clone();
                }
                commands
                    .spawn((
                        sprite,
                        Transform::from_translation((rect.center() - local).extend(layer * step)),
                        if visible {
                            Visibility::Inherited
                        } else {
                            Visibility::Hidden
                        },
                        Pickable::IGNORE,
                        ChildOf(entity),
                    ))
                    .id()
            }));
        }
    }
}

fn speaker_distance(x: f32, y: f32) -> f32 {
    let y = (y - 12.0).abs();
    let box_distance = (3.0 - x).max(x - 7.5).max(y - 3.5);
    let cone_distance = (7.0 - x).max(x - 12.5).max(y - (x - 4.0));
    let wave_x = x - 13.0;
    let radius = wave_x.hypot(y);
    let wave_distance =
        ((radius - 4.3).abs().min((radius - 7.6).abs()) - 0.75).max(y * 0.7 - wave_x);
    box_distance.min(cone_distance).min(wave_distance)
}

pub(in crate::canvas) fn play_distance(x: f32, y: f32) -> f32 {
    (7.0 - x).max((y - 12.0).abs() - (19.0 - x) * 0.55)
}

pub(in crate::canvas) fn pause_distance(x: f32, y: f32) -> f32 {
    let horizontal = (x - 8.5).abs().min((x - 15.5).abs()) - 2.0;
    horizontal.max((y - 12.0).abs() - 6.5)
}

/// Draws a white 24-point icon from a signed distance in points, at three pixels per point.
pub(in crate::canvas) fn control_icon(distance: impl Fn(f32, f32) -> f32) -> Image {
    const SIZE: u32 = 72;
    let mut pixels = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for y in 0..SIZE {
        for x in 0..SIZE {
            let x = (x as f32 + 0.5) / 3.0;
            let y = (y as f32 + 0.5) / 3.0;
            let alpha = ((0.5 - distance(x, y) * 3.0).clamp(0.0, 1.0) * 255.0) as u8;
            pixels.extend([255, 255, 255, alpha]);
        }
    }
    Image::new(
        Extent3d {
            width: SIZE,
            height: SIZE,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        pixels,
        TextureFormat::Rgba8UnormSrgb,
        RenderAssetUsages::RENDER_WORLD,
    )
}
