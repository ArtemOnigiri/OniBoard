//! The list of a model's animations beside its item, and the playback it controls.

use std::{collections::HashMap, time::Instant};

use bevy::{
    animation::{AnimationTargetId, graph::AnimationNodeIndex},
    gltf::Gltf,
    mesh::morph::MorphWeights,
    prelude::*,
    sprite::Anchor,
};
use uuid::Uuid;

use super::{ModelAction, ModelView, SETTLE_TIME, SceneState};
use crate::canvas::{
    CanvasCamera,
    board_images::BoardImages,
    images::BoardImage,
    quad_tree::Bounds,
    video::{control_icon, play_distance},
};

/// The list's sizes below are in points of an item whose shorter side is this long. The list
/// grows and shrinks with its item, and zooms with the board.
const REFERENCE_SIZE: f32 = 400.0;
const LIST_GAP: f32 = 8.0;
const ROW_HEIGHT: f32 = 24.0;
const ROW_SPACING: f32 = 2.0;
const ROW_PITCH: f32 = ROW_HEIGHT + ROW_SPACING;
const ICON_SIZE: f32 = 18.0;
const LABEL_PADDING: f32 = 6.0;
const FONT_SIZE: f32 = 13.0;
/// The advance of a glyph of the default monospace font, relative to its size.
const GLYPH_ADVANCE: f32 = 0.6;
const MAX_LABEL_GLYPHS: usize = 40;
/// Labels are drawn at the font size that matches the screen, between these sizes.
const MIN_FONT_SIZE: f32 = 6.0;
const MAX_FONT_SIZE: f32 = 128.0;
const PANEL: Color = Color::srgb_u8(42, 42, 42);
const PLAYING_PANEL: Color = Color::srgb_u8(38, 84, 150);

/// The animations of a model file, in the order of the list.
pub(in crate::canvas) struct AnimationNames {
    labels: Box<[String]>,
    /// The number of glyphs in the longest label, which sets the list's width.
    glyphs: usize,
}

impl AnimationNames {
    fn new(names: Vec<String>) -> Self {
        let labels: Box<[String]> = names
            .iter()
            .map(|name| fit_label(name, MAX_LABEL_GLYPHS))
            .collect();
        let glyphs = labels
            .iter()
            .map(|label| label.chars().count())
            .max()
            .unwrap_or(0);
        Self { labels, glyphs }
    }

    fn len(&self) -> usize {
        self.labels.len()
    }

    fn layout(&self, body: Rect) -> ListLayout {
        ListLayout::new(body, self.glyphs)
    }
}

/// The animations of the board's models: their names, known once a model loads, and which of
/// them play on each item. The playing set outlives the item's entity, so an item that scrolls
/// out of view resumes its animations when it comes back.
#[derive(Resource, Default)]
pub(in crate::canvas) struct ModelAnimations {
    names: HashMap<String, AnimationNames>,
    playing: HashMap<Uuid, Vec<usize>>,
    revision: u64,
}

impl ModelAnimations {
    /// The animations of the model file, when it has any.
    fn names(&self, asset: &str) -> Option<&AnimationNames> {
        self.names.get(asset)
    }

    /// Changes whenever a model's list appears, which changes what items cover.
    pub(in crate::canvas) fn revision(&self) -> u64 {
        self.revision
    }

    pub(in crate::canvas) fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    pub(super) fn is_animating(&self, id: Uuid) -> bool {
        self.playing.contains_key(&id)
    }

    fn is_playing(&self, id: Uuid, index: usize) -> bool {
        self.playing
            .get(&id)
            .is_some_and(|playing| playing.contains(&index))
    }

    fn insert_names(&mut self, asset: &str, names: Vec<String>) {
        if names.is_empty() || self.names.contains_key(asset) {
            return;
        }
        self.names
            .insert(asset.to_owned(), AnimationNames::new(names));
        self.revision += 1;
    }

    /// Starts the animation, or stops it if it plays, and tells whether it stopped.
    fn toggle(&mut self, id: Uuid, index: usize) -> bool {
        let playing = self.playing.entry(id).or_default();
        let stopped = if let Some(position) = playing.iter().position(|&other| other == index) {
            playing.remove(position);
            true
        } else {
            playing.push(index);
            false
        };
        if playing.is_empty() {
            self.playing.remove(&id);
        }
        stopped
    }
}

