//! Visual design: colour palette, egui style, fonts and a few custom widgets
//! (icon buttons, accent buttons, pills) shared by the front end.

use eframe::egui::{
    self, Color32, CornerRadius, FontFamily, FontId, Margin, Rect, Response, Sense, Shadow, Stroke, TextStyle, Theme, Ui,
    Vec2, pos2, vec2,
};

use crate::icons::{self, Icon};

// ----------------------------------------------------------------------------- palette

#[derive(Clone, Copy)]
pub struct Palette {
    /// window background
    pub bg: Color32,
    /// panels and cards
    pub surface: Color32,
    /// raised elements: hovered rows, inputs, dialogs
    pub raised: Color32,
    pub border: Color32,
    pub border_strong: Color32,
    pub text: Color32,
    pub text_dim: Color32,
    pub text_faint: Color32,
    pub accent: Color32,
    pub accent2: Color32,
    /// translucent accent for selection / active fills
    pub accent_soft: Color32,
    /// text drawn on top of `accent`
    pub on_accent: Color32,
    pub danger: Color32,
    pub danger_soft: Color32,
    pub success: Color32,
    pub warn: Color32,
}

impl Palette {
    pub const DARK: Self = Self {
        bg: Color32::from_rgb(0x0A, 0x0D, 0x14),
        surface: Color32::from_rgb(0x10, 0x15, 0x20),
        raised: Color32::from_rgb(0x18, 0x1F, 0x2E),
        border: Color32::from_rgb(0x1E, 0x27, 0x38),
        border_strong: Color32::from_rgb(0x2C, 0x38, 0x4F),
        text: Color32::from_rgb(0xE6, 0xEB, 0xF5),
        text_dim: Color32::from_rgb(0x94, 0xA0, 0xB8),
        text_faint: Color32::from_rgb(0x5C, 0x68, 0x80),
        accent: Color32::from_rgb(0x2D, 0xD4, 0xE6),
        accent2: Color32::from_rgb(0x8B, 0x7C, 0xF8),
        accent_soft: Color32::from_rgba_premultiplied(0x0B, 0x35, 0x3A, 0x40),
        on_accent: Color32::from_rgb(0x04, 0x16, 0x1A),
        danger: Color32::from_rgb(0xF4, 0x6A, 0x7E),
        danger_soft: Color32::from_rgba_premultiplied(0x3D, 0x1A, 0x20, 0x40),
        success: Color32::from_rgb(0x3D, 0xDC, 0x97),
        warn: Color32::from_rgb(0xF5, 0xB7, 0x4F),
    };

    pub const LIGHT: Self = Self {
        bg: Color32::from_rgb(0xF3, 0xF5, 0xF9),
        surface: Color32::from_rgb(0xFF, 0xFF, 0xFF),
        raised: Color32::from_rgb(0xEC, 0xF0, 0xF6),
        border: Color32::from_rgb(0xE1, 0xE6, 0xEE),
        border_strong: Color32::from_rgb(0xC9, 0xD1, 0xDE),
        text: Color32::from_rgb(0x10, 0x16, 0x24),
        text_dim: Color32::from_rgb(0x52, 0x5E, 0x75),
        text_faint: Color32::from_rgb(0x94, 0x9E, 0xB2),
        accent: Color32::from_rgb(0x08, 0x91, 0xB2),
        accent2: Color32::from_rgb(0x6D, 0x5B, 0xEF),
        accent_soft: Color32::from_rgb(0xE0, 0xF5, 0xF9),
        on_accent: Color32::WHITE,
        danger: Color32::from_rgb(0xDC, 0x26, 0x4B),
        danger_soft: Color32::from_rgb(0xFD, 0xE8, 0xEC),
        success: Color32::from_rgb(0x0F, 0xA9, 0x6B),
        warn: Color32::from_rgb(0xC2, 0x7A, 0x0B),
    };

    pub fn of(ctx: &egui::Context) -> Self {
        Self::for_theme(ctx.theme())
    }

