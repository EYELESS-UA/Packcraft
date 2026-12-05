//! Modal dialogs. Each dialog renders itself and reports what the user decided;
//! the application performs the action.

use std::path::{Path, PathBuf};

use egui::{Align, Button, Id, Key, Layout, Modal, RichText, TextEdit, Ui};

use super::format;
use crate::core::bench;
use crate::core::hash::FileHash;
use crate::core::ops::Selection;
use crate::core::volume::parse_volume_size;
use crate::core::{ArchiveFormat, Level, Method, OpenedArchive, default_threads};
use crate::fs::{DirStats, RowTarget};
use crate::core::names::NameEncoding;
use crate::i18n::Lang;
use crate::worker::OverwriteMode;

/// What the user did in a dialog this frame.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    None,
    Cancel,
    Ok,
    /// Properties: compute hashes.
    Hash,
}

fn ok_cancel(ui: &mut Ui, ok_label: &str, ok_enabled: bool) -> Outcome {
    let mut out = Outcome::None;
    ui.add_space(6.0);
    ui.separator();
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        if ui.add(Button::new(tr!("Скасувати", "Cancel")).min_size([90.0, 26.0].into())).clicked() {
            out = Outcome::Cancel;
        }
        if ui
            .add_enabled(ok_enabled, Button::new(RichText::new(ok_label).strong()).min_size([90.0, 26.0].into()))
            .clicked()
        {
            out = Outcome::Ok;
        }
    });
    out
}

fn esc_pressed(ui: &Ui) -> bool {
    ui.input(|i| i.key_pressed(Key::Escape))
}

fn enter_pressed(ui: &Ui) -> bool {
    ui.input(|i| i.key_pressed(Key::Enter))
}

fn browse_folder(current: &str) -> Option<PathBuf> {
    let mut d = rfd::FileDialog::new();
    let p = Path::new(current);
    if p.is_dir() {
        d = d.set_directory(p);
    } else if let Some(parent) = p.parent().filter(|p| p.is_dir()) {
        d = d.set_directory(parent);
    }
    d.pick_folder()
}

fn password_field(ui: &mut Ui, value: &mut String, show: bool, hint: &str) -> egui::Response {
    ui.add(
        TextEdit::singleline(value)
            .password(!show)
            .hint_text(hint)
            .desired_width(260.0),
    )
}

// ---------------------------------------------------------------------------

pub struct AddDialog {
    pub inputs: Vec<PathBuf>,
    pub archive_path: String,
    pub format: ArchiveFormat,
    pub level: Level,
    pub method: Method,
    pub threads: u32,
    pub split: String,
    pub password: String,
    pub password2: String,
    pub show_password: bool,
    pub encrypt_names: bool,
    pub solid: bool,
    pub delete_after: bool,
    /// Adding into an already opened archive (format is fixed).
    pub into_open_archive: Option<(OpenedArchive, String)>,
}

