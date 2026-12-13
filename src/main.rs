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
    // Blackhole window icon. If the embedded PNG ever fails to decode,
    // run without a custom icon instead of failing startup over it.
    let mut viewport = egui::ViewportBuilder::default();
    if let Ok(img) = image::load_from_memory(include_bytes!("../assets/blackhole.png")) {
        let img = img.to_rgba8();
        let (width, height) = img.dimensions();
        viewport = viewport.with_icon(std::sync::Arc::new(egui::IconData {
            rgba: img.into_raw(),
            width,
            height,
        }));
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "Folder",
        options,
        Box::new(|cc| {
            ui::setup_fonts(&cc.egui_ctx);
            let mut app = ui::FileManagerApp::default();
            app.load_persisted_config();
            Ok(Box::new(app))
        }),
    )
}
