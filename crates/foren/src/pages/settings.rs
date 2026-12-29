use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, CornerRadius, CursorIcon, Layout,
    Rect, RichText, ScrollArea, Sense, Stroke, StrokeKind, Ui, Vec2,
};

use crate::app::Action;
use crate::config::{Settings, SEARCH_ENGINES};
use foren_core::net;
use crate::icons::{self, Icon};
use crate::pages::about;
use crate::theme::{mix, on_color, with_alpha, Mode, Palette, Theme, THEMES};
use crate::widgets;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum SettingsSection {
    Appearance,
    General,
    Privacy,
    Shortcuts,
    About,
}

impl SettingsSection {
    const ALL: &'static [(SettingsSection, &'static str, Icon)] = &[
        (SettingsSection::Appearance, "Appearance", Icon::Star),
        (SettingsSection::General, "General", Icon::Sliders),
        (SettingsSection::Privacy, "Privacy & data", Icon::Shield),
        (SettingsSection::Shortcuts, "Shortcuts", Icon::Keyboard),
        (SettingsSection::About, "About", Icon::Info),
    ];
}

pub fn show(
    ui: &mut Ui,
    settings: &mut Settings,
    p: &Palette,
    section: &mut SettingsSection,
    actions: &mut Vec<Action>,
) {
    let full_h = ui.available_height();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;

        // Sidebar
        ui.allocate_ui_with_layout(
            vec2(212.0, full_h),
            Layout::top_down(Align::LEFT),
            |ui| {
                ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                ui.add_space(24.0);
                ui.horizontal(|ui| {
                    ui.add_space(22.0);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.label(RichText::new("Settings").size(widgets::scale_size(20.0)).color(p.text));
                        ui.label(RichText::new("Foren").size(widgets::scale_size(11.5)).color(p.muted));
                    });
                });
                ui.add_space(20.0);
                for &(sec, label, icon) in SettingsSection::ALL {
                    if sidebar_item(ui, label, icon, *section == sec, p) {
                        *section = sec;
                    }
                }
            },
        );

        // Divider
        let (divider, _) = ui.allocate_exact_size(vec2(1.0, full_h), Sense::hover());
        ui.painter().line_segment(
            [divider.center_top(), divider.center_bottom()],
            Stroke::new(1.0, p.border),
        );

        // Content
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), full_h),
            Layout::top_down(Align::LEFT),
            |ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
                ScrollArea::vertical()
                    .id_salt(("settings_scroll", *section))
                    .auto_shrink([false; 2])
                    .show(ui, |ui| {
                        ui.add_space(24.0);
                        ui.horizontal(|ui| {
                            ui.add_space(30.0);
                            ui.vertical(|ui| {
                                let right_margin = if *section == SettingsSection::Shortcuts { 24.0 } else { 0.0 };
                                let content_w = 720.0_f32.min((ui.available_width() - right_margin).max(180.0));
                                ui.set_width(content_w);
                                match *section {
                                    SettingsSection::Appearance => {
                                        appearance(ui, settings, p, actions)
                                    }
                                    SettingsSection::General => general(ui, settings, p, actions),
                                    SettingsSection::Privacy => privacy(ui, settings, p, actions),
                                    SettingsSection::Shortcuts => shortcuts::show(ui, p),
                                    SettingsSection::About => {
                                        widgets::section_heading(
                                            ui,
                                            "About",
                                            "What Foren is and where it is headed.",
                                            p,
                                        );
                                        about::about_card(ui, p);
                                    }
                                }
                                ui.add_space(34.0);
                            });
                        });
                    });
            },
        );
    });
}

fn sidebar_item(ui: &mut Ui, label: &str, icon: Icon, selected: bool, p: &Palette) -> bool {
    let (outer, mut response) =
        ui.allocate_exact_size(vec2(ui.available_width(), 38.0), Sense::click());
    let rect = outer.shrink2(vec2(10.0, 2.0));
    let bg = if selected {
        with_alpha(p.accent, 34)
    } else if response.hovered() {
        p.surface_alt
    } else {
        Color32::TRANSPARENT
    };
    if bg != Color32::TRANSPARENT {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(9), bg);
    }
    if selected {
        let bar = Rect::from_min_size(
            pos2(rect.left() + 2.0, rect.top() + 9.0),
            vec2(3.0, rect.height() - 18.0),
        );
        ui.painter()
            .rect_filled(bar, CornerRadius::same(2), p.accent);
    }
    let color = if selected { p.text } else { p.muted };
    icons::draw(
        ui.painter(),
        icon,
        Rect::from_center_size(pos2(rect.left() + 24.0, rect.center().y), Vec2::splat(16.0)),
        if selected { p.accent } else { color },
    );
    ui.painter().text(
        pos2(rect.left() + 42.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        widgets::font(14.0),
        color,
    );
    if response.hovered() {
        response = response.on_hover_cursor(CursorIcon::PointingHand);
    }
    response.clicked()
}