impl AddDialog {
    pub fn new(inputs: Vec<PathBuf>, dir: &Path, format: ArchiveFormat, level: Level) -> Self {
        let stem = match inputs.as_slice() {
            [single] => single
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .or_else(|| single.file_name().map(|s| s.to_string_lossy().into_owned()))
                .unwrap_or_else(|| "archive".into()),
            _ => dir
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "archive".into()),
        };
        let stem = if inputs.len() == 1 && inputs[0].is_dir() {
            inputs[0]
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or(stem)
        } else {
            stem
        };
        AddDialog {
            archive_path: dir.join(format!("{stem}.{}", format.extension())).display().to_string(),
            inputs,
            format,
            level,
            method: format.methods()[0],
            threads: default_threads(),
            split: String::new(),
            password: String::new(),
            password2: String::new(),
            show_password: false,
            encrypt_names: true,
            solid: true,
            delete_after: false,
            into_open_archive: None,
        }
    }

    pub fn for_open_archive(inputs: Vec<PathBuf>, archive: OpenedArchive, inner: String) -> Self {
        let format = archive.info.format;
        let mut d = AddDialog::new(inputs, Path::new(""), format, Level::Normal);
        d.archive_path = archive.source.path.display().to_string();
        d.password = archive.read.password.clone().unwrap_or_default();
        d.password2 = d.password.clone();
        d.encrypt_names = archive.info.encrypted_headers;
        d.into_open_archive = Some((archive, inner));
        d
    }

    fn set_format(&mut self, f: ArchiveFormat) {
        if f == self.format {
            return;
        }
        let path = PathBuf::from(&self.archive_path);
        if let Some(name) = path.file_name().map(|s| s.to_string_lossy().into_owned()) {
            let stem = ArchiveFormat::strip_extension(&name);
            self.archive_path = path
                .with_file_name(format!("{stem}.{}", f.extension()))
                .display()
                .to_string();
        }
        self.format = f;
        if !f.methods().contains(&self.method) {
            self.method = f.methods()[0];
        }
    }

    pub fn split_bytes(&self) -> Option<u64> {
        parse_volume_size(&self.split)
    }

    fn validate(&self) -> Result<(), String> {
        if self.archive_path.trim().is_empty() {
            return Err(tr!("Вкажіть ім'я архіву", "Enter the archive name").into());
        }
        if !self.split.trim().is_empty() && self.split_bytes().is_none() {
            return Err(tr!(
                "Невірний розмір тому (приклад: 100M, 700M, 1G)",
                "Invalid volume size (example: 100M, 700M, 1G)",
            )
            .into());
        }
        if self.format.supports_password() && self.password != self.password2 {
            return Err(tr!("Паролі не збігаються", "Passwords do not match").into());
        }
        if self.inputs.is_empty() {
            return Err(tr!("Немає файлів для додавання", "No files to add").into());
        }
        Ok(())
    }

    pub fn show(&mut self, ctx: &egui::Context) -> Outcome {
        let mut out = Outcome::None;
        let fixed = self.into_open_archive.is_some();
        Modal::new(Id::unique("dlg-add")).show(ctx, |ui| {
            ui.set_width(560.0);
            ui.heading(if fixed {
                tr!("Додати до архіву", "Add to Archive")
            } else {
                tr!("Створення архіву", "Create Archive")
            });
            ui.add_space(4.0);
            let names: Vec<String> = self
                .inputs
                .iter()
                .take(3)
                .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .collect();
            let more = if self.inputs.len() > 3 {
                format!(" … (+{})", self.inputs.len() - 3)
            } else {
                String::new()
            };
            ui.label(trf!("Додається: {}{more}", "Adding: {}{more}", names.join(", ")));
            ui.add_space(6.0);
            egui::Grid::new("add-grid")
                .num_columns(2)
                .spacing([10.0, 8.0])
                .show(ui, |ui| {
                    ui.label(tr!("Архів:", "Archive:"));
                    ui.horizontal(|ui| {
                        ui.add_enabled(
                            !fixed,
                            TextEdit::singleline(&mut self.archive_path).desired_width(380.0),
                        );
                        if ui.add_enabled(!fixed, Button::new(tr!("📂 Огляд…", "📂 Browse…"))).clicked() {
                            let path = PathBuf::from(&self.archive_path);
                            let mut d = rfd::FileDialog::new()
                                .add_filter(self.format.label(), &[self.format.extension().rsplit('.').next().unwrap_or("7z")]);
                            if let Some(dir) = path.parent().filter(|p| p.is_dir()) {
                                d = d.set_directory(dir);
                            }
                            if let Some(name) = path.file_name() {
                                d = d.set_file_name(name.to_string_lossy());
                            }
                            if let Some(p) = d.save_file() {
                                self.archive_path = p.display().to_string();
                            }
                        }
                    });
                    ui.end_row();

                    ui.label(tr!("Формат архіву:", "Archive format:"));
                    ui.add_enabled_ui(!fixed, |ui| {
                        egui::ComboBox::from_id_salt("fmt")
                            .selected_text(self.format.label())
                            .show_ui(ui, |ui| {
                                for f in ArchiveFormat::CREATABLE {
                                    if ui.selectable_label(self.format == f, f.label()).clicked() {
                                        self.set_format(f);
                                    }
                                }
                            });
                    });
                    ui.end_row();

                    ui.label(tr!("Рівень стиснення:", "Compression level:"));
                    egui::ComboBox::from_id_salt("lvl")
                        .selected_text(self.level.label())
                        .show_ui(ui, |ui| {
                            for l in Level::ALL {
                                ui.selectable_value(&mut self.level, l, l.label());
                            }
                        });
                    ui.end_row();

                    ui.label(tr!("Метод стиснення:", "Compression method:"));
                    let methods = self.format.methods();
                    ui.add_enabled_ui(methods.len() > 1 && self.level != Level::Store, |ui| {
                        egui::ComboBox::from_id_salt("method")
                            .selected_text(if self.level == Level::Store {
                                Method::Store.label()
                            } else {
                                self.method.label()
                            })
                            .show_ui(ui, |ui| {
                                for m in methods {
                                    ui.selectable_value(&mut self.method, *m, m.label());
                                }
                            });
                    });
                    ui.end_row();

                    ui.label(tr!("Потоків CPU:", "CPU threads:"));
                    ui.add_enabled_ui(self.format.supports_threads(), |ui| {
                        ui.horizontal(|ui| {
                            let max = default_threads().max(1) * 2;
                            ui.add(egui::Slider::new(&mut self.threads, 1..=max));
                            ui.label(format!("/ {}", default_threads()));
                        });
                    });
                    ui.end_row();

                    ui.label(tr!("Розбити на томи:", "Split to volumes:"));
                    ui.add_enabled_ui(!fixed, |ui| {
                        ui.horizontal(|ui| {
                            ui.add(
                                TextEdit::singleline(&mut self.split)
                                    .hint_text(tr!("без розбиття", "no splitting"))
                                    .desired_width(120.0),
                            );
                            ui.menu_button("▼", |ui| {
                                for (v, label) in [
                                    ("", tr!("Без розбиття", "No splitting")),
                                    ("10M", "10M"),
                                    ("100M", "100M"),
                                    ("650M", "650M — CD"),
                                    ("700M", "700M — CD"),
                                    ("1G", "1G"),
                                    ("4092M", "4092M — FAT32"),
                                    ("4480M", "4480M — DVD"),
                                ] {
                                    if ui.button(label).clicked() {
                                        self.split = v.to_owned();
                                    }
                                }
                            });
                            if let Some(b) = self.split_bytes() {
                                ui.weak(format::bytes_human(b));
                            }
                        });
                    });
                    ui.end_row();
                });

            ui.add_space(6.0);
            let pw_ok = self.format.supports_password();
            ui.add_enabled_ui(pw_ok, |ui| {
                egui::CollapsingHeader::new(tr!("🔒 Шифрування", "🔒 Encryption"))
                    .default_open(!self.password.is_empty())
                    .show(ui, |ui| {
                        egui::Grid::new("pw-grid").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
                            ui.label(tr!("Пароль:", "Password:"));
                            password_field(ui, &mut self.password, self.show_password, tr!("без пароля", "no password"));
                            ui.end_row();
                            ui.label(tr!("Повторіть пароль:", "Re-enter password:"));
                            password_field(ui, &mut self.password2, self.show_password, "");
                            ui.end_row();
                        });
                        ui.checkbox(&mut self.show_password, tr!("Показати пароль", "Show password"));
                        ui.add_enabled(
                            self.format == ArchiveFormat::SevenZ && !self.password.is_empty(),
                            egui::Checkbox::new(&mut self.encrypt_names, tr!("Шифрувати імена файлів", "Encrypt file names")),
                        );
                        if self.format == ArchiveFormat::Zip {
                            ui.weak(tr!("ZIP: шифрування AES-256", "ZIP: AES-256 encryption"));
                        }
                    });
            });
            if !pw_ok {
                ui.weak(tr!("Формат не підтримує шифрування", "This format does not support encryption"));
            }
            if self.format == ArchiveFormat::SevenZ {
                ui.checkbox(&mut self.solid, tr!("Створити суцільний (solid) архів", "Create solid archive"));
            }
            ui.add_enabled(
                !fixed,
                egui::Checkbox::new(
                    &mut self.delete_after,
                    tr!("Видалити файли після стиснення", "Delete files after compression"),
                ),
            );
            if !fixed && Path::new(&self.archive_path).exists() {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    tr!(
                        "Архів уже існує — файли буде додано до нього (однакові імена замінюються).",
                        "The archive already exists — files will be added to it (files with the same names are replaced).",
                    ),
                );
            }
            let valid = self.validate();
            if let Err(e) = &valid {
                ui.colored_label(ui.visuals().warn_fg_color, e);
            }
            out = ok_cancel(ui, "OK", valid.is_ok());
            if esc_pressed(ui) {
                out = Outcome::Cancel;
            }
        });
        out
    }
}

