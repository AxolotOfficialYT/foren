use eframe::egui::{
    pos2, vec2, Align, Align2, CornerRadius, Frame, Id, Layout, Margin, Rect, RichText,
    ScrollArea, Sense, Stroke, Ui, Vec2,
};

use crate::app::Action;
use crate::config::{
    bookmark_title, normalize_bookmark_url, Bookmark, Settings,
};
use crate::icons::{self, Icon};
use crate::theme::{mix, with_alpha, Palette};
use crate::widgets;

const DRAFT_ID: &str = "foren-bookmark-draft";
const EDIT_ID: &str = "foren-bookmark-edit";

#[derive(Clone, Default)]
struct BookmarkDraft {
    title: String,
    url: String,
    error: Option<String>,
}

#[derive(Clone)]
struct BookmarkEdit {
    original_url: String,
    title: String,
    url: String,
    error: Option<String>,
}

/// Validate a bookmark draft and produce `(title, canonical_url)`.
pub fn prepare_bookmark(title: &str, url: &str) -> Result<(String, String), String> {
    let url = normalize_bookmark_url(url)?;
    let title = bookmark_title(title, &url);
    Ok((title, url))
}

/// Check whether editing `original_url` to `new_url` would collide with
/// another saved bookmark.
pub fn edit_url_conflict(bookmarks: &[Bookmark], original_url: &str, new_url: &str) -> bool {
    new_url != original_url && bookmarks.iter().any(|b| b.url == new_url)
}

