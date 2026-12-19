#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod cmd;
mod ops;
mod sys;
mod sysinfo;
mod windisk;

use eframe::egui;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1000.0, 580.0])
            .with_min_inner_size([800.0, 460.0])
            .with_title("WinRE 修复工具"),
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        "WinRE 修复工具",
        options,
        Box::new(|cc| Ok(Box::new(app::WinreFixApp::new(cc)))),
    )
}
