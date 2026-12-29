use eframe::egui::{
    pos2, vec2, Align, Align2, CornerRadius, Layout, Rect, RichText, ScrollArea, Sense,
    Ui, Vec2,
};

use crate::app::Action;
use crate::config::{format_time_ago, now_unix, HistoryEntry, Settings};
use crate::icons::{self, Icon};
use crate::theme::{mix, Palette};
use crate::widgets;

/// Case-insensitive history filter matching either title or URL, preserving
/// the newest-first order of the stored list.
pub fn filter_history<'a>(history: &'a [HistoryEntry], query: &str) -> Vec<&'a HistoryEntry> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return history.iter().collect();
    }
    history
        .iter()
        .filter(|entry| {
            entry.title.to_lowercase().contains(&needle)
                || entry.url.to_lowercase().contains(&needle)
        })
        .collect()
}

pub fn show(
    ui: &mut Ui,
    p: &Palette,
    settings: &mut Settings,
    filter: &mut String,
    actions: &mut Vec<Action>,
) {
    ui.add_space(22.0);
    ui.horizontal(|ui| {
        ui.add_space(28.0);
        ui.vertical(|ui| {
            ui.set_width((ui.available_width() - 28.0).max(120.0));
            let matches = filter_history(&settings.history, filter);
            ui.horizontal(|ui| {
                ui.label(RichText::new("History").size(widgets::scale_size(24.0)).color(p.text));
                ui.add_space(4.0);
                let count_label = if filter.trim().is_empty() {
                    format!("{} entries", settings.history.len())
                } else {
                    format!("{} of {} entries", matches.len(), settings.history.len())
                };
                ui.label(
                    RichText::new(count_label)
                        .size(widgets::scale_size(12.5))
                        .color(p.muted),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if !settings.history.is_empty()
                        && widgets::pill_button(ui, "Clear history", None, false, true, p).clicked()
                    {
                        actions.push(Action::ClearHistory);
                    }
                });
            });
            ui.add_space(2.0);
            ui.label(
                RichText::new("Stored on this device only, in ~/.config/foren/settings.json.")
                    .size(widgets::scale_size(12.0))
                    .color(p.muted),
            );
            ui.add_space(12.0);

            if !settings.history.is_empty() || !filter.is_empty() {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let field = widgets::text_field(ui, filter, "Filter history", 300.0, p);
                    if field.changed() {
                        ui.ctx().request_repaint();
                    }
                    if !filter.is_empty()
                        && widgets::pill_button(ui, "Clear filter", None, false, true, p).clicked()
                    {
                        filter.clear();
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if field.has_focus() && ui.input(|i| i.key_pressed(eframe::egui::Key::Escape))
                        {
                            filter.clear();
                        }
                    });
                });
                ui.add_space(10.0);
            }

            if settings.history.is_empty() {
                widgets::empty_state(
                    ui,
                    Icon::Clock,
                    "No history yet",
                    "Pages you visit will show up here. History stays on this device.",
                    p,
                );
            } else if matches.is_empty() {
                widgets::empty_state(
                    ui,
                    Icon::Search,
                    "No matching history",
                    &format!("Nothing in your history matches \"{}\".", filter.trim()),
                    p,
                );
                ui.vertical_centered(|ui| {
                    if widgets::pill_button(ui, "Clear filter", None, false, true, p).clicked() {
                        filter.clear();
                    }
                });
            } else {
                let now = now_unix();
                ScrollArea::vertical()
                    .id_salt("history_scroll")
                    .auto_shrink([false; 2])
                    .show(ui, |ui| {
                        for entry in matches {
                            history_row(ui, entry, now, p, actions);
                        }
                    });
            }
        });
    });
}