// ---------------------------------------------------------------------------

/// What to extract.
#[derive(Clone)]
pub enum ExtractSource {
    /// The archive currently open in the panel.
    Open {
        archive: OpenedArchive,
        selection: Option<Selection>,
        selected_count: usize,
        strip_prefix: String,
    },
    /// Archive files selected in the filesystem view.
    Files(Vec<PathBuf>),
}

pub struct ExtractDialog {
    pub source: ExtractSource,
    pub base_dir: String,
    pub subfolder: bool,
    pub keep_paths: bool,
    pub overwrite: OverwriteMode,
    pub password: String,
    pub show_password: bool,
    pub only_selected: bool,
    pub needs_password: bool,
}

impl ExtractDialog {
    pub fn new(source: ExtractSource, base_dir: &Path, overwrite: OverwriteMode) -> Self {
        let (password, needs_password, only_selected) = match &source {
            ExtractSource::Open { archive, selection, .. } => (
                archive.read.password.clone().unwrap_or_default(),
                archive.info.has_encrypted,
                selection.is_some(),
            ),
            ExtractSource::Files(_) => (String::new(), true, false),
        };
        ExtractDialog {
            source,
            base_dir: base_dir.display().to_string(),
            subfolder: true,
            keep_paths: true,
            overwrite,
            password,
            show_password: false,
            only_selected,
            needs_password,
        }
    }

    fn archive_stem(&self) -> Option<String> {
        match &self.source {
            ExtractSource::Open { archive, .. } => {
                Some(ArchiveFormat::strip_extension(&archive.source.logical_name()))
            }
            ExtractSource::Files(files) if files.len() == 1 => files[0]
                .file_name()
                .map(|n| ArchiveFormat::strip_extension(&n.to_string_lossy())),
            ExtractSource::Files(_) => None,
        }
    }

    /// Final destination (for a single archive).
    pub fn destination(&self) -> PathBuf {
        let base = PathBuf::from(self.base_dir.trim());
        match (self.subfolder, self.archive_stem()) {
            (true, Some(stem)) => base.join(stem),
            _ => base,
        }
    }

