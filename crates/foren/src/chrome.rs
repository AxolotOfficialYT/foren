use std::collections::HashSet;
use std::time::Duration;

use eframe::egui::{
    self, pos2, vec2, Align2, Color32, CornerRadius, CursorIcon, Frame, Margin, Rect,
    RichText, Sense, Stroke, StrokeKind, Ui, Vec2,
};

use crate::app::Action;
use crate::config::{Bookmark, HistoryEntry, SearchEngine};
use crate::icons::{self, Icon};
use crate::images::ImageCache;
use crate::tabs::Tab;
use crate::theme::{mix, on_color, with_alpha, Palette};
use crate::widgets;

/// What kind of completion a suggestion row represents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SuggestionKind {
    Search,
    Bookmark,
    History,
}

impl SuggestionKind {
    pub fn label(self) -> &'static str {
        match self {
            SuggestionKind::Search => "Search",
            SuggestionKind::Bookmark => "Bookmark",
            SuggestionKind::History => "History",
        }
    }

    pub fn icon(self) -> Icon {
        match self {
            SuggestionKind::Search => Icon::Search,
            SuggestionKind::Bookmark => Icon::Bookmark,
            SuggestionKind::History => Icon::Clock,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggestion {
    pub kind: SuggestionKind,
    pub title: String,
    pub url: String,
}

/// Keyboard/selection state for the address bar suggestion popup.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SuggestState {
    pub selected: Option<usize>,
    pub dismissed: bool,
}

impl SuggestState {
    pub fn reset(&mut self) {
        self.selected = None;
        self.dismissed = false;
    }

    pub fn dismiss(&mut self) {
        self.selected = None;
        self.dismissed = true;
    }

    pub fn move_down(&mut self, len: usize) {
        if len == 0 {
            self.selected = None;
            return;
        }
        self.selected = Some(match self.selected {
            Some(i) if i + 1 < len => i + 1,
            _ => 0,
        });
    }

    pub fn move_up(&mut self, len: usize) {
        if len == 0 {
            self.selected = None;
            return;
        }
        self.selected = Some(match self.selected {
            Some(0) | None => len - 1,
            Some(i) => i - 1,
        });
    }

    /// Keep the highlight valid after the suggestion list shrinks or grows.
    pub fn clamp(&mut self, len: usize) {
        if len == 0 {
            self.selected = None;
        } else if let Some(i) = self.selected {
            if i >= len {
                self.selected = Some(len - 1);
            }
        }
    }

    pub fn selected_url<'a>(&self, suggestions: &'a [Suggestion]) -> Option<&'a str> {
        self.selected
            .and_then(|i| suggestions.get(i))
            .map(|s| s.url.as_str())
    }
}

/// Filter and rank address-bar suggestions for the text currently typed.
/// Empty input offers saved bookmarks then recent history; typed input offers
/// a search row (unless it already looks like an address) plus matches on
/// title or URL. Results are deduplicated by URL and capped at `limit`.
pub fn build_suggestions(
    input: &str,
    history: &[HistoryEntry],
    bookmarks: &[Bookmark],
    engine: &SearchEngine,
    limit: usize,
) -> Vec<Suggestion> {
    if limit == 0 {
        return Vec::new();
    }
    let query = input.trim();
    let lower = query.to_lowercase();
    let mut out: Vec<Suggestion> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push = |kind: SuggestionKind, title: &str, url: &str| {
        if out.len() >= limit || url.is_empty() || seen.contains(url) {
            return;
        }
        seen.insert(url.to_string());
        let clean_title = title.trim();
        out.push(Suggestion {
            kind,
            title: if clean_title.is_empty() {
                url.to_string()
            } else {
                clean_title.to_string()
            },
            url: url.to_string(),
        });
    };

    if query.is_empty() {
        for bm in bookmarks {
            push(SuggestionKind::Bookmark, &bm.title, &bm.url);
        }
        for h in history {
            push(SuggestionKind::History, &h.title, &h.url);
        }
        return out;
    }

    if !looks_like_address(query) {
        if let Ok(url) = foren_core::url::search(query, engine.template) {
            let search_url = url.to_string();
            push(
                SuggestionKind::Search,
                &format!("Search with {} for \u{201c}{}\u{201d}", engine.name, query),
                &search_url,
            );
        }
    }
    for bm in bookmarks {
        if bm.title.to_lowercase().contains(&lower) || bm.url.to_lowercase().contains(&lower) {
            push(SuggestionKind::Bookmark, &bm.title, &bm.url);
        }
    }
    for h in history {
        if h.title.to_lowercase().contains(&lower) || h.url.to_lowercase().contains(&lower) {
            push(SuggestionKind::History, &h.title, &h.url);
        }
    }
    out
}

/// Best-effort guess at whether typed text is already an address, in which
/// case the suggestion list omits the "Search with…" row.
pub fn looks_like_address(query: &str) -> bool {
    let q = query.trim();
    if q.is_empty() || q.chars().any(char::is_whitespace) {
        return false;
    }
    let lower = q.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("foren://")
        || lower.starts_with("about:")
        || lower.starts_with("localhost")
    {
        return true;
    }
    // A dotted host/path such as `example.com` or `docs.rs/egui`.
    if let Some(host) = lower.split(['/', '?', '#']).next() {
        let host = host.split(':').next().unwrap_or(host);
        if host.contains('.') && !host.starts_with('.') && !host.ends_with('.') {
            return !host.chars().any(|c| c == ' ' || c == '\t');
        }
    }
    false
}

