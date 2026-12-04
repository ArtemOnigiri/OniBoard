import bevy_sprite_render::mesh2d::vertex_output::VertexOutput;

struct GridStyle {
    background: vec4<f32>,
    line_color: vec4<f32>,
    world_units_per_point: f32,
}

@group(constants::MATERIAL_BIND_GROUP) @binding(0)
var<uniform> style: GridStyle;

const BASE_SPACING: f32 = 44.0;
const MIN_SPACING_POINTS: f32 = 12.0;

fn grid_level(world: vec2<f32>, spacing: f32, pixel_size: vec2<f32>) -> f32 {
    let spacing_points = spacing / style.world_units_per_point;
    let emphasis = smoothstep(48.0, 140.0, spacing_points);
    let visibility = smoothstep(MIN_SPACING_POINTS, 38.0, spacing_points)
        * (1.0 - smoothstep(200.0, 390.0, spacing_points));

    let half_width = mix(0.43, 0.6, emphasis);
    let distance = abs(fract(world / spacing + 0.5) - 0.5) * spacing_points;
    let coverage = clamp((half_width - distance) / pixel_size + 0.5, vec2(0.0), vec2(1.0));
    return max(coverage.x, coverage.y) * visibility * mix(0.3, 1.0, emphasis);
}

@fragment
fn fragment(mesh: VertexOutput) -> @location(0) vec4<f32> {
    let world = mesh.world_position.xy;
    let pixel_size = fwidth(world) / style.world_units_per_point;
    let minimum_world_spacing = MIN_SPACING_POINTS * style.world_units_per_point;
    let level = ceil(log2(minimum_world_spacing / BASE_SPACING) * 0.5);
    let fine_spacing = BASE_SPACING * exp2(2.0 * level);

    // Each level is four times larger, and the outer levels are invisible at either end
    // of the transition. Shared lines use the stronger level so they never double in weight.
    let fine = grid_level(world, fine_spacing, pixel_size);
    let medium = grid_level(world, fine_spacing * 4.0, pixel_size);
    let coarse = grid_level(world, fine_spacing * 16.0, pixel_size);
    return mix(style.background, style.line_color, max(fine, max(medium, coarse)));
}
