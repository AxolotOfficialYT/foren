use std::sync::atomic::{AtomicU32, Ordering};

use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Frame, Layout,
    Margin, Painter, Rect, Response, RichText, Sense, Stroke, StrokeKind, Ui, Vec2,
};
use foren_core::url::Url;

use crate::icons::{self, Icon};
use crate::theme::{mix, on_color, with_alpha, Mode, Palette};

static FONT_SCALE_BITS: AtomicU32 = AtomicU32::new(0x3f80_0000); // 1.0f32

pub fn set_font_scale(scale: f32) {
    FONT_SCALE_BITS.store(scale.clamp(0.5, 2.0).to_bits(), Ordering::Relaxed);
}

pub fn font_scale() -> f32 {
    f32::from_bits(FONT_SCALE_BITS.load(Ordering::Relaxed))
}

/// Scale an explicit UI text size with the "Text size" setting.
pub fn scale_size(size: f32) -> f32 {
    size * font_scale()
}

/// Proportional font scaled by the "Text size" setting.
pub fn font(size: f32) -> FontId {
    eframe::egui::FontId::proportional(size * font_scale())
}

/// Monospace font scaled by the "Text size" setting.
pub fn mono(size: f32) -> FontId {
    eframe::egui::FontId::monospace(size * font_scale())
}

pub fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

