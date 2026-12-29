use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, CornerRadius, Frame, Layout, Margin, RichText,
    ScrollArea, Sense, Stroke, StrokeKind, Ui, Vec2,
};
use foren_core::url::Url;

use crate::app::Action;
use crate::config::Bookmark;
use crate::icons::{self, Icon};
use crate::theme::{mix, on_color, with_alpha, Palette};
use crate::widgets;

pub fn show(
    ui: &mut Ui,
    p: &Palette,
    query: &mut String,
    bookmarks: &[Bookmark],
    focus_search: bool,
    actions: &mut Vec<Action>,
) {
    // Soft accent glow behind the start page.
    let rect = ui.max_rect();
    let radius = rect.width().min(rect.height());
    if p.bg != Color32::BLACK {
        let painter = ui.painter();
        let center = pos2(rect.center().x, rect.top() + rect.height() * 0.16);
        painter.circle_filled(center, radius * 0.46, with_alpha(p.accent, 12));
        painter.circle_filled(
            center + vec2(radius * 0.24, radius * 0.05),
            radius * 0.22,
            with_alpha(p.accent, 9),
        );
        painter.circle_filled(
            center - vec2(radius * 0.28, -radius * 0.02),
            radius * 0.17,
            with_alpha(p.accent, 8),
        );
    }

    ScrollArea::vertical()
        .id_salt("newtab_scroll")
        .auto_shrink([false; 2])
        .show(ui, |ui| {
            ui.add_space((ui.available_height() * 0.10).clamp(16.0, 96.0));
            ui.vertical_centered(|ui| {
                ui.set_max_width(660.0);

                let (logo_rect, _) = ui.allocate_exact_size(Vec2::splat(64.0), Sense::hover());
                icons::paint_logo(ui.painter(), logo_rect, p.accent, on_color(p.accent));
                ui.add_space(12.0);
                ui.label(RichText::new("Foren").size(widgets::scale_size(34.0)).color(p.text));
                ui.add_space(2.0);
                ui.label(
                    RichText::new("A browser built from scratch in Rust")
                        .size(widgets::scale_size(14.0))
                        .color(p.muted),
                );
                ui.add_space(26.0);

                let inner_w = 624.0_f32.min(ui.available_width());
                let search_id = egui::Id::unique("foren-newtab-search");
                let frame = Frame::new()
                    .fill(p.surface)
                    .stroke(Stroke::new(1.0, p.border))
                    .corner_radius(CornerRadius::same(26))
                    .inner_margin(Margin::symmetric(18, 11));
                let out = frame.show(ui, |ui| {
                    ui.allocate_ui_with_layout(
                        vec2(inner_w, 28.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 10.0;
                            let (ir, _) =
                                ui.allocate_exact_size(Vec2::splat(20.0), Sense::hover());
                            icons::draw(ui.painter(), Icon::Search, ir, p.muted);
                            let edit_w = (inner_w - 30.0).max(80.0);
                            let resp = ui.add(
                                egui::TextEdit::singleline(query)
                                    .id(search_id)
                                    .frame(
                                        Frame::new()
                                            .fill(Color32::TRANSPARENT)
                                            .inner_margin(Margin::same(0)),
                                    )
                                    .desired_width(edit_w)
                                    .font(widgets::font(16.0))
                                    .text_color(p.text)
                                    .hint_text(
                                        RichText::new("Search the web or enter an address")
                                            .color(p.muted),
                                    ),
                            );
                            if focus_search {
                                resp.request_focus();
                            }
                            if resp.has_focus()
                                && ui.input(|i| i.key_pressed(egui::Key::Escape))
                                && !query.is_empty()
                            {
                                query.clear();
                            }
                            if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                let q = query.trim().to_string();
                                if !q.is_empty() {
                                    actions.push(Action::Navigate(q));
                                }
                            }
                            resp
                        },
                    )
                    .inner
                });
                if out.inner.has_focus() {
                    ui.painter().rect_stroke(
                        out.response.rect.expand(2.0),
                        CornerRadius::same(28),
                        Stroke::new(2.0, with_alpha(p.accent, 70)),
                        StrokeKind::Outside,
                    );
                }

                if !bookmarks.is_empty() {
                    ui.add_space(26.0);
                    let items: Vec<&Bookmark> = bookmarks.iter().take(8).collect();
                    let cols: usize = 4;
                    let gap = 10.0;
                    let avail = ui.available_width();
                    let tile_w = ((avail - gap * (cols as f32 - 1.0)) / cols as f32).max(110.0);
                    for chunk in items.chunks(cols) {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            for bm in chunk {
                                shortcut_tile(ui, bm, tile_w, p, actions);
                            }
                        });
                        ui.add_space(gap);
                    }
                }

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        if !bookmarks.is_empty()
                            && widgets::pill_button(ui, "All bookmarks", Some(Icon::Bookmark), false, true, p)
                                .clicked()
                        {
                            actions.push(Action::OpenInternal("bookmarks"));
                        }
                        if widgets::pill_button(ui, "History", Some(Icon::Clock), false, true, p)
                            .clicked()
                        {
                            actions.push(Action::OpenInternal("history"));
                        }
                        if widgets::pill_button(ui, "Settings", Some(Icon::Gear), false, true, p)
                            .clicked()
                        {
                            actions.push(Action::OpenInternal("settings"));
                        }
                    });
                });

                ui.add_space(14.0);
                ui.label(
                    RichText::new(
                        "Engine preview · real pages with CSS, flexbox, web fonts, SVG and JavaScript",
                    )
                    .size(widgets::scale_size(11.5))
                    .color(mix(p.muted, p.bg, 0.25)),
                );
                ui.add_space(20.0);
            });
        });
}

