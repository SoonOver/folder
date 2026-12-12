use crate::app::Navigator;
use std::path::PathBuf;

/// Stub app; later tasks build the real shell on this type.
pub struct FileManagerApp {
    navigator: Navigator,
}

impl Default for FileManagerApp {
    fn default() -> Self {
        let start = directories::UserDirs::new()
            .map(|d| d.home_dir().to_path_buf())
            .unwrap_or_else(|| PathBuf::from("/"));
        Self {
            navigator: Navigator::new(start),
        }
    }
}

impl eframe::App for FileManagerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("Folder");
            ui.label(self.navigator.current.display().to_string());
        });
    }
}
