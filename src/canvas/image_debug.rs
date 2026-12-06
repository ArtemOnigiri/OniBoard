use bevy::{
    input::{ButtonState, keyboard::KeyboardInput},
    prelude::*,
    ui::UiSystems,
    window::PrimaryWindow,
};

use super::{
    CanvasCamera,
    board_images::BoardImages,
    images::BoardImage,
    persistence::ImageDescriptions,
    rectangle_outline::{LayoutRectangleOutlines, RectangleOutline},
    screen_offset,
    settings_menu::SettingsMenu,
    setup_canvas,
    voice_search::VoiceSearch,
};

const OUTLINE_COLOR: Color = Color::srgb_u8(255, 48, 48);
const OUTLINE_THICKNESS: f32 = 2.0;
const OUTLINE_GAP: f32 = 2.0;
const OUTLINE_DEPTH_OFFSET: f32 = 0.001;
const TOOLTIP_WIDTH: f32 = 360.0;
const TOOLTIP_MARGIN: f32 = 8.0;
const TOOLTIP_GAP: f32 = 16.0;

pub(super) struct ImageDebugPlugin;

impl Plugin for ImageDebugPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<ImageDebug>()
            .add_systems(Startup, prepare_outline_assets)
            .add_systems(Startup, spawn_description_tooltip.after(setup_canvas))
            .add_systems(
                PostUpdate,
                (
                    toggle_debug,
                    (
                        sync_full_size_outlines.before(LayoutRectangleOutlines),
                        sync_description_tooltip.before(UiSystems::Prepare),
                    ),
                )
                    .chain(),
            );
    }
}

#[derive(Default, Resource)]
struct ImageDebug(bool);

#[derive(Resource)]
struct DebugOutlineAssets {
    rectangle: Handle<Mesh>,
    red: Handle<ColorMaterial>,
}

#[derive(Component)]
struct FullSizeOutline;

#[derive(Component)]
struct DescriptionTooltip;

#[derive(Component)]
struct DescriptionText;

fn prepare_outline_assets(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<ColorMaterial>>,
) {
    commands.insert_resource(DebugOutlineAssets {
        rectangle: meshes.add(Rectangle::new(1.0, 1.0)),
        red: materials.add(OUTLINE_COLOR),
    });
}

fn toggle_debug(
    mut debug: ResMut<ImageDebug>,
    mut keys: MessageReader<KeyboardInput>,
    window: Single<(Entity, &Window), With<PrimaryWindow>>,
    menu: Option<Res<SettingsMenu>>,
) {
    let (window_entity, _) = *window;
    let menu_open = menu.is_some_and(|menu| menu.blocks_board_input());
    for key in keys.read() {
        if !menu_open
            && key.window == window_entity
            && key.key_code == KeyCode::F3
            && key.state == ButtonState::Pressed
            && !key.repeat
        {
            debug.0 = !debug.0;
        }
    }
}

fn sync_full_size_outlines(
    mut commands: Commands,
    debug: Res<ImageDebug>,
    assets: Res<DebugOutlineAssets>,
    window: Single<&Window, With<PrimaryWindow>>,
    camera: Single<(&Transform, &Projection), With<CanvasCamera>>,
    images: Query<(&BoardImage, &Transform, &Sprite)>,
    mut outlines: Query<
        (Entity, &mut RectangleOutline, &mut Transform),
        (
            With<FullSizeOutline>,
            Without<BoardImage>,
            Without<CanvasCamera>,
        ),
    >,
) {
    let mut outlines = outlines.iter_mut();
    if debug.0
        && let (camera, Projection::Orthographic(projection)) = *camera
    {
        let scale = projection.scale;
        let thickness = OUTLINE_THICKNESS * scale;
        let padding = Vec2::splat(2.0 * OUTLINE_GAP * scale + thickness);
        let viewport = Rect::from_center_size(camera.translation.truncate(), window.size() * scale);
        let full_size_images = images.iter().filter_map(|(image, transform, sprite)| {
            if image
                .thumbnail
                .as_ref()
                .is_some_and(|thumbnail| thumbnail.handle == sprite.image)
            {
                return None;
            }
            let size = sprite.custom_size? + padding;
            let position = transform.translation;
            let bounds = Rect::from_center_size(position.truncate(), size);
            (!viewport.intersect(bounds).is_empty()).then_some((size, position))
        });

        for (size, position) in full_size_images {
            let outline = RectangleOutline { size, thickness };
            let transform = Transform::from_translation(position + Vec3::Z * OUTLINE_DEPTH_OFFSET);
            if let Some((_, mut current_outline, mut current_transform)) = outlines.next() {
                current_outline.set_if_neq(outline);
                current_transform.set_if_neq(transform);
            } else {
                RectangleOutline::spawn(
                    &mut commands,
                    assets.rectangle.clone(),
                    assets.red.clone(),
                )
                .insert((FullSizeOutline, outline, transform, Visibility::Visible));
            }
        }
    }
    for (entity, ..) in outlines {
        commands.entity(entity).despawn();
    }
}

