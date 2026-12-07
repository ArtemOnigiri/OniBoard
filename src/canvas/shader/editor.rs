use bevy::{
    camera::{
        ImageRenderTarget, NormalizedRenderTarget, RenderTarget, Viewport, visibility::RenderLayers,
    },
    image::{ImageSampler, ToExtents},
    picking::pointer::Location,
    prelude::*,
    render::render_resource::TextureFormat,
    text::{EditableText, FontSize, TextCursorStyle},
    ui_widgets::TextInput,
    window::PrimaryWindow,
};
use uuid::Uuid;

use super::{
    BoardImages, CanvasCamera, ShaderEditor, ShaderItem, ShaderView, code_view::CodeLayers,
    panel_rects,
};
use crate::canvas::{SCREEN_TO_WORLD, fonts::code_font, screen_offset};

pub(super) const BASE_FONT_PIXELS: f32 = 12.0;
const MAX_FONT_PIXELS: f32 = 256.0;
const REFERENCE_HEIGHT: f32 = 480.0;
const DIAGNOSTIC_FONT_PIXELS: f32 = 16.0;
pub(super) const PADDING: f32 = 10.0;
const EDITOR_COLOR: Color = Color::srgb_u8(27, 29, 34);
/// Bright enough to stand out against `EDITOR_COLOR` and the highlighted code.
const CARET_COLOR: Color = Color::srgb_u8(255, 204, 0);

pub(super) struct EditorSurface {
    pub root: Entity,
    pub input: Entity,
    pub diagnostic: Entity,
    camera: Entity,
    sprite: Entity,
    target: ImageRenderTarget,
    screen_origin: Option<Vec2>,
    pub raster_font_pixels: f32,
    pub layers: CodeLayers,
}

impl EditorSurface {
    pub(super) fn spawn(
        commands: &mut Commands,
        images: &mut Assets<Image>,
        item: Entity,
        id: Uuid,
        source: &str,
    ) -> Self {
        let mut target = Image::new_target_texture(1, 1, TextureFormat::Rgba8UnormSrgb, None);
        target.data = None;
        // The camera redraws the editor after a resize, so old GPU pixels can be discarded.
        target.copy_on_resize = false;
        target.sampler = ImageSampler::nearest();
        let target = ImageRenderTarget::from(images.add(target));
        let camera = commands
            .spawn((
                Camera2d,
                Camera {
                    order: -1,
                    is_active: false,
                    clear_color: ClearColorConfig::Custom(EDITOR_COLOR),
                    ..default()
                },
                Msaa::Off,
                RenderTarget::Image(target.clone()),
                RenderLayers::none(),
                ChildOf(item),
            ))
            .id();
        let root = commands
            .spawn((
                root_node(Vec2::ZERO, Vec2::ZERO),
                LayoutConfig {
                    use_rounding: false,
                },
                UiTargetCamera(camera),
            ))
            .id();
        let mut editable = EditableText::new(source);
        editable.allow_newlines = true;
        editable.editor_mut().set_quantize(false);
        let (layers, input) = CodeLayers::spawn(
            commands,
            root,
            (
                ShaderEditor(id),
                TextInput,
                editable,
                code_font(BASE_FONT_PIXELS),
                // The highlighted copy on top draws the glyphs; this one keeps caret and selection.
                TextColor(Color::NONE),
                TextLayout::new(Justify::Left, LineBreak::NoWrap),
                TextCursorStyle {
                    color: CARET_COLOR,
                    selected_text_color: None,
                    ..default()
                },
                bevy::input_focus::tab_navigation::TabIndex(0),
                super::word_select::EditorClicks::default(),
            ),
        );
        commands
            .entity(input)
            .observe(super::indent::on_editor_key)
            .observe(super::word_select::on_editor_press)
            .observe(super::word_select::on_editor_drag)
            .observe(super::on_compile_key);
        let diagnostic = commands
            .spawn((
                Node {
                    display: Display::None,
                    max_height: percent(33.0),
                    padding: UiRect::all(px(PADDING)),
                    overflow: Overflow::clip(),
                    ..default()
                },
                Text::default(),
                TextFont::default().with_font_size(DIAGNOSTIC_FONT_PIXELS),
                TextColor(Color::srgb_u8(255, 176, 170)),
                TextLayout::new(Justify::Left, LineBreak::WordOrCharacter),
                BackgroundColor(Color::srgb_u8(62, 35, 39)),
                Pickable::IGNORE,
                ChildOf(root),
            ))
            .id();
        let sprite = commands
            .spawn((
                Sprite::from_image(target.handle.clone()),
                Visibility::Hidden,
                Pickable::IGNORE,
                ChildOf(item),
            ))
            .id();
        Self {
            root,
            input,
            diagnostic,
            camera,
            sprite,
            target,
            screen_origin: None,
            raster_font_pixels: BASE_FONT_PIXELS,
            layers,
        }
    }

