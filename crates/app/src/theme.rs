use eframe::egui::{self, Color32, CornerRadius, FontDefinitions, FontFamily, FontId, Margin, Stroke, Style, TextStyle, Visuals};
use livability_engine::tiles::MapTheme;

/// Swiss-GIS Hybrid color palette tokens (zero glassmorphism, crisp 1px hairlines, tight GIS density).
#[derive(Debug, Clone, Copy)]
pub struct SwissPalette {
    pub bg_panel: Color32,
    pub bg_chrome: Color32,
    pub bg_inset: Color32,
    pub border: Color32,
    pub border_strong: Color32,
    pub ink_primary: Color32,
    pub ink_muted: Color32,
    pub accent_bg: Color32,
    pub accent_fg: Color32,
    pub cobalt: Color32,
    pub ok_green: Color32,
    pub warn_amber: Color32,
    pub err_red: Color32,
    pub bar_track: Color32,
    pub bar_fill: Color32,
}

impl SwissPalette {
    pub fn for_theme(theme: MapTheme) -> Self {
        match theme {
            MapTheme::Light => Self {
                bg_panel: Color32::from_rgb(0xF6, 0xF5, 0xF0),     // Warm matte paper-white
                bg_chrome: Color32::from_rgb(0xEC, 0xEC, 0xE7),    // Neutral toolbar / status chrome
                bg_inset: Color32::from_rgb(0xFF, 0xFF, 0xFD),     // Crisp field inset
                border: Color32::from_rgb(0xC8, 0xC6, 0xBE),       // 1px Swiss hairline
                border_strong: Color32::from_rgb(0x8E, 0x8C, 0x84),
                ink_primary: Color32::from_rgb(0x17, 0x17, 0x15),  // Charcoal ink
                ink_muted: Color32::from_rgb(0x5C, 0x5B, 0x55),
                accent_bg: Color32::from_rgb(0x17, 0x17, 0x15),
                accent_fg: Color32::from_rgb(0xF6, 0xF5, 0xF0),
                cobalt: Color32::from_rgb(0x1D, 0x4E, 0xD8),
                ok_green: Color32::from_rgb(0x15, 0x80, 0x3D),
                warn_amber: Color32::from_rgb(0xB4, 0x53, 0x09),
                err_red: Color32::from_rgb(0xB9, 0x1C, 0x1C),
                bar_track: Color32::from_rgb(0xDF, 0xDE, 0xD7),
                bar_fill: Color32::from_rgb(0x28, 0x28, 0x25),
            },
            MapTheme::Dark => Self {
                bg_panel: Color32::from_rgb(0x1B, 0x1D, 0x21),
                bg_chrome: Color32::from_rgb(0x15, 0x17, 0x1A),
                bg_inset: Color32::from_rgb(0x23, 0x26, 0x2C),
                border: Color32::from_rgb(0x36, 0x3A, 0x42),
                border_strong: Color32::from_rgb(0x52, 0x57, 0x63),
                ink_primary: Color32::from_rgb(0xE8, 0xE7, 0xE2),
                ink_muted: Color32::from_rgb(0x9A, 0x9C, 0xA2),
                accent_bg: Color32::from_rgb(0xE8, 0xE7, 0xE2),
                accent_fg: Color32::from_rgb(0x15, 0x17, 0x1A),
                cobalt: Color32::from_rgb(0x60, 0xA5, 0xFA),
                ok_green: Color32::from_rgb(0x22, 0xC5, 0x5E),
                warn_amber: Color32::from_rgb(0xF5, 0x9E, 0x0B),
                err_red: Color32::from_rgb(0xEF, 0x44, 0x44),
                bar_track: Color32::from_rgb(0x32, 0x36, 0x3E),
                bar_fill: Color32::from_rgb(0xC8, 0xCA, 0xCF),
            },
        }
    }
}