fn spawn_description_tooltip(mut commands: Commands, camera: Single<Entity, With<CanvasCamera>>) {
    commands
        .spawn((
            DescriptionTooltip,
            Node {
                display: Display::None,
                ..default()
            },
            UiTargetCamera(*camera),
            GlobalZIndex(i32::MAX - 2),
            BackgroundColor(Color::srgba_u8(35, 38, 45, 245)),
            BorderColor::all(Color::srgb_u8(75, 81, 94)),
            Pickable::IGNORE,
        ))
        .with_child((
            DescriptionText,
            Text::default(),
            TextFont::from_font_size(15.0),
            TextColor(Color::srgb_u8(237, 239, 244)),
            TextLayout::linebreak(LineBreak::WordOrCharacter),
            Pickable::IGNORE,
        ));
}

fn sync_description_tooltip(
    debug: Res<ImageDebug>,
    window: Single<&Window, With<PrimaryWindow>>,
    camera: Single<(&Transform, &Projection), With<CanvasCamera>>,
    board: Option<Res<BoardImages>>,
    descriptions: Option<Res<ImageDescriptions>>,
    menu: Option<Res<SettingsMenu>>,
    search: Option<Res<VoiceSearch>>,
    mut tooltip: Single<&mut Node, With<DescriptionTooltip>>,
    mut text: Single<&mut Text, With<DescriptionText>>,
) {
    let hovered = || {
        if !debug.0 || !window.focused || menu.is_some_and(|menu| menu.blocks_board_input()) {
            return None;
        }
        let cursor = window.cursor_position()?;
        if search.is_some_and(|panel| panel.covers(cursor, window.width())) {
            return None;
        }
        let (camera, Projection::Orthographic(projection)) = *camera else {
            return None;
        };
        let point =
            camera.translation.truncate() + screen_offset(cursor, window.size()) * projection.scale;
        let asset = board.as_ref()?.at(point)?.media()?;
        Some((cursor, descriptions?.get(&asset.path)?))
    };

    if let Some((cursor, description)) = hovered() {
        if text.0 != description.as_ref() {
            text.0 = description.to_string();
        }
        tooltip.set_if_neq(tooltip_node(cursor, window.size()));
    } else if tooltip.display != Display::None {
        tooltip.display = Display::None;
    }
}