    pub fn show(&mut self, ctx: &egui::Context) -> Outcome {
        let mut out = Outcome::None;
        Modal::new(Id::unique("dlg-extract")).show(ctx, |ui| {
            ui.set_width(540.0);
            ui.heading(tr!("Видобування файлів", "Extract Files"));
            ui.add_space(6.0);
            ui.label(tr!("Видобути в:", "Extract to:"));
            ui.horizontal(|ui| {
                ui.add(TextEdit::singleline(&mut self.base_dir).desired_width(420.0));
                if ui.button(tr!("📂 Огляд…", "📂 Browse…")).clicked()
                    && let Some(p) = browse_folder(&self.base_dir)
                {
                    self.base_dir = p.display().to_string();
                }
            });
            let multi = matches!(&self.source, ExtractSource::Files(f) if f.len() > 1);
            let label = if multi {
                tr!(
                    "Кожен архів — в окрему підпапку з його назвою",
                    "Extract each archive to a separate subfolder named after it",
                )
                .to_owned()
            } else {
                trf!(
                    "Створити підпапку «{}»",
                    "Create subfolder \"{}\"",
                    self.archive_stem().unwrap_or_default()
                )
            };
            ui.checkbox(&mut self.subfolder, label);
            if !multi {
                ui.weak(format!("→ {}", self.destination().display()));
            }
            ui.add_space(6.0);
            ui.columns(2, |cols| {
                cols[0].label(RichText::new(tr!("Шляхи", "Paths")).strong());
                cols[0].radio_value(&mut self.keep_paths, true, tr!("Повні шляхи", "Full paths"));
                cols[0].radio_value(&mut self.keep_paths, false, tr!("Без шляхів", "No paths"));
                if let ExtractSource::Open { selection: Some(_), selected_count, .. } = &self.source {
                    cols[0].add_space(6.0);
                    cols[0].label(RichText::new(tr!("Файли", "Files")).strong());
                    cols[0].radio_value(&mut self.only_selected, true, trf!("Виділені ({selected_count})", "Selected ({selected_count})"));
                    cols[0].radio_value(&mut self.only_selected, false, tr!("Усі файли архіву", "All files in the archive"));
                }
                cols[1].label(RichText::new(tr!("Режим перезапису", "Overwrite mode")).strong());
                for m in OverwriteMode::ALL {
                    cols[1].radio_value(&mut self.overwrite, m, m.label());
                }
            });
            ui.add_space(6.0);
            if self.needs_password {
                ui.horizontal(|ui| {
                    ui.label(tr!("Пароль:", "Password:"));
                    password_field(
                        ui,
                        &mut self.password,
                        self.show_password,
                        tr!("якщо архів зашифровано", "if the archive is encrypted"),
                    );
                    ui.checkbox(&mut self.show_password, tr!("Показати", "Show"));
                });
            }
            let valid = !self.base_dir.trim().is_empty();
            out = ok_cancel(ui, tr!("Видобути", "Extract"), valid);
            if esc_pressed(ui) {
                out = Outcome::Cancel;
            }
        });
        out
    }
}

// ---------------------------------------------------------------------------

/// Action to resume after the user enters a password.
#[derive(Clone)]
pub enum PasswordPurpose {
    /// Open (list) an archive.
    Open { path: PathBuf, inner: String, push_history: bool },
    /// Test the open archive.
    Test(Option<Selection>),
    /// Extract one entry to a temp folder and open it.
    Preview(String),
    /// Delete entries from the open archive.
    Delete(Selection),
    /// Rename an entry in the open archive.
    Rename { from: String, to: String },
}

pub struct PasswordDialog {
    pub purpose: PasswordPurpose,
    pub archive_name: String,
    pub password: String,
    pub show: bool,
    pub wrong: bool,
    focused: bool,
}

impl PasswordDialog {
    pub fn new(purpose: PasswordPurpose, archive_name: String, wrong: bool) -> Self {
        PasswordDialog {
            purpose,
            archive_name,
            password: String::new(),
            show: false,
            wrong,
            focused: false,
        }
    }

    pub fn show(&mut self, ctx: &egui::Context) -> Outcome {
        let mut out = Outcome::None;
        Modal::new(Id::unique("dlg-password")).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading(tr!("🔒 Введіть пароль", "🔒 Enter Password"));
            ui.label(trf!("Архів «{}» зашифровано.", "The archive \"{}\" is encrypted.", self.archive_name));
            if self.wrong {
                ui.colored_label(ui.visuals().error_fg_color, tr!("Невірний пароль, спробуйте ще раз.", "Wrong password. Please try again."));
            }
            ui.add_space(4.0);
            let r = password_field(ui, &mut self.password, self.show, tr!("пароль", "password"));
            if !self.focused {
                r.request_focus();
                self.focused = true;
            }
            ui.checkbox(&mut self.show, tr!("Показати пароль", "Show password"));
            out = ok_cancel(ui, "OK", !self.password.is_empty());
            if r.lost_focus() && enter_pressed(ui) && !self.password.is_empty() {
                out = Outcome::Ok;
            }
            if esc_pressed(ui) {
                out = Outcome::Cancel;
            }
        });
        out
    }
}

