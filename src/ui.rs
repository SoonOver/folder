use crate::app::{bookmarks, Navigator};
use crate::fs_ops::{filter_entries, format_size, list_entries, sort_entries, Entry, SortKey};
use crate::reader::{classify, ReaderKind};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Placeholder ASCII art for the empty-folder state. Final artwork will be
/// swapped in later; only this constant needs to change. Rendered only when
/// the current listing is empty (see `show_empty_state_art`).
const EMPTY_STATE_ART: &str = r"
   ________________________
  /                        \
 |     .--------.         |
 |     | folder | empty   |
 |     '--------'         |
  \______________________/
";

/// Loads JetBrains Mono from a system font path and points both the
/// proportional and monospace families at it, so the whole UI (including
/// future dialogs and the Reader) renders in JetBrains Mono. Falls back to
/// egui's bundled monospace for both families when no file is found.
/// Called once from `main.rs` during app creation.
pub fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let mut family: Vec<String> = Vec::new();
    for (name, weight) in [
        ("jetbrains_mono_regular", "Regular"),
        ("jetbrains_mono_bold", "Bold"),
    ] {
        if let Some(bytes) = load_font_file(&font_candidates(weight)) {
            fonts
                .font_data
                .insert(name.to_string(), std::sync::Arc::new(egui::FontData::from_owned(bytes)));
            family.push(name.to_string());
        }
    }
    if family.is_empty() {
        let bundled = fonts
            .families
            .get(&egui::FontFamily::Monospace)
            .cloned()
            .unwrap_or_default();
        fonts.families.insert(egui::FontFamily::Proportional, bundled);
    } else {
        fonts
            .families
            .insert(egui::FontFamily::Proportional, family.clone());
        fonts.families.insert(egui::FontFamily::Monospace, family);
    }
    ctx.set_fonts(fonts);
}

fn load_font_file(candidates: &[PathBuf]) -> Option<Vec<u8>> {
    candidates.iter().find_map(|path| std::fs::read(path).ok())
}

fn font_candidates(weight: &str) -> Vec<PathBuf> {
    let file_names = [
        format!("JetBrainsMono-{weight}.ttf"),
        format!("JetBrainsMonoNerdFont-{weight}.ttf"),
        format!("JetBrainsMonoNLNerdFont-{weight}.ttf"),
        format!("JetBrainsMonoNerdFontMono-{weight}.ttf"),
    ];
    let dirs = [
        PathBuf::from("/usr/share/fonts/TTF"),
        PathBuf::from("/usr/share/fonts/truetype"),
        home_dir().join(".local/share/fonts"),
    ];
    let mut candidates = Vec::new();
    for dir in &dirs {
        for file_name in &file_names {
            candidates.push(dir.join(file_name));
        }
    }
    candidates
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    List,
    Grid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CreateKind {
    Folder,
    File,
}

pub struct FileManagerApp {
    navigator: Navigator,
    entries: Vec<Entry>,
    selected: Option<PathBuf>,
    view_mode: ViewMode,
    sort_key: SortKey,
    sort_ascending: bool,
    search_text: String,
    /// Set by Ctrl+F; consumed (and cleared) when the search field is next drawn.
    search_focus: bool,
    show_hidden: bool,
    /// Internal clipboard: (sources, cut?). Task 6 wires Paste to it.
    clipboard: Option<(Vec<PathBuf>, bool)>,
    error: Option<String>,
    path_text: String,
    /// Set by Ctrl+L; consumed (and cleared) when the path field is next drawn.
    path_focus: bool,
    /// Last `current` value `path_text` was synced from.
    synced_to: PathBuf,
    /// Focus state seen on the previous frame, for the Backspace shortcut.
    path_has_focus: bool,
    search_has_focus: bool,
    /// Task 6: render the name-input dialog while this is `Some(..)` and
    /// perform the create via `fs_ops::create_dir` / `create_empty_file`.
    pending_create: Option<CreateKind>,
    /// Task 7: consumed by opening the Reader window for this path.
    reader_request: Option<PathBuf>,
}

impl Default for FileManagerApp {
    fn default() -> Self {
        let start = home_dir();
        let mut app = Self {
            navigator: Navigator::new(start.clone()),
            entries: Vec::new(),
            selected: None,
            view_mode: ViewMode::List,
            sort_key: SortKey::Name,
            sort_ascending: true,
            search_text: String::new(),
            search_focus: false,
            show_hidden: false,
            clipboard: None,
            error: None,
            path_text: start.display().to_string(),
            path_focus: false,
            synced_to: start,
            path_has_focus: false,
            search_has_focus: false,
            pending_create: None,
            reader_request: None,
        };
        app.refresh();
        app
    }
}

fn home_dir() -> PathBuf {
    directories::UserDirs::new()
        .map(|dirs| dirs.home_dir().to_path_buf())
        .filter(|path| !path.as_os_str().is_empty())
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("/"))
}

