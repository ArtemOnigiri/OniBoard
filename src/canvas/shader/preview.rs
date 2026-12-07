use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use bevy::{
    image::{ImageSampler, ToExtents},
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderStartup, RenderSystems,
        render_asset::RenderAssets,
        render_resource::TextureFormat,
        renderer::{RenderDevice, RenderQueue, render_system},
        texture::GpuImage,
    },
    window::PrimaryWindow,
};

use super::{
    ShaderItem, ShaderView,
    editor::{PaneViewport, target_capacity},
    panel_rects,
};
use crate::canvas::{CanvasCamera, board_images::BoardImages, screen_offset};

pub(super) const FORMAT: TextureFormat = TextureFormat::Rgba8UnormSrgb;
/// Size of the std140 `BoardInputs` block in the GLSL wrapper.
pub(super) const UNIFORM_BYTES: usize = 80;

/// A shader preview renders only its on-screen part, one texel per screen pixel, so zooming
/// in shows detail and a zoomed out preview costs few pixels.
#[derive(Component)]
pub(super) struct Preview {
    pub target: Handle<Image>,
    pub program: Option<Arc<Program>>,
    pub uniforms: [u8; UNIFORM_BYTES],
    /// Whether to draw a new frame this update; the target keeps the last one otherwise.
    pub render: bool,
    /// Pixels of the target the visible part fills; zero while the preview is off screen.
    pub size: UVec2,
    /// Screen pixels of the whole preview pane, the shader's `iResolution`.
    pub resolution: Vec2,
    /// Where the target's top-left corner lies in the pane, in pixels from its top-left.
    pub offset: Vec2,
}

impl Preview {
    pub(super) fn new(images: &mut Assets<Image>) -> Self {
        let mut target = Image::new_target_texture(1, 1, FORMAT, None);
        target.data = None;
        // A preview is drawn again whenever its target is resized.
        target.copy_on_resize = false;
        target.sampler = ImageSampler::nearest();
        Self {
            target: images.add(target),
            program: None,
            uniforms: [0; UNIFORM_BYTES],
            render: false,
            size: UVec2::ZERO,
            resolution: Vec2::ONE,
            offset: Vec2::ZERO,
        }
    }

    /// What the target shows; a paused preview draws again when it changes.
    pub(super) fn view(&self) -> (UVec2, Vec2, Vec2) {
        (self.size, self.resolution, self.offset)
    }
}

/// Fits each preview's target and sprite to the part of its pane on screen.
pub(super) fn sync_preview_targets(
    board: Res<BoardImages>,
    window: Single<&Window, With<PrimaryWindow>>,
    canvas: Single<(&Transform, &Projection), With<CanvasCamera>>,
    mut views: Query<(&ShaderItem, &ShaderView, &mut Preview)>,
    mut images: ResMut<Assets<Image>>,
    mut sprites: Query<(&mut Sprite, &mut Transform, &mut Visibility), Without<CanvasCamera>>,
) {
    let (camera, Projection::Orthographic(projection)) = *canvas else {
        return;
    };
    let center = camera.translation.truncate();
    let screen = window.physical_size();
    let units_per_pixel = projection.scale / window.scale_factor();
    for (item, view, mut preview) in &mut views {
        let Some(item) = board.get(item.id) else {
            continue;
        };
        let Ok((sprite, transform, mut visibility)) = sprites.get_mut(view.panels[1]) else {
            continue;
        };
        let pane = panel_rects(item.geometry, item.code_hidden)[2];
        let Some(viewport) = PaneViewport::new(pane, center, units_per_pixel, screen.as_vec2())
        else {
            preview.size = UVec2::ZERO;
            visibility.set_if_neq(Visibility::Hidden);
            continue;
        };
        visibility.set_if_neq(Visibility::Inherited);
        let size = viewport.visible.size().as_uvec2();
        preview.size = size;
        preview.resolution = viewport.pane.size();
        preview.offset = viewport.visible.min - viewport.pane.min;

        if let Some(image) = images.get(&preview.target) {
            let current = image.size();
            let capacity = UVec2::new(
                target_capacity(size.x, current.x, screen.x),
                target_capacity(size.y, current.y, screen.y),
            );
            if capacity != current
                && let Some(mut image) = images.get_mut(&preview.target)
            {
                image.resize(capacity.to_extents());
            }
        }
        let world_center =
            center + screen_offset(viewport.visible.center(), screen.as_vec2()) * units_per_pixel;
        transform
            .map_unchanged(|transform| &mut transform.translation)
            .set_if_neq(world_center.extend(item.geometry.translation.z));
        let mut sprite = sprite;
        sprite
            .reborrow()
            .map_unchanged(|sprite| &mut sprite.custom_size)
            .set_if_neq(Some(size.as_vec2() * units_per_pixel));
        sprite
            .map_unchanged(|sprite| &mut sprite.rect)
            .set_if_neq(Some(Rect::from_corners(Vec2::ZERO, size.as_vec2())));
    }
}

pub(super) struct Program {
    pub wgsl: String,
    pub gpu_error: Mutex<Option<String>>,
    /// Set once the program has drawn a frame into its target.
    pub rendered: AtomicBool,
}

struct ExtractedPreview {
    target: AssetId<Image>,
    /// Without a program, the target is only cleared to black.
    program: Option<Arc<Program>>,
    uniforms: [u8; UNIFORM_BYTES],
    size: UVec2,
}

#[derive(Resource, Default)]
struct Previews(Vec<ExtractedPreview>);

