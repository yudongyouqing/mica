// Instanced quads, 32-byte compact stride (pos: f32x2, size: f32x2, uv: u32x2, color: u32x2):
//   pos   = [x_px, y_px]
//   size  = [w_px, h_px]
//   uv    = [u_q2 | (v_q2 << 16), uw_q2 | (vh_q2 << 16)] (1/4 texel); when uv.y == 0 (non-glyph),
//           uv.x stores rounded radii [r_top_q4 | (r_bot_q4 << 16)] (1/16 px).
//   color = [pack_rgba8(fg_rgb, flags), pack_rgba8(bg_rgb, 0)]
// flags bits (color.x >> 24):
//   1 = BG_IMAGE (terminal backdrop samples wallpaper)
//   2 = COLOR_GLYPH (sample Rgba8Unorm color_glyphs instead of R8Unorm glyphs)
//   4 = ROUNDED (premix SDF rounded rect)
//   8 = HARD_ROUNDED (discard outside SDF rounded rect)
const CORNERS = array<vec2f, 6>(
    vec2f(0.0, 0.0), vec2f(1.0, 0.0), vec2f(0.0, 1.0),
    vec2f(0.0, 1.0), vec2f(1.0, 0.0), vec2f(1.0, 1.0),
);

const FLAG_BG_IMAGE: u32 = 1u;
const FLAG_COLOR_GLYPH: u32 = 2u;
const FLAG_ROUNDED: u32 = 4u;
const FLAG_HARD_ROUNDED: u32 = 8u;
const FLAG_IS_GLYPH: u32 = 16u;
const FLAG_BACKDROP: u32 = 32u;

struct Globals {
    viewport: vec2f,
    /// 单色 R8 图集纹理尺寸(纹素)——UV 归一在 shader 做
    atlas_size: vec2f,
    /// #77 背景图 + 原生材质透明度:x = wallpaper alpha(0=关), yz = 图像像素尺寸, w = surface alpha (1.0=不透明)
    bg_alpha_size: vec4f,
    pane_tint: vec4f,
    /// xy = 分屏批原点偏移(px), zw = 彩色 RGBA8 图集尺寸(纹素)
    pane_offset_color_atlas: vec4f,
};
@group(0) @binding(0) var<uniform> globals: Globals;
@group(0) @binding(1) var glyphs: texture_2d<f32>;
@group(0) @binding(2) var glyph_sampler: sampler;
// #77 背景图(binding 3/4 + 语义开关 bg_enabled;无图时 zero view 占位)
@group(0) @binding(3) var bg_image: texture_2d<f32>;
@group(0) @binding(4) var bg_sampler: sampler;
// 彩色字形独立 RGBA8 图集(COLR emoji 按需分配,无彩色字形时 1x1 占位)
@group(0) @binding(5) var color_glyphs: texture_2d<f32>;

struct VsOut {
    @builtin(position) pos: vec4f,
    @location(0) uv: vec2f,
    @location(1) fg: vec3f,
    @location(2) bg: vec3f,
    @location(3) @interpolate(flat) flags: u32,
    @location(4) local: vec2f,
    @location(5) geo: vec4f,
    @location(6) @interpolate(flat) uv_bounds: vec4f,
};