pub fn paint_spinner(painter: &egui::Painter, rect: Rect, color: Color32, time: f32) {
    let c = rect.center();
    let r = rect.width() * 0.30;
    let dot = (rect.width() * 0.075).max(1.2);
    let phase = time * 2.4;
    for i in 0..8 {
        let a = phase + i as f32 * std::f32::consts::TAU / 8.0;
        let alpha = (((i + 1) as f32 / 8.0) * 215.0 + 40.0) as u8;
        painter.circle_filled(
            pos2(c.x + r * a.cos(), c.y + r * a.sin()),
            dot,
            with_alpha(color, alpha),
        );
    }
}

pub fn tab_strip(
    ui: &mut Ui,
    tabs: &[Tab],
    active_id: u64,
    loading_ids: &HashSet<u64>,
    images: &mut ImageCache,
    p: &Palette,
    actions: &mut Vec<Action>,
) {
    if tabs.iter().any(|t| loading_ids.contains(&t.id)) {
        ui.ctx().request_repaint_after(Duration::from_millis(80));
    }
    let now = ui.input(|i| i.time) as f32;
    ui.horizontal_centered(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        ui.add_space(4.0);
        let (logo_rect, _) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::hover());
        icons::paint_logo(ui.painter(), logo_rect, p.accent, on_color(p.accent));
        ui.add_space(6.0);

        let mut tab_rects: Vec<Rect> = Vec::with_capacity(tabs.len());
        let mut drag_state: Option<(usize, bool)> = None;
        for (index, tab) in tabs.iter().enumerate() {
            let active = tab.id == active_id;
            let loading = loading_ids.contains(&tab.id);
            let outcome = tab_item(ui, tab, active, loading, now, images, p);
            tab_rects.push(outcome.rect);
            match outcome.click {
                TabClick::Select(id) => actions.push(Action::SelectTab(id)),
                TabClick::Close(id) => actions.push(Action::CloseTab(id)),
                TabClick::None => {}
            }
            if outcome.dragged || outcome.drag_stopped {
                drag_state = Some((index, outcome.drag_stopped));
            }
        }
        if let Some((from_index, stopped)) = drag_state {
            let pointer_x = ui
                .input(|i| i.pointer.interact_pos().or_else(|| i.pointer.hover_pos()))
                .map(|p| p.x);
            if let Some(pointer_x) = pointer_x {
                let target = tab_drop_index(&tab_rects, pointer_x);
                if target != from_index && from_index < tabs.len() {
                    actions.push(Action::MoveTab {
                        tab_id: tabs[from_index].id,
                        to_index: target,
                    });
                    ui.ctx().request_repaint();
                }
            } else if stopped {
                // Pointer position unavailable on release; nothing to do.
            }
        }
        ui.add_space(2.0);
        if widgets::icon_button(ui, Icon::Plus, true, "New tab (Ctrl+T)", p).clicked() {
            actions.push(Action::NewTab);
        }
    });
}

enum TabClick {
    None,
    Select(u64),
    Close(u64),
}

struct TabItemOutcome {
    click: TabClick,
    rect: Rect,
    dragged: bool,
    drag_stopped: bool,
}

/// Nearest tab slot index for a pointer x position, clamped to the strip.
fn tab_drop_index(rects: &[Rect], pointer_x: f32) -> usize {
    if rects.is_empty() {
        return 0;
    }
    let mut best = 0usize;
    let mut best_dist = f32::INFINITY;
    for (index, rect) in rects.iter().enumerate() {
        let dist = (pointer_x - rect.center().x).abs();
        if dist < best_dist {
            best_dist = dist;
            best = index;
        }
    }
    best
}

