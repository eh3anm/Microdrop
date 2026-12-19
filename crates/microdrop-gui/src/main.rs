//! `microdrop-gui` — Lightweight cross-platform desktop GUI for MicroDrop.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;

use std::sync::Arc;

use eframe::egui;

/// Embedded 128×128 transparent RGBA PNG icon for window chrome and header branding.
pub(crate) const APP_ICON_PNG: &[u8] = include_bytes!("../../../assets/icon-128.png");

fn main() -> eframe::Result {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("MicroDrop — Universal MCU Flasher")
        .with_inner_size([780.0, 680.0])
        .with_min_inner_size([600.0, 520.0])
        .with_drag_and_drop(true);

    if let Ok(icon) = eframe::icon_data::from_png_bytes(APP_ICON_PNG) {
        viewport = viewport.with_icon(Arc::new(icon));
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "MicroDrop",
        options,
        Box::new(|cc| Ok(Box::new(app::MicrodropApp::new(cc)))),
    )
}