// ---------------------------------------------------------------------------

/// Single-line text input dialog (rename, new folder).
pub struct InputDialog {
    pub title: String,
    pub label: String,
    pub value: String,
    pub target: Option<RowTarget>,
    focused: bool,
}

impl InputDialog {
    pub fn new(title: &str, label: &str, value: String, target: Option<RowTarget>) -> Self {
        InputDialog {
            title: title.into(),
            label: label.into(),
            value,
            target,
            focused: false,
        }
    }

    fn valid(&self) -> bool {
        let v = self.value.trim();
        !v.is_empty() && !v.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
    }

    pub fn show(&mut self, ctx: &egui::Context) -> Outcome {
        let mut out = Outcome::None;
        Modal::new(Id::unique("dlg-input")).show(ctx, |ui| {
            ui.set_width(400.0);
            ui.heading(&self.title);
            ui.label(&self.label);
            let r = ui.add(TextEdit::singleline(&mut self.value).desired_width(380.0));
            if !self.focused {
                r.request_focus();
                self.focused = true;
            }
            if !self.valid() && !self.value.is_empty() {
                ui.colored_label(ui.visuals().warn_fg_color, tr!("Ім'я містить недопустимі символи", "The name contains invalid characters"));
            }
            out = ok_cancel(ui, "OK", self.valid());
            if r.lost_focus() && enter_pressed(ui) && self.valid() {
                out = Outcome::Ok;
            }
            if esc_pressed(ui) {
                out = Outcome::Cancel;
            }
        });
        out
    }
}

// ---------------------------------------------------------------------------

pub struct DeleteDialog {
    pub targets: Vec<RowTarget>,
    pub permanent: bool,
    pub in_archive: bool,
    pub description: String,
}

impl DeleteDialog {
    pub fn show(&mut self, ctx: &egui::Context) -> Outcome {
        let mut out = Outcome::None;
        Modal::new(Id::unique("dlg-delete")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading(tr!("🗑 Видалення", "🗑 Delete"));
            ui.label(&self.description);
            if self.in_archive {
                ui.weak(tr!("Архів буде перезаписано без цих файлів.", "The archive will be rewritten without these files."));
            } else {
                ui.checkbox(&mut self.permanent, tr!("Видалити назавжди (не в кошик)", "Delete permanently (bypass Recycle Bin)"));
            }
            out = ok_cancel(ui, tr!("Видалити", "Delete"), true);
            if esc_pressed(ui) {
                out = Outcome::Cancel;
            }
        });
        out
    }
}

// ---------------------------------------------------------------------------

pub struct CopyDialog {
    pub sources: Vec<PathBuf>,
    pub dest: String,
    pub move_mode: bool,
    pub overwrite: OverwriteMode,
}

impl CopyDialog {
    pub fn show(&mut self, ctx: &egui::Context) -> Outcome {
        let mut out = Outcome::None;
        Modal::new(Id::unique("dlg-copy")).show(ctx, |ui| {
            ui.set_width(500.0);
            ui.heading(if self.move_mode { tr!("Переміщення", "Move") } else { tr!("Копіювання", "Copy") });
            ui.label(trf!(
                "{} {} до:",
                "{} {} to:",
                if self.move_mode { tr!("Перемістити", "Move") } else { tr!("Копіювати", "Copy") },
                format::objects(self.sources.len())
            ));
            ui.horizontal(|ui| {
                ui.add(TextEdit::singleline(&mut self.dest).desired_width(380.0));
                if ui.button(tr!("📂 Огляд…", "📂 Browse…")).clicked()
                    && let Some(p) = browse_folder(&self.dest)
                {
                    self.dest = p.display().to_string();
                }
            });
            egui::ComboBox::from_label(tr!("Якщо файл існує", "If the file exists"))
                .selected_text(self.overwrite.label())
                .show_ui(ui, |ui| {
                    for m in OverwriteMode::ALL {
                        ui.selectable_value(&mut self.overwrite, m, m.label());
                    }
                });
            out = ok_cancel(ui, "OK", !self.dest.trim().is_empty());
            if esc_pressed(ui) {
                out = Outcome::Cancel;
            }
        });
        out
    }
}

// ---------------------------------------------------------------------------

pub struct PropertiesDialog {
    pub title: String,
    pub lines: Vec<(String, String)>,
    /// Local files whose checksums can be computed.
    pub hashable: Vec<PathBuf>,
    pub hashes: Option<Vec<FileHash>>,
    pub hashing: bool,
    pub stats_task: Option<u64>,
    pub stats: Option<DirStats>,
}