    pub(super) fn pointer_location(&self, screen_pixels: Vec2) -> Option<Location> {
        Some(Location {
            target: NormalizedRenderTarget::Image(self.target.clone()),
            position: screen_pixels - self.screen_origin?,
        })
    }
}

/// Where a board pane lies on screen, in physical pixels from the window's top-left.
pub(super) struct PaneViewport {
    /// The whole pane, possibly reaching past the window.
    pub pane: Rect,
    /// The pane's on-screen part, snapped to whole pixels.
    pub visible: Rect,
}

impl PaneViewport {
    pub(super) fn new(
        pane: Rect,
        center: Vec2,
        units_per_pixel: f32,
        screen: Vec2,
    ) -> Option<Self> {
        let project = |point| (point - center) * SCREEN_TO_WORLD / units_per_pixel + screen * 0.5;
        let pane = Rect::from_corners(project(pane.min), project(pane.max));
        // Snap the render target to physical pixels while keeping the UI layout fractional.
        let visible = Rect::from_corners(pane.min.round(), pane.max.round())
            .intersect(Rect::from_corners(Vec2::ZERO, screen));
        (visible.width() > 0.0 && visible.height() > 0.0).then_some(Self { pane, visible })
    }
}

fn root_node(offset: Vec2, size: Vec2) -> Node {
    Node {
        position_type: PositionType::Absolute,
        left: px(offset.x),
        top: px(offset.y),
        width: px(size.x),
        height: px(size.y),
        flex_direction: FlexDirection::Column,
        overflow: Overflow::clip(),
        ..default()
    }
}

pub(super) struct EditorScale {
    pub raster_font_pixels: f32,
    pub screen_per_layout_pixel: f32,
}

impl EditorScale {
    pub(super) fn new(pane_height_pixels: f32) -> Self {
        let font_pixels = (pane_height_pixels / REFERENCE_HEIGHT * BASE_FONT_PIXELS).max(0.01);
        // Reuse Bevy's font atlases, but only round the raster size. Scale the UI back to the
        // requested size so its font, padding and line spacing stay proportional to the pane.
        // Past the raster limits, the scale alone keeps the text following the zoom.
        let step = (font_pixels / 16.0).log2().floor().exp2().max(1.0);
        let raster_font_pixels = ((font_pixels / step).ceil() * step).clamp(1.0, MAX_FONT_PIXELS);
        Self {
            raster_font_pixels,
            screen_per_layout_pixel: font_pixels / raster_font_pixels,
        }
    }
}

/// The texture size to keep for `size` pixels: grown in steps, and shrunk only when far
/// too big, so panning and zooming rarely reallocate it.
pub(super) fn target_capacity(size: u32, current: u32, screen: u32) -> u32 {
    let rounded = (size.div_ceil(64) * 64).min(screen);
    if size > current || rounded <= current / 2 || current > screen {
        rounded
    } else {
        current
    }
}