fn tab_item(
    ui: &mut Ui,
    tab: &Tab,
    active: bool,
    loading: bool,
    time: f32,
    images: &mut ImageCache,
    p: &Palette,
) -> TabItemOutcome {
    let favicon_texture = if matches!(tab.page, crate::tabs::Page::Web { .. }) && !loading {
        tab.favicon_url
            .as_deref()
            .filter(|url| !url.is_empty())
            .and_then(|url| images.image(ui.ctx(), url))
    } else {
        None
    };
    let (_, rect) = ui.allocate_space(vec2(196.0, 34.0));
    let response = ui.interact(
        rect,
        egui::Id::unique(("foren-tab", tab.id)),
        Sense::click_and_drag(),
    );
    let response = response.on_hover_text(if tab.url().is_empty() {
        tab.title()
    } else {
        format!("{}\n{}", tab.title(), tab.url())
    });
    let hovered = response.hovered();
    let dragging = response.dragged();
    let paint_rect = if dragging {
        rect.translate(vec2(0.0, -2.0))
    } else {
        rect
    };
    let (bg, border) = if dragging {
        (p.surface_alt, mix(p.border, p.accent, 0.6))
    } else if active {
        (p.surface, p.border)
    } else if hovered {
        (p.surface_alt, Color32::TRANSPARENT)
    } else {
        (Color32::TRANSPARENT, Color32::TRANSPARENT)
    };
    let painter = ui.painter();
    if bg != Color32::TRANSPARENT {
        painter.rect(
            paint_rect,
            CornerRadius::same(9),
            bg,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
    }
    if active {
        let bar = Rect::from_center_size(
            pos2(paint_rect.center().x, paint_rect.bottom() - 1.5),
            vec2((paint_rect.width() - 26.0).max(10.0), 2.5),
        );
        painter.rect_filled(bar, CornerRadius::same(2), p.accent);
    }

    let fav = Rect::from_center_size(
        pos2(paint_rect.left() + 20.0, paint_rect.center().y),
        Vec2::splat(16.0),
    );
    let mut painted_favicon = false;
    if loading {
        paint_spinner(painter, fav, p.accent, time);
        painted_favicon = true;
    }
    if let Some((texture_id, size)) = favicon_texture {
        if size.x > 0.0 && size.y > 0.0 {
            let scale = (fav.width() / size.x).min(fav.height() / size.y);
            let fitted = Vec2::new(
                (size.x * scale).clamp(1.0, fav.width()),
                (size.y * scale).clamp(1.0, fav.height()),
            );
            let img_rect = Rect::from_center_size(fav.center(), fitted);
            let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
            painter.image(texture_id, img_rect, uv, Color32::WHITE);
            painted_favicon = true;
        }
    }
    if !painted_favicon {
        widgets::paint_favicon(painter, fav, tab.url(), &tab.title(), p);
    }

    let close_rect = Rect::from_center_size(
        pos2(paint_rect.right() - 18.0, paint_rect.center().y),
        Vec2::splat(22.0),
    );
    let title_rect = Rect::from_min_max(
        pos2(paint_rect.left() + 34.0, paint_rect.top()),
        pos2(close_rect.left() - 3.0, paint_rect.bottom()),
    );
    let title = widgets::truncate(&tab.title(), 26);
    painter.with_clip_rect(title_rect).text(
        pos2(title_rect.left(), paint_rect.center().y),
        Align2::LEFT_CENTER,
        title,
        widgets::font(12.8),
        if active { p.text } else { p.muted },
    );

    let close_resp = ui.interact(close_rect, response.id.with("close"), Sense::click());
    if close_resp.hovered() {
        painter.rect_filled(
            close_rect.shrink(1.0),
            CornerRadius::same(6),
            mix(if active { p.surface } else { p.bg }, p.text, 0.12),
        );
    }
    icons::draw(
        painter,
        Icon::Close,
        close_rect.shrink(6.0),
        if close_resp.hovered() {
            p.text
        } else {
            mix(p.muted, if active { p.text } else { p.bg }, 0.35)
        },
    );

    if close_resp.clicked() {
        return TabItemOutcome {
            click: TabClick::Close(tab.id),
            rect,
            dragged: false,
            drag_stopped: false,
        };
    }
    let middle_button = ui.input(|i| i.pointer.button_clicked(egui::PointerButton::Middle));
    if response.clicked_by(egui::PointerButton::Middle)
        || (middle_button && (response.hovered() || close_resp.hovered()))
    {
        return TabItemOutcome {
            click: TabClick::Close(tab.id),
            rect,
            dragged: false,
            drag_stopped: false,
        };
    }
    if response.clicked() {
        return TabItemOutcome {
            click: TabClick::Select(tab.id),
            rect,
            dragged: dragging,
            drag_stopped: false,
        };
    }
    let drag_stopped = response.drag_stopped();
    if hovered {
        let _ = response.on_hover_cursor(CursorIcon::PointingHand);
    }
    TabItemOutcome {
        click: TabClick::None,
        rect,
        dragged: dragging,
        drag_stopped,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn toolbar(
    ui: &mut Ui,
    tab: &mut Tab,
    p: &Palette,
    bookmarked: bool,
    urlbar_id: egui::Id,
    focus_url: bool,
    menu_open: bool,
    loading: bool,
    history: &[HistoryEntry],
    bookmarks: &[Bookmark],
    engine: &SearchEngine,
    suggest: &mut SuggestState,
    actions: &mut Vec<Action>,
    menu_anchor: &mut Option<Rect>,
) {
    // TextEdit enforces the theme's minimum interaction height. Include it
    // when sizing the frame so the address field and navigation icons align.
    let bar_font = widgets::font(13.5);
    let line_height = ui.fonts_mut(|f| f.row_height(&bar_font));
    let editor_height = (line_height + 8.0).max(ui.spacing().interact_size.y).max(28.0);
    let bar_h = editor_height + 6.0; // 2 px padding and 1 px border per side.
    ui.set_height(bar_h);
    ui.horizontal_centered(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;

        if widgets::icon_button(ui, Icon::Back, tab.can_go_back(), "Back (Alt+←)", p).clicked() {
            actions.push(Action::Back);
        }
        if widgets::icon_button(ui, Icon::Forward, tab.can_go_forward(), "Forward (Alt+→)", p)
            .clicked()
        {
            actions.push(Action::Forward);
        }
        if loading {
            if widgets::icon_button(ui, Icon::Close, true, "Stop loading (Esc)", p).clicked() {
                actions.push(Action::Stop);
            }
        } else if widgets::icon_button(ui, Icon::Reload, true, "Reload (Ctrl+R / F5)", p).clicked()
        {
            actions.push(Action::Reload);
        }
        if widgets::icon_button(ui, Icon::Home, true, "Home", p).clicked() {
            actions.push(Action::Home);
        }
        ui.add_space(2.0);

        let reserved = 2.0 * 32.0 + 4.0 * 3.0;
        let url_w = (ui.available_width() - reserved).max(120.0);
        let focused = ui.memory(|m| m.has_focus(urlbar_id));
        let urlbar_focused = focused || focus_url;
        let inner_w = (url_w - 26.0).max(60.0);

        let mut suggestions = if urlbar_focused && !suggest.dismissed {
            build_suggestions(&tab.address, history, bookmarks, engine, 7)
        } else {
            Vec::new()
        };
        suggest.clamp(suggestions.len());
        if !suggestions.is_empty() {
            let len = suggestions.len();
            let mut dismiss = false;
            ui.input_mut(|i| {
                if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown) {
                    suggest.move_down(len);
                }
                if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp) {
                    suggest.move_up(len);
                }
                if i.consume_key(egui::Modifiers::NONE, egui::Key::Escape) {
                    dismiss = true;
                }
            });
            if dismiss {
                suggest.dismiss();
                suggestions.clear();
            }
        }

        let frame = Frame::new()
            .fill(p.surface_alt)
            .stroke(Stroke::new(1.0, if focused { p.accent } else { p.border }))
            .corner_radius(CornerRadius::same((bar_h * 0.5).round().clamp(8.0, 40.0) as u8))
            .inner_margin(Margin::symmetric(12, 2));
        let mut reset_suggest = false;
        let mut submit = false;
        let out = frame.show(ui, |ui| {
            ui.allocate_ui_with_layout(
                vec2(inner_w, editor_height),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    let (ir, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                    icons::draw(ui.painter(), Icon::Globe, ir, p.muted);
                    let output = egui::TextEdit::singleline(&mut tab.address)
                        .id(urlbar_id)
                        .align(Align2::LEFT_CENTER)
                        .frame(
                            Frame::new()
                                .fill(Color32::TRANSPARENT)
                                .inner_margin(Margin::same(0)),
                        )
                        .desired_width((inner_w - 26.0).max(50.0))
                        .font(bar_font)
                        .text_color(p.text)
                        .hint_text(RichText::new("Search or enter address").color(p.muted))
                        .show(ui);
                    let mut state = output.state;
                    let resp = output.response.response;
                    if focus_url {
                        resp.request_focus();
                    }
                    // Select the whole address when the bar gains focus (click or Ctrl+L),
                    // so typing immediately replaces it. For Ctrl+L the focus request happens
                    // this frame, so `gained_focus()` would only flip next frame; handle both.
                    if resp.gained_focus() || focus_url {
                        state.cursor.set_char_range(Some(
                            egui::text::CCursorRange::select_all_str(tab.address.as_str()),
                        ));
                        state.store(ui.ctx(), resp.id);
                        reset_suggest = true;
                    }
                    if resp.changed() {
                        reset_suggest = true;
                    }
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        submit = true;
                    } else if resp.lost_focus() {
                        reset_suggest = true;
                    }
                    resp
                },
            )
            .inner
        });
        if reset_suggest && (out.inner.has_focus() || focus_url) {
            suggest.reset();
            suggestions = build_suggestions(&tab.address, history, bookmarks, engine, 7);
            suggest.clamp(suggestions.len());
        }
        if submit {
            let target = suggest
                .selected_url(&suggestions)
                .map(str::to_string)
                .unwrap_or_else(|| tab.address.clone());
            actions.push(Action::Navigate(target));
            suggest.dismiss();
            suggestions.clear();
        }
        if out.inner.has_focus() {
            ui.painter().rect_stroke(
                out.response.rect.expand(2.0),
                CornerRadius::same((bar_h * 0.5).round().clamp(9.0, 42.0) as u8),
                Stroke::new(2.0, with_alpha(p.accent, 55)),
                StrokeKind::Outside,
            );
        }
        // Keep the previous frame's list on screen for one more frame after the
        // bar loses focus, so a click on a suggestion row is not swallowed by
        // the TextEdit surrendering focus on the same press.
        let popup_open = !suggestions.is_empty() && !suggest.dismissed;
        if popup_open && (out.inner.has_focus() || focus_url || reset_suggest) {
            show_suggestions(ui.ctx(), out.response.rect, &suggestions, suggest, p, actions);
        }
        if !out.inner.has_focus() && !focus_url && !submit {
            suggest.dismiss();
            suggestions.clear();
        }

        let star_icon = if bookmarked {
            Icon::StarFilled
        } else {
            Icon::Star
        };
        let star_tip = if bookmarked {
            "Remove bookmark (Ctrl+D)"
        } else {
            "Bookmark this page (Ctrl+D)"
        };
        if widgets::icon_button(ui, star_icon, true, star_tip, p).clicked() {
            actions.push(Action::ToggleBookmark);
        }

        let menu_resp = widgets::icon_button(ui, Icon::Menu, true, "Menu", p);
        if menu_resp.clicked() {
            actions.push(Action::MenuToggle);
        }
        if menu_open {
            let r = menu_resp.rect.shrink(2.0);
            ui.painter().rect(
                r,
                CornerRadius::same(8),
                p.surface_alt,
                Stroke::new(1.0, p.border),
                StrokeKind::Inside,
            );
            icons::draw(ui.painter(), Icon::Menu, menu_resp.rect.shrink(8.0), p.text);
        }
        *menu_anchor = Some(menu_resp.rect);
    });
}