impl PropertiesDialog {
    pub fn show(&mut self, ctx: &egui::Context) -> Outcome {
        let mut out = Outcome::None;
        let mut open = true;
        egui::Window::new(format!("ℹ {}", self.title))
            .id(Id::unique("dlg-props"))
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(520.0)
            .show(ctx, |ui| {
                egui::Grid::new("props").num_columns(2).striped(true).spacing([12.0, 4.0]).show(ui, |ui| {
                    for (k, v) in &self.lines {
                        ui.label(RichText::new(k).strong());
                        ui.label(v);
                        ui.end_row();
                    }
                    if let Some(st) = &self.stats {
                        ui.label(RichText::new(tr!("Вміст", "Contents")).strong());
                        ui.label(trf!(
                            "{} файлів, {} папок, {} ({} байт)",
                            "{} files, {} folders, {} ({} bytes)",
                            st.files,
                            st.dirs.saturating_sub(1),
                            format::bytes_human(st.bytes),
                            format::bytes_exact(st.bytes)
                        ));
                        ui.end_row();
                    } else if self.stats_task.is_some() {
                        ui.label(RichText::new(tr!("Вміст", "Contents")).strong());
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(tr!("підрахунок…", "counting…"));
                        });
                        ui.end_row();
                    }
                });
                if !self.hashable.is_empty() {
                    ui.add_space(8.0);
                    match &self.hashes {
                        None => {
                            ui.add_enabled_ui(!self.hashing, |ui| {
                                if ui.button(tr!("# Обчислити CRC32 і SHA-256", "# Compute CRC32 and SHA-256")).clicked() {
                                    out = Outcome::Hash;
                                }
                            });
                            if self.hashing {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(tr!("обчислення…", "computing…"));
                                });
                            }
                        }
                        Some(hashes) => {
                            egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                                for h in hashes {
                                    ui.label(RichText::new(
                                        h.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                                    ).strong());
                                    ui.monospace(trf!("Розмір:  {} байт", "Size:    {} bytes", format::bytes_exact(h.size)));
                                    ui.monospace(format!("CRC32:   {:08X}", h.crc32));
                                    ui.monospace(format!("SHA-256: {}", h.sha256));
                                    ui.add_space(4.0);
                                }
                            });
                            if ui.button(tr!("📋 Копіювати в буфер", "📋 Copy to Clipboard")).clicked() {
                                let text: String = hashes
                                    .iter()
                                    .map(|h| format!("{}  {:08X}  {}\n", h.sha256, h.crc32, h.path.display()))
                                    .collect();
                                ui.ctx().copy_text(text);
                            }
                        }
                    }
                }
                ui.add_space(6.0);
                if ui.button(tr!("Закрити", "Close")).clicked() {
                    out = Outcome::Cancel;
                }
            });
        if !open {
            out = Outcome::Cancel;
        }
        out
    }
}

// ---------------------------------------------------------------------------

pub fn message(ctx: &egui::Context, id: &str, title: &str, text: &str, is_error: bool) -> bool {
    let mut close = false;
    Modal::new(Id::unique(("msg", id))).show(ctx, |ui| {
        ui.set_max_width(520.0);
        ui.set_min_width(320.0);
        let heading = if is_error {
            RichText::new(format!("⚠ {title}")).color(ui.visuals().error_fg_color)
        } else {
            RichText::new(title)
        };
        ui.heading(heading);
        ui.add_space(4.0);
        egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
            ui.label(text);
        });
        ui.add_space(6.0);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui.add(Button::new("OK").min_size([90.0, 26.0].into())).clicked() {
                close = true;
            }
        });
        if ui.input(|i| i.key_pressed(Key::Escape) || i.key_pressed(Key::Enter)) {
            close = true;
        }
    });
    close
}

// ---------------------------------------------------------------------------

/// Window theme (stored in the settings).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemeChoice {
    #[default]
    System,
    Dark,
    Light,
}

impl ThemeChoice {
    pub const ALL: [ThemeChoice; 3] = [ThemeChoice::System, ThemeChoice::Dark, ThemeChoice::Light];

    pub fn label(self) -> &'static str {
        match self {
            ThemeChoice::System => tr!("Як у системі", "System"),
            ThemeChoice::Dark => tr!("Темна", "Dark"),
            ThemeChoice::Light => tr!("Світла", "Light"),
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            ThemeChoice::System => "system",
            ThemeChoice::Dark => "dark",
            ThemeChoice::Light => "light",
        }
    }

    pub fn from_key(s: &str) -> Option<ThemeChoice> {
        ThemeChoice::ALL.into_iter().find(|t| t.key() == s)
    }

    pub fn preference(self) -> egui::ThemePreference {
        match self {
            ThemeChoice::System => egui::ThemePreference::System,
            ThemeChoice::Dark => egui::ThemePreference::Dark,
            ThemeChoice::Light => egui::ThemePreference::Light,
        }
    }
}

/// "Settings" window: a working copy of the options, applied on OK.
#[derive(Clone, Debug, PartialEq)]
pub struct SettingsDialog {
    pub lang: Lang,
    pub theme: ThemeChoice,
    pub show_tree: bool,
    pub show_hidden: bool,
    pub encoding: NameEncoding,
    pub format: ArchiveFormat,
    pub level: Level,
    pub overwrite: OverwriteMode,
}

