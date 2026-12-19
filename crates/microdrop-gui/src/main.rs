//! `microdrop-gui` — Lightweight cross-platform desktop GUI for MicroDrop.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;

use eframe::egui;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("MicroDrop — Universal MCU Flasher")
            .with_inner_size([780.0, 680.0])
            .with_min_inner_size([600.0, 520.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };

    eframe::run_native(
        "MicroDrop",
        options,
        Box::new(|cc| Ok(Box::new(app::MicrodropApp::new(cc)))),
    )
}
