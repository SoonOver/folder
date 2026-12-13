// Scaffold APIs are consumed by later tasks.
#![allow(dead_code)]

mod app;
mod archive;
mod csv_model;
mod docx;
mod fs_ops;
mod git;
mod mermaid;
mod reader;
mod runner;
mod search;
mod ui;
mod xlsx;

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