impl SettingsDialog {
    pub fn show(&mut self, ctx: &egui::Context) -> Outcome {
        let mut out = Outcome::None;
        let mut open = true;
        egui::Window::new(tr!("⚙ Налаштування", "⚙ Settings"))
            .id(Id::unique("dlg-settings"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(460.0)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.heading(tr!("Інтерфейс", "Interface"));
                egui::Grid::new("settings-ui").num_columns(2).min_col_width(210.0).spacing([16.0, 6.0]).show(ui, |ui| {
                    ui.label(tr!("Мова інтерфейсу:", "Interface language:"));
                    egui::ComboBox::from_id_salt("set-lang")
                        .selected_text(self.lang.native_name())
                        .width(220.0)
                        .show_ui(ui, |ui| {
                            for l in Lang::ALL {
                                ui.selectable_value(&mut self.lang, l, l.native_name());
                            }
                        });
                    ui.end_row();
                    ui.label(tr!("Тема:", "Theme:"));
                    egui::ComboBox::from_id_salt("set-theme")
                        .selected_text(self.theme.label())
                        .width(220.0)
                        .show_ui(ui, |ui| {
                            for t in ThemeChoice::ALL {
                                ui.selectable_value(&mut self.theme, t, t.label());
                            }
                        });
                    ui.end_row();
                });
                ui.checkbox(&mut self.show_tree, tr!("Показувати дерево папок (F9)", "Show folder tree (F9)"));
                ui.checkbox(&mut self.show_hidden, tr!("Показувати приховані файли", "Show hidden files"));

                ui.add_space(8.0);
                ui.heading(tr!("Архіви", "Archives"));
                egui::Grid::new("settings-arc").num_columns(2).min_col_width(210.0).spacing([16.0, 6.0]).show(ui, |ui| {
                    ui.label(tr!("Типовий формат:", "Default format:"));
                    egui::ComboBox::from_id_salt("set-format")
                        .selected_text(self.format.label())
                        .width(220.0)
                        .show_ui(ui, |ui| {
                            for f in ArchiveFormat::CREATABLE {
                                ui.selectable_value(&mut self.format, f, f.label());
                            }
                        });
                    ui.end_row();
                    ui.label(tr!("Типовий рівень стиснення:", "Default compression level:"));
                    egui::ComboBox::from_id_salt("set-level")
                        .selected_text(self.level.label())
                        .width(220.0)
                        .show_ui(ui, |ui| {
                            for l in Level::ALL {
                                ui.selectable_value(&mut self.level, l, l.label());
                            }
                        });
                    ui.end_row();
                    ui.label(tr!("Якщо файл уже існує:", "If a file already exists:"));
                    egui::ComboBox::from_id_salt("set-overwrite")
                        .selected_text(self.overwrite.label())
                        .width(220.0)
                        .show_ui(ui, |ui| {
                            for m in OverwriteMode::ALL {
                                ui.selectable_value(&mut self.overwrite, m, m.label());
                            }
                        });
                    ui.end_row();
                    ui.label(tr!("Кодування імен у старих архівах:", "Name encoding in old archives:"));
                    egui::ComboBox::from_id_salt("set-encoding")
                        .selected_text(self.encoding.label())
                        .width(220.0)
                        .show_ui(ui, |ui| {
                            for e in NameEncoding::ALL {
                                ui.selectable_value(&mut self.encoding, e, e.label());
                            }
                        });
                    ui.end_row();
                });
                out = ok_cancel(ui, "OK", true);
                if ui.input(|i| i.key_pressed(Key::Escape)) {
                    out = Outcome::Cancel;
                }
            });
        if !open {
            out = Outcome::Cancel;
        }
        out
    }
}

// ---------------------------------------------------------------------------

/// "Performance test": runs `core::bench` on a background thread and shows the results.
pub struct BenchDialog {
    threads: u32,
    size_mb: usize,
    level: Level,
    shared: Option<std::sync::Arc<bench::Shared>>,
}

impl BenchDialog {
    const SIZES_MB: [usize; 4] = [4, 8, 32, 64];

    pub fn new() -> Self {
        Self { threads: default_threads(), size_mb: 8, level: Level::Normal, shared: None }
    }

    fn start(&mut self, ctx: &egui::Context) {
        let shared = std::sync::Arc::new(bench::Shared::default());
        let cfg = bench::Config { threads: self.threads, bytes_per_thread: self.size_mb << 20, level: self.level };
        let (s, ctx) = (shared.clone(), ctx.clone());
        std::thread::spawn(move || bench::run(cfg, &s, &|| ctx.request_repaint()));
        self.shared = Some(shared);
    }

