use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Stroke, TextStyle,
    Visuals,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Dark,
    Light,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub mode: Mode,
    pub bg: Color32,
    pub surface: Color32,
    pub surface_alt: Color32,
    pub accent: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub border: Color32,
    pub success: Color32,
    pub warning: Color32,
    pub danger: Color32,
}

pub struct Theme {
    pub id: &'static str,
    pub name: &'static str,
    pub blurb: &'static str,
    pub palette: Palette,
}

const fn hex(v: u32) -> Color32 {
    Color32::from_rgb(((v >> 16) & 0xff) as u8, ((v >> 8) & 0xff) as u8, (v & 0xff) as u8)
}

pub static THEMES: &[Theme] = &[
    Theme {
        id: "obsidian",
        name: "Obsidian",
        blurb: "Deep charcoal with a cool blue accent",
        palette: Palette {
            mode: Mode::Dark,
            bg: hex(0x111318),
            surface: hex(0x171a21),
            surface_alt: hex(0x1f232d),
            accent: hex(0x6ea8fe),
            text: hex(0xe6e9ef),
            muted: hex(0x8b93a7),
            border: hex(0x2a2f3a),
            success: hex(0x5fd28a),
            warning: hex(0xf2c14e),
            danger: hex(0xff6b6b),
        },
    },
    Theme {
        id: "onyx",
        name: "Onyx",
        blurb: "True black for OLED screens",
        palette: Palette {
            mode: Mode::Dark,
            bg: hex(0x000000),
            surface: hex(0x0b0b0d),
            surface_alt: hex(0x16161a),
            accent: hex(0x9d7bff),
            text: hex(0xededf2),
            muted: hex(0x8a8a99),
            border: hex(0x24242b),
            success: hex(0x4ade80),
            warning: hex(0xfbbf24),
            danger: hex(0xf87171),
        },
    },
    Theme {
        id: "nord",
        name: "Nord",
        blurb: "Arctic blue-grey, calm and even",
        palette: Palette {
            mode: Mode::Dark,
            bg: hex(0x2e3440),
            surface: hex(0x3b4252),
            surface_alt: hex(0x434c5e),
            accent: hex(0x88c0d0),
            text: hex(0xeceff4),
            muted: hex(0xa3acbd),
            border: hex(0x4c566a),
            success: hex(0xa3be8c),
            warning: hex(0xebcb8b),
            danger: hex(0xbf616a),
        },
    },
    Theme {
        id: "mocha",
        name: "Mocha",
        blurb: "Soft pastels on a plum night",
        palette: Palette {
            mode: Mode::Dark,
            bg: hex(0x1e1e2e),
            surface: hex(0x282839),
            surface_alt: hex(0x313244),
            accent: hex(0xcba6f7),
            text: hex(0xcdd6f4),
            muted: hex(0x9399b2),
            border: hex(0x45475a),
            success: hex(0xa6e3a1),
            warning: hex(0xf9e2af),
            danger: hex(0xf38ba8),
        },
    },
    Theme {
        id: "paper",
        name: "Paper",
        blurb: "Warm light tones with a terracotta accent",
        palette: Palette {
            mode: Mode::Light,
            bg: hex(0xf4f1ea),
            surface: hex(0xfbf9f4),
            surface_alt: hex(0xece7dc),
            accent: hex(0xb35c2e),
            text: hex(0x2b2925),
            muted: hex(0x77716a),
            border: hex(0xd8d1c2),
            success: hex(0x3f8f5f),
            warning: hex(0xa8760b),
            danger: hex(0xc0504d),
        },
    },
    Theme {
        id: "daylight",
        name: "Daylight",
        blurb: "Crisp white and clean blue",
        palette: Palette {
            mode: Mode::Light,
            bg: hex(0xf2f4f8),
            surface: hex(0xffffff),
            surface_alt: hex(0xe8ecf3),
            accent: hex(0x2563eb),
            text: hex(0x161b26),
            muted: hex(0x5f6b7f),
            border: hex(0xd4dae4),
            success: hex(0x16a34a),
            warning: hex(0xd97706),
            danger: hex(0xdc2626),
        },
    },
];

pub fn theme_by_id(id: &str) -> &'static Theme {
    THEMES.iter().find(|t| t.id == id).unwrap_or(&THEMES[0])
}

pub fn effective_palette(theme: &Theme, accent_override: Option<[u8; 3]>) -> Palette {
    let mut palette = theme.palette;
    if let Some(rgb) = accent_override {
        palette.accent = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
    }
    palette
}

pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let ch = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round().clamp(0.0, 255.0) as u8;
    Color32::from_rgb(ch(a.r(), b.r()), ch(a.g(), b.g()), ch(a.b(), b.b()))
}