@vertex
fn vs(
    @builtin(vertex_index) vi: u32,
    @location(0) pos: vec2f,
    @location(1) size: vec2f,
    @location(2) uv_packed: vec2<u32>,
    @location(3) color_packed: vec2<u32>,
) -> VsOut {
    let corner = CORNERS[vi];
    let x = pos.x + globals.pane_offset_color_atlas.x + corner.x * size.x;
    let y = pos.y + globals.pane_offset_color_atlas.y + corner.y * size.y;
    var out: VsOut;
    out.pos = vec4f(x / globals.viewport.x * 2.0 - 1.0, 1.0 - y / globals.viewport.y * 2.0, 0.0, 1.0);
    let fg_u = unpack4x8unorm(color_packed.x);
    let bg_u = unpack4x8unorm(color_packed.y);
    let flags = color_packed.x >> 24u;
    let is_glyph = uv_packed.y != 0u;
    let is_color = (flags & FLAG_COLOR_GLYPH) != 0u;
    let atlas_sz = select(globals.atlas_size, globals.pane_offset_color_atlas.zw, is_color);
    let u0 = f32(uv_packed.x & 0xFFFFu) * 0.25;
    let v0 = f32(uv_packed.x >> 16u) * 0.25;
    let uw = f32(uv_packed.y & 0xFFFFu) * 0.25;
    let vh = f32(uv_packed.y >> 16u) * 0.25;
    // Map the full texel domain to geometry. Rasterization already evaluates
    // pixel centers; shrinking UVs here would resample and soften every glyph.
    let texel = vec2f(u0, v0) + corner * vec2f(uw, vh);
    out.uv = texel / atlas_sz;
    let first_center = vec2f(u0, v0) + vec2f(0.5);
    let last_center = first_center + max(vec2f(uw, vh) - vec2f(1.0), vec2f(0.0));
    out.uv_bounds = vec4f(first_center / atlas_sz, last_center / atlas_sz);
    out.fg = fg_u.rgb;
    out.bg = bg_u.rgb;
    out.flags = flags | select(0u, FLAG_IS_GLYPH, is_glyph);
    out.local = corner * size;
    let r_top = f32(uv_packed.x & 0xFFFFu) * 0.0625;
    let r_bot = f32(uv_packed.x >> 16u) * 0.0625;
    out.geo = vec4f(size.x, size.y, r_top, r_bot);
    return out;
}

// 圆角矩形 SDF 覆盖率(上下两组半径,取片段所在纵向半区的半径;clamp 防
// 尺寸小于 2r 的退化)。cov 混底衬与面色 —— premix 即无混合 AA。
fn rounded_coverage(local: vec2f, size_px: vec2f, r_top: f32, r_bot: f32) -> f32 {
    let half = size_px * 0.5;
    var r = select(r_bot, r_top, local.y < size_px.y * 0.5);
    r = min(r, min(size_px.x, size_px.y) * 0.5);
    let q = abs(local - half) - (half - vec2f(r));
    let d = length(max(q, vec2f(0.0))) + min(max(q.x, q.y), 0.0) - r;
    return 1.0 - smoothstep(-0.7, 0.7, d);
}

fn srgb_to_linear(c: vec3f) -> vec3f {
    return select(pow((c + 0.055) / 1.055, vec3f(2.4)), c / 12.92,
                  c <= vec3f(0.04045));
}

fn linear_to_srgb(c: vec3f) -> vec3f {
    return select(1.055 * pow(c, vec3f(1.0 / 2.4)) - 0.055, 12.92 * c,
                  c <= vec3f(0.0031308));
}

fn pane_rgb(rgb: vec3f) -> vec3f {
    if (globals.pane_tint.w < 1.0) {
        return mix(globals.pane_tint.rgb, rgb, globals.pane_tint.w);
    }
    return rgb;
}

fn pane_color(rgb: vec3f) -> vec4f {
    return vec4f(pane_rgb(rgb), 1.0);
}

fn premul_backdrop(rgb: vec3f, alpha: f32) -> vec4f {
    let c = pane_rgb(rgb);
    return vec4f(c * alpha, alpha);
}

