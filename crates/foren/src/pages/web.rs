use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use eframe::egui::{
    self, pos2, vec2, Align2, Color32, CornerRadius, CursorIcon, Frame, Margin, RichText, ScrollArea,
    Sense, Stroke, StrokeKind, Ui, Vec2,
};
use foren_core::css::{
    Color, CursorKind, Gradient, GradientKind, RadialExtent, RadialSpec,
};
use foren_core::layout::{
    self, FormControl, FormKind, Item, ItemTransform, PageLayout, TextMeasurer, VectorOp,
};
use foren_core::url::Url;

use crate::app::Action;
use crate::icons::Icon;
use crate::images::ImageCache;
use crate::page_input::{InputFrame, KeyboardTarget, PageInput};
use crate::theme::{self, with_alpha, Palette};
use crate::web::{
    CachedLayout, CanvasFrame, CanvasGradient, CanvasOp, CanvasTextAlign, CanvasTextBaseline,
    ClipboardRequest, LayoutBox, SessionState, TextSelection, UiEvent, WebSession,
};
use crate::widgets;

struct EguiMeasurer<'a> {
    ctx: &'a egui::Context,
}

impl TextMeasurer for EguiMeasurer<'_> {
    fn width(
        &mut self,
        text: &str,
        bold: bool,
        mono: bool,
        size: f32,
        family: Option<&str>,
    ) -> f32 {
        let font = theme::page_font(size, bold, mono, family);
        self.ctx
            .fonts_mut(|f| f.layout_no_wrap(text.to_string(), font, Color32::WHITE).size().x)
    }
}

fn color32(c: Color) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r, c.g, c.b, c.a)
}

/// Map a screen-space pointer position to CSS coordinates within the page
/// viewport, plus the current CSS scroll offset. Fixed-position hit regions use
/// `(view_x, view_y)` directly; document-relative regions add `scroll_css`.
/// Extract all well-formed `data-foren-node-id="N"` values from serialized HTML.
/// Non-digit or overflowing ids are ignored.
pub(crate) fn collect_node_ids(html: &str) -> HashSet<u32> {
    const MARKER: &str = "data-foren-node-id=\"";
    let mut ids = HashSet::new();
    let mut rest = html;
    while let Some(pos) = rest.find(MARKER) {
        let after = &rest[pos + MARKER.len()..];
        if let Some(end) = after.find('"') {
            let raw = &after[..end];
            if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(id) = raw.parse::<u32>() {
                    ids.insert(id);
                }
            }
        }
        rest = after;
    }
    ids
}

/// Track first-seen animation time for each node id in the current HTML.
/// Existing ids keep their original birth; ids no longer present are pruned.
pub(crate) fn update_node_births(
    html: &str,
    elapsed_ms: f32,
    node_births: &mut HashMap<u32, f32>,
) {
    let present = collect_node_ids(html);
    node_births.retain(|id, _| present.contains(id));
    for id in present {
        node_births.entry(id).or_insert(elapsed_ms);
    }
}

fn pointer_to_page_css(
    pos: egui::Pos2,
    viewport_clip: egui::Rect,
    scroll_offset: f32,
    zoom: f32,
) -> (f32, f32, f32) {
    let view_x = (pos.x - viewport_clip.left()) / zoom;
    let view_y = (pos.y - viewport_clip.top()) / zoom;
    let scroll_css = scroll_offset / zoom;
    (view_x, view_y, scroll_css)
}

/// Find-in-page overlay state shared with the application/chrome layer.
#[derive(Default)]
pub struct FindState {
    pub open: bool,
    pub query: String,
    /// 0-based active match index (wrapped/clamped by the page view).
    pub active: usize,
    /// Number of matches in the current layout, set by `show`.
    pub match_count: usize,
    pub focus_requested: bool,
    last_query: String,
    last_active: usize,
    pending_scroll: bool,
}

#[cfg(test)]
use crate::web::find::{find_substring_ranges, match_rect_in_text};

/// Effective screen-space clip rectangle for every layout item, accounting for
/// nested `PushClip`/`PopClip`, `PushFixed` coordinates and the viewport clip.
/// Used so selection and find highlights never bleed out of overflow-hidden
/// boxes.
fn item_screen_clips(
    items: &[Item],
    doc_origin: egui::Pos2,
    fixed_origin: egui::Pos2,
    zoom: f32,
    viewport_clip: egui::Rect,
) -> Vec<egui::Rect> {
    let mut out = Vec::with_capacity(items.len());
    let mut stack: Vec<egui::Rect> = Vec::new();
    let mut fixed_depth = 0usize;
    for item in items {
        match item {
            Item::PushFixed => fixed_depth += 1,
            Item::PopFixed => fixed_depth = fixed_depth.saturating_sub(1),
            Item::PushClip { x, y, w, h } => {
                let current = stack.last().copied().unwrap_or(viewport_clip);
                let clip = if x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite() {
                    let origin = if fixed_depth > 0 { fixed_origin } else { doc_origin };
                    let clip_rect = egui::Rect::from_min_size(
                        pos2(origin.x + x * zoom, origin.y + y * zoom),
                        vec2((w * zoom).max(0.0), (h * zoom).max(0.0)),
                    );
                    current.intersect(clip_rect)
                } else {
                    egui::Rect::NOTHING
                };
                stack.push(clip);
            }
            Item::PopClip => {
                stack.pop();
            }
            _ => {}
        }
        out.push(stack.last().copied().unwrap_or(viewport_clip));
    }
    out
}

/// Hit-test a page point against laid-out text items, returning the item index
/// and nearest character index (character positions are proportional).
fn cursor_icon_for(kind: CursorKind) -> CursorIcon {
    match kind {
        CursorKind::Pointer => CursorIcon::PointingHand,
        CursorKind::Text => CursorIcon::Text,
        CursorKind::Move => CursorIcon::AllScroll,
        CursorKind::Grab => CursorIcon::Grab,
        CursorKind::Grabbing => CursorIcon::Grabbing,
        CursorKind::NotAllowed => CursorIcon::NotAllowed,
        CursorKind::Wait => CursorIcon::Wait,
        CursorKind::Help => CursorIcon::Help,
        CursorKind::Auto | CursorKind::Default => CursorIcon::Default,
    }
}

/// Map a wheel scroll delta to a single zoom step for this frame.
/// Positive deltas zoom in, negative deltas zoom out, and tiny/non-finite
/// values are ignored.
fn wheel_zoom_action(delta_y: f32) -> Option<i8> {
    if !delta_y.is_finite() || delta_y.abs() < 1.0 {
        None
    } else if delta_y > 0.0 {
        Some(1)
    } else {
        Some(-1)
    }
}

#[cfg(test)]
fn text_position_at(
    items: &[Item],
    view_x: f32,
    view_y: f32,
    scroll_css: f32,
) -> Option<(usize, usize)> {
    if !view_x.is_finite() || !view_y.is_finite() || !scroll_css.is_finite() {
        return None;
    }
    let mut fixed_depth = 0usize;
    for (idx, item) in items.iter().enumerate() {
        match item {
            Item::PushFixed => fixed_depth += 1,
            Item::PopFixed => fixed_depth = fixed_depth.saturating_sub(1),
            Item::Text {
                x,
                y,
                text,
                width,
                size,
                ..
            } => {
                if !x.is_finite()
                    || !y.is_finite()
                    || !width.is_finite()
                    || !size.is_finite()
                    || *width <= 1.0
                    || *size <= 0.0
                {
                    continue;
                }
                let py = if fixed_depth > 0 {
                    view_y
                } else {
                    view_y + scroll_css
                };
                if view_x >= *x - 1.0
                    && view_x <= *x + *width + 1.0
                    && py >= *y
                    && py <= *y + *size * 1.4
                {
                    let chars = text.chars().count();
                    if chars == 0 {
                        continue;
                    }
                    let frac = ((view_x - *x) / *width).clamp(0.0, 1.0);
                    let ch = if view_x >= *x + *width {
                        chars
                    } else {
                        ((chars as f32 * frac).round() as usize).min(chars - 1)
                    };
                    return Some((idx, ch));
                }
            }
            _ => {}
        }
    }
    None
}

/// Transformed variant of `text_position_at`: map the pointer through
/// each item's inverse residual affine transform so selection/hit-testing on
/// rotated/scaled/skewed text uses the painted box while preserving layout
/// coordinates on the item itself.
fn text_position_at_transformed(
    items: &[Item],
    transforms: &[ItemTransform],
    view_x: f32,
    view_y: f32,
    scroll_css: f32,
) -> Option<(usize, usize)> {
    if !view_x.is_finite() || !view_y.is_finite() || !scroll_css.is_finite() {
        return None;
    }
    let mut fixed_depth = 0usize;
    for (idx, item) in items.iter().enumerate() {
        match item {
            Item::PushFixed => fixed_depth += 1,
            Item::PopFixed => fixed_depth = fixed_depth.saturating_sub(1),
            Item::Text {
                x,
                y,
                text,
                width,
                size,
                ..
            } => {
                if !x.is_finite()
                    || !y.is_finite()
                    || !width.is_finite()
                    || !size.is_finite()
                    || *width <= 1.0
                    || *size <= 0.0
                {
                    continue;
                }
                let t = transforms
                    .get(idx)
                    .copied()
                    .filter(|t| t.is_finite())
                    .unwrap_or(ItemTransform::IDENTITY);
                let Some(inv) = t.inverse() else {
                    continue;
                };
                let (fx, fy) = if fixed_depth > 0 {
                    (view_x, view_y)
                } else {
                    (view_x, view_y + scroll_css)
                };
                let (qx, qy) = inv.apply_point(fx, fy);
                if !qx.is_finite() || !qy.is_finite() {
                    continue;
                }
                if qx >= *x - 1.0
                    && qx <= *x + *width + 1.0
                    && qy >= *y
                    && qy <= *y + *size * 1.4
                {
                    let chars = text.chars().count();
                    if chars == 0 {
                        continue;
                    }
                    let frac = ((qx - *x) / *width).clamp(0.0, 1.0);
                    let ch = if qx >= *x + *width {
                        chars
                    } else {
                        ((chars as f32 * frac).round() as usize).min(chars - 1)
                    };
                    return Some((idx, ch));
                }
            }
            _ => {}
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FormInputFlags {
    password: bool,
    multiline: bool,
}

fn form_input_flags(kind: &FormKind) -> Option<FormInputFlags> {
    match kind {
        FormKind::Text
        | FormKind::Search
        | FormKind::Email
        | FormKind::Url
        | FormKind::Tel
        | FormKind::Number => Some(FormInputFlags {
            password: false,
            multiline: false,
        }),
        FormKind::Password => Some(FormInputFlags {
            password: true,
            multiline: false,
        }),
        FormKind::TextArea => Some(FormInputFlags {
            password: false,
            multiline: true,
        }),
        FormKind::Select
        | FormKind::Checkbox
        | FormKind::Radio
        | FormKind::Button
        | FormKind::Submit
        | FormKind::Reset => None,
    }
}

const SELECT_POPUP_ROW_HEIGHT: f32 = 22.0;

#[derive(Clone, Copy, Debug, PartialEq)]
struct SelectPopup {
    node_id: u32,
    popup_rect: egui::Rect,
    highlight: usize,
    reveal_highlight: bool,
}

fn form_edit_id(tab_id: u64, node_id: u32) -> egui::Id {
    egui::Id::unique(("foren-form-input-edit", tab_id, node_id))
}

fn select_popup_id(tab_id: u64) -> egui::Id {
    egui::Id::unique(("foren-select-popup", tab_id))
}

fn form_control_screen_rect(
    control: &FormControl,
    zoom: f32,
    page_origin: egui::Pos2,
    viewport_clip: egui::Rect,
) -> Option<egui::Rect> {
    if !zoom.is_finite()
        || zoom <= 0.0
        || !control.x.is_finite()
        || !control.y.is_finite()
        || !control.w.is_finite()
        || !control.h.is_finite()
        || control.w <= 0.0
        || control.h <= 0.0
    {
        return None;
    }
    let origin = if control.fixed {
        viewport_clip.min
    } else {
        page_origin
    };
    let rect = egui::Rect::from_min_size(
        pos2(
            origin.x + control.x * zoom,
            origin.y + control.y * zoom,
        ),
        vec2(control.w * zoom, control.h * zoom),
    );
    if !rect.min.x.is_finite()
        || !rect.min.y.is_finite()
        || !rect.max.x.is_finite()
        || !rect.max.y.is_finite()
        || rect.width() <= 0.0
        || rect.height() <= 0.0
    {
        return None;
    }
    Some(rect)
}

fn select_popup_rect(
    anchor_rect: egui::Rect,
    option_count: usize,
    row_height: f32,
    viewport_clip: egui::Rect,
) -> egui::Rect {
    let row_h = if row_height.is_finite() && row_height > 0.0 {
        row_height
    } else {
        SELECT_POPUP_ROW_HEIGHT
    };
    let vp_w = if viewport_clip.width().is_finite() {
        viewport_clip.width().max(1.0)
    } else {
        1.0
    };
    let vp_h = if viewport_clip.height().is_finite() {
        viewport_clip.height().max(1.0)
    } else {
        1.0
    };
    let anchor_w = if anchor_rect.width().is_finite() {
        anchor_rect.width()
    } else {
        40.0
    };
    let width = anchor_w.max(40.0).min(vp_w);
    let rows = option_count.clamp(1, 1000) as f32;
    let height = (rows * row_h + 8.0).min(vp_h).max(1.0);
    let anchor_left = if anchor_rect.left().is_finite() {
        anchor_rect.left()
    } else {
        viewport_clip.min.x
    };
    let anchor_top = if anchor_rect.top().is_finite() {
        anchor_rect.top()
    } else {
        viewport_clip.min.y
    };
    let anchor_bottom = if anchor_rect.bottom().is_finite() {
        anchor_rect.bottom()
    } else {
        anchor_top
    };
    let max_x = (viewport_clip.max.x - width).max(viewport_clip.min.x);
    let x = anchor_left.clamp(viewport_clip.min.x, max_x);
    let below = anchor_bottom + 2.0;
    let y = if below + height <= viewport_clip.max.y {
        below
    } else {
        (anchor_top - height - 2.0).max(viewport_clip.min.y)
    };
    let max_y = (viewport_clip.max.y - height).max(viewport_clip.min.y);
    let y = y.clamp(viewport_clip.min.y, max_y);
    egui::Rect::from_min_size(pos2(x, y), vec2(width, height))
}

#[allow(clippy::too_many_arguments)]
fn render_select_popup(
    ctx: &egui::Context,
    tab_id: u64,
    zoom: f32,
    layout: &PageLayout,
    viewport_clip: Option<egui::Rect>,
    page_origin: Option<egui::Pos2>,
    send_ui: &dyn Fn(UiEvent),
) {
    let key = select_popup_id(tab_id);
    let Some(mut popup) = ctx.data(|d| d.get_temp::<SelectPopup>(key)) else {
        return;
    };
    let Some(control) = layout
        .form_controls
        .iter()
        .find(|control| control.node_id == popup.node_id)
    else {
        ctx.data_mut(|d| d.remove::<SelectPopup>(key));
        return;
    };
    if control.disabled || control.kind != FormKind::Select || control.options.is_empty() {
        ctx.data_mut(|d| d.remove::<SelectPopup>(key));
        return;
    }
    let (Some(viewport_clip), Some(page_origin)) = (viewport_clip, page_origin) else {
        return;
    };
    let Some(anchor_rect) =
        form_control_screen_rect(control, zoom, page_origin, viewport_clip)
    else {
        ctx.data_mut(|d| d.remove::<SelectPopup>(key));
        return;
    };
    let popup_rect = select_popup_rect(
        anchor_rect,
        control.options.len(),
        SELECT_POPUP_ROW_HEIGHT,
        viewport_clip,
    );
    let options = &control.options;
    let last = options.len() - 1;
    let start = popup.highlight.min(last);
    let enabled = |idx: &usize| !options[*idx].disabled;
    let (move_to, activate, escape) = ctx.input(|i| {
        let next = if i.key_pressed(egui::Key::Home) {
            (0..=last).find(enabled)
        } else if i.key_pressed(egui::Key::End) {
            (0..=last).rev().find(enabled)
        } else if i.key_pressed(egui::Key::ArrowUp) {
            (0..start).rev().find(enabled)
        } else if i.key_pressed(egui::Key::ArrowDown) {
            (start + 1..=last).find(enabled)
        } else {
            None
        };
        let activate = i.key_pressed(egui::Key::Enter) || i.key_pressed(egui::Key::Space);
        let escape = i.key_pressed(egui::Key::Escape)
            || i.key_pressed(egui::Key::Tab)
            || (i.pointer.any_pressed()
                && i.pointer
                    .interact_pos()
                    .is_some_and(|p| !popup.popup_rect.contains(p) && !anchor_rect.contains(p)));
        (next, activate, escape)
    });
    if escape {
        ctx.data_mut(|d| d.remove::<SelectPopup>(key));
        ctx.request_repaint();
        return;
    }
    popup.highlight = move_to.unwrap_or(start);
    let mut chosen = activate.then_some(popup.highlight);
    let area_id = egui::Id::unique(("foren-select-popup-area", tab_id, popup.node_id));
    let result = egui::Area::new(area_id)
        .order(egui::Order::Foreground)
        .fixed_pos(popup_rect.min)
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style())
                .inner_margin(4)
                .show(ui, |ui| {
                    let width = (popup_rect.width() - 8.0).max(1.0);
                    let height = (popup_rect.height() - 8.0).max(1.0);
                    ui.set_width(width);
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let row_height = SELECT_POPUP_ROW_HEIGHT;
                    let mut area = ScrollArea::vertical().id_salt(area_id).max_height(height);
                    if popup.reveal_highlight || move_to.is_some() {
                        let top = (popup.highlight as f32 + 0.5) * row_height - height / 2.0;
                        area = area.vertical_scroll_offset(top.max(0.0));
                    }
                    area.show_rows(ui, row_height, options.len(), |ui, rows| {
                        for idx in rows {
                            let option = &options[idx];
                            let mut checked = option.selected;
                            let response = ui
                                .add_enabled_ui(!option.disabled, |ui| {
                                    let size = [ui.available_width(), row_height];
                                    if control.multiple {
                                        ui.add_sized(
                                            size,
                                            egui::Checkbox::new(&mut checked, &option.label),
                                        )
                                    } else {
                                        ui.add_sized(
                                            size,
                                            egui::Button::selectable(checked, &option.label)
                                                .truncate(),
                                        )
                                    }
                                })
                                .inner;
                            if response.clicked() {
                                chosen = Some(idx);
                                popup.highlight = idx;
                            }
                            if idx == popup.highlight && !option.disabled {
                                ui.painter().rect_stroke(
                                    response.rect,
                                    3.0,
                                    Stroke::new(1.0, ui.visuals().selection.stroke.color),
                                    StrokeKind::Inside,
                                );
                            }
                        }
                    });
                });
        });
    if let Some(idx) = chosen.filter(|idx| enabled(idx)) {
        if let Some(option_id) = options[idx].node_id {
            send_ui(UiEvent::SelectOption {
                node_id: popup.node_id,
                option_id,
            });
            ctx.request_repaint();
        }
        if !control.multiple {
            ctx.data_mut(|d| d.remove::<SelectPopup>(key));
            return;
        }
    }
    popup.popup_rect = result.response.rect;
    popup.reveal_highlight = false;
    ctx.data_mut(|d| d.insert_temp(key, popup));
}

#[allow(clippy::too_many_arguments)]
fn render_form_input_overlay(
    ui: &mut Ui,
    tab_id: u64,
    zoom: f32,
    layout: &PageLayout,
    viewport_clip: Option<egui::Rect>,
    page_origin: Option<egui::Pos2>,
    focused_control: &mut Option<u32>,
    input_buffer: &mut Option<(u32, String)>,
    request_focus: bool,
    send_ui: &dyn Fn(UiEvent),
) {
    let Some(node_id) = *focused_control else {
        return;
    };
    let Some(control) = layout
        .form_controls
        .iter()
        .find(|control| control.node_id == node_id)
    else {
        *focused_control = None;
        *input_buffer = None;
        return;
    };
    let Some(flags) = form_input_flags(&control.kind) else {
        *focused_control = None;
        *input_buffer = None;
        return;
    };
    if control.disabled || control.read_only {
        *focused_control = None;
        *input_buffer = None;
        return;
    }
    if !matches!(input_buffer.as_ref(), Some((id, _)) if *id == node_id) {
        *input_buffer = Some((node_id, control.value.clone()));
    }
    let (Some(viewport_clip), Some(page_origin)) = (viewport_clip, page_origin) else {
        return;
    };
    let Some(screen_rect) = form_control_screen_rect(control, zoom, page_origin, viewport_clip)
        .filter(|rect| viewport_clip.intersects(*rect))
    else {
        return;
    };
    let (left, top) = control.content_offset;
    let (width, height) = control.content_size;
    let content = egui::Rect::from_min_size(
        screen_rect.min + vec2(left, top) * zoom,
        vec2(width, height) * zoom,
    );
    let clip = content.intersect(screen_rect).intersect(viewport_clip);
    if !clip.is_positive() || !content.is_finite() {
        return;
    }
    let Some((buffer_id, mut buffer)) = input_buffer.take() else {
        return;
    };
    if buffer_id != node_id {
        buffer = control.value.clone();
    }
    let font_size = (control.font_size * zoom).max(6.0);
    let font = theme::page_font(
        font_size,
        control.font_bold,
        control.font_mono,
        control.font_family.as_deref(),
    );
    let text_color = color32(control.text_color);
    let edit_id = form_edit_id(tab_id, node_id);
    // Keep the editor in the page layer. A floating Area can shift partially
    // scrolled fields back on screen and paint over the browser toolbar.
    let mut field = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(edit_id)
            .max_rect(content)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    field.set_clip_rect(clip);
    // On the activating click the display list has already painted the
    // unfocused value. Lay out the editor for hit testing, then paint next frame.
    if request_focus {
        field.set_opacity(0.0);
    }
    field.spacing_mut().interact_size = Vec2::ZERO;
    let mut edit = if flags.multiline {
        egui::TextEdit::multiline(&mut buffer)
            .desired_rows(1)
            .align(Align2::LEFT_TOP)
    } else {
        // A cancelled submit should leave the editor ready for typing.
        egui::TextEdit::singleline(&mut buffer)
            .align(Align2::LEFT_CENTER)
            .return_key(None)
    };
    if flags.password {
        edit = edit.password(true);
    }
    if let Some(limit) = control.max_length {
        edit = edit.char_limit(limit);
    }
    let edit = edit
        .id(edit_id)
        .font(font)
        .text_color(text_color)
        .hint_text(RichText::new(&control.placeholder).color(text_color.gamma_multiply(0.45)))
        .desired_width(content.width())
        .min_size(content.size())
        .frame(Frame::NONE);
    let mut output = if flags.multiline {
        ScrollArea::vertical()
            .id_salt(edit_id)
            .max_height(content.height())
            .auto_shrink([false; 2])
            .show(&mut field, |ui| edit.show(ui))
            .inner
    } else {
        edit.show(&mut field)
    };
    let response = output.response.response;
    if request_focus {
        // The editor was created on mouse-up, so it never received the press.
        // Use the actual shaped text for the first click, including wrapped lines.
        if let Some(pos) = ui.input(|i| i.pointer.interact_pos()) {
            let cursor = output.galley.cursor_from_pos(pos - output.galley_pos);
            output
                .state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::one(cursor)));
            output.state.store(ui.ctx(), edit_id);
        }
    }
    if request_focus
        || (!response.has_focus()
            && !response.lost_focus()
            && ui.memory(|m| m.focused().is_none()))
    {
        response.request_focus();
    }
    let changed = response.changed();
    let lost = response.lost_focus();
    let enter = !flags.multiline
        && (response.has_focus() || lost)
        && ui.input(|i| i.key_pressed(egui::Key::Enter));
    let escape = response.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape));
    if changed {
        send_ui(UiEvent::InputValue {
            node_id,
            value: buffer.clone(),
            commit: false,
        });
        ui.ctx().request_repaint();
    }
    if enter {
        send_ui(UiEvent::SubmitForm { node_id });
        ui.ctx().request_repaint();
    }
    if lost || escape {
        send_ui(UiEvent::FinishEditing { node_id });
        ui.ctx().request_repaint();
        *focused_control = None;
        *input_buffer = None;
    } else {
        *input_buffer = Some((node_id, buffer));
    }
}

/// Inclusive character bounds of the word (`alphanumeric` or `_`) containing
/// `char_idx`. Non-word characters and the end-of-text position select only
/// themselves `(idx, idx)`. `char_idx` is clamped to the text's char count.
fn word_bounds(text: &str, char_idx: usize) -> (usize, usize) {
    let chars: Vec<char> = text.chars().collect();
    let idx = char_idx.min(chars.len());
    if idx >= chars.len() {
        return (idx, idx);
    }
    let is_word = |ch: char| ch.is_alphanumeric() || ch == '_';
    if !is_word(chars[idx]) {
        return (idx, idx);
    }
    let mut start = idx;
    while start > 0 && is_word(chars[start - 1]) {
        start -= 1;
    }
    let mut end = idx;
    while end + 1 < chars.len() && is_word(chars[end + 1]) {
        end += 1;
    }
    (start, end)
}

/// Whole-item bounds for triple-click selection, returned as an exclusive
/// char range `(0, chars_len)`.
fn line_bounds_for_item(text: &str, _char_idx: usize) -> (usize, usize) {
    (0, text.chars().count())
}

/// First/last text item indices and the last item's char count for Ctrl+A.
fn select_all_range(items: &[Item]) -> Option<(usize, usize, usize)> {
    let mut first: Option<usize> = None;
    let mut last: Option<(usize, usize)> = None;
    for (idx, item) in items.iter().enumerate() {
        if let Item::Text { text, .. } = item {
            if first.is_none() {
                first = Some(idx);
            }
            last = Some((idx, text.chars().count()));
        }
    }
    first.zip(last).map(|(first, (last_idx, last_len))| {
        (first, last_idx, last_len)
    })
}

fn update_text_selection(
    ui: &mut Ui,
    keyboard: KeyboardTarget,
    input: &mut PageInput,
    selection: &mut Option<TextSelection>,
    items: &[Item],
    pointer: Option<egui::Pos2>,
    position_at: impl FnOnce(egui::Pos2) -> Option<(usize, usize)>,
) {
    let (pressed, dragging, double, triple, shift) = ui.input(|i| {
        let p = &i.pointer;
        (
            p.primary_pressed(),
            (p.primary_down() || p.primary_released()) && p.is_decidedly_dragging(),
            p.button_double_clicked(egui::PointerButton::Primary),
            p.button_triple_clicked(egui::PointerButton::Primary),
            i.modifiers.shift,
        )
    });
    // Avoid scanning all text on ordinary mouse moves and idle frames.
    if pressed || dragging || double || triple {
        let hit = pointer.and_then(position_at);
        if pressed {
            if pointer.is_none() {
                input.text_anchor = None;
            } else if shift {
                if let Some(sel) = selection {
                    input.text_anchor = Some((sel.anchor_item, sel.anchor_char));
                }
            } else {
                input.text_anchor = hit;
                *selection = None;
            }
        }
        if let Some((idx, ch)) = hit {
            if (pressed && shift) || dragging {
                if let Some((anchor_item, anchor_char)) = input.text_anchor {
                    *selection = ((anchor_item, anchor_char) != (idx, ch)).then_some(TextSelection {
                        anchor_item,
                        anchor_char,
                        focus_item: idx,
                        focus_char: ch,
                    });
                }
            } else if (double || triple) && !shift {
                if let Some(Item::Text { text, .. }) = items.get(idx) {
                    let (start, end) = if double {
                        word_bounds(text, ch)
                    } else {
                        let (start, end) = line_bounds_for_item(text, ch);
                        (start, end.saturating_sub(1))
                    };
                    *selection = Some(TextSelection {
                        anchor_item: idx,
                        anchor_char: start,
                        focus_item: idx,
                        focus_char: end,
                    });
                }
            }
        }
    }

    if keyboard != KeyboardTarget::Page {
        return;
    }
    if ui.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, egui::Key::A)) {
        *selection = select_all_range(items).map(|(first, last, len)| TextSelection {
            anchor_item: first,
            anchor_char: 0,
            focus_item: last,
            focus_char: len.saturating_sub(1),
        });
    }
    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        *selection = None;
        input.text_anchor = None;
    }
    if let Some(sel) = selection {
        // eframe can supply a platform Copy event instead of a key press.
        if ui.input_mut(|i| {
            i.consume_key(egui::Modifiers::CTRL, egui::Key::C)
                || i.events.iter().any(|e| matches!(e, egui::Event::Copy))
        }) {
            let text = selected_text(items, sel);
            if !text.is_empty() {
                ui.ctx().copy_text(text);
            }
        }
    }
}

fn normalized_selection(sel: &TextSelection) -> (usize, usize, usize, usize) {
    let anchor = (sel.anchor_item, sel.anchor_char);
    let focus = (sel.focus_item, sel.focus_char);
    if anchor <= focus {
        (anchor.0, anchor.1, focus.0, focus.1)
    } else {
        (focus.0, focus.1, anchor.0, anchor.1)
    }
}

/// Extract selected text from text items, preserving line breaks and adding a
/// space between same-line segments separated by a visible gap.
fn selected_text(items: &[Item], sel: &TextSelection) -> String {
    let (start_item, start_char, end_item, end_char) = normalized_selection(sel);
    if start_item >= items.len() || end_item >= items.len() || start_item > end_item {
        return String::new();
    }
    let mut out = String::new();
    let mut prev: Option<(f32, f32, f32)> = None;
    for (idx, item) in items.iter().enumerate().take(end_item + 1).skip(start_item) {
        let Item::Text {
            x,
            y,
            text,
            width,
            size,
            ..
        } = item
        else {
            continue;
        };
        if !x.is_finite()
            || !y.is_finite()
            || !width.is_finite()
            || !size.is_finite()
            || *width < 0.0
        {
            continue;
        }
        let chars: Vec<char> = text.chars().collect();
        let total = chars.len();
        if total == 0 {
            continue;
        }
        let lo = if idx == start_item {
            start_char.min(total)
        } else {
            0
        };
        let hi_excl = if idx == end_item {
            end_char.saturating_add(1).min(total)
        } else {
            total
        };
        if hi_excl <= lo {
            continue;
        }
        let piece: String = chars[lo..hi_excl].iter().collect();
        let piece_start_x = *x + *width * (lo as f32 / total as f32);
        let piece_end_x = *x + *width * (hi_excl as f32 / total as f32);
        if let Some((prev_y, prev_size, prev_end_x)) = prev {
            if (*y - prev_y).abs() > size.max(prev_size) * 0.5 {
                out.push('\n');
            } else if piece_start_x - prev_end_x > 0.5 {
                out.push(' ');
            }
        }
        out.push_str(&piece);
        prev = Some((*y, *size, piece_end_x));
    }
    out
}

/// Rectangles covering the selected character spans of text items:
/// `(item_index, x, y, w, h, fixed)`.
fn selection_rects(
    items: &[Item],
    sel: &TextSelection,
) -> Vec<(usize, f32, f32, f32, f32, bool)> {
    let (start_item, start_char, end_item, end_char) = normalized_selection(sel);
    if start_item >= items.len() || end_item >= items.len() || start_item > end_item {
        return Vec::new();
    }
    let mut rects = Vec::new();
    let mut fixed_depth = 0usize;
    for (idx, item) in items.iter().enumerate() {
        match item {
            Item::PushFixed => fixed_depth += 1,
            Item::PopFixed => fixed_depth = fixed_depth.saturating_sub(1),
            Item::Text {
                x,
                y,
                text,
                width,
                size,
                ..
            } if idx >= start_item && idx <= end_item => {
                if !x.is_finite()
                    || !y.is_finite()
                    || !width.is_finite()
                    || !size.is_finite()
                    || *width <= 0.0
                    || *size <= 0.0
                {
                    continue;
                }
                let total = text.chars().count();
                if total == 0 {
                    continue;
                }
                let lo = if idx == start_item {
                    start_char.min(total)
                } else {
                    0
                };
                let hi_excl = if idx == end_item {
                    end_char.saturating_add(1).min(total)
                } else {
                    total
                };
                if hi_excl <= lo {
                    continue;
                }
                let x0 = *x + *width * (lo as f32 / total as f32);
                let x1 = *x + *width * (hi_excl as f32 / total as f32);
                let w = x1 - x0;
                let h = *size * 1.25;
                if !x0.is_finite()
                    || !w.is_finite()
                    || !h.is_finite()
                    || w <= 0.0
                    || h <= 0.0
                {
                    continue;
                }
                rects.push((idx, x0, *y, w, h, fixed_depth > 0));
            }
            _ => {}
        }
    }
    rects
}

fn host_of(url: &str) -> String {
    Url::parse(url)
        .map(|u| {
            if u.host.is_empty() {
                url.to_string()
            } else {
                u.host
            }
        })
        .unwrap_or_else(|_| url.to_string())
}

/// Keep the prompt outside the page's scrolling, painting and input regions.
/// Return true while the permission controls own keyboard input.
pub(crate) fn clipboard_ui(
    ui: &mut Ui,
    p: &Palette,
    session: &mut WebSession,
    browser_keyboard: bool,
    read: impl FnOnce() -> Option<String>,
) -> bool {
    use std::time::Duration;

    let Some((request, since)) = &session.clipboard_request else {
        return false;
    };
    let elapsed = since.elapsed();
    let timeout = Duration::from_secs(30);
    if browser_keyboard || !ui.input(|i| i.focused) || elapsed >= timeout {
        session.deny_clipboard();
        return false;
    }
    if matches!(request, ClipboardRequest::Write(_)) {
        session.resolve_clipboard(true, || None, |text| ui.ctx().copy_text(text));
        return false;
    }

    // Display the document origin, never a title, credentials or a page's <base>.
    let Some(url) = Url::parse(&session.url)
        .ok()
        .filter(|url| matches!(url.scheme.as_str(), "http" | "https") && !url.host.is_empty())
    else {
        session.deny_clipboard();
        return false;
    };
    let origin = format!("{}://{}", url.scheme, url.host_header());
    // A rapid second click on the original page must not approve a new prompt.
    let delay = Duration::from_millis(450).saturating_sub(elapsed);
    ui.ctx().request_repaint_after(timeout - elapsed);
    if !delay.is_zero() {
        ui.ctx().request_repaint_after(delay);
    }
    let mut decision = None;
    Frame::new()
        .fill(p.surface)
        .stroke(Stroke::new(1.0, p.border))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                let (icon, _) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
                crate::icons::draw(ui.painter(), Icon::Shield, icon, p.accent);
                let question = format!("Allow {origin} to read your clipboard text?");
                ui.label(RichText::new(question).color(p.text));
                if ui.button("Block").clicked() {
                    decision = Some(false);
                }
                if ui
                    .add_enabled(delay.is_zero(), egui::Button::new("Allow once"))
                    .clicked()
                {
                    decision = Some(true);
                }
            });
        });
    if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        decision = Some(false);
    }
    if let Some(allow) = decision {
        session.resolve_clipboard(allow, read, |_| {});
        ui.ctx().request_repaint();
    }
    ui.add_space(-ui.spacing().item_spacing.y);
    ui.shrink_clip_rect(ui.available_rect_before_wrap());
    true
}

#[allow(clippy::too_many_arguments)]
pub fn show(
    ui: &mut Ui,
    tab_id: u64,
    session: &mut WebSession,
    zoom: f32,
    p: &Palette,
    images: &mut ImageCache,
    hovered_link: &mut Option<String>,
    actions: &mut Vec<Action>,
    find: &mut FindState,
    browser_keyboard: bool,
) {
    let prompt = clipboard_ui(ui, p, session, browser_keyboard, || {
        arboard::Clipboard::new().ok()?.get_text().ok()
    });
    let browser_keyboard = browser_keyboard || prompt;
    let event_tx = session.event_sender();
    let send_ui = |event: UiEvent| {
        if let Some(tx) = &event_tx {
            let _ = tx.send(event);
        }
    };
    let WebSession {
        url,
        state,
        layout_cache,
        scroll_offset,
        requested_scroll,
        requested_fragment,
        target_node,
        canvas_frames,
        last_scroll_sent,
        last_viewport_sent,
        input,
        node_births,
        hovered_node,
        selection,
        dom_focus,
        focus_changed,
        focused_control,
        input_buffer,
        last_boxes_hash,
        anim_start,
        ..
    } = session;

    match state {
        SessionState::Loading => {
            find.match_count = 0;
            find.last_query.clear();
            find.last_active = 0;
            find.pending_scroll = false;
            loading_view(ui, p, url);
        }
        SessionState::Failed(msg) => {
            find.match_count = 0;
            find.last_query.clear();
            find.last_active = 0;
            find.pending_scroll = false;
            error_view(ui, p, url, msg, actions);
        }
        SessionState::Ready(page) => {
            let zoom = zoom.clamp(0.5, 2.5);
            let base_url = Url::parse(&page.base_url).ok();
            let html = &page.html;
            // Page-load generation for cached WebGL canvas textures. `anim_start`
            // resets on every Loaded page and is preserved across same-page DOM
            // updates, so reusing the same canvas index after navigating to a
            // new page never reuses the previous page's GPU texture.
            let canvas_generation =
                canvas_page_generation(ui.ctx(), tab_id, url.as_str(), *anim_start);
            let viewport_h_pts = ui.available_height().max(1.0);
            let viewport_h_css = (viewport_h_pts / zoom).max(120.0);
            let avail_w_outer = ui.available_width();
            let css_width_outer = (avail_w_outer / zoom).max(120.0);

            let interaction = foren_core::interaction::InteractionState {
                hovered: *hovered_node,
                active: input.active_node,
                focused: *dom_focus,
                pointer_focus: input.pointer_focus,
                target: *target_node,
            };
            // Layout at the outer width first so we can tell whether the page produced
            // anything visible before deciding to show it or a notice.
            if let Err(msg) = ensure_layout(
                ui.ctx(),
                layout_cache,
                html,
                &mut page.styles,
                base_url.as_ref(),
                css_width_outer,
                viewport_h_css,
                zoom,
                *anim_start,
                node_births,
                interaction,
                last_boxes_hash,
                *scroll_offset / zoom,
                &send_ui,
            ) {
                error_view(ui, p, url, &msg, actions);
                return;
            }
            let page_bg = layout_cache.as_ref().unwrap().layout.background;
            ui.painter().rect_filled(
                ui.max_rect(),
                CornerRadius::same(0),
                color32(page_bg),
            );

            let select_open = ui.ctx().data(|d| d.get_temp::<SelectPopup>(select_popup_id(tab_id)).is_some());
            let browser_owns_keys = browser_keyboard || select_open || !ui.input(|i| i.focused);
            if browser_keyboard || select_open {
                // End an existing editor before it can process text intended
                // for a newly focused toolbar widget in this same frame.
                if let Some(node_id) = focused_control.take() {
                    ui.memory_mut(|m| m.surrender_focus(form_edit_id(tab_id, node_id)));
                    *input_buffer = None;
                    send_ui(UiEvent::FinishEditing { node_id });
                }
            }
            // Follow page focus (label clicks, Tab, scripts) without taking
            // keyboard focus away from the address bar, browser menus or Find.
            if std::mem::take(focus_changed) && !browser_owns_keys {
                let edit_id = focused_control.map(|id| form_edit_id(tab_id, id));
                if ui.memory(|m| m.focused().is_none() || m.focused() == edit_id) {
                    let controls = &layout_cache.as_ref().unwrap().layout.form_controls;
                    let next = controls.iter().find(|c| {
                        Some(c.node_id) == *dom_focus
                            && !c.disabled
                            && !c.read_only
                            && form_input_flags(&c.kind).is_some()
                    });
                    if next.map(|c| c.node_id) != *focused_control {
                        if let Some(id) = edit_id {
                            ui.memory_mut(|m| m.surrender_focus(id));
                        }
                        *focused_control = next.map(|c| c.node_id);
                        *input_buffer = next.map(|c| (c.node_id, c.value.clone()));
                        if let Some(control) = next {
                            ui.memory_mut(|m| {
                                m.request_focus(form_edit_id(tab_id, control.node_id))
                            });
                        }
                        ui.ctx().request_repaint();
                    }
                }
            }
            let keyboard = if browser_owns_keys {
                KeyboardTarget::Browser
            } else {
                let edit_id = focused_control.map(|id| form_edit_id(tab_id, id));
                match ui.memory(|m| m.focused()) {
                    Some(id) if Some(id) == edit_id => KeyboardTarget::Editor,
                    Some(_) => KeyboardTarget::Browser,
                    None => KeyboardTarget::Page,
                }
            };
            if keyboard != KeyboardTarget::Browser
                && (dom_focus.is_some() || focused_control.is_some())
                && ui.input(|i| i.key_pressed(egui::Key::Tab))
            {
                // Leave Tab in the event stream for native or DOM navigation.
                ui.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
            }
            let max_scroll =
                (layout_cache.as_ref().unwrap().layout.height * zoom - viewport_h_pts).max(0.0);
            if !page.scripts_pending {
                if let Some(hash) = requested_fragment.take() {
                    let layout = &layout_cache.as_ref().unwrap().layout;
                    if let Some(id) = *target_node {
                        if let Some(b) = layout.node_boxes.iter().find(|b| b.node_id == id) {
                            if !b.fixed {
                                *scroll_offset = (b.y * zoom).clamp(0.0, max_scroll);
                            }
                        }
                        // A disclosure that opens asynchronously sends a fresh
                        // scroll request with its updated HTML. Hidden anchors
                        // must not keep scheduling jumps on unrelated frames.
                    } else if hash.is_empty() || foren_core::url::percent_decode_lossy(&hash).eq_ignore_ascii_case("top") {
                        *scroll_offset = 0.0;
                    }
                }
            }
            if let Some(y) = requested_scroll.take() {
                *scroll_offset = (y * zoom).clamp(0.0, max_scroll);
                // Send back the actual position even when clamping kept it unchanged.
                *last_scroll_sent = None;
            }

            // Pages with a worker handle keyboard defaults after dispatching keydown.
            if keyboard == KeyboardTarget::Page && event_tx.is_none() {
                let (page_down, page_up, line_down, line_up, home, end, space) =
                    ui.input(|i| {
                        (
                            i.key_pressed(egui::Key::PageDown),
                            i.key_pressed(egui::Key::PageUp),
                            i.key_pressed(egui::Key::ArrowDown),
                            i.key_pressed(egui::Key::ArrowUp),
                            i.key_pressed(egui::Key::Home),
                            i.key_pressed(egui::Key::End),
                            i.key_pressed(egui::Key::Space),
                        )
                    });
                if page_down || page_up || line_down || line_up || home || end || space {
                    let mut target = *scroll_offset;
                    if home {
                        target = 0.0;
                    } else if end {
                        target = max_scroll;
                    }
                    if page_down || space {
                        target += viewport_h_pts * 0.85;
                    }
                    if page_up {
                        target -= viewport_h_pts * 0.85;
                    }
                    if line_down {
                        target += 48.0;
                    }
                    if line_up {
                        target -= 48.0;
                    }
                    *scroll_offset = target.clamp(0.0, max_scroll);
                }
            }

            let area = ScrollArea::vertical()
                .id_salt(("web-scroll", tab_id))
                .auto_shrink([false; 2])
                .vertical_scroll_offset(*scroll_offset);
            let mut actual_css_width = css_width_outer;
            let mut hover_viewport_clip: Option<egui::Rect> = None;
            let mut hover_pointer_pos: Option<egui::Pos2> = None;
            let mut pointer_over_link = false;
            let mut page_scroll_target: Option<f32> = None;
            let mut text_control_clicked = false;
            let mut overlay_viewport_clip: Option<egui::Rect> = None;
            let mut overlay_page_origin: Option<egui::Pos2> = None;
            let output = area.show(ui, |ui| {
                let avail_w = ui.available_width();
                let css_width = (avail_w / zoom).max(120.0);
                actual_css_width = css_width;
                if ensure_layout(
                    ui.ctx(),
                    layout_cache,
                    html,
                    &mut page.styles,
                    base_url.as_ref(),
                    css_width,
                    viewport_h_css,
                    zoom,
                    *anim_start,
                    node_births,
                    interaction,
                    last_boxes_hash,
                    *scroll_offset / zoom,
                    &send_ui,
                )
                .is_err()
                {
                    return;
                }
                let cached = layout_cache.as_mut().unwrap();
                let layout = &cached.layout;
                let height = (layout.height * zoom).max(1.0);
                let (rect, _) = ui.allocate_exact_size(vec2(avail_w, height), Sense::hover());
                let painter = ui.painter_at(rect);
                let ctx = ui.ctx().clone();
                let viewport_clip = ui.clip_rect();
                overlay_viewport_clip = Some(viewport_clip);
                overlay_page_origin = Some(rect.min);
                let mut popup = ui.ctx().data(|d| {
                    d.get_temp::<SelectPopup>(select_popup_id(tab_id))
                        .map(|p| p.popup_rect)
                });
                let hover = ui.input(|i| i.pointer.hover_pos());
                if let Some(pos) = hover.filter(|pos| viewport_clip.contains(*pos)) {
                    // Ignore floating browser menus, suggestions and the Find bar.
                    if ui
                        .ctx()
                        .layer_id_at(pos)
                        .is_some_and(|layer| layer.order == egui::Order::Foreground)
                    {
                        popup = Some(viewport_clip);
                    }
                }
                let page_pointer = hover.filter(|pos| {
                    viewport_clip.contains(*pos) && !popup.is_some_and(|r| r.contains(*pos))
                });
                {
                    let number = ui.ctx().cumulative_frame_nr();
                    let scroll_css = (viewport_clip.top() - rect.top()) / zoom;
                    ui.input(|i| {
                        input.forward(
                            InputFrame {
                                number,
                                events: &i.events,
                                modifiers: i.modifiers,
                                hover,
                                viewport: viewport_clip,
                                popup,
                                zoom,
                                keyboard,
                            },
                            |x, y| layout.hit_test(x, y, scroll_css),
                            |event| {
                                if event_tx.is_some() {
                                    send_ui(event);
                                } else {
                                    static_page_input(
                                        event, layout, base_url.as_ref(), dom_focus, actions,
                                    );
                                }
                            },
                        );
                    });
                    if interaction.focused != *dom_focus {
                        if !input.pointer_focus {
                            let next = dom_focus.and_then(|id| layout.node_boxes.iter()
                                .find(|b| b.node_id == id && !b.fixed));
                            if let Some(b) = next {
                                let top = b.y * zoom - 4.0;
                                let bottom = (b.y + b.h) * zoom + 4.0;
                                if top < *scroll_offset || bottom > *scroll_offset + viewport_h_pts {
                                    let target = if top < *scroll_offset {
                                        top
                                    } else {
                                        (bottom - viewport_h_pts).min(top)
                                    };
                                    page_scroll_target = Some(target.clamp(0.0, max_scroll));
                                }
                            }
                        }
                        ui.ctx().request_repaint();
                    }
                    if interaction.active != input.active_node || interaction.pointer_focus != input.pointer_focus {
                        ui.ctx().request_repaint();
                    }
                }
                // Ctrl+mouse-wheel over the page viewport zooms the tab rather
                // than scrolling. egui 0.38 diverts ctrl+wheel away from
                // smooth_scroll_delta into zoom_delta, so fall back to the raw
                // MouseWheel event delta (and finally zoom_delta's sign).
                let (ctrl_wheel_y, ctrl_held) = ui.input(|i| {
                    let mut y = i.smooth_scroll_delta.y;
                    if y.abs() < 0.01 {
                        y = i
                            .events
                            .iter()
                            .filter_map(|event| match event {
                                egui::Event::MouseWheel { delta, .. } => Some(delta.y),
                                _ => None,
                            })
                            .sum();
                    }
                    if y.abs() < 0.01 {
                        let zoom_delta = i.zoom_delta();
                        if (zoom_delta - 1.0).abs() > 1e-4 {
                            y = if zoom_delta > 1.0 { 1.0 } else { -1.0 };
                        }
                    }
                    (y, i.modifiers.ctrl)
                });
                if ctrl_held && ctrl_wheel_y != 0.0 {
                    if page_pointer.is_some() {
                        ui.input_mut(|i| {
                            i.smooth_scroll_delta = Vec2::ZERO;
                        });
                        if let Some(dir) = wheel_zoom_action(ctrl_wheel_y) {
                            actions.push(if dir > 0 {
                                Action::ZoomIn
                            } else {
                                Action::ZoomOut
                            });
                            ui.ctx().request_repaint();
                        }
                    }
                }
                // Fixed boxes are laid out in viewport coordinates. Map them to the
                // viewport's screen origin rather than deriving it from the cached
                // scroll offset (which lags kinetic/drag scrolling by a frame and
                // would make fixed layers jitter against the page content).
                let fixed_origin = viewport_clip.min;
                // Fixed boxes may extend outside the document-height content
                // rect (e.g. a fixed 100vh canvas on a short page), so clip
                // them against the viewport painter, not the content-rect one.
                let fixed_painter = ui.painter().with_clip_rect(viewport_clip);
                // Fixed canvas/SVG background layers paint beneath the page content.
                for (i, item) in layout.items.iter().enumerate() {
                    match item {
                        Item::Canvas { behind: true, .. } | Item::Vector { behind: true, .. } => {
                            paint_item(
                                &fixed_painter,
                                item,
                                fixed_origin,
                                zoom,
                                &ctx,
                                tab_id,
                                images,
                                canvas_frames,
                                canvas_generation,
                                layout.item_transform(i),
                            );
                        }
                        _ => {}
                    }
                }
                let mut clip_stack: Vec<egui::Rect> = Vec::new();
                let mut fixed_depth: usize = 0;
                // Inset shadows are emitted by layout before their element's
                // background (in reversed shadow order). Hold them until the
                // element's matching background items have painted, then draw
                // them just before content so opaque backgrounds do not hide
                // the inner glow.
                let mut pending_insets: Vec<(&Item, egui::Pos2, egui::Painter, ItemTransform)> = Vec::new();
                let mut pending_inset_box: Option<(f32, f32, f32, f32)> = None;
                let mut item_idx = 0usize;
                // Guard pathological display lists: never paint more than this
                // many items in a single frame.
                const MAX_PAINT_ITEMS_PER_FRAME: usize = 200_000;
                while item_idx < layout.items.len() && item_idx < MAX_PAINT_ITEMS_PER_FRAME {
                    let item = &layout.items[item_idx];
                    let item_xf = layout.item_transform(item_idx);
                    item_idx += 1;
                    let same_pending_box = matches!(
                        (item, pending_inset_box),
                        (Item::BoxShadow { x, y, w, h, .. }, Some((bx, by, bw, bh)))
                            if (*x - bx).abs() <= 1e-4
                                && (*y - by).abs() <= 1e-4
                                && (*w - bw).abs() <= 1e-4
                                && (*h - bh).abs() <= 1e-4
                    );
                    let matches_background_box = pending_inset_box
                        .map(|(bx, by, bw, bh)| geometry_matches(item, bx, by, bw, bh))
                        .unwrap_or(false);
                    if !pending_insets.is_empty() && !same_pending_box && !matches_background_box
                    {
                        flush_pending_insets(
                            &mut pending_insets,
                            zoom,
                            &ctx,
                            tab_id,
                            images,
                            canvas_frames,
                            canvas_generation,
                        );
                        pending_inset_box = None;
                    }
                    match item {
                        Item::PushFixed => {
                            fixed_depth += 1;
                        }
                        Item::PopFixed => {
                            fixed_depth = fixed_depth.saturating_sub(1);
                        }
                        Item::PushClip { x, y, w, h } => {
                            // Clip rects inside a fixed box are viewport-relative,
                            // not document-relative.
                            let clip_origin = if fixed_depth > 0 {
                                fixed_origin
                            } else {
                                rect.min
                            };
                            if x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite() {
                                let clip_rect = mapped_clip_rect(
                                    *x,
                                    *y,
                                    *w,
                                    *h,
                                    item_xf,
                                    clip_origin,
                                    zoom,
                                );
                                let clipped = match clip_stack.last() {
                                    Some(parent) => parent.intersect(clip_rect),
                                    None => clip_rect,
                                };
                                clip_stack.push(clipped);
                            } else {
                                // Malformed clip bounds: intersect with an empty clip so
                                // the affected range stays hidden rather than leaking.
                                clip_stack.push(egui::Rect::NOTHING);
                            }
                        }
                        Item::PopClip => {
                            clip_stack.pop();
                        }
                        Item::Canvas { behind: true, .. } | Item::Vector { behind: true, .. } => {}
                        Item::Text {
                            editor_node_id: Some(id),
                            ..
                        } if *focused_control == Some(*id) => {}
                        // The page canvas background was already filled behind the
                        // scroll area; skip the propagated body background rect so it
                        // does not cover fixed background layers painted earlier.
                        Item::Rect {
                            x,
                            y,
                            w,
                            h,
                            color,
                            gradient: None,
                            radius,
                            border_width,
                            ..
                        } if *x <= 0.5
                            && *y <= 0.5
                            && *w >= layout.width - 0.5
                            && *h >= layout.height - 0.5
                            && *radius <= 0.01
                            && *border_width <= 0.01
                            && *color == layout.background =>
                        {
                            let _ = color;
                        }
                        other => {
                            let origin = if fixed_depth > 0 { fixed_origin } else { rect.min };
                            let mut item_painter = if fixed_depth > 0 {
                                fixed_painter.clone()
                            } else {
                                painter.clone()
                            };
                            if let Some(clip) = clip_stack.last() {
                                item_painter = item_painter.with_clip_rect(*clip);
                            }
                            if let Item::BoxShadow {
                                x: sx,
                                y: sy,
                                w: sw,
                                h: sh,
                                inset: true,
                                ..
                            } = other
                            {
                                if pending_inset_box.is_none() {
                                    pending_inset_box = Some((*sx, *sy, *sw, *sh));
                                }
                                pending_insets.push((other, origin, item_painter, item_xf));
                            } else {
                                paint_item(
                                    &item_painter,
                                    other,
                                    origin,
                                    zoom,
                                    &ctx,
                                    tab_id,
                                    images,
                                    canvas_frames,
                                    canvas_generation,
                                    item_xf,
                                );
                            }
                        }
                    }
                }
                if !pending_insets.is_empty() {
                    flush_pending_insets(
                        &mut pending_insets,
                        zoom,
                        &ctx,
                        tab_id,
                        images,
                        canvas_frames,
                        canvas_generation,
                    );
                }

                update_text_selection(
                    ui,
                    keyboard,
                    input,
                    selection,
                    &layout.items,
                    page_pointer,
                    |pos| {
                        let (x, y, scroll) = pointer_to_page_css(
                            pos,
                            viewport_clip,
                            viewport_clip.top() - rect.top(),
                            zoom,
                        );
                        let hit = text_position_at_transformed(
                            &layout.items,
                            &layout.item_transforms,
                            x,
                            y,
                            scroll,
                        )?;
                        match &layout.items[hit.0] {
                            Item::Text {
                                editor_node_id: Some(id),
                                ..
                            } if *focused_control == Some(*id) => None,
                            _ => Some(hit),
                        }
                    },
                );

                // Effective clip per item for selection/find overlays so
                // highlights inside overflow-hidden boxes stay clipped.
                let highlight_clips = if (find.open && !find.query.is_empty())
                    || selection.is_some()
                {
                    Some(item_screen_clips(
                        &layout.items,
                        rect.min,
                        fixed_origin,
                        zoom,
                        viewport_clip,
                    ))
                } else {
                    None
                };

                // A phrase can have several painted fragments but counts once.
                if find.open && !find.query.is_empty() {
                    let matches = &mut cached.find_matches;
                    matches.update(&layout.items, &find.query);
                    let count = matches.first.len();
                    find.match_count = count;
                    if find.last_query != find.query {
                        find.last_query = find.query.clone();
                        find.active = 0;
                        find.last_active = usize::MAX;
                        find.pending_scroll = true;
                    }
                    if count == 0 {
                        find.active = 0;
                        find.last_active = 0;
                        find.pending_scroll = false;
                    } else {
                        find.active %= count;
                        if find.pending_scroll || find.last_active != find.active {
                            find.last_active = find.active;
                            find.pending_scroll = false;
                            let m = matches.highlights[matches.first[find.active]];
                            if !m.fixed {
                                let target_css_y = m.y - viewport_h_css * 0.3;
                                let max_scroll =
                                    (layout.height * zoom - viewport_h_pts).max(0.0);
                                page_scroll_target = Some(
                                    (target_css_y * zoom).clamp(0.0, max_scroll),
                                );
                            }
                        }
                    }
                    for m in &matches.highlights {
                        if !m.x.is_finite()
                            || !m.y.is_finite()
                            || !m.w.is_finite()
                            || !m.h.is_finite()
                            || m.w <= 0.0
                            || m.h <= 0.0
                        {
                            continue;
                        }
                        let origin = if m.fixed { fixed_origin } else { rect.min };
                        let screen = pos2(origin.x + m.x * zoom, origin.y + m.y * zoom);
                        let size = vec2(m.w * zoom, m.h * zoom);
                        if !screen.x.is_finite()
                            || !screen.y.is_finite()
                            || !size.x.is_finite()
                            || !size.y.is_finite()
                            || size.x <= 0.0
                            || size.y <= 0.0
                        {
                            continue;
                        }
                        let match_rect = egui::Rect::from_min_size(screen, size);
                        let item_clip = highlight_clips
                            .as_ref()
                            .and_then(|clips| clips.get(m.item_index).copied())
                            .unwrap_or(viewport_clip);
                        let highlight_painter = ui.painter().with_clip_rect(item_clip);
                        if m.group == find.active {
                            highlight_painter.rect_filled(
                                match_rect,
                                CornerRadius::same(2),
                                Color32::from_rgba_unmultiplied(255, 150, 40, 120),
                            );
                            highlight_painter.rect_stroke(
                                match_rect,
                                CornerRadius::same(2),
                                Stroke::new(1.0, Color32::from_rgb(255, 180, 25)),
                                StrokeKind::Inside,
                            );
                        } else {
                            highlight_painter.rect_filled(
                                match_rect,
                                CornerRadius::same(2),
                                Color32::from_rgba_unmultiplied(255, 210, 60, 70),
                            );
                        }
                    }
                } else {
                    cached.find_matches = Default::default();
                    find.match_count = 0;
                    find.active = 0;
                    find.last_query.clear();
                    find.last_active = 0;
                    find.pending_scroll = false;
                }

                if !browser_owns_keys && (!input.pointer_focus || focused_control.is_some()) {
                    if let Some(b) = dom_focus
                        .filter(|id| !layout.outlined_nodes.contains(id))
                        .and_then(|id| layout.node_boxes.iter()
                            .find(|b| b.node_id == id && b.keyboard_visible()))
                    {
                        let origin = if b.fixed { viewport_clip.min } else { rect.min };
                        let bounds = egui::Rect::from_min_size(
                            origin + vec2(b.x, b.y) * zoom,
                            vec2(b.w, b.h) * zoom,
                        );
                        if bounds.is_finite() && bounds.is_positive() {
                            ui.painter().rect_stroke(
                                bounds.expand(1.0),
                                4.0,
                                Stroke::new(1.5, p.accent),
                                StrokeKind::Middle,
                            );
                        }
                    }
                }

                if let Some(sel) = selection.as_ref() {
                    for (item_idx, rx, ry, rw, rh, fixed) in selection_rects(&layout.items, sel) {
                        if !rx.is_finite()
                            || !ry.is_finite()
                            || !rw.is_finite()
                            || !rh.is_finite()
                            || rw <= 0.0
                            || rh <= 0.0
                        {
                            continue;
                        }
                        let origin = if fixed { fixed_origin } else { rect.min };
                        let screen = pos2(origin.x + rx * zoom, origin.y + ry * zoom);
                        let size = vec2(rw * zoom, rh * zoom);
                        if !screen.x.is_finite()
                            || !screen.y.is_finite()
                            || !size.x.is_finite()
                            || !size.y.is_finite()
                            || size.x <= 0.0
                            || size.y <= 0.0
                        {
                            continue;
                        }
                        let item_clip = highlight_clips
                            .as_ref()
                            .and_then(|clips| clips.get(item_idx).copied())
                            .unwrap_or(viewport_clip);
                        ui.painter()
                            .with_clip_rect(item_clip)
                            .rect_filled(
                                egui::Rect::from_min_size(screen, size),
                                CornerRadius::same(1),
                                Color32::from_rgba_unmultiplied(80, 150, 255, 90),
                            );
                    }
                }

                // Optional renderer diagnostics: `FOREN_DEBUG_FPS=1` paints a
                // tiny fixed FPS + display-list size readout in the corner.
                if std::env::var_os("FOREN_DEBUG_FPS").is_some() {
                    let dt = ui.input(|i| i.stable_dt).max(1e-4);
                    let fps = 1.0 / dt;
                    let overlay = egui::Rect::from_min_size(
                        pos2(viewport_clip.right() - 150.0, viewport_clip.top() + 6.0),
                        vec2(144.0, 18.0),
                    );
                    let p = ui.painter().with_clip_rect(viewport_clip);
                    p.rect_filled(
                        overlay,
                        CornerRadius::same(3),
                        Color32::from_rgba_unmultiplied(0, 0, 0, 150),
                    );
                    p.text(
                        pos2(overlay.right() - 4.0, overlay.center().y),
                        Align2::RIGHT_CENTER,
                        format!("{fps:.0} fps · {} items", layout.items.len()),
                        egui::FontId::monospace(10.0),
                        Color32::WHITE,
                    );
                }

                // Capture the painted viewport and pointer for hover hit-testing
                // after the closure releases its borrow of the cached layout.
                hover_viewport_clip = Some(viewport_clip);
                hover_pointer_pos = page_pointer;
                let hover_pos = page_pointer;
                let hovered = hover_pos.and_then(|pos| {
                    let (x, y, scroll) = pointer_to_page_css(
                        pos,
                        viewport_clip,
                        viewport_clip.top() - rect.top(),
                        zoom,
                    );
                    layout.link_at_viewport(x, y, scroll).map(str::to_string)
                });
                let mut on_link = false;
                if let Some(link) = hovered {
                    on_link = true;
                    let web_link = link.starts_with("http://")
                        || link.starts_with("https://")
                        || link.starts_with("foren://");
                    if !web_link {
                        return;
                    }
                    *hovered_link = Some(link.clone());
                    pointer_over_link = true;
                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                    let (primary, middle, secondary, modifiers, suppress_link_gesture) =
                        ui.input(|i| {
                            let p = &i.pointer;
                            let primary = p.primary_clicked();
                            let selecting = p.button_double_clicked(egui::PointerButton::Primary)
                                || p.button_triple_clicked(egui::PointerButton::Primary)
                                || (primary && i.modifiers.shift);
                            (
                                primary,
                                p.button_clicked(egui::PointerButton::Middle),
                                p.secondary_clicked(),
                                i.modifiers,
                                selecting,
                            )
                        });
                    if secondary {
                        actions.push(Action::CopyLink(link));
                    } else if !suppress_link_gesture
                        && (middle || (primary && (modifiers.ctrl || modifiers.command)))
                    {
                        actions.push(Action::OpenInNewTab {
                            url: link,
                            focus: false,
                        });
                    } else if !suppress_link_gesture && primary {
                        // Give the page's click handlers a chance to prevent navigation.
                        // Static pages and browser URLs still use native navigation.
                        let dom_target = hover_pos.and_then(|pos| {
                            let (vx, vy, scroll) = pointer_to_page_css(
                                pos,
                                viewport_clip,
                                viewport_clip.top() - rect.top(),
                                zoom,
                            );
                            layout.hit_test(vx, vy, scroll)
                        });
                        if event_tx.is_some()
                            && !page.scripts_pending
                            && dom_target.is_some()
                            && !link.starts_with("foren://")
                        {
                            on_link = false;
                        } else {
                            actions.push(Action::Navigate(link));
                        }
                    }
                }
                // Dispatch primary clicks to the DOM unless they were handled by
                // the native link-hit branch above.
                let click_pos = ui.input(|i| {
                    if i.pointer.primary_clicked() {
                        page_pointer
                    } else {
                        None
                    }
                });
                if let Some(pos) = click_pos {
                    let popup_key = select_popup_id(tab_id);
                    let popup_contains_click = ui.ctx().data(|d| {
                        d.get_temp::<SelectPopup>(popup_key)
                            .map(|popup| popup.popup_rect.contains(pos))
                            .unwrap_or(false)
                    });
                    if !popup_contains_click {
                        let mut clicked_select = false;
                        if !on_link && viewport_clip.contains(pos) {
                            let (view_x, view_y, scroll_css) =
                                pointer_to_page_css(pos, viewport_clip, viewport_clip.top() - rect.top(), zoom);
                            if let Some(node_id) =
                                layout.hit_test(view_x, view_y, scroll_css)
                            {
                                send_ui(UiEvent::Click {
                                    node_id,
                                    x: view_x,
                                    y: view_y,
                                });
                                if let Some(control) = layout
                                    .form_controls
                                    .iter()
                                    .find(|control| control.node_id == node_id)
                                {
                                    if !control.disabled
                                        && control.kind == FormKind::Select
                                    {
                                        if let Some(anchor_rect) = form_control_screen_rect(
                                            control,
                                            zoom,
                                            rect.min,
                                            viewport_clip,
                                        ) {
                                            let predicted = select_popup_rect(
                                                anchor_rect,
                                                control.options.len(),
                                                SELECT_POPUP_ROW_HEIGHT,
                                                viewport_clip,
                                            );
                                            ui.ctx().data_mut(|d| {
                                                let same_select = d
                                                    .get_temp::<SelectPopup>(popup_key)
                                                    .map(|p| p.node_id == node_id)
                                                    .unwrap_or(false);
                                                if same_select {
                                                    d.remove::<SelectPopup>(popup_key);
                                                } else {
                                                    d.insert_temp(
                                                        popup_key,
                                                        SelectPopup {
                                                            node_id,
                                                            popup_rect: predicted,
                                                            highlight: control.selected,
                                                            reveal_highlight: true,
                                                        },
                                                    );
                                                }
                                            });
                                            clicked_select = true;
                                            ui.ctx().request_repaint();
                                        }
                                    } else if !control.disabled
                                        && !control.read_only
                                        && form_input_flags(&control.kind).is_some()
                                    {
                                        let already_focused =
                                            *focused_control == Some(node_id)
                                                && matches!(
                                                    input_buffer.as_ref(),
                                                    Some((id, _)) if *id == node_id
                                                );
                                        *focused_control = Some(node_id);
                                        if !already_focused {
                                            *input_buffer =
                                                Some((node_id, control.value.clone()));
                                        }
                                        text_control_clicked = !already_focused;
                                        ui.ctx().request_repaint();
                                    }
                                }
                            }
                        }
                        if !clicked_select {
                            ui.ctx().data_mut(|d| d.remove::<SelectPopup>(popup_key));
                        }
                    }
                }
            });
            *scroll_offset = output.state.clamped_offset().y;
            if let Some(target) = page_scroll_target {
                *scroll_offset = target;
                ui.ctx().request_repaint();
            }

            if let Some(cached) = layout_cache.as_ref() {
                let layout_h = cached.layout.height.max(viewport_h_css);
                let viewport_dims = (actual_css_width, viewport_h_css);
                let resized = last_viewport_sent
                    .map(|(w, h)| {
                        (w - actual_css_width).abs() > 0.5 || (h - viewport_h_css).abs() > 0.5
                    })
                    .unwrap_or(true);
                if resized {
                    *last_viewport_sent = Some(viewport_dims);
                    send_ui(UiEvent::Resize {
                        width: actual_css_width,
                        height: viewport_h_css,
                    });
                }
                let max = (layout_h - viewport_h_css).max(0.0);
                let y = (*scroll_offset / zoom).clamp(0.0, max);
                let scroll_state = (y, max, viewport_h_css);
                let scroll_changed = last_scroll_sent
                    .map(|(py, pmax, ph)| {
                        (py - y).abs() > 0.25 || (pmax - max).abs() > 0.5 || (ph - viewport_h_css).abs() > 0.5
                    })
                    .unwrap_or(true);
                if resized || scroll_changed {
                    *last_scroll_sent = Some(scroll_state);
                    send_ui(UiEvent::Scroll {
                        y,
                        max,
                        client_width: actual_css_width,
                        client_height: viewport_h_css,
                        scroll_height: layout_h,
                    });
                }
            }

            if let Some(cached) = layout_cache.as_ref() {
                render_form_input_overlay(
                    ui,
                    tab_id,
                    zoom,
                    &cached.layout,
                    overlay_viewport_clip,
                    overlay_page_origin,
                    focused_control,
                    input_buffer,
                    text_control_clicked,
                    &send_ui,
                );
                render_select_popup(
                    ui.ctx(),
                    tab_id,
                    zoom,
                    &cached.layout,
                    overlay_viewport_clip,
                    overlay_page_origin,
                    &send_ui,
                );
            }

            // Hover hit-testing against the layout that was just painted. A
            // changed node always updates JS. Only pages with active :hover
            // selectors need another layout to update the cascade.
            let mut hover_cursor_icon: Option<CursorIcon> = None;
            let (next_hover, hover_x, hover_y) = match (hover_pointer_pos, hover_viewport_clip) {
                (Some(pos), Some(clip)) if clip.contains(pos) => {
                    let (vx, vy, scroll_css) =
                        pointer_to_page_css(pos, clip, *scroll_offset, zoom);
                    let (hit, kind) = match layout_cache
                        .as_ref()
                        .and_then(|c| c.layout.hit_test_with_cursor(vx, vy, scroll_css))
                    {
                        Some((node_id, kind)) => (Some(node_id), kind),
                        None => (None, CursorKind::Default),
                    };
                    hover_cursor_icon = Some(cursor_icon_for(kind));
                    (hit, vx, vy)
                }
                _ => (None, 0.0, 0.0),
            };
            if let Some(icon) = hover_cursor_icon {
                if !pointer_over_link {
                    ui.ctx().set_cursor_icon(icon);
                }
            }
            if next_hover != *hovered_node {
                *hovered_node = next_hover;
                send_ui(UiEvent::Hover {
                    node_id: next_hover,
                    x: hover_x,
                    y: hover_y,
                });
                ui.ctx().request_repaint();
            }
        }
    }
}

/// Order-independent stable hash of layout boxes (node id, geometry bits and
/// fixed flag). Always non-zero so `last_boxes_hash = 0` triggers an initial
/// send even when the first layout has no annotated boxes.
fn layout_boxes_hash(boxes: &[LayoutBox]) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut total = 0u64;
    for b in boxes {
        let mut h = FNV_OFFSET;
        for bits in [
            b.node_id as u64,
            b.x.to_bits() as u64,
            b.y.to_bits() as u64,
            b.w.to_bits() as u64,
            b.h.to_bits() as u64,
            b.fixed as u64,
            b.visibility_hidden as u64,
        ] {
            h ^= bits;
            h = h.wrapping_mul(FNV_PRIME);
        }
        total = total.wrapping_add(h.rotate_left(17) ^ 0x9e37_79b9_7f4a_7c15);
    }
    let mixed = total
        ^ (boxes.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ 0x9e37_79b9_7f4a_7c15;
    (mixed ^ (mixed >> 32)) | 1
}

/// A static document can release its worker and still support keyboard links.
/// Run through the same event routing to exclude browser shortcuts and popups.
fn static_page_input(
    event: UiEvent,
    layout: &PageLayout,
    base: Option<&Url>,
    focus: &mut Option<u32>,
    actions: &mut Vec<Action>,
) {
    use crate::page_input::PointerPhase;
    match event {
        UiEvent::Pointer { phase: PointerPhase::Down, button: 0, node_id, .. } => {
            *focus = node_id.and_then(|id| layout.navigation.pointer_focus(id));
        }
        UiEvent::Key { pressed: true, key, modifiers, repeat, .. }
            if !modifiers.ctrl && !modifiers.command && !modifiers.alt && !modifiers.mac_cmd =>
        {
            if key == "Tab" {
                *focus = layout.navigation.advance(*focus, modifiers.shift);
            } else if key == "Enter" && !repeat {
                let Some(href) = focus.and_then(|id| layout.navigation.href(id)) else { return };
                let Some(url) = base.and_then(|u| u.join(href.trim()).ok()) else { return };
                if matches!(url.scheme.as_str(), "http" | "https" | "foren") {
                    actions.push(Action::Navigate(url.to_string()));
                }
            }
        }
        _ => {}
    }
}

fn ensure_layout(
    ctx: &egui::Context,
    layout_cache: &mut Option<CachedLayout>,
    html: &str,
    styles: &mut foren_core::css::DocumentStyles,
    base_url: Option<&Url>,
    css_width: f32,
    css_height: f32,
    zoom: f32,
    page_anim_start: std::time::Instant,
    node_births: &mut HashMap<u32, f32>,
    interaction: foren_core::interaction::InteractionState,
    last_boxes_hash: &mut u64,
    scroll_css: f32,
    send_ui: &dyn Fn(UiEvent),
) -> Result<(), String> {
    let now = std::time::Instant::now();
    let (anim_start, elapsed_ms, dims_changed) = match &*layout_cache {
        Some(cached) => {
            let elapsed = now.duration_since(cached.anim_start).as_secs_f32() * 1000.0;
            let dims = (cached.width - css_width).abs() > 0.5
                || (cached.height - css_height).abs() > 0.5
                || (cached.zoom - zoom).abs() > 0.001;
            (cached.anim_start, elapsed, dims)
        }
        None => (
            page_anim_start,
            now.duration_since(page_anim_start).as_secs_f32() * 1000.0,
            true,
        ),
    };
    let anim_visible = |layout: &layout::PageLayout| -> bool {
        if !layout.has_running_animations {
            return false;
        }
        if layout.animated_bounds.is_empty() {
            return true;
        }
        let top = scroll_css;
        let bottom = scroll_css + css_height;
        layout.animated_bounds.iter().any(|&(x, y, w, h)| {
            x.is_finite()
                && y.is_finite()
                && w.is_finite()
                && h.is_finite()
                && x + w > 0.0
                && x < css_width
                && y + h > top
                && y < bottom
        })
    };
    let needs_anim_frame = layout_cache
        .as_ref()
        .map(|c| anim_visible(&c.layout) && (elapsed_ms - c.anim_time_ms) >= 12.0)
        .unwrap_or(false);
    let state_changed = layout_cache.as_ref()
        .is_none_or(|cached| cached.interaction != styles.relevant_state(interaction));
    let needs_layout = state_changed || dims_changed || needs_anim_frame;
    if needs_layout {
        update_node_births(html, elapsed_ms, node_births);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut measurer = EguiMeasurer { ctx };
            layout::layout_html_with_interaction(
                html,
                styles,
                base_url,
                css_width,
                css_height,
                &mut measurer,
                Some(elapsed_ms),
                &*node_births,
                interaction,
            )
        }));
        match outcome {
            Ok(layout) => {
                let boxes_hash = layout_boxes_hash(&layout.node_boxes);
                if boxes_hash != *last_boxes_hash {
                    *last_boxes_hash = boxes_hash;
                    send_ui(UiEvent::LayoutBoxes { boxes: layout.node_boxes.clone() });
                }
                let has_animations = anim_visible(&layout);
                *layout_cache = Some(CachedLayout {
                    interaction: styles.relevant_state(interaction),
                    find_matches: Default::default(),
                    width: css_width,
                    height: css_height,
                    zoom,
                    layout,
                    anim_start,
                    anim_time_ms: elapsed_ms,
                });
                if has_animations {
                    ctx.request_repaint_after(std::time::Duration::from_millis(16));
                } else {
                    ctx.request_repaint();
                }
            }
            Err(_) => {
                *layout_cache = None;
                return Err("The rendering engine hit an internal error while laying out this page.".to_string());
            }
        }
    }
    Ok(())
}

/// Compute the shadow rectangle, corner radius (u8 epaint limit), and blur
/// width for an outer CSS box shadow. Returns `None` when the shadow is
/// degenerate (e.g. negative spread shrinks it to zero) or inputs are invalid.
#[allow(clippy::too_many_arguments)]
fn box_shadow_geometry(
    sx: f32,
    sy: f32,
    sw: f32,
    sh: f32,
    radius: f32,
    offset_x: f32,
    offset_y: f32,
    blur: f32,
    spread: f32,
    scale: f32,
) -> Option<(egui::Rect, u8, u8)> {
    if !scale.is_finite()
        || scale <= 0.0
        || !sx.is_finite()
        || !sy.is_finite()
        || !sw.is_finite()
        || !sh.is_finite()
        || sw <= 0.0
        || sh <= 0.0
        || !offset_x.is_finite()
        || !offset_y.is_finite()
        || !blur.is_finite()
        || !spread.is_finite()
    {
        return None;
    }
    let spread_s = spread * scale;
    let expanded_w = sw + 2.0 * spread_s;
    let expanded_h = sh + 2.0 * spread_s;
    if !expanded_w.is_finite()
        || !expanded_h.is_finite()
        || expanded_w <= 0.5
        || expanded_h <= 0.5
    {
        return None;
    }
    let expanded = egui::Rect::from_min_size(
        pos2(
            sx + offset_x * scale - spread_s,
            sy + offset_y * scale - spread_s,
        ),
        vec2(expanded_w, expanded_h),
    );
    // CSS shadow spread scales a non-zero corner radius, while a zero radius
    // stays square (spread does not invent rounded corners).
    let corner_f = if radius.is_finite() && radius > 0.0 {
        ((radius + spread).max(0.0) * scale)
            .min(expanded_w * 0.5)
            .min(expanded_h * 0.5)
            .clamp(0.0, 255.0)
    } else {
        0.0
    };
    let blur_px = (blur.max(0.0) * scale).clamp(0.0, 255.0) as u8;
    let corner = corner_f.round().clamp(0.0, 255.0) as u8;
    Some((expanded, corner, blur_px))
}

/// Inset box-shadow glow layers: (width factor, alpha fraction).
const INSET_SHADOW_LAYERS: [(f32, f32); 3] = [(0.55, 0.35), (0.35, 0.22), (0.15, 0.12)];

fn inset_shadow_layers(effective_blur_px: f32, base_alpha: u8) -> Vec<(f32, u8)> {
    if base_alpha == 0 {
        return Vec::new();
    }
    let b = if effective_blur_px.is_finite() {
        effective_blur_px.max(0.0)
    } else {
        0.0
    };
    if b <= 0.001 {
        return vec![(1.0, base_alpha)];
    }
    let mut out = Vec::with_capacity(INSET_SHADOW_LAYERS.len());
    for (idx, (width_factor, alpha_fraction)) in INSET_SHADOW_LAYERS.iter().enumerate() {
        let width = if idx == 2 {
            (b * width_factor).max(1.0)
        } else {
            b * width_factor
        };
        let alpha = scaled_shadow_alpha(base_alpha, *alpha_fraction);
        if width.is_finite() && width > 0.0 && alpha > 0 {
            out.push((width, alpha));
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn paint_inset_box_shadow(
    painter: &egui::Painter,
    sx: f32,
    sy: f32,
    sw: f32,
    sh: f32,
    radius: f32,
    offset_x: f32,
    offset_y: f32,
    blur: f32,
    spread: f32,
    scale: f32,
    color: Color,
) {
    if color.a == 0
        || !scale.is_finite()
        || scale <= 0.0
        || !sx.is_finite()
        || !sy.is_finite()
        || !sw.is_finite()
        || !sh.is_finite()
        || sw <= 0.0
        || sh <= 0.0
        || !radius.is_finite()
        || !offset_x.is_finite()
        || !offset_y.is_finite()
        || !blur.is_finite()
        || !spread.is_finite()
    {
        return;
    }
    let r = egui::Rect::from_min_size(pos2(sx, sy), vec2(sw, sh));
    let shifted = r.translate(vec2(offset_x * scale, offset_y * scale));
    if !shifted.min.x.is_finite()
        || !shifted.min.y.is_finite()
        || !shifted.max.x.is_finite()
        || !shifted.max.y.is_finite()
    {
        return;
    }
    // Positive inset spread makes the glow intrude further inward.
    let effective_blur = (blur + spread.max(0.0)).max(0.0) * scale;
    if !effective_blur.is_finite() {
        return;
    }
    let layers = inset_shadow_layers(effective_blur, color.a);
    if layers.is_empty() {
        return;
    }
    let radius_px = (radius * scale).max(0.0);
    let max_corner = shifted.width().min(shifted.height()) * 0.5;
    let corner = radius_px
        .min(max_corner)
        .min(255.0)
        .round()
        .clamp(0.0, 255.0) as u8;
    // Rectangular clip keeps the inner glow inside the element; rounded
    // Inside strokes follow the element's corners.
    let clipped = painter.with_clip_rect(r);
    for (width, alpha) in layers {
        let c = Color32::from_rgba_unmultiplied(color.r, color.g, color.b, alpha);
        clipped.rect_stroke(
            shifted,
            CornerRadius::same(corner),
            Stroke::new(width, c),
            StrokeKind::Inside,
        );
    }
}

fn geometry_matches(
    item: &Item,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
) -> bool {
    let close = |a: f32, b: f32| (a - b).abs() <= 1e-4;
    match item {
        Item::Rect {
            x: ix,
            y: iy,
            w: iw,
            h: ih,
            ..
        }
        | Item::GradientRect {
            x: ix,
            y: iy,
            w: iw,
            h: ih,
            ..
        }
        | Item::Image {
            x: ix,
            y: iy,
            w: iw,
            h: ih,
            ..
        } => close(*ix, x) && close(*iy, y) && close(*iw, w) && close(*ih, h),
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn flush_pending_insets(
    pending: &mut Vec<(&Item, egui::Pos2, egui::Painter, ItemTransform)>,
    zoom: f32,
    ctx: &egui::Context,
    tab_id: u64,
    images: &mut ImageCache,
    canvas_frames: &[Option<CanvasFrame>],
    canvas_generation: u64,
) {
    for (item, origin, painter, transform) in pending.drain(..) {
        paint_item(
            &painter,
            item,
            origin,
            zoom,
            ctx,
            tab_id,
            images,
            canvas_frames,
            canvas_generation,
            transform,
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct TextRotation {
    angle_rad: f32,
    pivot_screen: egui::Pos2,
}

/// Rotate `point` clockwise around `pivot` in egui screen coordinates (y down).
fn rotate_point_clockwise(
    point: egui::Pos2,
    pivot: egui::Pos2,
    angle_rad: f32,
) -> egui::Pos2 {
    if !angle_rad.is_finite()
        || !point.x.is_finite()
        || !point.y.is_finite()
        || !pivot.x.is_finite()
        || !pivot.y.is_finite()
    {
        return point;
    }
    let dx = point.x - pivot.x;
    let dy = point.y - pivot.y;
    let (sin, cos) = angle_rad.sin_cos();
    pos2(
        pivot.x + dx * cos - dy * sin,
        pivot.y + dx * sin + dy * cos,
    )
}

fn paint_text_run(
    painter: &egui::Painter,
    ctx: &egui::Context,
    local_pos: egui::Pos2,
    text: &str,
    font: &egui::FontId,
    color: Color32,
    rotation: Option<TextRotation>,
) {
    if let Some(rot) = rotation {
        let rpos = rotate_point_clockwise(local_pos, rot.pivot_screen, rot.angle_rad);
        if rpos.x.is_finite() && rpos.y.is_finite() && rot.angle_rad.is_finite() {
            let galley = ctx.fonts_mut(|f| {
                f.layout_no_wrap(text.to_string(), font.clone(), color)
            });
            let shape = egui::epaint::TextShape::new(rpos, galley, color)
                .with_angle(rot.angle_rad);
            painter.add(egui::Shape::Text(shape));
            return;
        }
    }
    painter.text(local_pos, Align2::LEFT_TOP, text, font.clone(), color);
}

fn paint_underline_line(
    painter: &egui::Painter,
    p1: egui::Pos2,
    p2: egui::Pos2,
    stroke: Stroke,
    rotation: Option<TextRotation>,
) {
    let (p1, p2) = if let Some(rot) = rotation {
        (
            rotate_point_clockwise(p1, rot.pivot_screen, rot.angle_rad),
            rotate_point_clockwise(p2, rot.pivot_screen, rot.angle_rad),
        )
    } else {
        (p1, p2)
    };
    if p1.x.is_finite()
        && p1.y.is_finite()
        && p2.x.is_finite()
        && p2.y.is_finite()
    {
        painter.line_segment([p1, p2], stroke);
    }
}

/// Heuristic descender set used for approximate `text-decoration-skip-ink`.
fn char_likely_descender(ch: char) -> bool {
    matches!(
        ch,
        'g' | 'j'
            | 'p'
            | 'q'
            | 'y'
            | 'J'
            | 'Q'
            | '('
            | ')'
            | '['
            | ']'
            | '{'
            | '}'
            | '/'
            | '\\'
            | ','
            | ';'
            | '_'
            | '@'
            | '|'
            | '$'
            // Common Cyrillic descenders.
            | 'р'
            | 'у'
            | 'ф'
            | 'д'
            | 'ц'
            | 'щ'
            | 'ґ'
    )
}

/// Convert glyph spans `(start, end, has_descender)` relative to the underline
/// start into drawable non-descender segments of `total_width`. Descender
/// spans are merged and carved out so underline strokes skip glyph ink.
fn underline_segments(total_width: f32, glyph_spans: &[(f32, f32, bool)]) -> Vec<(f32, f32)> {
    if !total_width.is_finite() || total_width <= 0.0 {
        return Vec::new();
    }
    let mut blocked: Vec<(f32, f32)> = glyph_spans
        .iter()
        .filter(|(_, _, desc)| *desc)
        .filter_map(|(start, end, _)| {
            if !start.is_finite() || !end.is_finite() {
                return None;
            }
            let s = start.max(0.0).min(total_width);
            let e = end.max(0.0).min(total_width);
            if e > s {
                Some((s, e))
            } else {
                None
            }
        })
        .collect();
    blocked.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut merged: Vec<(f32, f32)> = Vec::new();
    for (s, e) in blocked {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 + 0.01 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }
    let mut out = Vec::new();
    let mut cursor = 0.0f32;
    for (s, e) in merged {
        if s > cursor + 0.05 {
            out.push((cursor, s));
        }
        cursor = cursor.max(e);
    }
    if total_width > cursor + 0.05 {
        out.push((cursor, total_width));
    }
    out
}

/// Paint a CSS text underline with approximate skip-ink (breaks around
/// descender glyphs) and optional per-segment colour (used by gradient text).
#[allow(clippy::too_many_arguments)]
fn paint_text_underline<F>(
    painter: &egui::Painter,
    ctx: &egui::Context,
    text: &str,
    font: &egui::FontId,
    pos: egui::Pos2,
    line_width: f32,
    px: f32,
    ls: f32,
    rotation: Option<TextRotation>,
    color_at: F,
) where
    F: Fn(f32) -> Color32,
{
    if !line_width.is_finite()
        || line_width <= 0.0
        || !pos.x.is_finite()
        || !pos.y.is_finite()
        || !px.is_finite()
        || px <= 0.0
    {
        return;
    }
    let ly = pos.y + px * 1.22;
    if !ly.is_finite() {
        return;
    }
    let thickness = (px * 0.065).max(1.0);
    let chars: Vec<char> = text.chars().collect();
    let has_descender = chars.iter().any(|ch| char_likely_descender(*ch));
    let segments = if has_descender && line_width > 4.0 && !chars.is_empty() {
        let widths = glyph_natural_widths(ctx, &chars, font);
        let ls_screen = if ls.is_finite() { ls } else { 0.0 };
        let pens = glyph_pen_positions(0.0, &widths, ls_screen);
        let mut spans: Vec<(f32, f32, bool)> = Vec::with_capacity(chars.len());
        for (i, ch) in chars.iter().enumerate() {
            let pen = pens.get(i).copied().unwrap_or(f32::NAN);
            let w = widths.get(i).copied().unwrap_or(0.0);
            if !pen.is_finite() || !w.is_finite() || w <= 0.0 {
                continue;
            }
            if char_likely_descender(*ch) {
                // Skip only the central ~56% of the descender glyph's advance
                // so short words like "g" still get an underline stroke.
                spans.push((pen + w * 0.22, pen + w * 0.78, true));
            } else {
                spans.push((pen, pen + w, false));
            }
        }
        let natural_end = spans.iter().map(|(_, end, _)| *end).fold(0.0f32, f32::max);
        if ls_screen.abs() <= 0.001 && natural_end > 0.01 && line_width > 0.01 {
            let k = line_width / natural_end;
            for span in spans.iter_mut() {
                span.0 *= k;
                span.1 *= k;
            }
        }
        underline_segments(line_width, &spans)
    } else {
        vec![(0.0, line_width)]
    };
    for (x0, x1) in segments {
        if x1 - x0 <= 0.05 {
            continue;
        }
        let color = color_at(pos.x + (x0 + x1) * 0.5);
        if color.a() == 0 {
            continue;
        }
        paint_underline_line(
            painter,
            pos2(pos.x + x0, ly),
            pos2(pos.x + x1, ly),
            Stroke::new(thickness, color),
            rotation,
        );
    }
}

/// Normalized Gaussian-like sample kernel for text shadows.
///
/// `blur_px` is the screen-space blur radius. Returns `(dx, dy, weight)` where
/// weights sum to ~1.0; sharp shadows return the single centered sample.
fn text_shadow_samples(blur_px: f32) -> Vec<(f32, f32, f32)> {
    if !blur_px.is_finite() || blur_px <= 0.75 {
        return vec![(0.0, 0.0, 1.0)];
    }
    const RING_SAMPLES: usize = 10;
    const CENTER_WEIGHT: f32 = 0.16;
    const INNER_WEIGHT: f32 = 0.045;
    const OUTER_WEIGHT: f32 = 0.039;
    let inner_r = blur_px * 0.32;
    let outer_r = blur_px * 0.72;
    let mut out = Vec::with_capacity(1 + 2 * RING_SAMPLES);
    out.push((0.0, 0.0, CENTER_WEIGHT));
    for (radius, weight) in [(inner_r, INNER_WEIGHT), (outer_r, OUTER_WEIGHT)] {
        for i in 0..RING_SAMPLES {
            let angle = std::f32::consts::TAU * i as f32 / RING_SAMPLES as f32;
            let dx = radius * angle.cos();
            let dy = radius * angle.sin();
            if dx.is_finite() && dy.is_finite() {
                out.push((dx, dy, weight));
            }
        }
    }
    out
}

/// Cheap viewport cull for leaf items whose painted content stays within their
/// box (plus `margin`). Uses the painter's already-intersected clip rectangle.
fn rect_visible_in_clip(clip: egui::Rect, rect: egui::Rect, margin: f32) -> bool {
    if !clip.min.x.is_finite()
        || !clip.min.y.is_finite()
        || !clip.max.x.is_finite()
        || !clip.max.y.is_finite()
        || !rect.min.x.is_finite()
        || !rect.min.y.is_finite()
        || !rect.max.x.is_finite()
        || !rect.max.y.is_finite()
    {
        return false;
    }
    let m = if margin.is_finite() { margin.max(0.0) } else { 0.0 };
    clip.expand(m).intersects(rect)
}

/// Small broken-image glyph (frame, sun and two mountain peaks) drawn for
/// failed/loading `<img>` elements that have no alt text.
fn paint_missing_image_icon(painter: egui::Painter, r: egui::Rect, color: Color32) {
    if color.a() == 0 || r.width() < 8.0 || r.height() < 8.0 {
        return;
    }
    let icon_w = r.width().min(r.height()) * 0.55;
    let icon_h = icon_w * 0.78;
    let center = r.center();
    let frame = egui::Rect::from_center_size(center, vec2(icon_w, icon_h));
    painter.rect_stroke(
        frame,
        CornerRadius::same(2),
        Stroke::new(1.2, color),
        StrokeKind::Inside,
    );
    let sun_r = (icon_w * 0.09).max(1.0);
    let sun = pos2(frame.left() + icon_w * 0.28, frame.top() + icon_h * 0.3);
    if sun.x.is_finite() && sun.y.is_finite() {
        painter.circle_filled(sun, sun_r, color);
    }
    let base = frame.bottom() - 1.5;
    let left_peak = pos2(frame.left() + icon_w * 0.16, base);
    let left_tip = pos2(frame.left() + icon_w * 0.42, frame.top() + icon_h * 0.48);
    let mid = pos2(frame.left() + icon_w * 0.6, base);
    let right_tip = pos2(frame.left() + icon_w * 0.76, frame.top() + icon_h * 0.62);
    let right = pos2(frame.right() - icon_w * 0.14, base);
    let mountain_a = [left_peak, left_tip, mid];
    let mountain_b = [mid, right_tip, right];
    for tri in [mountain_a, mountain_b] {
        if tri.iter().all(|p| p.x.is_finite() && p.y.is_finite()) {
            let mesh = polygon_mesh(&tri, color);
            if !mesh.is_empty() {
                painter.add(egui::Shape::mesh(mesh));
            }
        }
    }
}

/// Conservative screen-space bounds of a text item including shadow offsets/
/// blur and rotation around its pivot, used for viewport culling.
fn text_item_screen_bounds(
    pos: egui::Pos2,
    width_px: f32,
    px: f32,
    rotation: Option<TextRotation>,
    shadows: &[foren_core::css::TextShadow],
    scale: f32,
) -> egui::Rect {
    if !pos.x.is_finite()
        || !pos.y.is_finite()
        || !px.is_finite()
        || px <= 0.0
        || !scale.is_finite()
        || scale <= 0.0
    {
        return egui::Rect::NOTHING;
    }
    let w = if width_px.is_finite() && width_px > 0.0 {
        width_px
    } else {
        px * 0.5
    };
    let h = px * 1.5;
    let mut rect = egui::Rect::from_min_size(pos, vec2(w, h));
    // Shadows extend in the text's local space; expand in all directions by
    // the largest possible offset + blurred ring radius.
    let mut shadow_pad = 0.0f32;
    for shadow in shadows {
        if shadow.color.a == 0 {
            continue;
        }
        let ox = if shadow.offset_x.is_finite() { shadow.offset_x.abs() } else { 0.0 };
        let oy = if shadow.offset_y.is_finite() { shadow.offset_y.abs() } else { 0.0 };
        let blur = if shadow.blur.is_finite() { shadow.blur.max(0.0) } else { 0.0 };
        shadow_pad = shadow_pad.max((ox.max(oy) + blur * 1.2) * scale);
    }
    if let Some(rot) = rotation {
        let corners = [
            rect.left_top(),
            rect.right_top(),
            rect.right_bottom(),
            rect.left_bottom(),
        ];
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for c in corners {
            let p = rotate_point_clockwise(c, rot.pivot_screen, rot.angle_rad);
            if !p.x.is_finite() || !p.y.is_finite() {
                return egui::Rect::NOTHING;
            }
            min_x = min_x.min(p.x);
            min_y = min_y.min(p.y);
            max_x = max_x.max(p.x);
            max_y = max_y.max(p.y);
        }
        rect = egui::Rect::from_min_max(pos2(min_x, min_y), pos2(max_x, max_y));
    }
    if shadow_pad > 0.0 {
        rect = rect.expand(shadow_pad);
    }
    rect
}

const MAX_POLYGON_POINTS: usize = 8192;

/// Conservative screen-space bounds of a vector item's ops, including stroke
/// half-widths and circle radii. `None` for empty/non-finite op lists.
fn vector_ops_screen_bounds(
    ops: &[VectorOp],
    origin: egui::Pos2,
    scale: f32,
) -> Option<egui::Rect> {
    if !origin.x.is_finite() || !origin.y.is_finite() || !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut any = false;
    let mut extend = |x: f32, y: f32| {
        if x.is_finite() && y.is_finite() {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
            any = true;
        }
    };
    for op in ops {
        match op {
            VectorOp::Line {
                x1,
                y1,
                x2,
                y2,
                width,
                ..
            } => {
                let pad = if width.is_finite() {
                    (width * scale * 0.5).max(0.25)
                } else {
                    0.25
                };
                for (x, y) in [(*x1, *y1), (*x2, *y2)] {
                    let sx = origin.x + x * scale;
                    let sy = origin.y + y * scale;
                    extend(sx - pad, sy - pad);
                    extend(sx + pad, sy + pad);
                }
            }
            VectorOp::Circle { cx, cy, r, .. } => {
                if r.is_finite() {
                    let rr = (*r * scale).abs().max(0.2);
                    let sx = origin.x + cx * scale;
                    let sy = origin.y + cy * scale;
                    extend(sx - rr, sy - rr);
                    extend(sx + rr, sy + rr);
                }
            }
            VectorOp::Polygon { points, .. } => {
                for (x, y) in points {
                    extend(origin.x + x * scale, origin.y + y * scale);
                }
            }
        }
    }
    if !any {
        return None;
    }
    Some(egui::Rect::from_min_max(pos2(min_x, min_y), pos2(max_x, max_y)))
}

/// egui temporary-data key for cached SVG/vector polygon triangulations.
const VECTOR_POLYGON_CACHE_ID: &str = "foren_vector_polygon_cache";
const MAX_CACHED_VECTOR_POLYGONS: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct VectorPolygonKey {
    /// 1 = SVG/vector Item polygons, 2 = Canvas2D polygons.
    tag: u8,
    hash: u64,
    count: u32,
}

#[derive(Clone)]
struct VectorPolygonEntry {
    meshes: Arc<Vec<egui::Mesh>>,
    last_used: u64,
}

#[derive(Clone, Default)]
struct VectorPolygonCache {
    entries: HashMap<VectorPolygonKey, VectorPolygonEntry>,
    tick: u64,
}

fn hash_bits(h: &mut u64, bits: u32) {
    *h ^= bits as u64;
    *h = h.wrapping_mul(0x0000_0100_0000_01b3);
}

fn hash_f32(h: &mut u64, value: f32) {
    hash_bits(h, if value.is_finite() { value.to_bits() } else { 0 });
}

fn vector_polygon_key(ops: &[VectorOp], scale: f32) -> Option<VectorPolygonKey> {
    let mut count = 0u32;
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    hash_f32(&mut h, scale);
    for op in ops {
        if let VectorOp::Polygon { points, color } = op {
            count = count.saturating_add(1);
            hash_bits(&mut h, points.len() as u32);
            for (x, y) in points {
                hash_f32(&mut h, *x);
                hash_f32(&mut h, *y);
            }
            hash_bits(&mut h, pack_color(*color));
        }
    }
    if count == 0 {
        None
    } else {
        Some(VectorPolygonKey {
            tag: 1,
            hash: h,
            count,
        })
    }
}

fn build_vector_polygon_meshes(ops: &[VectorOp], scale: f32) -> Vec<egui::Mesh> {
    let mut out = Vec::new();
    for op in ops {
        if let VectorOp::Polygon { points, color } = op {
            if points.len() >= 3 && color.a > 0 && points.len() <= MAX_POLYGON_POINTS {
                let screen: Vec<egui::Pos2> = points
                    .iter()
                    .map(|(x, y)| pos2(x * scale, y * scale))
                    .collect();
                out.push(polygon_mesh(&screen, color32(*color)));
            } else {
                out.push(egui::Mesh::default());
            }
        }
    }
    out
}

/// Cache triangulated SVG/vector polygon meshes across frames. Keyed by the
/// scaled polygon geometry + colours (in local coordinates, origin 0,0) so
/// scrolling never invalidates the cache while animated paths do.
fn cached_vector_polygon_meshes(
    ctx: &egui::Context,
    ops: &[VectorOp],
    scale: f32,
) -> Arc<Vec<egui::Mesh>> {
    let Some(key) = vector_polygon_key(ops, scale) else {
        return Arc::new(Vec::new());
    };
    let cache_id = egui::Id::unique(VECTOR_POLYGON_CACHE_ID);
    let hit = ctx.data_mut(|d| {
        let cache = d.get_temp_mut_or_default::<VectorPolygonCache>(cache_id);
        cache.tick = cache.tick.wrapping_add(1);
        let tick = cache.tick;
        cache.entries.get_mut(&key).map(|entry| {
            entry.last_used = tick;
            entry.meshes.clone()
        })
    });
    if let Some(meshes) = hit {
        return meshes;
    }
    let meshes = Arc::new(build_vector_polygon_meshes(ops, scale));
    ctx.data_mut(|d| {
        let cache = d.get_temp_mut_or_default::<VectorPolygonCache>(cache_id);
        cache.tick = cache.tick.wrapping_add(1);
        let tick = cache.tick;
        cache.entries.insert(
            key,
            VectorPolygonEntry {
                meshes: meshes.clone(),
                last_used: tick,
            },
        );
        if cache.entries.len() > MAX_CACHED_VECTOR_POLYGONS {
            let mut by_age: Vec<(VectorPolygonKey, u64)> = cache
                .entries
                .iter()
                .map(|(k, e)| (*k, e.last_used))
                .collect();
            by_age.sort_by_key(|(_, tick)| *tick);
            let remove_count =
                cache.entries.len() - MAX_CACHED_VECTOR_POLYGONS / 2;
            for (old_key, _) in by_age.into_iter().take(remove_count) {
                cache.entries.remove(&old_key);
            }
        }
    });
    meshes
}

fn hash_canvas_gradient(h: &mut u64, gradient: &Option<CanvasGradient>) {
    match gradient {
        None => hash_bits(h, 0),
        Some(g) => {
            hash_bits(h, 1);
            hash_bits(h, g.radial as u32);
            for v in [g.x0, g.y0, g.r0, g.x1, g.y1, g.r1] {
                hash_f32(h, v);
            }
            hash_bits(h, g.stops.len() as u32);
            for stop in &g.stops {
                hash_f32(h, stop.offset);
                hash_bits(h, pack_color(stop.color));
            }
        }
    }
}

fn canvas_polygon_key(ops: &[CanvasOp]) -> Option<VectorPolygonKey> {
    let mut count = 0u32;
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    hash_bits(&mut h, 2);
    for op in ops {
        if let CanvasOp::Polygon {
            points,
            color,
            gradient,
        } = op
        {
            count = count.saturating_add(1);
            hash_bits(&mut h, points.len() as u32);
            for (x, y) in points {
                hash_f32(&mut h, *x);
                hash_f32(&mut h, *y);
            }
            hash_bits(&mut h, pack_color(*color));
            hash_canvas_gradient(&mut h, gradient);
        }
    }
    if count == 0 {
        None
    } else {
        Some(VectorPolygonKey {
            tag: 2,
            hash: h,
            count,
        })
    }
}

/// Build local-space (canvas coordinate) meshes for every Canvas2D Polygon op,
/// one slot per Polygon op so the paint loop can keep original op ordering.
fn build_canvas_polygon_meshes(ops: &[CanvasOp]) -> Vec<egui::Mesh> {
    let mut out = Vec::new();
    for op in ops {
        if let CanvasOp::Polygon {
            points,
            color,
            gradient,
        } = op
        {
            if points.len() < 3
                || points.len() > MAX_POLYGON_POINTS
                || (color.a == 0 && gradient.is_none())
            {
                out.push(egui::Mesh::default());
                continue;
            }
            let local: Vec<egui::Pos2> =
                points.iter().map(|(x, y)| pos2(*x, *y)).collect();
            let mesh = match gradient {
                Some(g) => polygon_mesh_with(&local, |p| {
                    color32(canvas_gradient_color(g, p.x, p.y))
                }),
                None => polygon_mesh(&local, color32(*color)),
            };
            out.push(mesh);
        }
    }
    out
}

/// Cache Canvas2D polygon triangulations across frames (solid fills and
/// gradients, since gradient colours depend only on canvas coordinates).
fn cached_canvas_polygon_meshes(ctx: &egui::Context, ops: &[CanvasOp]) -> Arc<Vec<egui::Mesh>> {
    let Some(key) = canvas_polygon_key(ops) else {
        return Arc::new(Vec::new());
    };
    let cache_id = egui::Id::unique(VECTOR_POLYGON_CACHE_ID);
    let hit = ctx.data_mut(|d| {
        let cache = d.get_temp_mut_or_default::<VectorPolygonCache>(cache_id);
        cache.tick = cache.tick.wrapping_add(1);
        let tick = cache.tick;
        cache.entries.get_mut(&key).map(|entry| {
            entry.last_used = tick;
            entry.meshes.clone()
        })
    });
    if let Some(meshes) = hit {
        return meshes;
    }
    let meshes = Arc::new(build_canvas_polygon_meshes(ops));
    ctx.data_mut(|d| {
        let cache = d.get_temp_mut_or_default::<VectorPolygonCache>(cache_id);
        cache.tick = cache.tick.wrapping_add(1);
        let tick = cache.tick;
        cache.entries.insert(
            key,
            VectorPolygonEntry {
                meshes: meshes.clone(),
                last_used: tick,
            },
        );
        if cache.entries.len() > MAX_CACHED_VECTOR_POLYGONS {
            let mut by_age: Vec<(VectorPolygonKey, u64)> = cache
                .entries
                .iter()
                .map(|(k, e)| (*k, e.last_used))
                .collect();
            by_age.sort_by_key(|(_, tick)| *tick);
            let remove_count =
                cache.entries.len() - MAX_CACHED_VECTOR_POLYGONS / 2;
            for (old_key, _) in by_age.into_iter().take(remove_count) {
                cache.entries.remove(&old_key);
            }
        }
    });
    meshes
}


/// Map an item-local clip rect through the residual item transform and take
/// its screen-space AABB (conservative clip for rotated/skewed ancestors).
fn mapped_clip_rect(
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    t: ItemTransform,
    origin: egui::Pos2,
    zoom: f32,
) -> egui::Rect {
    if !x.is_finite()
        || !y.is_finite()
        || !w.is_finite()
        || !h.is_finite()
        || !zoom.is_finite()
        || zoom <= 0.0
        || !t.is_finite()
    {
        return egui::Rect::NOTHING;
    }
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for (px, py) in [(x, y), (x + w, y), (x + w, y + h), (x, y + h)] {
        let (dx, dy) = t.apply_point(px, py);
        let sx = origin.x + dx * zoom;
        let sy = origin.y + dy * zoom;
        if !sx.is_finite() || !sy.is_finite() {
            return egui::Rect::NOTHING;
        }
        min_x = min_x.min(sx);
        min_y = min_y.min(sy);
        max_x = max_x.max(sx);
        max_y = max_y.max(sy);
    }
    egui::Rect::from_min_max(pos2(min_x, min_y), pos2(max_x, max_y))
}

/// Screen mapping for one item: residual affine (document CSS px -> CSS px),
/// then page/fixed origin and zoom.
#[derive(Clone, Copy, Debug)]
struct PaintXform {
    origin: egui::Pos2,
    zoom: f32,
    t: ItemTransform,
}

impl PaintXform {
    fn new(origin: egui::Pos2, zoom: f32, t: ItemTransform) -> Self {
        Self { origin, zoom, t }
    }

    fn map(&self, x: f32, y: f32) -> egui::Pos2 {
        let (px, py) = self.t.apply_point(x, y);
        pos2(self.origin.x + px * self.zoom, self.origin.y + py * self.zoom)
    }

    fn screen_scale(&self) -> f32 {
        self.t.unit_scale() * self.zoom
    }

    fn rotation_rad(&self) -> f32 {
        self.t.m21.atan2(self.t.m11)
    }

    fn is_similarity(&self) -> bool {
        let a = self.t.m11;
        let b = self.t.m21;
        let c = self.t.m12;
        let d = self.t.m22;
        if !(a.is_finite() && b.is_finite() && c.is_finite() && d.is_finite()) {
            return false;
        }
        let l0 = a * a + b * b;
        let l1 = c * c + d * d;
        let dot = a * c + b * d;
        let det = a * d - b * c;
        let scale = l0.max(l1).max(1e-9);
        dot.abs() <= 1e-4 * scale
            && (l0 - l1).abs() <= 1e-4 * scale
            && det > 0.0
    }

    fn is_axis_aligned(&self) -> bool {
        self.t.m12.abs() <= 1e-5 && self.t.m21.abs() <= 1e-5
    }
}

fn points_bounds(points: &[egui::Pos2]) -> Option<egui::Rect> {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for p in points {
        if !p.x.is_finite() || !p.y.is_finite() {
            return None;
        }
        min_x = min_x.min(p.x);
        min_y = min_y.min(p.y);
        max_x = max_x.max(p.x);
        max_y = max_y.max(p.y);
    }
    if !min_x.is_finite() {
        None
    } else {
        Some(egui::Rect::from_min_max(pos2(min_x, min_y), pos2(max_x, max_y)))
    }
}

fn xf_rect_polygon(
    xf: PaintXform,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
) -> Option<Vec<egui::Pos2>> {
    if !x.is_finite()
        || !y.is_finite()
        || !w.is_finite()
        || !h.is_finite()
        || w <= 0.0
        || h <= 0.0
    {
        return None;
    }
    let radius = if radius.is_finite() {
        radius.max(0.0)
    } else {
        0.0
    };
    let local_rect = egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(w, h));
    let local = if radius > 0.25 {
        rounded_rect_polygon(local_rect, radius).unwrap_or_else(|| {
            vec![
                pos2(0.0, 0.0),
                pos2(w, 0.0),
                pos2(w, h),
                pos2(0.0, h),
            ]
        })
    } else {
        vec![pos2(0.0, 0.0), pos2(w, 0.0), pos2(w, h), pos2(0.0, h)]
    };
    let mut out = Vec::with_capacity(local.len());
    for p in local {
        let mapped = xf.map(x + p.x, y + p.y);
        if !mapped.x.is_finite() || !mapped.y.is_finite() {
            return None;
        }
        out.push(mapped);
    }
    Some(out)
}

fn paint_closed_outline(
    painter: &egui::Painter,
    points: &[egui::Pos2],
    width: f32,
    color: egui::Color32,
) {
    if points.len() < 2 || !width.is_finite() || width <= 0.0 || color.a() == 0 {
        return;
    }
    let stroke = Stroke::new(width.max(0.25), color);
    for i in 0..points.len() {
        let a = points[i];
        let b = points[(i + 1) % points.len()];
        if a.x.is_finite() && a.y.is_finite() && b.x.is_finite() && b.y.is_finite() {
            painter.line_segment([a, b], stroke);
        }
    }
}

fn append_transformed_mesh(
    dst: &mut egui::Mesh,
    src: &egui::Mesh,
    xf: PaintXform,
    offset_x: f32,
    offset_y: f32,
) {
    if src.vertices.is_empty() {
        return;
    }
    let mut verts = Vec::with_capacity(src.vertices.len());
    for v in &src.vertices {
        let p = xf.map(offset_x + v.pos.x, offset_y + v.pos.y);
        if !p.x.is_finite() || !p.y.is_finite() {
            return;
        }
        let mut nv = *v;
        nv.pos = p;
        verts.push(nv);
    }
    let base = dst.vertices.len() as u32;
    dst.vertices.extend(verts);
    for &idx in &src.indices {
        if let Some(new_idx) = idx.checked_add(base) {
            dst.indices.push(new_idx);
        }
    }
    dst.texture_id = src.texture_id;
}

fn paint_texture_quad(
    painter: &egui::Painter,
    texture_id: egui::TextureId,
    corners: [egui::Pos2; 4],
    uv: egui::Rect,
    tint: egui::Color32,
) {
    if corners
        .iter()
        .any(|p| !p.x.is_finite() || !p.y.is_finite())
    {
        return;
    }
    let uvs = [
        uv.left_top(),
        uv.right_top(),
        uv.right_bottom(),
        uv.left_bottom(),
    ];
    let mut mesh = egui::Mesh::default();
    mesh.texture_id = texture_id;
    for (p, u) in corners.iter().zip(uvs) {
        mesh.vertices.push(egui::epaint::Vertex {
            pos: *p,
            uv: u,
            color: tint,
        });
    }
    mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    painter.add(egui::Shape::mesh(mesh));
}

fn mapped_quad(xf: PaintXform, r: egui::Rect) -> [egui::Pos2; 4] {
    [
        xf.map(r.left(), r.top()),
        xf.map(r.right(), r.top()),
        xf.map(r.right(), r.bottom()),
        xf.map(r.left(), r.bottom()),
    ]
}

#[allow(clippy::too_many_arguments)]
fn paint_item_transformed(
    painter: &egui::Painter,
    item: &Item,
    origin: egui::Pos2,
    scale: f32,
    ctx: &egui::Context,
    tab_id: u64,
    images: &mut ImageCache,
    canvas_frames: &[Option<CanvasFrame>],
    canvas_generation: u64,
    transform: ItemTransform,
) {
    if !scale.is_finite() || scale <= 0.0 || !transform.is_finite() {
        return;
    }
    let xf = PaintXform::new(origin, scale, transform);
    let k = xf.screen_scale();
    match item {
        Item::Rect {
            x,
            y,
            w,
            h,
            color,
            gradient,
            radius,
            border_width,
            border_color,
        } => {
            let Some(poly) = xf_rect_polygon(xf, *x, *y, *w, *h, *radius) else {
                return;
            };
            let Some(bounds) = points_bounds(&poly) else {
                return;
            };
            if !rect_visible_in_clip(painter.clip_rect(), bounds, 4.0) {
                return;
            }
            if let Some(gradient) = gradient {
                let local_rect = egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(*w, *h));
                let clip_poly = if radius.is_finite() && *radius > 0.25 {
                    rounded_rect_polygon(local_rect, *radius)
                } else {
                    None
                };
                let mut local = egui::Mesh::default();
                append_gradient_mesh(
                    &mut local,
                    local_rect,
                    gradient,
                    20,
                    1.0,
                    clip_poly.as_deref(),
                );
                let mut screen = egui::Mesh::default();
                append_transformed_mesh(&mut screen, &local, xf, *x, *y);
                if !screen.is_empty() {
                    painter.add(egui::Shape::mesh(screen));
                }
            } else if color.a > 0 {
                fill_polygon(painter, &poly, color32(*color));
            }
            if *border_width > 0.001 {
                paint_closed_outline(
                    painter,
                    &poly,
                    (*border_width * k).max(1.0),
                    color32(*border_color),
                );
            }
        }
        Item::Text {
            x,
            y,
            text,
            width,
            size,
            color,
            bold,
            mono,
            underline,
            link: _,
            gradient,
            family,
            shadows,
            letter_spacing,
            ..
        } => {
            let pos = xf.map(*x, *y);
            let similarity = xf.is_similarity();
            let angle = if similarity {
                xf.rotation_rad()
            } else {
                xf.t.m21.atan2(xf.t.m11)
            };
            let k = k.max(0.0);
            let px = size * k;
            if !pos.x.is_finite()
                || !pos.y.is_finite()
                || !px.is_finite()
                || px <= 0.0
                || !k.is_finite()
                || k <= 0.0
            {
                return;
            }
            let ls = letter_spacing * k;
            let rotation = if angle.is_finite() && angle.abs() > 0.001 {
                Some(TextRotation {
                    angle_rad: angle,
                    pivot_screen: pos,
                })
            } else {
                None
            };
            let text_bounds = text_item_screen_bounds(
                pos,
                width * k,
                px,
                rotation,
                shadows,
                k,
            );
            if !rect_visible_in_clip(painter.clip_rect(), text_bounds, 4.0) {
                return;
            }
            let font = theme::page_font(px, *bold, *mono, family.as_deref());
            if gradient.is_none() && !shadows.is_empty() {
                paint_text_shadows(
                    painter,
                    pos,
                    text,
                    &font,
                    shadows,
                    k,
                    ctx,
                    ls,
                    rotation,
                );
            }
            if let Some(tg) = gradient {
                let box_left = pos.x + (tg.left - *x) * k;
                let box_width = (tg.width * k).max(1.0);
                let chars: Vec<char> = text.chars().collect();
                let widths = glyph_natural_widths(ctx, &chars, &font);
                let pens = glyph_pen_positions(pos.x, &widths, ls);
                let target_w = width * k;
                for (i, ch) in chars.iter().enumerate() {
                    let cw_scaled = widths.get(i).copied().unwrap_or(0.0);
                    let cx = pens.get(i).copied().unwrap_or(f32::NAN);
                    if !cx.is_finite() {
                        continue;
                    }
                    let glyph = ch.to_string();
                    if !shadows.is_empty() {
                        paint_text_shadows(
                            painter,
                            pos2(cx, pos.y),
                            &glyph,
                            &font,
                            shadows,
                            k,
                            ctx,
                            0.0,
                            rotation,
                        );
                    }
                    let t = if box_width > 0.001 {
                        ((cx + cw_scaled * 0.5 - box_left) / box_width).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let c = color32(tg.gradient.sample(t));
                    paint_text_run(
                        painter,
                        ctx,
                        pos2(cx, pos.y),
                        &glyph,
                        &font,
                        c,
                        rotation,
                    );
                }
                if *underline && target_w.is_finite() && target_w > 0.0 {
                    paint_text_underline(
                        painter,
                        ctx,
                        text,
                        &font,
                        pos,
                        target_w,
                        px,
                        ls,
                        rotation,
                        |screen_x| {
                            let local_x = pos.x + (screen_x - pos.x);
                            let t = if box_width > 0.001 {
                                ((local_x - box_left) / box_width).clamp(0.0, 1.0)
                            } else {
                                0.0
                            };
                            color32(tg.gradient.sample(t))
                        },
                    );
                }
                return;
            }
            let c = color32(*color);
            let spaced = ls.abs() > 0.001;
            if spaced {
                let chars: Vec<char> = text.chars().collect();
                let widths = glyph_natural_widths(ctx, &chars, &font);
                let pens = glyph_pen_positions(pos.x, &widths, ls);
                for (i, ch) in chars.iter().enumerate() {
                    let cx = pens.get(i).copied().unwrap_or(f32::NAN);
                    if !cx.is_finite() {
                        continue;
                    }
                    paint_text_run(
                        painter,
                        ctx,
                        pos2(cx, pos.y),
                        &ch.to_string(),
                        &font,
                        c,
                        rotation,
                    );
                }
            } else if rotation.is_none() {
                painter.text(pos, Align2::LEFT_TOP, text, font.clone(), c);
            } else {
                paint_text_run(painter, ctx, pos, text, &font, c, rotation);
            }
            if *underline {
                let line_w = width * k;
                if line_w.is_finite() && line_w > 0.0 {
                    paint_text_underline(
                        painter, ctx, text, &font, pos, line_w, px, ls, rotation, |_| c,
                    );
                }
            }
        }
        Item::Rule {
            x,
            y,
            w,
            color,
            thickness,
        } => {
            let p1 = xf.map(*x, *y);
            let p2 = xf.map(*x + *w, *y);
            let sw = thickness * k;
            if p1.x.is_finite()
                && p1.y.is_finite()
                && p2.x.is_finite()
                && p2.y.is_finite()
                && sw.is_finite()
            {
                painter.line_segment(
                    [p1, p2],
                    Stroke::new(sw.max(1.0), color32(*color)),
                );
            }
        }
        Item::Image {
            x,
            y,
            w,
            h,
            alt,
            src,
            link: _,
        } => {
            if !x.is_finite()
                || !y.is_finite()
                || !w.is_finite()
                || !h.is_finite()
                || *w <= 0.0
                || *h <= 0.0
            {
                return;
            }
            let box_rect = egui::Rect::from_min_size(pos2(*x, *y), vec2(*w, *h));
            let mapped_bounds = mapped_clip_rect(*x, *y, *w, *h, transform, origin, scale);
            if !rect_visible_in_clip(painter.clip_rect(), mapped_bounds, 2.0) {
                return;
            }
            let draw_image = |sx: f32,
                                  sy: f32,
                                  sw: f32,
                                  sh: f32,
                                  texture_id: egui::TextureId,
                                  tex_size: Vec2,
                                  mode: &str,
                                  repeat: &str,
                                  is_bg: bool| {
                let mut specs: Vec<(egui::Rect, egui::Rect)> = Vec::new();
                if is_bg {
                    let uv_all = egui::Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                    match mode {
                        "cover" => {
                            let fit = (sw / tex_size.x).max(sh / tex_size.y);
                            let size = tex_size * fit;
                            let draw_rect = egui::Rect::from_center_size(box_rect.center(), size);
                            let inter = draw_rect.intersect(box_rect);
                            if inter.width() > 0.0 && inter.height() > 0.0 {
                                let uv = egui::Rect::from_min_max(
                                    pos2(
                                        (inter.left() - draw_rect.left()) / draw_rect.width(),
                                        (inter.top() - draw_rect.top()) / draw_rect.height(),
                                    ),
                                    pos2(
                                        (inter.right() - draw_rect.left()) / draw_rect.width(),
                                        (inter.bottom() - draw_rect.top()) / draw_rect.height(),
                                    ),
                                );
                                specs.push((inter, uv));
                            }
                        }
                        "contain" => {
                            let fit = (sw / tex_size.x)
                                .min(sh / tex_size.y)
                                .max(0.0);
                            let size = tex_size * fit;
                            let draw_rect = egui::Rect::from_center_size(box_rect.center(), size);
                            let inter = draw_rect.intersect(box_rect);
                            if inter.width() > 0.0 && inter.height() > 0.0 {
                                let uv = egui::Rect::from_min_max(
                                    pos2(
                                        (inter.left() - draw_rect.left()) / draw_rect.width(),
                                        (inter.top() - draw_rect.top()) / draw_rect.height(),
                                    ),
                                    pos2(
                                        (inter.right() - draw_rect.left()) / draw_rect.width(),
                                        (inter.bottom() - draw_rect.top()) / draw_rect.height(),
                                    ),
                                );
                                specs.push((inter, uv));
                            }
                        }
                        _ => {
                            let tile_w = tex_size.x.max(4.0);
                            let tile_h = tex_size.y.max(4.0);
                            let cols = if repeat == "repeat-y" {
                                1
                            } else {
                                ((sw / tile_w).ceil() as usize).clamp(1, 512)
                            };
                            let rows = if repeat == "repeat-x" {
                                1
                            } else {
                                ((sh / tile_h).ceil() as usize).clamp(1, 512)
                            };
                            let mut drawn = 0usize;
                            'tiles: for row in 0..rows {
                                for col in 0..cols {
                                    if drawn >= 4096 {
                                        break 'tiles;
                                    }
                                    let pos = pos2(
                                        sx + col as f32 * tile_w,
                                        sy + row as f32 * tile_h,
                                    );
                                    let tile_rect = egui::Rect::from_min_size(
                                        pos,
                                        vec2(tile_w, tile_h),
                                    );
                                    let inter = tile_rect.intersect(box_rect);
                                    if inter.width() <= 0.0 || inter.height() <= 0.0 {
                                        continue;
                                    }
                                    let uv = egui::Rect::from_min_max(
                                        pos2(
                                            (inter.left() - tile_rect.left()) / tile_w,
                                            (inter.top() - tile_rect.top()) / tile_h,
                                        ),
                                        pos2(
                                            (inter.right() - tile_rect.left()) / tile_w,
                                            (inter.bottom() - tile_rect.top()) / tile_h,
                                        ),
                                    );
                                    specs.push((inter, uv));
                                    drawn += 1;
                                }
                            }
                            let _ = uv_all;
                        }
                    }
                } else {
                    let uv = egui::Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                    specs.push((box_rect, uv));
                }
                for (rect, uv) in specs {
                    let corners = mapped_quad(xf, rect);
                    paint_texture_quad(painter, texture_id, corners, uv, egui::Color32::WHITE);
                }
            };
            if let Some(spec) = alt.strip_prefix(foren_core::layout::BG_IMAGE_ALT_PREFIX) {
                if let Some(src) = src {
                    if let Some((texture_id, tex_size)) = images.image(ctx, src) {
                        if tex_size.x > 0.0 && tex_size.y > 0.0 {
                            let mut parts = spec.split(':');
                            let mode = parts.next().unwrap_or("auto");
                            let repeat = parts.next().unwrap_or("norepeat");
                            draw_image(
                                *x,
                                *y,
                                *w,
                                *h,
                                texture_id,
                                tex_size,
                                mode,
                                repeat,
                                true,
                            );
                        }
                    }
                }
                return;
            }
            if let Some(src) = src {
                if let Some((texture_id, tex_size)) = images.image(ctx, src) {
                    if tex_size.x > 0.0 && tex_size.y > 0.0 {
                        draw_image(
                            *x,
                            *y,
                            *w,
                            *h,
                            texture_id,
                            tex_size,
                            "fill",
                            "norepeat",
                            false,
                        );
                        return;
                    }
                }
            }
            // Loading/failed placeholder: draw a subtle transformed box
            // outline instead of leaking an axis-aligned untransformed image.
            if let Some(poly) = xf_rect_polygon(xf, *x, *y, *w, *h, 0.0) {
                paint_closed_outline(
                    painter,
                    &poly,
                    (1.0 * scale).max(1.0),
                    egui::Color32::from_rgba_unmultiplied(148, 163, 184, 160),
                );
                if !alt.is_empty() && *w > 8.0 && *h > 8.0 {
                    let c = egui::Color32::from_rgb(100, 116, 139);
                    let p = xf.map(*x + 2.0, *y + 2.0);
                    painter.text(p, Align2::LEFT_TOP, alt.as_str(), theme::page_font((*h * 0.6).max(8.0) * k, false, false, None), c);
                }
            }
            let _ = tab_id;
        }
        Item::GradientRect {
            x,
            y,
            w,
            h,
            gradient,
            radius,
            tile_w,
            tile_h,
            repeat_x,
            repeat_y,
            offset_x,
            offset_y,
        } => {
            if !x.is_finite()
                || !y.is_finite()
                || !w.is_finite()
                || !h.is_finite()
                || *w <= 0.5
                || *h <= 0.5
            {
                return;
            }
            let mapped_bounds = mapped_clip_rect(*x, *y, *w, *h, transform, origin, scale);
            if !rect_visible_in_clip(painter.clip_rect(), mapped_bounds, 2.0) {
                return;
            }
            let local_box = egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(*w, *h));
            let radius_css = if radius.is_finite() {
                (*radius).max(0.0)
            } else {
                0.0
            };
            let clip_poly = if radius_css > 0.25 {
                rounded_rect_polygon(local_box, radius_css).unwrap_or_else(|| {
                    vec![
                        pos2(0.0, 0.0),
                        pos2(*w, 0.0),
                        pos2(*w, *h),
                        pos2(0.0, *h),
                    ]
                })
            } else {
                vec![
                    pos2(0.0, 0.0),
                    pos2(*w, 0.0),
                    pos2(*w, *h),
                    pos2(0.0, *h),
                ]
            };
            let mut tile: Option<Vec2> = match (tile_w, tile_h) {
                (Some(tw), Some(th))
                    if tw.is_finite() && th.is_finite() && *tw > 0.0 && *th > 0.0 =>
                {
                    Some(vec2(*tw, *th))
                }
                (Some(tw), None) if tw.is_finite() && *tw > 0.0 => {
                    let tw_css = *tw;
                    Some(vec2(tw_css, (tw_css * (*h / *w)).max(4.0 / scale.max(1.0))))
                }
                (None, Some(th)) if th.is_finite() && *th > 0.0 => {
                    let th_css = *th;
                    Some(vec2((th_css * (*w / *h)).max(4.0 / scale.max(1.0)), th_css))
                }
                _ => None,
            };
            let ox = if offset_x.is_finite() { *offset_x } else { 0.0 };
            let oy = if offset_y.is_finite() { *offset_y } else { 0.0 };
            if tile.is_none() && (ox.abs() > 0.001 || oy.abs() > 0.001) {
                tile = Some(vec2(*w, *h));
            }
            let mut local_mesh = egui::Mesh::default();
            if let Some(tile) = tile {
                let tw = tile.x.max(1.0);
                let th = tile.y.max(1.0);
                let clamp_k = |v: f32| -> i64 { v.clamp(-1_000_000.0, 1_000_000.0) as i64 };
                let (k_min_x, k_max_x) = if *repeat_x {
                    (
                        clamp_k(((0.0 - ox) / tw).floor()) - 1,
                        clamp_k(((*w - ox) / tw).ceil()) + 1,
                    )
                } else {
                    (0, 0)
                };
                let (k_min_y, k_max_y) = if *repeat_y {
                    (
                        clamp_k(((0.0 - oy) / th).floor()) - 1,
                        clamp_k(((*h - oy) / th).ceil()) + 1,
                    )
                } else {
                    (0, 0)
                };
                let tile_count_est = (k_max_x.saturating_sub(k_min_x).saturating_add(1))
                    .saturating_mul(k_max_y.saturating_sub(k_min_y).saturating_add(1));
                let grid = if tile_count_est > 256 {
                    4
                } else if tile_count_est <= 1 {
                    20
                } else {
                    16
                };
                let mut tiles = 0usize;
                'tiles: for ky in k_min_y..=k_max_y {
                    for kx in k_min_x..=k_max_x {
                        if tiles >= 6000 {
                            break 'tiles;
                        }
                        let tx = ox + kx as f32 * tw;
                        let ty = oy + ky as f32 * th;
                        let tr = egui::Rect::from_min_size(pos2(tx, ty), vec2(tw, th));
                        if tr.right() <= 0.0
                            || tr.left() >= *w
                            || tr.bottom() <= 0.0
                            || tr.top() >= *h
                        {
                            continue;
                        }
                        // Build the full tile gradient (so phase/origin stays
                        // per-tile) clipped to the border-box polygon.
                        append_gradient_mesh(
                            &mut local_mesh,
                            tr,
                            gradient,
                            grid,
                            1.0,
                            Some(clip_poly.as_slice()),
                        );
                        tiles += 1;
                    }
                }
            } else {
                append_gradient_mesh(
                    &mut local_mesh,
                    local_box,
                    gradient,
                    20,
                    1.0,
                    Some(clip_poly.as_slice()),
                );
            }
            let mut screen = egui::Mesh::default();
            append_transformed_mesh(&mut screen, &local_mesh, xf, *x, *y);
            if !screen.is_empty() {
                painter.add(egui::Shape::mesh(screen));
            }
        }
        Item::BoxShadow {
            x,
            y,
            w,
            h,
            radius,
            offset_x,
            offset_y,
            blur,
            spread,
            color,
            inset,
        } => {
            if color.a == 0
                || !x.is_finite()
                || !y.is_finite()
                || !w.is_finite()
                || !h.is_finite()
                || *w <= 0.0
                || *h <= 0.0
            {
                return;
            }
            let c = color32(*color);
            let radius = if radius.is_finite() { radius.max(0.0) } else { 0.0 };
            if *inset {
                let ix = *x + if offset_x.is_finite() { *offset_x } else { 0.0 };
                let iy = *y + if offset_y.is_finite() { *offset_y } else { 0.0 };
                let Some(poly) = xf_rect_polygon(xf, ix, iy, *w, *h, radius) else {
                    return;
                };
                let blur_px = ((blur.max(0.0) + spread.max(0.0)) * k).max(0.0);
                let layers = inset_shadow_layers(blur_px, color.a);
                let inner_poly = poly.clone();
                for (width, alpha) in layers {
                    let lc = egui::Color32::from_rgba_unmultiplied(
                        color.r,
                        color.g,
                        color.b,
                        alpha,
                    );
                    paint_closed_outline(painter, &inner_poly, width, lc);
                }
                return;
            }
            let ex = *x + *offset_x - *spread;
            let ey = *y + *offset_y - *spread;
            let ew = *w + 2.0 * *spread;
            let eh = *h + 2.0 * *spread;
            if !ex.is_finite()
                || !ey.is_finite()
                || !ew.is_finite()
                || !eh.is_finite()
                || ew <= 0.0
                || eh <= 0.0
            {
                return;
            }
            let corner = if radius > 0.0 {
                (radius + *spread)
                    .max(0.0)
                    .min(ew * 0.5)
                    .min(eh * 0.5)
            } else {
                0.0
            };
            let Some(poly) = xf_rect_polygon(xf, ex, ey, ew, eh, corner) else {
                return;
            };
            let Some(bounds) = points_bounds(&poly) else {
                return;
            };
            if !rect_visible_in_clip(painter.clip_rect(), bounds, blur.max(0.0) * k + 8.0) {
                return;
            }
            let blur_px = (blur.max(0.0) * k).max(0.0);
            if blur_px > 0.75 {
                // Soft approximation: a few expanded translucent polygon
                // layers behind the core shadow.
                let center = bounds.center();
                let expand = |factor: f32, p: egui::Pos2| -> egui::Pos2 {
                    center + (p - center) * factor
                };
                for (factor, alpha_scale) in [(1.18_f32, 0.18_f32), (1.09_f32, 0.30_f32)] {
                    let layer_pts: Vec<egui::Pos2> = poly
                        .iter()
                        .map(|&p| expand(factor, p))
                        .collect();
                    let alpha = (color.a as f32 * alpha_scale).round().clamp(0.0, 255.0) as u8;
                    let lc = egui::Color32::from_rgba_unmultiplied(
                        color.r,
                        color.g,
                        color.b,
                        alpha,
                    );
                    fill_polygon(painter, &layer_pts, lc);
                }
            }
            fill_polygon(painter, &poly, c);
        }
        Item::Canvas {
            index,
            x,
            y,
            w,
            h,
            behind: _,
        } => {
            if !x.is_finite()
                || !y.is_finite()
                || !w.is_finite()
                || !h.is_finite()
                || *w <= 0.0
                || *h <= 0.0
            {
                return;
            }
            if xf.is_axis_aligned()
                && transform.m11 > 0.0
                && transform.m22 > 0.0
            {
                let r = mapped_clip_rect(*x, *y, *w, *h, transform, origin, scale);
                if r.width().is_finite()
                    && r.height().is_finite()
                    && r.width() > 0.0
                    && r.height() > 0.0
                {
                    if let Some(Some(frame)) = canvas_frames.get(*index) {
                        paint_canvas_frame(
                            painter,
                            ctx,
                            tab_id,
                            *index,
                            canvas_generation,
                            frame,
                            r,
                            images,
                        );
                    }
                }
            } else {
                // Rotated/skewed canvas: draw vector ops through the affine
                // mapping; pixel textures fall back to their mapped AABB.
                if let Some(Some(frame)) = canvas_frames.get(*index) {
                    paint_canvas_frame_transformed(
                        painter,
                        ctx,
                        tab_id,
                        *index,
                        canvas_generation,
                        frame,
                        xf,
                        *x,
                        *y,
                        *w,
                        *h,
                    );
                }
            }
        }
        Item::Vector { ops, behind: _ } => {
            if ops.is_empty() || !k.is_finite() || k <= 0.0 {
                return;
            }
            let similarity = xf.is_similarity();
            let mut polygon_index = 0usize;
            let mut cached_polygons: Option<Arc<Vec<egui::Mesh>>> = None;
            for op in ops {
                match op {
                    VectorOp::Line {
                        x1,
                        y1,
                        x2,
                        y2,
                        width,
                        color,
                    } => {
                        if color.a == 0
                            || !x1.is_finite()
                            || !y1.is_finite()
                            || !x2.is_finite()
                            || !y2.is_finite()
                            || !width.is_finite()
                        {
                            continue;
                        }
                        let p1 = xf.map(*x1, *y1);
                        let p2 = xf.map(*x2, *y2);
                        let sw = width * k;
                        if p1.x.is_finite()
                            && p1.y.is_finite()
                            && p2.x.is_finite()
                            && p2.y.is_finite()
                            && sw.is_finite()
                        {
                            painter.line_segment(
                                [p1, p2],
                                Stroke::new(sw.max(0.25), color32(*color)),
                            );
                        }
                    }
                    VectorOp::Circle { cx, cy, r, color } => {
                        if color.a == 0
                            || !cx.is_finite()
                            || !cy.is_finite()
                            || !r.is_finite()
                            || *r <= 0.0
                        {
                            continue;
                        }
                        let center = xf.map(*cx, *cy);
                        if !center.x.is_finite() || !center.y.is_finite() {
                            continue;
                        }
                        if similarity {
                            let rr = r * k;
                            if rr.is_finite() && rr > 0.0 {
                                painter.circle_filled(center, rr.max(0.2), color32(*color));
                            }
                        } else {
                            const SEG: usize = 32;
                            let mut pts = Vec::with_capacity(SEG);
                            for i in 0..SEG {
                                let a = std::f32::consts::TAU * i as f32 / SEG as f32;
                                pts.push(xf.map(*cx + r * a.cos(), *cy + r * a.sin()));
                            }
                            fill_polygon(painter, &pts, color32(*color));
                        }
                    }
                    VectorOp::Polygon { points, color } => {
                        let idx = polygon_index;
                        polygon_index += 1;
                        if color.a == 0 || points.len() < 3 || points.len() > MAX_POLYGON_POINTS
                        {
                            continue;
                        }
                        if similarity {
                            // Reuse cached local mesh translation/rotation via
                            // transformed vertices.
                            let meshes = cached_polygons.get_or_insert_with(|| {
                                cached_vector_polygon_meshes(ctx, ops, scale)
                            });
                            if let Some(local) = meshes.get(idx) {
                                if !local.is_empty() {
                                    let mut mesh = egui::Mesh::default();
                                    for v in &local.vertices {
                                        // local mesh coords are item CSS px * zoom
                                        let px = origin.x + v.pos.x;
                                        let py = origin.y + v.pos.y;
                                        // Convert back to CSS item coords then
                                        // map through residual rotation/scale.
                                        let cx = (px - origin.x) / scale;
                                        let cy = (py - origin.y) / scale;
                                        let p = xf.map(cx, cy);
                                        if !p.x.is_finite() || !p.y.is_finite() {
                                            mesh.vertices.clear();
                                            break;
                                        }
                                        let mut nv = *v;
                                        nv.pos = p;
                                        mesh.vertices.push(nv);
                                    }
                                    if !mesh.vertices.is_empty() && mesh.indices.is_empty() {
                                        mesh.indices = local.indices.clone();
                                        mesh.texture_id = local.texture_id;
                                    }
                                    if !mesh.is_empty() {
                                        painter.add(egui::Shape::mesh(mesh));
                                    }
                                    continue;
                                }
                            }
                        }
                        let screen: Vec<egui::Pos2> = points
                            .iter()
                            .map(|(x, y)| xf.map(*x, *y))
                            .collect();
                        fill_polygon(painter, &screen, color32(*color));
                    }
                }
            }
        }
        Item::PushClip { .. } | Item::PopClip | Item::PushFixed | Item::PopFixed => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_item(
    painter: &egui::Painter,
    item: &Item,
    origin: egui::Pos2,
    scale: f32,
    ctx: &egui::Context,
    tab_id: u64,
    images: &mut ImageCache,
    canvas_frames: &[Option<CanvasFrame>],
    canvas_generation: u64,
    transform: ItemTransform,
) {
    let transform = if transform.is_finite() {
        transform
    } else {
        ItemTransform::IDENTITY
    };
    if transform.is_identity() {
        paint_item_identity(
            painter,
            item,
            origin,
            scale,
            ctx,
            tab_id,
            images,
            canvas_frames,
            canvas_generation,
        );
    } else if transform.is_translation() {
        // Residual pure-translation (transform-origin/order correction):
        // identical to shifting the item origin, preserving blur/placeholder
        // rendering exactly.
        let shifted = pos2(
            origin.x + transform.tx * scale,
            origin.y + transform.ty * scale,
        );
        paint_item_identity(
            painter,
            item,
            shifted,
            scale,
            ctx,
            tab_id,
            images,
            canvas_frames,
            canvas_generation,
        );
    } else {
        paint_item_transformed(
            painter,
            item,
            origin,
            scale,
            ctx,
            tab_id,
            images,
            canvas_frames,
            canvas_generation,
            transform,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_item_identity(
    painter: &egui::Painter,
    item: &Item,
    origin: egui::Pos2,
    scale: f32,
    ctx: &egui::Context,
    tab_id: u64,
    images: &mut ImageCache,
    canvas_frames: &[Option<CanvasFrame>],
    canvas_generation: u64,
) {
    match item {
        Item::Rect {
            x,
            y,
            w,
            h,
            color,
            gradient,
            radius,
            border_width,
            border_color,
        } => {
            let rw = w * scale;
            let rh = h * scale;
            let rx = origin.x + x * scale;
            let ry = origin.y + y * scale;
            if !rw.is_finite()
                || !rh.is_finite()
                || !rx.is_finite()
                || !ry.is_finite()
                || rw <= 0.0
                || rh <= 0.0
            {
                return;
            }
            let r = egui::Rect::from_min_size(pos2(rx, ry), vec2(rw, rh));
            if !rect_visible_in_clip(painter.clip_rect(), r, 2.0) {
                return;
            }
            let radius_px = if radius.is_finite() {
                (radius * scale).max(0.0)
            } else {
                0.0
            };
            let cr = CornerRadius::same(radius_px.round().clamp(0.0, 255.0) as u8);
            if let Some(gradient) = gradient {
                paint_gradient(painter, ctx, r, gradient, radius_px, scale);
                if *border_width > 0.0 {
                    painter.rect_stroke(
                        r,
                        cr,
                        Stroke::new((border_width * scale).max(1.0), color32(*border_color)),
                        StrokeKind::Inside,
                    );
                }
            } else if *border_width > 0.0 {
                painter.rect(
                    r,
                    cr,
                    color32(*color),
                    Stroke::new((border_width * scale).max(1.0), color32(*border_color)),
                    StrokeKind::Inside,
                );
            } else if color.a > 0 {
                painter.rect_filled(r, cr, color32(*color));
            }
        }
        Item::Text {
            x,
            y,
            text,
            width,
            size,
            color,
            bold,
            mono,
            underline,
            gradient,
            family,
            shadows,
            letter_spacing,
            rotation_deg,
            pivot_x,
            pivot_y,
            ..
        } => {
            let pos = pos2(origin.x + x * scale, origin.y + y * scale);
            let px = size * scale;
            if !pos.x.is_finite() || !pos.y.is_finite() || !px.is_finite() || px <= 0.0 {
                return;
            }
            let ls = if letter_spacing.is_finite() {
                *letter_spacing * scale
            } else {
                0.0
            };
            let spaced = ls.abs() > 0.001;
            let rotation = if rotation_deg.is_finite()
                && pivot_x.is_finite()
                && pivot_y.is_finite()
                && rotation_deg.abs() > 0.001
            {
                let pivot_screen =
                    pos2(origin.x + *pivot_x * scale, origin.y + *pivot_y * scale);
                if pivot_screen.x.is_finite() && pivot_screen.y.is_finite() {
                    Some(TextRotation {
                        angle_rad: rotation_deg.to_radians(),
                        pivot_screen,
                    })
                } else {
                    None
                }
            } else {
                None
            };
            let text_bounds = text_item_screen_bounds(
                pos,
                width * scale,
                px,
                rotation,
                shadows,
                scale,
            );
            if !rect_visible_in_clip(painter.clip_rect(), text_bounds, 4.0) {
                return;
            }
            let font = theme::page_font(px, *bold, *mono, family.as_deref());
            if gradient.is_none() && !shadows.is_empty() {
                paint_text_shadows(
                    painter, pos, text, &font, shadows, scale, ctx, ls, rotation,
                );
            }
            if let Some(tg) = gradient {
                let box_left = origin.x + tg.left * scale;
                let box_width = (tg.width * scale).max(1.0);
                let chars: Vec<char> = text.chars().collect();
                let widths = glyph_natural_widths(ctx, &chars, &font);
                let pens = glyph_pen_positions(pos.x, &widths, ls);
                let target_w = width * scale;
                for (i, ch) in chars.iter().enumerate() {
                    // Natural per-glyph advance plus CSS letter-spacing. Fitting
                    // per-character layouts to the whole-string width shrinks
                    // advance positions when the font applies kerning.
                    let cw_scaled = widths.get(i).copied().unwrap_or(0.0);
                    let cx = pens.get(i).copied().unwrap_or(f32::NAN);
                    if !cx.is_finite() {
                        continue;
                    }
                    let glyph = ch.to_string();
                    // Gradient text is drawn per glyph; paint each glyph's shadows
                    // at the same pen position so kerning/spacing cannot detach the
                    // shadow from the glyph.
                    if !shadows.is_empty() {
                        paint_text_shadows(
                            painter,
                            pos2(cx, pos.y),
                            &glyph,
                            &font,
                            shadows,
                            scale,
                            ctx,
                            0.0,
                            rotation,
                        );
                    }
                    let t = if box_width > 0.001 {
                        ((cx + cw_scaled * 0.5 - box_left) / box_width).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let c = color32(tg.gradient.sample(t));
                    paint_text_run(
                        painter,
                        ctx,
                        pos2(cx, pos.y),
                        &glyph,
                        &font,
                        c,
                        rotation,
                    );
                }
                if *underline && target_w.is_finite() && target_w > 0.0 {
                    paint_text_underline(
                        painter,
                        ctx,
                        text,
                        &font,
                        pos,
                        target_w,
                        px,
                        ls,
                        rotation,
                        |screen_x| {
                            let t = if box_width > 0.001 {
                                ((screen_x - box_left) / box_width).clamp(0.0, 1.0)
                            } else {
                                0.0
                            };
                            color32(tg.gradient.sample(t))
                        },
                    );
                }
                return;
            }
            let c = color32(*color);
            if spaced {
                // Letter-spaced text is laid out glyph-by-glyph with natural
                // metrics + letter-spacing; whole-string shaping is skipped.
                let chars: Vec<char> = text.chars().collect();
                let widths = glyph_natural_widths(ctx, &chars, &font);
                let pens = glyph_pen_positions(pos.x, &widths, ls);
                for (i, ch) in chars.iter().enumerate() {
                    let cx = pens.get(i).copied().unwrap_or(f32::NAN);
                    if !cx.is_finite() {
                        continue;
                    }
                    paint_text_run(
                        painter,
                        ctx,
                        pos2(cx, pos.y),
                        &ch.to_string(),
                        &font,
                        c,
                        rotation,
                    );
                }
            } else if rotation.is_none() {
                // Fast path: unrotated, unspaced, ungradiented whole-string text.
                painter.text(pos, Align2::LEFT_TOP, text, font.clone(), c);
            } else {
                paint_text_run(painter, ctx, pos, text, &font, c, rotation);
            }
            if *underline {
                let line_w = width * scale;
                if line_w.is_finite() && line_w > 0.0 {
                    paint_text_underline(
                        painter, ctx, text, &font, pos, line_w, px, ls, rotation, |_| c,
                    );
                }
            }
        }
        Item::Rule {
            x,
            y,
            w,
            color,
            thickness,
        } => {
            let y_px = origin.y + y * scale;
            let x0 = origin.x + x * scale;
            let x1 = origin.x + (x + w) * scale;
            let stroke_w = thickness * scale;
            if !y_px.is_finite()
                || !x0.is_finite()
                || !x1.is_finite()
                || !stroke_w.is_finite()
            {
                return;
            }
            painter.line_segment(
                [pos2(x0, y_px), pos2(x1, y_px)],
                Stroke::new(stroke_w.max(1.0), color32(*color)),
            );
        }
        Item::Image {
            x,
            y,
            w,
            h,
            alt,
            src,
            link: _,
        } => {
            let ix = origin.x + x * scale;
            let iy = origin.y + y * scale;
            let iw = w * scale;
            let ih = h * scale;
            if !ix.is_finite()
                || !iy.is_finite()
                || !iw.is_finite()
                || !ih.is_finite()
                || iw <= 0.0
                || ih <= 0.0
            {
                return;
            }
            let r = egui::Rect::from_min_size(pos2(ix, iy), vec2(iw, ih));
            if !rect_visible_in_clip(painter.clip_rect(), r, 2.0) {
                return;
            }
            // CSS background images are emitted by layout with a sentinel alt
            // "\u{1}bg:<mode>:<repeat>" (mode auto|cover|contain, repeat
            // repeat|repeat-x|repeat-y|norepeat). They never show a broken-image
            // placeholder; until decoded (or if loading fails) they paint nothing.
            if let Some(spec) = alt.strip_prefix(foren_core::layout::BG_IMAGE_ALT_PREFIX) {
                if let Some(src) = src {
                    if let Some((texture_id, tex_size)) = images.image(ctx, src) {
                        if tex_size.x > 0.0 && tex_size.y > 0.0 {
                            let mut parts = spec.split(':');
                            let mode = parts.next().unwrap_or("auto");
                            let repeat = parts.next().unwrap_or("norepeat");
                            paint_background_image(
                                painter,
                                r,
                                texture_id,
                                tex_size,
                                mode,
                                repeat,
                                scale,
                            );
                        }
                    }
                }
                return;
            }
            if let Some(src) = src {
                if let Some((texture_id, tex_size)) = images.image(ctx, src) {
                    if tex_size.x > 0.0 && tex_size.y > 0.0 {
                        // CSS replaced elements default to `object-fit: fill`,
                        // stretching the image to the laid-out content box.
                        painter.image(
                            texture_id,
                            r,
                            egui::Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                            Color32::WHITE,
                        );
                        return;
                    }
                }
            }
            let failed = match src.as_deref() {
                Some(src) => images.failed(src),
                None => true,
            };
            let loading = match src.as_deref() {
                Some(src) => images.is_loading(src),
                None => false,
            };
            let fill = if loading {
                Color32::from_rgb(241, 245, 249)
            } else {
                Color32::from_rgb(226, 232, 240)
            };
            let border = Color32::from_rgb(148, 163, 184);
            let cr = (4.0 * scale).round().clamp(0.0, 255.0) as u8;
            painter.rect(
                r,
                CornerRadius::same(cr),
                fill,
                Stroke::new(1.0, border),
                StrokeKind::Inside,
            );
            let alt_text = alt.trim();
            let pad = (5.0 * scale).max(1.0);
            let inner = egui::Rect::from_min_max(
                pos2(r.left() + pad, r.top() + pad),
                pos2(r.right() - pad, r.bottom() - pad),
            );
            if !alt_text.is_empty() && inner.width() > 2.0 && inner.height() > 2.0 {
                let font_px = (13.0 * scale).clamp(8.0, 32.0);
                let text_color = if failed {
                    Color32::from_rgb(51, 65, 85)
                } else {
                    Color32::from_rgb(100, 116, 139)
                };
                let clipped = painter.with_clip_rect(inner);
                let label = widgets::truncate(alt_text, 240);
                let font = theme::page_font(font_px, false, false, None);
                let galley = clipped.layout(label, font, text_color, inner.width());
                let gsize = galley.size();
                let gpos = pos2(
                    r.center().x - gsize.x * 0.5,
                    r.center().y - gsize.y * 0.5,
                );
                if gpos.x.is_finite() && gpos.y.is_finite() {
                    clipped.galley(gpos, galley, text_color);
                }
            } else if inner.width() >= 8.0 && inner.height() >= 8.0 {
                // Empty alt attribute: decorative/semantic placeholder icon.
                let icon_color = if loading {
                    Color32::from_rgb(148, 163, 184)
                } else {
                    Color32::from_rgb(100, 116, 139)
                };
                paint_missing_image_icon(painter.with_clip_rect(inner), r, icon_color);
            }
        }
        Item::GradientRect {
            x,
            y,
            w,
            h,
            gradient,
            radius,
            tile_w,
            tile_h,
            repeat_x,
            repeat_y,
            offset_x,
            offset_y,
        } => {
            let rx = origin.x + x * scale;
            let ry = origin.y + y * scale;
            let rw = w * scale;
            let rh = h * scale;
            if !rx.is_finite()
                || !ry.is_finite()
                || !rw.is_finite()
                || !rh.is_finite()
                || rw <= 0.5
                || rh <= 0.5
            {
                return;
            }
            let r = egui::Rect::from_min_size(pos2(rx, ry), vec2(rw, rh));
            if !rect_visible_in_clip(painter.clip_rect(), r, 2.0) {
                return;
            }
            let clipped = painter.with_clip_rect(r);
            let radius_px = if radius.is_finite() {
                (radius * scale).max(0.0)
            } else {
                0.0
            };
            let clip_poly = if radius_px > 0.25 {
                rounded_rect_polygon(r, radius_px)
            } else {
                None
            };
            let clip_sign = clip_poly
                .as_deref()
                .map(convex_polygon_orientation)
                .unwrap_or(1.0);
            let tile = match (tile_w, tile_h) {
                (Some(tw), Some(th))
                    if tw.is_finite() && th.is_finite() && *tw > 0.0 && *th > 0.0 =>
                {
                    let ts = vec2(tw * scale, th * scale);
                    if ts.x.is_finite() && ts.y.is_finite() {
                        Some(ts)
                    } else {
                        None
                    }
                }
                (Some(tw), None) if tw.is_finite() && *tw > 0.0 => {
                    let tw_s = tw * scale;
                    let th_s = tw_s * (r.height() / r.width().max(0.001));
                    if tw_s.is_finite() && th_s.is_finite() {
                        Some(vec2(tw_s, th_s.max(4.0)))
                    } else {
                        None
                    }
                }
                (None, Some(th)) if th.is_finite() && *th > 0.0 => {
                    let th_s = th * scale;
                    let tw_s = th_s * (r.width() / r.height().max(0.001));
                    if tw_s.is_finite() && th_s.is_finite() {
                        Some(vec2(tw_s.max(4.0), th_s))
                    } else {
                        None
                    }
                }
                _ => None,
            };
            let offset_x_s = if offset_x.is_finite() { *offset_x } else { 0.0 };
            let offset_y_s = if offset_y.is_finite() { *offset_y } else { 0.0 };
            let mut tile = tile;
            // A full-size gradient positioned with a pixel offset is a single
            // shifted tile clipped to the background box, not a fill of the box.
            if tile.is_none()
                && (offset_x_s.abs() > 0.001 || offset_y_s.abs() > 0.001)
            {
                tile = Some(vec2(rw, rh));
            }
            let tile_origin = pos2(
                r.left() + offset_x_s * scale,
                r.top() + offset_y_s * scale,
            );
            let mut mesh = egui::Mesh::default();
            if let Some(tile) = tile {
                let tw = tile.x.max(1.0);
                let th = tile.y.max(1.0);
                if tile_origin.x.is_finite() && tile_origin.y.is_finite() {
                    let clamp_k = |v: f32| -> i64 { v.clamp(-1_000_000.0, 1_000_000.0) as i64 };
                    let (k_min_x, k_max_x) = if *repeat_x {
                        (
                            clamp_k(((r.left() - tile_origin.x) / tw).floor()) - 1,
                            clamp_k(((r.right() - tile_origin.x) / tw).ceil()) + 1,
                        )
                    } else {
                        (0, 0)
                    };
                    let (k_min_y, k_max_y) = if *repeat_y {
                        (
                            clamp_k(((r.top() - tile_origin.y) / th).floor()) - 1,
                            clamp_k(((r.bottom() - tile_origin.y) / th).ceil()) + 1,
                        )
                    } else {
                        (0, 0)
                    };
                    // Tiled gradients repeat the same tile mesh. Build/fetch it
                    // once from the frame cache and stamp translated copies instead
                    // of rebuilding strip/cell geometry for every tile/frame.
                    let tile_count_est = (k_max_x.saturating_sub(k_min_x).saturating_add(1))
                        .saturating_mul(k_max_y.saturating_sub(k_min_y).saturating_add(1));
                    let grid = if tile_count_est > 256 {
                        4
                    } else if tile_count_est <= 1 {
                        20
                    } else {
                        16
                    };
                    let template = cached_local_gradient_mesh(
                        ctx,
                        gradient,
                        vec2(tw, th),
                        scale,
                        grid,
                        0.0,
                    );
                    let mut tiles = 0usize;
                    'tiles: for ky in k_min_y..=k_max_y {
                        for kx in k_min_x..=k_max_x {
                            let tx = tile_origin.x + kx as f32 * tw;
                            let ty = tile_origin.y + ky as f32 * th;
                            if !tx.is_finite() || !ty.is_finite() {
                                continue;
                            }
                            let tr = egui::Rect::from_min_size(pos2(tx, ty), vec2(tw, th));
                            if !tr.intersects(r) {
                                continue;
                            }
                            if tiles >= 6000 {
                                break 'tiles;
                            }
                            tiles += 1;
                            let fully_inside_clip = match clip_poly.as_deref() {
                                Some(cp) => [
                                    tr.left_top(),
                                    tr.right_top(),
                                    tr.right_bottom(),
                                    tr.left_bottom(),
                                ]
                                .iter()
                                .all(|p| convex_contains_point(*p, cp, clip_sign)),
                                None => true,
                            };
                            if fully_inside_clip {
                                if !template.is_empty() {
                                    append_translated_mesh(&mut mesh, &template, tr.min.to_vec2());
                                }
                            } else if let Some(cp) = clip_poly.as_deref() {
                                append_gradient_mesh(
                                    &mut mesh,
                                    tr,
                                    gradient,
                                    grid,
                                    scale,
                                    Some(cp),
                                );
                            }
                        }
                    }
                } else {
                    let local = cached_local_gradient_mesh(
                        ctx,
                        gradient,
                        r.size(),
                        scale,
                        20,
                        radius_px,
                    );
                    append_local_gradient_mesh(&mut mesh, &local, r.min.to_vec2());
                }
            } else {
                let local = cached_local_gradient_mesh(
                    ctx,
                    gradient,
                    r.size(),
                    scale,
                    20,
                    radius_px,
                );
                append_local_gradient_mesh(&mut mesh, &local, r.min.to_vec2());
            }
            if !mesh.is_empty() {
                clipped.add(egui::Shape::mesh(mesh));
            }
        }
        Item::BoxShadow {
            x,
            y,
            w,
            h,
            radius,
            offset_x,
            offset_y,
            blur,
            spread,
            color,
            inset,
        } => {
            if color.a == 0 {
                return;
            }
            let sx = origin.x + x * scale;
            let sy = origin.y + y * scale;
            if *inset {
                paint_inset_box_shadow(
                    painter,
                    sx,
                    sy,
                    w * scale,
                    h * scale,
                    *radius,
                    *offset_x,
                    *offset_y,
                    *blur,
                    *spread,
                    scale,
                    *color,
                );
                return;
            }
            let sw = w * scale;
            let sh = h * scale;
            let Some((expanded, corner, blur_px)) = box_shadow_geometry(
                sx, sy, sw, sh, *radius, *offset_x, *offset_y, *blur, *spread, scale,
            ) else {
                return;
            };
            let shadow = egui::epaint::Shadow {
                offset: [0, 0],
                blur: blur_px,
                spread: 0,
                color: color32(*color),
            };
            let shape = shadow.as_shape(expanded, CornerRadius::same(corner));
            painter.add(egui::Shape::Rect(shape));
        }
        Item::Canvas {
            index,
            x,
            y,
            w,
            h,
            behind: _,
        } => {
            let cx = origin.x + x * scale;
            let cy = origin.y + y * scale;
            let cw = w * scale;
            let ch = h * scale;
            if !cx.is_finite()
                || !cy.is_finite()
                || !cw.is_finite()
                || !ch.is_finite()
                || cw <= 0.0
                || ch <= 0.0
            {
                return;
            }
            let r = egui::Rect::from_min_size(pos2(cx, cy), vec2(cw, ch));
            if !rect_visible_in_clip(painter.clip_rect(), r, 2.0) {
                return;
            }
            if let Some(Some(frame)) = canvas_frames.get(*index) {
                paint_canvas_frame(
                    painter,
                    ctx,
                    tab_id,
                    *index,
                    canvas_generation,
                    frame,
                    r,
                    images,
                );
            }
        }
        Item::Vector { ops, behind: _ } => {
            if ops.is_empty() {
                return;
            }
            if let Some(bounds) = vector_ops_screen_bounds(ops, origin, scale) {
                if !rect_visible_in_clip(painter.clip_rect(), bounds, 4.0) {
                    return;
                }
            }
            // Reuse cached polygon triangulations across frames; lines/circles
            // stay as painter primitives in original paint order.
            let polygon_meshes = cached_vector_polygon_meshes(ctx, ops, scale);
            let mut polygon_index = 0usize;
            for op in ops {
                match op {
                    VectorOp::Line {
                        x1,
                        y1,
                        x2,
                        y2,
                        width,
                        color,
                    } => {
                        if color.a == 0 {
                            continue;
                        }
                        let p1 = pos2(origin.x + x1 * scale, origin.y + y1 * scale);
                        let p2 = pos2(origin.x + x2 * scale, origin.y + y2 * scale);
                        let sw = width * scale;
                        if !p1.x.is_finite()
                            || !p1.y.is_finite()
                            || !p2.x.is_finite()
                            || !p2.y.is_finite()
                            || !sw.is_finite()
                        {
                            continue;
                        }
                        painter.line_segment(
                            [p1, p2],
                            Stroke::new(sw.max(0.25), color32(*color)),
                        );
                    }
                    VectorOp::Circle { cx, cy, r, color } => {
                        if color.a == 0 {
                            continue;
                        }
                        let c = pos2(origin.x + cx * scale, origin.y + cy * scale);
                        let rr = r * scale;
                        if !c.x.is_finite()
                            || !c.y.is_finite()
                            || !rr.is_finite()
                            || rr <= 0.0
                        {
                            continue;
                        }
                        painter.circle_filled(c, rr.max(0.2), color32(*color));
                    }
                    VectorOp::Polygon { points, color } => {
                        let idx = polygon_index;
                        polygon_index += 1;
                        if let Some(local) = polygon_meshes.get(idx) {
                            if !local.is_empty() {
                                let mut mesh = egui::Mesh::default();
                                append_translated_mesh(
                                    &mut mesh,
                                    local,
                                    origin.to_vec2(),
                                );
                                if !mesh.is_empty() {
                                    painter.add(egui::Shape::mesh(mesh));
                                }
                            }
                        } else if points.len() >= 3
                            && color.a > 0
                            && points.len() <= MAX_POLYGON_POINTS
                        {
                            let screen: Vec<egui::Pos2> = points
                                .iter()
                                .map(|(x, y)| {
                                    pos2(origin.x + *x * scale, origin.y + *y * scale)
                                })
                                .collect();
                            fill_polygon(painter, &screen, color32(*color));
                        }
                    }
                }
            }
        }
        Item::PushClip { .. } | Item::PopClip | Item::PushFixed | Item::PopFixed => {}
    }
}

/// Natural advance width of each glyph in `chars` using `font`, with
/// non-finite/negative measurements sanitized to 0.
fn glyph_natural_widths(
    ctx: &egui::Context,
    chars: &[char],
    font: &egui::FontId,
) -> Vec<f32> {
    chars
        .iter()
        .map(|ch| {
            let w = ctx.fonts_mut(|f| {
                f.layout_no_wrap(ch.to_string(), font.clone(), Color32::WHITE)
                    .size()
                    .x
            });
            if w.is_finite() && w >= 0.0 {
                w
            } else {
                0.0
            }
        })
        .collect()
}

/// Starting pen x for each glyph given natural widths and letter-spacing.
/// The letter-spacing is applied after every glyph advance (including before
/// the last glyph only when it precedes another glyph, naturally by loop).
fn glyph_pen_positions(
    start_x: f32,
    natural_widths: &[f32],
    letter_spacing: f32,
) -> Vec<f32> {
    let ls = if letter_spacing.is_finite() {
        letter_spacing
    } else {
        0.0
    };
    let mut x = if start_x.is_finite() { start_x } else { 0.0 };
    let mut out = Vec::with_capacity(natural_widths.len());
    for w in natural_widths {
        out.push(x);
        let adv = if w.is_finite() && *w >= 0.0 {
            *w
        } else {
            0.0
        };
        let next = x + adv + ls;
        x = if next.is_finite() { next } else { f32::NAN };
    }
    out
}

/// Scale an alpha by a fraction, clamped to 1..=255 when non-zero.
fn scaled_shadow_alpha(base_alpha: u8, fraction: f32) -> u8 {
    if base_alpha == 0 || !fraction.is_finite() || fraction <= 0.0 {
        return 0;
    }
    (base_alpha as f32 * fraction).round().clamp(1.0, 255.0) as u8
}

#[allow(clippy::too_many_arguments)]
fn paint_text_shadow_one(
    painter: &egui::Painter,
    ctx: &egui::Context,
    pos: egui::Pos2,
    text: &str,
    font: &egui::FontId,
    shadow: &foren_core::css::TextShadow,
    scale: f32,
    rotation: Option<TextRotation>,
) {
    if shadow.color.a == 0 {
        return;
    }
    let dx = shadow.offset_x * scale;
    let dy = shadow.offset_y * scale;
    let blur = (shadow.blur * scale).max(0.0);
    if !dx.is_finite() || !dy.is_finite() || !blur.is_finite() {
        return;
    }
    let base = shadow.color;
    let samples = text_shadow_samples(blur);
    for (sx, sy, weight) in samples {
        let alpha = scaled_shadow_alpha(base.a, weight);
        if alpha == 0 {
            continue;
        }
        // Shadow offset and Gaussian ring offsets are applied in the text's
        // local (unrotated) space, then the whole glyph/run is rotated around
        // the shared pivot by paint_text_run.
        let local = pos2(pos.x + dx + sx, pos.y + dy + sy);
        if !local.x.is_finite() || !local.y.is_finite() {
            continue;
        }
        let color = Color32::from_rgba_unmultiplied(base.r, base.g, base.b, alpha);
        paint_text_run(painter, ctx, local, text, font, color, rotation);
    }
}

/// Paint text shadows. When `letter_spacing` (screen px) is non-zero, glyph
/// advances use the same natural-width + spacing layout as the main text so
/// shadows stay attached to each glyph. `rotation` rotates each shadow copy
/// around the shared pivot just like the main text.
#[allow(clippy::too_many_arguments)]
fn paint_text_shadows(
    painter: &egui::Painter,
    pos: egui::Pos2,
    text: &str,
    font: &egui::FontId,
    shadows: &[foren_core::css::TextShadow],
    scale: f32,
    ctx: &egui::Context,
    letter_spacing: f32,
    rotation: Option<TextRotation>,
) {
    let ls = if letter_spacing.is_finite() {
        letter_spacing
    } else {
        0.0
    };
    if ls.abs() > 0.001 {
        let chars: Vec<char> = text.chars().collect();
        let widths = glyph_natural_widths(ctx, &chars, font);
        let pens = glyph_pen_positions(pos.x, &widths, ls);
        for shadow in shadows {
            for (ch, pen) in chars.iter().zip(pens.iter()) {
                if !pen.is_finite() {
                    continue;
                }
                paint_text_shadow_one(
                    painter,
                    ctx,
                    pos2(*pen, pos.y),
                    &ch.to_string(),
                    font,
                    shadow,
                    scale,
                    rotation,
                );
            }
        }
    } else {
        for shadow in shadows {
            paint_text_shadow_one(painter, ctx, pos, text, font, shadow, scale, rotation);
        }
    }
}

/// Concentric canvas circle glow layers: (blur scale, alpha fraction), drawn
/// from the outermost/softest layer to the innermost/brightest.
const CANVAS_GLOW_LAYERS: [(f32, f32); 3] = [(1.2, 0.08), (0.75, 0.18), (0.35, 0.35)];

fn canvas_glow_layers(
    base_rx: f32,
    base_ry: f32,
    blur_px: f32,
    base_alpha: u8,
) -> Vec<(f32, f32, u8)> {
    if base_alpha == 0
        || !base_rx.is_finite()
        || !base_ry.is_finite()
        || base_rx <= 0.0
        || base_ry <= 0.0
        || !blur_px.is_finite()
        || blur_px <= 0.0
    {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(CANVAS_GLOW_LAYERS.len());
    for (factor, alpha_fraction) in CANVAS_GLOW_LAYERS {
        let delta = blur_px * factor;
        let rx = base_rx + delta;
        let ry = base_ry + delta;
        let alpha = scaled_shadow_alpha(base_alpha, alpha_fraction);
        if alpha > 0 && rx.is_finite() && ry.is_finite() && rx > 0.0 && ry > 0.0 {
            out.push((rx, ry, alpha));
        }
    }
    out
}

fn lerp_color_channel(a: u8, b: u8, t: f32) -> u8 {
    let v = a as f32 + (b as f32 - a as f32) * t;
    if v.is_finite() {
        v.round().clamp(0.0, 255.0) as u8
    } else {
        a
    }
}

/// Sample a canvas linear/radial gradient at a canvas-space point.
/// Radial gradients use a concentric-circle approximation around (x1, y1).
fn canvas_gradient_color(g: &CanvasGradient, x: f32, y: f32) -> Color {
    if g.stops.is_empty() {
        return Color::TRANSPARENT;
    }
    if !x.is_finite() || !y.is_finite() {
        return g.stops[0].color;
    }
    let t = if g.radial {
        let dx = x - g.x1;
        let dy = y - g.y1;
        let dist = (dx * dx + dy * dy).sqrt();
        let span = g.r1 - g.r0;
        let raw = if span > 1e-6 {
            (dist - g.r0) / span
        } else {
            0.0
        };
        if raw.is_finite() {
            raw.clamp(0.0, 1.0)
        } else {
            0.0
        }
    } else {
        let dx = g.x1 - g.x0;
        let dy = g.y1 - g.y0;
        let len2 = dx * dx + dy * dy;
        if len2 <= 1e-12 {
            return g.stops.last().map(|s| s.color).unwrap_or(Color::TRANSPARENT);
        }
        let raw = ((x - g.x0) * dx + (y - g.y0) * dy) / len2;
        if raw.is_finite() {
            raw.clamp(0.0, 1.0)
        } else {
            0.0
        }
    };
    let mut sorted: Vec<(f32, Color)> = g
        .stops
        .iter()
        .filter(|s| s.offset.is_finite())
        .map(|s| (s.offset, s.color))
        .collect();
    if sorted.is_empty() {
        return g.stops[0].color;
    }
    sorted.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    if sorted.len() == 1 || t <= sorted[0].0 {
        return sorted[0].1;
    }
    let last = sorted[sorted.len() - 1];
    if t >= last.0 {
        return last.1;
    }
    for pair in sorted.windows(2) {
        let (o0, c0) = pair[0];
        let (o1, c1) = pair[1];
        if t >= o0 && t <= o1 {
            let span = o1 - o0;
            if span <= 1e-6 {
                return c1;
            }
            let f = ((t - o0) / span).clamp(0.0, 1.0);
            return Color {
                r: lerp_color_channel(c0.r, c1.r, f),
                g: lerp_color_channel(c0.g, c1.g, f),
                b: lerp_color_channel(c0.b, c1.b, f),
                a: lerp_color_channel(c0.a, c1.a, f),
            };
        }
    }
    last.1
}

fn gradient_rect_mesh<F: Fn(egui::Pos2) -> Color32>(
    rect: egui::Rect,
    color_at: F,
) -> egui::Mesh {
    if !rect.min.x.is_finite()
        || !rect.min.y.is_finite()
        || !rect.max.x.is_finite()
        || !rect.max.y.is_finite()
        || rect.width() <= 0.0
        || rect.height() <= 0.0
    {
        return egui::Mesh::default();
    }
    let pts = [
        rect.left_top(),
        rect.right_top(),
        rect.right_bottom(),
        rect.left_bottom(),
    ];
    let colors = [
        color_at(pts[0]),
        color_at(pts[1]),
        color_at(pts[2]),
        color_at(pts[3]),
    ];
    if colors.iter().all(|c| c.a() == 0) {
        return egui::Mesh::default();
    }
    let mut mesh = egui::Mesh::default();
    for (p, c) in pts.iter().zip(colors) {
        mesh.colored_vertex(*p, c);
    }
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    mesh
}

fn gradient_circle_mesh<F: Fn(egui::Pos2) -> Color32>(
    center: egui::Pos2,
    rx: f32,
    ry: f32,
    color_at: F,
) -> egui::Mesh {
    const SEGMENTS: usize = 32;
    if !center.x.is_finite()
        || !center.y.is_finite()
        || !rx.is_finite()
        || !ry.is_finite()
        || rx <= 0.0
        || ry <= 0.0
    {
        return egui::Mesh::default();
    }
    let center_color = color_at(center);
    let mut rim_pts = Vec::with_capacity(SEGMENTS);
    let mut rim_colors = Vec::with_capacity(SEGMENTS);
    for i in 0..SEGMENTS {
        let angle = std::f32::consts::TAU * i as f32 / SEGMENTS as f32;
        let p = pos2(center.x + rx * angle.cos(), center.y + ry * angle.sin());
        rim_pts.push(p);
        rim_colors.push(color_at(p));
    }
    if center_color.a() == 0 && rim_colors.iter().all(|c| c.a() == 0) {
        return egui::Mesh::default();
    }
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(center, center_color);
    for (p, c) in rim_pts.iter().zip(&rim_colors) {
        mesh.colored_vertex(*p, *c);
    }
    let mut added = false;
    for i in 0..SEGMENTS {
        let j = (i + 1) % SEGMENTS;
        if center_color.a() == 0 && rim_colors[i].a() == 0 && rim_colors[j].a() == 0 {
            continue;
        }
        mesh.add_triangle(0, (1 + i) as u32, (1 + j) as u32);
        added = true;
    }
    if added {
        mesh
    } else {
        egui::Mesh::default()
    }
}

fn paint_canvas_ellipse(
    painter: &egui::Painter,
    center: egui::Pos2,
    rx: f32,
    ry: f32,
    color: Color32,
) {
    if color.a() == 0
        || !center.x.is_finite()
        || !center.y.is_finite()
        || !rx.is_finite()
        || !ry.is_finite()
        || rx <= 0.0
        || ry <= 0.0
    {
        return;
    }
    if (rx - ry).abs() <= 1e-4 * rx.max(ry) {
        painter.circle_filled(center, rx.max(0.2), color);
    } else {
        painter.add(egui::Shape::ellipse_filled(
            center,
            vec2(rx.max(0.2), ry.max(0.2)),
            color,
        ));
    }
}

/// egui temporary-data key for the WebGL canvas texture cache.
const GL_CANVAS_CACHE_ID: &str = "foren_gl_canvas_cache";
/// egui temporary-data key for per-tab page-load generation tracking.
const GL_CANVAS_GEN_ID: &str = "foren_gl_canvas_generation";
/// Largest WebGL frame edge accepted for upload; frames above the host's
/// `max_texture_side` (or this safety cap) are downsampled.
const MAX_GL_TEXTURE_SIDE: usize = 4096;
/// Hard cap on incoming GL frame pixels (matches the 4096x4096 EGL limit).
const MAX_GL_FRAME_PIXELS: usize = 4096 * 4096;

#[derive(Clone)]
struct GlCanvasEntry {
    seq: u64,
    generation: u64,
    texture: egui::TextureHandle,
}

/// Cached WebGL canvas textures, keyed by `(tab_id, canvas_index)` and storing
/// the sequence number + page generation of the last uploaded frame plus its
/// GPU texture.
type GlCanvasCache = HashMap<(u64, usize), GlCanvasEntry>;

#[derive(Clone)]
struct CanvasPageIdentity {
    url: String,
    page_start: std::time::Instant,
    generation: u64,
}

/// Return the stable canvas-cache generation for a tab's current page load and
/// clear cached textures for that tab whenever the page identity changes (new
/// URL or a fresh `Loaded` page, detected via the reset `anim_start`). This
/// prevents a new page whose canvas indices/sequence numbers restart at 1 from
/// displaying the previous page's textures.
fn canvas_page_generation(
    ctx: &egui::Context,
    tab_id: u64,
    url: &str,
    page_start: std::time::Instant,
) -> u64 {
    let gen_id = egui::Id::unique(GL_CANVAS_GEN_ID);
    let (generation, changed) = ctx.data_mut(|d| {
        let map = d.get_temp_mut_or_default::<HashMap<u64, CanvasPageIdentity>>(gen_id);
        match map.get(&tab_id) {
            Some(identity) if identity.url == url && identity.page_start == page_start => {
                (identity.generation, false)
            }
            Some(identity) => {
                let generation = identity.generation.wrapping_add(1).max(1);
                map.insert(
                    tab_id,
                    CanvasPageIdentity {
                        url: url.to_string(),
                        page_start,
                        generation,
                    },
                );
                (generation, true)
            }
            None => {
                map.insert(
                    tab_id,
                    CanvasPageIdentity {
                        url: url.to_string(),
                        page_start,
                        generation: 1,
                    },
                );
                (1, false)
            }
        }
    });
    if changed {
        let cache_id = egui::Id::unique(GL_CANVAS_CACHE_ID);
        ctx.data_mut(|d| {
            let cache = d.get_temp_mut_or_default::<GlCanvasCache>(cache_id);
            cache.retain(|(tid, _), _| *tid != tab_id);
        });
    }
    generation
}

/// Validate a WebGL pixel payload and return its `(width, height, rgba)` with
/// the slice trimmed to exactly `width * height * 4` bytes. Returns `None` for
/// zero dimensions, undersized buffers, or byte-count overflow.
fn gl_pixel_payload<'a>(
    pixels: &'a Option<(u32, u32, Vec<u8>)>,
) -> Option<(usize, usize, &'a [u8])> {
    let (w, h, rgba) = pixels.as_ref()?;
    if *w == 0 || *h == 0 {
        return None;
    }
    let w = *w as usize;
    let h = *h as usize;
    let pixels = w.checked_mul(h)?;
    if pixels > MAX_GL_FRAME_PIXELS {
        return None;
    }
    let len = pixels.checked_mul(4)?;
    if rgba.len() < len {
        return None;
    }
    Some((w, h, &rgba[..len]))
}

/// Whether a WebGL canvas texture must be uploaded. Missing cache entries,
/// changed frame sequence numbers, and resolution changes all require upload.
fn gl_frame_needs_upload(
    cached: Option<(u64, [usize; 2])>,
    seq: u64,
    w: usize,
    h: usize,
) -> bool {
    match cached {
        Some((cached_seq, [cw, ch])) => cached_seq != seq || cw != w || ch != h,
        None => true,
    }
}

/// Like [`gl_frame_needs_upload`] but also treats a page-generation change as
/// a mandatory upload even when the frame sequence number and size coincide.
fn gl_frame_needs_upload_for(
    cached: Option<(u64, u64, [usize; 2])>,
    seq: u64,
    generation: u64,
    w: usize,
    h: usize,
) -> bool {
    match cached {
        Some((cached_seq, cached_generation, resolution)) => {
            cached_generation != generation
                || gl_frame_needs_upload(Some((cached_seq, resolution)), seq, w, h)
        }
        None => true,
    }
}

/// Build the egui texture image for a WebGL readback. The WebGL context is
/// created with `premultipliedAlpha: true` and GL blending produces premultiplied
/// colour values, so the bytes are uploaded as premultiplied to avoid egui
/// multiplying RGB by alpha a second time (which would darken translucent edges).
fn gl_color_image(w: usize, h: usize, premultiplied_rgba: &[u8]) -> egui::ColorImage {
    egui::ColorImage::from_rgba_premultiplied([w, h], premultiplied_rgba)
}

/// Paint a WebGL RGBA frame using a texture cached in egui's temporary context
/// data. Returns `false` when the payload is too large for the GPU texture
/// limit so the caller can fall back to the vector-op path.
#[allow(clippy::too_many_arguments)]
fn paint_gl_canvas_pixels(
    painter: &egui::Painter,
    ctx: &egui::Context,
    tab_id: u64,
    canvas_index: usize,
    generation: u64,
    seq: u64,
    w: usize,
    h: usize,
    rgba: &[u8],
    r: egui::Rect,
) -> bool {
    if w == 0 || h == 0 {
        return false;
    }
    if w.checked_mul(h).and_then(|n| n.checked_mul(4)) != Some(rgba.len()) {
        return false;
    }
    let max_side = ctx
        .input(|i| i.max_texture_side)
        .clamp(1, MAX_GL_TEXTURE_SIDE);
    // Downsample oversized frames (e.g. a 4096 frame on a GPU whose texture
    // limit is 2048) instead of dropping them or tripping egui's assert.
    let (upload_w, upload_h, downsampled) = if w > max_side || h > max_side {
        let (nw, nh, data) = crate::images::fit_image_to_side(w, h, rgba, max_side);
        (nw, nh, Some(data))
    } else {
        (w, h, None)
    };
    let upload_pixels = downsampled.as_deref().unwrap_or(rgba);
    if upload_w == 0
        || upload_h == 0
        || upload_pixels.len() != upload_w.saturating_mul(upload_h).saturating_mul(4)
    {
        return false;
    }
    // `Id::new` is a deprecated alias for `Id::unique` in egui 0.38.
    let cache_id = egui::Id::unique(GL_CANVAS_CACHE_ID);
    let key = (tab_id, canvas_index);
    let cached_meta = ctx.data_mut(|d| {
        let cache = d.get_temp_mut_or_default::<GlCanvasCache>(cache_id);
        cache.get(&key).map(|entry| {
            (
                entry.seq,
                entry.generation,
                entry.texture.resolution(),
                entry.texture.id(),
            )
        })
    });
    let (needs_upload, cached_id) = match cached_meta {
        Some((cached_seq, cached_generation, resolution, id)) => (
            gl_frame_needs_upload_for(
                Some((cached_seq, cached_generation, resolution)),
                seq,
                generation,
                upload_w,
                upload_h,
            ),
            Some(id),
        ),
        None => (true, None),
    };
    let texture_id = if needs_upload {
        let image = gl_color_image(upload_w, upload_h, upload_pixels);
        let existing = ctx.data_mut(|d| {
            let cache = d.get_temp_mut_or_default::<GlCanvasCache>(cache_id);
            cache.get(&key).map(|entry| entry.texture.clone())
        });
        match existing {
            Some(mut texture) => {
                texture.set(image, egui::TextureOptions::LINEAR);
                ctx.data_mut(|d| {
                    let cache = d.get_temp_mut_or_default::<GlCanvasCache>(cache_id);
                    if let Some(entry) = cache.get_mut(&key) {
                        entry.seq = seq;
                        entry.generation = generation;
                    }
                });
                texture.id()
            }
            None => {
                let texture = ctx.load_texture(
                    format!("foren-gl-canvas-{tab_id}-{canvas_index}"),
                    image,
                    egui::TextureOptions::LINEAR,
                );
                let id = texture.id();
                ctx.data_mut(|d| {
                    let cache = d.get_temp_mut_or_default::<GlCanvasCache>(cache_id);
                    cache.insert(
                        key,
                        GlCanvasEntry {
                            seq,
                            generation,
                            texture,
                        },
                    );
                });
                id
            }
        }
    } else {
        match cached_id {
            Some(id) => id,
            None => return false,
        }
    };
    painter.with_clip_rect(r).image(
        texture_id,
        r,
        egui::Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
        Color32::WHITE,
    );
    true
}

const MAX_CANVAS_EFFECTIVE_OPS: usize = 60_000;
const MAX_CANVAS_CLEAR_POINTS: usize = 16;

fn clean_polygon(mut pts: Vec<(f32, f32)>) -> Vec<(f32, f32)> {
    pts.retain(|&(x, y)| x.is_finite() && y.is_finite());
    let mut out: Vec<(f32, f32)> = Vec::with_capacity(pts.len());
    for p in pts.drain(..) {
        if out
            .last()
            .map_or(true, |q| (q.0 - p.0).abs() > 1e-5 || (q.1 - p.1).abs() > 1e-5)
        {
            out.push(p);
        }
    }
    if out.len() > 1 {
        let first = out[0];
        let last = out[out.len() - 1];
        if (first.0 - last.0).abs() <= 1e-5 && (first.1 - last.1).abs() <= 1e-5 {
            out.pop();
        }
    }
    if out.len() >= 3 { out } else { Vec::new() }
}

fn convex_clear_quad(
    points: &[(f32, f32)],
    fallback: (f32, f32, f32, f32),
) -> Option<Vec<(f32, f32)>> {
    let mut pts: Vec<(f32, f32)> = if points.len() >= 3 {
        points.iter().copied().take(MAX_CANVAS_CLEAR_POINTS).collect()
    } else {
        let (x, y, w, h) = fallback;
        vec![(x, y), (x + w, y), (x + w, y + h), (x, y + h)]
    };
    pts.retain(|&(x, y)| x.is_finite() && y.is_finite());
    if pts.len() < 3 {
        return None;
    }
    let mut area = 0.0_f32;
    for i in 0..pts.len() {
        let (ax, ay) = pts[i];
        let (bx, by) = pts[(i + 1) % pts.len()];
        area += ax * by - bx * ay;
    }
    if !area.is_finite() || area.abs() <= 1e-6 {
        return None;
    }
    if area < 0.0 {
        pts.reverse();
    }
    Some(pts)
}

fn clear_quad_bounds(clear: &[(f32, f32)]) -> (f32, f32, f32, f32) {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for &(x, y) in clear {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    (min_x, min_y, max_x, max_y)
}

fn clear_quad_as_axis_rect(clear: &[(f32, f32)]) -> Option<(f32, f32, f32, f32)> {
    if clear.len() != 4 {
        return None;
    }
    let (min_x, min_y, max_x, max_y) = clear_quad_bounds(clear);
    if !(min_x.is_finite() && min_y.is_finite() && max_x.is_finite() && max_y.is_finite())
        || max_x - min_x <= 1e-6
        || max_y - min_y <= 1e-6
    {
        return None;
    }
    let corners = [
        (min_x, min_y),
        (max_x, min_y),
        (max_x, max_y),
        (min_x, max_y),
    ];
    for c in corners {
        if !clear.iter().any(|p| (p.0 - c.0).abs() <= 1e-4 && (p.1 - c.1).abs() <= 1e-4) {
            return None;
        }
    }
    Some((min_x, min_y, max_x, max_y))
}

fn point_in_convex_clear(p: (f32, f32), clear: &[(f32, f32)]) -> bool {
    if clear.len() < 3 {
        return false;
    }
    for i in 0..clear.len() {
        let a = clear[i];
        let b = clear[(i + 1) % clear.len()];
        let ex = b.0 - a.0;
        let ey = b.1 - a.1;
        let px = p.0 - a.0;
        let py = p.1 - a.1;
        if ex * py - ey * px < -1e-4 {
            return false;
        }
    }
    true
}

fn clip_polygon_halfplane(
    poly: &[(f32, f32)],
    a: (f32, f32),
    b: (f32, f32),
    keep_inside: bool,
) -> Vec<(f32, f32)> {
    if poly.len() < 3 {
        return Vec::new();
    }
    let ex = b.0 - a.0;
    let ey = b.1 - a.1;
    let dist = |p: (f32, f32)| -> f32 {
        let c = ex * (p.1 - a.1) - ey * (p.0 - a.0);
        if keep_inside { c } else { -c }
    };
    let mut out: Vec<(f32, f32)> = Vec::with_capacity(poly.len() + 2);
    let mut prev = poly[poly.len() - 1];
    let mut prev_d = dist(prev);
    for &cur in poly {
        let cur_d = dist(cur);
        let prev_in = prev_d >= 0.0;
        let cur_in = cur_d >= 0.0;
        if cur_in {
            if !prev_in {
                let denom = prev_d - cur_d;
                if denom.abs() > 1e-12 {
                    let t = prev_d / denom;
                    out.push((prev.0 + (cur.0 - prev.0) * t, prev.1 + (cur.1 - prev.1) * t));
                }
            }
            out.push(cur);
        } else if prev_in {
            let denom = prev_d - cur_d;
            if denom.abs() > 1e-12 {
                let t = prev_d / denom;
                out.push((prev.0 + (cur.0 - prev.0) * t, prev.1 + (cur.1 - prev.1) * t));
            }
        }
        prev = cur;
        prev_d = cur_d;
    }
    clean_polygon(out)
}

/// Partition `poly` into disjoint convex pieces covering `poly \ clear`.
fn subtract_convex_from_polygon(
    poly: &[(f32, f32)],
    clear: &[(f32, f32)],
) -> Vec<Vec<(f32, f32)>> {
    let mut remaining = clean_polygon(poly.to_vec());
    let mut pieces = Vec::new();
    for i in 0..clear.len() {
        if remaining.len() < 3 {
            break;
        }
        let a = clear[i];
        let b = clear[(i + 1) % clear.len()];
        let piece = clip_polygon_halfplane(&remaining, a, b, false);
        if piece.len() >= 3 {
            pieces.push(piece);
        }
        remaining = clip_polygon_halfplane(&remaining, a, b, true);
    }
    pieces
}

fn op_bounds(op: &CanvasOp) -> Option<(f32, f32, f32, f32)> {
    match op {
        CanvasOp::Rect { x, y, w, h, .. } => Some((
            x.min(x + w),
            y.min(y + h),
            x.max(x + w),
            y.max(y + h),
        )),
        CanvasOp::Circle { x, y, r, .. } => Some((x - r, y - r, x + r, y + r)),
        CanvasOp::Line { x1, y1, x2, y2, .. } => {
            Some((x1.min(*x2), y1.min(*y2), x1.max(*x2), y1.max(*y2)))
        }
        CanvasOp::Polygon { points, .. } => {
            let mut min_x = f32::INFINITY;
            let mut min_y = f32::INFINITY;
            let mut max_x = f32::NEG_INFINITY;
            let mut max_y = f32::NEG_INFINITY;
            for &(x, y) in points {
                if !x.is_finite() || !y.is_finite() {
                    return None;
                }
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
            Some((min_x, min_y, max_x, max_y))
        }
        _ => None,
    }
}

fn boxes_overlap(a: (f32, f32, f32, f32), b: (f32, f32, f32, f32)) -> bool {
    a.2 > b.0 + 1e-5 && a.0 < b.2 - 1e-5 && a.3 > b.1 + 1e-5 && a.1 < b.3 - 1e-5
}

fn box_inside_convex(b: (f32, f32, f32, f32), clear: &[(f32, f32)]) -> bool {
    [(b.0, b.1), (b.2, b.1), (b.2, b.3), (b.0, b.3)]
        .iter()
        .all(|&p| point_in_convex_clear(p, clear))
}

fn subtract_line_from_clear(op: &CanvasOp, clear: &[(f32, f32)]) -> Vec<CanvasOp> {
    let CanvasOp::Line {
        x1,
        y1,
        x2,
        y2,
        width,
        color,
    } = op
    else {
        return vec![op.clone()];
    };
    let p0 = (*x1, *y1);
    let d = (x2 - x1, y2 - y1);
    let mut t_enter = 0.0_f32;
    let mut t_exit = 1.0_f32;
    for i in 0..clear.len() {
        let a = clear[i];
        let b = clear[(i + 1) % clear.len()];
        let ex = b.0 - a.0;
        let ey = b.1 - a.1;
        let c0 = ex * (p0.1 - a.1) - ey * (p0.0 - a.0);
        let cd = ex * d.1 - ey * d.0;
        if cd.abs() <= 1e-6 {
            if c0 < -1e-4 {
                return vec![op.clone()];
            }
        } else {
            let t = -c0 / cd;
            if cd > 0.0 {
                if t > t_enter {
                    t_enter = t;
                }
            } else if t < t_exit {
                t_exit = t;
            }
        }
    }
    if t_enter >= t_exit - 1e-6 || t_exit <= 0.0 || t_enter >= 1.0 {
        return vec![op.clone()];
    }
    let in0 = t_enter.max(0.0);
    let in1 = t_exit.min(1.0);
    if in1 <= in0 + 1e-6 {
        return vec![op.clone()];
    }
    let mut out = Vec::new();
    let point_at = |t: f32| (p0.0 + d.0 * t, p0.1 + d.1 * t);
    if in0 > 1e-5 {
        let a = point_at(0.0);
        let b = point_at(in0);
        out.push(CanvasOp::Line {
            x1: a.0,
            y1: a.1,
            x2: b.0,
            y2: b.1,
            width: *width,
            color: *color,
        });
    }
    if in1 < 1.0 - 1e-5 {
        let a = point_at(in1);
        let b = point_at(1.0);
        out.push(CanvasOp::Line {
            x1: a.0,
            y1: a.1,
            x2: b.0,
            y2: b.1,
            width: *width,
            color: *color,
        });
    }
    out
}

fn subtract_op_from_clear(op: &CanvasOp, clear: &[(f32, f32)]) -> Vec<CanvasOp> {
    let clear_bounds = clear_quad_bounds(clear);
    match op {
        CanvasOp::Rect {
            x,
            y,
            w,
            h,
            color,
            gradient,
        } => {
            let rx0 = x.min(x + w);
            let rx1 = x.max(x + w);
            let ry0 = y.min(y + h);
            let ry1 = y.max(y + h);
            if !(rx0.is_finite()
                && ry0.is_finite()
                && rx1.is_finite()
                && ry1.is_finite())
            {
                return vec![op.clone()];
            }
            let rbox = (rx0, ry0, rx1, ry1);
            if !boxes_overlap(rbox, clear_bounds) {
                return vec![op.clone()];
            }
            if box_inside_convex(rbox, clear) {
                return Vec::new();
            }
            if let Some((qx0, qy0, qx1, qy1)) = clear_quad_as_axis_rect(clear) {
                let ix0 = rx0.max(qx0);
                let iy0 = ry0.max(qy0);
                let ix1 = rx1.min(qx1);
                let iy1 = ry1.min(qy1);
                if ix0 >= ix1 - 1e-5 || iy0 >= iy1 - 1e-5 {
                    return vec![op.clone()];
                }
                let mut out = Vec::new();
                let mut push_rect = |rx: f32, ry: f32, rw: f32, rh: f32| {
                    if rw > 1e-5 && rh > 1e-5 && out.len() < MAX_CANVAS_EFFECTIVE_OPS {
                        out.push(CanvasOp::Rect {
                            x: rx,
                            y: ry,
                            w: rw,
                            h: rh,
                            color: *color,
                            gradient: gradient.clone(),
                        });
                    }
                };
                if iy0 > ry0 + 1e-5 {
                    push_rect(rx0, ry0, rx1 - rx0, iy0 - ry0);
                }
                if iy1 < ry1 - 1e-5 {
                    push_rect(rx0, iy1, rx1 - rx0, ry1 - iy1);
                }
                if ix0 > rx0 + 1e-5 {
                    push_rect(rx0, iy0, ix0 - rx0, iy1 - iy0);
                }
                if ix1 < rx1 - 1e-5 {
                    push_rect(ix1, iy0, rx1 - ix1, iy1 - iy0);
                }
                return out;
            }
            let poly = vec![(rx0, ry0), (rx1, ry0), (rx1, ry1), (rx0, ry1)];
            subtract_convex_from_polygon(&poly, clear)
                .into_iter()
                .map(|points| CanvasOp::Polygon {
                    points,
                    color: *color,
                    gradient: gradient.clone(),
                })
                .collect()
        }
        CanvasOp::Polygon {
            points,
            color,
            gradient,
        } => {
            let Some(pbox) = op_bounds(op) else {
                return vec![op.clone()];
            };
            if !boxes_overlap(pbox, clear_bounds) {
                return vec![op.clone()];
            }
            if points
                .iter()
                .all(|&p| p.0.is_finite() && p.1.is_finite() && point_in_convex_clear(p, clear))
            {
                return Vec::new();
            }
            subtract_convex_from_polygon(points, clear)
                .into_iter()
                .map(|piece| CanvasOp::Polygon {
                    points: piece,
                    color: *color,
                    gradient: gradient.clone(),
                })
                .collect()
        }
        CanvasOp::Circle {
            x,
            y,
            r,
            color,
            gradient,
            ..
        } => {
            let cbox = (x - r, y - r, x + r, y + r);
            if !boxes_overlap(cbox, clear_bounds) {
                return vec![op.clone()];
            }
            if box_inside_convex(cbox, clear) {
                return Vec::new();
            }
            let steps = 48usize;
            let mut pts = Vec::with_capacity(steps);
            for i in 0..steps {
                let a = std::f32::consts::TAU * i as f32 / steps as f32;
                pts.push((x + r * a.cos(), y + r * a.sin()));
            }
            subtract_convex_from_polygon(&pts, clear)
                .into_iter()
                .map(|piece| CanvasOp::Polygon {
                    points: piece,
                    color: *color,
                    gradient: gradient.clone(),
                })
                .collect()
        }
        CanvasOp::Line { .. } => {
            let Some(lbox) = op_bounds(op) else {
                return vec![op.clone()];
            };
            if !boxes_overlap(lbox, clear_bounds) {
                return vec![op.clone()];
            }
            subtract_line_from_clear(op, clear)
        }
        CanvasOp::Text {
            x,
            y,
            text,
            font_size,
            align,
            baseline,
            rotation,
            ..
        } => {
            let x = *x;
            let y = *y;
            let font_size = *font_size;
            let w = (text.chars().count().min(256) as f32) * font_size * 0.6;
            let h = font_size * 1.3;
            let (bx0, bx1) = match align {
                CanvasTextAlign::Left | CanvasTextAlign::Start => (x - w * 0.1, x + w),
                CanvasTextAlign::Center => (x - w * 0.5, x + w * 0.5),
                CanvasTextAlign::Right | CanvasTextAlign::End => (x - w, x + w * 0.1),
            };
            let (by0, by1) = match baseline {
                CanvasTextBaseline::Top => (y, y + h),
                CanvasTextBaseline::Hanging => (y - font_size * 0.2, y + h * 0.8),
                CanvasTextBaseline::Middle => (y - h * 0.5, y + h * 0.5),
                CanvasTextBaseline::Alphabetic => (y - font_size * 0.8, y + h * 0.2),
                CanvasTextBaseline::Bottom | CanvasTextBaseline::Ideographic => {
                    (y - h, y + font_size * 0.2)
                }
            };
            let bbox = if rotation.is_finite() && rotation.abs() > 1e-3 {
                let r = ((bx1 - x).abs().max((x - bx0).abs()))
                    .max((by1 - y).abs().max((y - by0).abs()));
                (x - r, y - r, x + r, y + r)
            } else {
                (bx0, by0, bx1, by1)
            };
            if !(bbox.0.is_finite() && bbox.1.is_finite() && bbox.2.is_finite() && bbox.3.is_finite())
            {
                return vec![op.clone()];
            }
            if !boxes_overlap(bbox, clear_bounds) {
                return vec![op.clone()];
            }
            if box_inside_convex(bbox, clear) {
                Vec::new()
            } else {
                // Partial text clears are approximated: the glyphs are kept.
                vec![op.clone()]
            }
        }
        CanvasOp::Image {
            dx,
            dy,
            dw,
            dh,
            natural_w,
            natural_h,
            a,
            b,
            c,
            d,
            e,
            f,
            ..
        } => {
            let w = if *dw == 0.0 && *dh == 0.0 {
                *natural_w
            } else {
                *dw
            };
            let h = if *dw == 0.0 && *dh == 0.0 {
                *natural_h
            } else {
                *dh
            };
            if !(w.is_finite()
                && h.is_finite()
                && w.abs() > 1e-6
                && h.abs() > 1e-6
                && a.is_finite()
                && b.is_finite()
                && c.is_finite()
                && d.is_finite()
                && e.is_finite()
                && f.is_finite())
            {
                return vec![op.clone()];
            }
            let corners = [
                (*dx, *dy),
                (dx + w, *dy),
                (dx + w, dy + h),
                (*dx, dy + h),
            ];
            let mut pts = Vec::with_capacity(4);
            for (ux, uy) in corners {
                let tx = a * ux + c * uy + e;
                let ty = b * ux + d * uy + f;
                if !tx.is_finite() || !ty.is_finite() {
                    return vec![op.clone()];
                }
                pts.push((tx, ty));
            }
            let mut min_x = f32::INFINITY;
            let mut min_y = f32::INFINITY;
            let mut max_x = f32::NEG_INFINITY;
            let mut max_y = f32::NEG_INFINITY;
            for &(px, py) in &pts {
                min_x = min_x.min(px);
                min_y = min_y.min(py);
                max_x = max_x.max(px);
                max_y = max_y.max(py);
            }
            let ibox = (min_x, min_y, max_x, max_y);
            if !boxes_overlap(ibox, clear_bounds) {
                return vec![op.clone()];
            }
            if pts.iter().all(|&p| point_in_convex_clear(p, clear)) {
                Vec::new()
            } else {
                // Partial image clears are approximated: the image is kept.
                vec![op.clone()]
            }
        }
        _ => vec![op.clone()],
    }
}

/// Apply recorded `Clear` ops to earlier drawing ops so partial `clearRect`
/// erases only the cleared region. Fully covered shapes are dropped, partially
/// overlapping shapes are clipped, and `Clear` ops themselves are consumed.
fn canvas_erased_ops(ops: &[CanvasOp]) -> Vec<CanvasOp> {
    let mut out: Vec<CanvasOp> = Vec::with_capacity(ops.len());
    for op in ops {
        if let CanvasOp::Clear {
            x,
            y,
            w,
            h,
            points,
        } = op
        {
            let Some(clear) = convex_clear_quad(points, (*x, *y, *w, *h)) else {
                continue;
            };
            let mut next: Vec<CanvasOp> = Vec::new();
            for prev in out.drain(..) {
                for kept in subtract_op_from_clear(&prev, &clear) {
                    if next.len() < MAX_CANVAS_EFFECTIVE_OPS {
                        next.push(kept);
                    }
                }
            }
            out = next;
        } else if out.len() < MAX_CANVAS_EFFECTIVE_OPS {
            out.push(op.clone());
        }
    }
    out
}

fn paint_canvas_frame(
    painter: &egui::Painter,
    ctx: &egui::Context,
    tab_id: u64,
    canvas_index: usize,
    generation: u64,
    frame: &CanvasFrame,
    r: egui::Rect,
    images: &mut ImageCache,
) {
    // Guard the destination rect first: the pixel path only needs the box,
    // while the vector-op path also needs the canvas backing size below.
    if !r.min.x.is_finite()
        || !r.min.y.is_finite()
        || !r.max.x.is_finite()
        || !r.max.y.is_finite()
    {
        return;
    }
    let rw = r.width();
    let rh = r.height();
    if !rw.is_finite() || !rh.is_finite() || rw <= 0.0 || rh <= 0.0 {
        return;
    }
    if let Some((w, h, rgba)) = gl_pixel_payload(&frame.pixels) {
        if paint_gl_canvas_pixels(
            painter,
            ctx,
            tab_id,
            canvas_index,
            generation,
            frame.seq,
            w,
            h,
            rgba,
            r,
        ) {
            return;
        }
    }
    if !frame.width.is_finite()
        || !frame.height.is_finite()
        || frame.width <= 0.0
        || frame.height <= 0.0
    {
        return;
    }
    let sx = rw / frame.width;
    let sy = rh / frame.height;
    if !sx.is_finite() || !sy.is_finite() || sx <= 0.0 || sy <= 0.0 {
        return;
    }
    // Canvas backing pixels are stretched non-uniformly when the CSS box has a
    // different aspect ratio; strokes use a geometric-mean approximation while
    // circles become ellipses of radii (r*sx, r*sy) below.
    let s = (sx * sy).sqrt().max(0.001);
    let map = |x: f32, y: f32| -> egui::Pos2 {
        pos2(r.left() + x * sx, r.top() + y * sy)
    };
    let clipped = painter.with_clip_rect(r);
    let sample_gradient = |g: &CanvasGradient, screen_pos: egui::Pos2| -> Color32 {
        let cx = (screen_pos.x - r.left()) / sx;
        let cy = (screen_pos.y - r.top()) / sy;
        color32(canvas_gradient_color(g, cx, cy))
    };
    let owned_ops;
    let has_clear = frame
        .ops
        .iter()
        .any(|op| matches!(op, CanvasOp::Clear { .. }));
    let ops: &[CanvasOp] = if has_clear {
        owned_ops = canvas_erased_ops(&frame.ops);
        &owned_ops
    } else {
        &frame.ops
    };
    let polygon_meshes = cached_canvas_polygon_meshes(ctx, ops);
    let mut polygon_index = 0usize;
    for op in ops {
        match op {
            CanvasOp::Circle {
                x,
                y,
                r: radius,
                color,
                shadow_blur,
                shadow_color,
                gradient,
            } => {
                if (color.a == 0 && gradient.is_none())
                    || !x.is_finite()
                    || !y.is_finite()
                    || !radius.is_finite()
                    || *radius <= 0.0
                {
                    continue;
                }
                let center = map(*x, *y);
                let rx = (*radius * sx).max(0.2);
                let ry = (*radius * sy).max(0.2);
                if !center.x.is_finite()
                    || !center.y.is_finite()
                    || !rx.is_finite()
                    || !ry.is_finite()
                {
                    continue;
                }
                // Canvas shadows are drawn behind the filled circle as a soft
                // multi-layer halo (no extra draw-call primitive needed).
                if let Some(sc) = shadow_color {
                    if sc.a > 0 && shadow_blur.is_finite() && *shadow_blur > 0.0 {
                        let glow_blur = *shadow_blur * s;
                        if glow_blur.is_finite() && glow_blur > 0.0 {
                            for (grx, gry, ga) in
                                canvas_glow_layers(rx, ry, glow_blur, sc.a)
                            {
                                let gc = Color32::from_rgba_unmultiplied(
                                    sc.r, sc.g, sc.b, ga,
                                );
                                paint_canvas_ellipse(&clipped, center, grx, gry, gc);
                            }
                        }
                    }
                }
                if let Some(g) = gradient {
                    let mesh = gradient_circle_mesh(center, rx, ry, |p| {
                        sample_gradient(g, p)
                    });
                    if !mesh.is_empty() {
                        clipped.add(egui::Shape::mesh(mesh));
                    }
                } else {
                    paint_canvas_ellipse(&clipped, center, rx, ry, color32(*color));
                }
            }
            CanvasOp::Line {
                x1,
                y1,
                x2,
                y2,
                width,
                color,
            } => {
                if color.a == 0
                    || !x1.is_finite()
                    || !y1.is_finite()
                    || !x2.is_finite()
                    || !y2.is_finite()
                    || !width.is_finite()
                {
                    continue;
                }
                let p1 = map(*x1, *y1);
                let p2 = map(*x2, *y2);
                let stroke_w = *width * s;
                if !p1.x.is_finite()
                    || !p1.y.is_finite()
                    || !p2.x.is_finite()
                    || !p2.y.is_finite()
                    || !stroke_w.is_finite()
                {
                    continue;
                }
                clipped.line_segment(
                    [p1, p2],
                    Stroke::new(stroke_w.max(0.25), color32(*color)),
                );
            }
            CanvasOp::Rect {
                x,
                y,
                w,
                h,
                color,
                gradient,
            } => {
                if (color.a == 0 && gradient.is_none())
                    || !x.is_finite()
                    || !y.is_finite()
                    || !w.is_finite()
                    || !h.is_finite()
                {
                    continue;
                }
                let p1 = map(*x, *y);
                let p2 = map(*x + *w, *y + *h);
                let rect = egui::Rect::from_two_pos(p1, p2);
                if rect.width() <= 0.0
                    || rect.height() <= 0.0
                    || !rect.width().is_finite()
                    || !rect.height().is_finite()
                {
                    continue;
                }
                if let Some(g) = gradient {
                    let mesh = gradient_rect_mesh(rect, |p| sample_gradient(g, p));
                    if !mesh.is_empty() {
                        clipped.add(egui::Shape::mesh(mesh));
                    }
                } else {
                    clipped.rect_filled(rect, CornerRadius::ZERO, color32(*color));
                }
            }
            CanvasOp::Polygon {
                points,
                color,
                gradient,
            } => {
                let poly_idx = polygon_index;
                polygon_index += 1;
                if let Some(local) = polygon_meshes.get(poly_idx) {
                    if !local.is_empty() {
                        let mut mesh = egui::Mesh::default();
                        mesh.vertices.reserve(local.vertices.len());
                        let mut finite = true;
                        for v in &local.vertices {
                            let mut copy = *v;
                            copy.pos = map(copy.pos.x, copy.pos.y);
                            if !copy.pos.x.is_finite() || !copy.pos.y.is_finite() {
                                finite = false;
                                break;
                            }
                            mesh.vertices.push(copy);
                        }
                        if finite {
                            mesh.indices = local.indices.clone();
                            clipped.add(egui::Shape::mesh(mesh));
                        }
                        continue;
                    }
                }
                if points.len() >= 3 && (color.a > 0 || gradient.is_some()) {
                    let screen: Vec<egui::Pos2> =
                        points.iter().map(|(x, y)| map(*x, *y)).collect();
                    if let Some(g) = gradient {
                        fill_polygon_with(&clipped, &screen, |p| sample_gradient(g, p));
                    } else {
                        fill_polygon(&clipped, &screen, color32(*color));
                    }
                }
            }
            CanvasOp::Text {
                x,
                y,
                text,
                font_size,
                color,
                bold,
                mono,
                family,
                align,
                baseline,
                rotation,
                max_width,
                stroke,
                stroke_width,
            } => {
                if color.a == 0
                    || text.is_empty()
                    || !x.is_finite()
                    || !y.is_finite()
                    || !font_size.is_finite()
                    || *font_size <= 0.0
                {
                    continue;
                }
                let anchor = map(*x, *y);
                if !anchor.x.is_finite() || !anchor.y.is_finite() {
                    continue;
                }
                let mut px = (*font_size * s).clamp(0.5, 4096.0);
                if !px.is_finite() || px <= 0.0 {
                    continue;
                }
                let mut galley = {
                    let font = theme::page_font(px, *bold, *mono, family.as_deref());
                    ctx.fonts_mut(|f| f.layout_no_wrap(text.clone(), font, color32(*color)))
                };
                if max_width.is_finite() && *max_width > 0.0 {
                    let target = *max_width * sx;
                    let w = galley.size().x;
                    if w.is_finite() && w > 0.0 && target.is_finite() && target > 0.0 && w > target
                    {
                        let ratio = (target / w).clamp(0.05, 1.0);
                        px = (px * ratio).clamp(0.5, 4096.0);
                        let font = theme::page_font(px, *bold, *mono, family.as_deref());
                        galley =
                            ctx.fonts_mut(|f| f.layout_no_wrap(text.clone(), font, color32(*color)));
                    }
                }
                let gsize = galley.size();
                if !gsize.x.is_finite() || !gsize.y.is_finite() {
                    continue;
                }
                let dx = match align {
                    CanvasTextAlign::Start | CanvasTextAlign::Left => 0.0,
                    CanvasTextAlign::Center => -gsize.x * 0.5,
                    CanvasTextAlign::End | CanvasTextAlign::Right => -gsize.x,
                };
                let dy = match baseline {
                    CanvasTextBaseline::Top => 0.0,
                    CanvasTextBaseline::Hanging => -px * 0.2,
                    CanvasTextBaseline::Middle => -gsize.y * 0.5,
                    CanvasTextBaseline::Alphabetic => -px * 0.8,
                    CanvasTextBaseline::Ideographic | CanvasTextBaseline::Bottom => -gsize.y,
                };
                let rot = if rotation.is_finite() { *rotation } else { 0.0 };
                let (sin, cos) = rot.sin_cos();
                let top_left = pos2(anchor.x + dx * cos - dy * sin, anchor.y + dx * sin + dy * cos);
                if !top_left.x.is_finite() || !top_left.y.is_finite() {
                    continue;
                }
                let col = color32(*color);
                let push_at = |pos: egui::Pos2, painter: &egui::Painter| {
                    let mut shape = egui::epaint::TextShape::new(pos, galley.clone(), col);
                    if rot.abs() > 1e-6 {
                        shape = shape.with_angle(rot);
                    }
                    painter.add(egui::Shape::Text(shape));
                };
                if *stroke && stroke_width.is_finite() && *stroke_width > 0.0 {
                    let sw = (stroke_width * s).clamp(0.5, 16.0);
                    let offs = [
                        (-1.0_f32, 0.0_f32),
                        (1.0, 0.0),
                        (0.0, -1.0),
                        (0.0, 1.0),
                        (-0.7, -0.7),
                        (0.7, -0.7),
                        (0.7, 0.7),
                        (-0.7, 0.7),
                    ];
                    for (ox, oy) in offs {
                        let rx = ox * sw;
                        let ry = oy * sw;
                        let dxs = rx * cos - ry * sin;
                        let dys = rx * sin + ry * cos;
                        let p = pos2(top_left.x + dxs, top_left.y + dys);
                        if p.x.is_finite() && p.y.is_finite() {
                            push_at(p, &clipped);
                        }
                    }
                    continue;
                }
                push_at(top_left, &clipped);
            }
            CanvasOp::Image {
                src,
                sx: ssx,
                sy: ssy,
                sw: ssw,
                sh: ssh,
                dx,
                dy,
                dw,
                dh,
                natural_w,
                natural_h,
                a,
                b,
                c,
                d,
                e,
                f,
            } => {
                if src.is_empty()
                    || !(ssx.is_finite()
                        && ssy.is_finite()
                        && ssw.is_finite()
                        && ssh.is_finite())
                    || !(dx.is_finite() && dy.is_finite() && dw.is_finite() && dh.is_finite())
                    || !(a.is_finite()
                        && b.is_finite()
                        && c.is_finite()
                        && d.is_finite()
                        && e.is_finite()
                        && f.is_finite())
                {
                    continue;
                }
                let Some((texture_id, tex_size)) = images.image(ctx, src) else {
                    continue;
                };
                if !(tex_size.x.is_finite()
                    && tex_size.y.is_finite()
                    && tex_size.x > 0.0
                    && tex_size.y > 0.0)
                {
                    continue;
                }
                let (w, h) = if *dw == 0.0 && *dh == 0.0 {
                    (
                        if natural_w.is_finite() && *natural_w > 0.0 {
                            *natural_w
                        } else {
                            tex_size.x
                        },
                        if natural_h.is_finite() && *natural_h > 0.0 {
                            *natural_h
                        } else {
                            tex_size.y
                        },
                    )
                } else {
                    (*dw, *dh)
                };
                if !(w.is_finite() && h.is_finite() && w.abs() > 1e-6 && h.abs() > 1e-6) {
                    continue;
                }
                let (src_w, src_h) = if natural_w.is_finite()
                    && *natural_w > 0.0
                    && natural_h.is_finite()
                    && *natural_h > 0.0
                {
                    (*natural_w, *natural_h)
                } else {
                    (tex_size.x, tex_size.y)
                };
                let (u0, v0, u1, v1) = if *ssw > 0.0 && *ssh > 0.0 {
                    let u0 = (*ssx / src_w).clamp(0.0, 1.0);
                    let v0 = (*ssy / src_h).clamp(0.0, 1.0);
                    let u1 = ((*ssx + *ssw) / src_w).clamp(0.0, 1.0);
                    let v1 = ((*ssy + *ssh) / src_h).clamp(0.0, 1.0);
                    if u1 <= u0 + 1e-6 || v1 <= v0 + 1e-6 {
                        continue;
                    }
                    (u0, v0, u1, v1)
                } else {
                    (0.0, 0.0, 1.0, 1.0)
                };
                let corners = [
                    (*dx, *dy, u0, v0),
                    (*dx + w, *dy, u1, v0),
                    (*dx + w, *dy + h, u1, v1),
                    (*dx, *dy + h, u0, v1),
                ];
                let mut mesh = egui::Mesh::default();
                mesh.texture_id = texture_id;
                let mut ok = true;
                for (ux, uy, u, v) in corners {
                    let cx = a * ux + c * uy + e;
                    let cy = b * ux + d * uy + f;
                    if !cx.is_finite() || !cy.is_finite() {
                        ok = false;
                        break;
                    }
                    let sp = map(cx, cy);
                    if !sp.x.is_finite() || !sp.y.is_finite() {
                        ok = false;
                        break;
                    }
                    mesh.vertices.push(egui::epaint::Vertex {
                        pos: sp,
                        uv: pos2(u, v),
                        color: Color32::WHITE,
                    });
                }
                if !ok || mesh.vertices.len() != 4 {
                    continue;
                }
                mesh.indices = vec![0, 1, 2, 0, 2, 3];
                clipped.add(egui::Shape::mesh(mesh));
            }
            CanvasOp::Clear { .. } => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_canvas_frame_transformed(
    painter: &egui::Painter,
    ctx: &egui::Context,
    tab_id: u64,
    canvas_index: usize,
    generation: u64,
    frame: &CanvasFrame,
    xf: PaintXform,
    box_x: f32,
    box_y: f32,
    box_w: f32,
    box_h: f32,
) {
    if !box_w.is_finite()
        || !box_h.is_finite()
        || box_w <= 0.0
        || box_h <= 0.0
    {
        return;
    }
    // Pixel frames cannot be rotated via egui's image primitive without an
    // offscreen pass; keep them visible using the mapped AABB fallback.
    if let Some((w, h, rgba)) = gl_pixel_payload(&frame.pixels) {
        let pts = [
            xf.map(box_x, box_y),
            xf.map(box_x + box_w, box_y),
            xf.map(box_x + box_w, box_y + box_h),
            xf.map(box_x, box_y + box_h),
        ];
        if let Some(bounds) = points_bounds(&pts) {
            if bounds.width() > 0.0 && bounds.height() > 0.0 {
                if paint_gl_canvas_pixels(
                    painter,
                    ctx,
                    tab_id,
                    canvas_index,
                    generation,
                    frame.seq,
                    w,
                    h,
                    rgba,
                    bounds,
                ) {
                    return;
                }
            }
        }
    }
    if !frame.width.is_finite()
        || !frame.height.is_finite()
        || frame.width <= 0.0
        || frame.height <= 0.0
    {
        return;
    }
    let sx_css = box_w / frame.width;
    let sy_css = box_h / frame.height;
    if !sx_css.is_finite() || !sy_css.is_finite() || sx_css <= 0.0 || sy_css <= 0.0 {
        return;
    }
    let map = |x: f32, y: f32| -> egui::Pos2 {
        xf.map(box_x + x * sx_css, box_y + y * sy_css)
    };
    let origin_px = map(0.0, 0.0);
    let bx = map(1.0, 0.0) - origin_px;
    let by = map(0.0, 1.0) - origin_px;
    let det = (bx.x * by.y - bx.y * by.x).abs();
    let stroke_scale = if det.is_finite() { det.sqrt() } else { 0.0 };
    if !stroke_scale.is_finite() || stroke_scale <= 0.0 {
        return;
    }
    let clip_poly: Vec<egui::Pos2> = [
        map(0.0, 0.0),
        map(frame.width, 0.0),
        map(frame.width, frame.height),
        map(0.0, frame.height),
    ]
    .to_vec();
    if points_bounds(&clip_poly).is_none() {
        return;
    }
    let make_clipped = |base: &egui::Painter| -> egui::Painter {
        // Conservative AABB of the affine-mapped canvas quad.
        match points_bounds(&clip_poly) {
            Some(b) => base.with_clip_rect(b.intersect(base.clip_rect())),
            None => base.with_clip_rect(egui::Rect::NOTHING),
        }
    };
    let clipped = make_clipped(painter);
    let polygon_meshes = cached_canvas_polygon_meshes(ctx, &frame.ops);
    let mut polygon_index = 0usize;
    for op in &frame.ops {
        match op {
            CanvasOp::Circle {
                x,
                y,
                r: radius,
                color,
                shadow_blur,
                shadow_color,
                gradient,
            } => {
                if (color.a == 0 && gradient.is_none())
                    || !x.is_finite()
                    || !y.is_finite()
                    || !radius.is_finite()
                    || *radius <= 0.0
                {
                    continue;
                }
                let center = map(*x, *y);
                if !center.x.is_finite() || !center.y.is_finite() {
                    continue;
                }
                if let Some(sc) = shadow_color {
                    if sc.a > 0 && shadow_blur.is_finite() && *shadow_blur > 0.0 {
                        let blur_px = *shadow_blur * stroke_scale;
                        for (ratio, alpha_fraction) in [
                            (1.0_f32, 0.08_f32),
                            (0.55_f32, 0.18_f32),
                            (0.2_f32, 0.35_f32),
                        ] {
                            let rr = *radius + *shadow_blur * ratio;
                            if !rr.is_finite() || rr <= 0.0 {
                                continue;
                            }
                            let a = scaled_shadow_alpha(sc.a, alpha_fraction);
                            if a == 0 {
                                continue;
                            }
                            let mut pts = Vec::with_capacity(32);
                            for i in 0..32 {
                                let ang =
                                    std::f32::consts::TAU * i as f32 / 32.0;
                                pts.push(map(*x + rr * ang.cos(), *y + rr * ang.sin()));
                            }
                            let gc = egui::Color32::from_rgba_unmultiplied(
                                sc.r, sc.g, sc.b, a,
                            );
                            fill_polygon(&clipped, &pts, gc);
                        }
                        let _ = blur_px;
                    }
                }
                if let Some(g) = gradient {
                    let local_mesh =
                        gradient_circle_mesh(pos2(*x, *y), *radius, *radius, |p| {
                            color32(canvas_gradient_color(g, p.x, p.y))
                        });
                    if !local_mesh.is_empty() {
                        let mut mesh = egui::Mesh::default();
                        let mut finite = true;
                        for v in &local_mesh.vertices {
                            let mut nv = *v;
                            nv.pos = map(v.pos.x, v.pos.y);
                            if !nv.pos.x.is_finite() || !nv.pos.y.is_finite() {
                                finite = false;
                                break;
                            }
                            mesh.vertices.push(nv);
                        }
                        if finite {
                            mesh.indices = local_mesh.indices.clone();
                            mesh.texture_id = local_mesh.texture_id;
                            clipped.add(egui::Shape::mesh(mesh));
                        }
                    }
                } else {
                    let mut pts = Vec::with_capacity(32);
                    for i in 0..32 {
                        let ang = std::f32::consts::TAU * i as f32 / 32.0;
                        pts.push(map(*x + *radius * ang.cos(), *y + *radius * ang.sin()));
                    }
                    fill_polygon(&clipped, &pts, color32(*color));
                }
            }
            CanvasOp::Line {
                x1,
                y1,
                x2,
                y2,
                width,
                color,
            } => {
                if color.a == 0
                    || !x1.is_finite()
                    || !y1.is_finite()
                    || !x2.is_finite()
                    || !y2.is_finite()
                    || !width.is_finite()
                {
                    continue;
                }
                let p1 = map(*x1, *y1);
                let p2 = map(*x2, *y2);
                let stroke_w = *width * stroke_scale;
                if p1.x.is_finite()
                    && p1.y.is_finite()
                    && p2.x.is_finite()
                    && p2.y.is_finite()
                    && stroke_w.is_finite()
                {
                    clipped.line_segment(
                        [p1, p2],
                        Stroke::new(stroke_w.max(0.25), color32(*color)),
                    );
                }
            }
            CanvasOp::Rect {
                x,
                y,
                w,
                h,
                color,
                gradient,
            } => {
                if (color.a == 0 && gradient.is_none())
                    || !x.is_finite()
                    || !y.is_finite()
                    || !w.is_finite()
                    || !h.is_finite()
                {
                    continue;
                }
                let x0 = x.min(x + w);
                let x1 = x.max(x + w);
                let y0 = y.min(y + h);
                let y1 = y.max(y + h);
                if x1 <= x0 || y1 <= y0 {
                    continue;
                }
                if let Some(g) = gradient {
                    let local = gradient_rect_mesh(
                        egui::Rect::from_min_max(pos2(x0, y0), pos2(x1, y1)),
                        |p| color32(canvas_gradient_color(g, p.x, p.y)),
                    );
                    if !local.is_empty() {
                        let mut mesh = egui::Mesh::default();
                        let mut finite = true;
                        for v in &local.vertices {
                            let mut nv = *v;
                            nv.pos = map(v.pos.x, v.pos.y);
                            if !nv.pos.x.is_finite() || !nv.pos.y.is_finite() {
                                finite = false;
                                break;
                            }
                            mesh.vertices.push(nv);
                        }
                        if finite {
                            mesh.indices = local.indices.clone();
                            mesh.texture_id = local.texture_id;
                            clipped.add(egui::Shape::mesh(mesh));
                        }
                    }
                } else {
                    let pts = vec![
                        map(x0, y0),
                        map(x1, y0),
                        map(x1, y1),
                        map(x0, y1),
                    ];
                    fill_polygon(&clipped, &pts, color32(*color));
                }
            }
            CanvasOp::Polygon {
                points,
                color,
                gradient,
            } => {
                let poly_idx = polygon_index;
                polygon_index += 1;
                if let Some(local) = polygon_meshes.get(poly_idx) {
                    if !local.is_empty() {
                        let mut mesh = egui::Mesh::default();
                        let mut finite = true;
                        for v in &local.vertices {
                            let mut nv = *v;
                            nv.pos = map(v.pos.x, v.pos.y);
                            if !nv.pos.x.is_finite() || !nv.pos.y.is_finite() {
                                finite = false;
                                break;
                            }
                            mesh.vertices.push(nv);
                        }
                        if finite {
                            mesh.indices = local.indices.clone();
                            mesh.texture_id = local.texture_id;
                            clipped.add(egui::Shape::mesh(mesh));
                        }
                        continue;
                    }
                }
                if points.len() < 3 || points.len() > MAX_POLYGON_POINTS {
                    continue;
                }
                if let Some(g) = gradient {
                    let local_pts: Vec<egui::Pos2> = points
                        .iter()
                        .map(|&(x, y)| pos2(x, y))
                        .collect();
                    let local = polygon_mesh_with(&local_pts, |p| {
                        color32(canvas_gradient_color(g, p.x, p.y))
                    });
                    if !local.is_empty() {
                        let mut mesh = egui::Mesh::default();
                        let mut finite = true;
                        for v in &local.vertices {
                            let mut nv = *v;
                            nv.pos = map(v.pos.x, v.pos.y);
                            if !nv.pos.x.is_finite() || !nv.pos.y.is_finite() {
                                finite = false;
                                break;
                            }
                            mesh.vertices.push(nv);
                        }
                        if finite {
                            mesh.indices = local.indices.clone();
                            mesh.texture_id = local.texture_id;
                            clipped.add(egui::Shape::mesh(mesh));
                        }
                    }
                } else if color.a > 0 {
                    let screen: Vec<egui::Pos2> =
                        points.iter().map(|(x, y)| map(*x, *y)).collect();
                    fill_polygon(&clipped, &screen, color32(*color));
                }
            }
            // Transformed canvases render vector paths here; text, images and
            // partial clears use the axis-aligned paint path.
            CanvasOp::Text { .. } | CanvasOp::Image { .. } | CanvasOp::Clear { .. } => {}
        }
    }
}

/// Fills a simple polygon using ear clipping (EGUI only supports convex fills).
fn fill_polygon(painter: &egui::Painter, points: &[egui::Pos2], color: egui::Color32) {
    let mesh = polygon_mesh(points, color);
    if !mesh.is_empty() {
        painter.add(egui::Shape::mesh(mesh));
    }
}

fn fill_polygon_with<F>(
    painter: &egui::Painter,
    points: &[egui::Pos2],
    color_at: F,
) where
    F: Fn(egui::Pos2) -> egui::Color32,
{
    let mesh = polygon_mesh_with(points, color_at);
    if !mesh.is_empty() {
        painter.add(egui::Shape::mesh(mesh));
    }
}

/// Triangulate a simple (possibly concave) polygon with ear clipping into a
/// colored mesh. Non-finite input is rejected instead of poisoning the mesh.
fn polygon_mesh(points: &[egui::Pos2], color: egui::Color32) -> egui::Mesh {
    if color.a() == 0 {
        return egui::Mesh::default();
    }
    polygon_mesh_with(points, |_| color)
}

fn polygon_mesh_with<F>(points: &[egui::Pos2], color_at: F) -> egui::Mesh
where
    F: Fn(egui::Pos2) -> egui::Color32,
{
    if points.len() < 3 || points.len() > MAX_POLYGON_POINTS {
        return egui::Mesh::default();
    }
    let mut pts: Vec<egui::Pos2> = Vec::with_capacity(points.len());
    for p in points {
        if !p.x.is_finite() || !p.y.is_finite() {
            return egui::Mesh::default();
        }
        if pts
            .last()
            .map(|last| (*last - *p).length_sq() > 1e-6)
            .unwrap_or(true)
        {
            pts.push(*p);
        }
    }
    if pts.len() > 1 {
        if let (Some(first), Some(last)) = (pts.first(), pts.last()) {
            if (*first - *last).length_sq() <= 1e-6 {
                pts.pop();
            }
        }
    }
    if pts.len() < 3 {
        return egui::Mesh::default();
    }
    // Normalize orientation so ears can be detected with a consistent sign.
    let mut area = 0.0_f32;
    for i in 0..pts.len() {
        let a = pts[i];
        let b = pts[(i + 1) % pts.len()];
        area += a.x * b.y - b.x * a.y;
    }
    if !area.is_finite() || area.abs() < 1e-6 {
        return egui::Mesh::default();
    }
    if area < 0.0 {
        pts.reverse();
    }
    let cross = |a: egui::Pos2, b: egui::Pos2, c: egui::Pos2| -> f32 {
        (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
    };
    let point_in_tri = |p: egui::Pos2, a: egui::Pos2, b: egui::Pos2, c: egui::Pos2| -> bool {
        let d1 = cross(a, b, p);
        let d2 = cross(b, c, p);
        let d3 = cross(c, a, p);
        let has_neg = d1 < -1e-5 || d2 < -1e-5 || d3 < -1e-5;
        let has_pos = d1 > 1e-5 || d2 > 1e-5 || d3 > 1e-5;
        !(has_neg && has_pos)
    };
    let mut mesh = egui::Mesh::default();
    let push_tri = |mesh: &mut egui::Mesh, a: egui::Pos2, b: egui::Pos2, c: egui::Pos2| {
        let cr = cross(a, b, c);
        if !cr.is_finite() || cr.abs() < 1e-6 {
            return;
        }
        let ca = color_at(a);
        let cb = color_at(b);
        let cc = color_at(c);
        if ca.a() == 0 && cb.a() == 0 && cc.a() == 0 {
            return;
        }
        let base = mesh.vertices.len() as u32;
        mesh.colored_vertex(a, ca);
        mesh.colored_vertex(b, cb);
        mesh.colored_vertex(c, cc);
        mesh.add_triangle(base, base + 1, base + 2);
    };
    let mut idx: Vec<usize> = (0..pts.len()).collect();
    let mut guard = 0usize;
    while idx.len() > 3 && guard < 4096 {
        guard += 1;
        let n = idx.len();
        let mut clipped = false;
        for i in 0..n {
            let ia = idx[(i + n - 1) % n];
            let ib = idx[i];
            let ic = idx[(i + 1) % n];
            let (a, b, c) = (pts[ia], pts[ib], pts[ic]);
            let cr = cross(a, b, c);
            if !cr.is_finite() || cr <= 1e-6 {
                continue; // reflex or degenerate
            }
            let mut contains_other = false;
            for j in 0..n {
                let ip = idx[j];
                if ip == ia || ip == ib || ip == ic {
                    continue;
                }
                if point_in_tri(pts[ip], a, b, c) {
                    contains_other = true;
                    break;
                }
            }
            if contains_other {
                continue;
            }
            push_tri(&mut mesh, a, b, c);
            idx.remove(i);
            clipped = true;
            break;
        }
        if !clipped {
            break;
        }
    }
    if idx.len() == 3 {
        push_tri(&mut mesh, pts[idx[0]], pts[idx[1]], pts[idx[2]]);
    } else if idx.len() > 3 {
        // Degenerate/self-intersecting fallback: fan from first vertex.
        for i in 1..idx.len() - 1 {
            push_tri(&mut mesh, pts[idx[0]], pts[idx[i]], pts[idx[i + 1]]);
        }
    }
    mesh
}

fn paint_background_image(
    painter: &egui::Painter,
    r: egui::Rect,
    texture_id: egui::TextureId,
    tex_size: Vec2,
    mode: &str,
    repeat: &str,
    scale: f32,
) {
    if r.width() <= 0.5 || r.height() <= 0.5 || tex_size.x <= 0.0 || tex_size.y <= 0.0 {
        return;
    }
    let uv = egui::Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
    let clipped = painter.with_clip_rect(r);
    match mode {
        "cover" => {
            let fit = (r.width() / tex_size.x).max(r.height() / tex_size.y);
            let size = tex_size * fit;
            let draw_rect = egui::Rect::from_center_size(r.center(), size);
            clipped.image(texture_id, draw_rect, uv, Color32::WHITE);
        }
        "contain" => {
            let fit = (r.width() / tex_size.x)
                .min(r.height() / tex_size.y)
                .max(0.0);
            let size = tex_size * fit;
            let draw_rect = egui::Rect::from_center_size(r.center(), size);
            clipped.image(texture_id, draw_rect, uv, Color32::WHITE);
        }
        _ => {
            // "auto": intrinsic pixel size (1 image px = 1 CSS px) scaled by zoom.
            let tile_w = (tex_size.x * scale).max(4.0);
            let tile_h = (tex_size.y * scale).max(4.0);
            let tile_at = |x: f32, y: f32| egui::Rect::from_min_size(pos2(x, y), vec2(tile_w, tile_h));
            match repeat {
                "repeat" | "repeat-x" | "repeat-y" => {
                    let cols = if repeat == "repeat-y" {
                        1
                    } else {
                        ((r.width() / tile_w).ceil() as usize).clamp(1, 512)
                    };
                    let rows = if repeat == "repeat-x" {
                        1
                    } else {
                        ((r.height() / tile_h).ceil() as usize).clamp(1, 512)
                    };
                    let mut drawn = 0usize;
                    'outer: for row in 0..rows {
                        for col in 0..cols {
                            if drawn >= 4096 {
                                break 'outer;
                            }
                            let pos = pos2(
                                r.left() + col as f32 * tile_w,
                                r.top() + row as f32 * tile_h,
                            );
                            clipped.image(texture_id, tile_at(pos.x, pos.y), uv, Color32::WHITE);
                            drawn += 1;
                        }
                    }
                }
                _ => {
                    clipped.image(texture_id, tile_at(r.left(), r.top()), uv, Color32::WHITE);
                }
            }
        }
    }
}

fn sample_gradient(gradient: &Gradient, t: f32, repeating: bool) -> Color {
    if !repeating || gradient.stops.len() < 2 {
        return gradient.sample(t);
    }
    let first = gradient.stops.first().map(|s| s.offset).unwrap_or(0.0);
    let last = gradient.stops.last().map(|s| s.offset).unwrap_or(1.0);
    let period = last - first;
    if !period.is_finite() || period <= 1e-6 {
        return gradient.stops.last().map(|s| s.color).unwrap_or(Color::TRANSPARENT);
    }
    if !t.is_finite() {
        return gradient.stops[0].color;
    }
    // Inside the authored stop range sample directly (keeps the exact end
    // stop color); outside it wrap periodically in both directions so a
    // repeating gradient whose first stop is > 0 repeats before `first` too.
    if t >= first && t <= last {
        return gradient.sample(t);
    }
    let local = ((t - first) / period).rem_euclid(1.0);
    let wrapped = first + local * period;
    gradient.sample(wrapped)
}

fn gradient_is_repeating(gradient: &Gradient) -> bool {
    matches!(
        gradient.kind,
        GradientKind::RepeatingLinear | GradientKind::RepeatingRadial(_)
    )
}

fn linear_direction(angle_deg: f32) -> Vec2 {
    let angle = angle_deg.to_radians();
    // CSS: 0deg points up, 90deg points right. Screen y grows downwards.
    vec2(angle.sin(), -angle.cos())
}

fn convex_polygon_orientation(poly: &[egui::Pos2]) -> f32 {
    if poly.len() < 3 {
        return 0.0;
    }
    let mut area = 0.0_f32;
    for i in 0..poly.len() {
        let a = poly[i];
        let b = poly[(i + 1) % poly.len()];
        area += a.x * b.y - b.x * a.y;
    }
    if !area.is_finite() || area.abs() < 1e-6 {
        0.0
    } else if area > 0.0 {
        1.0
    } else {
        -1.0
    }
}

fn convex_contains_point(p: egui::Pos2, poly: &[egui::Pos2], sign: f32) -> bool {
    if poly.len() < 3 || sign == 0.0 || !p.x.is_finite() || !p.y.is_finite() {
        return false;
    }
    for i in 0..poly.len() {
        let a = poly[i];
        let b = poly[(i + 1) % poly.len()];
        let cr = (b.x - a.x) * (p.y - a.y) - (b.y - a.y) * (p.x - a.x);
        if cr * sign < -1e-4 {
            return false;
        }
    }
    true
}

/// Convex rounded-rectangle outline in screen coordinates (clockwise).
fn rounded_rect_polygon(rect: egui::Rect, radius: f32) -> Option<Vec<egui::Pos2>> {
    if !rect.min.x.is_finite()
        || !rect.min.y.is_finite()
        || !rect.max.x.is_finite()
        || !rect.max.y.is_finite()
    {
        return None;
    }
    let w = rect.width();
    let h = rect.height();
    if !w.is_finite() || !h.is_finite() || w <= 0.5 || h <= 0.5 {
        return None;
    }
    let r = radius.min(w * 0.5).min(h * 0.5);
    if !r.is_finite() || r <= 0.25 {
        return None;
    }
    const SEG: usize = 8;
    let corners = [
        (rect.left() + r, rect.top() + r, 180.0_f32),
        (rect.right() - r, rect.top() + r, 270.0_f32),
        (rect.right() - r, rect.bottom() - r, 0.0_f32),
        (rect.left() + r, rect.bottom() - r, 90.0_f32),
    ];
    let mut raw: Vec<egui::Pos2> = Vec::with_capacity((SEG + 1) * 4);
    for (cx, cy, start_deg) in corners {
        for step in 0..=SEG {
            let angle = (start_deg + 90.0 * step as f32 / SEG as f32).to_radians();
            let p = pos2(cx + r * angle.cos(), cy + r * angle.sin());
            if !p.x.is_finite() || !p.y.is_finite() {
                return None;
            }
            raw.push(p);
        }
    }
    let mut out: Vec<egui::Pos2> = Vec::with_capacity(raw.len());
    for p in raw {
        if out
            .last()
            .map_or(true, |q: &egui::Pos2| (*q - p).length_sq() > 1e-6)
        {
            out.push(p);
        }
    }
    if out.len() > 1 && (out[0] - *out.last().unwrap()).length_sq() <= 1e-6 {
        out.pop();
    }
    if out.len() < 3 {
        None
    } else {
        Some(out)
    }
}

fn segment_line_intersection(
    p: egui::Pos2,
    q: egui::Pos2,
    a: egui::Pos2,
    b: egui::Pos2,
) -> Option<egui::Pos2> {
    let r = q - p;
    let s = b - a;
    let denom = r.x * s.y - r.y * s.x;
    if !denom.is_finite() || denom.abs() < 1e-9 {
        return None;
    }
    let t = (((a.x - p.x) * s.y - (a.y - p.y) * s.x) / denom).clamp(0.0, 1.0);
    let out = pos2(p.x + r.x * t, p.y + r.y * t);
    if out.x.is_finite() && out.y.is_finite() {
        Some(out)
    } else {
        None
    }
}

/// Sutherland-Hodgman clip of a convex subject polygon against a convex clip
/// polygon (used to clip gradient meshes to rounded rectangles).
fn clip_polygon_to_convex(subject: &[egui::Pos2], clip: &[egui::Pos2]) -> Vec<egui::Pos2> {
    if subject.len() < 3 || clip.len() < 3 {
        return Vec::new();
    }
    let sign = convex_polygon_orientation(clip);
    if sign == 0.0 {
        return Vec::new();
    }
    let mut out: Vec<egui::Pos2> = subject
        .iter()
        .copied()
        .filter(|p| p.x.is_finite() && p.y.is_finite())
        .collect();
    if out.len() < 3 {
        return Vec::new();
    }
    for i in 0..clip.len() {
        if out.is_empty() {
            break;
        }
        let a = clip[i];
        let b = clip[(i + 1) % clip.len()];
        let inside = |p: egui::Pos2| -> bool {
            let cr = (b.x - a.x) * (p.y - a.y) - (b.y - a.y) * (p.x - a.x);
            cr * sign >= -1e-4
        };
        let input = std::mem::take(&mut out);
        let mut result: Vec<egui::Pos2> = Vec::with_capacity(input.len() + 2);
        let mut prev = *input.last().unwrap();
        let mut prev_in = inside(prev);
        for cur in input {
            let cur_in = inside(cur);
            if cur_in {
                if !prev_in {
                    if let Some(x) = segment_line_intersection(prev, cur, a, b) {
                        result.push(x);
                    }
                }
                result.push(cur);
            } else if prev_in {
                if let Some(x) = segment_line_intersection(prev, cur, a, b) {
                    result.push(x);
                }
            }
            prev = cur;
            prev_in = cur_in;
        }
        out = result;
    }
    out
}

fn add_colored_polygon(mesh: &mut egui::Mesh, poly: &[egui::Pos2], color: egui::Color32) {
    if poly.len() < 3 {
        return;
    }
    let base = mesh.vertices.len() as u32;
    for p in poly {
        mesh.colored_vertex(*p, color);
    }
    for i in 1..(poly.len() as u32 - 1) {
        mesh.add_triangle(base, base + i, base + i + 1);
    }
}

fn append_translated_mesh(dst: &mut egui::Mesh, src: &egui::Mesh, offset: egui::Vec2) {
    if src.is_empty() {
        return;
    }
    let base = dst.vertices.len() as u32;
    dst.vertices.reserve(src.vertices.len());
    for v in &src.vertices {
        let mut copy = *v;
        copy.pos += offset;
        dst.vertices.push(copy);
    }
    dst.indices.reserve(src.indices.len());
    for idx in &src.indices {
        dst.indices.push(*idx + base);
    }
}

fn append_linear_gradient_mesh(
    mesh: &mut egui::Mesh,
    rect: egui::Rect,
    gradient: &Gradient,
    repeating: bool,
    clip: Option<&[egui::Pos2]>,
) {
    if !gradient.angle_deg.is_finite()
        || !rect.min.x.is_finite()
        || !rect.min.y.is_finite()
        || !rect.max.x.is_finite()
        || !rect.max.y.is_finite()
    {
        return;
    }
    let dir = linear_direction(gradient.angle_deg);
    if !dir.x.is_finite() || !dir.y.is_finite() {
        return;
    }
    let corners = [
        rect.left_top(),
        rect.right_top(),
        rect.right_bottom(),
        rect.left_bottom(),
    ];
    let center = rect.center();
    let projections: Vec<f32> = corners
        .iter()
        .map(|corner| (*corner - center).dot(dir))
        .collect();
    if projections.iter().any(|v| !v.is_finite()) {
        return;
    }
    let min = projections.iter().copied().fold(f32::INFINITY, f32::min);
    let max = projections.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let range = (max - min).max(0.001);
    let t_at = |p: egui::Pos2| -> f32 { (((p - center).dot(dir)) - min) / range };
    let mut breaks: Vec<f32> = vec![0.0, 1.0];
    if repeating && gradient.stops.len() >= 2 {
        let first = gradient.stops.first().map(|s| s.offset).unwrap_or(0.0);
        let last = gradient.stops.last().map(|s| s.offset).unwrap_or(1.0);
        let period = last - first;
        if period.is_finite() && period > 1e-6 {
            let k_min = ((-last) / period).floor() as i64 - 1;
            let k_max = ((1.0 - first) / period).ceil() as i64 + 1;
            let max_cycles = 600i64;
            let k_lo = k_min.max(-max_cycles);
            let k_hi = k_max.min(max_cycles);
            for k in k_lo..=k_hi {
                let base = k as f32 * period;
                for stop in &gradient.stops {
                    let t = base + stop.offset;
                    if t.is_finite() && t > 0.0 && t < 1.0 {
                        breaks.push(t);
                    }
                }
            }
        }
    } else {
        for stop in &gradient.stops {
            let t = stop.offset;
            if t.is_finite() && t > 0.0 && t < 1.0 {
                breaks.push(t);
            }
        }
    }
    breaks.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    breaks.dedup_by(|a, b| (*a - *b).abs() < 1e-4);
    if breaks.len() < 2 {
        let c = color32(sample_gradient(gradient, 0.5, repeating));
        if let Some(cp) = clip {
            let clipped = clip_polygon_to_convex(&corners, cp);
            add_colored_polygon(mesh, &clipped, c);
        } else {
            mesh.add_colored_rect(rect, c);
        }
        return;
    }
    let clip_half = |poly: &[egui::Pos2], threshold: f32, keep_greater: bool| -> Vec<egui::Pos2> {
        let mut out: Vec<egui::Pos2> = Vec::with_capacity(poly.len() + 2);
        if poly.is_empty() {
            return out;
        }
        let inside = |t: f32| if keep_greater { t >= threshold } else { t <= threshold };
        let intersect = |a: egui::Pos2, b: egui::Pos2, ta: f32, tb: f32| -> egui::Pos2 {
            let denom = tb - ta;
            if denom.abs() < 1e-6 {
                return b;
            }
            let k = ((threshold - ta) / denom).clamp(0.0, 1.0);
            egui::pos2(a.x + (b.x - a.x) * k, a.y + (b.y - a.y) * k)
        };
        for i in 0..poly.len() {
            let a = poly[i];
            let b = poly[(i + 1) % poly.len()];
            let ta = t_at(a);
            let tb = t_at(b);
            let in_a = inside(ta);
            let in_b = inside(tb);
            if in_a && in_b {
                out.push(b);
            } else if in_a && !in_b {
                out.push(intersect(a, b, ta, tb));
            } else if !in_a && in_b {
                out.push(intersect(a, b, ta, tb));
                out.push(b);
            }
        }
        out
    };
    for pair in breaks.windows(2) {
        let (t0, t1) = (pair[0], pair[1]);
        if !t0.is_finite() || !t1.is_finite() || t1 - t0 < 1e-5 {
            continue;
        }
        let mut poly: Vec<egui::Pos2> = corners.to_vec();
        poly = clip_half(&poly, t0, true);
        poly = clip_half(&poly, t1, false);
        if let Some(cp) = clip {
            poly = clip_polygon_to_convex(&poly, cp);
        }
        if poly.len() < 3 {
            continue;
        }
        let base = mesh.vertices.len() as u32;
        // Sample colors just inside the strip interior so hard stops (two stops
        // at the same offset, e.g. `color 1px, transparent 1px`) produce a crisp
        // discontinuity instead of bleeding the previous color across the strip.
        let inset = (t1 - t0) * 1e-3;
        let lo = t0 + inset;
        let hi = (t1 - inset).max(lo);
        for v in &poly {
            let raw_t = t_at(*v);
            let t = if raw_t.is_finite() {
                raw_t.clamp(lo, hi)
            } else {
                lo
            };
            mesh.colored_vertex(*v, color32(sample_gradient(gradient, t, repeating)));
        }
        for i in 1..(poly.len() as u32 - 1) {
            mesh.add_triangle(base, base + i, base + i + 1);
        }
    }
}

fn radial_extent_scale(
    center: egui::Pos2,
    w: f32,
    h: f32,
    spec: &RadialSpec,
    scale: f32,
) -> (f32, f32) {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    // Returns (rx, ry) radii in screen units.
    let corners = [
        egui::pos2(0.0, 0.0),
        egui::pos2(w, 0.0),
        egui::pos2(w, h),
        egui::pos2(0.0, h),
    ];
    let mut corner_dists: Vec<f32> = Vec::with_capacity(4);
    for c in corners {
        let dx = c.x - center.x;
        let dy = c.y - center.y;
        let k = ((dx / (w * 0.5).max(0.001)).powi(2) + (dy / (h * 0.5).max(0.001)).powi(2))
            .sqrt();
        corner_dists.push(k);
    }
    let max_corner = corner_dists.iter().copied().fold(0.0_f32, f32::max);
    let min_corner = corner_dists.iter().copied().fold(f32::INFINITY, f32::min).min(max_corner);
    let mut rx = w * 0.5;
    let mut ry = h * 0.5;
    match &spec.extent {
        RadialExtent::ExplicitPx(ew, eh) => {
            if spec.circle {
                rx = (ew * scale).max(1.0);
                ry = rx;
            } else {
                rx = (ew * scale).max(1.0);
                ry = (eh * scale).max(1.0);
            }
        }
        other => {
            if spec.circle {
                let base = 1.0_f32;
                // Circle: distance from center to corners/sides in px.
                let mut dists: Vec<f32> = Vec::new();
                for c in corners {
                    dists.push(((c.x - center.x).powi(2) + (c.y - center.y).powi(2)).sqrt());
                }
                let closest_side = [
                    center.x,
                    w - center.x,
                    center.y,
                    h - center.y,
                ]
                .into_iter()
                .fold(f32::INFINITY, f32::min)
                .max(0.001);
                let farthest_side = [
                    center.x,
                    w - center.x,
                    center.y,
                    h - center.y,
                ]
                .into_iter()
                .fold(0.0_f32, f32::max)
                .max(0.001);
                let closest_corner = dists.iter().copied().fold(f32::INFINITY, f32::min);
                let farthest_corner = dists.iter().copied().fold(0.0_f32, f32::max);
                let r = match other {
                    RadialExtent::ClosestSide => closest_side,
                    RadialExtent::FarthestSide => farthest_side,
                    RadialExtent::ClosestCorner => closest_corner,
                    RadialExtent::FarthestCorner => farthest_corner,
                    RadialExtent::ExplicitPx(..) => base,
                };
                rx = r.max(0.001);
                ry = rx;
            } else {
                match other {
                    RadialExtent::ClosestSide => {
                        rx = center.x.min(w - center.x).max(0.001);
                        ry = center.y.min(h - center.y).max(0.001);
                    }
                    RadialExtent::FarthestSide => {
                        rx = center.x.max(w - center.x).max(0.001);
                        ry = center.y.max(h - center.y).max(0.001);
                    }
                    RadialExtent::ClosestCorner => {
                        rx *= min_corner.max(0.001);
                        ry *= min_corner.max(0.001);
                    }
                    RadialExtent::FarthestCorner | RadialExtent::ExplicitPx(..) => {
                        rx *= max_corner.max(0.001);
                        ry *= max_corner.max(0.001);
                    }
                }
            }
        }
    }
    let rx = if rx.is_finite() && rx > 0.0 { rx } else { 1.0 };
    let ry = if ry.is_finite() && ry > 0.0 { ry } else { 1.0 };
    (rx, ry)
}

fn append_radial_gradient_mesh(
    mesh: &mut egui::Mesh,
    rect: egui::Rect,
    gradient: &Gradient,
    spec: &RadialSpec,
    repeating: bool,
    grid: usize,
    scale: f32,
    clip: Option<&[egui::Pos2]>,
) {
    if !rect.min.x.is_finite()
        || !rect.min.y.is_finite()
        || !rect.max.x.is_finite()
        || !rect.max.y.is_finite()
    {
        return;
    }
    let grid = grid.clamp(2, 24);
    let local_cx = rect.width() * (spec.center_x_pct / 100.0);
    let local_cy = rect.height() * (spec.center_y_pct / 100.0);
    let cx = rect.left() + local_cx;
    let cy = rect.top() + local_cy;
    if !local_cx.is_finite() || !local_cy.is_finite() || !cx.is_finite() || !cy.is_finite() {
        return;
    }
    // `radial_extent_scale` measures corners around the gradient centre in
    // rect-local coordinates, so pass the centre relative to the rect rather
    // than its absolute screen position (which broke every offset rect).
    let (rx, ry) = radial_extent_scale(
        egui::pos2(local_cx, local_cy),
        rect.width(),
        rect.height(),
        spec,
        scale,
    );
    if !rx.is_finite() || !ry.is_finite() || rx <= 0.0 || ry <= 0.0 {
        return;
    }
    let sample_at = |p: egui::Pos2| -> egui::Color32 {
        if !p.x.is_finite() || !p.y.is_finite() {
            return Color32::TRANSPARENT;
        }
        let dx = (p.x - cx) / rx;
        let dy = (p.y - cy) / ry;
        let t = (dx * dx + dy * dy).sqrt();
        let t = if t.is_finite() { t } else { 1.0 };
        color32(sample_gradient(gradient, t, repeating))
    };
    if let Some(cp) = clip {
        let sign = convex_polygon_orientation(cp);
        if sign == 0.0 {
            return;
        }
        for iy in 0..grid {
            let y0 = rect.top() + rect.height() * iy as f32 / grid as f32;
            let y1 = rect.top() + rect.height() * (iy + 1) as f32 / grid as f32;
            for ix in 0..grid {
                let x0 = rect.left() + rect.width() * ix as f32 / grid as f32;
                let x1 = rect.left() + rect.width() * (ix + 1) as f32 / grid as f32;
                let quad = [
                    pos2(x0, y0),
                    pos2(x1, y0),
                    pos2(x1, y1),
                    pos2(x0, y1),
                ];
                let all_inside = quad
                    .iter()
                    .all(|p| convex_contains_point(*p, cp, sign));
                if all_inside {
                    let base = mesh.vertices.len() as u32;
                    for p in quad {
                        mesh.colored_vertex(p, sample_at(p));
                    }
                    mesh.add_triangle(base, base + 1, base + 2);
                    mesh.add_triangle(base, base + 2, base + 3);
                } else {
                    let clipped = clip_polygon_to_convex(&quad, cp);
                    if clipped.len() < 3 {
                        continue;
                    }
                    let base = mesh.vertices.len() as u32;
                    for p in &clipped {
                        mesh.colored_vertex(*p, sample_at(*p));
                    }
                    for i in 1..(clipped.len() as u32 - 1) {
                        mesh.add_triangle(base, base + i, base + i + 1);
                    }
                }
            }
        }
        return;
    }
    let base = mesh.vertices.len() as u32;
    for iy in 0..=grid {
        let fy = iy as f32 / grid as f32;
        let y = rect.top() + rect.height() * fy;
        for ix in 0..=grid {
            let fx = ix as f32 / grid as f32;
            let x = rect.left() + rect.width() * fx;
            let p = egui::pos2(x, y);
            mesh.colored_vertex(p, sample_at(p));
        }
    }
    let stride = (grid + 1) as u32;
    for iy in 0..grid as u32 {
        for ix in 0..grid as u32 {
            let a = base + iy * stride + ix;
            let b = a + 1;
            let c = a + stride;
            let d = c + 1;
            mesh.add_triangle(a, b, d);
            mesh.add_triangle(a, d, c);
        }
    }
}

fn append_gradient_mesh(
    mesh: &mut egui::Mesh,
    rect: egui::Rect,
    gradient: &Gradient,
    grid: usize,
    scale: f32,
    clip: Option<&[egui::Pos2]>,
) {
    if !rect.min.x.is_finite()
        || !rect.min.y.is_finite()
        || !rect.max.x.is_finite()
        || !rect.max.y.is_finite()
        || !rect.width().is_finite()
        || !rect.height().is_finite()
        || rect.width() <= 0.01
        || rect.height() <= 0.01
    {
        return;
    }
    match &gradient.kind {
        GradientKind::Linear | GradientKind::RepeatingLinear => {
            append_linear_gradient_mesh(mesh, rect, gradient, gradient_is_repeating(gradient), clip)
        }
        GradientKind::Radial(spec) | GradientKind::RepeatingRadial(spec) => {
            append_radial_gradient_mesh(
                mesh,
                rect,
                gradient,
                spec,
                gradient_is_repeating(gradient),
                grid,
                scale,
                clip,
            )
        }
    }
}

/// egui temporary-data key for the static gradient mesh cache.
const GRADIENT_MESH_CACHE_ID: &str = "foren_gradient_mesh_cache";
const MAX_CACHED_GRADIENT_MESHES: usize = 128;

/// Structural cache key for a gradient brush. Floats are compared by bit
/// pattern so identical static gradients hit across frames while animated
/// gradients (changing angle/offset/colour) miss and re-tessellate.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct GradientKey {
    kind: u8,
    angle_bits: u32,
    radial: Option<(bool, u8, u32, u32, u32, u32)>,
    stops: Vec<(u32, u32)>,
}

fn pack_color(c: Color) -> u32 {
    ((c.r as u32) << 24) | ((c.g as u32) << 16) | ((c.b as u32) << 8) | c.a as u32
}

fn gradient_key(gradient: &Gradient) -> GradientKey {
    let (kind, radial) = match &gradient.kind {
        GradientKind::Linear => (0, None),
        GradientKind::RepeatingLinear => (1, None),
        GradientKind::Radial(spec) | GradientKind::RepeatingRadial(spec) => {
            let repeating = matches!(gradient.kind, GradientKind::RepeatingRadial(_));
            let (tag, ex0, ex1) = match &spec.extent {
                RadialExtent::FarthestCorner => (0u8, 0u32, 0u32),
                RadialExtent::ClosestSide => (1, 0, 0),
                RadialExtent::FarthestSide => (2, 0, 0),
                RadialExtent::ClosestCorner => (3, 0, 0),
                RadialExtent::ExplicitPx(w, h) => (4, w.to_bits(), h.to_bits()),
            };
            (
                if repeating { 3u8 } else { 2u8 },
                Some((
                    spec.circle,
                    tag,
                    ex0,
                    ex1,
                    spec.center_x_pct.to_bits(),
                    spec.center_y_pct.to_bits(),
                )),
            )
        }
    };
    GradientKey {
        kind,
        angle_bits: gradient.angle_deg.to_bits(),
        radial,
        stops: gradient
            .stops
            .iter()
            .map(|s| (s.offset.to_bits(), pack_color(s.color)))
            .collect(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct GradientMeshKey {
    gradient: GradientKey,
    width_bits: u32,
    height_bits: u32,
    scale_bits: u32,
    /// Rounded-rectangle clip radius in screen px (0 = unclipped square).
    radius_bits: u32,
    grid: u8,
}

fn gradient_mesh_key(
    gradient: &Gradient,
    width: f32,
    height: f32,
    scale: f32,
    radius: f32,
    grid: usize,
) -> GradientMeshKey {
    let radius = if radius.is_finite() && radius > 0.25 {
        radius
    } else {
        0.0
    };
    GradientMeshKey {
        gradient: gradient_key(gradient),
        width_bits: if width.is_finite() { width.to_bits() } else { 0 },
        height_bits: if height.is_finite() { height.to_bits() } else { 0 },
        scale_bits: if scale.is_finite() { scale.to_bits() } else { 0 },
        radius_bits: radius.to_bits(),
        grid: grid.clamp(2, 24) as u8,
    }
}

#[derive(Clone)]
struct GradientMeshEntry {
    mesh: egui::Mesh,
    last_used: u64,
}

#[derive(Clone, Default)]
struct GradientMeshCache {
    entries: HashMap<GradientMeshKey, GradientMeshEntry>,
    tick: u64,
}

/// Return a tessellated mesh for `key`, building it at most once while the
/// cached entry remains. Meshes are stored in local (origin = 0,0) coordinates
/// so scrolling/frame changes only need a cheap translation copy.
fn cached_gradient_mesh<F>(
    ctx: &egui::Context,
    key: GradientMeshKey,
    build: F,
) -> egui::Mesh
where
    F: FnOnce() -> egui::Mesh,
{
    let cache_id = egui::Id::unique(GRADIENT_MESH_CACHE_ID);
    let hit = ctx.data_mut(|d| {
        let cache = d.get_temp_mut_or_default::<GradientMeshCache>(cache_id);
        cache.tick = cache.tick.wrapping_add(1);
        let tick = cache.tick;
        cache.entries.get_mut(&key).map(|entry| {
            entry.last_used = tick;
            entry.mesh.clone()
        })
    });
    if let Some(mesh) = hit {
        return mesh;
    }
    let mesh = build();
    ctx.data_mut(|d| {
        let cache = d.get_temp_mut_or_default::<GradientMeshCache>(cache_id);
        cache.tick = cache.tick.wrapping_add(1);
        let tick = cache.tick;
        cache.entries.insert(
            key,
            GradientMeshEntry {
                mesh: mesh.clone(),
                last_used: tick,
            },
        );
        if cache.entries.len() > MAX_CACHED_GRADIENT_MESHES {
            let mut by_age: Vec<(GradientMeshKey, u64)> = cache
                .entries
                .iter()
                .map(|(k, e)| (k.clone(), e.last_used))
                .collect();
            by_age.sort_by_key(|(_, tick)| *tick);
            let remove_count =
                cache.entries.len() - MAX_CACHED_GRADIENT_MESHES / 2;
            for (old_key, _) in by_age.into_iter().take(remove_count) {
                cache.entries.remove(&old_key);
            }
        }
    });
    mesh
}

fn build_local_gradient_mesh(
    gradient: &Gradient,
    size: Vec2,
    scale: f32,
    grid: usize,
    radius: f32,
) -> egui::Mesh {
    if !size.x.is_finite()
        || !size.y.is_finite()
        || size.x <= 0.01
        || size.y <= 0.01
    {
        return egui::Mesh::default();
    }
    let local_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
    let clip_poly = if radius.is_finite() && radius > 0.25 {
        rounded_rect_polygon(local_rect, radius)
    } else {
        None
    };
    let mut mesh = egui::Mesh::default();
    append_gradient_mesh(
        &mut mesh,
        local_rect,
        gradient,
        grid,
        scale,
        clip_poly.as_deref(),
    );
    mesh
}

/// Fetch/build a local-space gradient mesh through the frame cache.
fn cached_local_gradient_mesh(
    ctx: &egui::Context,
    gradient: &Gradient,
    size: Vec2,
    scale: f32,
    grid: usize,
    radius: f32,
) -> egui::Mesh {
    if !size.x.is_finite()
        || !size.y.is_finite()
        || size.x <= 0.01
        || size.y <= 0.01
    {
        return egui::Mesh::default();
    }
    let key = gradient_mesh_key(gradient, size.x, size.y, scale, radius, grid);
    cached_gradient_mesh(ctx, key, || {
        build_local_gradient_mesh(gradient, size, scale, grid, radius)
    })
}

/// Append a local-space gradient mesh translated to `offset` inside `dst`.
fn append_local_gradient_mesh(
    dst: &mut egui::Mesh,
    local: &egui::Mesh,
    offset: egui::Vec2,
) {
    append_translated_mesh(dst, local, offset);
}

fn paint_gradient(
    painter: &egui::Painter,
    ctx: &egui::Context,
    rect: egui::Rect,
    gradient: &Gradient,
    radius: f32,
    scale: f32,
) {
    let local = cached_local_gradient_mesh(ctx, gradient, rect.size(), scale, 20, radius);
    if local.is_empty() {
        return;
    }
    let mut mesh = egui::Mesh::default();
    append_local_gradient_mesh(&mut mesh, &local, rect.min.to_vec2());
    if !mesh.is_empty() {
        painter.add(egui::Shape::mesh(mesh));
    }
}

fn loading_view(ui: &mut Ui, p: &Palette, url: &str) {
    let host = host_of(url);
    ui.add_space((ui.available_height() * 0.25).clamp(30.0, 160.0));
    ui.vertical_centered(|ui| {
        ui.add(egui::Spinner::new().size(30.0).color(p.accent));
        ui.add_space(14.0);
        ui.label(
            RichText::new(format!("Loading {host}…"))
                .size(widgets::scale_size(15.0))
                .color(p.text),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new("Fetching the page with foren-core")
                .size(widgets::scale_size(12.0))
                .color(p.muted),
        );
    });
}

fn error_view(
    ui: &mut Ui,
    p: &Palette,
    url: &str,
    message: &str,
    actions: &mut Vec<Action>,
) {
    let host = host_of(url);
    ScrollArea::vertical()
        .id_salt("web-error-scroll")
        .auto_shrink([false; 2])
        .show(ui, |ui| {
            ui.add_space((ui.available_height() * 0.14).clamp(24.0, 120.0));
            ui.vertical_centered(|ui| {
                ui.set_max_width(640.0);
                widgets::card_frame(p).show(ui, |ui| {
                    ui.set_width((ui.available_width() - 36.0).max(160.0));
                    ui.vertical_centered(|ui| {
                        let (fav, _) =
                            ui.allocate_exact_size(Vec2::splat(44.0), Sense::hover());
                        widgets::paint_favicon(ui.painter(), fav, url, &host, p);
                        ui.add_space(10.0);
                        ui.label(
                            RichText::new("Couldn't load this page")
                                .size(widgets::scale_size(20.0))
                                .color(p.text),
                        );
                        ui.add_space(3.0);
                        ui.label(
                            RichText::new(widgets::truncate(url, 80))
                                .font(widgets::mono(12.0))
                                .color(p.muted),
                        );
                        ui.add_space(14.0);
                        Frame::new()
                            .fill(with_alpha(p.danger, 22))
                            .stroke(Stroke::new(1.0, with_alpha(p.danger, 110)))
                            .corner_radius(CornerRadius::same(10))
                            .inner_margin(Margin::symmetric(14, 10))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(message)
                                        .size(widgets::scale_size(13.0))
                                        .color(p.text),
                                );
                            });
                        ui.add_space(18.0);
                        ui.horizontal(|ui| {
                            if widgets::pill_button(
                                ui,
                                "Try again",
                                Some(Icon::Reload),
                                true,
                                true,
                                p,
                            )
                            .clicked()
                            {
                                actions.push(Action::Reload);
                            }
                            if widgets::pill_button(
                                ui,
                                "Back to start page",
                                Some(Icon::Home),
                                false,
                                true,
                                p,
                            )
                            .clicked()
                            {
                                actions.push(Action::Navigate("foren://newtab".to_string()));
                            }
                        });
                    });
                });
                ui.add_space(24.0);
            });
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::CanvasGradientStop;
    use foren_core::css::ColorStop;

    #[test]
    fn layout_boxes_hash_is_stable_order_independent_and_detects_changes() {
        let make = |node_id: u32,
                    x: f32,
                    y: f32,
                    w: f32,
                    h: f32,
                    fixed: bool|
         -> LayoutBox {
            LayoutBox {
                node_id,
                x,
                y,
                w,
                h,
                fixed,
                visibility_hidden: false,
            }
        };
        let a = make(1, 10.0, 20.0, 30.0, 40.0, false);
        let b = make(2, 0.0, 0.0, 100.0, 50.0, true);
        let c = make(3, 0.0, 0.0, 0.0, 0.0, false);

        assert_ne!(layout_boxes_hash(&[]), 0, "initial sentinel is 0");
        assert_eq!(layout_boxes_hash(&[a, b]), layout_boxes_hash(&[b, a]));
        assert_eq!(layout_boxes_hash(&[a, b]), layout_boxes_hash(&[a, b]));
        assert_ne!(layout_boxes_hash(&[a]), layout_boxes_hash(&[a, b]));
        assert_ne!(layout_boxes_hash(&[a]), layout_boxes_hash(&[make(1, 11.0, 20.0, 30.0, 40.0, false)]));
        assert_ne!(layout_boxes_hash(&[a]), layout_boxes_hash(&[make(1, 10.0, 20.0, 30.0, 40.0, true)]));
        assert_ne!(layout_boxes_hash(&[a]), layout_boxes_hash(&[c]));
        assert_ne!(layout_boxes_hash(&[a]), layout_boxes_hash(&[LayoutBox { visibility_hidden: true, ..a }]));
        assert_eq!(layout_boxes_hash(&[make(1, -0.0, 0.0, 1.0, 1.0, true)]), layout_boxes_hash(&[make(1, -0.0, 0.0, 1.0, 1.0, true)]));
    }

    fn linear_red_blue() -> Gradient {
        Gradient {
            angle_deg: 90.0,
            kind: GradientKind::Linear,
            stops: vec![
                ColorStop {
                    offset: 0.0,
                    color: Color::rgb(255, 0, 0),
                    px: None,
                },
                ColorStop {
                    offset: 1.0,
                    color: Color::rgb(0, 0, 255),
                    px: None,
                },
            ],
        }
    }

    #[test]
    fn rounded_rect_polygon_clips_gradient_corners() {
        let r = egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 60.0));
        let poly = rounded_rect_polygon(r, 20.0).expect("rounded polygon");
        let sign = convex_polygon_orientation(&poly);
        assert_eq!(sign, 1.0);
        assert!(convex_contains_point(pos2(50.0, 30.0), &poly, sign));
        assert!(!convex_contains_point(pos2(0.5, 0.5), &poly, sign));
        assert!(!convex_contains_point(pos2(99.5, 0.5), &poly, sign));

        let rect_poly = [r.left_top(), r.right_top(), r.right_bottom(), r.left_bottom()];
        let clipped = clip_polygon_to_convex(&rect_poly, &poly);
        assert!(clipped.len() >= 3);
        // Rounded clipping removes the four corner areas.
        let mut area = 0.0_f32;
        for i in 0..clipped.len() {
            let a = clipped[i];
            let b = clipped[(i + 1) % clipped.len()];
            area += a.x * b.y - b.x * a.y;
        }
        let area = area.abs() * 0.5;
        assert!(area < 100.0 * 60.0 - 100.0, "clipped area {area}");
        assert!(area > 100.0 * 60.0 - 400.0, "clipped area {area}");

        let mut mesh = egui::Mesh::default();
        append_gradient_mesh(
            &mut mesh,
            r,
            &linear_red_blue(),
            20,
            1.0,
            Some(&poly),
        );
        assert!(!mesh.is_empty());
        assert!(mesh.is_valid());
        for v in &mesh.vertices {
            assert!(v.pos.x.is_finite() && v.pos.y.is_finite());
            assert!(
                convex_contains_point(v.pos, &poly, sign),
                "vertex {:?} outside rounded clip",
                v.pos
            );
        }

        let pill = rounded_rect_polygon(r, 999.0).expect("pill polygon clamps radius");
        let pill_sign = convex_polygon_orientation(&pill);
        assert!(pill.iter().all(|p| r.contains(*p)));
        assert!(!convex_contains_point(pos2(1.0, 1.0), &pill, pill_sign));
        assert!(rounded_rect_polygon(r, 0.0).is_none());
    }

    #[test]
    fn radial_gradient_mesh_is_clipped_and_finite() {
        let r = egui::Rect::from_min_size(pos2(10.0, 20.0), vec2(120.0, 80.0));
        let clip = rounded_rect_polygon(r, 18.0).expect("rounded polygon");
        let sign = convex_polygon_orientation(&clip);
        let gradient = Gradient {
            angle_deg: 180.0,
            kind: GradientKind::Radial(RadialSpec {
                circle: true,
                extent: RadialExtent::FarthestCorner,
                center_x_pct: 50.0,
                center_y_pct: 50.0,
            }),
            stops: vec![
                ColorStop {
                    offset: 0.0,
                    color: Color::rgb(255, 255, 0),
                    px: None,
                },
                ColorStop {
                    offset: 1.0,
                    color: Color::TRANSPARENT,
                    px: None,
                },
            ],
        };
        let mut mesh = egui::Mesh::default();
        append_gradient_mesh(&mut mesh, r, &gradient, 10, 1.0, Some(&clip));
        assert!(!mesh.is_empty());
        assert!(mesh.is_valid());
        for v in &mesh.vertices {
            assert!(v.pos.x.is_finite() && v.pos.y.is_finite());
            assert!(
                convex_contains_point(v.pos, &clip, sign),
                "radial vertex {:?} outside clip",
                v.pos
            );
        }
    }

    #[test]
    fn translated_tile_mesh_preserves_valid_indices() {
        let tile = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(20.0, 20.0));
        let mut template = egui::Mesh::default();
        append_gradient_mesh(&mut template, tile, &linear_red_blue(), 20, 1.0, None);
        assert!(!template.is_empty());
        let mut combined = egui::Mesh::default();
        append_translated_mesh(&mut combined, &template, vec2(100.0, 40.0));
        append_translated_mesh(&mut combined, &template, vec2(120.0, 40.0));
        assert!(combined.is_valid());
        assert_eq!(combined.vertices.len(), template.vertices.len() * 2);
        assert!(combined.vertices.iter().all(|v| v.pos.x >= 100.0 && v.pos.y >= 40.0));
    }

    fn test_linear_gradient() -> CanvasGradient {
        CanvasGradient {
            radial: false,
            x0: 0.0,
            y0: 0.0,
            r0: 0.0,
            x1: 100.0,
            y1: 0.0,
            r1: 0.0,
            stops: vec![
                CanvasGradientStop {
                    offset: 0.0,
                    color: Color::rgb(255, 0, 0),
                },
                CanvasGradientStop {
                    offset: 1.0,
                    color: Color::rgb(0, 0, 255),
                },
            ],
        }
    }

    #[test]
    fn canvas_gradient_color_linear_interpolates_clamps_and_handles_empty() {
        let g = test_linear_gradient();
        assert_eq!(canvas_gradient_color(&g, -20.0, 5.0), Color::rgb(255, 0, 0));
        assert_eq!(canvas_gradient_color(&g, 0.0, 0.0), Color::rgb(255, 0, 0));
        assert_eq!(canvas_gradient_color(&g, 50.0, 0.0), Color::rgb(128, 0, 128));
        assert_eq!(canvas_gradient_color(&g, 100.0, 0.0), Color::rgb(0, 0, 255));
        assert_eq!(canvas_gradient_color(&g, 500.0, 0.0), Color::rgb(0, 0, 255));
        let mut unsorted = g.clone();
        unsorted.stops.reverse();
        assert_eq!(canvas_gradient_color(&unsorted, 50.0, 0.0), Color::rgb(128, 0, 128));

        let mut multi = g.clone();
        multi.stops = vec![
            CanvasGradientStop {
                offset: 1.0,
                color: Color::rgb(0, 0, 255),
            },
            CanvasGradientStop {
                offset: 0.0,
                color: Color::rgb(255, 0, 0),
            },
            CanvasGradientStop {
                offset: 0.5,
                color: Color::rgb(0, 255, 0),
            },
        ];
        assert_eq!(canvas_gradient_color(&multi, 25.0, 0.0), Color::rgb(128, 128, 0));

        let mut empty = g.clone();
        empty.stops.clear();
        assert_eq!(canvas_gradient_color(&empty, 50.0, 0.0), Color::TRANSPARENT);
        let mut one = g.clone();
        one.stops = vec![CanvasGradientStop {
            offset: 0.25,
            color: Color::rgb(12, 34, 56),
        }];
        assert_eq!(canvas_gradient_color(&one, -99.0, 99.0), Color::rgb(12, 34, 56));
        let mut degenerate = g.clone();
        degenerate.x1 = 0.0;
        assert_eq!(canvas_gradient_color(&degenerate, 50.0, 0.0), Color::rgb(0, 0, 255));
    }

    #[test]
    fn canvas_gradient_color_radial_uses_concentric_distance() {
        let mut g = CanvasGradient {
            radial: true,
            x0: 9.0,
            y0: 9.0,
            r0: 2.0,
            x1: 0.0,
            y1: 0.0,
            r1: 10.0,
            stops: vec![
                CanvasGradientStop {
                    offset: 0.0,
                    color: Color::rgb(255, 0, 0),
                },
                CanvasGradientStop {
                    offset: 1.0,
                    color: Color::rgb(0, 0, 255),
                },
            ],
        };
        assert_eq!(canvas_gradient_color(&g, 0.0, 0.0), Color::rgb(255, 0, 0));
        assert_eq!(canvas_gradient_color(&g, 2.0, 0.0), Color::rgb(255, 0, 0));
        assert_eq!(canvas_gradient_color(&g, 6.0, 0.0), Color::rgb(128, 0, 128));
        assert_eq!(canvas_gradient_color(&g, 10.0, 0.0), Color::rgb(0, 0, 255));
        assert_eq!(canvas_gradient_color(&g, 99.0, 0.0), Color::rgb(0, 0, 255));
        assert_eq!(canvas_gradient_color(&g, 1.0, 0.0), Color::rgb(255, 0, 0));
        // Inner radius beyond outer collapses to the first stop.
        g.r0 = 20.0;
        g.r1 = 10.0;
        assert_eq!(canvas_gradient_color(&g, 15.0, 0.0), Color::rgb(255, 0, 0));
        assert_eq!(canvas_gradient_color(&g, f32::NAN, 0.0), Color::rgb(255, 0, 0));
    }

    #[test]
    fn gradient_mesh_builders_emit_valid_geometry() {
        let rect = egui::Rect::from_min_size(pos2(10.0, 20.0), vec2(100.0, 50.0));
        let rect_mesh = gradient_rect_mesh(rect, |p| {
            if p.x <= 10.0 {
                Color32::from_rgb(255, 0, 0)
            } else {
                Color32::from_rgb(0, 0, 255)
            }
        });
        assert!(!rect_mesh.is_empty());
        assert!(rect_mesh.is_valid());
        assert_eq!(rect_mesh.vertices.len(), 4);
        assert_eq!(rect_mesh.indices.len(), 6);
        assert_eq!(rect_mesh.vertices[0].color, Color32::from_rgb(255, 0, 0));
        assert_eq!(rect_mesh.vertices[2].color, Color32::from_rgb(0, 0, 255));

        let circle_mesh = gradient_circle_mesh(
            pos2(30.0, 40.0),
            12.0,
            8.0,
            |p| Color32::from_rgba_unmultiplied(255, 0, 0, (p.x.round() as u8).max(1)),
        );
        assert!(!circle_mesh.is_empty());
        assert!(circle_mesh.is_valid());
        assert_eq!(circle_mesh.vertices.len(), 33);
        assert_eq!(circle_mesh.indices.len(), 32 * 3);
        assert!(circle_mesh
            .vertices
            .iter()
            .all(|v| v.pos.x.is_finite() && v.pos.y.is_finite()));

        assert!(gradient_rect_mesh(
            egui::Rect::from_min_size(pos2(f32::NAN, 0.0), vec2(1.0, 1.0)),
            |_| Color32::WHITE
        )
        .is_empty());
        assert!(gradient_circle_mesh(pos2(0.0, 0.0), 0.0, 1.0, |_| Color32::WHITE).is_empty());
        assert!(gradient_circle_mesh(pos2(0.0, 0.0), 5.0, 5.0, |_| Color32::TRANSPARENT).is_empty());

        let concave = [
            pos2(0.0, 0.0),
            pos2(100.0, 0.0),
            pos2(100.0, 100.0),
            pos2(50.0, 50.0),
            pos2(0.0, 100.0),
        ];
        let grad_mesh = polygon_mesh_with(&concave, |p| {
            if p.x < 50.0 {
                Color32::from_rgb(255, 0, 0)
            } else {
                Color32::from_rgb(0, 0, 255)
            }
        });
        assert!(!grad_mesh.is_empty());
        assert!(grad_mesh.is_valid());
    }

    #[test]
    fn polygon_mesh_handles_concave_and_rejects_non_finite() {
        let concave = [
            pos2(0.0, 0.0),
            pos2(100.0, 0.0),
            pos2(100.0, 100.0),
            pos2(50.0, 50.0),
            pos2(0.0, 100.0),
            pos2(0.0, 0.0),
        ];
        let mesh = polygon_mesh(&concave, Color32::from_rgb(0, 255, 0));
        assert!(!mesh.is_empty());
        assert!(mesh.is_valid());
        assert!(mesh.vertices.iter().all(|v| v.pos.x.is_finite() && v.pos.y.is_finite()));
        let mut area = 0.0_f32;
        for tri in mesh.indices.chunks_exact(3) {
            let a = mesh.vertices[tri[0] as usize].pos;
            let b = mesh.vertices[tri[1] as usize].pos;
            let c = mesh.vertices[tri[2] as usize].pos;
            area += ((b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)).abs() * 0.5;
        }
        assert!((area - 7500.0).abs() < 1e-2, "concave area {area}");

        let bad = [
            pos2(0.0, 0.0),
            pos2(f32::NAN, 0.0),
            pos2(10.0, 10.0),
        ];
        assert!(polygon_mesh(&bad, Color32::WHITE).is_empty());
        let degenerate = [pos2(0.0, 0.0), pos2(5.0, 0.0), pos2(10.0, 0.0)];
        assert!(polygon_mesh(&degenerate, Color32::WHITE).is_empty());
        assert!(polygon_mesh(&concave, Color32::TRANSPARENT).is_empty());
    }

    #[test]
    fn box_shadow_geometry_expands_and_skips_degenerate() {
        // Positive spread expands outward from the element box and grows radius.
        let (rect, corner, blur) =
            box_shadow_geometry(10.0, 20.0, 100.0, 40.0, 8.0, 4.0, 6.0, 20.0, 2.0, 1.0)
                .expect("shadow geometry");
        assert_eq!(rect.min, pos2(12.0, 24.0));
        assert_eq!(rect.size(), vec2(104.0, 44.0));
        assert_eq!(corner, 10);
        assert_eq!(blur, 20);

        // Zero border radius stays square even with positive spread.
        let (rect, corner, _) =
            box_shadow_geometry(10.0, 20.0, 100.0, 40.0, 0.0, 0.0, 0.0, 0.0, 5.0, 1.0)
                .expect("square shadow");
        assert_eq!(rect.min, pos2(5.0, 15.0));
        assert_eq!(rect.size(), vec2(110.0, 50.0));
        assert_eq!(corner, 0);

        // Negative spread shrinks; radius clamps to half the smaller dimension.
        let (rect, corner, _) =
            box_shadow_geometry(0.0, 0.0, 100.0, 40.0, 999.0, 0.0, 0.0, 0.0, -5.0, 1.0)
                .expect("shrunk pill");
        assert_eq!(rect.min, pos2(5.0, 5.0));
        assert_eq!(rect.size(), vec2(90.0, 30.0));
        assert_eq!(corner, 15);

        // Negative spread larger than half the box disappears.
        assert!(box_shadow_geometry(
            0.0, 0.0, 100.0, 40.0, 8.0, 0.0, 0.0, 20.0, -25.0, 1.0
        )
        .is_none());
        assert!(box_shadow_geometry(
            f32::NAN, 0.0, 100.0, 40.0, 8.0, 0.0, 0.0, 20.0, 0.0, 1.0
        )
        .is_none());
    }

    #[test]
    fn glyph_pen_positions_apply_letter_spacing_and_guard_non_finite() {
        let pens = glyph_pen_positions(10.0, &[5.0, 7.0, 3.0], 2.0);
        assert_eq!(pens, vec![10.0, 17.0, 26.0]);
        let negative = glyph_pen_positions(10.0, &[5.0, 7.0, 3.0], -2.0);
        assert_eq!(negative, vec![10.0, 13.0, 18.0]);
        // Non-finite spacing falls back to zero and bad widths contribute 0.
        let bad_ls = glyph_pen_positions(0.0, &[5.0, f32::NAN, 4.0], f32::NAN);
        assert_eq!(bad_ls, vec![0.0, 5.0, 5.0]);
        let bad_start = glyph_pen_positions(f32::NAN, &[3.0], 1.0);
        assert_eq!(bad_start, vec![0.0]);
        assert!(glyph_pen_positions(0.0, &[], 4.0).is_empty());
    }

    #[test]
    fn shadow_alpha_and_inset_glow_layers_are_bounded() {
        assert_eq!(scaled_shadow_alpha(255, 0.35), 89);
        assert_eq!(scaled_shadow_alpha(255, 0.18), 46);
        assert_eq!(scaled_shadow_alpha(255, 0.08), 20);
        assert_eq!(scaled_shadow_alpha(1, 0.08), 1);
        assert_eq!(scaled_shadow_alpha(0, 0.35), 0);
        assert_eq!(scaled_shadow_alpha(200, f32::NAN), 0);
        assert_eq!(scaled_shadow_alpha(200, 0.0), 0);

        assert!(inset_shadow_layers(20.0, 0).is_empty());
        assert_eq!(inset_shadow_layers(0.0, 200), vec![(1.0, 200)]);
        assert_eq!(inset_shadow_layers(f32::NAN, 200), vec![(1.0, 200)]);
        let layers = inset_shadow_layers(20.0, 255);
        assert_eq!(layers.len(), 3);
        assert!((layers[0].0 - 11.0).abs() < 1e-5);
        assert_eq!(layers[0].1, 89);
        assert!((layers[1].0 - 7.0).abs() < 1e-5);
        assert_eq!(layers[1].1, 56);
        assert!((layers[2].0 - 3.0).abs() < 1e-5);
        assert_eq!(layers[2].1, 31);
        // Third (innermost) stroke never drops below 1px.
        let thin = inset_shadow_layers(2.0, 255);
        assert!((thin[2].0 - 1.0).abs() < 1e-6);
    }

    #[test]
    fn wheel_zoom_action_maps_sign_and_ignores_small_values() {
        assert_eq!(wheel_zoom_action(50.0), Some(1));
        assert_eq!(wheel_zoom_action(1.0), Some(1));
        assert_eq!(wheel_zoom_action(-50.0), Some(-1));
        assert_eq!(wheel_zoom_action(-1.0), Some(-1));
        assert_eq!(wheel_zoom_action(0.0), None);
        assert_eq!(wheel_zoom_action(0.2), None);
        assert_eq!(wheel_zoom_action(-0.9), None);
        assert_eq!(wheel_zoom_action(f32::NAN), None);
        assert_eq!(wheel_zoom_action(f32::INFINITY), None);
    }

    #[test]
    fn cursor_icon_for_maps_all_css_cursor_kinds() {
        assert_eq!(cursor_icon_for(CursorKind::Pointer), CursorIcon::PointingHand);
        assert_eq!(cursor_icon_for(CursorKind::Text), CursorIcon::Text);
        assert_eq!(cursor_icon_for(CursorKind::Move), CursorIcon::AllScroll);
        assert_eq!(cursor_icon_for(CursorKind::Grab), CursorIcon::Grab);
        assert_eq!(cursor_icon_for(CursorKind::Grabbing), CursorIcon::Grabbing);
        assert_eq!(cursor_icon_for(CursorKind::NotAllowed), CursorIcon::NotAllowed);
        assert_eq!(cursor_icon_for(CursorKind::Wait), CursorIcon::Wait);
        assert_eq!(cursor_icon_for(CursorKind::Help), CursorIcon::Help);
        assert_eq!(cursor_icon_for(CursorKind::Auto), CursorIcon::Default);
        assert_eq!(cursor_icon_for(CursorKind::Default), CursorIcon::Default);
    }

    fn test_text_item(x: f32, y: f32, text: &str, width: f32, size: f32) -> Item {
        Item::Text {
            x,
            y,
            text: text.to_string(),
            width,
            size,
            color: foren_core::css::Color::rgb(0, 0, 0),
            bold: false,
            mono: false,
            underline: false,
            link: None,
            gradient: None,
            family: None,
            shadows: Vec::new(),
            letter_spacing: 0.0,
            rotation_deg: 0.0,
            pivot_x: 0.0,
            editor_node_id: None,
            pivot_y: 0.0,
        }
    }

    fn test_selection(
        anchor_item: usize,
        anchor_char: usize,
        focus_item: usize,
        focus_char: usize,
    ) -> TextSelection {
        TextSelection {
            anchor_item,
            anchor_char,
            focus_item,
            focus_char,
        }
    }

    fn test_form_control(
        node_id: u32,
        kind: FormKind,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        fixed: bool,
    ) -> FormControl {
        FormControl {
            node_id,
            kind,
            x,
            y,
            w,
            h,
            fixed,
            content_offset: (0.0, 0.0),
            content_size: (w, h),
            value: String::new(),
            placeholder: String::new(),
            checked: false,
            disabled: false,
            read_only: false,
            max_length: None,
            multiple: false,
            options: Vec::new(),
            selected: 0,
            font_size: 16.0,
            text_color: foren_core::css::Color::BLACK,
            font_bold: false,
            font_mono: false,
            font_family: None,
        }
    }

    #[test]
    fn form_control_screen_rect_maps_document_and_fixed_controls() {
        let page_origin = pos2(10.0, 20.0);
        let viewport = egui::Rect::from_min_size(pos2(5.0, 7.0), vec2(300.0, 200.0));
        let normal = test_form_control(1, FormKind::Select, 20.0, 30.0, 100.0, 24.0, false);
        let rect = form_control_screen_rect(&normal, 2.0, page_origin, viewport).unwrap();
        assert_eq!(rect.min, pos2(50.0, 80.0));
        assert_eq!(rect.size(), vec2(200.0, 48.0));

        let fixed = test_form_control(2, FormKind::Select, 20.0, 30.0, 100.0, 24.0, true);
        let rect = form_control_screen_rect(&fixed, 2.0, page_origin, viewport).unwrap();
        assert_eq!(rect.min, pos2(45.0, 67.0));
        assert_eq!(rect.size(), vec2(200.0, 48.0));

        let invalid = test_form_control(3, FormKind::Select, 0.0, 0.0, 0.0, 24.0, false);
        assert!(form_control_screen_rect(&invalid, 1.0, page_origin, viewport).is_none());
    }

    #[test]
    fn select_popup_rect_places_and_clamps_against_viewport() {
        let viewport = egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(400.0, 300.0));
        let anchor = egui::Rect::from_min_size(pos2(50.0, 40.0), vec2(120.0, 24.0));
        let rect = select_popup_rect(anchor, 4, 22.0, viewport);
        assert_eq!(rect.min, pos2(50.0, 66.0));
        assert_eq!(rect.width(), 120.0);
        assert_eq!(rect.height(), 96.0);

        let low = egui::Rect::from_min_size(pos2(350.0, 250.0), vec2(120.0, 24.0));
        let rect = select_popup_rect(low, 4, 22.0, viewport);
        assert_eq!(rect.min.x, 280.0);
        assert_eq!(rect.min.y, 152.0);
        assert_eq!(rect.width(), 120.0);

        let left = egui::Rect::from_min_size(pos2(-50.0, 10.0), vec2(100.0, 20.0));
        let rect = select_popup_rect(left, 1, 22.0, viewport);
        assert_eq!(rect.min, pos2(0.0, 32.0));
        assert_eq!(rect.height(), 30.0);

        let tall = select_popup_rect(anchor, 100, 22.0, viewport);
        assert_eq!(tall.height(), 300.0);
        assert_eq!(tall.min.y, 0.0);
    }

    #[test]
    fn form_input_flags_maps_text_like_controls() {
        let single = Some(FormInputFlags {
            password: false,
            multiline: false,
        });
        for kind in [
            FormKind::Text,
            FormKind::Search,
            FormKind::Email,
            FormKind::Url,
            FormKind::Tel,
            FormKind::Number,
        ] {
            assert_eq!(form_input_flags(&kind), single);
        }
        assert_eq!(
            form_input_flags(&FormKind::Password),
            Some(FormInputFlags {
                password: true,
                multiline: false,
            })
        );
        assert_eq!(
            form_input_flags(&FormKind::TextArea),
            Some(FormInputFlags {
                password: false,
                multiline: true,
            })
        );
        for kind in [
            FormKind::Select,
            FormKind::Checkbox,
            FormKind::Radio,
            FormKind::Button,
            FormKind::Submit,
            FormKind::Reset,
        ] {
            assert_eq!(form_input_flags(&kind), None);
        }
    }

    #[test]
    fn word_bounds_finds_contiguous_word_chars_and_clamps_end() {
        assert_eq!(word_bounds("hello", 2), (0, 4));
        assert_eq!(word_bounds("hello", 0), (0, 4));
        assert_eq!(word_bounds("hello", 4), (0, 4));
        assert_eq!(word_bounds("hello", 5), (5, 5));
        assert_eq!(word_bounds("hello", 99), (5, 5));
        assert_eq!(word_bounds("", 0), (0, 0));
        assert_eq!(word_bounds("hi, there!", 2), (2, 2));
        assert_eq!(word_bounds("hi, there!", 3), (3, 3));
        assert_eq!(word_bounds("hi, there!", 4), (4, 8));
        assert_eq!(word_bounds("Привет мир", 0), (0, 5));
        assert_eq!(word_bounds("Привет мир", 7), (7, 9));
        assert_eq!(word_bounds("Привет мир", 10), (10, 10));
        assert_eq!(word_bounds("foo_bar-baz", 4), (0, 6));
        assert_eq!(word_bounds("foo_bar-baz", 7), (7, 7));
        assert_eq!(word_bounds("foo_bar-baz", 8), (8, 10));
    }

    #[test]
    fn line_bounds_for_item_selects_the_whole_item() {
        assert_eq!(line_bounds_for_item("hello", 2), (0, 5));
        assert_eq!(line_bounds_for_item("Привет", 0), (0, 6));
        assert_eq!(line_bounds_for_item("", 0), (0, 0));
        assert_eq!(line_bounds_for_item("abc", 999), (0, 3));
    }

    #[test]
    fn select_all_range_finds_first_and_last_text_items() {
        let items = vec![
            Item::Rule {
                x: 0.0,
                y: 0.0,
                w: 10.0,
                color: foren_core::css::Color::rgb(0, 0, 0),
                thickness: 1.0,
            },
            test_text_item(0.0, 10.0, "Hi", 20.0, 16.0),
            test_text_item(0.0, 30.0, "there", 40.0, 16.0),
            Item::PopClip,
        ];
        assert_eq!(select_all_range(&items), Some((1, 2, 5)));
        assert_eq!(select_all_range(&[Item::PopClip]), None);
    }

    #[test]
    fn word_selection_extracts_word_text_including_reversed_and_unicode() {
        let items = vec![test_text_item(0.0, 0.0, "hello world", 100.0, 16.0)];
        let (start, end) = word_bounds("hello world", 2);
        assert_eq!((start, end), (0, 4));
        assert_eq!(
            selected_text(&items, &test_selection(0, start, 0, end)),
            "hello"
        );
        let (start, end) = word_bounds("hello world", 6);
        assert_eq!((start, end), (6, 10));
        assert_eq!(
            selected_text(&items, &test_selection(0, end, 0, start)),
            "world"
        );
        let unicode = vec![test_text_item(0.0, 0.0, "Привет мир", 110.0, 16.0)];
        let (start, end) = word_bounds("Привет мир", 7);
        assert_eq!((start, end), (7, 9));
        assert_eq!(
            selected_text(&unicode, &test_selection(0, start, 0, end)),
            "мир"
        );
        let (start, end_excl) = line_bounds_for_item("line", 1);
        let line_items = vec![test_text_item(0.0, 0.0, "line", 40.0, 16.0)];
        assert_eq!(
            selected_text(
                &line_items,
                &test_selection(0, start, 0, end_excl.saturating_sub(1))
            ),
            "line"
        );
    }

    #[test]
    fn text_position_at_transformed_maps_rotated_pointer_back_to_layout_box() {
        let item = Item::Text {
            x: 20.0,
            y: 30.0,
            text: "abcd".to_string(),
            width: 40.0,
            size: 16.0,
            color: Color::BLACK,
            bold: false,
            mono: false,
            underline: false,
            link: None,
            gradient: None,
            family: None,
            shadows: Vec::new(),
            letter_spacing: 0.0,
            rotation_deg: 0.0,
            pivot_x: 0.0,
            editor_node_id: None,
            pivot_y: 0.0,
        };
        // Rotate 90 degrees around the text box center (40, 38).
        let t = ItemTransform::translate(40.0, 38.0)
            .multiply(&ItemTransform::rotate_deg(90.0))
            .multiply(&ItemTransform::translate(-40.0, -38.0));
        let (px, py) = t.apply_point(50.0, 35.0);
        let hit = text_position_at_transformed(
            std::slice::from_ref(&item),
            &[t],
            px,
            py,
            0.0,
        );
        assert_eq!(hit, Some((0, 3)), "rotated click maps to char 3");
        // Outside the transformed box misses instead of using the axis box.
        let (ox, oy) = t.apply_point(10.0, 30.0);
        assert_eq!(
            text_position_at_transformed(
                std::slice::from_ref(&item),
                &[t],
                ox,
                oy,
                0.0,
            ),
            None
        );
        // Singular transform (scale 0) is skipped safely.
        assert_eq!(
            text_position_at_transformed(
                std::slice::from_ref(&item),
                &[ItemTransform::scale(0.0, 0.0)],
                30.0,
                35.0,
                0.0,
            ),
            None
        );
    }

    #[test]
    fn text_position_at_hits_inline_and_fixed_items_with_scroll() {
        let items = vec![
            test_text_item(10.0, 20.0, "hello", 50.0, 16.0),
            test_text_item(80.0, 20.0, "x", 1.0, 16.0),
            Item::PushFixed,
            test_text_item(0.0, 0.0, "fixed", 50.0, 16.0),
            Item::PopFixed,
        ];
        assert_eq!(text_position_at(&items, 31.0, 25.0, 0.0), Some((0, 2)));
        assert_eq!(text_position_at(&items, 10.0, 25.0, 0.0), Some((0, 0)));
        assert_eq!(text_position_at(&items, 60.0, 25.0, 0.0), Some((0, 5)));
        assert_eq!(text_position_at(&items, 61.0, 25.0, 0.0), Some((0, 5)));
        assert_eq!(text_position_at(&items, 8.5, 25.0, 0.0), None);
        assert_eq!(text_position_at(&items, 80.5, 25.0, 0.0), None);
        assert_eq!(text_position_at(&items, 31.0, 25.0, 100.0), None);
        assert_eq!(
            text_position_at(&items, 5.0, 5.0, 100.0),
            Some((3, 1))
        );
        assert_eq!(text_position_at(&items, f32::NAN, 25.0, 0.0), None);
    }

    #[test]
    fn selected_text_joins_same_line_and_newline_and_handles_reversed_drag() {
        let items = vec![
            test_text_item(0.0, 10.0, "Hello", 50.0, 16.0),
            test_text_item(55.0, 10.0, "World", 50.0, 16.0),
            test_text_item(110.0, 10.0, "Punct", 40.0, 16.0),
            Item::Rule {
                x: 0.0,
                y: 10.0,
                w: 150.0,
                color: foren_core::css::Color::rgb(0, 0, 0),
                thickness: 1.0,
            },
            test_text_item(0.0, 40.0, "Next", 40.0, 16.0),
            test_text_item(50.0, 40.0, "Tail", 40.0, 16.0),
        ];
        assert_eq!(
            selected_text(&items, &test_selection(0, 2, 2, 2)),
            "llo World Pun"
        );
        assert_eq!(selected_text(&items, &test_selection(2, 1, 2, 3)), "unc");
        let forward = selected_text(&items, &test_selection(0, 4, 4, 1));
        assert_eq!(forward, "o World Punct\nNe");
        let reversed = selected_text(&items, &test_selection(4, 1, 0, 4));
        assert_eq!(reversed, forward);
        assert_eq!(selected_text(&items, &test_selection(5, 3, 4, 1)), "ext Tail");
        assert!(selected_text(&items, &test_selection(99, 0, 99, 1)).is_empty());
        assert!(selected_text(&items, &test_selection(0, 10, 0, 12)).is_empty());
    }

    #[test]
    fn selection_rects_spans_text_items_and_tracks_fixed_flag() {
        let items = vec![
            test_text_item(10.0, 20.0, "abcd", 40.0, 16.0),
            Item::PushFixed,
            test_text_item(0.0, 0.0, "efgh", 40.0, 16.0),
            Item::PopFixed,
        ];
        let rects = selection_rects(&items, &test_selection(0, 1, 2, 1));
        assert_eq!(rects.len(), 2);
        let (idx, x, y, w, h, fixed) = rects[0];
        assert_eq!((idx, fixed), (0, false));
        assert!((x - 20.0).abs() < 1e-5);
        assert!((y - 20.0).abs() < 1e-5);
        assert!((w - 30.0).abs() < 1e-5);
        assert!((h - 20.0).abs() < 1e-5);
        let (idx, x, y, w, h, fixed) = rects[1];
        assert_eq!((idx, fixed), (2, true));
        assert!((x - 0.0).abs() < 1e-5);
        assert!((y - 0.0).abs() < 1e-5);
        assert!((w - 20.0).abs() < 1e-5);
        assert!((h - 20.0).abs() < 1e-5);
        assert_eq!(
            selection_rects(&items, &test_selection(2, 1, 0, 1)),
            rects
        );
        assert!(selection_rects(&items, &test_selection(0, 0, 9, 0)).is_empty());
    }

    #[test]
    fn find_highlights_each_piece_of_a_phrase_without_crossing_unrelated_content() {
        let mut results = crate::web::find::PageMatches::default();
        let mut field = test_text_item(0.0, 60.0, "red", 24.0, 16.0);
        if let Item::Text { editor_node_id, .. } = &mut field {
            *editor_node_id = Some(8);
        }
        let items = [
            test_text_item(0.0, 0.0, "red", 24.0, 16.0),
            test_text_item(29.0, 0.0, "fox", 24.0, 16.0),
            test_text_item(0.0, 20.0, "red", 24.0, 16.0),
            test_text_item(350.0, 20.0, "fox", 24.0, 16.0),
            test_text_item(0.0, 40.0, "red", 24.0, 16.0),
            Item::PushFixed,
            test_text_item(29.0, 40.0, "fox", 24.0, 16.0),
            Item::PopFixed,
            field,
            test_text_item(29.0, 60.0, "fox", 24.0, 16.0),
            test_text_item(0.0, 120.0, "Red", 24.0, 16.0),
            test_text_item(0.0, 140.0, "FOX", 24.0, 16.0),
        ];
        results.update(&items, "red fox");
        assert_eq!(results.first, [0, 1]);
        let pieces: Vec<_> = results.highlights.iter().map(|m| (m.group, m.item_index)).collect();
        assert_eq!(pieces, [(0, 0), (1, 10), (1, 11)]);
        assert_eq!(results.highlights[0].w, 53.0);
        results.update(&items, "fox");
        assert_eq!(results.first.len(), 5);
        assert!(results.highlights[2].fixed);
    }

    #[test]
    fn find_matches_remain_bounded_on_large_repeated_text() {
        let items = [test_text_item(0.0, 0.0, &"a".repeat(22000), 500.0, 16.0)];
        let mut results = crate::web::find::PageMatches::default();
        results.update(&items, "a");
        assert_eq!(results.first.len(), 10_000);
        results.update(&items, "aaaaaaaaaaaaaaaaaaaaaaaaaaaab");
        assert!(results.highlights.is_empty());
    }

    #[test]
    fn find_substring_ranges_is_case_insensitive_non_overlapping_and_unicode_safe() {
        assert!(find_substring_ranges("hello", "").is_empty());
        assert!(find_substring_ranges("", "hello").is_empty());
        assert!(find_substring_ranges("hello", "xyz").is_empty());

        assert_eq!(find_substring_ranges("aaaa", "aa"), vec![(0, 2), (2, 2)]);
        assert_eq!(find_substring_ranges("aabaabaababa", "aababa"), vec![(6, 6)]);
        assert_eq!(find_substring_ranges("a  b", "a b"), vec![(0, 4)]);
        assert_eq!(
            find_substring_ranges("Hello HELLO hellO", "hello"),
            vec![(0, 5), (6, 5), (12, 5)]
        );
        assert_eq!(
            find_substring_ranges("Привет мир ПРИВЕТ", "привет"),
            vec![(0, 6), (11, 6)]
        );
        // Lowercase expansion: İ lowercases to two chars; ranges still map to
        // original character indices without overlapping.
        assert_eq!(find_substring_ranges("İİ", "i"), vec![(0, 1), (1, 1)]);
    }

    #[test]
    fn match_rect_in_text_maps_char_fraction_and_clamps_minimums() {
        let (x, y, w, h) =
            match_rect_in_text(10.0, 20.0, 100.0, 16.0, 10, 3, 2).unwrap();
        assert!((x - 40.0).abs() < 1e-5);
        assert!((y - 20.0).abs() < 1e-5);
        assert!((w - 20.0).abs() < 1e-5);
        assert!((h - 20.0).abs() < 1e-5);

        let (_, _, w, h) = match_rect_in_text(0.0, 0.0, 10.0, 4.0, 100, 0, 1).unwrap();
        assert!((w - 4.0).abs() < 1e-5);
        assert!((h - 10.0).abs() < 1e-5);

        assert!(match_rect_in_text(0.0, 0.0, 100.0, 16.0, 0, 0, 1).is_none());
        assert!(match_rect_in_text(0.0, 0.0, 100.0, 16.0, 10, 0, 0).is_none());
        assert!(match_rect_in_text(0.0, 0.0, 100.0, 16.0, 10, 10, 1).is_none());
        assert!(match_rect_in_text(f32::NAN, 0.0, 100.0, 16.0, 10, 0, 1).is_none());
    }

    #[test]
    fn collect_node_ids_parses_only_well_formed_ids() {
        let html = concat!(
            "<body data-foren-node-id=\"1\">",
            "<div data-foren-node-id=\"22\"></div>",
            "<span data-foren-node-id=\"bad\"></span>",
            "<i data-foren-node-id=\"\"></i>",
            "<b data-foren-node-id=\"-3\"></b>",
            "<u data-foren-node-id=\"4294967296\"></u>",
            "<em data-foren-node-id=\"7\"></em>",
            "<p data-foren-node-id=\"12x\"></p>",
        );
        let ids = collect_node_ids(html);
        assert_eq!(ids, HashSet::from([1, 22, 7]));
        assert!(collect_node_ids("").is_empty());
        assert!(collect_node_ids("<div data-foren-node-id=\"5").is_empty());
    }

    #[test]
    fn update_node_births_assigns_preserves_and_prunes() {
        let mut births = HashMap::new();
        update_node_births(
            "<body data-foren-node-id=\"1\"><div data-foren-node-id=\"2\"></div></body>",
            0.0,
            &mut births,
        );
        assert_eq!(births.get(&1), Some(&0.0));
        assert_eq!(births.get(&2), Some(&0.0));

        // Later DOM update appends node 3; existing births stay untouched.
        update_node_births(
            concat!(
                "<body data-foren-node-id=\"1\">",
                "<div data-foren-node-id=\"2\"></div>",
                "<span data-foren-node-id=\"3\"></span></body>"
            ),
            5000.0,
            &mut births,
        );
        assert_eq!(births.get(&1), Some(&0.0));
        assert_eq!(births.get(&2), Some(&0.0));
        assert_eq!(births.get(&3), Some(&5000.0));
        assert_eq!(births.len(), 3);

        // Removing node 2 prunes its birth but keeps node 3's original birth.
        update_node_births(
            concat!(
                "<body data-foren-node-id=\"1\">",
                "<span data-foren-node-id=\"3\"></span></body>"
            ),
            5720.0,
            &mut births,
        );
        assert_eq!(births.len(), 2);
        assert_eq!(births.get(&1), Some(&0.0));
        assert_eq!(births.get(&3), Some(&5000.0));
        assert!(!births.contains_key(&2));
    }

    #[test]
    fn pointer_to_page_css_accounts_for_viewport_origin_zoom_and_scroll() {
        let clip = egui::Rect::from_min_size(pos2(40.0, 120.0), vec2(800.0, 600.0));
        // Zoom 1: coordinates are relative to viewport clip top-left.
        let (x, y, scroll) = pointer_to_page_css(pos2(140.0, 270.0), clip, 50.0, 1.0);
        assert!((x - 100.0).abs() < 1e-5);
        assert!((y - 150.0).abs() < 1e-5);
        assert!((scroll - 50.0).abs() < 1e-5);

        // Zoom 2: screen offsets shrink to CSS px; scroll points convert to CSS px.
        let clip = egui::Rect::from_min_size(pos2(10.0, 20.0), vec2(800.0, 600.0));
        let (x, y, scroll) = pointer_to_page_css(pos2(210.0, 220.0), clip, 100.0, 2.0);
        assert!((x - 100.0).abs() < 1e-5);
        assert!((y - 100.0).abs() < 1e-5);
        assert!((scroll - 50.0).abs() < 1e-5);
    }

    #[test]
    fn canvas_glow_layers_expand_radii_and_fade() {
        let layers = canvas_glow_layers(10.0, 8.0, 20.0, 200);
        assert_eq!(layers.len(), 3);
        assert!((layers[0].0 - 34.0).abs() < 1e-5 && (layers[0].1 - 32.0).abs() < 1e-5);
        assert_eq!(layers[0].2, 16);
        assert!((layers[1].0 - 25.0).abs() < 1e-5 && (layers[1].1 - 23.0).abs() < 1e-5);
        assert_eq!(layers[1].2, 36);
        assert!((layers[2].0 - 17.0).abs() < 1e-5 && (layers[2].1 - 15.0).abs() < 1e-5);
        assert_eq!(layers[2].2, 70);
        assert!(canvas_glow_layers(10.0, 8.0, 0.0, 200).is_empty());
        assert!(canvas_glow_layers(10.0, 8.0, f32::NAN, 200).is_empty());
        assert!(canvas_glow_layers(10.0, 8.0, 20.0, 0).is_empty());
        assert!(canvas_glow_layers(f32::NAN, 8.0, 20.0, 200).is_empty());
    }

    #[test]
    fn rotate_point_clockwise_matches_egui_screen_convention() {
        let origin = pos2(0.0, 0.0);
        let right = pos2(10.0, 0.0);
        // 90 degrees clockwise in y-down coordinates: right -> down.
        let down = rotate_point_clockwise(right, origin, std::f32::consts::FRAC_PI_2);
        assert!((down.x - 0.0).abs() < 1e-4 && (down.y - 10.0).abs() < 1e-4);
        let left = rotate_point_clockwise(down, origin, std::f32::consts::FRAC_PI_2);
        assert!((left.x + 10.0).abs() < 1e-4 && left.y.abs() < 1e-4);
        // Pivot is respected.
        let pivot = pos2(5.0, 5.0);
        let around = rotate_point_clockwise(pos2(6.0, 5.0), pivot, std::f32::consts::FRAC_PI_2);
        assert!((around.x - 5.0).abs() < 1e-4 && (around.y - 6.0).abs() < 1e-4);
        // Non-finite angle is a no-op.
        assert_eq!(rotate_point_clockwise(right, origin, f32::NAN), right);
    }

    #[test]
    fn text_shadow_samples_are_normalized_smooth_and_bounded() {
        assert_eq!(text_shadow_samples(0.0), vec![(0.0, 0.0, 1.0)]);
        assert_eq!(text_shadow_samples(0.75), vec![(0.0, 0.0, 1.0)]);
        assert_eq!(text_shadow_samples(f32::NAN), vec![(0.0, 0.0, 1.0)]);

        let samples = text_shadow_samples(10.0);
        assert_eq!(samples.len(), 21, "center + 2 rings x 10 directions");
        assert!(samples
            .iter()
            .all(|(dx, dy, w)| dx.is_finite() && dy.is_finite() && w.is_finite() && *w > 0.0));
        let weight_sum: f32 = samples.iter().map(|(_, _, w)| *w).sum();
        assert!((weight_sum - 1.0).abs() < 1e-4, "weight sum {weight_sum}");
        // Center sample first.
        assert_eq!(samples[0], (0.0, 0.0, 0.16));
        let radius = |(dx, dy, _): (f32, f32, f32)| (dx * dx + dy * dy).sqrt();
        for sample in &samples[1..11] {
            assert!((radius(*sample) - 3.2).abs() < 1e-4);
        }
        for sample in &samples[11..21] {
            assert!((radius(*sample) - 7.2).abs() < 1e-4);
        }
        assert!(radius(samples[1]) < radius(samples[11]));
        // Alphas stay in 1..=255 bounds for translucent glow samples.
        for (_, _, w) in &samples {
            let a = scaled_shadow_alpha(250, *w);
            assert!((1..=250).contains(&a));
            let a_one = scaled_shadow_alpha(1, *w);
            assert_eq!(a_one, 1);
        }
        assert_eq!(scaled_shadow_alpha(0, 0.16), 0);
    }

    #[test]
    fn gl_pixel_payload_validates_dimensions_and_length() {
        let mut rgba = vec![1u8; 4 * 3 * 4];
        rgba.extend_from_slice(&[9, 9, 9, 9]); // trailing bytes are ignored
        let pixels = Some((4, 3, rgba));
        let (w, h, slice) = gl_pixel_payload(&pixels).expect("valid payload");
        assert_eq!((w, h), (4, 3));
        assert_eq!(slice.len(), 4 * 3 * 4);

        let exact = Some((2, 2, vec![0u8; 2 * 2 * 4]));
        assert!(gl_pixel_payload(&exact).is_some());
        let short = Some((2, 2, vec![0u8; 2 * 2 * 4 - 1]));
        assert!(gl_pixel_payload(&short).is_none());
        assert!(gl_pixel_payload(&None).is_none());
        assert!(gl_pixel_payload(&Some((0, 2, vec![0u8; 16]))).is_none());
        assert!(gl_pixel_payload(&Some((2, 0, vec![0u8; 16]))).is_none());
        // Byte-count overflow cannot produce a valid payload.
        assert!(gl_pixel_payload(&Some((u32::MAX, u32::MAX, Vec::new()))).is_none());
    }

    #[test]
    fn gl_frame_needs_upload_checks_seq_and_resolution() {
        assert!(gl_frame_needs_upload(None, 1, 4, 3));
        assert!(!gl_frame_needs_upload(Some((1, [4, 3])), 1, 4, 3));
        assert!(gl_frame_needs_upload(Some((1, [4, 3])), 2, 4, 3));
        assert!(gl_frame_needs_upload(Some((1, [4, 3])), 1, 8, 3));
        assert!(gl_frame_needs_upload(Some((1, [4, 3])), 1, 4, 6));
    }

    #[test]
    fn gl_canvas_cache_reuses_and_updates_texture_by_seq() {
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(egui::Rect::from_min_size(
            pos2(0.0, 0.0),
            vec2(200.0, 200.0),
        ));
        let output = ctx.run_pass(raw, |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let r = egui::Rect::from_min_size(pos2(10.0, 10.0), vec2(32.0, 16.0));
            let frame = CanvasFrame {
                index: 0,
                width: 2.0,
                height: 2.0,
                ops: Vec::new(),
                pixels: Some((2, 2, vec![255u8; 2 * 2 * 4])),
                seq: 5,
            };
            paint_canvas_frame(&painter, ctx, 7, 0, 1, &frame, r, &mut ImageCache::default());
            let cache_id = egui::Id::unique(GL_CANVAS_CACHE_ID);
            let (seq, gen, id, res) = ctx.data_mut(|d| {
                let cache = d.get_temp_mut_or_default::<GlCanvasCache>(cache_id);
                let entry = cache.get(&(7, 0)).expect("cached texture");
                (entry.seq, entry.generation, entry.texture.id(), entry.texture.resolution())
            });
            assert_eq!(seq, 5);
            assert_eq!(gen, 1);
            assert_eq!(res, [2, 2]);

            // Same sequence/generation: reused without a new upload.
            paint_canvas_frame(&painter, ctx, 7, 0, 1, &frame, r, &mut ImageCache::default());
            let id_same = ctx.data_mut(|d| {
                let cache = d.get_temp_mut_or_default::<GlCanvasCache>(cache_id);
                cache.get(&(7, 0)).unwrap().texture.id()
            });
            assert_eq!(id, id_same);

            // New sequence and resolution: updated in place, seq recorded.
            let frame2 = CanvasFrame {
                index: 0,
                width: 4.0,
                height: 2.0,
                ops: Vec::new(),
                pixels: Some((4, 2, vec![128u8; 4 * 2 * 4])),
                seq: 6,
            };
            paint_canvas_frame(&painter, ctx, 7, 0, 1, &frame2, r, &mut ImageCache::default());
            let (seq2, id2, res2) = ctx.data_mut(|d| {
                let cache = d.get_temp_mut_or_default::<GlCanvasCache>(cache_id);
                let entry = cache.get(&(7, 0)).unwrap();
                (entry.seq, entry.texture.id(), entry.texture.resolution())
            });
            assert_eq!(seq2, 6);
            assert_eq!(res2, [4, 2]);
            assert_eq!(id, id2, "updates reuse the same texture id");
        });
        output.drop_without_applying_deltas();
    }
    #[test]
    fn gl_color_image_uploads_premultiplied_pixels() {
        // WebGL context is premultipliedAlpha: true; a 50% alpha red pixel
        // must not be multiplied by alpha a second time by egui.
        let image = gl_color_image(1, 1, &[255, 0, 0, 128]);
        assert_eq!(image.resolution(), [1, 1]);
        assert_eq!(image.pixels()[0], Color32::from_rgba_premultiplied(255, 0, 0, 128));
        assert_ne!(image.pixels()[0], Color32::from_rgba_unmultiplied(255, 0, 0, 128));
    }

    #[test]
    fn gl_frame_generation_forces_upload_and_payload_caps_size() {
        assert!(gl_frame_needs_upload_for(None, 1, 1, 4, 4));
        assert!(!gl_frame_needs_upload_for(Some((1, 1, [4, 4])), 1, 1, 4, 4));
        // New page generation with identical seq/size still uploads.
        assert!(gl_frame_needs_upload_for(Some((1, 1, [4, 4])), 1, 2, 4, 4));
        assert!(gl_frame_needs_upload_for(Some((1, 1, [4, 4])), 2, 1, 4, 4));
        assert!(gl_frame_needs_upload_for(Some((1, 1, [4, 4])), 1, 1, 8, 4));

        // Frames larger than 4096x4096 are rejected before any allocation.
        assert!(gl_pixel_payload(&Some((4097, 4097, Vec::new()))).is_none());
        assert!(gl_pixel_payload(&Some((5000, 4000, Vec::new()))).is_none());
        // 4096 edge itself is accepted (when the buffer matches).
        let ok = Some((4096u32, 1u32, vec![0u8; 4096 * 4]));
        let (w, h, slice) = gl_pixel_payload(&ok).expect("4096 edge allowed");
        assert_eq!((w, h, slice.len()), (4096, 1, 4096 * 4));
    }

    #[test]
    fn gl_canvas_cache_tracks_generation_and_multiple_indices() {
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(egui::Rect::from_min_size(
            pos2(0.0, 0.0),
            vec2(400.0, 300.0),
        ));
        let t0 = std::time::Instant::now();
        let t1 = t0 + std::time::Duration::from_millis(1);
        let cache_id = egui::Id::unique(GL_CANVAS_CACHE_ID);
        let output = ctx.run_pass(raw, |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let r = egui::Rect::from_min_size(pos2(10.0, 10.0), vec2(32.0, 16.0));
            let gen_a = canvas_page_generation(ctx, 7, "https://a.test/", t0);
            assert_eq!(gen_a, 1);
            // Same page identity keeps the same generation.
            assert_eq!(canvas_page_generation(ctx, 7, "https://a.test/", t0), 1);

            // Canvas index 2 (not index 0) gets its own cache entry.
            let mut f2 = CanvasFrame {
                index: 2,
                width: 2.0,
                height: 2.0,
                ops: Vec::new(),
                pixels: Some((2, 2, vec![255u8; 16])),
                seq: 9,
            };
            paint_canvas_frame(&painter, ctx, 7, 2, gen_a, &f2, r, &mut ImageCache::default());
            paint_canvas_frame(&painter, ctx, 8, 2, gen_a, &f2, r, &mut ImageCache::default());
            let (id_a, id_b) = ctx.data_mut(|d| {
                let cache = d.get_temp_mut_or_default::<GlCanvasCache>(cache_id);
                assert_eq!(cache.len(), 2, "entries keyed by (tab, index)");
                assert!(!cache.contains_key(&(7, 0)));
                (
                    cache.get(&(7, 2)).unwrap().texture.id(),
                    cache.get(&(8, 2)).unwrap().texture.id(),
                )
            });
            assert_ne!(id_a, id_b, "tabs do not share canvas textures");

            // Navigating tab 7 bumps the generation and clears only tab 7's
            // textures; tab 8 keeps its cached texture.
            let gen_a2 = canvas_page_generation(ctx, 7, "https://b.test/", t0);
            assert_eq!(gen_a2, 2);
            let (tab7_cleared, tab8_kept) = ctx.data_mut(|d| {
                let cache = d.get_temp_mut_or_default::<GlCanvasCache>(cache_id);
                (!cache.contains_key(&(7, 2)), cache.contains_key(&(8, 2)))
            });
            assert!(tab7_cleared);
            assert!(tab8_kept);

            // Stale seq 9 on the new page must upload fresh (generation 2),
            // even though seq and resolution match the old cached frame.
            f2.pixels = Some((2, 2, vec![64u8; 16]));
            paint_canvas_frame(&painter, ctx, 7, 2, gen_a2, &f2, r, &mut ImageCache::default());
            let (new_gen, new_seq) = ctx.data_mut(|d| {
                let cache = d.get_temp_mut_or_default::<GlCanvasCache>(cache_id);
                let entry = cache.get(&(7, 2)).expect("new generation entry");
                (entry.generation, entry.seq)
            });
            assert_eq!((new_gen, new_seq), (2, 9));

            // A fresh Loaded event for the same URL (new anim_start) also bumps
            // the generation, covering reloads of the same address.
            let gen_a3 = canvas_page_generation(ctx, 7, "https://b.test/", t1);
            assert_eq!(gen_a3, 3);

            // Oversized frames are downsampled to the host texture limit
            // instead of tripping egui's max_texture_side assertion.
            let max_side = ctx.input(|i| i.max_texture_side);
            let big = CanvasFrame {
                index: 0,
                width: 3000.0,
                height: 1.0,
                ops: Vec::new(),
                pixels: Some((3000, 1, vec![200u8; 3000 * 4])),
                seq: 1,
            };
            paint_canvas_frame(&painter, ctx, 9, 0, 1, &big, r, &mut ImageCache::default());
            let expected =
                crate::images::fit_dimensions(3000, 1, max_side.clamp(1, MAX_GL_TEXTURE_SIDE));
            let res = ctx.data_mut(|d| {
                let cache = d.get_temp_mut_or_default::<GlCanvasCache>(cache_id);
                cache.get(&(9, 0)).expect("big frame cached").texture.resolution()
            });
            assert_eq!(res, [expected.0, expected.1]);
            assert_eq!(res, [2048, 1]);
        });
        output.drop_without_applying_deltas();
    }

    #[test]
    fn canvas_generation_isolated_per_tab() {
        let ctx = egui::Context::default();
        let t0 = std::time::Instant::now();
        let t1 = t0 + std::time::Duration::from_millis(5);
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 100.0)));
        let output = ctx.run_pass(raw, |ctx| {
            let g7 = canvas_page_generation(ctx, 7, "https://a.test/", t0);
            let g8 = canvas_page_generation(ctx, 8, "https://a.test/", t0);
            assert_eq!((g7, g8), (1, 1));
            // Changing tab 7's page leaves tab 8's identity at generation 1.
            let g7_new = canvas_page_generation(ctx, 7, "https://a.test/", t1);
            assert_eq!(g7_new, 2);
            assert_eq!(canvas_page_generation(ctx, 8, "https://a.test/", t0), 1);
        });
        output.drop_without_applying_deltas();
    }

    #[test]
    fn item_screen_clips_intersects_nested_and_fixed_clips() {
        let items = vec![
            test_text_item(0.0, 0.0, "a", 10.0, 12.0),
            Item::PushClip { x: 10.0, y: 10.0, w: 100.0, h: 100.0 },
            Item::PushClip { x: 50.0, y: 50.0, w: 100.0, h: 100.0 },
            test_text_item(55.0, 55.0, "inside", 40.0, 12.0),
            Item::PopClip,
            test_text_item(15.0, 15.0, "outer", 40.0, 12.0),
            Item::PopClip,
            Item::PushFixed,
            Item::PushClip { x: 5.0, y: 5.0, w: 50.0, h: 50.0 },
            test_text_item(10.0, 10.0, "fixed", 40.0, 12.0),
            Item::PopClip,
            Item::PopFixed,
        ];
        let doc = pos2(0.0, 0.0);
        let fixed = pos2(100.0, 200.0);
        let viewport = egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(300.0, 300.0));
        let clips = item_screen_clips(&items, doc, fixed, 2.0, viewport);
        assert_eq!(clips.len(), items.len());
        assert_eq!(clips[0], viewport);
        // nested clip: [20,20]-[220,220] intersected with [100,100]-[300,300]
        assert_eq!(
            clips[3],
            egui::Rect::from_min_max(pos2(100.0, 100.0), pos2(220.0, 220.0))
        );
        // after inner pop, back to outer clip only
        assert_eq!(
            clips[5],
            egui::Rect::from_min_max(pos2(20.0, 20.0), pos2(220.0, 220.0))
        );
        // fixed clip is relative to the viewport origin
        assert_eq!(
            clips[9],
            egui::Rect::from_min_max(pos2(110.0, 210.0), pos2(210.0, 300.0))
        );
        // malformed clip hides the affected range
        let bad = vec![
            Item::PushClip { x: f32::NAN, y: 0.0, w: 10.0, h: 10.0 },
            test_text_item(0.0, 0.0, "x", 10.0, 12.0),
        ];
        let clips = item_screen_clips(&bad, doc, fixed, 1.0, viewport);
        assert!(clips[1].width() <= 0.0);
    }

    #[test]
    fn rect_culling_and_vector_bounds_are_conservative() {
        let clip = egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 100.0));
        assert!(rect_visible_in_clip(clip, egui::Rect::from_min_size(pos2(10.0, 10.0), vec2(10.0, 10.0)), 0.0));
        assert!(!rect_visible_in_clip(clip, egui::Rect::from_min_size(pos2(200.0, 0.0), vec2(10.0, 10.0)), 0.0));
        assert!(rect_visible_in_clip(clip, egui::Rect::from_min_size(pos2(105.0, 0.0), vec2(10.0, 10.0)), 10.0));
        assert!(!rect_visible_in_clip(clip, egui::Rect::from_min_size(pos2(f32::NAN, 0.0), vec2(1.0, 1.0)), 10.0));
        assert!(!rect_visible_in_clip(egui::Rect::NOTHING, egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(1.0, 1.0)), 10.0));

        let ops = vec![
            VectorOp::Line { x1: 0.0, y1: 0.0, x2: 10.0, y2: 0.0, width: 4.0, color: foren_core::css::Color::BLACK },
            VectorOp::Circle { cx: 20.0, cy: 10.0, r: 5.0, color: foren_core::css::Color::BLACK },
            VectorOp::Polygon { points: vec![(30.0, 0.0), (40.0, 20.0)], color: foren_core::css::Color::BLACK },
        ];
        let bounds = vector_ops_screen_bounds(&ops, pos2(100.0, 50.0), 2.0).expect("bounds");
        assert!((bounds.min.x - 96.0).abs() < 0.1);
        assert!((bounds.max.x - 180.0).abs() < 0.1);
        assert!((bounds.min.y - 46.0).abs() < 0.1);
        assert!((bounds.max.y - 90.0).abs() < 0.1);
        assert!(vector_ops_screen_bounds(&[], pos2(0.0, 0.0), 1.0).is_none());
        assert!(vector_ops_screen_bounds(&ops, pos2(f32::NAN, 0.0), 1.0).is_none());
    }

    #[test]
    fn gradient_mesh_cache_reuses_static_and_rebuilds_changed_gradients() {
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 100.0)));
        let calls = std::cell::Cell::new(0u32);
        let output = ctx.run_pass(raw, |ctx| {
            let gradient = linear_red_blue();
            let key = |g: &Gradient| {
                gradient_mesh_key(g, 100.0, 40.0, 1.0, 0.0, 20)
            };
            let build = |_ctx: &egui::Context| {
                calls.set(calls.get() + 1);
                build_local_gradient_mesh(&gradient, vec2(100.0, 40.0), 1.0, 20, 0.0)
            };
            let first = cached_gradient_mesh(ctx, key(&gradient), || build(ctx));
            assert!(!first.is_empty() && first.is_valid());
            let second = cached_gradient_mesh(ctx, key(&gradient), || build(ctx));
            assert_eq!(calls.get(), 1, "unchanged gradient mesh served from cache");
            assert_eq!(first.vertices.len(), second.vertices.len());

            // Translating into screen space preserves validity.
            let mut screen = egui::Mesh::default();
            append_local_gradient_mesh(&mut screen, &first, vec2(25.0, 35.0));
            assert!(screen.is_valid());
            assert!(screen.vertices.iter().all(|v| v.pos.x >= 25.0 && v.pos.y >= 35.0));

            // Changing the angle changes the key and re-tessellates.
            let mut changed = gradient.clone();
            changed.angle_deg = 45.0;
            assert_ne!(key(&gradient), key(&changed));
            let _ = cached_gradient_mesh(ctx, key(&changed), || {
                calls.set(calls.get() + 1);
                build_local_gradient_mesh(&changed, vec2(100.0, 40.0), 1.0, 20, 0.0)
            });
            assert_eq!(calls.get(), 2);

            // Rounded-clip radius is part of the key.
            let k_square = gradient_mesh_key(&gradient, 100.0, 40.0, 1.0, 0.0, 20);
            let k_round = gradient_mesh_key(&gradient, 100.0, 40.0, 1.0, 8.0, 20);
            let k_tiny = gradient_mesh_key(&gradient, 100.0, 40.0, 1.0, 0.1, 20);
            assert_ne!(k_square, k_round);
            assert_eq!(k_square, k_tiny, "sub-pixel radius is treated as square");

            let rounded = cached_local_gradient_mesh(ctx, &gradient, vec2(100.0, 40.0), 1.0, 20, 8.0);
            assert!(!rounded.is_empty() && rounded.is_valid());
            assert!(rounded.vertices.iter().all(|v| v.pos.x >= -0.01 && v.pos.x <= 100.01));
        });
        output.drop_without_applying_deltas();
    }

    #[test]
    fn repeating_gradient_wraps_before_first_stop_and_preserves_end_stops() {
        let gradient = Gradient {
            angle_deg: 90.0,
            kind: GradientKind::RepeatingLinear,
            stops: vec![
                ColorStop { offset: 0.25, color: Color::rgb(255, 0, 0), px: None },
                ColorStop { offset: 0.75, color: Color::rgb(0, 0, 255), px: None },
            ],
        };
        assert_eq!(sample_gradient(&gradient, 0.25, true), Color::rgb(255, 0, 0));
        assert_eq!(sample_gradient(&gradient, 0.75, true), Color::rgb(0, 0, 255));
        // t=0 repeats the previous period: midpoint between red/blue.
        assert_eq!(sample_gradient(&gradient, 0.0, true), Color::rgb(128, 0, 128));
        assert_eq!(sample_gradient(&gradient, -0.25, true), Color::rgb(255, 0, 0));
        assert_eq!(sample_gradient(&gradient, 0.5, true), Color::rgb(128, 0, 128));
        assert_eq!(sample_gradient(&gradient, 1.0, true), Color::rgb(128, 0, 128));
        // One period later has the same phase: near the blue end just below
        // the wrap point, near red just after it.
        let near_blue = sample_gradient(&gradient, 1.24, true);
        assert!(near_blue.b > 200 && near_blue.r < 55, "{near_blue:?}");
        let near_red = sample_gradient(&gradient, 1.26, true);
        assert!(near_red.r > 200 && near_red.b < 55, "{near_red:?}");
        let wrapped_red = sample_gradient(&gradient, 1.75, true);
        assert_eq!(wrapped_red, Color::rgb(255, 0, 0));
        // Non-repeating clamps normally.
        assert_eq!(sample_gradient(&gradient, 0.0, false), Color::rgb(255, 0, 0));
        // Degenerate period returns the last stop.
        let collapsed = Gradient {
            stops: vec![
                ColorStop { offset: 0.5, color: Color::rgb(1, 2, 3), px: None },
                ColorStop { offset: 0.5, color: Color::rgb(4, 5, 6), px: None },
            ],
            ..gradient.clone()
        };
        assert_eq!(sample_gradient(&collapsed, 0.0, true), Color::rgb(4, 5, 6));
        // Non-finite t is guarded.
        assert_eq!(sample_gradient(&gradient, f32::NAN, true), Color::rgb(255, 0, 0));
    }

    #[test]
    fn radial_gradient_extent_uses_rect_local_center_for_offset_rects() {
        let gradient = Gradient {
            angle_deg: 180.0,
            kind: GradientKind::Radial(RadialSpec {
                circle: true,
                extent: RadialExtent::FarthestCorner,
                center_x_pct: 50.0,
                center_y_pct: 50.0,
            }),
            stops: vec![
                ColorStop { offset: 0.0, color: Color::rgb(255, 0, 0), px: None },
                ColorStop { offset: 1.0, color: Color::rgb(0, 0, 255), px: None },
            ],
        };
        // Far from the origin: the old implementation measured corners from
        // absolute screen (0,0) instead of the rect-local centre.
        let r = egui::Rect::from_min_size(pos2(500.0, 700.0), vec2(100.0, 100.0));
        let mut mesh = egui::Mesh::default();
        append_gradient_mesh(&mut mesh, r, &gradient, 4, 1.0, None);
        assert!(mesh.is_valid());
        let corner = mesh
            .vertices
            .iter()
            .find(|v| (v.pos - r.left_top()).length() < 0.01)
            .expect("corner vertex");
        let center = mesh
            .vertices
            .iter()
            .find(|v| (v.pos - r.center()).length() < 0.01)
            .expect("center vertex");
        assert!(center.color.r() > 200 && center.color.b() < 50, "center red: {:?}", center.color);
        assert!(corner.color.b() > 200 && corner.color.r() < 50, "corner blue: {:?}", corner.color);
    }

    #[test]
    fn vector_polygon_meshes_are_cached_and_keep_op_order_count() {
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 100.0)));
        let output = ctx.run_pass(raw, |ctx| {
            let ops = vec![
                VectorOp::Line { x1: 0.0, y1: 0.0, x2: 5.0, y2: 5.0, width: 1.0, color: foren_core::css::Color::BLACK },
                VectorOp::Polygon {
                    points: vec![(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (5.0, 5.0), (0.0, 10.0)],
                    color: Color::rgb(255, 0, 0),
                },
                VectorOp::Polygon { points: vec![(0.0, 0.0)], color: Color::rgb(0, 255, 0) },
                VectorOp::Polygon {
                    points: vec![(20.0, 20.0), (40.0, 20.0), (30.0, 40.0)],
                    color: Color::rgb(0, 0, 255),
                },
            ];
            let first = cached_vector_polygon_meshes(ctx, &ops, 1.0);
            let second = cached_vector_polygon_meshes(ctx, &ops, 1.0);
            assert!(Arc::ptr_eq(&first, &second), "cache hit returns the same Arc");
            assert_eq!(first.len(), 3, "one mesh slot per Polygon op");
            assert!(!first[0].is_empty() && first[0].is_valid());
            assert!(first[1].is_empty(), "degenerate polygon yields empty mesh");
            assert!(!first[2].is_empty() && first[2].is_valid());
            // Non-default scale participates in the key.
            let scaled = cached_vector_polygon_meshes(ctx, &ops, 2.0);
            assert!(!Arc::ptr_eq(&first, &scaled));
            assert!(scaled[0].vertices.iter().all(|v| v.pos.x <= 20.01 && v.pos.y <= 20.01));
            // No polygons: no cache entry, empty list.
            let lines_only = vec![VectorOp::Circle { cx: 1.0, cy: 2.0, r: 3.0, color: Color::BLACK }];
            assert!(cached_vector_polygon_meshes(ctx, &lines_only, 1.0).is_empty());
            assert_eq!(vector_polygon_key(&lines_only, 1.0), None);
        });
        output.drop_without_applying_deltas();
    }

    #[test]
    fn underline_segments_skip_descenders_and_keep_edges() {
        assert!(underline_segments(0.0, &[]).is_empty());
        assert!(underline_segments(f32::NAN, &[]).is_empty());
        // No descenders -> full width segment.
        let spans = [(0.0, 5.0, false), (5.0, 10.0, false)];
        assert_eq!(underline_segments(10.0, &spans), vec![(0.0, 10.0)]);
        // Descender in the middle splits the line around it.
        let spans = [(0.0, 5.0, false), (5.0, 10.0, true), (10.0, 20.0, false)];
        let segs = underline_segments(20.0, &spans);
        assert_eq!(segs.len(), 2);
        assert!((segs[0].0 - 0.0).abs() < 1e-5 && (segs[0].1 - 5.0).abs() < 1e-5);
        assert!((segs[1].0 - 10.0).abs() < 1e-5 && (segs[1].1 - 20.0).abs() < 1e-5);
        // Overlapping descenders merge into one blocked span.
        let spans = [(0.0, 6.0, true), (4.0, 8.0, true)];
        assert_eq!(underline_segments(10.0, &spans), vec![(8.0, 10.0)]);
        // Descender covering the whole width yields no underline.
        assert!(underline_segments(10.0, &[(-5.0, 50.0, true)]).is_empty());
        // Invalid spans are ignored.
        assert_eq!(
            underline_segments(10.0, &[(f32::NAN, 3.0, true), (4.0, f32::INFINITY, true)]),
            vec![(0.0, 10.0)]
        );
        assert!(char_likely_descender('g'));
        assert!(char_likely_descender('р'));
        assert!(!char_likely_descender('a'));
        assert!(!char_likely_descender(' '));
    }

    #[test]
    fn polygon_mesh_rejects_hostile_vertex_counts() {
        let points: Vec<egui::Pos2> = (0..=MAX_POLYGON_POINTS)
            .map(|i| {
                let a = i as f32 * 0.01;
                pos2(a.cos() * 100.0, a.sin() * 100.0)
            })
            .collect();
        assert!(polygon_mesh(&points, Color32::WHITE).is_empty());
        let tri: Vec<egui::Pos2> = (0..64)
            .map(|i| {
                let a = i as f32 * std::f32::consts::TAU / 64.0;
                pos2(a.cos() * 100.0, a.sin() * 100.0)
            })
            .collect();
        let mesh = polygon_mesh(&tri, Color32::WHITE);
        assert!(!mesh.is_empty() && mesh.is_valid());
    }
    #[test]
    fn text_bounds_cover_shadows_and_rotation_for_culling() {
        let pos = pos2(100.0, 200.0);
        let plain = text_item_screen_bounds(pos, 80.0, 16.0, None, &[], 1.0);
        assert_eq!(plain.min, pos);
        assert_eq!(plain.width(), 80.0);
        assert!((plain.height() - 24.0).abs() < 0.01);

        let shadow = foren_core::css::TextShadow {
            offset_x: 2.0,
            offset_y: 3.0,
            blur: 10.0,
            color: Color::rgb(0, 0, 0),
        };
        let with_shadow = text_item_screen_bounds(pos, 80.0, 16.0, None, &[shadow.clone()], 1.0);
        assert!(with_shadow.min.x < plain.min.x && with_shadow.max.x > plain.max.x);
        assert!(with_shadow.min.y < plain.min.y && with_shadow.max.y > plain.max.y);
        // Transparent shadows do not expand the bounds.
        let transparent = foren_core::css::TextShadow {
            color: Color::rgba(0, 0, 0, 0),
            ..shadow.clone()
        };
        assert_eq!(
            text_item_screen_bounds(pos, 80.0, 16.0, None, &[transparent], 1.0),
            plain
        );

        let rot = TextRotation {
            angle_rad: std::f32::consts::FRAC_PI_2,
            pivot_screen: pos,
        };
        let rotated = text_item_screen_bounds(pos, 80.0, 16.0, Some(rot), &[], 1.0);
        // 90° clockwise around top-left: width becomes vertical extent.
        assert!((rotated.width() - 24.0).abs() < 0.01);
        assert!((rotated.height() - 80.0).abs() < 0.01);

        assert_eq!(
            text_item_screen_bounds(pos2(f32::NAN, 0.0), 10.0, 16.0, None, &[], 1.0),
            egui::Rect::NOTHING
        );
    }

    #[test]
    fn canvas_partial_clear_erases_only_the_rect() {
        let rect = |x: f32, y: f32, w: f32, h: f32, color: Color| CanvasOp::Rect {
            x,
            y,
            w,
            h,
            color,
            gradient: None,
        };
        let ops = vec![
            rect(0.0, 0.0, 10.0, 10.0, Color::rgb(255, 0, 0)),
            rect(20.0, 20.0, 5.0, 5.0, Color::rgb(0, 255, 0)),
            CanvasOp::Line {
                x1: 0.0,
                y1: 6.0,
                x2: 10.0,
                y2: 6.0,
                width: 2.0,
                color: Color::BLACK,
            },
            CanvasOp::Circle {
                x: 10.0,
                y: 10.0,
                r: 4.0,
                color: Color::rgb(0, 0, 255),
                shadow_blur: 0.0,
                shadow_color: None,
                gradient: None,
            },
            CanvasOp::Clear {
                x: 5.0,
                y: 5.0,
                w: 3.0,
                h: 3.0,
                points: vec![(5.0, 5.0), (8.0, 5.0), (8.0, 8.0), (5.0, 8.0)],
            },
            rect(30.0, 30.0, 2.0, 2.0, Color::rgb(0, 0, 255)),
        ];
        let out = canvas_erased_ops(&ops);
        assert!(
            out.iter().all(|op| !matches!(op, CanvasOp::Clear { .. })),
            "Clear ops are consumed: {out:?}"
        );
        let red_rects: Vec<(f32, f32, f32, f32)> = out
            .iter()
            .filter_map(|op| match op {
                CanvasOp::Rect {
                    x,
                    y,
                    w,
                    h,
                    color,
                    ..
                } if *color == Color::rgb(255, 0, 0) => Some((*x, *y, *w, *h)),
                _ => None,
            })
            .collect();
        assert_eq!(red_rects.len(), 4, "{out:?}");
        let area: f32 = red_rects.iter().map(|(_, _, w, h)| w * h).sum();
        assert!((area - 91.0).abs() < 0.01, "{red_rects:?}");
        assert!(out.iter().any(|op| matches!(
            op,
            CanvasOp::Rect { x, y, w, h, color, .. }
                if *x == 20.0
                    && *y == 20.0
                    && *w == 5.0
                    && *h == 5.0
                    && *color == Color::rgb(0, 255, 0)
        )));
        let black_lines: Vec<(f32, f32, f32, f32, f32)> = out
            .iter()
            .filter_map(|op| match op {
                CanvasOp::Line {
                    x1,
                    y1,
                    x2,
                    y2,
                    width,
                    color,
                } if *color == Color::BLACK => Some((*x1, *y1, *x2, *y2, *width)),
                _ => None,
            })
            .collect();
        assert_eq!(black_lines.len(), 2, "{black_lines:?}");
        assert!((black_lines[0].2 - 5.0).abs() < 0.01, "{black_lines:?}");
        assert!((black_lines[1].0 - 8.0).abs() < 0.01, "{black_lines:?}");
        assert!(!out.iter().any(|op| matches!(op, CanvasOp::Circle { .. })));
        assert!(out.iter().any(|op| matches!(op, CanvasOp::Polygon { .. })));
        assert!(out.iter().any(|op| matches!(
            op,
            CanvasOp::Rect { x, y, w, h, color, .. }
                if *x == 30.0
                    && *y == 30.0
                    && *w == 2.0
                    && *h == 2.0
                    && *color == Color::rgb(0, 0, 255)
        )));
    }

    #[test]
    fn canvas_clear_handles_rotated_quads_and_malformed_ops() {
        let rect = || CanvasOp::Rect {
            x: 0.0,
            y: 0.0,
            w: 10.0,
            h: 10.0,
            color: Color::rgb(1, 2, 3),
            gradient: None,
        };
        let diamond = CanvasOp::Clear {
            x: 0.0,
            y: 0.0,
            w: 10.0,
            h: 10.0,
            points: vec![(5.0, 0.0), (10.0, 5.0), (5.0, 10.0), (0.0, 5.0)],
        };
        let out = canvas_erased_ops(&[rect(), diamond]);
        assert!(!out.is_empty(), "{out:?}");
        assert!(out.iter().all(|op| matches!(op, CanvasOp::Polygon { .. })));
        let mut area = 0.0_f32;
        for op in &out {
            if let CanvasOp::Polygon { points, .. } = op {
                let mut a = 0.0_f32;
                for i in 0..points.len() {
                    let p = points[i];
                    let q = points[(i + 1) % points.len()];
                    a += p.0 * q.1 - q.0 * p.1;
                }
                area += a.abs() * 0.5;
            }
        }
        assert!((area - 50.0).abs() < 1.0, "rect minus diamond area {area}");

        // Degenerate / malformed clears are ignored and never erase ops.
        let bad = vec![
            rect(),
            CanvasOp::Clear {
                x: 0.0,
                y: 0.0,
                w: 0.0,
                h: 0.0,
                points: vec![(0.0, 0.0), (1.0, 1.0)],
            },
        ];
        let out_bad = canvas_erased_ops(&bad);
        assert_eq!(out_bad.len(), 1, "{out_bad:?}");
    }

    #[test]
    fn canvas_text_and_image_ops_paint() {
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(egui::Rect::from_min_size(
            pos2(0.0, 0.0),
            vec2(200.0, 200.0),
        ));
        let png = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        let frame = CanvasFrame {
            index: 0,
            width: 100.0,
            height: 100.0,
            ops: vec![
                CanvasOp::Rect {
                    x: 0.0,
                    y: 0.0,
                    w: 40.0,
                    h: 40.0,
                    color: Color::rgb(255, 0, 0),
                    gradient: None,
                },
                CanvasOp::Clear {
                    x: 10.0,
                    y: 10.0,
                    w: 20.0,
                    h: 20.0,
                    points: vec![
                        (10.0, 10.0),
                        (30.0, 10.0),
                        (30.0, 30.0),
                        (10.0, 30.0),
                    ],
                },
                CanvasOp::Text {
                    x: 10.0,
                    y: 20.0,
                    text: "Hello".into(),
                    font_size: 16.0,
                    color: Color::BLACK,
                    bold: false,
                    mono: false,
                    family: None,
                    align: CanvasTextAlign::Left,
                    baseline: CanvasTextBaseline::Alphabetic,
                    rotation: 0.0,
                    max_width: 0.0,
                    stroke: false,
                    stroke_width: 0.0,
                },
                CanvasOp::Text {
                    x: 50.0,
                    y: 50.0,
                    text: "Rot".into(),
                    font_size: 24.0,
                    color: Color::rgb(0, 128, 255),
                    bold: true,
                    mono: true,
                    family: None,
                    align: CanvasTextAlign::Center,
                    baseline: CanvasTextBaseline::Middle,
                    rotation: 0.5,
                    max_width: 10.0,
                    stroke: true,
                    stroke_width: 2.0,
                },
                CanvasOp::Image {
                    src: png.into(),
                    sx: 0.0,
                    sy: 0.0,
                    sw: 0.0,
                    sh: 0.0,
                    dx: 0.0,
                    dy: 0.0,
                    dw: 0.0,
                    dh: 0.0,
                    natural_w: 0.0,
                    natural_h: 0.0,
                    a: 1.0,
                    b: 0.0,
                    c: 0.0,
                    d: 1.0,
                    e: 0.0,
                    f: 0.0,
                },
                CanvasOp::Image {
                    src: png.into(),
                    sx: 0.0,
                    sy: 0.0,
                    sw: 1.0,
                    sh: 1.0,
                    dx: 60.0,
                    dy: 60.0,
                    dw: 20.0,
                    dh: 10.0,
                    natural_w: 1.0,
                    natural_h: 1.0,
                    a: 0.0,
                    b: 1.0,
                    c: -1.0,
                    d: 0.0,
                    e: 80.0,
                    f: 10.0,
                },
            ],
            pixels: None,
            seq: 1,
        };
        let output = ctx.run_pass(raw, |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let r = egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 100.0));
            let mut images = ImageCache::default();
            paint_canvas_frame(&painter, ctx, 3, 0, 1, &frame, r, &mut images);
            assert!(
                images.image(ctx, png).is_some(),
                "data URL image decoded during canvas paint"
            );
        });
        output.drop_without_applying_deltas();
    }

    #[test]
    fn canvas_polygon_meshes_are_cached_in_canvas_space() {
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 100.0)));
        let output = ctx.run_pass(raw, |ctx| {
            let grad = CanvasGradient {
                radial: false,
                x0: 0.0,
                y0: 0.0,
                r0: 0.0,
                x1: 10.0,
                y1: 0.0,
                r1: 0.0,
                stops: vec![
                    CanvasGradientStop { offset: 0.0, color: Color::rgb(255, 0, 0) },
                    CanvasGradientStop { offset: 1.0, color: Color::rgb(0, 0, 255) },
                ],
            };
            let ops = vec![
                CanvasOp::Rect { x: 0.0, y: 0.0, w: 5.0, h: 5.0, color: Color::BLACK, gradient: None },
                CanvasOp::Polygon {
                    points: vec![(0.0, 0.0), (10.0, 0.0), (10.0, 10.0)],
                    color: Color::TRANSPARENT,
                    gradient: Some(grad.clone()),
                },
                CanvasOp::Polygon {
                    points: vec![(1.0, 1.0), (2.0, 1.0), (2.0, 2.0)],
                    color: Color::rgb(0, 255, 0),
                    gradient: None,
                },
            ];
            let key = canvas_polygon_key(&ops).expect("polygon key");
            assert_eq!(key.tag, 2);
            assert_eq!(key.count, 2);
            assert!(canvas_polygon_key(&ops[..1]).is_none());
            let first = cached_canvas_polygon_meshes(ctx, &ops);
            let second = cached_canvas_polygon_meshes(ctx, &ops);
            assert!(Arc::ptr_eq(&first, &second), "canvas polygons served from cache");
            assert_eq!(first.len(), 2);
            assert!(!first[0].is_empty() && first[0].is_valid());
            assert!(!first[1].is_empty() && first[1].is_valid());
            // Gradient mesh colours are sampled in canvas space: x=10 is blue.
            let right = first[0]
                .vertices
                .iter()
                .find(|v| (v.pos.x - 10.0).abs() < 0.01)
                .expect("right vertex");
            assert!(right.color.b() > right.color.r(), "{:?}", right.color);
            // Solid mesh vertices stay in unscaled canvas coordinates.
            assert!(first[1].vertices.iter().all(|v| v.pos.x >= 1.0 && v.pos.x <= 2.0));
            // Changing a colour invalidates the key.
            let mut changed = ops.clone();
            if let CanvasOp::Polygon { color, .. } = &mut changed[2] {
                *color = Color::rgb(1, 2, 3);
            }
            assert_ne!(canvas_polygon_key(&changed), Some(key));
        });
        output.drop_without_applying_deltas();
    }
    #[test]
    fn gl_canvas_accepts_4096_edge_and_downscales_beyond_it() {
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 100.0)));
        raw.max_texture_side = Some(4096);
        let cache_id = egui::Id::unique(GL_CANVAS_CACHE_ID);
        let output = ctx.run_pass(raw, |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let r = egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(50.0, 50.0));
            // Exactly 4096 on one edge is accepted untouched.
            let wide = CanvasFrame {
                index: 0,
                width: 4096.0,
                height: 1.0,
                ops: Vec::new(),
                pixels: Some((4096, 1, vec![255u8; 4096 * 4])),
                seq: 1,
            };
            paint_canvas_frame(&painter, ctx, 1, 0, 1, &wide, r, &mut ImageCache::default());
            let res = ctx.data_mut(|d| {
                let cache = d.get_temp_mut_or_default::<GlCanvasCache>(cache_id);
                cache.get(&(1, 0)).unwrap().texture.resolution()
            });
            assert_eq!(res, [4096, 1]);

            // A frame wider than 4096 is downsampled to the 4096 safety cap.
            let huge = CanvasFrame {
                index: 0,
                width: 5000.0,
                height: 1.0,
                ops: Vec::new(),
                pixels: Some((5000, 1, vec![128u8; 5000 * 4])),
                seq: 2,
            };
            paint_canvas_frame(&painter, ctx, 1, 0, 1, &huge, r, &mut ImageCache::default());
            let res = ctx.data_mut(|d| {
                let cache = d.get_temp_mut_or_default::<GlCanvasCache>(cache_id);
                cache.get(&(1, 0)).unwrap().texture.resolution()
            });
            assert_eq!(res, [4096, 1]);
        });
        output.drop_without_applying_deltas();
    }

    #[test]
    fn transformed_clip_and_paint_xform_map_css_geometry() {
        let center = pos2(10.0, 20.0);
        let t = ItemTransform::translate(center.x, center.y)
            .multiply(&ItemTransform::rotate_deg(90.0))
            .multiply(&ItemTransform::translate(-center.x, -center.y));
        let clip = mapped_clip_rect(0.0, 0.0, 20.0, 10.0, t, pos2(0.0, 0.0), 1.0);
        assert!(
            (clip.min.x - 20.0).abs() < 1e-3
                && (clip.min.y - 10.0).abs() < 1e-3
                && (clip.width() - 10.0).abs() < 1e-3
                && (clip.height() - 20.0).abs() < 1e-3,
            "rotated clip AABB: {clip:?}"
        );
        let xf = PaintXform::new(pos2(5.0, 7.0), 2.0, ItemTransform::rotate_deg(90.0));
        let p = xf.map(10.0, 0.0);
        // R(10,0)=(0,10) -> origin + *2 => (5,27).
        assert!((p.x - 5.0).abs() < 1e-3 && (p.y - 27.0).abs() < 1e-3, "{p:?}");
        assert!((xf.screen_scale() - 2.0).abs() < 1e-4);
        assert!(xf.is_similarity());
        assert!(!PaintXform::new(
            pos2(0.0, 0.0),
            1.0,
            ItemTransform::skew_deg(25.0, 0.0),
        )
        .is_similarity());
        let bad = mapped_clip_rect(
            0.0,
            0.0,
            f32::NAN,
            10.0,
            ItemTransform::IDENTITY,
            pos2(0.0, 0.0),
            1.0,
        );
        assert_eq!(bad, egui::Rect::NOTHING);
    }

    #[test]
    fn paint_item_transformed_paths_emit_shapes_without_panics() {
        let transform = ItemTransform::translate(40.0, 30.0)
            .multiply(&ItemTransform::rotate_deg(27.0))
            .multiply(&ItemTransform::scale(1.2, 1.5))
            .multiply(&ItemTransform::translate(-40.0, -30.0));
        let gradient = linear_red_blue();
        let frame = CanvasFrame {
            index: 0,
            width: 20.0,
            height: 20.0,
            ops: vec![
                CanvasOp::Rect {
                    x: 1.0,
                    y: 2.0,
                    w: 10.0,
                    h: 8.0,
                    color: Color::rgb(255, 0, 0),
                    gradient: None,
                },
                CanvasOp::Circle {
                    x: 8.0,
                    y: 8.0,
                    r: 4.0,
                    color: Color::rgb(0, 255, 0),
                    shadow_blur: 2.0,
                    shadow_color: Some(Color::rgb(0, 0, 255)),
                    gradient: None,
                },
                CanvasOp::Line {
                    x1: 0.0,
                    y1: 0.0,
                    x2: 20.0,
                    y2: 20.0,
                    width: 2.0,
                    color: Color::BLACK,
                },
                CanvasOp::Polygon {
                    points: vec![(2.0, 2.0), (18.0, 2.0), (10.0, 18.0)],
                    color: Color::rgb(0, 0, 255),
                    gradient: None,
                },
            ],
            pixels: None,
            seq: 1,
        };
        let canvas_frames = vec![Some(frame)];
        let ctx = egui::Context::default();
        let mut images = ImageCache::default();
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(egui::Rect::from_min_size(
            pos2(0.0, 0.0),
            vec2(300.0, 300.0),
        ));
        let output = ctx.run_pass(raw, |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let origin = pos2(0.0, 0.0);
            let specs = [
                Item::Rect {
                    x: 10.0,
                    y: 10.0,
                    w: 80.0,
                    h: 40.0,
                    color: Color::rgb(255, 0, 0),
                    gradient: Some(gradient.clone()),
                    radius: 6.0,
                    border_width: 2.0,
                    border_color: Color::BLACK,
                },
                Item::GradientRect {
                    x: 20.0,
                    y: 20.0,
                    w: 70.0,
                    h: 35.0,
                    gradient: gradient.clone(),
                    radius: 4.0,
                    tile_w: Some(20.0),
                    tile_h: Some(15.0),
                    repeat_x: true,
                    repeat_y: false,
                    offset_x: 2.0,
                    offset_y: 1.0,
                },
                Item::BoxShadow {
                    x: 15.0,
                    y: 15.0,
                    w: 50.0,
                    h: 25.0,
                    radius: 5.0,
                    offset_x: 3.0,
                    offset_y: 4.0,
                    blur: 6.0,
                    spread: 1.0,
                    color: Color::rgb(0, 0, 0),
                    inset: false,
                },
                Item::BoxShadow {
                    x: 15.0,
                    y: 15.0,
                    w: 50.0,
                    h: 25.0,
                    radius: 5.0,
                    offset_x: 2.0,
                    offset_y: 2.0,
                    blur: 4.0,
                    spread: 0.0,
                    color: Color::rgb(0, 0, 0),
                    inset: true,
                },
                Item::Image {
                    x: 30.0,
                    y: 20.0,
                    w: 40.0,
                    h: 30.0,
                    alt: "alt".to_string(),
                    src: None,
                    link: None,
                },
                Item::Vector {
                    ops: vec![
                        VectorOp::Line {
                            x1: 10.0,
                            y1: 10.0,
                            x2: 50.0,
                            y2: 30.0,
                            width: 2.0,
                            color: Color::rgb(255, 0, 0),
                        },
                        VectorOp::Circle {
                            cx: 30.0,
                            cy: 25.0,
                            r: 6.0,
                            color: Color::rgb(0, 255, 0),
                        },
                        VectorOp::Polygon {
                            points: vec![(10.0, 40.0), (40.0, 40.0), (25.0, 60.0)],
                            color: Color::rgb(0, 0, 255),
                        },
                    ],
                    behind: false,
                },
                Item::Canvas {
                    index: 0,
                    x: 10.0,
                    y: 10.0,
                    w: 100.0,
                    h: 80.0,
                    behind: false,
                },
                Item::Text {
                    x: 12.0,
                    y: 14.0,
                    text: "Hi".to_string(),
                    width: 20.0,
                    size: 14.0,
                    color: Color::BLACK,
                    bold: false,
                    mono: false,
                    underline: true,
                    link: None,
                    gradient: None,
                    family: None,
                    shadows: Vec::new(),
                    letter_spacing: 1.0,
                    rotation_deg: 27.0,
                    pivot_x: 40.0,
                    editor_node_id: None,
                    pivot_y: 30.0,
                },
            ];
            for item in &specs {
                paint_item(
                    &painter,
                    item,
                    origin,
                    1.0,
                    ctx,
                    1,
                    &mut images,
                    &canvas_frames,
                    1,
                    transform,
                );
            }
        });
        assert!(!output.shapes.is_empty(), "transformed items emitted shapes");
        output.drop_without_applying_deltas();
    }
}
