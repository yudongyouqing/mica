// Inline terminal image quad pass (#199 Part 2: Kitty Graphics / Sixel).
// Outputs premultiplied RGBA so `PREMULTIPLIED_ALPHA_BLENDING` is exact on both
// Opaque and PreMultiplied (Win11 Mica/Acrylic) swapchains.

const CORNERS = array<vec2f, 6>(
    vec2f(0.0, 0.0), vec2f(1.0, 0.0), vec2f(0.0, 1.0),
    vec2f(0.0, 1.0), vec2f(1.0, 0.0), vec2f(1.0, 1.0),
);

struct ImageUniforms {
    /// Destination rectangle in physical pixels: (x, y, w, h).
    rect: vec4f,
    /// (viewport_w, viewport_h, pane_opacity, 0.0).
    viewport_opacity: vec4f,
    /// Terminal clear RGB (0..1) used to fade unfocused split panes smoothly.
    fade_rgb: vec4f,
};

@group(0) @binding(0) var<uniform> u: ImageUniforms;
@group(0) @binding(1) var img_tex: texture_2d<f32>;
@group(0) @binding(2) var img_sampler: sampler;

struct VsOut {
    @builtin(position) pos: vec4f,
    @location(0) uv: vec2f,
};

@vertex
fn vs(@builtin(vertex_index) vi: u32) -> VsOut {
    let corner = CORNERS[vi];
    let px = u.rect.xy + corner * u.rect.zw;
    var out: VsOut;
    out.pos = vec4f(
        px.x / u.viewport_opacity.x * 2.0 - 1.0,
        1.0 - px.y / u.viewport_opacity.y * 2.0,
        0.0,
        1.0,
    );
    out.uv = corner;
    return out;
}

@fragment
fn fs(inp: VsOut) -> @location(0) vec4f {
    let s = textureSample(img_tex, img_sampler, inp.uv);
    let opacity = u.viewport_opacity.z;
    let rgb = mix(u.fade_rgb.rgb, s.rgb, opacity);
    return vec4f(rgb * s.a, s.a);
}
