import bevy_sprite_render::mesh2d::vertex_output::VertexOutput;

struct SnapGuideStyle {
    color: vec4<f32>,
    axis: vec2<f32>,
    world_units_per_point: f32,
    dash: f32,
    gap: f32,
}

@group(constants::MATERIAL_BIND_GROUP) @binding(0)
var<uniform> style: SnapGuideStyle;

@fragment
fn fragment(mesh: VertexOutput) -> @location(0) vec4<f32> {
    // Dashes are anchored to the board, so they stay in place while the guide changes length.
    let along = dot(mesh.world_position.xy, style.axis) / style.world_units_per_point;
    let period = style.dash + style.gap;
    let distance = abs(fract(along / period) - 0.5) * period;
    let coverage = clamp((style.dash * 0.5 - distance) / fwidth(along) + 0.5, 0.0, 1.0);
    return vec4(style.color.rgb, style.color.a * coverage);
}