pub fn with_alpha(color: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

/// Text/icon colour that stays readable on top of `bg`.
pub fn on_color(bg: Color32) -> Color32 {
    let lum = 0.2126 * bg.r() as f32 + 0.7152 * bg.g() as f32 + 0.0722 * bg.b() as f32;
    if lum > 150.0 {
        Color32::from_rgb(16, 18, 22)
    } else {
        Color32::from_rgb(250, 250, 252)
    }
}

fn is_dark(p: &Palette) -> bool {
    p.mode == Mode::Dark
}

pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    const SANS_CANDIDATES: &[&str] = &[
        "/usr/share/fonts/Adwaita/AdwaitaSans-Regular.ttf",
        "/usr/share/fonts/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
    ];
    const MONO_CANDIDATES: &[&str] = &[
        "/usr/share/fonts/Adwaita/AdwaitaMono-Regular.ttf",
        "/usr/share/fonts/TTF/Hack-Regular.ttf",
        "/usr/share/fonts/liberation/LiberationMono-Regular.ttf",
    ];

    if let Some(bytes) = SANS_CANDIDATES.iter().find_map(|p| std::fs::read(p).ok()) {
        let name = "foren-sans".to_string();
        fonts
            .font_data
            .insert(name.clone(), Arc::new(FontData::from_owned(bytes)));
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, name);
    }

    if let Some(bytes) = MONO_CANDIDATES.iter().find_map(|p| std::fs::read(p).ok()) {
        let name = "foren-mono".to_string();
        fonts
            .font_data
            .insert(name.clone(), Arc::new(FontData::from_owned(bytes)));
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .insert(0, name);
    }

    const BOLD_CANDIDATES: &[&str] = &[
        "/usr/share/fonts/noto/NotoSans-Bold.ttf",
        "/usr/share/fonts/liberation/LiberationSans-Bold.ttf",
    ];
    if let Some(bytes) = BOLD_CANDIDATES.iter().find_map(|p| std::fs::read(p).ok()) {
        let name = "foren-bold".to_string();
        fonts
            .font_data
            .insert(name.clone(), Arc::new(FontData::from_owned(bytes)));
        let mut chain = fonts
            .families
            .get(&FontFamily::Proportional)
            .cloned()
            .unwrap_or_default();
        chain.insert(0, name);
        fonts
            .families
            .insert(FontFamily::Name(Arc::from("bold")), chain);
    }

    // Keep cloned handles to the whole fallback chain so web fonts can inherit it.
    let fallbacks: Vec<(String, FontData)> = fonts
        .font_data
        .iter()
        .map(|(name, data)| (name.clone(), (**data).clone()))
        .collect();
    let _ = WEB_FALLBACKS.set(fallbacks);

    ctx.set_fonts(fonts);
}

fn web_fallbacks() -> &'static [(String, FontData)] {
    WEB_FALLBACKS.get().map(Vec::as_slice).unwrap_or(&[])
}

static WEB_FALLBACKS: OnceLock<Vec<(String, FontData)>> = OnceLock::new();

fn web_font_map() -> &'static Mutex<HashMap<(String, bool), String>> {
    static MAP: OnceLock<Mutex<HashMap<(String, bool), String>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Register a downloaded web font (TTF/OTF) with egui so page text can use it.
pub fn register_web_font(ctx: &egui::Context, family: &str, bold: bool, bytes: Vec<u8>) {
    let family_key = family.trim().to_ascii_lowercase();
    if family_key.is_empty() {
        return;
    }
    let key = (family_key, bold);
    let mut map = web_font_map().lock().unwrap_or_else(|e| e.into_inner());
    if map.contains_key(&key) {
        return;
    }
    let index = map.len() + 1;
    let name = format!("foren-web-{index}");
    let family_arc: Arc<str> = Arc::from(name.as_str());
    let font_family = FontFamily::Name(family_arc);
    let insert = egui::epaint::text::FontInsert::new(
        &name,
        FontData::from_owned(bytes),
        vec![egui::epaint::text::InsertFontFamily {
            family: font_family.clone(),
            priority: egui::epaint::text::FontPriority::Highest,
        }],
    );
    ctx.add_font(insert);
    // Add the regular fallback chain (sans, emoji/symbol fonts) behind the web font,
    // so glyphs like ◈ or ✦ don't turn into tofu boxes.
    for (fb_name, fb_data) in web_fallbacks() {
        let unique = format!("{name}-fb-{fb_name}");
        ctx.add_font(egui::epaint::text::FontInsert::new(
            &unique,
            fb_data.clone(),
            vec![egui::epaint::text::InsertFontFamily {
                family: font_family.clone(),
                priority: egui::epaint::text::FontPriority::Lowest,
            }],
        ));
    }
    map.insert(key, name);
}

fn web_font_name(family: &str, bold: bool) -> Option<String> {
    let map = web_font_map().lock().ok()?;
    let key = family.trim().to_ascii_lowercase();
    if let Some(name) = map.get(&(key.clone(), bold)) {
        return Some(name.clone());
    }
    map.get(&(key, false)).cloned()
}