    pub fn for_theme(theme: Theme) -> Self {
        match theme {
            Theme::Dark => Self::DARK,
            Theme::Light => Self::LIGHT,
        }
    }
}

pub const RADIUS: u8 = 8;
pub const RADIUS_LG: u8 = 12;

// ----------------------------------------------------------------------------- install

pub fn install(ctx: &egui::Context) {
    install_fonts(ctx);
    for theme in [Theme::Dark, Theme::Light] {
        ctx.set_style_of(theme, style(Palette::for_theme(theme), theme));
    }
}

/// Prefer the platform UI font (Segoe UI on Windows) over egui's bundled one; the
/// bundled fonts stay as fallbacks for any glyph the system font lacks.
fn install_fonts(ctx: &egui::Context) {
    use egui::epaint::text::{FontData, FontDefinitions};
    use std::sync::Arc;

    let mut defs = FontDefinitions::default();
    let proportional = defs.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let monospace = defs.families.get(&FontFamily::Monospace).cloned().unwrap_or_default();
    let mut semibold = proportional.clone();

    #[cfg(windows)]
    {
        let dir = std::env::var_os("WINDIR").map(std::path::PathBuf::from).unwrap_or_else(|| "C:\\Windows".into());
        let mut load = |name: &str, files: &[&str], families: &mut [&mut Vec<String>]| {
            let Some(bytes) = files.iter().find_map(|f| std::fs::read(dir.join("Fonts").join(f)).ok()) else { return };
            defs.font_data.insert(name.to_owned(), Arc::new(FontData::from_owned(bytes)));
            for fam in families {
                fam.insert(0, name.to_owned());
            }
        };
        let (mut prop, mut mono) = (proportional.clone(), monospace.clone());
        load("ui", &["segoeui.ttf"], &mut [&mut prop, &mut semibold]);
        load("ui-semibold", &["seguisb.ttf"], &mut [&mut semibold]);
        load("mono", &["CascadiaMono.ttf", "consola.ttf"], &mut [&mut mono]);
        defs.families.insert(FontFamily::Proportional, prop);
        defs.families.insert(FontFamily::Monospace, mono);
    }
    // Always define the named family: egui panics on unknown families.
    defs.families.insert(FontFamily::Name("semibold".into()), semibold);
    ctx.set_fonts(defs);
}

/// Font family used for headings and emphasised labels.
pub fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("semibold".into()))
}