/// The list to the right of an item, a row per animation, in board units.
struct ListLayout {
    left: f32,
    top: f32,
    width: f32,
    unit: f32,
}

impl ListLayout {
    fn new(body: Rect, glyphs: usize) -> Self {
        let unit = body.size().min_element() / REFERENCE_SIZE;
        let label = glyphs as f32 * FONT_SIZE * GLYPH_ADVANCE;
        Self {
            left: body.max.x + LIST_GAP * unit,
            top: body.max.y,
            width: (ROW_HEIGHT + label + LABEL_PADDING) * unit,
            unit,
        }
    }

    fn row(&self, index: usize) -> Rect {
        let top = self.top - index as f32 * ROW_PITCH * self.unit;
        Rect::new(
            self.left,
            top - ROW_HEIGHT * self.unit,
            self.left + self.width,
            top,
        )
    }

    fn bounds(&self, count: usize) -> Rect {
        self.row(0).union(self.row(count.saturating_sub(1)))
    }

    fn row_at(&self, point: Vec2, count: usize) -> Option<usize> {
        let offset = (self.top - point.y) / (ROW_PITCH * self.unit);
        if !offset.is_finite() || offset < 0.0 {
            return None;
        }
        let index = offset as usize;
        (index < count && self.row(index).contains(point)).then_some(index)
    }

    fn icon(&self, row: Rect) -> Rect {
        let center = Vec2::new(row.min.x + ROW_HEIGHT * self.unit * 0.5, row.center().y);
        Rect::from_center_size(center, Vec2::splat(ICON_SIZE * self.unit))
    }

    fn label_start(&self, row: Rect) -> Vec2 {
        Vec2::new(row.min.x + ROW_HEIGHT * self.unit, row.center().y)
    }
}

/// The board units that an item's animation list covers, if it has one.
pub(in crate::canvas) fn list_bounds(
    animations: &ModelAnimations,
    asset: &str,
    body: Rect,
) -> Option<Bounds> {
    let names = animations.names(asset)?;
    Some(Bounds::from_rect(names.layout(body).bounds(names.len())))
}

/// Returns the model and the animation whose row is under `point`, unless an item in front
/// covers it.
pub(in crate::canvas) fn animation_row_at(
    board: &BoardImages,
    animations: &ModelAnimations,
    point: Vec2,
) -> Option<(Uuid, usize)> {
    if animations.is_empty() {
        return None;
    }
    let (item, index) = board
        .models()
        .filter_map(|item| {
            let names = animations.names(&item.media()?.path)?;
            let index = names
                .layout(item.geometry.rect())
                .row_at(point, names.len())?;
            Some((item, index))
        })
        .max_by(|(left, _), (right, _)| left.compare_depth(right))?;
    if board
        .at(point)
        .is_some_and(|front| front.compare_depth(item).is_gt())
    {
        return None;
    }
    Some((item.id, index))
}

/// What a loaded model needs to play its animations.
pub(super) struct RigAnimations {
    /// The scene's entities that play clips, one per animated hierarchy.
    players: Vec<Entity>,
    /// The graph node of each animation, in the order of the list.
    nodes: Vec<AnimationNodeIndex>,
    /// The still pose of everything the clips move.
    rest: Vec<(Entity, Transform, Option<MorphWeights>)>,
}

/// The entities that draw an item's animation list.
pub(super) struct AnimationList {
    rows: Vec<ListRow>,
}

struct ListRow {
    panel: Entity,
    icon: Entity,
    label: Entity,
}

