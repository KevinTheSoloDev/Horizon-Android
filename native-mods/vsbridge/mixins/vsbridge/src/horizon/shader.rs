//! The far-field shader, as Rust source text.
//!
//! A native bundle may carry only `.rs` and `.toml` files (plus `data/`), so a `.wgsl` beside
//! the code would not survive packing: the shader lives here instead, and is handed to
//! `create_shader_module` as an `&str`.
//!
//! One draw call per LOD section. Vertices are section-local blocks in the 40-byte layout the
//! mesher writes: position, baked RGBA shade, local UV, atlas rect.

pub const LOD_WGSL: &str = r#"
// Far-field shader for vsbridge (the successor of the Java build's VsLodShader).

struct Transforms {
    // view_proj * translate(section origin - camera)
    view_proj: mat4x4<f32>,
};

@group(0) @binding(0) var<uniform> xform: Transforms;
@group(1) @binding(0) var atlas: texture_2d<f32>;
@group(1) @binding(1) var atlas_sampler: sampler;

struct VsIn {
    @location(0) pos: vec3<f32>,
    @location(1) colour: vec4<f32>,
    @location(2) uv: vec2<f32>,
    @location(3) rect: vec4<f32>,
};

struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) colour: vec4<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) rect: vec4<f32>,
    // Kept for the depth fade: distance along the view, in blocks.
    @location(3) depth_blocks: f32,
};

@vertex
fn vs_main(in: VsIn) -> VsOut {
    var out: VsOut;
    let clip = xform.view_proj * vec4<f32>(in.pos, 1.0);
    out.clip = clip;
    out.colour = in.colour;
    out.uv = in.uv;
    out.rect = in.rect;
    // w carries the camera-space distance in a perspective projection.
    out.depth_blocks = clip.w;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    // The atlas rect is normalised; the mesher's local UV runs 0..step in blocks, so taking the
    // fractional part tiles the sprite once per block, which is what a 64-block LOD column wants.
    let tile = fract(in.uv);
    let uv = in.rect.xy + clamp(tile, vec2<f32>(0.0), vec2<f32>(1.0)) * (in.rect.zw - in.rect.xy);
    let tex = textureSample(atlas, atlas_sampler, uv);
    if (tex.a < 0.1) {
        discard;
    }
    // Baked shade already holds the face shading and the sky-level cue; the texture is multiplied
    // by it, as the Java shader did.
    let colour = tex * in.colour;

    // A soft hand-off to the horizon: the last few percent of the LOD radius fades towards the
    // fog colour the world drew with, so the far ring never ends in a hard line.
    let fade_start = 0.94;
    let fade = clamp((in.depth_blocks / 4096.0 - fade_start) / (1.0 - fade_start), 0.0, 1.0);
    let sky = vec3<f32>(0.70, 0.75, 0.85);
    let rgb = mix(colour.rgb, sky, fade * 0.55);
    return vec4<f32>(rgb, colour.a);
}
"#;
