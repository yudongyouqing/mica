// Instanced quads, one per cell. Instance: 4 × vec4f (64B stride):
//   (0) [x_px, y_px, u, v]  (1) [w_px, h_px, uw, uvh]
//   (2) fg.rgb,_            (3) bg.rgb,_
// 空白格(空格/spacer)uv 尺寸为 0:vs 输出 ink_mask=0,fragment 不采样出墨。
// 圆角扩展(2026-10 UI 对标):无字形 quad 的 fg/bg alpha 槽复用为
//   bg.w = 上圆角半径,fg.w = 下圆角半径(px,0=方角);fg.rgb 同时复用为
//   底衬色——blend:None 下无 alpha 混合,圆角 AA 只能 premix 已知底色。
// Negative bg.w opts a terminal backdrop into wallpaper sampling.
// 字形 quad 的 fg 是墨色，fg.w < 0 表示彩色位图。
const CORNERS = array<vec2f, 6>(
    vec2f(0.0, 0.0), vec2f(1.0, 0.0), vec2f(0.0, 1.0),
    vec2f(0.0, 1.0), vec2f(1.0, 0.0), vec2f(1.0, 1.0),
);

struct Globals {
    viewport: vec2f,
    /// 图集纹理尺寸(纹素)——UV 归一在 shader 做:实例存纹素坐标,
    /// 高度追加(页式增长)不改变既有条目的采样位置(2026-10-08)
    atlas_size: vec2f,
    /// #77 背景图:alpha 1 = 启用,alpha 0 = 禁用;xy = 图像像素尺寸
    /// (cover 平铺采样归一在 shader 做)
    bg_alpha_size: vec4f,
    pane_tint: vec4f,
    /// 分屏批原点偏移 (xy = pane 左上角像素坐标, zw 保留),免 CPU 逐实例加法遍历
    pane_offset: vec4f,
};
@group(0) @binding(0) var<uniform> globals: Globals;
@group(0) @binding(1) var glyphs: texture_2d<f32>;
@group(0) @binding(2) var glyph_sampler: sampler;
// #77 背景图(binding 3/4 + 语义开关 bg_enabled;无图时 zero view 占位)
@group(0) @binding(3) var bg_image: texture_2d<f32>;
@group(0) @binding(4) var bg_sampler: sampler;

struct VsOut {
    @builtin(position) pos: vec4f,
    @location(0) uv: vec2f,
    @location(1) fg: vec3f,
    @location(2) bg: vec3f,
    @location(3) ink_mask: f32,
    @location(4) local: vec2f,
    @location(5) geo: vec4f,
    @location(6) @interpolate(flat) uv_bounds: vec4f,
};

@vertex
fn vs(
    @builtin(vertex_index) vi: u32,
    @location(0) pos_uv: vec4f,
    @location(1) size_uv: vec4f,
    @location(2) fg: vec4f,
    @location(3) bg: vec4f,
) -> VsOut {
    let corner = CORNERS[vi];
    let x = pos_uv.x + globals.pane_offset.x + corner.x * size_uv.x;
    let y = pos_uv.y + globals.pane_offset.y + corner.y * size_uv.y;
    var out: VsOut;
    out.pos = vec4f(x / globals.viewport.x * 2.0 - 1.0, 1.0 - y / globals.viewport.y * 2.0, 0.0, 1.0);
    // Map the full texel domain to geometry. Rasterization already evaluates
    // pixel centers; shrinking UVs here would resample and soften every glyph.
    let texel = pos_uv.zw + corner * size_uv.zw;
    out.uv = texel / globals.atlas_size;
    let first_center = pos_uv.zw + vec2f(0.5);
    let last_center = first_center + max(size_uv.zw - vec2f(1.0), vec2f(0.0));
    out.uv_bounds = vec4f(first_center / globals.atlas_size, last_center / globals.atlas_size);
    out.fg = fg.rgb;
    out.bg = bg.rgb;
    out.ink_mask = select(0.0, 1.0, size_uv.z > 0.0);
    out.local = corner * size_uv.xy;
    out.geo = vec4f(size_uv.x, size_uv.y, bg.w, fg.w);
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

fn pane_color(rgb: vec3f) -> vec4f {
    if (globals.pane_tint.w < 1.0) {
        return vec4f(mix(globals.pane_tint.rgb, rgb, globals.pane_tint.w), 1.0);
    }
    return vec4f(rgb, 1.0);
}

@fragment
fn fs(inp: VsOut) -> @location(0) vec4f {
    // Only marked terminal backdrops sample the image. UI and decorations
    // keep their solid fill even when drawn in the same batch.
    if (globals.bg_alpha_size.x > 0.0 && inp.ink_mask < 0.5 && inp.geo.z < 0.0) {
        let bgc = textureSampleLevel(bg_image, bg_sampler, bg_uv(inp.pos.xy), 0.0);
        return pane_color(mix(inp.bg, bgc.rgb, globals.bg_alpha_size.x));
    }
    if (inp.geo.z > 0.0 || inp.geo.w > 0.0) {
        // fg.w < 0 哨兵 = 未知底衬(悬浮层):圆角外硬 discard——premix AA
        // 无从谈起,小半径硬边可接受;半径取 bg.w(上下同值)
        let hard = inp.geo.w < 0.0;
        let r_bot = select(inp.geo.w, inp.geo.z, hard);
        let cov = rounded_coverage(inp.local, inp.geo.xy, inp.geo.z, r_bot);
        if (hard) {
            if (cov < 0.5) { discard; }
            return pane_color(inp.bg);
        }
        return pane_color(mix(inp.fg, inp.bg, cov));
    }
    // 空白/纯色背景格(ink_mask=0)直接返回,免去全部背景像素的图集纹理采样。
    if (inp.ink_mask < 0.5) {
        return pane_color(inp.bg);
    }
    // Clamp only outside edge centers, preserving exact 1:1 sampling inside
    // while keeping fractional/scaled sprites from sampling atlas padding.
    // Atlas has mip_level_count=1, so explicit LOD 0 matches textureSample bit-for-bit.
    let tex = textureSampleLevel(glyphs, glyph_sampler, clamp(inp.uv, inp.uv_bounds.xy, inp.uv_bounds.zw), 0.0);
    let ink = tex.a;
    if (ink == 0.0) {
        return pane_color(inp.bg);
    }
    let fg = tex.rgb * inp.fg;
    if (ink == 1.0 || inp.geo.w < 0.0) {
        return pane_color(mix(inp.bg, fg, ink));
    }
    // The swapchain stores display RGB. Only grayscale glyph edges blend
    // in linear light before being encoded back to that same RGB space.
    let linear = mix(srgb_to_linear(inp.bg), srgb_to_linear(fg), ink);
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