/// Font used to paint web page content. Not affected by the UI "Text size"
/// setting — pages use their own CSS sizes. Uses a loaded web font when the
/// page asked for one, otherwise falls back to the built-in families.
pub fn page_font(size: f32, bold: bool, mono: bool, family: Option<&str>) -> FontId {
    if let Some(fam) = family {
        if let Some(name) = web_font_name(fam, bold) {
            return FontId::new(size, FontFamily::Name(Arc::from(name.as_str())));
        }
    }
    if mono {
        FontId::monospace(size)
    } else if bold {
        FontId::new(size, FontFamily::Name(Arc::from("bold")))
    } else {
        FontId::proportional(size)
    }
}

pub fn apply(
    ctx: &egui::Context,
    p: &Palette,
    ui_scale: f32,
    font_scale: f32,
    animations: bool,
) {
    let dark = is_dark(p);
    let theme = if dark { egui::Theme::Dark } else { egui::Theme::Light };
    ctx.set_theme(if dark {
        egui::ThemePreference::Dark
    } else {
        egui::ThemePreference::Light
    });

    let mut v = if dark { Visuals::dark() } else { Visuals::light() };
    v.dark_mode = dark;
    v.panel_fill = p.bg;
    v.window_fill = p.surface;
    v.window_stroke = Stroke::new(1.0, p.border);
    v.window_corner_radius = CornerRadius::same(12);
    v.menu_corner_radius = CornerRadius::same(10);
    v.extreme_bg_color = p.surface_alt;
    v.text_edit_bg_color = Some(p.surface_alt);
    v.faint_bg_color = p.surface;
    v.override_text_color = Some(p.text);
    v.weak_text_alpha = 1.0;
    v.weak_text_color = Some(p.muted);
    v.selection.bg_fill = with_alpha(p.accent, 96);
    v.selection.stroke = Stroke::new(1.0, p.text);
    v.hyperlink_color = p.accent;
    v.warn_fg_color = p.warning;
    v.error_fg_color = p.danger;
    v.button_frame = true;

    v.widgets.noninteractive.bg_fill = p.bg;
    v.widgets.noninteractive.weak_bg_fill = p.bg;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.border);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.muted);
    v.widgets.noninteractive.corner_radius = CornerRadius::same(8);

    v.widgets.inactive.bg_fill = p.surface_alt;
    v.widgets.inactive.weak_bg_fill = p.surface_alt;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, p.border);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, p.text);
    v.widgets.inactive.corner_radius = CornerRadius::same(8);

    let hover_fill = mix(p.surface_alt, p.text, 0.10);
    v.widgets.hovered.bg_fill = hover_fill;
    v.widgets.hovered.weak_bg_fill = hover_fill;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, mix(p.border, p.accent, 0.6));
    v.widgets.hovered.fg_stroke = Stroke::new(1.5, p.text);
    v.widgets.hovered.corner_radius = CornerRadius::same(8);

    let active_fill = mix(p.surface_alt, p.accent, 0.3);
    v.widgets.active.bg_fill = active_fill;
    v.widgets.active.weak_bg_fill = active_fill;
    v.widgets.active.bg_stroke = Stroke::new(1.0, p.accent);
    v.widgets.active.fg_stroke = Stroke::new(1.5, p.text);
    v.widgets.active.corner_radius = CornerRadius::same(8);

    v.widgets.open.bg_fill = p.surface_alt;
    v.widgets.open.weak_bg_fill = p.surface_alt;
    v.widgets.open.bg_stroke = Stroke::new(1.0, p.accent);
    v.widgets.open.fg_stroke = Stroke::new(1.0, p.text);
    v.widgets.open.corner_radius = CornerRadius::same(8);

    ctx.set_visuals_of(theme, v);

    let scale = font_scale.clamp(0.8, 1.4);
    crate::widgets::set_font_scale(scale);
    ctx.style_mut_of(theme, |style| {
        style.animation_time = if animations { 0.14 } else { 0.0 };
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
        style.spacing.menu_margin = egui::Margin::same(6);
        style.spacing.interact_size.y = 28.0;
        style.spacing.slider_width = 180.0;
        style.spacing.indent = 16.0;
        let styles = &mut style.text_styles;
        styles.insert(
            TextStyle::Body,
            FontId::new(14.5 * scale, FontFamily::Proportional),
        );
        styles.insert(
            TextStyle::Button,
            FontId::new(14.0 * scale, FontFamily::Proportional),
        );
        styles.insert(
            TextStyle::Small,
            FontId::new(11.5 * scale, FontFamily::Proportional),
        );
        styles.insert(
            TextStyle::Heading,
            FontId::new(24.0 * scale, FontFamily::Proportional),
        );
        styles.insert(
            TextStyle::Monospace,
            FontId::new(13.0 * scale, FontFamily::Monospace),
        );
    });

    ctx.set_zoom_factor(ui_scale.clamp(0.7, 1.6));
}