fn style(p: Palette, theme: Theme) -> egui::Style {
    let mut s = egui::Style {
        visuals: match theme {
            Theme::Dark => egui::Visuals::dark(),
            Theme::Light => egui::Visuals::light(),
        },
        text_styles: [
            (TextStyle::Small, FontId::proportional(11.5)),
            (TextStyle::Body, FontId::proportional(14.0)),
            (TextStyle::Button, FontId::proportional(14.0)),
            (TextStyle::Heading, semibold(19.0)),
            (TextStyle::Monospace, FontId::monospace(13.0)),
        ]
        .into(),
        ..Default::default()
    };

    let sp = &mut s.spacing;
    sp.item_spacing = vec2(8.0, 6.0);
    sp.button_padding = vec2(12.0, 6.0);
    sp.interact_size = vec2(32.0, 30.0);
    sp.window_margin = Margin::same(20);
    sp.menu_margin = Margin::same(6);
    sp.combo_height = 300.0;
    sp.scroll.bar_width = 8.0;
    sp.scroll.floating = true;

    let v = &mut s.visuals;
    let r = CornerRadius::same(RADIUS);
    v.panel_fill = p.bg;
    v.window_fill = p.surface;
    v.window_stroke = Stroke::new(1.0, p.border_strong);
    v.window_corner_radius = CornerRadius::same(14);
    v.menu_corner_radius = CornerRadius::same(10);
    v.window_shadow = Shadow { offset: [0, 12], blur: 40, spread: 0, color: Color32::from_black_alpha(110) };
    v.popup_shadow = Shadow { offset: [0, 8], blur: 24, spread: 0, color: Color32::from_black_alpha(70) };
    v.faint_bg_color = p.raised;
    v.extreme_bg_color = p.bg;
    v.text_edit_bg_color = Some(p.bg);
    v.code_bg_color = p.raised;
    v.hyperlink_color = p.accent;
    v.warn_fg_color = p.warn;
    v.error_fg_color = p.danger;
    v.override_text_color = None;
    v.weak_text_color = Some(p.text_dim);
    v.striped = false;
    v.selection.bg_fill = p.accent_soft;
    v.selection.stroke = Stroke::new(1.0, p.accent);
    v.text_cursor.stroke = Stroke::new(2.0, p.accent);

    let w = &mut v.widgets;
    w.noninteractive.bg_fill = p.surface;
    w.noninteractive.weak_bg_fill = p.surface;
    w.noninteractive.bg_stroke = Stroke::new(1.0, p.border);
    w.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
    w.noninteractive.corner_radius = r;

    w.inactive.bg_fill = p.raised;
    w.inactive.weak_bg_fill = p.raised;
    w.inactive.bg_stroke = Stroke::new(1.0, p.border);
    w.inactive.fg_stroke = Stroke::new(1.0, p.text);
    w.inactive.corner_radius = r;

    w.hovered.bg_fill = p.raised;
    w.hovered.weak_bg_fill = p.raised;
    w.hovered.bg_stroke = Stroke::new(1.0, p.border_strong);
    w.hovered.fg_stroke = Stroke::new(1.5, p.text);
    w.hovered.corner_radius = r;
    w.hovered.expansion = 0.0;

    w.active.bg_fill = p.accent_soft;
    w.active.weak_bg_fill = p.accent_soft;
    w.active.bg_stroke = Stroke::new(1.0, p.accent);
    w.active.fg_stroke = Stroke::new(1.5, p.text);
    w.active.corner_radius = r;
    w.active.expansion = 0.0;

    w.open.bg_fill = p.raised;
    w.open.weak_bg_fill = p.raised;
    w.open.bg_stroke = Stroke::new(1.0, p.accent);
    w.open.fg_stroke = Stroke::new(1.0, p.text);
    w.open.corner_radius = r;

    s.interaction.selectable_labels = false;
    s
}

// ----------------------------------------------------------------------------- widgets

/// Square, frameless icon button; shows a soft fill when hovered.
pub fn icon_button(ui: &mut Ui, icon: Icon, tip: &str, enabled: bool) -> Response {
    let p = Palette::of(ui.ctx());
    let size = Vec2::splat(32.0);
    let (rect, resp) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    if ui.is_rect_visible(rect) {
        let hovered = enabled && resp.hovered();
        if hovered {
            let fill = if resp.is_pointer_button_down_on() { p.accent_soft } else { p.raised };
            ui.painter().rect_filled(rect, RADIUS, fill);
        }
        let color = if !enabled {
            p.text_faint.gamma_multiply(0.7)
        } else if hovered {
            p.text
        } else {
            p.text_dim
        };
        icons::paint(ui.painter(), Rect::from_center_size(rect.center(), Vec2::splat(18.0)), icon, color);
    }
    let resp = resp.on_hover_text(tip);
    if enabled { resp } else { resp.on_disabled_hover_text(tip) }
}

/// Caption button for the custom title bar (minimise / maximise / close), filling
/// the bar's full height so it sits flush with the window edge.
pub fn window_control(ui: &mut Ui, icon: Icon, close: bool) -> Response {
    let p = Palette::of(ui.ctx());
    let (rect, resp) = ui.allocate_exact_size(vec2(46.0, ui.available_height()), Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let fg = if close && hovered {
            ui.painter().rect_filled(rect, 0, Color32::from_rgb(0xE8, 0x11, 0x23));
            Color32::WHITE
        } else {
            if hovered {
                ui.painter().rect_filled(rect, 0, p.raised);
            }
            if hovered { p.text } else { p.text_dim }
        };
        let icon_rect = Rect::from_center_size(rect.center(), Vec2::splat(14.0));
        icons::paint(ui.painter(), icon_rect, icon, fg);
    }
    resp
}

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    /// filled accent button for the main action
    Primary,
    /// outlined neutral button
    Secondary,
    /// text-only button that gains a fill on hover
    Ghost,
    /// destructive action, subtle (toolbars)
    Danger,
    /// destructive action, filled (confirmation dialogs)
    DangerSolid,
}