/// Prepares the animations of models that finished spawning and resumes the ones that played.
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
pub(super) fn prepare_animations(
    mut commands: Commands,
    gltfs: Option<Res<Assets<Gltf>>>,
    mut graphs: Option<ResMut<Assets<AnimationGraph>>>,
    mut animations: ResMut<ModelAnimations>,
    mut views: Query<(&BoardImage, &mut ModelView)>,
    children: Query<&Children>,
    mut players: Query<&mut AnimationPlayer>,
    targets: Query<(&Transform, Option<&MorphWeights>), With<AnimationTargetId>>,
) {
    for (object, mut view) in &mut views {
        let Some(rig) = view.rig.as_mut() else {
            continue;
        };
        if rig.animation.is_some() || !matches!(rig.scene, SceneState::Ready { .. }) {
            continue;
        }
        let Some(gltf) = gltfs.as_ref().and_then(|gltfs| gltfs.get(&rig.gltf)) else {
            continue;
        };
        let handles = gltf.animations.clone();
        let names = handles
            .iter()
            .enumerate()
            .map(|(index, handle)| {
                gltf.named_animations
                    .iter()
                    .find(|(_, named)| *named == handle)
                    .map(|(name, _)| name.trim())
                    .filter(|name| !name.is_empty())
                    .map_or_else(|| format!("Animation {}", index + 1), str::to_owned)
            })
            .collect();
        animations.insert_names(&object.asset, names);

        let mut prepared = RigAnimations {
            players: Vec::new(),
            nodes: Vec::new(),
            rest: Vec::new(),
        };
        if let Some(graphs) = graphs.as_mut()
            && !handles.is_empty()
        {
            let (graph, nodes) = AnimationGraph::from_clips(handles);
            let graph = graphs.add(graph);
            for entity in children.iter_descendants(rig.stage) {
                if players.contains(entity) {
                    commands
                        .entity(entity)
                        .insert(AnimationGraphHandle(graph.clone()));
                    prepared.players.push(entity);
                }
                if let Ok((transform, weights)) = targets.get(entity) {
                    prepared.rest.push((entity, *transform, weights.cloned()));
                }
            }
            prepared.nodes = nodes;
        }
        if let Some(playing) = animations.playing.get(&object.id) {
            play(&prepared, playing, &mut players);
            rig.render_until = Instant::now() + SETTLE_TIME;
        }
        rig.animation = Some(prepared);
    }
}

/// Starts and stops animations on presses in the lists.
pub(super) fn control_animations(
    mut actions: MessageReader<ModelAction>,
    mut animations: ResMut<ModelAnimations>,
    mut views: Query<(&BoardImage, &mut ModelView)>,
    mut players: Query<&mut AnimationPlayer>,
    mut poses: Query<(&mut Transform, Option<&mut MorphWeights>), With<AnimationTargetId>>,
) {
    for action in actions.read() {
        let ModelAction::ToggleAnimation(id, index) = *action else {
            continue;
        };
        let stopped = animations.toggle(id, index);
        let playing = animations.playing.get(&id).map_or(&[][..], Vec::as_slice);
        for (object, mut view) in &mut views {
            if object.id != id {
                continue;
            }
            let Some(rig) = view.rig.as_mut() else {
                continue;
            };
            let Some(prepared) = &rig.animation else {
                continue;
            };
            play(prepared, playing, &mut players);
            if stopped {
                // The clips that still play pose their targets again before the frame renders,
                // and the rest of the model returns to its still pose.
                for (entity, transform, weights) in &prepared.rest {
                    if let Ok((mut pose, morph)) = poses.get_mut(*entity) {
                        *pose = *transform;
                        if let (Some(mut morph), Some(weights)) = (morph, weights) {
                            *morph = weights.clone();
                        }
                    }
                }
            }
            rig.render_until = Instant::now() + SETTLE_TIME;
        }
    }
}

fn play(prepared: &RigAnimations, playing: &[usize], players: &mut Query<&mut AnimationPlayer>) {
    for &entity in &prepared.players {
        let Ok(mut player) = players.get_mut(entity) else {
            continue;
        };
        for (index, &node) in prepared.nodes.iter().enumerate() {
            let wanted = playing.contains(&index);
            if wanted && !player.is_playing_animation(node) {
                player.play(node).repeat();
            } else if !wanted && player.is_playing_animation(node) {
                player.stop(node);
            }
        }
    }
}

pub(super) struct ListIcons {
    play: Handle<Image>,
    stop: Handle<Image>,
}

