/// Display version. Scheme: bump 0.11 -> 0.12 for feature waves; letter suffix
/// (0.11A, 0.11B, 0.11C) for small updates; extra trailing digits for finer
/// tweaks. 1.0 is reserved for a browser that renders 99.9% of the web correctly.
pub const FOREN_VERSION: &str = "0.45";

mod app;
mod chrome;
mod config;
mod gl_engine;
mod icons;
mod images;
mod js;
mod js_engine;
mod jsdom;
mod page_input;
mod pages;
mod storage;
mod tabs;
mod theme;
mod wasm_engine;
mod web;
mod widgets;

use app::ForenApp;
use eframe::egui;

fn main() -> eframe::Result {
    if matches!(
        std::env::args_os()
            .nth(1)
            .as_deref()
            .and_then(|s| s.to_str()),
        Some("--version" | "-V")
    ) {
        println!("Foren {FOREN_VERSION}");
        return Ok(());
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Foren")
            .with_app_id("foren")
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([720.0, 480.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Foren",
        options,
        Box::new(|cc| Ok(Box::new(ForenApp::new(cc)))),
    )
}
