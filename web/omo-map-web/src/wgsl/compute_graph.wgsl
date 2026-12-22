// Target-grid ComputeGraph execution primitives. Source blocks are decoded before this pass.
struct GraphParams {
    width: u32,
    height: u32,
    output_min: f32,
    output_max: f32,
    binary_op: u32,
    compare_op: u32,
    threshold: f32,
    _pad: f32,
};
@group(1) @binding(0) var<uniform> graph: GraphParams;
@group(1) @binding(1) var<storage, read> lhs: array<f32>;
@group(1) @binding(2) var<storage, read> rhs: array<f32>;
@group(1) @binding(3) var<storage, read_write> output: array<f32>;
@group(1) @binding(4) var<storage, read_write> color: array<vec4<f32>>;

fn qnan() -> f32 {
    var bits: u32 = 0x7fc00000u;
    return bitcast<f32>(bits);
}
fn is_finite_f32(v: f32) -> bool { return (bitcast<u32>(v) & 0x7f800000u) != 0x7f800000u; }
fn valid(v: f32) -> bool { return is_finite_f32(v); }
fn binary(a: f32, b: f32, op: u32) -> f32 {
    if (!valid(a) || !valid(b)) { return qnan(); }
    switch op {
        case 0u: { return a + b; }
        case 1u: { return a - b; }
        case 2u: { return a * b; }
        case 3u: { return select(qnan(), a / b, b != 0.0); }
        case 4u: { return length(vec2<f32>(a, b)); }
        case 5u: { return min(a, b); }
        default: { return max(a, b); }
    }
}
fn compare(value: f32, threshold: f32, op: u32) -> bool {
    if (!valid(value)) { return false; }
    switch op {
        case 0u: { return value > threshold; }
        case 1u: { return value >= threshold; }
        case 2u: { return value < threshold; }
        case 3u: { return value <= threshold; }
        case 4u: { return value == threshold; }
        default: { return value != threshold; }
    }
}
fn colorize(value: f32) -> vec4<f32> {
    if (!valid(value)) { return vec4<f32>(0.0); }
    let t = clamp((value - graph.output_min) / (graph.output_max - graph.output_min), 0.0, 1.0);
    return vec4<f32>(
        clamp(1.5 - abs(4.0 * t - 3.0), 0.0, 1.0),
        clamp(1.5 - abs(4.0 * t - 2.0), 0.0, 1.0),
        clamp(1.5 - abs(4.0 * t - 1.0), 0.0, 1.0),
        1.0,
    );
}

@compute @workgroup_size(8, 8, 1)
fn execute_binary_mask_colorize(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= graph.width || id.y >= graph.height) { return; }
    let index = id.y * graph.width + id.x;
    let value = binary(lhs[index], rhs[index], graph.binary_op);
    let masked = select(qnan(), value, compare(value, graph.threshold, graph.compare_op));
    output[index] = masked;
    color[index] = colorize(masked);
}
