use std::{
    env,
    error::Error,
    fs,
    path::Path,
    time::{Duration, Instant},
};

use bevy::{
    asset::RenderAssetUsages,
    camera::{ImageRenderTarget, RenderTarget},
    core_pipeline::core_2d::Transparent2d,
    prelude::*,
    render::{
        Render, RenderApp, RenderSystems,
        pipelined_rendering::PipelinedRenderingPlugin,
        render_phase::ViewSortedRenderPhases,
        render_resource::{AsBindGroup, PollType, TextureFormat},
        renderer::{RenderAdapterInfo, RenderDevice},
    },
    sprite_render::SpriteMeshMaterial,
    window::{ExitCondition, WindowResolution},
    winit::WinitPlugin,
};
use serde_json::{Value, json};

use super::{
    CanvasCamera, CanvasPlugin, board_images::BoardImages, images::BoardImage,
    persistence::BoardPath, setup_canvas,
};

const PHYSICAL_WIDTH: u32 = 2560;
const PHYSICAL_HEIGHT: u32 = 1600;
const SCALE_FACTOR: f32 = 2.0;
const WARMUP: usize = 120;
const FRAMES: usize = 360;
const REPETITIONS: usize = 3;
const MAX_ZOOM_OUT: f32 = 64.0;
const DENSE_CENTER: Vec2 = Vec2::new(217_500.0, -7_500.0);
const SPARSE_CENTER: Vec2 = Vec2::new(220_000.0, -32_500.0);
const PAN_AMPLITUDE: Vec2 = Vec2::new(5_000.0, 2_500.0);

type BenchmarkResult<T> = Result<T, Box<dyn Error>>;

pub(crate) fn run_if_requested() -> Option<AppExit> {
    let mut args = env::args_os().skip(1);
    if args.next()? != "--benchmark" {
        return None;
    }
    let args: Vec<_> = args.collect();
    let result = match args.as_slice() {
        [path] => run(Path::new(path)),
        _ => Err("usage: board --benchmark BOARD_DIRECTORY".into()),
    };
    Some(match result {
        Ok(()) => AppExit::Success,
        Err(error) => {
            eprintln!("Board benchmark failed: {error}");
            AppExit::error()
        }
    })
}

#[derive(Default, Resource)]
struct TransparentBatches(usize);

fn run(path: &Path) -> BenchmarkResult<()> {
    let manifest = path.join("board.json");
    let fingerprint = blake3::hash(&fs::read(&manifest)?);
    let mut app = App::new();
    app.add_plugins(super::ModelSourcePlugin)
        .add_plugins(
            DefaultPlugins
                .set(WindowPlugin {
                    primary_window: Some(Window {
                        resolution: WindowResolution::new(PHYSICAL_WIDTH, PHYSICAL_HEIGHT)
                            .with_scale_factor_override(SCALE_FACTOR),
                        ..default()
                    }),
                    exit_condition: ExitCondition::DontExit,
                    ..default()
                })
                .disable::<WinitPlugin>()
                .disable::<PipelinedRenderingPlugin>(),
        )
        .insert_resource(BoardPath::read_only(path.to_owned()))
        .add_plugins(CanvasPlugin)
        .add_systems(Startup, aim_at_texture.after(setup_canvas));

    app.sub_app_mut(RenderApp)
        .init_resource::<TransparentBatches>()
        .add_systems(
            Render,
            count_batches
                .after(RenderSystems::PrepareBindGroups)
                .before(RenderSystems::Render),
        );
    app.finish();
    app.cleanup();
    eprintln!("Loading the board for the benchmark");
    app.update();
    let image_count = app.world().resource::<BoardImages>().iter().count();
    if image_count == 0 {
        return Err("the benchmark board contains no loaded images".into());
    }
    let device = app.world().resource::<RenderDevice>().clone();
    let adapter = app.world().resource::<RenderAdapterInfo>().name.clone();
    let backend = format!("{:?}", app.world().resource::<RenderAdapterInfo>().backend);
    let camera = app
        .world_mut()
        .query_filtered::<Entity, With<CanvasCamera>>()
        .single(app.world())?;
    let mut visibility = app
        .world_mut()
        .query_filtered::<&ViewVisibility, With<BoardImage>>();

    let mut results = Vec::new();
    for (name, center, moving) in [
        ("sparse_fixed", SPARSE_CENTER, false),
        ("dense_fixed", DENSE_CENTER, false),
        ("dense_zoom_pan", DENSE_CENTER, true),
    ] {
        let mut runs = Vec::new();
        for run in 1..=REPETITIONS {
            eprintln!("Measuring {name} ({run}/{REPETITIONS})");
            let mut cpu_ms = Vec::with_capacity(FRAMES);
            let mut complete_ms = Vec::with_capacity(FRAMES);
            let mut visible_images = Vec::with_capacity(FRAMES);
            let mut image_entities = Vec::with_capacity(FRAMES);
            let mut draw_batches = Vec::with_capacity(FRAMES);
            for frame in 0..WARMUP + FRAMES {
                let (position, scale) = if moving {
                    let phase = (frame % FRAMES) as f32 / FRAMES as f32 * std::f32::consts::TAU;
                    (
                        center + PAN_AMPLITUDE * phase.sin(),
                        48.0 + 16.0 * phase.cos(),
                    )
                } else {
                    (center, MAX_ZOOM_OUT)
                };
                move_camera(app.world_mut(), camera, position, scale)?;
                let start = Instant::now();
                app.update();
                let cpu = start.elapsed();
                device.poll(PollType::Wait {
                    submission_index: None,
                    timeout: Some(Duration::from_secs(10)),
                })?;
                let complete = start.elapsed();
                if frame >= WARMUP {
                    cpu_ms.push(cpu.as_secs_f64() * 1_000.0);
                    complete_ms.push(complete.as_secs_f64() * 1_000.0);
                    visible_images.push(
                        visibility
                            .iter(app.world())
                            .filter(|visible| visible.get())
                            .count(),
                    );
                    image_entities.push(visibility.iter(app.world()).count());
                    draw_batches.push(
                        app.sub_app(RenderApp)
                            .world()
                            .resource::<TransparentBatches>()
                            .0,
                    );
                }
            }
            if draw_batches.contains(&0) {
                return Err(format!("{name} had a measured frame with no 2D draw batches").into());
            }
            runs.push(json!({
                "cpu_update_ms": summarize_times(cpu_ms),
                "update_through_gpu_completion_ms": summarize_times(complete_ms),
                "visible_board_images": range(visible_images.into_iter()),
                "board_image_entities": range(image_entities.into_iter()),
                "transparent_2d_draw_batches": range(draw_batches.into_iter()),
            }));
        }
        results.push(json!({
            "scenario": name,
            "center": center.to_array(),
            "projection_scale_range": [if moving { 32.0 } else { MAX_ZOOM_OUT }, MAX_ZOOM_OUT],
            "pan_amplitude_world_units": if moving { PAN_AMPLITUDE } else { Vec2::ZERO }.to_array(),
            "runs": runs,
        }));
    }
    if blake3::hash(&fs::read(manifest)?) != fingerprint {
        return Err("board.json changed during the benchmark".into());
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "board_manifest_blake3": fingerprint.to_hex().as_str(),
            "board_images": image_count,
            "adapter": adapter,
            "backend": backend,
            "profile": if cfg!(debug_assertions) { "debug" } else { "release" },
            "sprite_material_bindless": SpriteMeshMaterial::bindless_supported(&device),
            "target_pixels": [PHYSICAL_WIDTH, PHYSICAL_HEIGHT],
            "scale_factor": SCALE_FACTOR,
            "warmup_frames_per_run": WARMUP,
            "measured_frames_per_run": FRAMES,
            "results": results,
        }))?
    );
    Ok(())
}