fn appearance(ui: &mut Ui, settings: &mut Settings, p: &Palette, actions: &mut Vec<Action>) {
    widgets::section_heading(
        ui,
        "Appearance",
        "Make Foren look the way you like. Changes apply instantly.",
        p,
    );

    widgets::group_title(ui, "Theme", p);
    ui.add_space(1.0);
    ui.label(
        RichText::new("Pick a palette. A custom accent can be layered on top below.")
            .size(widgets::scale_size(12.5))
            .color(p.muted),
    );
    ui.add_space(8.0);

    let gap = 12.0;
    let avail = ui.available_width();
    let min_card = 190.0;
    let cols = (((avail + gap) / (min_card + gap)).floor() as usize).clamp(1, 4);
    let card_w = ((avail - gap * (cols as f32 - 1.0)) / cols as f32).floor();
    for chunk in THEMES.chunks(cols) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for theme in chunk {
                if theme_card(ui, theme, card_w, settings.theme == theme.id, p) {
                    if settings.theme != theme.id {
                        settings.theme = theme.id.to_string();
                        actions.push(Action::SettingsChanged);
                    }
                }
            }
        });
        ui.add_space(gap);
    }

    ui.add_space(6.0);
    ui.spacing_mut().slider_width = 150.0;
    widgets::card_frame(p).show(ui, |ui| {
        ui.set_width((ui.available_width() - 36.0).max(160.0));

        widgets::setting_row(
            ui,
            "Accent colour",
            "Override the theme's highlight colour.",
            p,
            |ui| {
                let mut rgb = settings
                    .accent_override
                    .unwrap_or([p.accent.r(), p.accent.g(), p.accent.b()]);
                let picker = ui.color_edit_button_srgb(&mut rgb);
                if picker.changed() {
                    settings.accent_override = Some(rgb);
                    actions.push(Action::SettingsChanged);
                }
                if settings.accent_override.is_some()
                    && widgets::pill_button(ui, "Reset", None, false, true, p).clicked()
                {
                    actions.push(Action::ResetAccent);
                }
            },
        );
        widgets::chevron_divider(ui, p);
        ui.add_space(10.0);

        widgets::setting_row(
            ui,
            "Interface scale",
            "Zoom the entire browser chrome.",
            p,
            |ui| {
                ui.label(
                    RichText::new(format!("{:.0}%", settings.ui_scale * 100.0))
                        .size(widgets::scale_size(12.5))
                        .color(p.muted),
                );
                let resp = ui.add(
                    egui::Slider::new(&mut settings.ui_scale, 0.8..=1.4)
                        .step_by(0.05)
                        .show_value(false),
                );
                // Applying zoom while dragging moves the slider under the pointer,
                // so wait until the drag ends (live % still updates above).
                if resp.drag_stopped() || (resp.changed() && !resp.is_pointer_button_down_on()) {
                    actions.push(Action::SettingsChanged);
                }
            },
        );
        widgets::chevron_divider(ui, p);
        ui.add_space(10.0);

        widgets::setting_row(
            ui,
            "Text size",
            "Scale labels and interface text.",
            p,
            |ui| {
                ui.label(
                    RichText::new(format!("{:.0}%", settings.font_scale * 100.0))
                        .size(widgets::scale_size(12.5))
                        .color(p.muted),
                );
                let resp = ui.add(
                    egui::Slider::new(&mut settings.font_scale, 0.85..=1.3)
                        .step_by(0.05)
                        .show_value(false),
                );
                // Resizing text moves the rows above this slider, so apply on release.
                if resp.drag_stopped() || (resp.changed() && !resp.is_pointer_button_down_on()) {
                    actions.push(Action::SettingsChanged);
                }
            },
        );
        widgets::chevron_divider(ui, p);
        ui.add_space(10.0);

        widgets::setting_row(
            ui,
            "Animations",
            "Smooth transitions for menus and toggles.",
            p,
            |ui| {
                if widgets::toggle(ui, &mut settings.animations, p).changed() {
                    actions.push(Action::SettingsChanged);
                }
            },
        );
    });

    ui.add_space(12.0);
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        if widgets::pill_button(ui, "Reset appearance", None, false, true, p).clicked() {
            settings.theme = "obsidian".to_string();
            settings.accent_override = None;
            settings.ui_scale = 1.0;
            settings.font_scale = 1.0;
            settings.animations = true;
            actions.push(Action::SettingsChanged);
        }
    });
}