struct GpuPreview {
    program: Arc<Program>,
    pipeline: Option<wgpu::RenderPipeline>,
    uniforms: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

#[derive(Resource)]
struct PreviewRenderer {
    vertex: wgpu::ShaderModule,
    binding: wgpu::BindGroupLayout,
    layout: wgpu::PipelineLayout,
    previews: HashMap<AssetId<Image>, GpuPreview>,
}

pub(super) fn install(app: &mut App) {
    if let Some(render_app) = app.get_sub_app_mut(RenderApp) {
        render_app
            .init_resource::<Previews>()
            .add_systems(RenderStartup, setup)
            .add_systems(ExtractSchedule, extract)
            .add_systems(
                Render,
                draw.in_set(RenderSystems::Render).before(render_system),
            );
    }
}

fn setup(mut commands: Commands, device: Res<RenderDevice>) {
    let device = device.wgpu_device();
    let vertex = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("Board shader fullscreen triangle"),
        source: wgpu::ShaderSource::Wgsl(
            r#"
@vertex
fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let x = f32((index << 1u) & 2u);
    let y = f32(index & 2u);
    return vec4(x * 2.0 - 1.0, y * 2.0 - 1.0, 0.0, 1.0);
}
"#
            .into(),
        ),
    });
    let binding = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("Board shader inputs"),
        entries: &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(UNIFORM_BYTES as u64),
            },
            count: None,
        }],
    });
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("Board shader pass"),
        bind_group_layouts: &[Some(&binding)],
        immediate_size: 0,
    });
    commands.insert_resource(PreviewRenderer {
        vertex,
        binding,
        layout,
        previews: HashMap::new(),
    });
}

fn extract(mut extracted: ResMut<Previews>, sources: Extract<Query<&Preview>>) {
    extracted.0.clear();
    extracted.0.extend(
        sources
            .iter()
            .filter(|preview| preview.render && preview.size.cmpgt(UVec2::ZERO).all())
            .map(|preview| ExtractedPreview {
                target: preview.target.id(),
                program: preview.program.clone(),
                uniforms: preview.uniforms,
                size: preview.size,
            }),
    );
}

fn draw(
    device: Res<RenderDevice>,
    queue: Res<RenderQueue>,
    images: Res<RenderAssets<GpuImage>>,
    sources: Res<Previews>,
    mut renderer: ResMut<PreviewRenderer>,
) {
    let device = device.wgpu_device();
    let PreviewRenderer {
        vertex,
        binding,
        layout,
        previews,
    } = &mut *renderer;
    previews.retain(|id, _| images.get(*id).is_some());
    let mut encoder = None;
    for source in &sources.0 {
        let Some(target) = images.get(source.target) else {
            continue;
        };
        let size = source.size.min(target.size_2d());
        let pipeline = source.program.as_ref().and_then(|program| {
            let preview = previews
                .entry(source.target)
                .or_insert_with(|| new_preview(device, vertex, layout, binding, program));
            if !Arc::ptr_eq(&preview.program, program) {
                preview.program = Arc::clone(program);
                preview.pipeline = make_pipeline(device, vertex, layout, program);
            }
            queue.write_buffer(&preview.uniforms, 0, &source.uniforms);
            Some((preview.pipeline.as_ref()?, &preview.bind_group, program))
        });
        let encoder = encoder.get_or_insert_with(|| {
            device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Board shader previews"),
            })
        });
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("Board shader preview"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &target.texture_view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..default()
        });
        let Some((pipeline, bind_group, program)) = pipeline else {
            continue;
        };
        // The target may be larger than the visible part it holds.
        pass.set_viewport(0.0, 0.0, size.x as f32, size.y as f32, 0.0, 1.0);
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, bind_group, &[]);
        pass.draw(0..3, 0..1);
        program.rendered.store(true, Ordering::Relaxed);
    }
    if let Some(encoder) = encoder {
        queue.submit([encoder.finish()]);
    }
}

fn new_preview(
    device: &wgpu::Device,
    vertex: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
    binding: &wgpu::BindGroupLayout,
    program: &Arc<Program>,
) -> GpuPreview {
    let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("ShaderToy uniforms"),
        size: UNIFORM_BYTES as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("ShaderToy uniforms"),
        layout: binding,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: uniforms.as_entire_binding(),
        }],
    });
    GpuPreview {
        program: Arc::clone(program),
        pipeline: make_pipeline(device, vertex, layout, program),
        uniforms,
        bind_group,
    }
}

fn make_pipeline(
    device: &wgpu::Device,
    vertex: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
    program: &Program,
) -> Option<wgpu::RenderPipeline> {
    let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
    let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let fragment = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("ShaderToy Image pass"),
        source: wgpu::ShaderSource::Wgsl(program.wgsl.as_str().into()),
    });
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("ShaderToy Image pass"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: vertex,
            entry_point: Some("vertex"),
            compilation_options: default(),
            buffers: &[],
        },
        primitive: default(),
        depth_stencil: None,
        multisample: default(),
        fragment: Some(wgpu::FragmentState {
            module: &fragment,
            entry_point: Some("main"),
            compilation_options: default(),
            targets: &[Some(FORMAT.into())],
        }),
        multiview_mask: None,
        cache: None,
    });
    let validation_error = bevy::tasks::block_on(scope.pop());
    let internal_error = bevy::tasks::block_on(internal.pop());
    if let Some(error) = validation_error.or(internal_error) {
        *program.gpu_error.lock().unwrap() = Some(error.to_string());
        return None;
    }
    Some(pipeline)
}