fn history_row(
    ui: &mut Ui,
    entry: &HistoryEntry,
    now: u64,
    p: &Palette,
    actions: &mut Vec<Action>,
) {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 54.0), Sense::click());
    let painter = ui.painter();
    if response.hovered() || response.is_pointer_button_down_on() {
        painter.rect_filled(rect, CornerRadius::same(10), p.surface);
    }
    let fav = Rect::from_center_size(pos2(rect.left() + 24.0, rect.center().y), Vec2::splat(28.0));
    widgets::paint_favicon(painter, fav, &entry.url, &entry.title, p);

    let remove_rect = Rect::from_center_size(
        pos2(rect.right() - 20.0, rect.center().y),
        Vec2::splat(28.0),
    );
    let remove_resp = ui.interact(
        remove_rect,
        response.id.with("remove-history"),
        Sense::click(),
    );
    if remove_resp.hovered() {
        ui.painter().rect_filled(
            remove_rect,
            CornerRadius::same(7),
            mix(p.surface, p.danger, 0.22),
        );
    }
    icons::draw(
        ui.painter(),
        Icon::Close,
        remove_rect.shrink(8.0),
        if remove_resp.hovered() { p.danger } else { p.muted },
    );

    let time_w = 86.0;
    let text_rect = Rect::from_min_max(
        pos2(rect.left() + 52.0, rect.top()),
        pos2(rect.right() - time_w - 48.0, rect.bottom()),
    );
    let clipped = painter.with_clip_rect(text_rect);
    let title = if entry.title.is_empty() {
        entry.url.as_str()
    } else {
        entry.title.as_str()
    };
    clipped.text(
        pos2(text_rect.left(), rect.center().y - 9.0),
        Align2::LEFT_CENTER,
        widgets::truncate(title, 64),
        widgets::font(14.0),
        p.text,
    );
    clipped.text(
        pos2(text_rect.left(), rect.center().y + 9.0),
        Align2::LEFT_CENTER,
        widgets::truncate(&entry.url, 90),
        widgets::font(11.5),
        p.muted,
    );
    painter.text(
        pos2(rect.right() - 44.0, rect.center().y),
        Align2::RIGHT_CENTER,
        format_time_ago(entry.visited_at, now),
        widgets::font(11.5),
        p.muted,
    );

    if remove_resp.clicked() {
        actions.push(Action::RemoveHistory {
            url: entry.url.clone(),
            visited_at: entry.visited_at,
        });
        return;
    }
    if response.clicked() {
        let open_new = ui.input(|i| i.modifiers.ctrl || i.modifiers.command);
        if open_new {
            actions.push(Action::OpenInNewTab {
                url: entry.url.clone(),
                focus: false,
            });
        } else {
            actions.push(Action::Navigate(entry.url.clone()));
        }
    } else if response.middle_clicked() {
        actions.push(Action::OpenInNewTab {
            url: entry.url.clone(),
            focus: false,
        });
    }
    if response.hovered() {
        let _ = response.on_hover_text(&entry.url);
    }
}

#[cfg(test)]
mod tests {
    use super::filter_history;
    use crate::config::HistoryEntry;

    fn entry(title: &str, url: &str, visited_at: u64) -> HistoryEntry {
        HistoryEntry {
            title: title.to_string(),
            url: url.to_string(),
            visited_at,
        }
    }

    fn sample() -> Vec<HistoryEntry> {
        vec![
            entry("Rust Programming Language", "https://www.rust-lang.org/", 30),
            entry("MDN Web Docs", "https://developer.mozilla.org/en-US/", 20),
            entry("Rust Book", "https://doc.rust-lang.org/book/", 10),
        ]
    }

    #[test]
    fn empty_or_blank_query_returns_everything_in_order() {
        let history = sample();
        let all = filter_history(&history, "");
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].visited_at, 30);
        assert_eq!(filter_history(&history, "   ").len(), 3);
    }

    #[test]
    fn filter_matches_title_case_insensitively() {
        let history = sample();
        let hits = filter_history(&history, "RUST");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].visited_at, 30);
        assert_eq!(hits[1].visited_at, 10);
    }

    #[test]
    fn filter_matches_url_and_trims_query() {
        let history = sample();
        let hits = filter_history(&history, "  mozilla.org/en-US ");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "MDN Web Docs");
    }

    #[test]
    fn filter_returns_empty_when_nothing_matches() {
        let history = sample();
        assert!(filter_history(&history, "zzz-no-such-page").is_empty());
        assert!(filter_history(&[], "rust").is_empty());
    }
}
