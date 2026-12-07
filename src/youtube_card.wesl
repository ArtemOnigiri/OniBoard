import bevy_sprite_render::mesh2d::vertex_output::VertexOutput;

// Positions are in card widths from the card's top-left corner, with y pointing down.
// Rectangles are (min.x, min.y, max.x, max.y).
struct CardStyle {
    size: vec2<f32>,
    thumbnail: vec4<f32>,
    button: vec4<f32>,
    logo: vec4<f32>,
    card_radius: f32,
    thumbnail_radius: f32,
    button_radius: f32,
    logo_radius: f32,
    background: vec4<f32>,
    border: vec4<f32>,
    button_color: vec4<f32>,
    icon: vec4<f32>,
    logo_color: vec4<f32>,
}

@group(constants::MATERIAL_BIND_GROUP) @binding(0)
var<uniform> style: CardStyle;
@group(constants::MATERIAL_BIND_GROUP) @binding(1)
var thumbnail: texture_2d<f32>;
@group(constants::MATERIAL_BIND_GROUP) @binding(2)
var thumbnail_sampler: sampler;

fn rounded_box(point: vec2<f32>, rect: vec4<f32>, radius: f32) -> f32 {
    let center = (rect.xy + rect.zw) * 0.5;
    let half_size = (rect.zw - rect.xy) * 0.5;
    let q = abs(point - center) - half_size + radius;
    return length(max(q, vec2(0.0))) + min(max(q.x, q.y), 0.0) - radius;
}

fn segment(point: vec2<f32>, a: vec2<f32>, b: vec2<f32>) -> f32 {
    let pa = point - a;
    let ba = b - a;
    let h = clamp(dot(pa, ba) / dot(ba, ba), 0.0, 1.0);
    return length(pa - ba * h);
}

/// How much of a pixel `pixel` units wide lies inside a shape at signed `distance`.
fn coverage(distance: f32, pixel: f32) -> f32 {
    return clamp(0.5 - distance / pixel, 0.0, 1.0);
}

/// The "open in new window" icon: a frame open at the top right and an arrow leaving it.
/// `point` is in button sizes from the button's top-left corner.
fn open_icon(point: vec2<f32>) -> f32 {
    var frame = abs(rounded_box(point, vec4(0.28, 0.34, 0.66, 0.72), 0.06));
    if point.x > 0.45 && point.y < 0.55 {
        frame = 1.0;
    }
    let tip = vec2(0.72, 0.28);
    let arrow = min(
        segment(point, vec2(0.47, 0.53), tip),
        min(segment(point, tip, vec2(0.55, 0.28)), segment(point, tip, vec2(0.72, 0.45))),
    );
    return min(frame, arrow) - 0.035;
}

/// A play triangle pointing right. `point` is in logo heights from the logo's centre.
fn play_triangle(point: vec2<f32>) -> f32 {
    let a = vec2(-0.15, -0.2);
    let b = vec2(-0.15, 0.2);
    let upper = normalize(vec2(0.2, -0.36));
    let lower = normalize(vec2(0.2, 0.36));
    return max(a.x - point.x, max(dot(point - a, upper), dot(point - b, lower)));
}

@fragment
fn fragment(mesh: VertexOutput) -> @location(0) vec4<f32> {
    let point = mesh.uv * style.size;
    let pixel = max(fwidth(point.x), 1e-6);

    let rect = style.thumbnail;
    let photo_uv = clamp((point - rect.xy) / (rect.zw - rect.xy), vec2(0.0), vec2(1.0));
    let photo = textureSample(thumbnail, thumbnail_sampler, photo_uv);

    let card = rounded_box(point, vec4(vec2(0.0), style.size), style.card_radius);
    var color = mix(style.border, style.background, coverage(card + pixel, pixel));
    color = mix(color, vec4(photo.rgb, 1.0), coverage(rounded_box(point, rect, style.thumbnail_radius), pixel));

    let button = style.button;
    let button_size = button.z - button.x;
    color = mix(color, style.button_color, coverage(rounded_box(point, button, style.button_radius), pixel));
    let icon = open_icon((point - button.xy) / button_size);
    color = mix(color, style.icon, coverage(icon, pixel / button_size));

    let logo = style.logo;
    let logo_height = logo.w - logo.y;
    color = mix(color, style.logo_color, coverage(rounded_box(point, logo, style.logo_radius), pixel));
    let triangle = play_triangle((point - (logo.xy + logo.zw) * 0.5) / logo_height);
    color = mix(color, style.background, coverage(triangle, pixel / logo_height));

    return vec4(color.rgb, coverage(card, pixel));
}
