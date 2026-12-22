// Decoder ABI: input RGBA8 textures use textureLoad only. Bindings use byte-space RGB values
// for palette distance and preserve scalar interpolation until after decoding.
struct DecoderParams {
    width: u32,
    height: u32,
    stop_count: u32,
    flags: u32,
    scale: f32,
    offset: f32,
    max_dist: f32,
    no_data: f32,
    weights: vec4<f32>,
    no_data_rgb: vec4<u32>,
};
struct PaletteStop { rgb_value: vec4<f32> } // rgb in [0,255], value in .w
@group(0) @binding(0) var<uniform> params: DecoderParams;
@group(0) @binding(1) var input_tex: texture_2d<f32>;
@group(0) @binding(2) var<storage, read> stops: array<PaletteStop>;
@group(0) @binding(3) var<storage, read_write> decoded: array<f32>;
@group(0) @binding(4) var<storage, read> decoded_in: array<f32>;
@group(0) @binding(5) var<storage, read_write> filtered: array<f32>;

const HAS_NO_DATA: u32 = 1u;
const HAS_NO_DATA_RGB: u32 = 2u;
const REJECT_ISOLATED: u32 = 4u;
const METRIC_CIE_LAB: u32 = 8u;
fn qnan() -> f32 {
    var bits: u32 = 0x7fc00000u;
    return bitcast<f32>(bits);
}

fn is_finite_f32(value: f32) -> bool {
    return (bitcast<u32>(value) & 0x7f800000u) != 0x7f800000u;
}
fn valid_scalar(value: f32) -> bool { return is_finite_f32(value); }
fn rgba8(pixel: vec2<i32>) -> vec4<u32> {
    let size = vec2<i32>(textureDimensions(input_tex));
    let p = clamp(pixel, vec2<i32>(0), size - vec2<i32>(1));
    return vec4<u32>(round(textureLoad(input_tex, p, 0) * 255.0));
}
fn palette_color(rgb: vec3<f32>) -> vec3<f32> {
    // Piecewise-linear sRGB -> CIE Lab using D65 and the standard 6/29 threshold.
    let srgb = rgb / 255.0;
    let gamma = pow(max((srgb + vec3<f32>(0.055)) / 1.055, vec3<f32>(0.0)), vec3<f32>(2.4));
    let linear = select(gamma, srgb / 12.92, srgb <= vec3<f32>(0.04045));
    let xyz = vec3<f32>(
        dot(linear, vec3<f32>(0.4124564, 0.3575761, 0.1804375)) / 0.95047,
        dot(linear, vec3<f32>(0.2126729, 0.7151522, 0.0721750)),
        dot(linear, vec3<f32>(0.0193339, 0.1191920, 0.9503041)) / 1.08883,
    );
    let threshold = 6.0 / 29.0;
    let cubic = pow(max(xyz, vec3<f32>(0.0)), vec3<f32>(1.0 / 3.0));
    let low = xyz / (3.0 * threshold * threshold) + vec3<f32>(4.0 / 29.0);
    let f = select(low, cubic, xyz > vec3<f32>(threshold * threshold * threshold));
    return vec3<f32>(116.0 * f.y - 16.0, 500.0 * (f.x - f.y), 200.0 * (f.y - f.z));
}
fn metric_color(rgb: vec3<f32>) -> vec3<f32> {
    if ((params.flags & METRIC_CIE_LAB) != 0u) { return palette_color(rgb); }
    return rgb;
}
fn load_scalar(pixel: vec2<i32>) -> f32 {
    let size = vec2<i32>(textureDimensions(input_tex));
    return textureLoad(input_tex, clamp(pixel, vec2<i32>(0), size - vec2<i32>(1)), 0).r;
}

fn decoded_at(pixel: vec2<i32>) -> f32 {
    let x = clamp(pixel.x, 0, i32(params.width) - 1);
    let y = clamp(pixel.y, 0, i32(params.height) - 1);
    return decoded_in[u32(y) * params.width + u32(x)];
}

