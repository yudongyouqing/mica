//! Terminal colors -> concrete RGB for the renderer. Palette is the single
//! source (mica-core `config::palette`); nothing is hardcoded here.

use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};

use mica_core::config::palette::Palette;

pub(crate) fn rgb3(rgb: Rgb) -> [u8; 3] {
    [rgb.r, rgb.g, rgb.b]
}

pub(crate) fn mix(from: [u8; 3], to: [u8; 3], amount: f32) -> [u8; 3] {
    std::array::from_fn(|i| {
        let start = f32::from(from[i]);
        (start + (f32::from(to[i]) - start) * amount).round() as u8
    })
}

/// 256 项 sRGB → 线性亮度查表,避免热路径每格重复调用 `f32::powf(2.4)`。
static SRGB_LINEAR_LUT: std::sync::LazyLock<[f32; 256]> = std::sync::LazyLock::new(|| {
    std::array::from_fn(|i| {
        let s = i as f32 / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    })
});

/// #90 WCAG 相对亮度(sRGB 简化线性化,与逐通道 powf 逐位等价)
pub fn relative_luminance(rgb: [u8; 3]) -> f32 {
    let lut = &*SRGB_LINEAR_LUT;
    0.2126 * lut[usize::from(rgb[0])]
        + 0.7152 * lut[usize::from(rgb[1])]
        + 0.0722 * lut[usize::from(rgb[2])]
}

/// Resolve terminal colors from the theme, including the separate dim names.
pub fn resolve(color: Color, palette: &Palette) -> [u8; 3] {
    let dim = |rgb| mix(rgb3(palette.bg), rgb3(rgb), palette.faint_opacity);
    match color {
        Color::Spec(rgb) => rgb3(rgb),
        Color::Named(NamedColor::Foreground | NamedColor::BrightForeground) => rgb3(palette.fg),
        Color::Named(NamedColor::Background) => rgb3(palette.bg),
        Color::Named(NamedColor::Cursor) => rgb3(palette.cursor),
        Color::Named(NamedColor::DimForeground) => dim(palette.fg),
        Color::Named(
            named @ (NamedColor::DimBlack
            | NamedColor::DimRed
            | NamedColor::DimGreen
            | NamedColor::DimYellow
            | NamedColor::DimBlue
            | NamedColor::DimMagenta
            | NamedColor::DimCyan
            | NamedColor::DimWhite),
        ) => dim(palette.colors[named as usize - NamedColor::DimBlack as usize]),
        Color::Named(named) => rgb3(palette.colors[named as usize]),
        Color::Indexed(i) => rgb3(palette.query(usize::from(i))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::vte::ansi::Rgb;
    use mica_core::config::palette::Palette;

    #[test]
    fn dim_named_colors_use_the_base_slot_and_foreground() {
        let p = Palette {
            bg: Rgb { r: 0, g: 0, b: 0 },
            fg: Rgb {
                r: 90,
                g: 60,
                b: 30,
            },
            ..Palette::DEFAULT
        };
        assert_eq!(resolve(Color::Named(NamedColor::DimRed), &p), [102, 51, 51]);
        assert_eq!(
            resolve(Color::Named(NamedColor::DimForeground), &p),
            [45, 30, 15]
        );
    }

    #[test]
    fn named_defaults_resolve_to_palette_ink() {
        let p = Palette::DEFAULT;
        assert_eq!(
            resolve(Color::Named(NamedColor::Foreground), &p),
            [0xff, 0xff, 0xff]
        );
        assert_eq!(
            resolve(Color::Named(NamedColor::Background), &p),
            [0x28, 0x2c, 0x34]
        );
    }

    #[test]
    fn base16_named_colors_map_directly() {
        let p = Palette::DEFAULT;
        assert_eq!(
            resolve(Color::Named(NamedColor::Red), &p),
            [0xcc, 0x66, 0x66]
        );
        assert_eq!(
            resolve(Color::Named(NamedColor::BrightWhite), &p),
            [0xea, 0xea, 0xea]
        );
    }

    #[test]
    fn custom_palette_drives_named_and_indexed_slots() {
        let mut p = Palette::DEFAULT;
        p.apply_pair("palette", "1=#ff5555").unwrap();
        p.apply_pair("palette", "5=#010203").unwrap();
        // Named 走槽位
        assert_eq!(
            resolve(Color::Named(NamedColor::Red), &p),
            [0xff, 0x55, 0x55]
        );
        // 同一槽位被 256 色索引等价命中
        assert_eq!(resolve(Color::Indexed(1), &p), [0xff, 0x55, 0x55]);
        assert_eq!(resolve(Color::Indexed(5), &p), [1, 2, 3]);
    }

    #[test]
    fn custom_palette_drives_default_ink() {
        let mut p = Palette::DEFAULT;
        p.apply_pair("foreground", "#112233").unwrap();
        p.apply_pair("background", "#abcdef").unwrap();
        assert_eq!(
            resolve(Color::Named(NamedColor::Foreground), &p),
            [0x11, 0x22, 0x33]
        );
        assert_eq!(
            resolve(Color::Named(NamedColor::Background), &p),
            [0xab, 0xcd, 0xef]
        );
    }

    #[test]
    fn indexed_cube_follows_xterm_formula() {
        let p = Palette::DEFAULT;
        assert_eq!(resolve(Color::Indexed(16), &p), [0, 0, 0]);
        assert_eq!(resolve(Color::Indexed(196), &p), [255, 0, 0]);
        assert_eq!(resolve(Color::Indexed(231), &p), [255, 255, 255]);
    }

    #[test]
    fn indexed_grayscale_ramp() {
        let p = Palette::DEFAULT;
        assert_eq!(resolve(Color::Indexed(232), &p), [8, 8, 8]);
        assert_eq!(resolve(Color::Indexed(244), &p), [128, 128, 128]);
        assert_eq!(resolve(Color::Indexed(255), &p), [238, 238, 238]);
    }

    #[test]
    fn direct_specs_pass_through() {
        let p = Palette::DEFAULT;
        assert_eq!(
            resolve(
                Color::Spec(Rgb {
                    r: 12,
                    g: 34,
                    b: 56
                }),
                &p
            ),
            [12, 34, 56]
        );
    }
}