fn tooltip_node(cursor: Vec2, viewport: Vec2) -> Node {
    let width = TOOLTIP_WIDTH.min((viewport.x - 2.0 * TOOLTIP_MARGIN).max(0.0));
    let left = if cursor.x + TOOLTIP_GAP + width + TOOLTIP_MARGIN <= viewport.x {
        cursor.x + TOOLTIP_GAP
    } else {
        (cursor.x - TOOLTIP_GAP - width).max(TOOLTIP_MARGIN)
    };
    let below = viewport.y - cursor.y;
    let (top, bottom, space) = if below >= cursor.y {
        (px(cursor.y + TOOLTIP_GAP), Val::Auto, below)
    } else {
        (Val::Auto, px(below + TOOLTIP_GAP), cursor.y)
    };
    Node {
        position_type: PositionType::Absolute,
        left: px(left),
        top,
        bottom,
        width: px(width),
        max_height: px((space - TOOLTIP_GAP - TOOLTIP_MARGIN).max(0.0)),
        padding: UiRect::all(px(10.0)),
        border: UiRect::all(px(1.0)),
        border_radius: BorderRadius::all(px(6.0)),
        overflow: Overflow::clip(),
        ..default()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bevy::input::keyboard::Key;
    use uuid::Uuid;

    use super::*;
    use crate::canvas::{
        board_images::{ImageAsset, ImageContent, ImageGeometry, ImageSnapshot},
        images::ImageThumbnail,
        rectangle_outline::RectangleOutlinePlugin,
    };

    #[test]
    fn f3_marks_full_size_images_and_shows_the_hovered_description() {
        let mut app = App::new();
        app.init_resource::<Assets<Image>>()
            .init_resource::<Assets<Mesh>>()
            .init_resource::<Assets<ColorMaterial>>()
            .init_resource::<BoardImages>()
            .init_resource::<ImageDescriptions>()
            .add_message::<KeyboardInput>()
            .add_plugins((RectangleOutlinePlugin, ImageDebugPlugin));

        let world = app.world_mut();
        let mut primary = Window {
            focused: true,
            ..default()
        };
        let center = primary.size() * 0.5;
        primary.set_cursor_position(Some(center));
        let window = world.spawn((PrimaryWindow, primary)).id();
        world.spawn((
            CanvasCamera,
            Transform::default(),
            Projection::Orthographic(OrthographicProjection::default_2d()),
        ));
        let mut images = world.resource_mut::<Assets<Image>>();
        let thumbnail = images.add(Image::default());
        let original = images.add(Image::default());

        let large_id = Uuid::new_v4();
        world.resource_mut::<BoardImages>().insert(ImageSnapshot {
            id: large_id,
            content: ImageContent::Media(Arc::new(ImageAsset {
                path: "large".into(),
                pending: None,
            })),
            geometry: ImageGeometry {
                translation: Vec3::ZERO,
                size: Vec2::splat(80.0),
            },
            playback: default(),
            orbit: default(),
            code_hidden: false,
        });
        let large = world
            .spawn((
                BoardImage {
                    id: large_id,
                    asset: "large".into(),
                    pending: None,
                    thumbnail: Some(ImageThumbnail {
                        handle: thumbnail.clone(),
                        size: UVec2::splat(32),
                    }),
                },
                Sprite {
                    custom_size: Some(Vec2::splat(80.0)),
                    ..Sprite::from_image(thumbnail.clone())
                },
                Transform::default(),
            ))
            .id();
        for x in [100.0, 10_000.0] {
            world.spawn((
                BoardImage {
                    id: Uuid::new_v4(),
                    asset: format!("small-{x}"),
                    pending: None,
                    thumbnail: None,
                },
                Sprite {
                    custom_size: Some(Vec2::splat(80.0)),
                    ..Sprite::from_image(original.clone())
                },
                Transform::from_xyz(x, 0.0, 0.0),
            ));
        }

        let press_f3 = |app: &mut App, repeat| {
            app.world_mut().write_message(KeyboardInput {
                key_code: KeyCode::F3,
                logical_key: Key::F3,
                state: ButtonState::Pressed,
                text: None,
                repeat,
                window,
            });
            app.update();
        };
        let outlined_positions = |app: &mut App| {
            let world = app.world_mut();
            let mut positions: Vec<_> = world
                .query_filtered::<&Transform, With<FullSizeOutline>>()
                .iter(world)
                .map(|transform| transform.translation.x)
                .collect();
            positions.sort_by(f32::total_cmp);
            positions
        };
        let tooltip = |app: &mut App| {
            let world = app.world_mut();
            let node = world
                .query_filtered::<&Node, With<DescriptionTooltip>>()
                .single(world)
                .unwrap();
            let visible = node.display != Display::None;
            let text = world
                .query_filtered::<&Text, With<DescriptionText>>()
                .single(world)
                .unwrap();
            (visible, text.0.clone())
        };

        app.update();
        assert!(outlined_positions(&mut app).is_empty());
        press_f3(&mut app, false);
        assert_eq!(outlined_positions(&mut app), [100.0]);
        assert!(!tooltip(&mut app).0);

        app.world()
            .resource::<ImageDescriptions>()
            .extend(vec![("large".into(), Arc::from("A blue mug."))]);
        app.update();
        assert_eq!(tooltip(&mut app), (true, "A blue mug.".into()));

        app.world_mut().get_mut::<Sprite>(large).unwrap().image = original;
        press_f3(&mut app, true);
        assert_eq!(outlined_positions(&mut app), [0.0, 100.0]);

        app.world_mut().get_mut::<Sprite>(large).unwrap().image = thumbnail;
        app.world_mut()
            .get_mut::<Window>(window)
            .unwrap()
            .set_cursor_position(Some(center + Vec2::X * 100.0));
        app.update();
        assert_eq!(outlined_positions(&mut app), [100.0]);
        assert!(!tooltip(&mut app).0);

        app.world_mut()
            .get_mut::<Window>(window)
            .unwrap()
            .set_cursor_position(Some(center));
        press_f3(&mut app, false);
        assert!(outlined_positions(&mut app).is_empty());
        assert!(!tooltip(&mut app).0);
    }
}