pub fn apply_swiss_gis_style(ctx: &egui::Context, theme: MapTheme) {
    let p = SwissPalette::for_theme(theme);
    let mut style = Style::default();

    // The bundled proportional fonts lack arrows, geometric shapes and ● — Hack has them all.
    let mut fonts = FontDefinitions::default();
    if let Some(family) = fonts.families.get_mut(&FontFamily::Proportional) {
        family.push("Hack".to_owned());
    }
    ctx.set_fonts(fonts);

    // Tight, purposeful typography (compact GIS density)
    style.text_styles.insert(TextStyle::Heading, FontId::new(13.5, FontFamily::Proportional));
    style.text_styles.insert(TextStyle::Body, FontId::new(11.5, FontFamily::Proportional));
    style.text_styles.insert(TextStyle::Button, FontId::new(11.0, FontFamily::Proportional));
    style.text_styles.insert(TextStyle::Small, FontId::new(10.0, FontFamily::Proportional));
    style.text_styles.insert(TextStyle::Monospace, FontId::new(10.5, FontFamily::Monospace));

    // Tight compact GIS spacing (fixing excessive padding)
    style.spacing.item_spacing = egui::vec2(5.0, 3.0);
    style.spacing.button_padding = egui::vec2(6.0, 2.0);
    style.spacing.window_margin = Margin::same(6);
    style.spacing.indent = 10.0;
    style.spacing.slider_width = 112.0;
    style.spacing.slider_rail_height = 3.0;
    // Reserve room for the scrollbar so it never sits on top of right-aligned numbers.
    style.spacing.scroll = egui::style::ScrollStyle::thin();
    style.spacing.combo_width = 128.0;
    style.spacing.interact_size = egui::vec2(28.0, 20.0);

    let mut v = match theme {
        MapTheme::Light => Visuals::light(),
        MapTheme::Dark => Visuals::dark(),
    };

    let sharp = CornerRadius::same(2);
    v.window_corner_radius = sharp;
    v.menu_corner_radius = sharp;
    v.window_shadow = egui::epaint::Shadow::NONE;
    v.popup_shadow = egui::epaint::Shadow::NONE;

    v.panel_fill = p.bg_panel;
    v.window_fill = p.bg_panel;
    v.faint_bg_color = p.bg_chrome;
    v.extreme_bg_color = p.bg_inset;
    v.window_stroke = Stroke::new(1.0_f32, p.border_strong);

    // No `override_text_color`: it would also repaint text on selected (dark) rows, hiding it.
    v.selection.bg_fill = p.accent_bg;
    v.selection.stroke = Stroke::new(1.0_f32, p.accent_fg);

    v.widgets.noninteractive.bg_fill = p.bg_panel;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, p.border);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, p.ink_primary);
    v.widgets.noninteractive.corner_radius = sharp;

    v.widgets.inactive.bg_fill = p.bg_inset;
    v.widgets.inactive.weak_bg_fill = p.bg_chrome;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, p.border);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, p.ink_primary);
    v.widgets.inactive.corner_radius = sharp;

    v.widgets.hovered.bg_fill = p.bg_chrome;
    v.widgets.hovered.weak_bg_fill = p.bg_chrome;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, p.ink_primary);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, p.ink_primary);
    v.widgets.hovered.corner_radius = sharp;

    // `active.fg_stroke` doubles as egui's colour for every `.strong()` label, so it must be ink.
    v.widgets.active.bg_fill = p.bar_track;
    v.widgets.active.weak_bg_fill = p.bar_track;
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, p.ink_primary);
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, p.ink_primary);
    v.widgets.active.corner_radius = sharp;

    v.widgets.open.bg_fill = p.bg_chrome;
    v.widgets.open.weak_bg_fill = p.bg_chrome;
    v.widgets.open.bg_stroke = Stroke::new(1.0_f32, p.ink_primary);
    v.widgets.open.fg_stroke = Stroke::new(1.0_f32, p.ink_primary);
    v.widgets.open.corner_radius = sharp;

    v.handle_shape = egui::style::HandleShape::Rect { aspect_ratio: 0.4 };
    v.slider_trailing_fill = true;

    style.visuals = v;
    ctx.set_style(style);
}

pub fn rgb32([r, g, b]: [u8; 3]) -> Color32 {
    Color32::from_rgb(r, g, b)
}

/// Black or white, whichever reads better on `bg` (the ramps span near-white to near-black).
pub fn ink_on(bg: Color32) -> Color32 {
    let luma = 0.299 * bg.r() as f32 + 0.587 * bg.g() as f32 + 0.114 * bg.b() as f32;
    if luma > 150.0 {
        Color32::from_rgb(0x17, 0x17, 0x15)
    } else {
        Color32::WHITE
    }
}

/// Thin-rail slider that stays visible on both panel and inset backgrounds.
pub fn swiss_slider(
    ui: &mut egui::Ui,
    p: &SwissPalette,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    width: f32,
) -> egui::Response {
    ui.scope(|ui| {
        ui.spacing_mut().slider_width = width;
        ui.visuals_mut().widgets.inactive.bg_fill = p.border;
        ui.visuals_mut().selection.bg_fill = p.bar_fill;
        ui.add(egui::Slider::new(value, range).show_value(false))
    })
    .inner
}

/// Single-line label that shortens with "…" and shows the full text on hover.
pub fn fit_label(ui: &mut egui::Ui, text: egui::RichText) -> egui::Response {
    ui.add(egui::Label::new(text).truncate())
}

/// Crisp uppercase section header with 1px bottom hairline rule (Swiss-GIS style).
pub fn section_header(ui: &mut egui::Ui, p: &SwissPalette, title: &str, right_hint: Option<&str>) {
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(title)
                .size(10.0)
                .strong()
                .color(p.ink_muted),
        );
        if let Some(hint) = right_hint {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(egui::RichText::new(hint).size(9.5).monospace().color(p.ink_muted));
            });
        }
    });
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 2.0), egui::Sense::hover());
    ui.painter().hline(rect.x_range(), rect.center().y, Stroke::new(1.0_f32, p.border));
    ui.add_space(2.0);
}

/// Compact Swiss toggle button (crisp charcoal fill when active, hairline outline when inactive).
pub fn swiss_toggle_button(ui: &mut egui::Ui, p: &SwissPalette, label: &str, active: bool) -> egui::Response {
    let (fill, fg, stroke) = if active {
        (p.accent_bg, p.accent_fg, Stroke::new(1.0_f32, p.accent_bg))
    } else {
        (p.bg_inset, p.ink_primary, Stroke::new(1.0_f32, p.border))
    };
    ui.add(
        egui::Button::new(egui::RichText::new(label).size(10.5).color(fg))
            .fill(fill)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(2)),
    )
}