pub(super) fn sync_editor_views(
    board: Res<BoardImages>,
    window: Single<&Window, With<PrimaryWindow>>,
    canvas: Single<(&Transform, &Projection), With<CanvasCamera>>,
    mut views: Query<(&ShaderItem, &mut ShaderView)>,
    mut images: ResMut<Assets<Image>>,
    mut cameras: Query<&mut Camera>,
    mut sprites: Query<(&mut Sprite, &mut Transform, &mut Visibility), Without<CanvasCamera>>,
    mut nodes: Query<(
        &mut Node,
        &mut UiTransform,
        Option<&mut TextFont>,
        Option<&mut EditableText>,
    )>,
) {
    let (camera, Projection::Orthographic(projection)) = *canvas else {
        return;
    };
    let center = camera.translation.truncate();
    let screen = window.physical_size();
    let units_per_pixel = projection.scale / window.scale_factor();

    for (item, mut view) in &mut views {
        let Some(item) = board.get(item.id) else {
            continue;
        };
        let surface = &mut view.editor;
        let Ok(mut camera) = cameras.get_mut(surface.camera) else {
            continue;
        };
        let Ok((mut sprite, transform, mut visibility)) = sprites.get_mut(surface.sprite) else {
            continue;
        };
        let pane = panel_rects(item.geometry, item.code_hidden)[1];
        let viewport = PaneViewport::new(pane, center, units_per_pixel, screen.as_vec2());
        camera
            .reborrow()
            .map_unchanged(|camera| &mut camera.is_active)
            .set_if_neq(viewport.is_some());
        let Some(viewport) = viewport else {
            surface.screen_origin = None;
            visibility.set_if_neq(Visibility::Hidden);
            continue;
        };
        surface.screen_origin = Some(viewport.visible.min);
        visibility.set_if_neq(Visibility::Inherited);

        // The texture contains only the visible portion. Keep some capacity for panning and zooming.
        let size = viewport.visible.size().as_uvec2();
        if let Some(image) = images.get(&surface.target.handle) {
            let current = image.size();
            let capacity = UVec2::new(
                target_capacity(size.x, current.x, screen.x),
                target_capacity(size.y, current.y, screen.y),
            );
            if capacity != current
                && let Some(mut image) = images.get_mut(&surface.target.handle)
            {
                image.resize(capacity.to_extents());
            }
        }
        if camera
            .viewport
            .as_ref()
            .map(|viewport| viewport.physical_size)
            != Some(size)
        {
            camera.viewport = Some(Viewport {
                physical_size: size,
                ..default()
            });
        }

        let world_center =
            center + screen_offset(viewport.visible.center(), screen.as_vec2()) * units_per_pixel;
        transform
            .map_unchanged(|transform| &mut transform.translation)
            .set_if_neq(world_center.extend(item.geometry.translation.z));
        sprite
            .reborrow()
            .map_unchanged(|sprite| &mut sprite.custom_size)
            .set_if_neq(Some(size.as_vec2() * units_per_pixel));
        sprite
            .map_unchanged(|sprite| &mut sprite.rect)
            .set_if_neq(Some(Rect::from_corners(Vec2::ZERO, size.as_vec2())));

        let scale = EditorScale::new(pane.height() / units_per_pixel);
        if let Ok((mut root, mut transform, ..)) = nodes.get_mut(surface.root) {
            let screen_size = viewport.pane.size();
            let layout_size = screen_size / scale.screen_per_layout_pixel;
            // UiTransform scales around the node's center.
            root.set_if_neq(root_node(
                viewport.pane.min - viewport.visible.min + (screen_size - layout_size) * 0.5,
                layout_size,
            ));
            transform.set_if_neq(UiTransform::from_scale(Vec2::splat(
                scale.screen_per_layout_pixel,
            )));
        }

        let raster_font_pixels = scale.raster_font_pixels;
        if raster_font_pixels != surface.raster_font_pixels {
            let zoom = raster_font_pixels / BASE_FONT_PIXELS;
            if let Ok((mut node, _, Some(mut font), Some(mut editable))) =
                nodes.get_mut(surface.input)
            {
                node.padding = UiRect::all(px(PADDING * zoom));
                font.font_size = FontSize::Px(raster_font_pixels);
                editable.viewport.offset *= raster_font_pixels / surface.raster_font_pixels;
            }
            if let Ok((mut node, _, Some(mut font), _)) = nodes.get_mut(surface.diagnostic) {
                node.padding = UiRect::all(px(PADDING * zoom));
                font.font_size = FontSize::Px(DIAGNOSTIC_FONT_PIXELS * zoom);
            }
            surface.raster_font_pixels = raster_font_pixels;
        }
    }
}

#[cfg(test)]
mod tests {
    use bevy::window::WindowResolution;
    use std::sync::Arc;

    use super::*;
    use crate::canvas::{
        board_images::{ImageContent, ImageGeometry, ImageSnapshot},
        shader::{PlaybackIcons, spawn_views},
    };