/// Draws the animation list beside each model that has animations.
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
pub(super) fn sync_animation_lists(
    mut commands: Commands,
    canvas: Single<&Projection, With<CanvasCamera>>,
    animations: Res<ModelAnimations>,
    mut icons: Local<Option<ListIcons>>,
    mut textures: ResMut<Assets<Image>>,
    mut views: Query<(Entity, &BoardImage, &Transform, &Sprite, &mut ModelView)>,
    mut parts: Query<
        (&mut Transform, &mut Sprite),
        (Without<BoardImage>, Without<CanvasCamera>, Without<Text2d>),
    >,
    mut labels: Query<
        (&mut Transform, &mut TextFont),
        (With<Text2d>, Without<BoardImage>, Without<Sprite>),
    >,
) {
    let Projection::Orthographic(canvas) = *canvas else {
        return;
    };
    let scale = canvas.scale;
    for (entity, object, transform, sprite, mut view) in &mut views {
        let Some(size) = sprite.custom_size else {
            continue;
        };
        let Some(names) = animations.names(&object.asset) else {
            continue;
        };
        let local = transform.translation.truncate();
        let layout = names.layout(Rect::from_center_size(local, size));
        let depth = transform.translation.z;
        let step = if depth < 100.0 {
            0.001
        } else {
            depth.next_up() - depth
        };
        let place = |rect: Rect, layer: f32| (rect.center() - local).extend(layer * step);
        let text_height = FONT_SIZE * layout.unit;
        let font_size = label_font_size(text_height, scale);
        let label_transform = |row: Rect| {
            Transform::from_translation((layout.label_start(row) - local).extend(2.0 * step))
                .with_scale(Vec3::splat(text_height / font_size))
        };
        let icons = icons.get_or_insert_with(|| ListIcons {
            play: textures.add(control_icon(play_distance)),
            stop: textures.add(control_icon(stop_distance)),
        });
        let icon_for = |playing: bool| {
            if playing {
                icons.stop.clone()
            } else {
                icons.play.clone()
            }
        };

        let Some(list) = view.list.as_ref() else {
            let spawn_sprite = |commands: &mut Commands, sprite: Sprite, rect: Rect, layer| {
                commands
                    .spawn((
                        sprite,
                        Transform::from_translation(place(rect, layer)),
                        Visibility::Inherited,
                        Pickable::IGNORE,
                        ChildOf(entity),
                    ))
                    .id()
            };
            let rows = names
                .labels
                .iter()
                .enumerate()
                .map(|(index, label)| {
                    let row = layout.row(index);
                    let playing = animations.is_playing(object.id, index);
                    let icon = layout.icon(row);
                    let panel = spawn_sprite(
                        &mut commands,
                        Sprite::from_color(row_color(playing), row.size()),
                        row,
                        1.0,
                    );
                    let icon = spawn_sprite(
                        &mut commands,
                        Sprite {
                            image: icon_for(playing),
                            custom_size: Some(icon.size()),
                            ..default()
                        },
                        icon,
                        2.0,
                    );
                    let label = commands
                        .spawn((
                            Text2d::new(label.clone()),
                            TextFont::from_font_size(font_size),
                            TextColor(Color::WHITE),
                            Anchor::CENTER_LEFT,
                            label_transform(row),
                            Pickable::IGNORE,
                            ChildOf(entity),
                        ))
                        .id();
                    ListRow { panel, icon, label }
                })
                .collect();
            view.list = Some(AnimationList { rows });
            continue;
        };

        for (index, row) in list.rows.iter().enumerate() {
            let rect = layout.row(index);
            let playing = animations.is_playing(object.id, index);
            for (part, rect, layer, color, image) in [
                (row.panel, rect, 1.0, row_color(playing), None),
                (
                    row.icon,
                    layout.icon(rect),
                    2.0,
                    Color::WHITE,
                    Some(icon_for(playing)),
                ),
            ] {
                let Ok((transform, mut sprite)) = parts.get_mut(part) else {
                    continue;
                };
                transform
                    .map_unchanged(|transform| &mut transform.translation)
                    .set_if_neq(place(rect, layer));
                sprite
                    .reborrow()
                    .map_unchanged(|sprite| &mut sprite.custom_size)
                    .set_if_neq(Some(rect.size()));
                sprite
                    .reborrow()
                    .map_unchanged(|sprite| &mut sprite.color)
                    .set_if_neq(color);
                if let Some(image) = image
                    && sprite.image != image
                {
                    sprite.image = image;
                }
            }
            if let Ok((mut transform, font)) = labels.get_mut(row.label) {
                transform.set_if_neq(label_transform(rect));
                // A new size lays the text out again, so it changes in half octaves.
                font.map_unchanged(|font| &mut font.font_size)
                    .set_if_neq(FontSize::Px(font_size));
            }
        }
    }
}

