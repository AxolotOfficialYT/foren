use eframe::egui::{
    vec2, CornerRadius, Frame, Margin, RichText, ScrollArea, Sense, Stroke, Ui,
    Vec2,
};
use foren_core::url::Url;

use crate::app::Action;
use crate::icons::Icon;
use crate::theme::{with_alpha, Palette};
use crate::widgets;

pub fn web(ui: &mut Ui, p: &Palette, url: &str, actions: &mut Vec<Action>) {
    let host = Url::parse(url)
        .map(|u| {
            if u.host.is_empty() {
                url.to_string()
            } else {
                u.host
            }
        })
        .unwrap_or_else(|_| url.to_string());

    info_page(
        ui,
        p,
        Some(url),
        &host,
        "Starting page load",
        p.warning,
        "Foren is preparing this page in the background.",
        "If this message stays on screen, the network request didn't complete. Use Reload to try again.",
        &[("Try again", true)],
        actions,
    );
}

/// Shown after the user stops a page load with Esc (or the toolbar stop button).
pub fn stopped(ui: &mut Ui, p: &Palette, url: &str, actions: &mut Vec<Action>) {
    let host = Url::parse(url)
        .map(|u| {
            if u.host.is_empty() {
                url.to_string()
            } else {
                u.host
            }
        })
        .unwrap_or_else(|_| url.to_string());
    info_page(
        ui,
        p,
        Some(url),
        &host,
        "Loading stopped",
        p.muted,
        "You stopped loading this page before it finished.",
        "Reload to start the request again, or go back to the start page.",
        &[("Reload page", true)],
        actions,
    );
}

pub fn not_found(ui: &mut Ui, p: &Palette, url: &str, actions: &mut Vec<Action>) {
    info_page(
        ui,
        p,
        Some(url),
        "This page isn't available",
        "Unknown address",
        p.danger,
        "Foren doesn't know how to open this address.",
        "Check the address for typos, or head back to the start page.",
        &[],
        actions,
    );
}

#[allow(clippy::too_many_arguments)]
fn info_page(
    ui: &mut Ui,
    p: &Palette,
    url: Option<&str>,
    title: &str,
    badge: &str,
    badge_color: eframe::egui::Color32,
    lead: &str,
    body: &str,
    retry_labels: &[(&str, bool)],
    actions: &mut Vec<Action>,
) {
    ScrollArea::vertical()
        .id_salt("placeholder_scroll")
        .auto_shrink([false; 2])
        .show(ui, |ui| {
            ui.add_space((ui.available_height() * 0.12).clamp(24.0, 110.0));
            ui.vertical_centered(|ui| {
                ui.set_max_width(640.0);
                widgets::card_frame(p).show(ui, |ui| {
                    ui.set_width((ui.available_width() - 36.0).max(160.0));
                    ui.vertical_centered(|ui| {
                        if let Some(u) = url {
                            let (fav, _) = ui.allocate_exact_size(Vec2::splat(48.0), Sense::hover());
                            widgets::paint_favicon(ui.painter(), fav, u, title, p);
                            ui.add_space(12.0);
                        }
                        ui.label(RichText::new(title).size(widgets::scale_size(21.0)).color(p.text));
                        if let Some(u) = url {
                            ui.add_space(3.0);
                            ui.label(
                                RichText::new(widgets::truncate(u, 80))
                                    .font(widgets::mono(12.0))
                                    .color(p.muted),
                            );
                        }
                        ui.add_space(12.0);
                        Frame::new()
                            .fill(with_alpha(badge_color, 24))
                            .stroke(Stroke::new(1.0, with_alpha(badge_color, 120)))
                            .corner_radius(CornerRadius::same(20))
                            .inner_margin(Margin::symmetric(12, 5))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(badge).size(widgets::scale_size(12.0)).color(badge_color),
                                );
                            });
                        ui.add_space(16.0);
                        ui.label(RichText::new(lead).size(widgets::scale_size(14.0)).color(p.text));
                        if !body.is_empty() {
                            ui.add_space(8.0);
                            ui.label(RichText::new(body).size(widgets::scale_size(12.5)).color(p.muted));
                        }
                        if !retry_labels.is_empty() {
                            ui.add_space(14.0);
                            ui.vertical(|ui| {
                                ui.set_max_width(460.0);
                                for (label, _) in retry_labels {
                                    ui.horizontal(|ui| {
                                        let (dot, _) = ui.allocate_exact_size(
                                            vec2(14.0, 20.0),
                                            Sense::hover(),
                                        );
                                        ui.painter().circle_filled(
                                            dot.center(),
                                            2.5,
                                            p.accent,
                                        );
                                        ui.label(
                                            RichText::new(*label)
                                                .size(widgets::scale_size(12.5))
                                                .color(p.muted),
                                        );
                                    });
                                }
                            });
                        }
                        ui.add_space(20.0);
                        ui.horizontal(|ui| {
                            if retry_labels.iter().any(|(_, retry)| *retry)
                                && widgets::pill_button(
                                    ui,
                                    "Retry",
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
                            if widgets::pill_button(
                                ui,
                                "History",
                                Some(Icon::Clock),
                                false,
                                true,
                                p,
                            )
                            .clicked()
                            {
                                actions.push(Action::OpenInternal("history"));
                            }
                        });
                    });
                });
                ui.add_space(24.0);
            });
        });
}