impl FileManagerApp {
    fn refresh(&mut self) {
        match list_entries(&self.navigator.current, self.show_hidden) {
            Ok(mut entries) => {
                sort_entries(&mut entries, self.sort_key, self.sort_ascending);
                if let Some(selected) = &self.selected {
                    if !entries.iter().any(|entry| &entry.path == selected) {
                        self.selected = None;
                    }
                }
                self.entries = entries;
                self.error = None;
            }
            Err(err) => {
                self.entries.clear();
                self.selected = None;
                self.error = Some(err);
            }
        }
    }

    fn go_to(&mut self, target: PathBuf) {
        self.navigator.navigate_to(target);
        self.selected = None;
        self.refresh();
    }

    fn open_entry(&mut self, entry: &Entry) {
        if entry.is_dir {
            let target = entry.path.clone();
            self.go_to(target);
        } else if classify(&entry.path) != ReaderKind::Unsupported {
            self.reader_request = Some(entry.path.clone());
        } else if let Err(err) = opener::open(&entry.path) {
            self.error = Some(format!("tidak bisa membuka {}: {err}", entry.path.display()));
        }
    }

    fn toggle_sort(&mut self, key: SortKey) {
        if self.sort_key == key {
            self.sort_ascending = !self.sort_ascending;
        } else {
            self.sort_key = key;
            self.sort_ascending = true;
        }
        sort_entries(&mut self.entries, self.sort_key, self.sort_ascending);
    }

    fn sort_label(&self, label: &str, key: SortKey) -> String {
        if self.sort_key == key {
            if self.sort_ascending {
                format!("{label} \u{2191}")
            } else {
                format!("{label} \u{2193}")
            }
        } else {
            label.to_string()
        }
    }

    fn handle_keyboard(&mut self, ctx: &egui::Context) {
        let (ctrl_l, ctrl_f, ctrl_h, backspace) = ctx.input(|input| {
            (
                input.modifiers.ctrl && input.key_pressed(egui::Key::L),
                input.modifiers.ctrl && input.key_pressed(egui::Key::F),
                input.modifiers.ctrl && input.key_pressed(egui::Key::H),
                input.key_pressed(egui::Key::Backspace),
            )
        });
        if ctrl_l {
            self.path_focus = true;
        }
        if ctrl_f {
            self.search_focus = true;
        }
        if ctrl_h {
            self.show_hidden = !self.show_hidden;
            self.refresh();
        }
        if backspace && !self.path_has_focus && !self.search_has_focus {
            if self.navigator.current.parent().is_some() {
                if self.navigator.go_up() {
                    self.selected = None;
                    self.refresh();
                }
            }
        }
    }

    fn show_toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            if ui.button("Back").clicked() {
                if self.navigator.go_back() {
                    self.selected = None;
                    self.refresh();
                }
            }
            if ui.button("Forward").clicked() {
                if self.navigator.go_forward() {
                    self.selected = None;
                    self.refresh();
                }
            }
            if ui.button("Up").clicked() {
                if self.navigator.go_up() {
                    self.selected = None;
                    self.refresh();
                }
            }

            self.show_breadcrumbs(ui);