/// Button with an optional painted icon in front of the label.
pub fn button(ui: &mut Ui, kind: Kind, icon: Option<Icon>, text: &str, enabled: bool) -> Response {
    let p = Palette::of(ui.ctx());
    let font = if matches!(kind, Kind::Primary | Kind::DangerSolid) { semibold(13.5) } else { FontId::proportional(13.5) };
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, Color32::PLACEHOLDER);
    let icon_w = if icon.is_some() { 16.0 + 8.0 } else { 0.0 };
    let pad = vec2(if text.is_empty() { 8.0 } else { 14.0 }, 0.0);
    let size = vec2(pad.x * 2.0 + icon_w + galley.size().x - if text.is_empty() { 8.0 } else { 0.0 }, 32.0);
    let (rect, resp) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    if ui.is_rect_visible(rect) {
        let hovered = enabled && resp.hovered();
        let down = enabled && resp.is_pointer_button_down_on();
        let (fill, stroke, fg) = match kind {
            Kind::Primary => {
                let base = if hovered { lighten(p.accent, 0.12) } else { p.accent };
                (base, Stroke::NONE, p.on_accent)
            }
            Kind::Secondary => (
                if hovered { p.raised } else { p.surface },
                Stroke::new(1.0, if hovered { p.border_strong } else { p.border }),
                p.text,
            ),
            Kind::Ghost => (if hovered { p.raised } else { Color32::TRANSPARENT }, Stroke::NONE, if hovered { p.text } else { p.text_dim }),
            Kind::Danger => (if hovered { p.danger_soft } else { Color32::TRANSPARENT }, Stroke::NONE, p.danger),
            Kind::DangerSolid => (if hovered { lighten(p.danger, 0.1) } else { p.danger }, Stroke::NONE, Color32::WHITE),
        };
        let (fill, stroke, fg) = if enabled {
            (fill, stroke, fg)
        } else {
            (fill.gamma_multiply(0.45), Stroke::new(stroke.width, stroke.color.gamma_multiply(0.5)), fg.gamma_multiply(0.4))
        };
        let rect = if down { rect.shrink(0.5) } else { rect };
        let painter = ui.painter();
        if kind == Kind::Primary && enabled {
            // soft glow under the primary action
            painter.add(Shadow { offset: [0, 4], blur: 16, spread: 0, color: p.accent.gamma_multiply(0.35) }.as_shape(rect, RADIUS));
        }
        painter.rect(rect, RADIUS, fill, stroke, egui::StrokeKind::Inside);
        let mut x = rect.left() + pad.x;
        if let Some(icon) = icon {
            icons::paint(painter, Rect::from_center_size(pos2(x + 8.0, rect.center().y), Vec2::splat(16.0)), icon, fg);
            x += icon_w;
        }
        painter.galley_with_override_text_color(pos2(x, rect.center().y - galley.size().y / 2.0), galley, fg);
    }
    resp
}

/// Height shared by every pill in the header so they line up.
pub const PILL_H: f32 = 36.0;

/// Fixed-size pill (search box, address bar). Contents are laid out left to
/// right and centred vertically, independent of the parent's layout direction.
pub fn pill<R>(ui: &mut Ui, focused: bool, width: f32, add: impl FnOnce(&mut Ui) -> R) -> R {
    let p = Palette::of(ui.ctx());
    let (rect, _) = ui.allocate_exact_size(vec2(width, PILL_H), Sense::hover());
    let stroke = Stroke::new(1.0, if focused { p.accent } else { p.border });
    ui.painter().rect(rect, RADIUS, p.surface, stroke, egui::StrokeKind::Inside);
    let inner = rect.shrink2(vec2(10.0, 0.0));
    let builder = egui::UiBuilder::new().max_rect(inner).layout(egui::Layout::left_to_right(egui::Align::Center));
    ui.scope_builder(builder, |ui| {
        ui.set_clip_rect(inner.intersect(ui.clip_rect()));
        add(ui)
    })
    .inner
}