    #[test]
    fn editor_pixels_match_the_window_when_zoomed_partly_offscreen() {
        let mut app = App::new();
        app.init_resource::<Assets<Image>>()
            .init_resource::<PlaybackIcons>()
            .init_resource::<BoardImages>()
            .add_systems(Update, (spawn_views, sync_editor_views).chain());
        let world = app.world_mut();
        world.spawn((
            Window {
                resolution: WindowResolution::new(800, 600).with_scale_factor_override(2.0),
                ..default()
            },
            PrimaryWindow,
        ));
        let canvas = world
            .spawn((
                CanvasCamera,
                Transform::from_xyz(-75.0, 16.0, 0.0),
                Projection::Orthographic(OrthographicProjection {
                    scale: 0.5,
                    ..OrthographicProjection::default_2d()
                }),
            ))
            .id();
        let id = Uuid::new_v4();
        world.resource_mut::<BoardImages>().insert(ImageSnapshot {
            id,
            content: ImageContent::Shader(Arc::from("")),
            geometry: ImageGeometry {
                translation: Vec3::new(0.0, 0.0, 7.0),
                size: Vec2::new(400.1, 192.0),
            },
            playback: default(),
            orbit: default(),
            code_hidden: false,
        });
        let item = world.spawn(ShaderItem { id }).id();
        app.update();

        let world = app.world();
        let editor = &world.get::<ShaderView>(item).unwrap().editor;
        let root = world.get::<Node>(editor.root).unwrap();
        let ui_scale = world.get::<UiTransform>(editor.root).unwrap().scale;
        let sprite = world.get::<Sprite>(editor.sprite).unwrap();
        let transform = world.get::<Transform>(editor.sprite).unwrap();
        let camera = world.get::<Camera>(editor.camera).unwrap();
        let (Val::Px(left), Val::Px(width)) = (root.left, root.width) else {
            panic!("the editor pane must be positioned in pixels");
        };
        let displayed_width = width * ui_scale.x;
        let displayed_left = left + (width - displayed_width) * 0.5;
        assert!((displayed_left + 100.2).abs() < 0.001);
        assert!((displayed_width - 800.2).abs() < 0.001);
        assert_eq!(camera.physical_viewport_size(), Some(UVec2::new(700, 572)));
        assert_eq!(sprite.rect, Some(Rect::new(0.0, 0.0, 700.0, 572.0)));
        assert_eq!(sprite.custom_size, Some(Vec2::new(175.0, 143.0)));
        assert_eq!(transform.translation, Vec3::new(-87.5, 12.5, 7.0));
        let pointer = editor.pointer_location(Vec2::new(300.0, 128.0)).unwrap();
        assert_eq!(pointer.position, Vec2::new(300.0, 100.0));

        let target = editor.target.handle.clone();
        let root = editor.root;
        let input = editor.input;
        let original_size = world
            .resource::<Assets<Image>>()
            .get(&target)
            .unwrap()
            .size();
        for (camera_scale, expected_raster_size) in [(0.5005, 18.0), (0.5, 18.0), (0.4995, 19.0)] {
            app.world_mut()
                .entity_mut(canvas)
                .insert(Projection::Orthographic(OrthographicProjection {
                    scale: camera_scale,
                    ..OrthographicProjection::default_2d()
                }));
            app.update();
            let world = app.world();
            let font = world.get::<TextFont>(input).unwrap();
            let transform = world.get::<UiTransform>(root).unwrap();
            assert_eq!(font.font_size, FontSize::Px(expected_raster_size));
            let displayed_size = expected_raster_size * transform.scale.y;
            let expected_size =
                (180.0 * 2.0 / camera_scale) * (BASE_FONT_PIXELS / REFERENCE_HEIGHT);
            assert!((displayed_size - expected_size).abs() < 0.001);
        }
        app.world_mut()
            .entity_mut(canvas)
            .insert(Projection::Orthographic(OrthographicProjection {
                scale: 2.0,
                ..OrthographicProjection::default_2d()
            }));
        app.update();

        let images = app.world().resource::<Assets<Image>>();
        let resized = images.get(&target).unwrap();
        assert!(resized.size().cmplt(original_size).all());
        assert!(!resized.copy_on_resize);
    }

    #[test]
    fn font_raster_size_tracks_zoom_and_display_density() {
        assert_eq!(EditorScale::new(240.0).raster_font_pixels, 6.0);
        assert_eq!(EditorScale::new(480.0).raster_font_pixels, BASE_FONT_PIXELS);
        assert_eq!(EditorScale::new(960.0).raster_font_pixels, 24.0);
    }

    #[test]
    fn text_follows_the_zoom_past_the_raster_limits() {
        for pane_height in [10.0, 40.0, 480.0, 20_000.0, 200_000.0] {
            let scale = EditorScale::new(pane_height);
            let displayed = scale.raster_font_pixels * scale.screen_per_layout_pixel;
            let expected = pane_height / REFERENCE_HEIGHT * BASE_FONT_PIXELS;
            assert!((displayed - expected).abs() < expected * 1e-4);
            assert!((1.0..=MAX_FONT_PIXELS).contains(&scale.raster_font_pixels));
        }
    }
}