            // Editable path field; Enter commits.
            let path_response = ui.add(
                egui::TextEdit::singleline(&mut self.path_text)
                    .hint_text("/")
                    .desired_width(180.0),
            );
            if self.path_focus {
                path_response.request_focus();
                self.path_focus = false;
            }
            self.path_has_focus = path_response.has_focus();
            if path_response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                self.commit_path();
            }

            if ui.button("Refresh").clicked() {
                self.refresh();
            }
            if ui.button("New Folder").clicked() {
                self.pending_create = Some(CreateKind::Folder);
            }
            if ui.button("New File").clicked() {
                self.pending_create = Some(CreateKind::File);
            }

            ui.selectable_value(&mut self.view_mode, ViewMode::List, "List");
            ui.selectable_value(&mut self.view_mode, ViewMode::Grid, "Grid");

            let search_response = ui.add(
                egui::TextEdit::singleline(&mut self.search_text)
                    .hint_text("Search")
                    .desired_width(140.0),
            );
            if self.search_focus {
                search_response.request_focus();
                self.search_focus = false;
            }
            self.search_has_focus = search_response.has_focus();

            let hidden_response = ui.checkbox(&mut self.show_hidden, "Hidden");
            if hidden_response.changed() {
                self.refresh();
            }
        });
    }

    fn show_breadcrumbs(&mut self, ui: &mut egui::Ui) {
        let mut prefixes: Vec<PathBuf> = self.navigator.current.ancestors().map(Path::to_path_buf).collect();
        prefixes.reverse();
        for (index, prefix) in prefixes.iter().enumerate() {
            if index > 0 {
                ui.label("/");
            }
            let label = if prefix.as_path() == Path::new("/") {
                "/".to_string()
            } else {
                prefix
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| prefix.display().to_string())
            };
            if ui.button(label).clicked() {
                let target = prefix.clone();
                self.go_to(target);
            }
        }
    }

    fn commit_path(&mut self) {
        let typed = self.path_text.trim();
        let target = expand_tilde(PathBuf::from(typed));
        if target.is_dir() {
            let target = std::fs::canonicalize(&target).unwrap_or(target);
            self.go_to(target);
        } else {
            self.error = Some(format!("foldernya nggak ada: {}", target.display()));
            // Resync the field with the real current path.
            self.path_text = self.navigator.current.display().to_string();
            self.synced_to = self.navigator.current.clone();
        }
    }

    fn show_sidebar(&mut self, ui: &mut egui::Ui) {
        ui.heading("Places");
        ui.separator();
        for (label, path) in bookmarks() {
            let is_current = self.navigator.current == path;
            if ui.selectable_label(is_current, label).clicked() {
                self.go_to(path);
            }
        }
    }

    fn show_status_bar(&mut self, ui: &mut egui::Ui) {
        let visible_count = filter_entries(&self.entries, &self.search_text).len();
        ui.horizontal(|ui| {
            ui.label(format!("{visible_count} items"));
            ui.separator();
            match self.selected_entry() {
                Some(entry) => match entry.size {
                    Some(size) => {
                        ui.label(format!("{} ({})", entry.name, format_size(size)));
                    }
                    None => {
                        ui.label(&entry.name);
                    }
                },
                None => {
                    ui.label("No selection");
                }
            }
            ui.separator();
            ui.label(self.navigator.current.display().to_string());
        });
    }

    fn selected_entry(&self) -> Option<&Entry> {
        let selected = self.selected.as_ref()?;
        self.entries.iter().find(|entry| &entry.path == selected)
    }

    fn visible_entries(&self) -> Vec<Entry> {
        filter_entries(&self.entries, &self.search_text)
            .into_iter()
            .cloned()
            .collect()
    }

    fn show_list(&mut self, ui: &mut egui::Ui) {
        let visible = self.visible_entries();
        if visible.is_empty() {
            self.show_empty_message(ui);
            return;
        }
        egui::Grid::new("file-list")
            .num_columns(4)
            .spacing([8.0, 4.0])
            .striped(true)
            .show(ui, |ui| {
                ui.label("");
                if ui.button(self.sort_label("Name", SortKey::Name)).clicked() {
                    self.toggle_sort(SortKey::Name);
                }
                if ui.button(self.sort_label("Size", SortKey::Size)).clicked() {
                    self.toggle_sort(SortKey::Size);
                }
                if ui.button(self.sort_label("Modified", SortKey::Modified)).clicked() {
                    self.toggle_sort(SortKey::Modified);
                }
                ui.end_row();

                for entry in &visible {
                    let is_selected = self.selected.as_ref() == Some(&entry.path);
                    ui.label(badge(entry));
                    let name_response = ui.selectable_label(is_selected, &entry.name);
                    ui.label(entry.size.map(format_size).unwrap_or_default());
                    ui.label(format_modified(entry.modified));
                    ui.end_row();
                    self.handle_entry_response(name_response, entry);
                }
            });
    }

    fn show_grid(&mut self, ui: &mut egui::Ui) {
        let visible = self.visible_entries();
        if visible.is_empty() {
            self.show_empty_message(ui);
            return;
        }
        let columns = ((ui.available_width() / 160.0) as usize).max(1);
        let mut pending_open: Option<Entry> = None;
        egui::Grid::new("file-grid")
            .num_columns(columns)
            .spacing([8.0, 8.0])
            .show(ui, |ui| {
                for (index, entry) in visible.iter().enumerate() {
                    let is_selected = self.selected.as_ref() == Some(&entry.path);
                    let response = egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.set_min_size(egui::vec2(120.0, 64.0));
                        ui.vertical_centered(|ui| {
                            ui.label(egui::RichText::new(badge(entry)).strong());
                            ui.selectable_label(is_selected, &entry.name)
                        })
                        .inner
                    });
                    let name_response = response.inner;
                    if name_response.clicked() {
                        self.selected = Some(entry.path.clone());
                    }
                    if name_response.double_clicked() {
                        pending_open = Some(entry.clone());
                    }
                    self.show_context_menu_on(name_response, entry);
                    if (index + 1) % columns == 0 {
                        ui.end_row();
                    }
                }
            });
        if let Some(entry) = pending_open {
            self.open_entry(&entry);
        }
    }

    fn show_empty_message(&self, ui: &mut egui::Ui) {
        if !self.search_text.is_empty() {
            ui.label(format!("No matches for \"{}\"", self.search_text));
        } else if self.error.is_some() {
            ui.label("Folder could not be loaded");
        } else {
            ui.label("No items in this folder");
        }
    }

    /// Empty-listing decoration: dim gray monospace ASCII art, centered,
    /// non-interactive. Only reached when the listing itself is empty.
    fn show_empty_state_art(&self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            let spacer = (ui.available_height() / 2.0 - 90.0).max(0.0);
            ui.add_space(spacer);
            ui.label(
                egui::RichText::new(EMPTY_STATE_ART)
                    .monospace()
                    .color(egui::Color32::from_gray(115)),
            );
            ui.label(
                egui::RichText::new("No items in this folder")
                    .color(egui::Color32::from_gray(115)),
            );
        });
    }

    /// Handles click / double-click after a row is drawn, and attaches the
    /// right-click context menu. `entry` is an owned clone, so mutating
    /// `self` here cannot conflict with the cached listing.
    fn handle_entry_response(&mut self, response: egui::Response, entry: &Entry) {
        if response.clicked() {
            self.selected = Some(entry.path.clone());
        }
        if response.double_clicked() {
            self.open_entry(entry);
        }
        self.show_context_menu_on(response, entry);
    }

    fn show_context_menu_on(&mut self, response: egui::Response, entry: &Entry) {
        response.context_menu(|ui| {
            self.show_context_menu(ui, entry);
        });
    }

    // Task 6 fills in Rename / Paste / Delete / Properties; Task 7 owns the
    // Reader window behind `reader_request`. The menu structure stays put.
    fn show_context_menu(&mut self, ui: &mut egui::Ui, entry: &Entry) {
        if ui.button("Open").clicked() {
            ui.close();
            self.open_entry(entry);
        }
        if !entry.is_dir && classify(&entry.path) != ReaderKind::Unsupported {
            if ui.button("Open in Reader").clicked() {
                ui.close();
                self.reader_request = Some(entry.path.clone());
            }
        }
        // Task 6: rename dialog.
        if ui.button("Rename").clicked() {
            ui.close();
        }
        if ui.button("Copy").clicked() {
            ui.close();
            self.clipboard = Some((vec![entry.path.clone()], false));
        }
        if ui.button("Cut").clicked() {
            ui.close();
            self.clipboard = Some((vec![entry.path.clone()], true));
        }
        // Task 6: paste (copy/move with collision handling) from `clipboard`.
        let clipboard_ready = self.clipboard.is_some();
        if ui.add_enabled(clipboard_ready, egui::Button::new("Paste")).clicked() {
            ui.close();
        }
        // Task 6: confirm + trash/permanent delete.
        if ui.button("Delete").clicked() {
            ui.close();
        }
        // Task 6: properties dialog.
        if ui.button("Properties").clicked() {
            ui.close();
        }
        if ui.button("Copy Path").clicked() {
            ui.close();
            ui.ctx().copy_text(entry.path.display().to_string());
        }
    }

    fn show_error_window(&mut self, ctx: &egui::Context) {
        let Some(error) = self.error.clone() else {
            return;
        };
        let mut open = true;
        let mut confirmed = false;
        egui::Window::new("Error")
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(error);
                if ui.button("OK").clicked() {
                    confirmed = true;
                }
            });
        if confirmed || !open {
            self.error = None;
        }
    }
}

