//! 585nm Amber Electroluminescent (EL) flat-panel pixel palette, ImGui theme, and crisp primitives.

// ============================================================================
// 585nm ZnS:Mn Amber Electroluminescent (EL) Phosphor Palette
// ============================================================================
pub(super) const EL_BG_GLASS: [f32; 4] = [0.026, 0.017, 0.004, 1.0];
pub(super) const EL_GRID: [f32; 4] = [0.28, 0.18, 0.03, 0.55];
pub(super) const EL_AXIS: [f32; 4] = [0.56, 0.37, 0.06, 0.85];
pub(super) const EL_BRIGHT: [f32; 4] = [1.00, 0.76, 0.10, 1.0]; // Primary luminous amber-yellow (#FFC21A)
pub(super) const EL_HOT: [f32; 4] = [1.00, 0.91, 0.48, 1.0]; // Hot phosphor highlight (#FFE87A)
pub(super) const EL_ORANGE: [f32; 4] = [0.96, 0.47, 0.07, 1.0]; // Secondary warm amber-orange (#F57812)
pub(super) const EL_MID: [f32; 4] = [0.80, 0.52, 0.05, 1.0]; // Medium phosphor amber
pub(super) const EL_MUTED: [f32; 4] = [0.54, 0.36, 0.07, 1.0]; // Dim glass / secondary labels
pub(super) const EL_CRIT: [f32; 4] = [1.00, 0.28, 0.08, 1.0]; // Scorching orange-red fault/error

/// Apply an authentic 1980s Amber Electroluminescent (EL) flat-panel pixel theme to Dear ImGui.
///
/// Disables line/fill anti-aliasing and all corner rounding so every border, widget, LED,
/// and plot matches ImGui's crisp bitmap font aesthetic.
pub fn apply_el_amber_theme(style: &mut imgui::Style) {
    // Pure pixel-sharp 90-degree corners, zero rounding, and zero anti-aliasing.
    style.window_rounding = 0.0;
    style.child_rounding = 0.0;
    style.popup_rounding = 0.0;
    style.frame_rounding = 0.0;
    style.scrollbar_rounding = 0.0;
    style.grab_rounding = 0.0;
    style.tab_rounding = 0.0;

    style.window_border_size = 1.0;
    style.child_border_size = 1.0;
    style.popup_border_size = 1.0;
    style.frame_border_size = 1.0;
    style.tab_border_size = 1.0;

    style.anti_aliased_lines = false;
    style.anti_aliased_lines_use_tex = false;
    style.anti_aliased_fill = false;

    style.window_padding = [6.0, 6.0];
    style.frame_padding = [6.0, 3.0];
    style.item_spacing = [6.0, 4.0];

    use imgui::StyleColor::*;
    style[Text] = EL_BRIGHT;
    style[TextDisabled] = EL_MUTED;
    style[WindowBg] = [0.036, 0.024, 0.005, 1.0];
    style[ChildBg] = [0.044, 0.029, 0.006, 1.0];
    style[PopupBg] = [0.052, 0.035, 0.008, 0.98];
    style[Border] = [0.46, 0.30, 0.05, 0.85];
    style[BorderShadow] = [0.0, 0.0, 0.0, 0.0];

    style[FrameBg] = [0.10, 0.066, 0.012, 1.0];
    style[FrameBgHovered] = [0.18, 0.12, 0.022, 1.0];
    style[FrameBgActive] = [0.26, 0.17, 0.030, 1.0];

    style[TitleBg] = [0.07, 0.045, 0.009, 1.0];
    style[TitleBgActive] = [0.16, 0.105, 0.018, 1.0];
    style[TitleBgCollapsed] = [0.05, 0.032, 0.006, 0.90];
    style[MenuBarBg] = [0.06, 0.040, 0.008, 1.0];

    style[ScrollbarBg] = [0.03, 0.02, 0.004, 1.0];
    style[ScrollbarGrab] = [0.36, 0.24, 0.04, 1.0];
    style[ScrollbarGrabHovered] = [0.58, 0.39, 0.06, 1.0];
    style[ScrollbarGrabActive] = EL_BRIGHT;

    style[CheckMark] = EL_HOT;
    style[SliderGrab] = [0.42, 0.27, 0.04, 1.0];
    style[SliderGrabActive] = [0.58, 0.38, 0.06, 1.0];

    style[Button] = [0.15, 0.098, 0.018, 1.0];
    style[ButtonHovered] = [0.27, 0.18, 0.030, 1.0];
    style[ButtonActive] = [0.40, 0.26, 0.042, 1.0];

    style[Header] = [0.20, 0.13, 0.022, 0.90];
    style[HeaderHovered] = [0.32, 0.21, 0.036, 0.95];
    style[HeaderActive] = [0.44, 0.29, 0.048, 1.0];

    style[Separator] = [0.38, 0.25, 0.04, 0.80];
    style[SeparatorHovered] = EL_BRIGHT;
    style[SeparatorActive] = EL_HOT;

    style[ResizeGrip] = [0.42, 0.28, 0.04, 0.55];
    style[ResizeGripHovered] = EL_BRIGHT;
    style[ResizeGripActive] = EL_HOT;

    style[Tab] = [0.09, 0.06, 0.012, 1.0];
    style[TabHovered] = [0.26, 0.17, 0.028, 1.0];
    style[TabActive] = [0.20, 0.135, 0.022, 1.0];
    style[TabUnfocused] = [0.07, 0.045, 0.009, 1.0];
    style[TabUnfocusedActive] = [0.14, 0.092, 0.016, 1.0];

    style[DockingPreview] = [1.00, 0.72, 0.08, 0.55];
    style[DockingEmptyBg] = [0.020, 0.013, 0.003, 1.0];

    style[PlotLines] = EL_BRIGHT;
    style[PlotLinesHovered] = EL_HOT;
    style[PlotHistogram] = EL_ORANGE;
    style[PlotHistogramHovered] = EL_HOT;

    style[TableHeaderBg] = [0.13, 0.086, 0.016, 1.0];
    style[TableBorderStrong] = [0.42, 0.28, 0.05, 0.90];
    style[TableBorderLight] = [0.24, 0.16, 0.03, 0.75];
    style[TableRowBg] = [0.032, 0.021, 0.005, 1.0];
    style[TableRowBgAlt] = [0.052, 0.034, 0.008, 1.0];

    style[TextSelectedBg] = [0.65, 0.44, 0.06, 0.45];
    style[NavHighlight] = EL_HOT;
}

/// Draw a pixel-snapped aliased circle using integer-quantized segments (no AA blur).
pub(super) fn draw_pixel_circle(draw: &imgui::DrawListMut<'_>, cx: f32, cy: f32, radius: f32, color: [f32; 4]) {
    let steps = ((radius * 1.6) as usize).clamp(24, 96);
    let mut prev = [(cx + radius).floor(), cy.floor()];
    for i in 1..=steps {
        let ang = std::f32::consts::TAU * (i as f32 / steps as f32);
        let cur = [(cx + ang.cos() * radius).floor(), (cy + ang.sin() * radius).floor()];
        draw.add_line(prev, cur, color).thickness(1.0).build();
        prev = cur;
    }
}
