use bevy::{
    input::{ButtonState, keyboard::KeyboardInput},
    prelude::*,
    window::PrimaryWindow,
};

use super::{
    CanvasCamera,
    images::BoardImage,
    rectangle_outline::{LayoutRectangleOutlines, RectangleOutline},
};

const OUTLINE_COLOR: Color = Color::srgb_u8(255, 48, 48);
const OUTLINE_THICKNESS: f32 = 2.0;
const OUTLINE_GAP: f32 = 2.0;
const OUTLINE_DEPTH_OFFSET: f32 = 0.001;

pub(super) struct ImageDebugPlugin;

impl Plugin for ImageDebugPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(Startup, prepare_outline_assets)
            .add_systems(
                PostUpdate,
                sync_full_size_outlines.before(LayoutRectangleOutlines),
            );
    }
}

#[derive(Resource)]
struct DebugOutlineAssets {
    rectangle: Handle<Mesh>,
    red: Handle<ColorMaterial>,
}

#[derive(Component)]
struct FullSizeOutline;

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

fn sync_full_size_outlines(
    mut commands: Commands,
    mut enabled: Local<bool>,
    mut keys: MessageReader<KeyboardInput>,
    assets: Res<DebugOutlineAssets>,
    window: Single<(Entity, &Window), With<PrimaryWindow>>,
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
    let (window_entity, window) = *window;
    for key in keys.read() {
        if key.window == window_entity
            && key.key_code == KeyCode::F3
            && key.state == ButtonState::Pressed
            && !key.repeat
        {
            *enabled = !*enabled;
        }
    }

    let mut outlines = outlines.iter_mut();
    if *enabled && let (camera, Projection::Orthographic(projection)) = *camera {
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

#[cfg(test)]
mod tests {
    use bevy::input::keyboard::Key;
    use uuid::Uuid;

    use super::*;
    use crate::canvas::{images::ImageThumbnail, rectangle_outline::RectangleOutlinePlugin};

    #[test]
    fn f3_marks_only_visible_images_using_full_size_textures() {
        let mut app = App::new();
        app.init_resource::<Assets<Image>>()
            .init_resource::<Assets<Mesh>>()
            .init_resource::<Assets<ColorMaterial>>()
            .add_message::<KeyboardInput>()
            .add_plugins((RectangleOutlinePlugin, ImageDebugPlugin));

        let world = app.world_mut();
        let window = world.spawn((PrimaryWindow, Window::default())).id();
        world.spawn((
            CanvasCamera,
            Transform::default(),
            Projection::Orthographic(OrthographicProjection::default_2d()),
        ));
        let mut images = world.resource_mut::<Assets<Image>>();
        let thumbnail = images.add(Image::default());
        let original = images.add(Image::default());

        let large = world
            .spawn((
                BoardImage {
                    id: Uuid::new_v4(),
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

        app.update();
        assert!(outlined_positions(&mut app).is_empty());
        press_f3(&mut app, false);
        assert_eq!(outlined_positions(&mut app), [100.0]);

        app.world_mut().get_mut::<Sprite>(large).unwrap().image = original;
        press_f3(&mut app, true);
        assert_eq!(outlined_positions(&mut app), [0.0, 100.0]);

        app.world_mut().get_mut::<Sprite>(large).unwrap().image = thumbnail;
        app.update();
        assert_eq!(outlined_positions(&mut app), [100.0]);
        press_f3(&mut app, false);
        assert!(outlined_positions(&mut app).is_empty());
    }
}