fn theme_card(ui: &mut Ui, theme: &Theme, w: f32, selected: bool, p: &Palette) -> bool {
    let (rect, mut response) = ui.allocate_exact_size(vec2(w, 112.0), Sense::click());
    let tp = theme.palette;
    let stroke = if selected {
        Stroke::new(2.0, p.accent)
    } else if response.hovered() {
        Stroke::new(1.0, mix(p.border, p.accent, 0.55))
    } else {
        Stroke::new(1.0, p.border)
    };
    let painter = ui.painter();
    painter.rect(rect, CornerRadius::same(12), tp.bg, stroke, StrokeKind::Inside);

    let inner = rect.shrink(10.0);
    let preview = Rect::from_min_size(inner.min, vec2(inner.width(), 44.0));
    painter.rect_filled(preview, CornerRadius::same(7), tp.surface);
    let bar = Rect::from_min_size(
        preview.min + vec2(7.0, 7.0),
        vec2((preview.width() - 14.0).max(10.0), 9.0),
    );
    painter.rect_filled(bar, CornerRadius::same(4), tp.surface_alt);
    let pill = Rect::from_min_size(bar.min + vec2(3.0, 2.0), vec2(20.0, 5.0));
    painter.rect_filled(pill, CornerRadius::same(2), tp.accent);
    for (i, frac) in [0.7_f32, 0.48, 0.6].iter().enumerate() {
        let y = preview.top() + 21.0 + i as f32 * 6.0;
        let line = Rect::from_min_size(
            pos2(preview.left() + 7.0, y),
            vec2(((preview.width() - 14.0) * frac).max(6.0), 3.0),
        );
        painter.rect_filled(
            line,
            CornerRadius::same(1),
            if i == 0 { tp.text } else { tp.muted },
        );
    }

    painter.text(
        pos2(rect.left() + 12.0, rect.bottom() - 21.0),
        Align2::LEFT_CENTER,
        theme.name,
        widgets::font(13.5),
        tp.text,
    );
    painter.text(
        pos2(rect.right() - 12.0, rect.bottom() - 21.0),
        Align2::RIGHT_CENTER,
        match tp.mode {
            Mode::Dark => "Dark",
            Mode::Light => "Light",
        },
        widgets::font(11.0),
        tp.muted,
    );

    if selected {
        let badge = pos2(rect.right() - 18.0, rect.top() + 18.0);
        painter.circle_filled(badge, 10.0, p.accent);
        icons::draw(
            &painter.with_clip_rect(Rect::from_center_size(badge, Vec2::splat(14.0))),
            Icon::Check,
            Rect::from_center_size(badge, Vec2::splat(12.0)),
            on_color(p.accent),
        );
    }

    response = response.on_hover_text(theme.blurb);
    if response.hovered() {
        response = response.on_hover_cursor(CursorIcon::PointingHand);
    }
    response.clicked()
}

fn general(ui: &mut Ui, settings: &mut Settings, p: &Palette, actions: &mut Vec<Action>) {
    widgets::section_heading(
        ui,
        "General",
        "Startup, search and navigation basics.",
        p,
    );

    widgets::card_frame(p).show(ui, |ui| {
        ui.set_width((ui.available_width() - 36.0).max(160.0));

        widgets::setting_row(
            ui,
            "Homepage",
            "Where the Home button takes you. New tabs still open the start page.",
            p,
            |ui| {
                if widgets::text_field(
                    ui,
                    &mut settings.homepage,
                    "foren://newtab",
                    300.0,
                    p,
                )
                .changed()
                {
                    actions.push(Action::SettingsChanged);
                }
            },
        );
        widgets::chevron_divider(ui, p);
        ui.add_space(10.0);

        ui.label(RichText::new("Search engine").size(widgets::scale_size(14.0)).color(p.text));
        ui.add_space(1.0);
        ui.label(
            RichText::new("Used when what you type in the address bar isn't a URL.")
                .size(widgets::scale_size(12.0))
                .color(p.muted),
        );
        ui.add_space(8.0);
        for engine in SEARCH_ENGINES {
            let selected = settings.search_engine == engine.id;
            if widgets::radio_item(ui, engine.name, engine.blurb, selected, p).clicked() && !selected
            {
                settings.search_engine = engine.id.to_string();
                actions.push(Action::SettingsChanged);
            }
        }
        ui.add_space(8.0);
        widgets::chevron_divider(ui, p);
        ui.add_space(10.0);

        widgets::setting_row(
            ui,
            "Show bookmarks bar",
            "Display your saved bookmarks under the toolbar.",
            p,
            |ui| {
                if widgets::toggle(ui, &mut settings.show_bookmarks_bar, p).changed() {
                    actions.push(Action::SettingsChanged);
                }
            },
        );
        widgets::chevron_divider(ui, p);
        ui.add_space(10.0);

        widgets::setting_row(
            ui,
            "Restore tabs on startup",
            "Reopen the tabs that were open when Foren last closed.",
            p,
            |ui| {
                if widgets::toggle(ui, &mut settings.restore_session, p).changed() {
                    actions.push(Action::SettingsChanged);
                }
            },
        );
    });
}