/// The font size that draws text `height` board units tall sharply at the board's zoom,
/// rounded up to half octaves.
fn label_font_size(height: f32, scale: f32) -> f32 {
    let screen = height / scale;
    if !screen.is_finite() || screen <= 0.0 {
        return FONT_SIZE;
    }
    ((screen.log2() * 2.0).ceil() * 0.5)
        .exp2()
        .clamp(MIN_FONT_SIZE, MAX_FONT_SIZE)
}

fn row_color(playing: bool) -> Color {
    if playing { PLAYING_PANEL } else { PANEL }
}

/// Shortens a name to `glyphs` characters, marking the cut with an ellipsis.
fn fit_label(name: &str, glyphs: usize) -> String {
    if name.chars().count() <= glyphs {
        return name.to_owned();
    }
    let mut label: String = name.chars().take(glyphs.saturating_sub(1)).collect();
    if glyphs > 0 {
        label.push('…');
    }
    label
}

fn stop_distance(x: f32, y: f32) -> f32 {
    (x - 12.0).abs().max((y - 12.0).abs()) - 5.5
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_sits_right_of_the_item_and_scales_with_it() {
        let body = Rect::from_center_size(Vec2::ZERO, Vec2::new(800.0, 400.0));
        let names = AnimationNames::new(vec!["Walk".into(), "Run".into()]);
        assert_eq!(names.glyphs, 4);
        let layout = names.layout(body);
        // The label takes four glyphs.
        let width = ROW_HEIGHT + 4.0 * FONT_SIZE * GLYPH_ADVANCE + LABEL_PADDING;
        assert_eq!(layout.row(0), Rect::new(408.0, 176.0, 408.0 + width, 200.0));
        assert_eq!(layout.row_at(Vec2::new(420.0, 190.0), 2), Some(0));
        assert_eq!(layout.row_at(Vec2::new(420.0, 160.0), 2), Some(1));
        // Nothing between rows, after the last one, past the longest label or on the item.
        assert_eq!(layout.row_at(Vec2::new(420.0, 175.0), 2), None);
        assert_eq!(layout.row_at(Vec2::new(420.0, 140.0), 2), None);
        assert_eq!(
            layout.row_at(Vec2::new(408.0 + width + 1.0, 190.0), 2),
            None
        );
        assert_eq!(layout.row_at(Vec2::new(390.0, 190.0), 2), None);
        assert_eq!(
            layout.bounds(2),
            Rect::new(408.0, 150.0, 408.0 + width, 200.0)
        );

        // An item twice the size has a list twice the size.
        let large = names.layout(Rect::from_center_size(Vec2::ZERO, Vec2::new(1600.0, 800.0)));
        assert_eq!(large.row(0).size(), layout.row(0).size() * 2.0);
    }

    #[test]
    fn presses_start_and_stop_each_animation() {
        let id = Uuid::new_v4();
        let mut animations = ModelAnimations::default();
        assert!(!animations.toggle(id, 1));
        assert!(!animations.toggle(id, 0));
        assert!(animations.is_playing(id, 0) && animations.is_playing(id, 1));
        assert!(animations.toggle(id, 1));
        assert!(!animations.is_playing(id, 1));
        assert!(animations.is_animating(id));
        assert!(animations.toggle(id, 0));
        assert!(!animations.is_animating(id));
    }

    #[test]
    fn labels_match_the_screen_in_half_octaves() {
        assert_eq!(label_font_size(13.0, 1.0), 2.0f32.powf(4.0));
        assert_eq!(label_font_size(13.0, 0.5), 2.0f32.powf(5.0));
        assert_eq!(label_font_size(13.0, 100.0), MIN_FONT_SIZE);
        assert_eq!(label_font_size(13.0, 0.001), MAX_FONT_SIZE);
    }

    #[test]
    fn long_names_end_with_an_ellipsis() {
        assert_eq!(fit_label("Walk", 4), "Walk");
        assert_eq!(fit_label("Walking", 4), "Wal…");
        assert_eq!(fit_label("Walking", 0), "");
    }
}