/// Display host for a bookmark shortcut tile. Internal pages get friendly
/// names ("Start page", "Settings", ...); web URLs show their host.
pub fn shortcut_host(url: &str) -> String {
    let Ok(parsed) = Url::parse(url) else {
        return url.to_string();
    };
    if matches!(parsed.scheme.as_str(), "foren" | "about") {
        let key = if parsed.has_authority {
            parsed.host.as_str()
        } else {
            parsed.path.as_str()
        };
        return match key {
            "" | "/" | "newtab" | "home" | "start" | "blank" => "Start page".to_string(),
            other => {
                let mut chars = other.trim_start_matches('/').chars();
                match chars.next() {
                    Some(first) => {
                        first.to_uppercase().collect::<String>() + chars.as_str()
                    }
                    None => url.to_string(),
                }
            }
        };
    }
    if parsed.has_authority && !parsed.host.is_empty() {
        parsed.host
    } else {
        parsed.to_string()
    }
}

fn shortcut_tile(
    ui: &mut Ui,
    bm: &Bookmark,
    w: f32,
    p: &Palette,
    actions: &mut Vec<Action>,
) {
    let (rect, response) = ui.allocate_exact_size(vec2(w, 60.0), Sense::click());
    let (bg, border) = if response.is_pointer_button_down_on() {
        (mix(p.surface, p.accent, 0.14), p.accent)
    } else if response.hovered() {
        (mix(p.surface, p.text, 0.06), mix(p.border, p.accent, 0.5))
    } else {
        (p.surface, p.border)
    };
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(12),
        bg,
        Stroke::new(1.0, border),
        StrokeKind::Inside,
    );
    let fav = eframe::egui::Rect::from_min_size(rect.min + vec2(12.0, 16.0), Vec2::splat(28.0));
    widgets::paint_favicon(painter, fav, &bm.url, &bm.title, p);
    let text_rect = eframe::egui::Rect::from_min_max(
        pos2(fav.right() + 10.0, rect.top()),
        pos2(rect.right() - 8.0, rect.bottom()),
    );
    let clipped = painter.with_clip_rect(text_rect);
    clipped.text(
        pos2(fav.right() + 10.0, rect.center().y - 8.0),
        Align2::LEFT_CENTER,
        widgets::truncate(&bm.title, 15),
        widgets::font(13.5),
        p.text,
    );
    let host = shortcut_host(&bm.url);
    clipped.text(
        pos2(fav.right() + 10.0, rect.center().y + 9.0),
        Align2::LEFT_CENTER,
        widgets::truncate(&host, 17),
        widgets::font(11.0),
        p.muted,
    );
    if response.clicked() {
        actions.push(Action::Navigate(bm.url.clone()));
    }
    if response.hovered() {
        let _ = response.on_hover_text(&bm.url);
    }
}

#[cfg(test)]
mod tests {
    use super::shortcut_host;

    #[test]
    fn shortcut_host_shows_web_host() {
        assert_eq!(shortcut_host("https://www.rust-lang.org/learn"), "www.rust-lang.org");
        assert_eq!(shortcut_host("http://localhost:8080/x"), "localhost");
    }

    #[test]
    fn shortcut_host_names_internal_pages() {
        assert_eq!(shortcut_host("foren://newtab"), "Start page");
        assert_eq!(shortcut_host("foren://home"), "Start page");
        assert_eq!(shortcut_host("about:blank"), "Start page");
        assert_eq!(shortcut_host("foren://settings"), "Settings");
        assert_eq!(shortcut_host("about:history"), "History");
    }

    #[test]
    fn shortcut_host_falls_back_to_raw_text() {
        assert_eq!(shortcut_host("not a url"), "not a url");
        assert_eq!(shortcut_host(""), "");
    }
}
