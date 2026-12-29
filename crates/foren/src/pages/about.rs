use eframe::egui::{
    pos2, vec2, Align, Align2, Layout, RichText, ScrollArea, Sense, Stroke, Ui, Vec2,
};

use crate::icons::{self, Icon};
use crate::theme::{on_color, Palette};
use crate::widgets;

pub static ROADMAP: &[(&str, bool)] = &[
    ("Tabs, address bar and menus", true),
    ("Themes, settings and persistence", true),
    ("URL parser and address-bar heuristics", true),
    ("HTML tokenizer and DOM tree", true),
    ("HTTP/1.1 + HTTPS (TLS)", true),
    ("CSS cascade, variables and gradients", true),
    ("Block, inline, flexbox, grid and table layout", true),
    ("Painter, scrolling, links and zoom", true),
    ("Raster + SVG images, web fonts", true),
    ("QuickJS runtime and DOM events", true),
    ("History search and bookmark editing", true),
    ("Canvas 2D, SVG and WebAssembly", true),
    (
        "Form editing, keyboard navigation and multiple selection",
        true,
    ),
    ("File uploads and full media query support", false),
    ("Per-tab process isolation and sandboxing", false),
];

/// Line shown under the big Foren wordmark on the About page.
pub fn version_line() -> String {
    format!("Version {} · Engine preview", crate::FOREN_VERSION)
}

pub fn platform_line() -> String {
    format!("{} · {} · built in Rust", std::env::consts::OS, std::env::consts::ARCH)
}

pub fn show(ui: &mut Ui, p: &Palette) {
    ScrollArea::vertical()
        .id_salt("about_scroll")
        .auto_shrink([false; 2])
        .show(ui, |ui| {
            ui.add_space(40.0);
            ui.vertical_centered(|ui| {
                ui.set_max_width(640.0);
                let (logo_rect, _) = ui.allocate_exact_size(Vec2::splat(76.0), Sense::hover());
                icons::paint_logo(ui.painter(), logo_rect, p.accent, on_color(p.accent));
                ui.add_space(14.0);
                ui.label(RichText::new("Foren").size(widgets::scale_size(30.0)).color(p.text));
                ui.add_space(2.0);
                ui.label(
                    RichText::new(version_line())
                        .size(widgets::scale_size(12.5))
                        .color(p.muted),
                );
                ui.add_space(3.0);
                ui.label(
                    RichText::new(platform_line())
                        .size(widgets::scale_size(11.0))
                        .color(p.muted),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new("A browser built in Rust with its own rendering engine.")
                        .size(widgets::scale_size(14.0))
                        .color(p.muted),
                );
                ui.add_space(22.0);
                about_card(ui, p);
                ui.add_space(24.0);
            });
        });
}

pub fn about_card(ui: &mut Ui, p: &Palette) {
    widgets::card_frame(p).show(ui, |ui| {
        ui.set_width((ui.available_width() - 36.0).max(160.0));
        ui.horizontal(|ui| {
            ui.label(RichText::new("Roadmap").size(widgets::scale_size(14.0)).color(p.text));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new("Engine progress")
                        .size(widgets::scale_size(11.5))
                        .color(p.muted),
                );
            });
        });
        ui.add_space(8.0);
        for (label, done) in ROADMAP {
            let (rect, _) =
                ui.allocate_exact_size(vec2(ui.available_width(), 27.0), Sense::hover());
            let cy = rect.center().y;
            if *done {
                icons::draw(
                    ui.painter(),
                    Icon::Check,
                    eframe::egui::Rect::from_center_size(
                        pos2(rect.left() + 12.0, cy),
                        Vec2::splat(14.0),
                    ),
                    p.success,
                );
            } else {
                ui.painter().circle_stroke(
                    pos2(rect.left() + 12.0, cy),
                    4.5,
                    Stroke::new(1.4, p.muted),
                );
            }
            ui.painter().text(
                pos2(rect.left() + 30.0, cy),
                Align2::LEFT_CENTER,
                *label,
                widgets::font(13.0),
                if *done { p.text } else { p.muted },
            );
            if !*done {
                ui.painter().text(
                    pos2(rect.right() - 4.0, cy),
                    Align2::RIGHT_CENTER,
                    "next",
                    widgets::font(10.5),
                    p.muted,
                );
            }
        }
        ui.add_space(8.0);
        widgets::chevron_divider(ui, p);
        ui.add_space(10.0);
        ui.label(
            RichText::new(
                "Foren uses its own URL parser, HTTP client, HTML parser, CSS engine and layout engine. QuickJS runs page scripts. egui draws the page and the browser controls.",
            )
            .size(widgets::scale_size(12.0))
            .color(p.muted),
        );
    });
}

#[cfg(test)]
mod tests {
    use super::{platform_line, version_line, ROADMAP};

    #[test]
    fn version_line_uses_display_version() {
        let line = version_line();
        assert!(line.contains(crate::FOREN_VERSION));
        assert!(line.contains("Engine preview"));
    }

    #[test]
    fn platform_line_mentions_os_and_arch() {
        let line = platform_line();
        assert!(line.contains(std::env::consts::OS));
        assert!(line.contains(std::env::consts::ARCH));
        assert!(line.contains("Rust"));
    }

    #[test]
    fn roadmap_has_no_empty_labels_and_has_finished_items() {
        assert!(ROADMAP.iter().all(|(label, _)| !label.is_empty()));
        assert!(ROADMAP.iter().any(|(_, done)| *done));
        assert!(ROADMAP.iter().any(|(_, done)| !*done));
    }
}