fn show_suggestions(
    ctx: &egui::Context,
    anchor: Rect,
    suggestions: &[Suggestion],
    state: &mut SuggestState,
    p: &Palette,
    actions: &mut Vec<Action>,
) {
    let width = anchor.width().clamp(340.0, 680.0);
    let area = egui::Area::new(egui::Id::unique("foren-url-suggestions"))
        .order(egui::Order::Foreground)
        .fixed_pos(pos2(anchor.left(), anchor.bottom() + 6.0))
        .constrain(true);
    let inner = area.show(ctx, |ui| {
        let mut clicked: Option<String> = None;
        Frame::new()
            .fill(p.surface)
            .stroke(Stroke::new(1.0, p.border))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(Margin::same(6))
            .show(ui, |ui| {
                ui.set_width(width);
                ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                for (i, s) in suggestions.iter().enumerate() {
                    let (rect, resp) =
                        ui.allocate_exact_size(vec2(width, 46.0), Sense::click());
                    let selected = state.selected == Some(i);
                    let bg = if selected {
                        with_alpha(p.accent, 38)
                    } else if resp.hovered() {
                        p.surface_alt
                    } else {
                        Color32::TRANSPARENT
                    };
                    if bg != Color32::TRANSPARENT {
                        ui.painter().rect_filled(rect, CornerRadius::same(8), bg);
                    }
                    let icon_rect = Rect::from_center_size(
                        pos2(rect.left() + 22.0, rect.center().y),
                        Vec2::splat(16.0),
                    );
                    icons::draw(
                        ui.painter(),
                        s.kind.icon(),
                        icon_rect,
                        if selected { p.accent } else { p.muted },
                    );
                    let label = s.kind.label();
                    let label_w = 52.0;
                    let text_rect = Rect::from_min_max(
                        pos2(rect.left() + 42.0, rect.top()),
                        pos2(rect.right() - label_w - 8.0, rect.bottom()),
                    );
                    let clip = ui.painter().with_clip_rect(text_rect);
                    clip.text(
                        pos2(text_rect.left(), rect.center().y - 8.0),
                        Align2::LEFT_CENTER,
                        widgets::truncate(&s.title, 64),
                        widgets::font(13.5),
                        p.text,
                    );
                    clip.text(
                        pos2(text_rect.left(), rect.center().y + 9.0),
                        Align2::LEFT_CENTER,
                        widgets::truncate(&s.url, 90),
                        widgets::font(11.0),
                        p.muted,
                    );
                    ui.painter().text(
                        pos2(rect.right() - 10.0, rect.center().y),
                        Align2::RIGHT_CENTER,
                        label,
                        widgets::font(10.5),
                        if selected { p.accent } else { p.muted },
                    );
                    let was_clicked = resp.clicked();
                    if resp.hovered() {
                        let _ = resp.on_hover_text(&s.url);
                    }
                    if was_clicked {
                        clicked = Some(s.url.clone());
                    }
                }
            });
        clicked
    });
    let popup_rect = inner.response.rect;
    if let Some(url) = inner.inner {
        state.dismiss();
        actions.push(Action::Navigate(url));
        return;
    }
    // A click outside both popup and address bar closes the list. Clicks in the
    // bar itself keep it open (the user is editing the query).
    let outside_click = ctx.input(|i| {
        i.pointer.any_click()
            && i.pointer
                .interact_pos()
                .map(|pos| !popup_rect.contains(pos) && !anchor.contains(pos))
                .unwrap_or(false)
    });
    if outside_click {
        state.dismiss();
    }
}

