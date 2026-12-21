// Target -> sampler texture resolve.
//
// Rebuilds VRAM words in the R16Uint sampler texture from pixels the draw
// passes left in the scaled RGBA8 target, so a primitive can sample what an
// earlier primitive of the same command log drew (see `hazard.rs`). Drawn as
// one fullscreen triangle over the 1024 x 512 sampler texture; the scissor
// limits it to each resolved rectangle.
//
// Each VRAM pixel takes the host pixel of its S x S block that sits on the
// CPU rasterizer's own sample point (`vs_main` in prim.wgsl: polygons shift by
// half a PSX pixel at scale 3, half a host pixel at every other scale), so at
// scale 1 the word is the one the CPU wrote and at higher scales it is the one
// the gate compares against the CPU. The colour codes are the top five bits of
// each byte (the target keeps the CPU's code there, see `blend_encode`); bit 15
// is carried in alpha (`translator::ALPHA_BIT15_SET`).

@group(0) @binding(0) var target_tex: texture_2d<f32>;
// `.y` holds the internal-resolution multiplier S (shared with prim.wgsl).
@group(0) @binding(1) var<uniform> u_texfilter: vec4<u32>;

@vertex
fn vs_resolve(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4<f32> {
    let x = f32(i32((vi & 1u) * 4u) - 1);
    let y = f32(i32((vi >> 1u) * 4u) - 1);
    return vec4<f32>(x, y, 0.0, 1.0);
}

@fragment
fn fs_resolve(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<u32> {
    let s = max(u_texfilter.y, 1u);
    var c = 0u;
    if s == 3u {
        c = 1u;
    }
    let p = vec2<u32>(floor(pos.xy)) * s + vec2<u32>(c, c);
    let b = vec4<u32>(round(textureLoad(target_tex, p, 0) * 255.0));
    var word = (b.r >> 3u) | ((b.g >> 3u) << 5u) | ((b.b >> 3u) << 10u);
    if b.a != 255u {
        word = word | 0x8000u;
    }
    return vec4<u32>(word, 0u, 0u, 0u);
}
