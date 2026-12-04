use bevy::{
    ecs::system::SystemState,
    input::{ButtonState, keyboard::KeyboardInput},
    prelude::*,
    window::{CursorIcon, PrimaryWindow, SystemCursorIcon, WindowEvent},
};

use super::{
    CanvasCamera, SHORTCUT_MODIFIERS,
    history::{GeometryChange, HistoryStep, ImageEdit, ImageGeometry, ImageHistory, ImageSnapshot},
    images::BoardImage,
    navigate_canvas,
    rectangle_outline::RectangleOutline,
    screen_offset,
};

const CORNERS: [Vec2; 4] = [
    Vec2::new(-1.0, 1.0),
    Vec2::new(1.0, 1.0),
    Vec2::new(-1.0, -1.0),
    Vec2::new(1.0, -1.0),
];
const HANDLE_RADIUS: f32 = 6.0;
const HANDLE_HIT_RADIUS: f32 = 8.0;
const HANDLE_OUTLINE: f32 = 1.25;
const HANDLE_DEPTH: f32 = 200.0;
const SELECTION_OUTLINE_DEPTH: f32 = HANDLE_DEPTH - 1.0;
const SELECTION_OUTLINE_THICKNESS: f32 = 2.0;
const SELECTION_BLUE: Color = Color::srgb_u8(72, 148, 255);
const MARQUEE_FILL_OPACITY: f32 = 0.18;
const MIN_SELECTION_LONG_EDGE: f32 = 16.0;
const SHIFT_KEYS: [KeyCode; 2] = [KeyCode::ShiftLeft, KeyCode::ShiftRight];

pub(super) struct ImageEditingPlugin;

#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct EditImages;

impl Plugin for ImageEditingPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<ImageSelection>()
            .init_resource::<ImageHistory>()
            .add_systems(Startup, spawn_selection_overlay)
            .add_systems(
                Update,
                (edit_images.in_set(EditImages), sync_selection_overlay)
                    .chain()
                    .after(navigate_canvas),
            );
    }
}

#[derive(Resource, Default)]
pub(super) struct ImageSelection {
    images: Vec<Entity>,
    drag: Option<Drag>,
}

impl ImageSelection {
    pub(super) fn is_dragging(&self) -> bool {
        matches!(self.drag, Some(Drag::Transform(_)))
    }

    fn bounds(&self, bounds_of: impl FnMut(Entity) -> Option<Rect>) -> Option<Rect> {
        self.images
            .iter()
            .copied()
            .filter_map(bounds_of)
            .reduce(|bounds, image| bounds.union(image))
    }

    fn marquee_bounds(&self) -> Option<Rect> {
        match self.drag {
            Some(Drag::Marquee { start, end }) if start != end => {
                Some(Rect::from_corners(start, end))
            }
            _ => None,
        }
    }
}

#[derive(Component)]
struct ResizeHandle(Vec2);

#[derive(Component)]
struct ImageSelectionOutline;

#[derive(Component)]
struct MarqueeFill;

enum Drag {
    Marquee { start: Vec2, end: Vec2 },
    Transform(ImageDrag),
}

struct ImageDrag {
    kind: DragKind,
    start: Vec2,
    images: Vec<(Entity, ImageGeometry)>,
}

#[derive(Clone, Copy)]
enum DragKind {
    Move,
    Resize {
        corner: Vec2,
        anchor: Vec2,
        diagonal: Vec2,
        offset: Vec2,
        min_scale: f32,
    },
}

type EditableImages = QueryState<(
    Entity,
    &'static BoardImage,
    &'static mut Transform,
    &'static mut Sprite,
)>;

type EditingInput<'w, 's> = (
    Single<'w, 's, (Entity, &'static Window, Option<&'static CursorIcon>), With<PrimaryWindow>>,
    Single<'w, 's, (&'static Transform, &'static Projection), With<CanvasCamera>>,
    MessageReader<'w, 's, WindowEvent>,
);

#[derive(Default)]
struct EditorInput {
    pointer: Option<Vec2>,
    modifiers: ButtonInput<KeyCode>,
    events: Vec<WindowEvent>,
}