pub fn show(ui: &mut Ui, p: &Palette, settings: &mut Settings, actions: &mut Vec<Action>) {
    let mut draft = ui
        .data_mut(|d| d.get_temp_mut_or_default::<BookmarkDraft>(Id::unique(DRAFT_ID)).clone());
    let mut edit = ui.data_mut(|d| d.get_temp::<BookmarkEdit>(Id::unique(EDIT_ID)));

    ui.add_space(22.0);
    ui.horizontal(|ui| {
        ui.add_space(28.0);
        ui.vertical(|ui| {
            ui.set_width((ui.available_width() - 28.0).max(120.0));
            ui.horizontal(|ui| {
                ui.label(RichText::new("Bookmarks").size(widgets::scale_size(24.0)).color(p.text));
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!("{} saved", settings.bookmarks.len()))
                        .size(widgets::scale_size(12.5))
                        .color(p.muted),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if widgets::pill_button(
                        ui,
                        "Open start page",
                        Some(Icon::Home),
                        false,
                        true,
                        p,
                    )
                    .clicked()
                    {
                        actions.push(Action::OpenInternal("newtab"));
                    }
                });
            });
            ui.add_space(2.0);
            ui.label(
                RichText::new(
                    "Click a row to open it. Ctrl+click or middle-click opens it in a new tab.",
                )
                .size(widgets::scale_size(12.0))
                .color(p.muted),
            );
            ui.add_space(12.0);

            // Add bookmark form.
            let add_card = Frame::new()
                .fill(p.surface)
                .stroke(Stroke::new(1.0, p.border))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::same(12));
            let mut add_clicked = false;
            let mut submit_on_enter = false;
            add_card.show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let title_resp = widgets::text_field(
                        ui,
                        &mut draft.title,
                        "Title (optional)",
                        160.0,
                        p,
                    );
                    let url_w = (ui.available_width() - 86.0).max(180.0);
                    let url_resp = widgets::text_field(
                        ui,
                        &mut draft.url,
                        "https://example.com/page",
                        url_w,
                        p,
                    );
                    if url_resp.lost_focus() && ui.input(|i| i.key_pressed(eframe::egui::Key::Enter)) {
                        submit_on_enter = true;
                    }
                    if widgets::pill_button(ui, "Add", Some(Icon::Plus), true, true, p).clicked()
                        || submit_on_enter
                    {
                        add_clicked = true;
                    }
                    let _ = title_resp;
                });
                if let Some(err) = &draft.error {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(err)
                            .size(widgets::scale_size(12.0))
                            .color(p.danger),
                    );
                }
            });
            if add_clicked {
                match prepare_bookmark(&draft.title, &draft.url) {
                    Ok((title, url)) => {
                        if settings.is_bookmarked(&url) {
                            draft.error = Some("That page is already bookmarked".to_string());
                        } else {
                            actions.push(Action::AddBookmark { title, url });
                            draft.title.clear();
                            draft.url.clear();
                            draft.error = None;
                        }
                    }
                    Err(err) => draft.error = Some(err),
                }
            }
            if draft.error.is_some() {
                if widgets::pill_button(ui, "Dismiss", None, false, true, p).clicked() {
                    draft.error = None;
                }
            }
            ui.add_space(10.0);

            // Inline edit form.
            if let Some(mut ed) = edit.take() {
                let edit_card = Frame::new()
                    .fill(p.surface_alt)
                    .stroke(Stroke::new(1.0, with_alpha(p.accent, 120)))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::same(12));
                let mut save = false;
                let mut cancel = false;
                edit_card.show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Edit bookmark")
                                .size(widgets::scale_size(13.5))
                                .color(p.text),
                        );
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        widgets::text_field(ui, &mut ed.title, "Title", 160.0, p);
                        let url_w = (ui.available_width() - 150.0).max(160.0);
                        widgets::text_field(ui, &mut ed.url, "https://example.com/page", url_w, p);
                    });
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if widgets::pill_button(ui, "Save changes", Some(Icon::Check), true, true, p)
                            .clicked()
                        {
                            save = true;
                        }
                        if widgets::pill_button(ui, "Cancel", None, false, true, p).clicked() {
                            cancel = true;
                        }
                    });
                    if let Some(err) = &ed.error {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(err)
                                .size(widgets::scale_size(12.0))
                                .color(p.danger),
                        );
                    }
                });
                if save {
                    match prepare_bookmark(&ed.title, &ed.url) {
                        Ok((title, url)) => {
                            if edit_url_conflict(&settings.bookmarks, &ed.original_url, &url) {
                                ed.error =
                                    Some("A bookmark for that address already exists".to_string());
                                edit = Some(ed);
                            } else {
                                actions.push(Action::UpdateBookmark {
                                    original_url: ed.original_url,
                                    title,
                                    url,
                                });
                            }
                        }
                        Err(err) => {
                            ed.error = Some(err);
                            edit = Some(ed);
                        }
                    }
                } else if cancel {
                    edit = None;
                } else {
                    edit = Some(ed);
                }
                ui.add_space(10.0);
            }

            if settings.bookmarks.is_empty() {
                widgets::empty_state(
                    ui,
                    Icon::Bookmark,
                    "No bookmarks yet",
                    "Add one above, or press Ctrl+D on a page to save it.",
                    p,
                );
            } else {
                let mut start_edit: Option<BookmarkEdit> = None;
                ScrollArea::vertical()
                    .id_salt("bookmarks_scroll")
                    .auto_shrink([false; 2])
                    .show(ui, |ui| {
                        for (idx, bm) in settings.bookmarks.iter().enumerate() {
                            if bookmark_row(ui, idx, bm, p, actions) {
                                start_edit = Some(BookmarkEdit {
                                    original_url: bm.url.clone(),
                                    title: bm.title.clone(),
                                    url: bm.url.clone(),
                                    error: None,
                                });
                            }
                        }
                    });
                if let Some(ed) = start_edit {
                    edit = Some(ed);
                    draft.error = None;
                }
            }
        });
    });

    ui.data_mut(|d| {
        *d.get_temp_mut_or_default::<BookmarkDraft>(Id::unique(DRAFT_ID)) = draft;
        match edit {
            Some(ed) => {
                d.insert_temp(Id::unique(EDIT_ID), ed);
            }
            None => {
                d.remove::<BookmarkEdit>(Id::unique(EDIT_ID));
            }
        }
    });
}

