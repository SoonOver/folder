// Scaffold APIs are consumed by later tasks.
#![allow(dead_code)]

mod app;
mod fs_ops;
mod reader;
mod search;
mod ui;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions::default();
    eframe::run_native(
        "Folder",
        options,
        Box::new(|cc| {
            ui::setup_fonts(&cc.egui_ctx);
            Ok(Box::new(ui::FileManagerApp::default()))
        }),
    )
}