// Apply edits in input order, including history actions that spawn or despawn entities.
fn edit_images(
    world: &mut World,
    input: &mut SystemState<EditingInput>,
    images: &mut EditableImages,
    mut local: Local<EditorInput>,
) {
    let Ok((window, camera, mut events)) = input.get_mut(world) else {
        return;
    };
    let (window_entity, window, cursor_icon) = *window;
    let (camera_transform, Projection::Orthographic(projection)) = *camera else {
        return;
    };
    let viewport = Rect::from_corners(Vec2::ZERO, window.size());
    let scale = projection.scale;
    let focused = window.focused;
    let cursor_icon = cursor_icon.and_then(CursorIcon::as_system).copied();
    let center = camera_transform.translation.truncate();
    let to_world = |point| center + screen_offset(point, viewport.size()) * scale;

    let EditorInput {
        pointer,
        modifiers,
        events: buffered,
    } = &mut *local;
    buffered.extend(
        events
            .read()
            .filter(|event| match event {
                WindowEvent::CursorMoved(event) => event.window == window_entity,
                WindowEvent::CursorLeft(event) => event.window == window_entity,
                WindowEvent::WindowFocused(event) => event.window == window_entity,
                WindowEvent::MouseButtonInput(event) => {
                    event.window == window_entity && event.button == MouseButton::Left
                }
                WindowEvent::KeyboardInput(event) => event.window == window_entity,
                _ => false,
            })
            .cloned(),
    );

    world.resource_scope(|world, mut selection: Mut<ImageSelection>| {
        for event in buffered.drain(..) {
            match event {
                WindowEvent::CursorMoved(event) => *pointer = Some(event.position),
                WindowEvent::CursorLeft(_) => {
                    if let Some(position) = pointer.take() {
                        apply_drag(world, images, &mut selection, to_world(position));
                    }
                }
                WindowEvent::WindowFocused(event) if !event.focused => {
                    modifiers.reset_all();
                    finish_drag(world, images, &mut selection);
                }
                WindowEvent::MouseButtonInput(event) => match event.state {
                    ButtonState::Pressed => {
                        if focused && let Some(position) = pointer.filter(|p| viewport.contains(*p))
                        {
                            finish_drag(world, images, &mut selection);
                            begin_drag(world, images, &mut selection, to_world(position), scale);
                        }
                    }
                    ButtonState::Released => {
                        if let Some(position) = *pointer {
                            apply_drag(world, images, &mut selection, to_world(position));
                        }
                        finish_drag(world, images, &mut selection);
                    }
                },
                WindowEvent::KeyboardInput(event) if focused => {
                    if let Some(shortcut) = edit_shortcut(&event, modifiers) {
                        if let Some(position) = *pointer {
                            apply_drag(world, images, &mut selection, to_world(position));
                        }
                        finish_drag(world, images, &mut selection);
                        match shortcut {
                            EditShortcut::Delete => delete_selection(world, images, &mut selection),
                            EditShortcut::History(step) => {
                                ImageHistory::step(world, step);
                                selection
                                    .images
                                    .retain(|&entity| world.get::<BoardImage>(entity).is_some());
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        if !focused {
            modifiers.reset_all();
            finish_drag(world, images, &mut selection);
        }
        if let Some(position) = *pointer {
            apply_drag(world, images, &mut selection, to_world(position));
        }

        let icon = pointer
            .filter(|p| focused && viewport.contains(*p))
            .map_or(SystemCursorIcon::Default, |position| {
                cursor_at(world, images, &selection, to_world(position), scale)
            });
        if cursor_icon != Some(icon) {
            world
                .entity_mut(window_entity)
                .insert(CursorIcon::from(icon));
        }
    });
}

enum EditShortcut {
    Delete,
    History(HistoryStep),
}

fn edit_shortcut(
    event: &KeyboardInput,
    modifiers: &mut ButtonInput<KeyCode>,
) -> Option<EditShortcut> {
    let key = event.key_code;
    if SHORTCUT_MODIFIERS.contains(&key) || SHIFT_KEYS.contains(&key) {
        match event.state {
            ButtonState::Pressed => modifiers.press(key),
            ButtonState::Released => modifiers.release(key),
        }
        return None;
    }
    if event.state != ButtonState::Pressed || event.repeat {
        return None;
    }
    if matches!(key, KeyCode::Delete | KeyCode::Backspace) {
        return Some(EditShortcut::Delete);
    }
    if !modifiers.any_pressed(SHORTCUT_MODIFIERS) {
        return None;
    }
    let step = match key {
        KeyCode::KeyZ if modifiers.any_pressed(SHIFT_KEYS) => HistoryStep::Redo,
        KeyCode::KeyZ => HistoryStep::Undo,
        KeyCode::KeyY if !cfg!(target_os = "macos") => HistoryStep::Redo,
        _ => return None,
    };
    Some(EditShortcut::History(step))
}

fn delete_selection(
    world: &mut World,
    images: &mut EditableImages,
    selection: &mut ImageSelection,
) {
    let mut deleted = Vec::with_capacity(selection.images.len());
    for entity in selection.images.drain(..) {
        let Ok((_, image, transform, sprite)) = images.get(world, entity) else {
            continue;
        };
        deleted.push(ImageSnapshot {
            image: image.clone(),
            transform: *transform,
            sprite: sprite.clone(),
        });
        world.despawn(entity);
    }
    if !deleted.is_empty() {
        world
            .resource_mut::<ImageHistory>()
            .record(ImageEdit::Delete(deleted));
    }
}

fn finish_drag(world: &mut World, images: &mut EditableImages, selection: &mut ImageSelection) {
    let area = selection.marquee_bounds();
    let drag = selection.drag.take();
    if let Some(area) = area {
        selection.images.extend(
            images
                .iter(world)
                .filter_map(|(entity, _, transform, sprite)| {
                    let bounds = image_bounds(transform, sprite)?;
                    (bounds.min.cmple(area.max).all() && area.min.cmple(bounds.max).all())
                        .then_some(entity)
                }),
        );
        return;
    }
    let Some(Drag::Transform(drag)) = drag else {
        return;
    };
    let changes: Vec<_> = drag
        .images
        .into_iter()
        .filter_map(|(entity, before)| {
            let (_, image, transform, sprite) = images.get(world, entity).ok()?;
            let after = ImageGeometry::read(transform, sprite);
            (before != after).then_some(GeometryChange {
                image: image.id,
                before,
                after,
            })
        })
        .collect();
    if !changes.is_empty() {
        world
            .resource_mut::<ImageHistory>()
            .record(ImageEdit::Geometry(changes));
    }
}

fn cursor_at(
    world: &World,
    images: &mut EditableImages,
    selection: &ImageSelection,
    point: Vec2,
    scale: f32,
) -> SystemCursorIcon {
    match &selection.drag {
        Some(Drag::Marquee { .. }) => SystemCursorIcon::Crosshair,
        Some(Drag::Transform(drag)) => match drag.kind {
            DragKind::Resize { corner, .. } => resize_cursor(corner),
            DragKind::Move => SystemCursorIcon::Grabbing,
        },
        None => {
            let Some(bounds) = selection_bounds(world, images, selection) else {
                return SystemCursorIcon::Default;
            };
            if let Some(corner) = corner_at(bounds, point, scale) {
                resize_cursor(corner)
            } else if bounds.contains(point)
                && image_at(world, images, point)
                    .is_some_and(|entity| selection.images.contains(&entity))
            {
                SystemCursorIcon::Grab
            } else {
                SystemCursorIcon::Default
            }
        }
    }
}

fn begin_drag(
    world: &World,
    images: &mut EditableImages,
    selection: &mut ImageSelection,
    point: Vec2,
    scale: f32,
) {
    let kind = if let Some(bounds) = selection_bounds(world, images, selection)
        && let Some(corner) = corner_at(bounds, point, scale)
    {
        let diagonal = bounds.size() * corner;
        DragKind::Resize {
            corner,
            anchor: corner_position(bounds, -corner),
            diagonal,
            offset: corner_position(bounds, corner) - point,
            min_scale: (MIN_SELECTION_LONG_EDGE * scale / bounds.size().max_element()).min(1.0),
        }
    } else if let Some(entity) = image_at(world, images, point) {
        if !selection.images.contains(&entity) {
            selection.images.clear();
            selection.images.push(entity);
        }
        DragKind::Move
    } else {
        selection.images.clear();
        selection.drag = Some(Drag::Marquee {
            start: point,
            end: point,
        });
        return;
    };

    let original_geometry = selection
        .images
        .iter()
        .filter_map(|&entity| {
            let (_, _, transform, sprite) = images.get(world, entity).ok()?;
            Some((entity, ImageGeometry::read(transform, sprite)))
        })
        .collect();
    selection.drag = Some(Drag::Transform(ImageDrag {
        kind,
        start: point,
        images: original_geometry,
    }));
}

fn apply_drag(
    world: &mut World,
    images: &mut EditableImages,
    selection: &mut ImageSelection,
    point: Vec2,
) {
    let drag = match &mut selection.drag {
        Some(Drag::Marquee { end, .. }) => {
            *end = point;
            return;
        }
        Some(Drag::Transform(drag)) => drag,
        None => return,
    };
    let (anchor, scale, offset) = match drag.kind {
        DragKind::Move => (Vec2::ZERO, 1.0, point - drag.start),
        DragKind::Resize { anchor, .. } if point == drag.start => (anchor, 1.0, Vec2::ZERO),
        DragKind::Resize {
            anchor,
            diagonal,
            offset,
            min_scale,
            ..
        } => {
            // Use the selection's diagonal to keep all sizes and distances proportional.
            let displacement = point + offset - anchor;
            let scale = (displacement.dot(diagonal) / diagonal.length_squared()).max(min_scale);
            (anchor, scale, Vec2::ZERO)
        }
    };
    for &(entity, before) in &drag.images {
        let Ok((_, _, transform, sprite)) = images.get_mut(world, entity) else {
            continue;
        };
        let center = before.translation.truncate();
        let center = center + (center - anchor) * (scale - 1.0) + offset;
        ImageGeometry {
            translation: center.extend(before.translation.z),
            size: before.size.map(|size| size * scale),
        }
        .apply(transform, sprite);
    }
}

fn selection_bounds(
    world: &World,
    images: &mut EditableImages,
    selection: &ImageSelection,
) -> Option<Rect> {
    selection.bounds(|entity| {
        let (_, _, transform, sprite) = images.get(world, entity).ok()?;
        image_bounds(transform, sprite)
    })
}

fn image_at(world: &World, images: &mut EditableImages, point: Vec2) -> Option<Entity> {
    images
        .iter(world)
        .filter(|(_, _, transform, sprite)| {
            image_bounds(transform, sprite).is_some_and(|bounds| bounds.contains(point))
        })
        .max_by(|left, right| left.2.translation.z.total_cmp(&right.2.translation.z))
        .map(|(entity, _, _, _)| entity)
}

fn image_bounds(transform: &Transform, sprite: &Sprite) -> Option<Rect> {
    Some(Rect::from_center_size(
        transform.translation.truncate(),
        sprite.custom_size?,
    ))
}

fn corner_position(bounds: Rect, corner: Vec2) -> Vec2 {
    bounds.center() + bounds.half_size() * corner
}

fn corner_at(bounds: Rect, point: Vec2, scale: f32) -> Option<Vec2> {
    let mut radius = HANDLE_HIT_RADIUS * scale;
    if bounds.contains(point) {
        // Leave room to grab the body of an image that is small at the current zoom.
        radius = radius.min(bounds.half_size().min_element());
    }
    CORNERS
        .into_iter()
        .map(|corner| {
            (
                corner,
                corner_position(bounds, corner).distance_squared(point),
            )
        })
        .filter(|(_, distance)| *distance <= radius * radius)
        .min_by(|left, right| left.1.total_cmp(&right.1))
        .map(|(corner, _)| corner)
}

fn resize_cursor(corner: Vec2) -> SystemCursorIcon {
    if corner.x == corner.y {
        SystemCursorIcon::NeswResize
    } else {
        SystemCursorIcon::NwseResize
    }
}

fn spawn_selection_overlay(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<ColorMaterial>>,
) {
    let rectangle = meshes.add(Rectangle::new(1.0, 1.0));
    RectangleOutline::spawn(
        &mut commands,
        rectangle.clone(),
        materials.add(SELECTION_BLUE),
    )
    .insert(ImageSelectionOutline)
    .with_child((
        MarqueeFill,
        Mesh2d(rectangle),
        MeshMaterial2d(materials.add(SELECTION_BLUE.with_alpha(MARQUEE_FILL_OPACITY))),
        Transform::from_xyz(0.0, 0.0, -1.0),
        Visibility::Hidden,
        Pickable::IGNORE,
    ));

    let circle = meshes.add(Circle::new(1.0));
    let outline = materials.add(Color::BLACK);
    let fill = materials.add(Color::WHITE);
    let fill_scale = (HANDLE_RADIUS - HANDLE_OUTLINE) / HANDLE_RADIUS;

    for corner in CORNERS {
        commands
            .spawn((
                ResizeHandle(corner),
                Mesh2d(circle.clone()),
                MeshMaterial2d(outline.clone()),
                Visibility::Hidden,
                Pickable::IGNORE,
            ))
            .with_child((
                Mesh2d(circle.clone()),
                MeshMaterial2d(fill.clone()),
                Transform::from_xyz(0.0, 0.0, 0.1)
                    .with_scale(Vec3::new(fill_scale, fill_scale, 1.0)),
                Pickable::IGNORE,
            ));
    }
}

fn sync_selection_overlay(
    selection: Res<ImageSelection>,
    camera: Single<&Projection, With<CanvasCamera>>,
    images: Query<(&Transform, &Sprite), With<BoardImage>>,
    mut handles: Query<(&ResizeHandle, &mut Transform, &mut Visibility), Without<BoardImage>>,
    outline: Single<
        (&mut RectangleOutline, &mut Transform, &mut Visibility),
        (
            With<ImageSelectionOutline>,
            Without<BoardImage>,
            Without<ResizeHandle>,
        ),
    >,
    fill: Single<
        (&mut Transform, &mut Visibility),
        (
            With<MarqueeFill>,
            Without<BoardImage>,
            Without<ResizeHandle>,
            Without<ImageSelectionOutline>,
        ),
    >,
) {
    let Projection::Orthographic(projection) = *camera else {
        return;
    };
    let bounds = selection.bounds(|entity| {
        let (transform, sprite) = images.get(entity).ok()?;
        image_bounds(transform, sprite)
    });
    let radius = HANDLE_RADIUS * projection.scale;
    let (mut outline, mut transform, mut visibility) = outline.into_inner();
    let marquee = selection.marquee_bounds();

    if let Some(bounds) = marquee.or(bounds) {
        outline.set_if_neq(RectangleOutline {
            size: bounds.size(),
            thickness: SELECTION_OUTLINE_THICKNESS * projection.scale,
        });
        transform.set_if_neq(Transform::from_translation(
            bounds.center().extend(SELECTION_OUTLINE_DEPTH),
        ));
        visibility.set_if_neq(Visibility::Visible);
    } else {
        visibility.set_if_neq(Visibility::Hidden);
    }

    let (fill_transform, mut fill_visibility) = fill.into_inner();
    if let Some(area) = marquee
        && area.size().min_element() > 0.0
    {
        fill_transform
            .map_unchanged(|transform| &mut transform.scale)
            .set_if_neq(area.size().extend(1.0));
        fill_visibility.set_if_neq(Visibility::Visible);
    } else {
        fill_visibility.set_if_neq(Visibility::Hidden);
    }

    for (handle, mut transform, mut visibility) in &mut handles {
        if let Some(bounds) = bounds {
            transform.set_if_neq(
                Transform::from_translation(corner_position(bounds, handle.0).extend(HANDLE_DEPTH))
                    .with_scale(Vec3::new(radius, radius, 1.0)),
            );
            visibility.set_if_neq(Visibility::Visible);
        } else {
            visibility.set_if_neq(Visibility::Hidden);
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use bevy::{
        input::{keyboard::Key, mouse::MouseButtonInput},
        window::CursorMoved,
    };

    use crate::canvas::rectangle_outline::RectangleOutlinePlugin;

    fn test_app(scale: f32) -> (App, Entity) {
        let mut app = App::new();
        app.init_resource::<Assets<Mesh>>()
            .init_resource::<Assets<ColorMaterial>>()
            .add_message::<WindowEvent>()
            .add_plugins((RectangleOutlinePlugin, ImageEditingPlugin));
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
        app.world_mut().spawn((
            CanvasCamera,
            Transform::IDENTITY,
            Projection::Orthographic(OrthographicProjection {
                scale,
                ..OrthographicProjection::default_2d()
            }),
        ));
        (app, window)
    }

    fn spawn_image(app: &mut App, depth: f32) -> Entity {
        app.world_mut()
            .spawn((
                BoardImage {
                    id: uuid::Uuid::new_v4(),
                    asset: "assets/test.png".into(),
                    source: Image::default().into(),
                },
                Sprite {
                    custom_size: Some(Vec2::new(120.0, 80.0)),
                    ..default()
                },
                Transform::from_xyz(0.0, 0.0, depth),
            ))
            .id()
    }

    fn set_image_position(app: &mut App, image: Entity, position: Vec2) {
        let mut transform = app.world_mut().get_mut::<Transform>(image).unwrap();
        transform.translation = position.extend(transform.translation.z);
    }

    fn point_at(app: &mut App, window: Entity, x: f32, y: f32) {
        app.world_mut()
            .write_message(WindowEvent::CursorMoved(CursorMoved {
                window,
                position: Vec2::new(x, y),
                delta: None,
            }));
    }

    fn click(app: &mut App, window: Entity, state: ButtonState) {
        app.world_mut()
            .write_message(WindowEvent::MouseButtonInput(MouseButtonInput {
                window,
                button: MouseButton::Left,
                state,
            }));
    }

    fn key(app: &mut App, window: Entity, key_code: KeyCode, logical_key: Key, state: ButtonState) {
        app.world_mut()
            .write_message(WindowEvent::KeyboardInput(KeyboardInput {
                key_code,
                logical_key,
                state,
                text: None,
                repeat: false,
                window,
            }));
    }

    pub(in crate::canvas) fn queue_history_key(app: &mut App, window: Entity, step: HistoryStep) {
        let modifier = if cfg!(target_os = "macos") {
            Key::Super
        } else {
            Key::Control
        };
        key(
            app,
            window,
            SHORTCUT_MODIFIERS[0],
            modifier.clone(),
            ButtonState::Pressed,
        );
        if matches!(step, HistoryStep::Redo) {
            key(
                app,
                window,
                KeyCode::ShiftLeft,
                Key::Shift,
                ButtonState::Pressed,
            );
        }
        key(
            app,
            window,
            KeyCode::KeyZ,
            Key::Character("z".into()),
            ButtonState::Pressed,
        );
        key(
            app,
            window,
            KeyCode::KeyZ,
            Key::Character("z".into()),
            ButtonState::Released,
        );
        if matches!(step, HistoryStep::Redo) {
            key(
                app,
                window,
                KeyCode::ShiftLeft,
                Key::Shift,
                ButtonState::Released,
            );
        }
        key(
            app,
            window,
            SHORTCUT_MODIFIERS[0],
            modifier,
            ButtonState::Released,
        );
    }

    fn cursor(app: &App, window: Entity) -> SystemCursorIcon {
        *app.world()
            .get::<CursorIcon>(window)
            .unwrap()
            .as_system()
            .unwrap()
    }

    fn shown_handles(app: &mut App) -> Vec<Transform> {
        let world = app.world_mut();
        world
            .query_filtered::<(&Visibility, &Transform), With<ResizeHandle>>()
            .iter(world)
            .filter_map(|(visibility, transform)| {
                (*visibility == Visibility::Visible).then_some(*transform)
            })
            .collect()
    }

    #[test]
    fn selects_and_moves_the_top_image_and_clicking_empty_space_clears_selection() {
        let (mut app, window) = test_app(1.0);
        let back = spawn_image(&mut app, 0.0);
        let front = spawn_image(&mut app, 1.0);
        point_at(&mut app, window, 410.0, 290.0);
        click(&mut app, window, ButtonState::Pressed);
        click(&mut app, window, ButtonState::Released);
        app.update();

        assert_eq!(app.world().resource::<ImageSelection>().images, [front]);
        assert_eq!(cursor(&app, window), SystemCursorIcon::Grab);
        assert_eq!(shown_handles(&mut app).len(), 4);

        click(&mut app, window, ButtonState::Pressed);
        app.update();
        assert_eq!(cursor(&app, window), SystemCursorIcon::Grabbing);

        point_at(&mut app, window, 460.0, 310.0);
        click(&mut app, window, ButtonState::Released);
        point_at(&mut app, window, 470.0, 310.0);
        app.update();

        assert_eq!(
            app.world().get::<Transform>(front).unwrap().translation,
            Vec3::new(50.0, -20.0, 1.0)
        );
        assert_eq!(
            app.world().get::<Transform>(back).unwrap().translation,
            Vec3::ZERO
        );
        assert_eq!(cursor(&app, window), SystemCursorIcon::Grab);

        point_at(&mut app, window, 620.0, 420.0);
        click(&mut app, window, ButtonState::Pressed);
        click(&mut app, window, ButtonState::Released);
        app.update();

        assert!(app.world().resource::<ImageSelection>().images.is_empty());
        assert_eq!(cursor(&app, window), SystemCursorIcon::Default);
        assert!(shown_handles(&mut app).is_empty());
    }

    #[test]
    fn marquee_selects_partial_intersections_and_shows_the_group_bounds() {
        let (mut app, window) = test_app(1.0);
        let left = spawn_image(&mut app, 0.0);
        let right = spawn_image(&mut app, 1.0);
        let outside = spawn_image(&mut app, 2.0);
        set_image_position(&mut app, left, Vec2::new(-80.0, 0.0));
        set_image_position(&mut app, right, Vec2::new(70.0, 40.0));
        set_image_position(&mut app, outside, Vec2::new(195.0, 0.0));

        // Drag from the bottom right toward the top left, just touching the right image.
        point_at(&mut app, window, 410.0, 330.0);
        click(&mut app, window, ButtonState::Pressed);
        point_at(&mut app, window, 360.0, 282.0);
        app.update();
        assert_eq!(cursor(&app, window), SystemCursorIcon::Crosshair);
        assert!(shown_handles(&mut app).is_empty());

        let world = app.world_mut();
        let outline = world
            .query_filtered::<Entity, With<ImageSelectionOutline>>()
            .single(world)
            .unwrap();
        assert_eq!(
            world.get::<RectangleOutline>(outline).unwrap().size,
            Vec2::new(50.0, 48.0)
        );
        let fill = world
            .query_filtered::<Entity, With<MarqueeFill>>()
            .single(world)
            .unwrap();
        assert_eq!(world.get::<Visibility>(fill), Some(&Visibility::Visible));
        assert_eq!(
            world.get::<Transform>(fill).unwrap().scale,
            Vec3::new(50.0, 48.0, 1.0)
        );
        let material = &world.get::<MeshMaterial2d<ColorMaterial>>(fill).unwrap().0;
        let material = world
            .resource::<Assets<ColorMaterial>>()
            .get(material)
            .unwrap();
        assert_eq!(
            material.color,
            SELECTION_BLUE.with_alpha(MARQUEE_FILL_OPACITY)
        );

        click(&mut app, window, ButtonState::Released);
        app.update();
        let world = app.world();
        assert_eq!(world.get::<Visibility>(fill), Some(&Visibility::Hidden));
        let selection = &world.resource::<ImageSelection>().images;
        assert_eq!(selection.len(), 2);
        assert!(selection.contains(&left) && selection.contains(&right));
        assert_eq!(
            world.get::<RectangleOutline>(outline).unwrap().size,
            Vec2::new(270.0, 120.0)
        );
        let center = world
            .get::<Transform>(outline)
            .unwrap()
            .translation
            .truncate();
        assert_eq!(center, Vec2::new(-5.0, 20.0));
        let handles = shown_handles(&mut app);
        assert_eq!(handles.len(), 4);
        for corner in CORNERS {
            let expected = center + Vec2::new(135.0, 60.0) * corner;
            assert!(
                handles
                    .iter()
                    .any(|handle| handle.translation.truncate() == expected)
            );
        }
    }

    #[test]
    fn edits_selected_images_together_and_records_each_gesture_once() {
        let (mut app, window) = test_app(1.0);
        let left = spawn_image(&mut app, 0.0);
        let right = spawn_image(&mut app, 1.0);
        set_image_position(&mut app, left, Vec2::new(-80.0, 0.0));
        set_image_position(&mut app, right, Vec2::new(70.0, 40.0));
        app.world_mut()
            .get_mut::<Sprite>(right)
            .unwrap()
            .custom_size = Some(Vec2::new(60.0, 40.0));
        let read_geometry = |app: &App| {
            [left, right].map(|entity| {
                let world = app.world();
                ImageGeometry::read(
                    world.get::<Transform>(entity).unwrap(),
                    world.get::<Sprite>(entity).unwrap(),
                )
            })
        };
        let initial = read_geometry(&app);

        point_at(&mut app, window, 230.0, 360.0);
        click(&mut app, window, ButtonState::Pressed);
        point_at(&mut app, window, 510.0, 220.0);
        click(&mut app, window, ButtonState::Released);
        app.update();

        point_at(&mut app, window, 320.0, 300.0);
        click(&mut app, window, ButtonState::Pressed);
        point_at(&mut app, window, 340.0, 310.0);
        click(&mut app, window, ButtonState::Released);
        app.update();
        let moved = read_geometry(&app);
        for (before, after) in initial.into_iter().zip(moved) {
            assert_eq!(
                after.translation,
                before.translation + Vec3::new(20.0, -10.0, 0.0)
            );
            assert_eq!(after.size, before.size);
        }

        point_at(&mut app, window, 520.0, 250.0);
        app.update();
        assert_eq!(cursor(&app, window), SystemCursorIcon::NeswResize);
        click(&mut app, window, ButtonState::Pressed);
        point_at(&mut app, window, 580.0, 225.0);
        app.update();
        assert_eq!(read_geometry(&app)[0].size, Some(Vec2::new(150.0, 100.0)));
        point_at(&mut app, window, 640.0, 200.0);
        click(&mut app, window, ButtonState::Released);
        app.update();

        let resized = read_geometry(&app);
        assert_eq!(resized[0].translation, Vec3::new(-30.0, 10.0, 0.0));
        assert_eq!(resized[0].size, Some(Vec2::new(180.0, 120.0)));
        assert_eq!(resized[1].translation, Vec3::new(195.0, 70.0, 1.0));
        assert_eq!(resized[1].size, Some(Vec2::new(90.0, 60.0)));

        for (step, expected) in [
            (HistoryStep::Undo, moved),
            (HistoryStep::Undo, initial),
            (HistoryStep::Redo, moved),
            (HistoryStep::Redo, resized),
        ] {
            queue_history_key(&mut app, window, step);
            app.update();
            assert_eq!(read_geometry(&app), expected);
        }

        key(
            &mut app,
            window,
            KeyCode::Delete,
            Key::Delete,
            ButtonState::Pressed,
        );
        app.update();
        assert!(app.world().get_entity(left).is_err());
        assert!(app.world().get_entity(right).is_err());
        queue_history_key(&mut app, window, HistoryStep::Undo);
        app.update();
        let world = app.world_mut();
        let mut restored: Vec<_> = world
            .query_filtered::<(&Transform, &Sprite), With<BoardImage>>()
            .iter(world)
            .map(|(transform, sprite)| ImageGeometry::read(transform, sprite))
            .collect();
        restored.sort_by(|left, right| left.translation.z.total_cmp(&right.translation.z));
        assert_eq!(restored, resized);
    }

    #[test]
    fn selection_outline_tracks_the_image_and_keeps_its_screen_thickness() {
        let (mut app, window) = test_app(2.0);
        let image = spawn_image(&mut app, 1.0);
        app.update();

        let world = app.world_mut();
        let outline = world
            .query_filtered::<Entity, With<ImageSelectionOutline>>()
            .single(world)
            .unwrap();
        assert_eq!(world.get::<Visibility>(outline), Some(&Visibility::Hidden));
        assert!(world.get::<ChildOf>(outline).is_none());

        point_at(&mut app, window, 400.0, 300.0);
        click(&mut app, window, ButtonState::Pressed);
        point_at(&mut app, window, 420.0, 310.0);
        click(&mut app, window, ButtonState::Released);
        app.update();

        let world = app.world_mut();
        assert_eq!(world.get::<Visibility>(outline), Some(&Visibility::Visible));
        let translation = world.get::<Transform>(outline).unwrap().translation;
        let image_transform = world.get::<Transform>(image).unwrap();
        assert_eq!(
            translation.truncate(),
            image_transform.translation.truncate()
        );
        assert!(translation.z > image_transform.translation.z && translation.z < HANDLE_DEPTH);
        let rect = world.get::<RectangleOutline>(outline).unwrap();
        assert_eq!(rect.size, Vec2::new(120.0, 80.0));
        assert_eq!(rect.thickness, SELECTION_OUTLINE_THICKNESS * 2.0);
        let edges: Vec<_> = world
            .get::<Children>(outline)
            .unwrap()
            .into_iter()
            .copied()
            .filter(|&entity| world.get::<MarqueeFill>(entity).is_none())
            .collect();
        assert_eq!(edges.len(), 4);
        for entity in edges {
            let scale = world.get::<Transform>(entity).unwrap().scale.truncate();
            assert_eq!(scale.min_element(), rect.thickness);
        }

        let mut camera = world.query_filtered::<&mut Projection, With<CanvasCamera>>();
        let Projection::Orthographic(projection) = &mut *camera.single_mut(world).unwrap() else {
            panic!("expected an orthographic camera");
        };
        projection.scale = 1.0;
        app.update();
        let rect = app.world().get::<RectangleOutline>(outline).unwrap();
        assert_eq!(rect.size, Vec2::new(120.0, 80.0));
        assert_eq!(rect.thickness, SELECTION_OUTLINE_THICKNESS);

        point_at(&mut app, window, 700.0, 500.0);
        click(&mut app, window, ButtonState::Pressed);
        app.update();
        assert_eq!(
            app.world().get::<Visibility>(outline),
            Some(&Visibility::Hidden)
        );
    }

    #[test]
    fn corner_drag_keeps_the_opposite_corner_and_aspect_ratio_at_non_default_zoom() {
        let (mut app, window) = test_app(2.0);
        let image = spawn_image(&mut app, 1.0);
        point_at(&mut app, window, 400.0, 300.0);
        click(&mut app, window, ButtonState::Pressed);
        click(&mut app, window, ButtonState::Released);
        point_at(&mut app, window, 370.0, 280.0);
        app.update();

        assert_eq!(cursor(&app, window), SystemCursorIcon::NwseResize);
        let handles = shown_handles(&mut app);
        assert_eq!(handles.len(), 4);
        for handle in handles {
            assert_eq!(handle.translation.truncate().abs(), Vec2::new(60.0, 40.0));
            assert_eq!(handle.scale.truncate(), Vec2::splat(12.0));
        }

        point_at(&mut app, window, 432.0, 278.0);
        click(&mut app, window, ButtonState::Pressed);
        app.update();

        assert_eq!(cursor(&app, window), SystemCursorIcon::NeswResize);
        assert_eq!(
            app.world().get::<Sprite>(image).unwrap().custom_size,
            Some(Vec2::new(120.0, 80.0))
        );

        point_at(&mut app, window, 462.0, 258.0);
        app.update();

        assert_eq!(
            app.world().get::<Sprite>(image).unwrap().custom_size,
            Some(Vec2::new(180.0, 120.0))
        );
        assert_eq!(
            app.world().get::<Transform>(image).unwrap().translation,
            Vec3::new(30.0, 20.0, 1.0)
        );
        let world = app.world_mut();
        let outline = world
            .query_filtered::<&RectangleOutline, With<ImageSelectionOutline>>()
            .single(world)
            .unwrap();
        assert_eq!(outline.size, Vec2::new(180.0, 120.0));

        point_at(&mut app, window, 350.0, 345.0);
        click(&mut app, window, ButtonState::Released);
        app.update();

        let size = app
            .world()
            .get::<Sprite>(image)
            .unwrap()
            .custom_size
            .unwrap();
        let center = app
            .world()
            .get::<Transform>(image)
            .unwrap()
            .translation
            .truncate();
        assert!(size.abs_diff_eq(Vec2::new(32.0, 64.0 / 3.0), 0.001));
        assert!((center - size * 0.5).abs_diff_eq(Vec2::new(-60.0, -40.0), 0.001));
    }

    #[test]
    fn undoes_and_redoes_each_drag_and_the_deletion_in_order() {
        let (mut app, window) = test_app(1.0);
        let image = spawn_image(&mut app, 1.0);
        let id = app.world().get::<BoardImage>(image).unwrap().id;
        let geometry = |app: &mut App| {
            let world = app.world_mut();
            world
                .query::<(&BoardImage, &Transform, &Sprite)>()
                .iter(world)
                .find(|(image, _, _)| image.id == id)
                .map(|(_, transform, sprite)| ImageGeometry::read(transform, sprite))
        };
        let initial = geometry(&mut app);

        point_at(&mut app, window, 400.0, 300.0);
        click(&mut app, window, ButtonState::Pressed);
        point_at(&mut app, window, 430.0, 305.0);
        app.update();
        point_at(&mut app, window, 460.0, 310.0);
        click(&mut app, window, ButtonState::Released);
        app.update();
        let moved = geometry(&mut app);
        assert_eq!(moved.unwrap().translation, Vec3::new(60.0, -10.0, 1.0));

        point_at(&mut app, window, 520.0, 270.0);
        click(&mut app, window, ButtonState::Pressed);
        point_at(&mut app, window, 535.0, 260.0);
        app.update();
        point_at(&mut app, window, 550.0, 250.0);
        click(&mut app, window, ButtonState::Released);
        app.update();
        let resized = geometry(&mut app);
        assert_eq!(resized.unwrap().size, Some(Vec2::new(150.0, 100.0)));
        key(
            &mut app,
            window,
            KeyCode::Delete,
            Key::Delete,
            ButtonState::Pressed,
        );
        app.update();
        assert!(geometry(&mut app).is_none());

        for expected in [resized, moved, initial] {
            queue_history_key(&mut app, window, HistoryStep::Undo);
            app.update();
            assert_eq!(geometry(&mut app), expected);
        }
        for expected in [moved, resized, None] {
            queue_history_key(&mut app, window, HistoryStep::Redo);
            app.update();
            assert_eq!(geometry(&mut app), expected);
        }
    }

    #[test]
    fn dragging_an_image_restored_in_the_same_frame_clears_redo() {
        let (mut app, window) = test_app(1.0);
        spawn_image(&mut app, 1.0);
        point_at(&mut app, window, 400.0, 300.0);
        click(&mut app, window, ButtonState::Pressed);
        click(&mut app, window, ButtonState::Released);
        key(
            &mut app,
            window,
            KeyCode::Backspace,
            Key::Backspace,
            ButtonState::Pressed,
        );
        app.update();

        queue_history_key(&mut app, window, HistoryStep::Undo);
        click(&mut app, window, ButtonState::Pressed);
        point_at(&mut app, window, 440.0, 300.0);
        click(&mut app, window, ButtonState::Released);
        queue_history_key(&mut app, window, HistoryStep::Redo);
        app.update();

        let world = app.world_mut();
        let transform = world
            .query_filtered::<&Transform, With<BoardImage>>()
            .single(world)
            .unwrap();
        assert_eq!(transform.translation, Vec3::new(40.0, 0.0, 1.0));
    }
}