/// Draw one bookmark row. Returns true when the edit action was requested.
fn bookmark_row(
    ui: &mut Ui,
    idx: usize,
    bm: &Bookmark,
    p: &Palette,
    actions: &mut Vec<Action>,
) -> bool {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 54.0), Sense::click());
    let hovered = response.hovered();
    let painter = ui.painter();
    if hovered || response.is_pointer_button_down_on() {
        painter.rect_filled(rect, CornerRadius::same(10), p.surface);
    }
    let fav = Rect::from_center_size(pos2(rect.left() + 24.0, rect.center().y), Vec2::splat(28.0));
    widgets::paint_favicon(painter, fav, &bm.url, &bm.title, p);

    let edit_rect = Rect::from_center_size(
        pos2(rect.right() - 54.0, rect.center().y),
        Vec2::splat(28.0),
    );
    let remove_rect = Rect::from_center_size(
        pos2(rect.right() - 20.0, rect.center().y),
        Vec2::splat(28.0),
    );
    let edit_resp = ui.interact(edit_rect, ui.scope_id().with(("edit-bookmark", idx)), Sense::click());
    let remove_resp = ui.interact(
        remove_rect,
        ui.scope_id().with(("remove-bookmark", idx)),
        Sense::click(),
    );
    if edit_resp.hovered() {
        ui.painter().rect_filled(
            edit_rect,
            CornerRadius::same(7),
            mix(p.surface, p.accent, 0.24),
        );
    }
    icons::draw(
        ui.painter(),
        Icon::Edit,
        edit_rect.shrink(8.0),
        if edit_resp.hovered() { p.accent } else { p.muted },
    );
    if remove_resp.hovered() {
        ui.painter().rect_filled(
            remove_rect,
            CornerRadius::same(7),
            mix(p.surface, p.text, 0.10),
        );
    }
    icons::draw(
        ui.painter(),
        Icon::Close,
        remove_rect.shrink(8.0),
        if remove_resp.hovered() { p.text } else { p.muted },
    );

    let text_rect = Rect::from_min_max(
        pos2(rect.left() + 52.0, rect.top()),
        pos2(edit_rect.left() - 6.0, rect.bottom()),
    );
    let clipped = painter.with_clip_rect(text_rect);
    clipped.text(
        pos2(text_rect.left(), rect.center().y - 9.0),
        Align2::LEFT_CENTER,
        widgets::truncate(&bm.title, 64),
        widgets::font(14.0),
        p.text,
    );
    clipped.text(
        pos2(text_rect.left(), rect.center().y + 9.0),
        Align2::LEFT_CENTER,
        widgets::truncate(&bm.url, 90),
        widgets::font(11.5),
        p.muted,
    );

    let edit_clicked = edit_resp.clicked();
    let remove_clicked = remove_resp.clicked();
    let _ = edit_resp.on_hover_text("Edit bookmark");
    let _ = remove_resp.on_hover_text("Remove bookmark");
    if edit_clicked {
        return true;
    }
    if remove_clicked {
        actions.push(Action::RemoveBookmark(bm.url.clone()));
        return false;
    }
    if response.clicked() {
        let open_new = ui.input(|i| i.modifiers.ctrl || i.modifiers.command);
        if open_new {
            actions.push(Action::OpenInNewTab {
                url: bm.url.clone(),
                focus: false,
            });
        } else {
            actions.push(Action::Navigate(bm.url.clone()));
        }
    } else if response.middle_clicked() {
        actions.push(Action::OpenInNewTab {
            url: bm.url.clone(),
            focus: false,
        });
    } else if response.hovered() {
        let _ = response.on_hover_text(&bm.url);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{edit_url_conflict, prepare_bookmark};
    use crate::config::Bookmark;

    fn bookmarks() -> Vec<Bookmark> {
        vec![
            Bookmark {
                title: "A".into(),
                url: "https://a.test/".into(),
            },
            Bookmark {
                title: "B".into(),
                url: "https://b.test/".into(),
            },
        ]
    }

    #[test]
    fn prepare_bookmark_normalizes_url_and_title() {
        assert_eq!(
            prepare_bookmark("  Docs ", "example.com/docs").unwrap(),
            ("Docs".to_string(), "https://example.com/docs".to_string())
        );
        assert_eq!(
            prepare_bookmark("", "https://example.com/").unwrap(),
            ("example.com".to_string(), "https://example.com/".to_string())
        );
    }

    #[test]
    fn prepare_bookmark_rejects_invalid_addresses() {
        assert!(prepare_bookmark("x", "").is_err());
        assert!(prepare_bookmark("x", "not a url").is_err());
        assert!(prepare_bookmark("x", "javascript:alert(1)").is_err());
    }

    #[test]
    fn edit_conflict_detects_other_rows_only() {
        let list = bookmarks();
        assert!(edit_url_conflict(&list, "https://a.test/", "https://b.test/"));
        assert!(!edit_url_conflict(&list, "https://a.test/", "https://a.test/"));
        assert!(!edit_url_conflict(&list, "https://a.test/", "https://c.test/"));
        assert!(!edit_url_conflict(&[], "https://a.test/", "https://b.test/"));
    }
}