pub fn bookmarks_bar(
    ui: &mut Ui,
    bookmarks: &[Bookmark],
    p: &Palette,
    actions: &mut Vec<Action>,
) {
    ui.horizontal_centered(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        ui.add_space(4.0);
        if bookmarks.is_empty() {
            ui.label(
                RichText::new("No bookmarks yet — press Ctrl+D or click the star to save a page")
                    .size(widgets::scale_size(12.0))
                    .color(p.muted),
            );
        }
        for bm in bookmarks.iter().take(24) {
            let label = widgets::truncate(&bm.title, 20);
            let galley = ui
                .painter()
                .layout_no_wrap(label, widgets::font(12.5), p.text);
            let w = galley.size().x + 36.0;
            let (rect, response) = ui.allocate_exact_size(vec2(w, 26.0), Sense::click());
            if response.hovered() || response.is_pointer_button_down_on() {
                ui.painter()
                    .rect_filled(rect, CornerRadius::same(7), p.surface_alt);
            }
            let fav = Rect::from_min_size(pos2(rect.left() + 8.0, rect.center().y - 7.0), Vec2::splat(14.0));
            widgets::paint_favicon(ui.painter(), fav, &bm.url, &bm.title, p);
            ui.painter().galley(
                pos2(rect.left() + 28.0, rect.center().y - galley.size().y * 0.5),
                galley,
                p.text,
            );
            if response.clicked() {
                actions.push(Action::Navigate(bm.url.clone()));
            }
            if response.hovered() {
                let _ = response.on_hover_text(&bm.url);
            }
        }
    });
}

/// Sliding accent segment drawn at the top of the page while the active tab
/// is still loading. Returns the visible `(x0, x1)` range in pixels.
pub fn loading_bar_bounds(time: f32, width: f32) -> (f32, f32) {
    if width <= 0.0 {
        return (0.0, 0.0);
    }
    let seg = (width * 0.32).max(18.0).min(width);
    // Ping-pong across the track so the bar is always visible while loading.
    let p = (time / 0.9).rem_euclid(2.0);
    let ping = if p <= 1.0 { p } else { 2.0 - p };
    let x0 = ping * (width - seg);
    (x0, x0 + seg)
}

pub fn loading_indicator(ui: &mut Ui, p: &Palette) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(w, 2.0), Sense::hover());
    if rect.width() <= 0.0 {
        return;
    }
    let time = ui.input(|i| i.time) as f32;
    let (x0, x1) = loading_bar_bounds(time, rect.width());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(0), mix(p.bg, p.border, 0.6));
    if x1 > x0 {
        let bar = Rect::from_min_size(
            pos2(rect.left() + x0, rect.top()),
            vec2(x1 - x0, rect.height()),
        );
        painter.rect_filled(bar, CornerRadius::same(1), p.accent);
    }
}

pub fn status_bar(
    ui: &mut Ui,
    p: &Palette,
    message: Option<&str>,
    hovered_link: Option<&str>,
    loading: bool,
    zoom: f32,
) {
    ui.horizontal(|ui| {
        let (text, color) = match message {
            Some(m) => (m.to_string(), p.text),
            None => match hovered_link {
                Some(link) => (widgets::truncate(link, 140), p.text),
                None if loading => ("Loading…".to_string(), p.muted),
                None => ("Ready".to_string(), p.muted),
            },
        };
        ui.label(RichText::new(text).size(widgets::scale_size(11.5)).color(color));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                RichText::new(format!("Foren {} · engine preview", crate::FOREN_VERSION))
                    .size(widgets::scale_size(11.5))
                    .color(p.muted),
            );
            if (zoom - 1.0).abs() > 0.001 {
                ui.label(
                    RichText::new(format!("Zoom {:.0}%", zoom * 100.0))
                        .size(widgets::scale_size(11.5))
                        .color(p.muted),
                );
                ui.label(RichText::new("·").size(widgets::scale_size(11.5)).color(p.muted));
            }
        });
    });
}