impl eframe::App for FileManagerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_keyboard(ctx);

        if self.synced_to != self.navigator.current {
            self.path_text = self.navigator.current.display().to_string();
            self.synced_to = self.navigator.current.clone();
        }

        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| {
            self.show_toolbar(ui);
        });

        egui::TopBottomPanel::bottom("statusbar").show(ctx, |ui| {
            self.show_status_bar(ui);
        });

        egui::SidePanel::left("sidebar")
            .default_width(160.0)
            .show(ctx, |ui| {
                self.show_sidebar(ui);
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            if self.entries.is_empty() && self.error.is_none() {
                self.show_empty_state_art(ui);
            } else {
                egui::ScrollArea::vertical().show(ui, |ui| match self.view_mode {
                    ViewMode::List => self.show_list(ui),
                    ViewMode::Grid => self.show_grid(ui),
                });
            }
        });

        self.show_error_window(ctx);

        // Task 6: when `pending_create` is Some(..), show the create dialog.
        // Task 7: when `reader_request` is Some(path), open the Reader window.
    }
}

fn expand_tilde(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if text == "~" {
        home_dir()
    } else if let Some(rest) = text.strip_prefix("~/") {
        home_dir().join(rest)
    } else {
        path
    }
}

fn badge(entry: &Entry) -> String {
    if entry.is_dir {
        return "DIR".to_string();
    }
    entry
        .path
        .extension()
        .and_then(|ext| ext.to_str())
        .filter(|ext| !ext.is_empty())
        .map(|ext| ext.to_ascii_uppercase().chars().take(5).collect())
        .unwrap_or_else(|| "FILE".to_string())
}

/// Formats a timestamp as `YYYY-MM-DD HH:MM` (UTC; no date crate available).
/// Missing timestamps render as an empty cell.
fn format_modified(modified: Option<SystemTime>) -> String {
    let Some(modified) = modified else {
        return String::new();
    };
    let secs = match modified.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs() as i64,
        Err(err) => -(err.duration().as_secs() as i64),
    };
    let days = secs.div_euclid(86_400);
    let time_of_day = secs.rem_euclid(86_400);
    let hour = time_of_day / 3_600;
    let minute = (time_of_day % 3_600) / 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
}

/// Days since 1970-01-01 -> (year, month, day); Howard Hinnant's algorithm.
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_prime + 2) / 5 + 1) as u32;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}
