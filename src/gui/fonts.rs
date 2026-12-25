//! Dear ImGui font loading policy:
//! - Uses Dear ImGui's built-in default font (`ProggyClean`) as the primary font.
//! - Optionally merges a user-specified or macOS system fallback font using `merge_mode = true`
//!   so extended glyphs render gracefully without replacing the default ImGui aesthetic.

use std::path::{Path, PathBuf};

use imgui::{Context, FontConfig, FontGlyphRanges, FontSource};

#[cfg(target_os = "macos")]
const SYSTEM_FALLBACK_FONT_CANDIDATES: &[&str] = &[
    "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
    "/System/Library/Fonts/SFNS.ttf",
    "/System/Library/Fonts/Geneva.ttf",
    "/System/Library/Fonts/Helvetica.ttc",
    "/System/Library/Fonts/Supplemental/Arial.ttf",
];

#[cfg(target_os = "windows")]
const SYSTEM_FALLBACK_FONT_CANDIDATES: &[&str] = &[
    r"C:\Windows\Fonts\consola.ttf",
    r"C:\Windows\Fonts\segoeui.ttf",
    r"C:\Windows\Fonts\arial.ttf",
];

#[cfg(target_os = "linux")]
const SYSTEM_FALLBACK_FONT_CANDIDATES: &[&str] = &[
    "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
    "/usr/share/fonts/noto/NotoSansMono-Regular.ttf",
    "/usr/share/fonts/gnu-free/FreeMono.ttf",
];

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
const SYSTEM_FALLBACK_FONT_CANDIDATES: &[&str] = &[];

/// Configure ImGui's font atlas with the built-in default font and optional system fallback.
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
    let fallback_size = 13.0 * int_scale;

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
        // enables MergeMode for every source after the first (acting as glyph fallback).
        let merge_cfg = FontConfig {
            size_pixels: fallback_size,
            glyph_ranges: FontGlyphRanges::default(),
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
            "ImGui default font ({:.0}px) + merged fallback '{}'",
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