fn privacy(ui: &mut Ui, settings: &mut Settings, p: &Palette, actions: &mut Vec<Action>) {
    widgets::section_heading(
        ui,
        "Privacy & data",
        "Everything Foren knows lives on this machine.",
        p,
    );

    widgets::card_frame(p).show(ui, |ui| {
        ui.set_width((ui.available_width() - 36.0).max(160.0));

        widgets::setting_row(
            ui,
            "Remember browsing history",
            "Keep a local list of pages you visit.",
            p,
            |ui| {
                if widgets::toggle(ui, &mut settings.remember_history, p).changed() {
                    actions.push(Action::SettingsChanged);
                }
            },
        );
        widgets::chevron_divider(ui, p);
        ui.add_space(10.0);

        widgets::setting_row(
            ui,
            "Browsing history",
            "Nothing is uploaded anywhere; history is a plain JSON file in ~/.config/foren.",
            p,
            |ui| {
                let count = settings.history.len();
                let label = if count == 0 {
                    "History is empty".to_string()
                } else {
                    format!("Clear {count} entries")
                };
                if widgets::pill_button(ui, &label, None, false, count > 0, p).clicked() {
                    actions.push(Action::ClearHistory);
                }
            },
        );
        widgets::chevron_divider(ui, p);
        ui.add_space(10.0);

        let cookie_count = net::cookie_count();
        widgets::setting_row(
            ui,
            "Cookies",
            &format!(
                "{cookie_count} stored cookies. Clearing removes them from memory and ~/.config/foren/cookies.txt."
            ),
            p,
            |ui| {
                let label = if cookie_count == 0 {
                    "No cookies".to_string()
                } else {
                    format!("Clear {cookie_count} cookies")
                };
                if widgets::pill_button(ui, &label, None, false, cookie_count > 0, p).clicked() {
                    actions.push(Action::ClearCookies);
                }
            },
        );
        widgets::chevron_divider(ui, p);
        ui.add_space(10.0);

        widgets::setting_row(
            ui,
            "Clear browsing data",
            "Clear history and all cookies in one go.",
            p,
            |ui| {
                if widgets::pill_button(ui, "Clear all data", Some(Icon::Shield), false, true, p)
                    .clicked()
                {
                    actions.push(Action::ClearBrowsingData);
                }
            },
        );

        ui.add_space(12.0);
        ui.label(RichText::new("Coming with the engine").size(widgets::scale_size(13.5)).color(p.text));
        ui.add_space(4.0);
        for item in [
            "Per-site cookie controls",
            "Tracker and ad blocking lists",
            "HTTPS-only mode",
            "Private windows",
        ] {
            ui.horizontal(|ui| {
                let (dot, _) = ui.allocate_exact_size(vec2(14.0, 20.0), Sense::hover());
                ui.painter()
                    .circle_stroke(dot.center(), 3.5, Stroke::new(1.2, p.muted));
                ui.label(RichText::new(item).size(widgets::scale_size(12.5)).color(p.muted));
            });
        }
        ui.add_space(4.0);
    });
}

mod shortcuts;

#[cfg(test)]
mod tests {
    use super::{shortcuts::GROUPS, SettingsSection};

    #[test]
    fn every_settings_section_has_a_sidebar_entry() {
        let listed: Vec<SettingsSection> = SettingsSection::ALL.iter().map(|(s, _, _)| *s).collect();
        assert!(listed.contains(&SettingsSection::Appearance));
        assert!(listed.contains(&SettingsSection::General));
        assert!(listed.contains(&SettingsSection::Privacy));
        assert!(listed.contains(&SettingsSection::Shortcuts));
        assert!(listed.contains(&SettingsSection::About));
        for (i, a) in listed.iter().enumerate() {
            assert!(!listed[i + 1..].contains(a), "duplicate section {a:?}");
        }
    }

    #[test]
    fn shortcuts_cover_primary_actions() {
        let labels: Vec<&str> = GROUPS.iter().flat_map(|group| group.rows.iter().map(|(label, _)| *label)).collect();
        for expected in [
            "New tab",
            "Close tab",
            "Reload page",
            "Find in page",
            "Full screen",
            "Stop loading",
            "Focus address bar",
            "Next link or control",
            "Previous link or control",
            "Expand or collapse a section",
        ] {
            assert!(labels.contains(&expected), "missing shortcut docs for {expected}");
        }
        assert!(GROUPS.iter().all(|group| group.rows.iter().all(|(_, keys)| !keys.is_empty())));
    }
}