    fn stop(&mut self) {
        if let Some(s) = &self.shared {
            s.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    pub fn show(&mut self, ctx: &egui::Context) -> Outcome {
        let mut out = Outcome::None;
        let mut open = true;
        let running = self.shared.as_ref().is_some_and(|s| !s.state.lock().unwrap().finished);
        egui::Window::new(tr!("⏱ Тестування продуктивності", "⏱ Performance test"))
            .id(Id::new("dlg-bench"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(520.0)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.add_enabled_ui(!running, |ui| {
                    egui::Grid::new("bench-cfg").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
                        ui.label(tr!("Кількість потоків:", "Threads:"));
                        egui::ComboBox::from_id_salt("bench-threads")
                            .selected_text(self.threads.to_string())
                            .show_ui(ui, |ui| {
                                for n in 1..=default_threads().max(1) {
                                    ui.selectable_value(&mut self.threads, n, n.to_string());
                                }
                            });
                        ui.end_row();
                        ui.label(tr!("Даних на потік:", "Data per thread:"));
                        egui::ComboBox::from_id_salt("bench-size")
                            .selected_text(format!("{} {}", self.size_mb, tr!("МБ", "MB")))
                            .show_ui(ui, |ui| {
                                for s in Self::SIZES_MB {
                                    ui.selectable_value(&mut self.size_mb, s, format!("{s} {}", tr!("МБ", "MB")));
                                }
                            });
                        ui.end_row();
                        ui.label(tr!("Рівень стиснення:", "Compression level:"));
                        egui::ComboBox::from_id_salt("bench-level")
                            .selected_text(self.level.label())
                            .show_ui(ui, |ui| {
                                for l in Level::ALL {
                                    ui.selectable_value(&mut self.level, l, l.label());
                                }
                            });
                        ui.end_row();
                    });
                });
                ui.add_space(8.0);

                let snap = self.shared.as_ref().map(|s| {
                    let st = s.state.lock().unwrap();
                    (st.rows.clone(), st.current, st.finished, st.error.clone(), st.elapsed)
                });
                if let Some((rows, current, finished, error, elapsed)) = &snap {
                    egui::Grid::new("bench-rows").num_columns(4).striped(true).spacing([16.0, 4.0]).show(ui, |ui| {
                        ui.label(RichText::new(tr!("Кодек", "Codec")).strong());
                        ui.label(RichText::new(tr!("Стиснення", "Compression")).strong());
                        ui.label(RichText::new(tr!("Розпакування", "Decompression")).strong());
                        ui.label(RichText::new(tr!("Коеф.", "Ratio")).strong());
                        ui.end_row();
                        for r in rows {
                            ui.label(bench::codec_label(r.codec));
                            ui.label(format!("{}/{}", format::bytes_human(r.compress_speed as u64), tr!("с", "s")));
                            ui.label(format!("{}/{}", format::bytes_human(r.decompress_speed as u64), tr!("с", "s")));
                            ui.label(format!("{:.1}%", r.ratio * 100.0));
                            ui.end_row();
                        }
                    });
                    if let Some((c, p)) = current {
                        ui.add_space(6.0);
                        let what = match p {
                            bench::Phase::Generate => tr!("Підготовка даних…", "Preparing data…").to_string(),
                            bench::Phase::Compress => {
                                format!("{}: {}", bench::codec_label(*c), tr!("стиснення…", "compressing…"))
                            }
                            bench::Phase::Decompress => {
                                format!("{}: {}", bench::codec_label(*c), tr!("розпакування…", "decompressing…"))
                            }
                        };
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(what);
                        });
                    } else if *finished {
                        ui.add_space(6.0);
                        if let Some(e) = error {
                            ui.colored_label(ui.visuals().error_fg_color, e);
                        } else if rows.len() == bench::CODECS.len() {
                            if let Some(r) = rows.iter().find_map(|r| r.rating) {
                                let g = |v: f64| format!("{:.3} GIPS", v / 1e9);
                                egui::Grid::new("bench-rating").num_columns(2).spacing([16.0, 4.0]).show(ui, |ui| {
                                    ui.label(tr!("Рейтинг стиснення (LZMA):", "Compression rating (LZMA):"));
                                    ui.label(g(r.compress));
                                    ui.end_row();
                                    ui.label(tr!("Рейтинг розпакування (LZMA):", "Decompression rating (LZMA):"));
                                    ui.label(g(r.decompress));
                                    ui.end_row();
                                    ui.label(RichText::new(tr!("Загальний рейтинг:", "Total rating:")).strong());
                                    ui.label(RichText::new(g(r.total())).strong());
                                    ui.end_row();
                                });
                            }
                            ui.label(trf!("Час: {} с", "Time: {} s", elapsed.as_secs()));
                        } else {
                            ui.label(tr!("Перервано.", "Cancelled."));
                        }
                    }
                }

                ui.add_space(6.0);
                ui.separator();
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.add(Button::new(tr!("Закрити", "Close")).min_size([90.0, 26.0].into())).clicked() {
                            out = Outcome::Cancel;
                        }
                        if running {
                            if ui.add(Button::new(tr!("Зупинити", "Stop")).min_size([90.0, 26.0].into())).clicked() {
                                self.stop();
                            }
                        } else if ui
                            .add(Button::new(RichText::new(tr!("Запустити", "Start")).strong()).min_size([90.0, 26.0].into()))
                            .clicked()
                        {
                            self.start(ctx);
                        }
                    });
                });
            });
        if !open {
            out = Outcome::Cancel;
        }
        out
    }
}

impl Drop for BenchDialog {
    fn drop(&mut self) {
        self.stop();
    }
}
