//! Dear ImGui font loading policy:
//! - Uses Dear ImGui's built-in default pixel font (`ProggyClean`) for all ASCII glyphs.
//! - Automatically merges a platform CJK/Unicode system fallback font (`MergeMode = true`) with
//!   `FontGlyphRanges::chinese_simplified_common()` so localized OS audio device names (e.g.,
//!   `MacBook Pro 扬声器`, `麦克风`, Japanese/fullwidth labels) render cleanly without altering the
//!   retro pixel-art English UI.

use std::path::{Path, PathBuf};

use imgui::{Context, FontConfig, FontGlyphRanges, FontSource};

#[cfg(target_os = "macos")]
const SYSTEM_FALLBACK_FONT_CANDIDATES: &[&str] = &[
    // Prefer pixel-native GNU Unifont (like ImHex) if installed via Homebrew, then verified
    // macOS CJK TTF/TTC fonts (`clear_input_data()` frees raw TTF bytes right after GPU upload).
    "/opt/homebrew/share/fonts/unifont.otf",
    "/usr/local/share/fonts/unifont.otf",
    "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
    "/System/Library/Fonts/Hiragino Sans GB.ttc",
    "/System/Library/Fonts/STHeiti Light.ttc",
    "/System/Library/Fonts/STHeiti Medium.ttc",
    "/System/Library/Fonts/PingFang.ttc",
];

#[cfg(target_os = "windows")]
const SYSTEM_FALLBACK_FONT_CANDIDATES: &[&str] = &[
    r"C:\Windows\Fonts\simsun.ttc",
    r"C:\Windows\Fonts\simhei.ttf",
    r"C:\Windows\Fonts\msyh.ttc",
    r"C:\Windows\Fonts\msyh.ttf",
    r"C:\Windows\Fonts\segoeui.ttf",
    r"C:\Windows\Fonts\arial.ttf",
];

#[cfg(target_os = "linux")]
const SYSTEM_FALLBACK_FONT_CANDIDATES: &[&str] = &[
    "/usr/share/fonts/gnu-free/unifont.otf",
    "/usr/share/fonts/TTF/unifont.ttf",
    "/usr/share/fonts/unifont/unifont.otf",
    "/usr/share/fonts/wenquanyi/wqy-microhei/wqy-microhei.ttc",
    "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
    "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
];

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
const SYSTEM_FALLBACK_FONT_CANDIDATES: &[&str] = &[];

/// Configure ImGui's font atlas with the built-in default pixel font and CJK/Unicode fallback.
///
/// Returns a human-readable English description of the loaded font configuration for logging.
pub fn configure_fonts(
    imgui: &mut Context,
    explicit_fallback: Option<&Path>,
    enable_system_fallback: bool,
    hidpi_scale: f32,
) -> String {
    // Snap HiDPI scaling to an exact integer multiple so ImGui's 13px bitmap font stays razor-sharp.
    let int_scale = hidpi_scale.round().max(1.0);
    let base_size = 13.0 * int_scale;
    // Slightly taller CJK fallback matches ProggyClean's visual cap-height & baseline cleanly.
    let fallback_size = 14.0 * int_scale;

    let fallback_path: Option<PathBuf> = if let Some(path) = explicit_fallback {
        Some(path.to_path_buf())
    } else if enable_system_fallback {
        SYSTEM_FALLBACK_FONT_CANDIDATES
            .iter()
            .map(PathBuf::from)
            .find(|p| p.exists())
    } else {
        None
    };

    let fallback_bytes: Option<(PathBuf, Vec<u8>)> = fallback_path.and_then(|path| {
        match std::fs::read(&path) {
            Ok(bytes) => Some((path, bytes)),
            Err(e) => {
                tracing::warn!("Failed to read fallback font '{}': {}", path.display(), e);
                None
            }
        }
    });

    let fonts = imgui.fonts();
    fonts.clear();

    let default_cfg = FontConfig {
        size_pixels: base_size,
        oversample_h: 1,
        oversample_v: 1,
        pixel_snap_h: true,
        ..FontConfig::default()
    };

    if let Some((ref path, ref bytes)) = fallback_bytes {
        // In imgui-rs 0.12, passing multiple FontSource entries to `add_font` automatically
        // enables MergeMode for every source after the first: ASCII stays on ProggyClean while
        // CJK/extended glyphs fall back to the merged system font.
        let merge_cfg = FontConfig {
            size_pixels: fallback_size,
            glyph_ranges: FontGlyphRanges::chinese_simplified_common(),
            glyph_offset: [0.0, 1.0 * int_scale],
            oversample_h: 1,
            oversample_v: 1,
            pixel_snap_h: true,
            ..FontConfig::default()
        };
        fonts.add_font(&[
            FontSource::DefaultFontData {
                config: Some(default_cfg),
            },
            FontSource::TtfData {
                data: bytes,
                size_pixels: fallback_size,
                config: Some(merge_cfg),
            },
        ]);
        imgui.io_mut().font_global_scale = 1.0 / int_scale;
        format!(
            "ImGui default font ({:.0}px) + CJK fallback '{}'",
            base_size,
            path.display()
        )
    } else {
        fonts.add_font(&[FontSource::DefaultFontData {
            config: Some(default_cfg),
        }]);
        imgui.io_mut().font_global_scale = 1.0 / int_scale;
        format!("ImGui default font ({:.0}px, no fallback merged)", base_size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_cjk_fallback_loads_and_renders_chinese_device_glyphs() {
        let _imgui_guard = crate::gui::IMGUI_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut imgui = Context::create();
        imgui.set_ini_filename(None);
        let summary = configure_fonts(&mut imgui, None, true, 2.0);
        let tex = imgui.fonts().build_rgba32_texture();
        assert!(tex.width > 0 && tex.height > 0);
        // Ensure atlas fits comfortably within standard GPU texture limits (8192px).
        assert!(
            tex.width <= 8192 && tex.height <= 8192,
            "Font atlas {}x{} exceeds 8192px GPU limit ({})",
            tex.width,
            tex.height,
            summary
        );

        #[cfg(target_os = "macos")]
        {
            assert!(
                summary.contains("CJK fallback"),
                "Expected macOS system CJK fallback font to load, got: {}",
                summary
            );
            let font_id = imgui.fonts().fonts()[0];
            let font = imgui.fonts().get_font(font_id).expect("default font");
            // Verify Chinese audio device glyphs are genuinely rasterized (not '?').
            let raw_font = font as *const imgui::Font as *mut imgui::sys::ImFont;
            for ch in ['扬', '声', '器', '麦', '克', '风', '耳', '机', 'A', '0'] {
                let glyph = unsafe { imgui::sys::ImFont_FindGlyphNoFallback(raw_font, ch as u32) };
                assert!(
                    !glyph.is_null(),
                    "Missing glyph '{}' (U+{:04X}) in font atlas ({})",
                    ch,
                    ch as u32,
                    summary
                );
            }
        }
    }
}