/// Tiny uppercase section caption.
pub fn caption(ui: &mut Ui, text: &str) {
    let p = Palette::of(ui.ctx());
    ui.label(egui::RichText::new(text.to_uppercase()).font(semibold(10.5)).color(p.text_faint).extra_letter_spacing(1.2));
}

/// Rounded status chip: a coloured dot and a short label.
pub fn chip(ui: &mut Ui, text: &str, color: Color32) -> Response {
    let p = Palette::of(ui.ctx());
    let galley = ui.painter().layout_no_wrap(text.to_owned(), FontId::proportional(12.0), p.text);
    let size = vec2(galley.size().x + 28.0, 24.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter();
    painter.rect(rect, 12, color.gamma_multiply(0.14), Stroke::new(1.0, color.gamma_multiply(0.45)), egui::StrokeKind::Inside);
    painter.circle_filled(pos2(rect.left() + 12.0, rect.center().y), 3.5, color);
    painter.galley(pos2(rect.left() + 21.0, rect.center().y - galley.size().y / 2.0), galley, p.text);
    resp
}

/// Thin progress bar with an accent gradient.
pub fn progress(ui: &mut Ui, frac: f32, width: f32) {
    let p = Palette::of(ui.ctx());
    let (rect, _) = ui.allocate_exact_size(vec2(width, 6.0), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 3, p.raised);
    let w = (rect.width() * frac.clamp(0.0, 1.0)).max(6.0);
    let fill = Rect::from_min_size(rect.min, vec2(w, rect.height()));
    gradient_rect(painter, fill, p.accent, p.accent2);
}

/// Horizontal gradient (no rounding; small enough to look like a pill at this size).
pub fn gradient_rect(painter: &egui::Painter, rect: Rect, left: Color32, right: Color32) {
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(rect.left_top(), left);
    mesh.colored_vertex(rect.right_top(), right);
    mesh.colored_vertex(rect.right_bottom(), right);
    mesh.colored_vertex(rect.left_bottom(), left);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    painter.add(mesh);
}

/// A full-width row for menus and the sidebar: icon, label, active highlight.
pub fn nav_row(ui: &mut Ui, icon: Icon, text: &str, active: bool) -> Response {
    let p = Palette::of(ui.ctx());
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if active {
            painter.rect_filled(rect, RADIUS, p.accent_soft);
            let bar = Rect::from_min_size(pos2(rect.left(), rect.top() + 8.0), vec2(3.0, rect.height() - 16.0));
            painter.rect_filled(bar, 2, p.accent);
        } else if resp.hovered() {
            painter.rect_filled(rect, RADIUS, p.raised);
        }
        let fg = if active { p.accent } else if resp.hovered() { p.text } else { p.text_dim };
        icons::paint(painter, Rect::from_center_size(pos2(rect.left() + 20.0, rect.center().y), Vec2::splat(16.0)), icon, fg);
        let font = if active { semibold(13.5) } else { FontId::proportional(13.5) };
        let max_w = rect.width() - 44.0;
        let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, if active { p.text } else { fg });
        job.wrap = egui::text::TextWrapping::truncate_at_width(max_w);
        let galley = ui.painter().layout_job(job);
        ui.painter().galley(pos2(rect.left() + 36.0, rect.center().y - galley.size().y / 2.0), galley, p.text);
    }
    resp
}

fn lighten(c: Color32, t: f32) -> Color32 {
    let f = |v: u8| (v as f32 + (255.0 - v as f32) * t) as u8;
    Color32::from_rgb(f(c.r()), f(c.g()), f(c.b()))
}