// Post-decode bilinear sampling: NaN corners are omitted and the remaining weights renormalize.
fn bilinear_scalar(pixel: vec2<f32>) -> f32 {
    let p0 = vec2<i32>(floor(pixel));
    let f = fract(pixel);
    let values = vec4<f32>(
        decoded_at(p0), decoded_at(p0 + vec2<i32>(1, 0)),
        decoded_at(p0 + vec2<i32>(0, 1)), decoded_at(p0 + vec2<i32>(1, 1)),
    );
    let weights = vec4<f32>(
        (1.0 - f.x) * (1.0 - f.y), f.x * (1.0 - f.y),
        (1.0 - f.x) * f.y, f.x * f.y,
    );
    let mask = vec4<bool>(valid_scalar(values.x), valid_scalar(values.y), valid_scalar(values.z), valid_scalar(values.w));
    let valid_weights = select(vec4<f32>(0.0), weights, mask);
    let total = dot(valid_weights, vec4<f32>(1.0));
    if (total <= 0.0) { return qnan(); }
    return dot(select(vec4<f32>(0.0), values, mask), valid_weights) / total;
}

@compute @workgroup_size(8, 8, 1)
fn decode_identity(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= params.width || id.y >= params.height) { return; }
    let raw = load_scalar(vec2<i32>(id.xy));
    let is_no_data = (params.flags & HAS_NO_DATA) != 0u && raw == params.no_data;
    decoded[id.y * params.width + id.x] = select(raw * params.scale + params.offset, qnan(), !is_finite_f32(raw) || is_no_data);
}

@compute @workgroup_size(8, 8, 1)
fn decode_linear_rgb(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= params.width || id.y >= params.height) { return; }
    let rgba = rgba8(vec2<i32>(id.xy));
    let rgb = vec3<f32>(rgba.xyz);
    let is_no_data = (params.flags & HAS_NO_DATA_RGB) != 0u && all(rgba.xyz == params.no_data_rgb.xyz);
    let value = params.offset + dot(rgb, params.weights.xyz);
    decoded[id.y * params.width + id.x] = select(value, qnan(), rgba.w == 0u || is_no_data);
}

@compute @workgroup_size(8, 8, 1)
fn decode_palette(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= params.width || id.y >= params.height) { return; }
    let pixel = rgba8(vec2<i32>(id.xy));
    let index = id.y * params.width + id.x;
    if (pixel.w == 0u || params.stop_count < 2u) { decoded[index] = qnan(); return; }
    let color = metric_color(vec3<f32>(pixel.xyz));
    var best_distance = 3.402823e38;
    var best_value = qnan();
    for (var i = 0u; i + 1u < params.stop_count; i++) {
        let c0 = metric_color(stops[i].rgb_value.xyz);
        let c1 = metric_color(stops[i + 1u].rgb_value.xyz);
        let delta = c1 - c0;
        let length2 = dot(delta, delta);
        if (length2 <= 0.0) { continue; }
        let t = clamp(dot(color - c0, delta) / length2, 0.0, 1.0);
        let nearest = c0 + delta * t;
        let distance2 = dot(color - nearest, color - nearest);
        if (distance2 < best_distance) {
            best_distance = distance2;
            best_value = mix(stops[i].rgb_value.w, stops[i + 1u].rgb_value.w, t);
        }
    }
    decoded[index] = select(best_value, qnan(), sqrt(best_distance) > params.max_dist);
}

@compute @workgroup_size(8, 8, 1)
fn reject_isolated_palette_pixels(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= params.width || id.y >= params.height) { return; }
    let index = id.y * params.width + id.x;
    let value = decoded_in[index];
    if ((params.flags & REJECT_ISOLATED) == 0u || !valid_scalar(value)) { filtered[index] = value; return; }
    var valid_neighbors = 0u;
    for (var dy = -1; dy <= 1; dy++) {
        for (var dx = -1; dx <= 1; dx++) {
            if (dx == 0 && dy == 0) { continue; }
            let x = i32(id.x) + dx;
            let y = i32(id.y) + dy;
            if (x < 0 || y < 0 || x >= i32(params.width) || y >= i32(params.height)) { continue; }
            if (valid_scalar(decoded_in[u32(y) * params.width + u32(x)])) { valid_neighbors++; }
        }
    }
    filtered[index] = select(value, qnan(), valid_neighbors < 2u);
}