pub fn hsl_to_rgb(h: f32, s: f32, l: f32) -> Color32 {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let hp = h / 60.0;
    let x = c * (1.0 - ((hp % 2.0) - 1.0).abs());
    let (r1, g1, b1) = match hp as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    Color32::from_rgb(
        ((r1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((g1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((b1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

pub fn site_color(host: &str, p: &Palette) -> Color32 {
    let mut hash: u32 = 2166136261;
    for b in host.bytes() {
        hash ^= b as u32;
        hash = hash.wrapping_mul(16777619);
    }
    let hue = (hash % 360) as f32;
    let (s, l) = if p.mode == Mode::Dark {
        (0.50, 0.56)
    } else {
        (0.55, 0.44)
    };
    hsl_to_rgb(hue, s, l)
}

pub fn paint_favicon(painter: &Painter, rect: Rect, url: &str, title: &str, p: &Palette) {
    let parsed = Url::parse(url).ok();
    let is_internal = parsed
        .as_ref()
        .map(|u| matches!(u.scheme.as_str(), "foren" | "about"))
        .unwrap_or(true);
    let (letter, bg, fg) = if is_internal {
        ('F', p.accent, on_color(p.accent))
    } else {
        let host = parsed.as_ref().map(|u| u.host.clone()).unwrap_or_default();
        let mut found = host.chars().find(|c| c.is_alphanumeric());
        if found.is_none() {
            found = title.chars().find(|c| c.is_alphanumeric());
        }
        let letter = found.unwrap_or('?').to_ascii_uppercase();
        let bg = site_color(if host.is_empty() { title } else { &host }, p);
        (letter, bg, on_color(bg))
    };
    let radius = (rect.width().min(rect.height()) * 0.27).max(1.0) as u8;
    painter.rect_filled(rect, CornerRadius::same(radius), bg);
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        letter.to_string(),
        font(rect.height() * 0.56),
        fg,
    );
}

pub fn icon_button(ui: &mut Ui, icon: Icon, enabled: bool, tooltip: &str, p: &Palette) -> Response {
    let (rect, response) =
        ui.allocate_exact_size(Vec2::splat(32.0), if enabled { Sense::click() } else { Sense::hover() });
    if enabled {
        if response.is_pointer_button_down_on() {
            ui.painter()
                .rect_filled(rect.shrink(2.0), CornerRadius::same(8), p.surface_alt);
        } else if response.hovered() {
            ui.painter().rect_filled(
                rect.shrink(2.0),
                CornerRadius::same(8),
                mix(p.bg, p.text, 0.09),
            );
        }
    }
    let color = if enabled {
        p.text
    } else {
        mix(p.muted, p.bg, 0.45)
    };
    icons::draw(ui.painter(), icon, rect.shrink(8.0), color);
    if enabled {
        response.on_hover_text(tooltip).on_hover_cursor(CursorIcon::PointingHand)
    } else {
        response
    }
}

pub fn pill_button(
    ui: &mut Ui,
    label: &str,
    icon: Option<Icon>,
    primary: bool,
    enabled: bool,
    p: &Palette,
) -> Response {
    let font = font(13.5);
    let fg = if !enabled {
        mix(p.muted, p.bg, 0.3)
    } else if primary {
        on_color(p.accent)
    } else {
        p.text
    };
    let galley = ui.painter().layout_no_wrap(label.to_string(), font, fg);
    let icon_w = if icon.is_some() { galley.size().y + 6.0 } else { 0.0 };
    let pad_x = 14.0;
    let size = vec2(
        galley.size().x + icon_w + pad_x * 2.0,
        (galley.size().y + 12.0).max(32.0),
    );
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    let (bg, border) = if !enabled {
        (with_alpha(p.surface_alt, 110), with_alpha(p.border, 140))
    } else if primary {
        let base = p.accent;
        let bg = if response.is_pointer_button_down_on() {
            mix(base, p.bg, 0.18)
        } else if response.hovered() {
            mix(base, on_color(base), 0.14)
        } else {
            base
        };
        (bg, bg)
    } else {
        let base = p.surface_alt;
        let bg = if response.is_pointer_button_down_on() {
            mix(base, p.accent, 0.25)
        } else if response.hovered() {
            mix(base, p.text, 0.10)
        } else {
            base
        };
        let border = if response.hovered() {
            mix(p.border, p.accent, 0.5)
        } else {
            p.border
        };
        (bg, border)
    };
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same((size.y * 0.5) as u8),
        bg,
        Stroke::new(1.0, border),
        StrokeKind::Inside,
    );
    let mut x = rect.left() + pad_x;
    if let Some(ic) = icon {
        let side = galley.size().y;
        let ir = Rect::from_min_size(pos2(x, rect.center().y - side * 0.5), Vec2::splat(side));
        icons::draw(painter, ic, ir.shrink(2.0), fg);
        x += icon_w;
    }
    painter.galley(
        pos2(x, rect.center().y - galley.size().y * 0.5),
        galley,
        fg,
    );
    if enabled {
        response.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        response
    }
}

pub fn card_frame(p: &Palette) -> Frame {
    Frame::new()
        .fill(p.surface)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::same(18))
}

pub fn toggle(ui: &mut Ui, value: &mut bool, p: &Palette) -> Response {
    let (rect, mut response) = ui.allocate_exact_size(vec2(42.0, 24.0), Sense::click());
    if response.clicked() {
        *value = !*value;
        response.mark_changed();
    }
    let t = ui.ctx().animate_bool_with_time(response.id, *value, 0.12);
    let track = mix(p.surface_alt, p.accent, t);
    let track = if response.hovered() {
        mix(track, p.text, 0.06)
    } else {
        track
    };
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(12),
        track,
        Stroke::new(1.0, mix(p.border, p.accent, t)),
        StrokeKind::Inside,
    );
    let knob_x = egui::lerp((rect.left() + 13.0)..=(rect.right() - 13.0), t);
    let knob_color = if t > 0.5 {
        on_color(p.accent)
    } else {
        mix(p.muted, p.text, 0.5)
    };
    painter.circle_filled(pos2(knob_x, rect.center().y), 8.5, knob_color);
    if response.hovered() {
        response = response.on_hover_cursor(CursorIcon::PointingHand);
    }
    response
}

pub fn radio_item(
    ui: &mut Ui,
    title: &str,
    blurb: &str,
    selected: bool,
    p: &Palette,
) -> Response {
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(vec2(width, 48.0), Sense::click());
    let painter = ui.painter();
    let (bg, border) = if selected {
        (with_alpha(p.accent, 26), with_alpha(p.accent, 150))
    } else if response.hovered() {
        (p.surface_alt, p.border)
    } else {
        (Color32::TRANSPARENT, Color32::TRANSPARENT)
    };
    if bg != Color32::TRANSPARENT {
        painter.rect(
            rect.shrink(1.0),
            CornerRadius::same(10),
            bg,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
    }
    let cx = rect.left() + 18.0;
    let cy = rect.center().y;
    painter.circle_stroke(pos2(cx, cy), 7.5, Stroke::new(1.6, if selected { p.accent } else { p.muted }));
    if selected {
        painter.circle_filled(pos2(cx, cy), 4.0, p.accent);
    }
    let tx = rect.left() + 38.0;
    painter.text(
        pos2(tx, cy - 8.0),
        Align2::LEFT_CENTER,
        title,
        font(14.0),
        p.text,
    );
    if !blurb.is_empty() {
        painter.text(
            pos2(tx, cy + 9.0),
            Align2::LEFT_CENTER,
            blurb,
            font(11.5),
            p.muted,
        );
    }
    if response.hovered() {
        response.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        response
    }
}

pub fn text_field(ui: &mut Ui, value: &mut String, hint: &str, width: f32, p: &Palette) -> Response {
    let frame = Frame::new()
        .fill(p.surface_alt)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(9))
        .inner_margin(Margin::symmetric(10, 6));
    let response = ui.add(
        egui::TextEdit::singleline(value)
            .desired_width(width)
            .hint_text(RichText::new(hint).color(p.muted))
            .text_color(p.text)
            .font(font(14.0))
            .frame(frame),
    );
    if response.has_focus() {
        ui.painter().rect_stroke(
            response.rect.expand(1.0),
            CornerRadius::same(10),
            Stroke::new(1.5, with_alpha(p.accent, 180)),
            StrokeKind::Outside,
        );
    }
    response
}

pub fn section_heading(ui: &mut Ui, title: &str, blurb: &str, p: &Palette) {
    ui.label(RichText::new(title).size(scale_size(24.0)).color(p.text));
    if !blurb.is_empty() {
        ui.add_space(2.0);
        ui.label(RichText::new(blurb).size(scale_size(13.0)).color(p.muted));
    }
    ui.add_space(16.0);
}

pub fn group_title(ui: &mut Ui, title: &str, p: &Palette) {
    ui.label(RichText::new(title).size(scale_size(14.0)).color(p.text));
}

pub fn setting_row(
    ui: &mut Ui,
    title: &str,
    blurb: &str,
    p: &Palette,
    add_control: impl FnOnce(&mut Ui),
) {
    let full_w = ui.available_width();
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.set_width((full_w - 230.0).max(140.0));
            ui.add_space(2.0);
            ui.label(RichText::new(title).size(scale_size(14.0)).color(p.text));
            if !blurb.is_empty() {
                ui.add_space(1.0);
                ui.label(RichText::new(blurb).size(scale_size(12.0)).color(p.muted));
            }
            ui.add_space(2.0);
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            add_control(ui);
        });
    });
    ui.add_space(10.0);
}

pub fn chevron_divider(ui: &mut Ui, p: &Palette) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(width, 1.0), Sense::hover());
    ui.painter().line_segment(
        [rect.left_center(), rect.right_center()],
        Stroke::new(1.0, p.border),
    );
}

pub fn empty_state(ui: &mut Ui, icon: Icon, title: &str, blurb: &str, p: &Palette) {
    ui.add_space((ui.available_height() * 0.22).clamp(30.0, 140.0));
    ui.vertical_centered(|ui| {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(72.0), Sense::hover());
        ui.painter().circle_filled(
            rect.center(),
            36.0,
            with_alpha(p.surface_alt, 255),
        );
        icons::draw(ui.painter(), icon, rect.shrink(20.0), p.muted);
        ui.add_space(14.0);
        ui.label(RichText::new(title).size(scale_size(18.0)).color(p.text));
        ui.add_space(4.0);
        ui.add(
            egui::Label::new(RichText::new(blurb).size(scale_size(13.0)).color(p.muted)).wrap(),
        );
    });
}