#[allow(clippy::too_many_arguments)]
pub fn menu_popup(
    ctx: &egui::Context,
    anchor: Rect,
    p: &Palette,
    can_reopen: bool,
    loading: bool,
    can_find: bool,
    fullscreen: bool,
    zoom: f32,
    actions: &mut Vec<Action>,
) {
    let area = egui::Area::new(egui::Id::unique("foren-main-menu"))
        .order(egui::Order::Foreground)
        .fixed_pos(anchor.right_bottom() + vec2(0.0, 6.0))
        .pivot(Align2::RIGHT_TOP)
        .constrain(true);

    let inner = area.show(ctx, |ui| -> bool {
        let mut close = false;
        Frame::new()
            .fill(p.surface)
            .stroke(Stroke::new(1.0, p.border))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(Margin::same(8))
            .show(ui, |ui| {
                ui.set_width(272.0);
                ui.spacing_mut().item_spacing = vec2(0.0, 2.0);

                if menu_item(ui, Icon::Plus, "New tab", Some("Ctrl+T"), true, false, p) {
                    actions.push(Action::NewTab);
                    close = true;
                }
                if menu_item(
                    ui,
                    Icon::ArrowRight,
                    "Reopen closed tab",
                    Some("Ctrl+Shift+T"),
                    can_reopen,
                    false,
                    p,
                ) {
                    actions.push(Action::ReopenClosedTab);
                    close = true;
                }
                menu_divider(ui, p);
                if menu_item(ui, Icon::Clock, "History", None, true, false, p) {
                    actions.push(Action::OpenInternal("history"));
                    close = true;
                }
                if menu_item(ui, Icon::Bookmark, "Bookmarks", None, true, false, p) {
                    actions.push(Action::OpenInternal("bookmarks"));
                    close = true;
                }
                if menu_item(
                    ui,
                    Icon::Copy,
                    "Copy page address",
                    Some("Ctrl+Shift+C"),
                    true,
                    false,
                    p,
                ) {
                    actions.push(Action::CopyAddress);
                    close = true;
                }
                if menu_item(ui, Icon::Search, "Find in page", Some("Ctrl+F"), can_find, false, p)
                {
                    actions.push(Action::OpenFind);
                    close = true;
                }
                if menu_item(ui, Icon::Close, "Stop loading", Some("Esc"), loading, false, p) {
                    actions.push(Action::Stop);
                    close = true;
                }
                menu_divider(ui, p);
                zoom_row(ui, zoom, p, actions);
                menu_divider(ui, p);
                if menu_item(ui, Icon::Gear, "Settings", Some("Ctrl+,"), true, false, p) {
                    actions.push(Action::OpenInternal("settings"));
                    close = true;
                }
                if menu_item(ui, Icon::Info, "About Foren", Some("F1"), true, false, p) {
                    actions.push(Action::OpenInternal("about"));
                    close = true;
                }
                if menu_item(
                    ui,
                    Icon::Fullscreen,
                    if fullscreen { "Exit full screen" } else { "Full screen" },
                    Some("F11"),
                    true,
                    false,
                    p,
                ) {
                    actions.push(Action::ToggleFullscreen);
                    close = true;
                }
                menu_divider(ui, p);
                if menu_item(ui, Icon::Close, "Quit", None, true, true, p) {
                    actions.push(Action::Quit);
                    close = true;
                }
            });
        close
    });

    let popup_rect = inner.response.rect;
    let close_now = inner.inner;
    let clicked_outside = ctx.input(|i| {
        i.pointer.any_click()
            && i.pointer
                .interact_pos()
                .map(|pos| !popup_rect.contains(pos) && !anchor.contains(pos))
                .unwrap_or(false)
    });
    let escape = ctx.input(|i| i.key_pressed(egui::Key::Escape));
    if close_now || clicked_outside || escape {
        actions.push(Action::CloseMenu);
    }
}

fn menu_divider(ui: &mut Ui, p: &Palette) {
    ui.add_space(4.0);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().line_segment(
        [rect.left_center(), rect.right_center()],
        Stroke::new(1.0, p.border),
    );
    ui.add_space(4.0);
}