@fragment
fn fs(inp: VsOut) -> @location(0) vec4f {
    let sa = globals.bg_alpha_size.w;
    let has_backdrop = sa < 0.999;
    let on_backdrop = (inp.flags & (FLAG_BG_IMAGE | FLAG_BACKDROP)) != 0u;
    if ((inp.flags & FLAG_IS_GLYPH) == 0u) {
        // Only marked terminal backdrops sample the image. UI and decorations
        // keep their solid fill even when drawn in the same batch.
        if (globals.bg_alpha_size.x > 0.0 && (inp.flags & FLAG_BG_IMAGE) != 0u) {
            let bgc = textureSampleLevel(bg_image, bg_sampler, bg_uv(inp.pos.xy), 0.0);
            let mixed = mix(inp.bg, bgc.rgb, globals.bg_alpha_size.x);
            if (has_backdrop) {
                return premul_backdrop(mixed, sa);
            }
            return pane_color(mixed);
        }
        if ((inp.flags & FLAG_ROUNDED) != 0u) {
            let hard = (inp.flags & FLAG_HARD_ROUNDED) != 0u;
            let cov = rounded_coverage(inp.local, inp.geo.xy, inp.geo.z, inp.geo.w);
            if (hard) {
                if (cov < 0.5) { discard; }
                return pane_color(inp.bg);
            }
            if (has_backdrop && (inp.flags & FLAG_BACKDROP) != 0u) {
                let under_c = pane_rgb(inp.fg) * sa;
                let face_c = pane_rgb(inp.bg);
                let out_a = mix(sa, 1.0, cov);
                return vec4f(mix(under_c, face_c, cov), out_a);
            }
            return pane_color(mix(inp.fg, inp.bg, cov));
        }
        if (has_backdrop && on_backdrop) {
            return premul_backdrop(inp.bg, sa);
        }
        return pane_color(inp.bg);
    }
    // Clamp only outside edge centers, preserving exact 1:1 sampling inside
    // while keeping fractional/scaled sprites from sampling atlas padding.
    let uv = clamp(inp.uv, inp.uv_bounds.xy, inp.uv_bounds.zw);
    if ((inp.flags & FLAG_COLOR_GLYPH) != 0u) {
        let tex = textureSampleLevel(color_glyphs, glyph_sampler, uv, 0.0);
        if (tex.a == 0.0) {
            if (has_backdrop && on_backdrop) {
                return premul_backdrop(inp.bg, sa);
            }
            return pane_color(inp.bg);
        }
        if (has_backdrop && on_backdrop) {
            let bg_c = pane_rgb(inp.bg) * sa;
            let fg_c = pane_rgb(tex.rgb * inp.fg);
            let out_a = mix(sa, 1.0, tex.a);
            return vec4f(mix(bg_c, fg_c, tex.a), out_a);
        }
        return pane_color(mix(inp.bg, tex.rgb * inp.fg, tex.a));
    }
    // 单色 R8Unorm 图集(1B/px):coverage 位于 .r 通道,抗锯齿边缘在线性光空间混合。
    // 原生 DWM 材质模式下字形墨色保持 alpha=1.0 锐利不透明,背景像素按 sa 预乘透出桌面磨砂。
    let ink = textureSampleLevel(glyphs, glyph_sampler, uv, 0.0).r;
    if (ink == 0.0) {
        if (has_backdrop && on_backdrop) {
            return premul_backdrop(inp.bg, sa);
        }
        return pane_color(inp.bg);
    }
    if (ink == 1.0) {
        return pane_color(inp.fg);
    }
    if (has_backdrop && on_backdrop) {
        let bg_c = pane_rgb(inp.bg) * sa;
        let fg_c = pane_rgb(inp.fg);
        let out_a = mix(sa, 1.0, ink);
        return vec4f(mix(bg_c, fg_c, ink), out_a);
    }
    let linear = mix(srgb_to_linear(inp.bg), srgb_to_linear(inp.fg), ink);
    return pane_color(linear_to_srgb(linear));
}

// #77 cover 平铺:屏幕像素坐标 → 图 UV。短边贴满视口,长边按比例
// 裁切居中;图小于视口时自然重复地址(采样器 repeat)
fn bg_uv(px: vec2f) -> vec2f {
    let vp = globals.viewport;
    let img = globals.bg_alpha_size.yz;
    let scale = max(vp.x / img.x, vp.y / img.y); // cover:取大覆盖
    let scaled = img * scale;
    let over = (scaled - vp) / 2.0; // 居中裁切量
    let img_px = px + over; // 视口坐标 → 图内像素坐标
    return img_px / scaled;
}