fn aim_at_texture(
    mut commands: Commands,
    camera: Single<Entity, With<CanvasCamera>>,
    mut images: ResMut<Assets<Image>>,
) {
    let mut target = Image::new_target_texture(
        PHYSICAL_WIDTH,
        PHYSICAL_HEIGHT,
        TextureFormat::Bgra8UnormSrgb,
        None,
    );
    target.asset_usage = RenderAssetUsages::RENDER_WORLD;
    commands
        .entity(*camera)
        .insert(RenderTarget::Image(ImageRenderTarget {
            handle: images.add(target),
            scale_factor: SCALE_FACTOR,
        }));
}

fn move_camera(world: &mut World, camera: Entity, center: Vec2, scale: f32) -> BenchmarkResult<()> {
    let transform = world
        .get_mut::<Transform>(camera)
        .ok_or("camera transform is missing")?;
    let translation = center.extend(transform.translation.z);
    transform
        .map_unchanged(|value| &mut value.translation)
        .set_if_neq(translation);
    let projection = world
        .get_mut::<Projection>(camera)
        .ok_or("camera projection is missing")?;
    let orthographic = projection
        .filter_map_unchanged(|projection| match projection {
            Projection::Orthographic(projection) => Some(projection),
            _ => None,
        })
        .ok_or("expected an orthographic camera")?;
    orthographic
        .map_unchanged(|value| &mut value.scale)
        .set_if_neq(scale);
    Ok(())
}

fn count_batches(
    phases: Res<ViewSortedRenderPhases<Transparent2d>>,
    mut count: ResMut<TransparentBatches>,
) {
    count.0 = 0;
    for phase in phases.values() {
        let mut index = 0;
        while index < phase.items.len() {
            let instances = phase.items[index].batch_range.len();
            count.0 += usize::from(instances > 0);
            index += instances.max(1);
        }
    }
}

fn summarize_times(mut samples: Vec<f64>) -> Value {
    samples.sort_unstable_by(f64::total_cmp);
    let rounded = |value: f64| (value * 1000.0).round() / 1000.0;
    let percentile = |p: usize| rounded(samples[(samples.len() * p).div_ceil(100) - 1]);
    json!({
        "p50": percentile(50),
        "p95": percentile(95),
        "p99": percentile(99),
        "max": rounded(*samples.last().unwrap()),
        "frames_over_120_hz_budget": samples.iter().filter(|&&ms| ms > 1000.0 / 120.0).count(),
        "frames_over_60_hz_budget": samples.iter().filter(|&&ms| ms > 1000.0 / 60.0).count(),
    })
}

fn range(values: impl Iterator<Item = usize> + Clone) -> Value {
    json!([values.clone().min().unwrap(), values.max().unwrap()])
}