#[allow(clippy::too_many_arguments)]
fn menu_item(
    ui: &mut Ui,
    icon: Icon,
    label: &str,
    shortcut: Option<&str>,
    enabled: bool,
    danger: bool,
    p: &Palette,
) -> bool {
    let (rect, response) = ui.allocate_exact_size(
        vec2(ui.available_width(), 32.0),
        if enabled { Sense::click() } else { Sense::hover() },
    );
    let text_color = if !enabled {
        mix(p.muted, p.bg, 0.4)
    } else if danger {
        p.danger
    } else {
        p.text
    };
    let alpha = ui.ctx().animate_bool_with_time(response.id, response.hovered() && enabled, 0.08);
    if alpha > 0.01 && enabled {
        let bg = if response.is_pointer_button_down_on() {
            mix(p.surface, p.accent, 0.22)
        } else {
            mix(p.surface, p.text, 0.08)
        };
        ui.painter().rect_filled(
            rect,
            CornerRadius::same(7),
            with_alpha(bg, (alpha * 255.0) as u8),
        );
    }
    let icon_color = if !enabled {
        text_color
    } else if danger {
        p.danger
    } else {
        p.muted
    };
    icons::draw(
        ui.painter(),
        icon,
        Rect::from_center_size(pos2(rect.left() + 20.0, rect.center().y), Vec2::splat(16.0)),
        icon_color,
    );
    ui.painter().text(
        pos2(rect.left() + 40.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        widgets::font(14.0),
        text_color,
    );
    if let Some(sc) = shortcut {
        ui.painter().text(
            pos2(rect.right() - 10.0, rect.center().y),
            Align2::RIGHT_CENTER,
            sc,
            widgets::font(11.5),
            if enabled { p.muted } else { text_color },
        );
    }
    let clicked = enabled && response.clicked();
    if response.hovered() && enabled {
        let _ = response.on_hover_cursor(CursorIcon::PointingHand);
    }
    clicked
}

fn zoom_row(ui: &mut Ui, zoom: f32, p: &Palette, actions: &mut Vec<Action>) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::hover());
    let painter = ui.painter().clone();
    painter.text(
        pos2(rect.left() + 40.0, rect.center().y),
        Align2::LEFT_CENTER,
        "Zoom",
        widgets::font(14.0),
        p.text,
    );

    let plus_rect = Rect::from_center_size(pos2(rect.right() - 20.0, rect.center().y), Vec2::splat(24.0));
    let pct_rect = Rect::from_center_size(pos2(rect.right() - 60.0, rect.center().y), vec2(44.0, 24.0));
    let minus_rect = Rect::from_center_size(pos2(rect.right() - 102.0, rect.center().y), Vec2::splat(24.0));

    let plus = ui.interact(plus_rect, ui.scope_id().with("zoom-in"), Sense::click());
    let pct = ui.interact(pct_rect, ui.scope_id().with("zoom-reset"), Sense::click());
    let minus = ui.interact(minus_rect, ui.scope_id().with("zoom-out"), Sense::click());

    for (r, resp) in [(plus_rect, &plus), (minus_rect, &minus), (pct_rect, &pct)] {
        if resp.hovered() {
            painter.rect_filled(r, CornerRadius::same(6), mix(p.surface, p.text, 0.10));
        }
    }
    icons::draw(ui.painter(), Icon::Plus, plus_rect.shrink(6.0), p.text);
    icons::draw(ui.painter(), Icon::Minus, minus_rect.shrink(6.0), p.text);
    painter.text(
        pct_rect.center(),
        Align2::CENTER_CENTER,
        format!("{:.0}%", zoom * 100.0),
        widgets::font(12.5),
        p.text,
    );

    if plus.clicked() {
        actions.push(Action::ZoomIn);
    }
    if minus.clicked() {
        actions.push(Action::ZoomOut);
    }
    if pct.clicked() {
        actions.push(Action::ZoomReset);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_suggestions, loading_bar_bounds, looks_like_address, tab_drop_index, SuggestState,
        SuggestionKind,
    };
    use crate::config::{search_engine, Bookmark, HistoryEntry};
    use eframe::egui::{pos2, vec2, Rect};

    fn history() -> Vec<HistoryEntry> {
        vec![
            HistoryEntry {
                title: "Rust Language".into(),
                url: "https://www.rust-lang.org/".into(),
                visited_at: 30,
            },
            HistoryEntry {
                title: "Example Docs".into(),
                url: "https://docs.example.test/guide".into(),
                visited_at: 20,
            },
        ]
    }

    fn bookmarks() -> Vec<Bookmark> {
        vec![
            Bookmark {
                title: "Example".into(),
                url: "https://example.test/".into(),
            },
            Bookmark {
                title: "Rust Book".into(),
                url: "https://doc.rust-lang.org/book/".into(),
            },
        ]
    }

    #[test]
    fn toolbar_centers_the_address_editor_and_keeps_the_menu_visible() {
        use eframe::egui;
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx);
        let id = egui::Id::unique("toolbar-test");
        let mut tab = crate::tabs::Tab::new(1, "https://example.test/notes");
        let mut menu = None;
        for width in [720.0, 1120.0] {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(width, 120.0))),
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| {
                ui.spacing_mut().interact_size.y = 28.0;
                super::toolbar(
                    ui,
                    &mut tab,
                    &crate::theme::THEMES[0].palette,
                    false,
                    id,
                    false,
                    false,
                    false,
                    &[],
                    &[],
                    search_engine("duckduckgo"),
                    &mut SuggestState::default(),
                    &mut Vec::new(),
                    &mut menu,
                );
            });
            let text_center = output.shapes.iter().find_map(|part| match &part.shape {
                egui::Shape::Text(t) if t.galley.text() == tab.address => {
                    Some(t.pos.y + t.galley.rect.center().y)
                }
                _ => None,
            });
            output.drop_without_applying_deltas();
            let editor = ctx.read_response(id).unwrap().rect;
            let controls = menu.unwrap();
            assert!(controls.right() <= width);
            assert!(editor.right() < controls.left());
            let text_center = text_center.expect("address text");
            assert!(
                (text_center - controls.center().y).abs() <= 1.0,
                "text at {text_center}, controls {controls:?}"
            );
            assert!(
                (editor.center().y - controls.center().y).abs() <= 1.0,
                "editor {editor:?}, controls {controls:?}"
            );
        }
    }

    #[test]
    fn address_heuristics_detect_urls_not_searches() {
        for url in [
            "https://example.test/a",
            "http://localhost:8080/",
            "localhost",
            "example.com",
            "docs.rs/egui",
            "foren://settings",
            "about:blank",
        ] {
            assert!(looks_like_address(url), "{url} should look like an address");
        }
        for query in ["rust browser", "how to code", "example", "hello.world test", ""] {
            assert!(!looks_like_address(query), "{query:?} should be a search");
        }
    }

    #[test]
    fn empty_input_suggests_bookmarks_then_history_deduped() {
        let engine = search_engine("duckduckgo");
        let mut hist = history();
        hist.insert(
            0,
            HistoryEntry {
                title: "Already saved".into(),
                url: "https://example.test/".into(),
                visited_at: 40,
            },
        );
        let list = build_suggestions("", &hist, &bookmarks(), engine, 10);
        assert_eq!(list.len(), 4);
        assert_eq!(list[0].kind, SuggestionKind::Bookmark);
        assert_eq!(list[1].url, "https://doc.rust-lang.org/book/");
        assert_eq!(list[2].kind, SuggestionKind::History);
        assert_eq!(list[2].url, "https://www.rust-lang.org/");
        assert_eq!(list[3].url, "https://docs.example.test/guide");
    }

    #[test]
    fn typed_input_matches_title_or_url_case_insensitively() {
        let engine = search_engine("duckduckgo");
        let list = build_suggestions("RUST", &history(), &bookmarks(), engine, 10);
        // Search row first, then matching bookmark + history.
        assert_eq!(list[0].kind, SuggestionKind::Search);
        assert_eq!(list[1].url, "https://doc.rust-lang.org/book/");
        assert_eq!(list[2].url, "https://www.rust-lang.org/");
        let by_url = build_suggestions("docs.example", &history(), &bookmarks(), engine, 10);
        assert!(by_url
            .iter()
            .any(|s| s.url == "https://docs.example.test/guide"));
    }

    #[test]
    fn search_row_uses_selected_engine_and_encodes_query() {
        let engine = search_engine("wikipedia");
        let list = build_suggestions("rust lang", &[], &[], engine, 5);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].kind, SuggestionKind::Search);
        assert!(list[0].title.contains("Wikipedia"));
        assert!(list[0].url.contains("en.wikipedia.org"));
        assert!(list[0].url.contains("rust%20lang"));
    }

    #[test]
    fn address_input_skips_search_row() {
        let engine = search_engine("duckduckgo");
        let list = build_suggestions("example.com", &[], &[], engine, 5);
        assert!(!list.iter().any(|s| s.kind == SuggestionKind::Search));
        let list = build_suggestions("https://example.com", &[], &[], engine, 5);
        assert!(list.is_empty());
    }

    #[test]
    fn suggestions_respect_limit_and_fall_back_to_url_as_title() {
        let engine = search_engine("duckduckgo");
        let saved = vec![Bookmark {
            title: "  ".into(),
            url: "https://untitled.test/".into(),
        }];
        let list = build_suggestions("untitled", &[], &saved, engine, 2);
        assert_eq!(list.len(), 2);
        let entry = list
            .iter()
            .find(|s| s.kind == SuggestionKind::Bookmark)
            .unwrap();
        assert_eq!(entry.title, "https://untitled.test/");
        assert!(build_suggestions("rust", &history(), &bookmarks(), engine, 0).is_empty());
        assert_eq!(build_suggestions("", &history(), &bookmarks(), engine, 1).len(), 1);
    }

    #[test]
    fn suggest_state_navigates_wraps_and_clamps() {
        let mut state = SuggestState::default();
        state.move_down(0);
        assert_eq!(state.selected, None);
        state.move_down(3);
        assert_eq!(state.selected, Some(0));
        state.move_down(3);
        assert_eq!(state.selected, Some(1));
        state.move_down(3);
        state.move_down(3);
        assert_eq!(state.selected, Some(0));
        state.move_up(3);
        assert_eq!(state.selected, Some(2));
        state.move_up(3);
        assert_eq!(state.selected, Some(1));
        state.clamp(1);
        assert_eq!(state.selected, Some(0));
        state.clamp(0);
        assert_eq!(state.selected, None);
    }

    #[test]
    fn suggest_state_selected_url_and_dismiss() {
        let engine = search_engine("duckduckgo");
        let list = build_suggestions("rust", &history(), &bookmarks(), engine, 5);
        let mut state = SuggestState {
            selected: Some(1),
            dismissed: false,
        };
        assert_eq!(state.selected_url(&list), Some(list[1].url.as_str()));
        state.selected = Some(99);
        assert_eq!(state.selected_url(&list), None);
        state.reset();
        assert!(!state.dismissed);
        assert_eq!(state.selected, None);
        state.dismiss();
        assert!(state.dismissed);
        assert_eq!(state.selected_url(&list), None);
    }

    #[test]
    fn loading_bar_bounds_stays_within_width_and_moves() {
        assert_eq!(loading_bar_bounds(0.0, 0.0), (0.0, 0.0));
        let mut seen = std::collections::HashSet::new();
        for step in 0..20 {
            let t = step as f32 * 0.09;
            let (x0, x1) = loading_bar_bounds(t, 200.0);
            assert!(x0 >= 0.0 && x1 <= 200.0 && x0 <= x1, "{x0}..{x1}");
            assert!(x1 > x0, "segment should be visible at t={t}");
            seen.insert((x0 * 100.0) as i32);
        }
        assert!(seen.len() > 5, "segment should animate across the bar");
        let (x0, x1) = loading_bar_bounds(3.7, 12.0);
        assert!(x0 >= 0.0 && x1 <= 12.0 && x1 > x0);
    }

    fn slots(count: usize) -> Vec<Rect> {
        (0..count)
            .map(|i| Rect::from_min_size(pos2(i as f32 * 198.0, 0.0), vec2(196.0, 34.0)))
            .collect()
    }

    #[test]
    fn tab_drop_index_picks_nearest_and_clamps() {
        let rects = slots(4);
        assert_eq!(tab_drop_index(&rects, -500.0), 0);
        assert_eq!(tab_drop_index(&rects, 0.0), 0);
        assert_eq!(tab_drop_index(&rects, 197.0), 0);
        assert_eq!(tab_drop_index(&rects, 198.0), 1);
        assert_eq!(tab_drop_index(&rects, 395.0), 1);
        assert_eq!(tab_drop_index(&rects, 396.0), 2);
        assert_eq!(tab_drop_index(&rects, 10_000.0), 3);
        assert_eq!(tab_drop_index(&[], 123.0), 0);
    }
}
