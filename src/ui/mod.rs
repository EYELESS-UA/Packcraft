//! User interface (egui): file manager window in the style of 7-Zip / WinRAR.

mod dialogs;
mod drag_out;
mod fonts;
mod format;
mod progress;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;

use egui::{Align, Button, Color32, Key, Layout, Modifiers, RichText, Sense, Ui, Vec2};
use egui_extras::{Column, TableBuilder};

use crate::core::error::ArchiveError;
use crate::core::names::{NameEncoding, entry_file_name, entry_join, entry_parent, safe_relative_path};
use crate::core::ops::{self, CreateRequest, ExtractRequest, Selection};
use crate::core::{ArchiveFormat, Level, OpenedArchive, ReadOptions, WriteOptions, looks_like_archive, open_archive};
use crate::fs::vfs::Vfs;
use crate::fs::{self as fs_, Location, Row, RowTarget};
use crate::worker::{OverwriteMode, TaskCtx, TaskHandle, TaskKind, TaskOutput, WorkerPool};
use dialogs::{
    AddDialog, CopyDialog, DeleteDialog, ExtractDialog, ExtractSource, InputDialog, Outcome,
    PasswordDialog, PasswordPurpose, PropertiesDialog, SettingsDialog, ThemeChoice,
};
use crate::i18n::{self, Lang};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Col {
    Name,
    Size,
    Packed,
    Kind,
    Modified,
    Attr,
    Crc,
}

impl Col {
    const ALL: [Col; 7] = [Col::Name, Col::Size, Col::Packed, Col::Kind, Col::Modified, Col::Attr, Col::Crc];

    fn title(self) -> &'static str {
        match self {
            Col::Name => tr!("Ім'я", "Name"),
            Col::Size => tr!("Розмір", "Size"),
            Col::Packed => tr!("Стиснутий", "Packed"),
            Col::Kind => tr!("Тип", "Type"),
            Col::Modified => tr!("Змінено", "Modified"),
            Col::Attr => tr!("Атрибути", "Attributes"),
            Col::Crc => "CRC32",
        }
    }
}

/// User commands (toolbar, menu, hotkeys, context menu).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cmd {
    Add,
    Extract,
    ExtractHere,
    Test,
    Copy,
    Move,
    Delete { permanent: bool },
    Rename,
    NewFolder,
    Properties,
    Open,
    OpenArchiveDialog,
    Up,
    Back,
    Forward,
    Refresh,
    SelectAll,
    SelectNone,
    InvertSelection,
    ToggleTree,
    Settings,
    Benchmark,
    About,
}

enum Dialog {
    Add(AddDialog),
    Extract(ExtractDialog),
    Password(PasswordDialog),
    Rename(InputDialog),
    NewFolder(InputDialog),
    Delete(DeleteDialog),
    Copy(CopyDialog),
    Props(PropertiesDialog),
    Settings(SettingsDialog),
    Bench(dialogs::BenchDialog),
    About,
}

/// What to do when a task finishes.
enum OnDone {
    Nothing,
    RefreshDir,
    ReloadArchive,
    Listing { path: PathBuf, inner: String, push_history: bool, had_password: bool },
    ArchiveOp(PasswordPurpose),
    Hashes,
    Stats,
}

struct ArchiveView {
    opened: OpenedArchive,
    vfs: Vfs,
}

struct Settings {
    lang: Lang,
    theme: ThemeChoice,
    show_tree: bool,
    show_hidden: bool,
    encoding: NameEncoding,
    format: ArchiveFormat,
    level: Level,
    overwrite: OverwriteMode,
    last_dir: Option<PathBuf>,
}

impl Settings {
    fn load(storage: Option<&dyn eframe::Storage>) -> Self {
        let get = |k: &str| storage.and_then(|s| s.get_string(k));
        Settings {
            lang: get("lang").and_then(|v| Lang::from_key(&v)).unwrap_or_default(),
            theme: get("theme").and_then(|v| ThemeChoice::from_key(&v)).unwrap_or_default(),
            show_tree: get("show_tree").map(|v| v == "1").unwrap_or(true),
            show_hidden: get("show_hidden").map(|v| v == "1").unwrap_or(false),
            encoding: get("encoding").map(|v| NameEncoding::from_key(&v)).unwrap_or_default(),
            format: get("format").and_then(|v| ArchiveFormat::from_key(&v)).unwrap_or(ArchiveFormat::SevenZ),
            level: get("level").and_then(|v| Level::from_key(&v)).unwrap_or(Level::Normal),
            overwrite: get("overwrite").and_then(|v| OverwriteMode::from_key(&v)).unwrap_or_default(),
            last_dir: get("last_dir").map(PathBuf::from).filter(|p| p.is_dir()),
        }
    }
}

pub struct PackCraftApp {
    loc: Location,
    back: Vec<Location>,
    fwd: Vec<Location>,
    rows: Vec<Row>,
    order: Vec<usize>,
    selected: HashSet<usize>,
    cursor: Option<usize>,
    anchor: Option<usize>,
    scroll_to_cursor: bool,
    sort: (Col, bool),
    address: String,
    archive: Option<ArchiveView>,
    workers: WorkerPool,
    tasks: Vec<TaskHandle>,
    on_done: HashMap<u64, OnDone>,
    dialog: Option<Dialog>,
    messages: VecDeque<(String, String, bool)>,
    settings: Settings,
    tree_cache: HashMap<PathBuf, Vec<(String, PathBuf)>>,
    /// Scroll the folder tree to the current folder once after navigation.
    tree_scroll_to_current: bool,
    /// Name to put the cursor on after the next listing.
    focus_name: Option<String>,
    type_ahead: (String, f64),
    list_error: Option<String>,
    /// Files dragged out of the current folder: refresh once the target has moved them
    /// (Explorer finishes a move after the drag returns), or at the deadline.
    drag_refresh: Option<(Vec<PathBuf>, f64)>,
    egui_ctx: egui::Context,
}

fn open_with_system(path: &Path) {
    #[cfg(windows)]
    let r = std::process::Command::new("explorer").arg(path).spawn();
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg(path).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let r = std::process::Command::new("xdg-open").arg(path).spawn();
    let _ = r;
}

fn home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

fn window_title() -> String {
    tr!("PackCraft — архіватор", "PackCraft — archiver").to_owned()
}

/// Root of the temporary folders used for dragging archive entries out.
fn drag_temp_root() -> PathBuf {
    std::env::temp_dir().join("packcraft-drag")
}

fn drag_temp_dir() -> Result<PathBuf, String> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let dir = drag_temp_root().join(format!("{}-{stamp}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| trf!("Не вдалося створити {}: {e}", "Cannot create {}: {e}", dir.display()))?;
    Ok(dir)
}

/// Remove drag-out folders left by earlier sessions (older than an hour).
fn cleanup_drag_temp() {
    let Ok(dir) = std::fs::read_dir(drag_temp_root()) else { return };
    let limit = Duration::from_secs(3600);
    for e in dir.flatten() {
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > limit);
        if old {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

impl PackCraftApp {
    pub fn new(cc: &eframe::CreationContext<'_>, action: Option<crate::shell::StartAction>) -> Self {
        fonts::install(&cc.egui_ctx);
        cc.egui_ctx.global_style_mut(|s| {
            s.interaction.selectable_labels = false;
            s.spacing.button_padding = Vec2::new(6.0, 3.0);
        });
        let settings = Settings::load(cc.storage);
        i18n::set_lang(settings.lang);
        cc.egui_ctx.set_theme(settings.theme.preference());
        cc.egui_ctx.send_viewport_cmd(egui::ViewportCommand::Title(window_title()));
        let _ = std::thread::Builder::new().name("packcraft-cleanup".into()).spawn(cleanup_drag_temp);
        let mut app = PackCraftApp {
            loc: Location::Drives,
            back: Vec::new(),
            fwd: Vec::new(),
            rows: Vec::new(),
            order: Vec::new(),
            selected: HashSet::new(),
            cursor: None,
            anchor: None,
            scroll_to_cursor: false,
            sort: (Col::Name, true),
            address: String::new(),
            archive: None,
            workers: WorkerPool::new(cc.egui_ctx.clone()),
            tasks: Vec::new(),
            on_done: HashMap::new(),
            dialog: None,
            messages: VecDeque::new(),
            tree_cache: HashMap::new(),
            tree_scroll_to_current: false,
            focus_name: None,
            type_ahead: (String::new(), 0.0),
            list_error: None,
            drag_refresh: None,
            egui_ctx: cc.egui_ctx.clone(),
            settings,
        };
        use crate::shell::StartAction;
        let (start, pending) = match action {
            Some(StartAction::Open(p)) => (Some(p), None),
            Some(a) => {
                let first = match &a {
                    StartAction::Add(v) | StartAction::Extract(v, _) => v.first().and_then(|p| p.parent()).map(Path::to_path_buf),
                    StartAction::Open(_) => None,
                };
                (first, Some(a))
            }
            None => (None, None),
        };
        let initial = match start {
            Some(p) if p.is_dir() => Location::Dir(p),
            Some(p) if p.is_file() => Location::Archive { file: p, inner: String::new() },
            Some(p) => Location::parse(&p.display().to_string()).unwrap_or(Location::Dir(home_dir())),
            None => Location::Dir(app.settings.last_dir.clone().unwrap_or_else(home_dir)),
        };
        app.navigate(initial, false);
        match pending {
            Some(StartAction::Add(inputs)) => app.cmd_add(inputs),
            Some(StartAction::Extract(files, subfolder)) => {
                let base = files.first().and_then(|p| p.parent()).map(Path::to_path_buf).unwrap_or_else(home_dir);
                let mut d = ExtractDialog::new(ExtractSource::Files(files), &base, app.settings.overwrite);
                d.subfolder = subfolder;
                if !d.needs_password {
                    app.start_extract(d);
                } else {
                    app.dialog = Some(Dialog::Extract(d));
                }
            }
            _ => {}
        }
        app
    }

    // ------------------------------------------------------------------ errors

    fn error(&mut self, text: impl Into<String>) {
        self.messages.push_back((tr!("Помилка", "Error").into(), text.into(), true));
    }

    fn info(&mut self, title: impl Into<String>, text: impl Into<String>) {
        self.messages.push_back((title.into(), text.into(), false));
    }

    // -------------------------------------------------------------- navigation

    fn in_archive(&self) -> bool {
        matches!(self.loc, Location::Archive { .. })
    }

    fn current_dir(&self) -> Option<PathBuf> {
        match &self.loc {
            Location::Dir(p) => Some(p.clone()),
            Location::Archive { file, .. } => file.parent().map(Path::to_path_buf),
            Location::Drives => None,
        }
    }

    fn read_options(&self, password: Option<String>) -> ReadOptions {
        ReadOptions {
            password,
            encoding: self.settings.encoding,
        }
    }

    /// Navigate to `loc`. Archives that are not loaded yet are listed in the background.
    fn navigate(&mut self, loc: Location, push_history: bool) {
        let rows = match &loc {
            Location::Drives => Ok(fs_::list_drives()),
            Location::Dir(p) => fs_::list_dir(p, self.settings.show_hidden),
            Location::Archive { file, inner } => {
                let loaded = self.archive.as_ref().is_some_and(|a| a.opened.source.path == *file);
                if !loaded {
                    self.start_listing(file.clone(), inner.clone(), push_history, None);
                    return;
                }
                let view = self.archive.as_ref().map(|a| (&a.vfs, &a.opened.info.entries));
                match view {
                    Some((vfs, entries)) => {
                        let inner = if vfs.has_dir(inner) { inner.clone() } else { String::new() };
                        let rows = vfs.rows(&inner, entries);
                        return self.set_location(Location::Archive { file: file.clone(), inner }, rows, push_history);
                    }
                    None => Ok(Vec::new()),
                }
            }
        };
        match rows {
            Ok(rows) => self.set_location(loc, rows, push_history),
            Err(e) => self.error(e.to_string()),
        }
    }

    fn set_location(&mut self, loc: Location, mut rows: Vec<Row>, push_history: bool) {
        let came_from = match (&self.loc, &loc) {
            (old, new) if old.parent().as_ref() == Some(new) => match old {
                Location::Dir(p) => p.file_name().map(|n| n.to_string_lossy().into_owned()).or_else(|| Some(p.display().to_string())),
                Location::Archive { file, inner } if inner.is_empty() => file.file_name().map(|n| n.to_string_lossy().into_owned()),
                Location::Archive { inner, .. } => Some(entry_file_name(inner).to_owned()),
                Location::Drives => None,
            },
            _ => None,
        };
        if push_history && loc != self.loc {
            self.back.push(self.loc.clone());
            self.fwd.clear();
        }
        if loc.parent().is_some() {
            rows.insert(0, Row::parent());
        }
        if let Location::Dir(p) = &loc {
            self.settings.last_dir = Some(p.clone());
        }
        self.loc = loc;
        self.address = self.loc.display();
        self.rows = rows;
        self.list_error = None;
        self.selected.clear();
        self.apply_sort();
        let focus = self.focus_name.take().or(came_from);
        self.cursor = focus
            .and_then(|name| self.order.iter().position(|&i| self.rows[i].name == name))
            .or(if self.order.is_empty() { None } else { Some(0) });
        self.anchor = self.cursor;
        self.scroll_to_cursor = true;
        self.tree_scroll_to_current = true;
    }

    fn start_listing(&mut self, path: PathBuf, inner: String, push_history: bool, password: Option<String>) {
        let read = self.read_options(password.clone());
        let p = path.clone();
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let task = self.workers.spawn(TaskKind::List, trf!("Відкриття {name}", "Opening {name}"), move |ctx| {
            ctx.progress.set_phase(tr!("Читання архіву", "Reading archive"));
            ctx.progress.set_current(p.display().to_string(), 0);
            open_archive(&p, read).map(|a| TaskOutput::Listed(Box::new(a)))
        });
        self.on_done.insert(
            task.id,
            OnDone::Listing { path, inner, push_history, had_password: password.is_some() },
        );
        self.tasks.push(task);
    }

    fn refresh(&mut self) {
        let focus = self.cursor_row().map(|r| r.name.clone());
        match self.loc.clone() {
            Location::Archive { file, inner } => {
                let password = self.archive.as_ref().and_then(|a| a.opened.read.password.clone());
                self.focus_name = focus;
                self.start_listing(file, inner, false, password);
            }
            loc => {
                self.focus_name = focus;
                self.navigate(loc, false);
            }
        }
        self.tree_cache.clear();
    }

    fn go_up(&mut self) {
        if let Some(p) = self.loc.parent() {
            self.navigate(p, true);
        }
    }

    fn go_back(&mut self) {
        if let Some(loc) = self.back.pop() {
            let cur = self.loc.clone();
            self.navigate(loc, false);
            self.fwd.push(cur);
        }
    }

    fn go_forward(&mut self) {
        if let Some(loc) = self.fwd.pop() {
            let cur = self.loc.clone();
            self.navigate(loc, false);
            self.back.push(cur);
        }
    }

    // ------------------------------------------------------------ selection

    fn apply_sort(&mut self) {
        let (col, asc) = self.sort;
        let rows = &self.rows;
        let mut order: Vec<usize> = (0..rows.len()).collect();
        order.sort_by(|&a, &b| {
            let (ra, rb) = (&rows[a], &rows[b]);
            // ".." first, then folders, then files.
            rb.is_parent()
                .cmp(&ra.is_parent())
                .then(rb.is_dir.cmp(&ra.is_dir))
                .then_with(|| {
                    let o = match col {
                        Col::Name => natural_cmp(&ra.name, &rb.name),
                        Col::Size => ra.size.cmp(&rb.size),
                        Col::Packed => ra.packed.cmp(&rb.packed),
                        Col::Kind => ra.kind.cmp(&rb.kind),
                        Col::Modified => ra.modified.cmp(&rb.modified),
                        Col::Attr => ra.attributes.cmp(&rb.attributes),
                        Col::Crc => ra.crc32.cmp(&rb.crc32),
                    }
                    .then_with(|| natural_cmp(&ra.name, &rb.name));
                    if asc { o } else { o.reverse() }
                })
        });
        // Keep the cursor on the same row.
        let cursor_idx = self.cursor.and_then(|c| self.order.get(c).copied());
        self.order = order;
        self.cursor = cursor_idx.and_then(|i| self.order.iter().position(|&x| x == i));
        self.anchor = self.cursor;
    }

    fn cursor_row(&self) -> Option<&Row> {
        self.cursor.and_then(|c| self.order.get(c)).map(|&i| &self.rows[i])
    }

    /// Selected rows in display order; falls back to the cursor row.
    fn effective_selection(&self) -> Vec<&Row> {
        let sel: Vec<&Row> = self
            .order
            .iter()
            .filter(|i| self.selected.contains(i))
            .map(|&i| &self.rows[i])
            .filter(|r| !r.is_parent())
            .collect();
        if !sel.is_empty() {
            return sel;
        }
        self.cursor_row().filter(|r| !r.is_parent()).into_iter().collect()
    }

    fn selected_fs_paths(&self) -> Vec<PathBuf> {
        self.effective_selection()
            .into_iter()
            .filter_map(|r| match &r.target {
                RowTarget::Fs(p) => Some(p.clone()),
                _ => None,
            })
            .collect()
    }

    fn selected_entries(&self) -> Vec<String> {
        self.effective_selection()
            .into_iter()
            .filter_map(|r| match &r.target {
                RowTarget::Entry(p) => Some(p.clone()),
                _ => None,
            })
            .collect()
    }

    fn select_single(&mut self, pos: usize) {
        self.selected.clear();
        if let Some(&i) = self.order.get(pos) {
            self.selected.insert(i);
        }
        self.cursor = Some(pos);
        self.anchor = Some(pos);
    }

    fn select_range(&mut self, from: usize, to: usize, add: bool) {
        if !add {
            self.selected.clear();
        }
        let (a, b) = if from <= to { (from, to) } else { (to, from) };
        for pos in a..=b.min(self.order.len().saturating_sub(1)) {
            self.selected.insert(self.order[pos]);
        }
    }

    fn click_row(&mut self, pos: usize, m: Modifiers) {
        if m.command {
            if let Some(&i) = self.order.get(pos)
                && !self.selected.remove(&i)
            {
                self.selected.insert(i);
            }
            self.cursor = Some(pos);
            self.anchor = Some(pos);
        } else if m.shift {
            let anchor = self.anchor.unwrap_or(pos);
            self.select_range(anchor, pos, false);
            self.cursor = Some(pos);
        } else {
            self.select_single(pos);
        }
    }

    fn move_cursor(&mut self, delta: isize, shift: bool) {
        if self.order.is_empty() {
            return;
        }
        let max = self.order.len() as isize - 1;
        let cur = self.cursor.map(|c| c as isize).unwrap_or(-1);
        let new = (cur + delta).clamp(0, max) as usize;
        if shift {
            let anchor = self.anchor.unwrap_or(new);
            self.select_range(anchor, new, false);
            self.cursor = Some(new);
        } else {
            self.select_single(new);
        }
        self.scroll_to_cursor = true;
    }

    // ------------------------------------------------------------ opening

    fn open_row(&mut self, idx: usize) {
        let Some(row) = self.rows.get(idx).cloned() else { return };
        match row.target {
            RowTarget::Parent => self.go_up(),
            RowTarget::Drive(p) => self.navigate(Location::Dir(p), true),
            RowTarget::Fs(p) => {
                if row.is_dir {
                    self.navigate(Location::Dir(p), true);
                } else if looks_like_archive(&p) {
                    self.navigate(Location::Archive { file: p, inner: String::new() }, true);
                } else {
                    open_with_system(&p);
                }
            }
            RowTarget::Entry(path) => {
                if row.is_dir {
                    if let Location::Archive { file, .. } = &self.loc {
                        let file = file.clone();
                        self.navigate(Location::Archive { file, inner: path }, true);
                    }
                } else {
                    self.archive_op(PasswordPurpose::Preview(path));
                }
            }
        }
    }

    fn open_cursor(&mut self) {
        if let Some(&idx) = self.cursor.and_then(|c| self.order.get(c)) {
            self.open_row(idx);
        }
    }

    // ------------------------------------------------------------ tasks

    fn spawn<F>(&mut self, kind: TaskKind, title: impl Into<String>, on_done: OnDone, job: F) -> u64
    where
        F: FnOnce(&crate::worker::TaskCtx) -> Result<TaskOutput, ArchiveError> + Send + 'static,
    {
        let task = self.workers.spawn(kind, title, job);
        let id = task.id;
        self.on_done.insert(id, on_done);
        self.tasks.push(task);
        id
    }

    fn poll_tasks(&mut self) {
        let mut finished = Vec::new();
        for t in &mut self.tasks {
            while let Ok(ev) = t.events.try_recv() {
                match ev {
                    crate::worker::TaskEvent::Ask(q, tx) => t.pending = Some((q, tx)),
                    crate::worker::TaskEvent::Finished(r) => finished.push((t.id, r)),
                }
            }
        }
        for (id, result) in finished {
            self.tasks.retain(|t| t.id != id);
            let on = self.on_done.remove(&id).unwrap_or(OnDone::Nothing);
            self.task_finished(on, result);
        }
    }

    fn task_finished(&mut self, on: OnDone, result: Result<TaskOutput, ArchiveError>) {
        match (on, result) {
            (OnDone::Listing { path, inner, push_history, had_password }, Ok(TaskOutput::Listed(a))) => {
                let _ = had_password;
                let vfs = Vfs::build(&a.info.entries);
                self.archive = Some(ArchiveView { opened: *a, vfs });
                self.navigate(Location::Archive { file: path, inner }, push_history);
            }
            (
                OnDone::Listing { path, inner, push_history, had_password },
                Err(e @ (ArchiveError::PasswordRequired | ArchiveError::WrongPassword)),
            ) => {
                let wrong = had_password || matches!(e, ArchiveError::WrongPassword);
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                self.dialog = Some(Dialog::Password(PasswordDialog::new(
                    PasswordPurpose::Open { path, inner, push_history },
                    name,
                    wrong,
                )));
            }
            (OnDone::Listing { path, .. }, Err(e)) => {
                if self.archive.as_ref().is_some_and(|a| a.opened.source.path == path) {
                    self.archive = None;
                    if self.in_archive() {
                        if let Some(parent) = path.parent() {
                            self.navigate(Location::Dir(parent.to_path_buf()), false);
                        }
                    }
                }
                self.error(trf!("Не вдалося відкрити {}:\n{e}", "Cannot open {}:\n{e}", path.display()));
            }
            (OnDone::ArchiveOp(purpose), Err(e @ (ArchiveError::PasswordRequired | ArchiveError::WrongPassword))) => {
                let wrong = matches!(e, ArchiveError::WrongPassword);
                if let Some(a) = &mut self.archive {
                    a.opened.read.password = None;
                }
                let name = self.archive_name();
                self.dialog = Some(Dialog::Password(PasswordDialog::new(purpose, name, wrong)));
            }
            (_, Err(ArchiveError::Cancelled)) => {
                self.refresh_after_change();
            }
            (on, Err(e)) => {
                self.error(e.to_string());
                if matches!(on, OnDone::RefreshDir | OnDone::ReloadArchive | OnDone::ArchiveOp(_)) {
                    self.refresh_after_change();
                }
            }
            (_, Ok(TaskOutput::OpenFile(p))) => {
                if looks_like_archive(&p) {
                    self.navigate(Location::Archive { file: p, inner: String::new() }, true);
                } else {
                    open_with_system(&p);
                }
            }
            (OnDone::Hashes, Ok(TaskOutput::Hashes(h))) => {
                if let Some(Dialog::Props(d)) = &mut self.dialog {
                    d.hashes = Some(h);
                    d.hashing = false;
                }
            }
            (OnDone::Stats, Ok(TaskOutput::DirStats(s))) => {
                if let Some(Dialog::Props(d)) = &mut self.dialog {
                    d.stats = Some(s);
                    d.stats_task = None;
                }
            }
            (on, Ok(TaskOutput::Done { message })) => {
                if let Some(m) = message {
                    self.info(tr!("Готово", "Done"), m);
                }
                match on {
                    OnDone::RefreshDir => self.refresh_after_change(),
                    OnDone::ReloadArchive => self.refresh_after_change(),
                    OnDone::ArchiveOp(PasswordPurpose::Delete(_) | PasswordPurpose::Rename { .. }) => {
                        self.refresh_after_change()
                    }
                    _ => {}
                }
            }
            (_, Ok(_)) => {}
        }
    }

    /// Reload the current view after something changed on disk.
    fn refresh_after_change(&mut self) {
        if matches!(self.loc, Location::Dir(_)) || self.in_archive() {
            self.refresh();
        }
    }

    fn archive_name(&self) -> String {
        self.archive
            .as_ref()
            .map(|a| a.opened.source.logical_name())
            .unwrap_or_default()
    }

    /// Run an operation on the open archive, asking for a password first if needed.
    fn archive_op(&mut self, purpose: PasswordPurpose) {
        let Some(view) = &self.archive else { return };
        let needs_pw = view.opened.info.has_encrypted && view.opened.read.password.is_none();
        if needs_pw && !matches!(purpose, PasswordPurpose::Open { .. }) {
            let name = self.archive_name();
            self.dialog = Some(Dialog::Password(PasswordDialog::new(purpose, name, false)));
            return;
        }
        let opened = view.opened.clone();
        let name = opened.source.logical_name();
        match purpose.clone() {
            PasswordPurpose::Open { path, inner, push_history } => {
                self.start_listing(path, inner, push_history, opened.read.password.clone());
            }
            PasswordPurpose::Test(sel) => {
                self.spawn(TaskKind::Test, trf!("Тестування {name}", "Testing {name}"), OnDone::ArchiveOp(purpose), move |ctx| {
                    let r = ops::test(&opened, sel.as_ref(), ctx)?;
                    Ok(TaskOutput::Done { message: Some(test_report_text(&name, &r)) })
                });
            }
            PasswordPurpose::Preview(entry) => {
                self.spawn(TaskKind::Preview, trf!("Видобування {}", "Extracting {}", entry_file_name(&entry)), OnDone::ArchiveOp(purpose), move |ctx| {
                    ops::extract_to_temp(&opened, &entry, ctx).map(TaskOutput::OpenFile)
                });
            }
            PasswordPurpose::Delete(sel) => {
                self.spawn(TaskKind::Create, trf!("Видалення з {name}", "Deleting from {name}"), OnDone::ArchiveOp(purpose), move |ctx| {
                    ops::delete_entries(&opened, &sel, ctx)?;
                    Ok(TaskOutput::Done { message: None })
                });
            }
            PasswordPurpose::Rename { from, to } => {
                self.focus_name = Some(entry_file_name(&to).to_owned());
                self.spawn(TaskKind::Create, trf!("Перейменування в {name}", "Renaming in {name}"), OnDone::ArchiveOp(purpose), move |ctx| {
                    ops::rename_entry(&opened, &from, &to, ctx)?;
                    Ok(TaskOutput::Done { message: None })
                });
            }
        }
    }

    // ------------------------------------------------------------ commands

    fn can(&self, cmd: Cmd) -> bool {
        let sel = self.effective_selection();
        let has_sel = !sel.is_empty();
        let in_archive = self.in_archive();
        let in_dir = matches!(self.loc, Location::Dir(_));
        let writable = self
            .archive
            .as_ref()
            .is_some_and(|a| a.opened.info.format.can_write() && a.opened.info.format.is_multi_file() && !a.opened.source.is_multivolume());
        match cmd {
            Cmd::Add => in_dir || (in_archive && writable),
            Cmd::Extract | Cmd::ExtractHere | Cmd::Test => {
                in_archive || (in_dir && sel.iter().any(|r| r.is_archive()))
            }
            Cmd::Copy => has_sel && (in_dir || in_archive),
            Cmd::Move => has_sel && in_dir,
            Cmd::Delete { .. } => has_sel && (in_dir || (in_archive && writable)),
            Cmd::Rename => sel.len() == 1 && (in_dir || (in_archive && writable)),
            Cmd::NewFolder => in_dir,
            Cmd::Up => self.loc.parent().is_some(),
            Cmd::Back => !self.back.is_empty(),
            Cmd::Forward => !self.fwd.is_empty(),
            _ => true,
        }
    }

    fn run(&mut self, cmd: Cmd) {
        if !self.can(cmd) {
            return;
        }
        match cmd {
            Cmd::Add => self.cmd_add(Vec::new()),
            Cmd::Extract => self.cmd_extract(false),
            Cmd::ExtractHere => self.cmd_extract(true),
            Cmd::Test => self.cmd_test(),
            Cmd::Copy => self.cmd_copy(false),
            Cmd::Move => self.cmd_copy(true),
            Cmd::Delete { permanent } => self.cmd_delete(permanent),
            Cmd::Rename => self.cmd_rename(),
            Cmd::NewFolder => {
                self.dialog = Some(Dialog::NewFolder(InputDialog::new(
                    tr!("Нова папка", "New Folder"),
                    tr!("Ім'я папки:", "Folder name:"),
                    tr!("Нова папка", "New Folder").into(),
                    None,
                )));
            }
            Cmd::Properties => self.cmd_properties(),
            Cmd::Open => self.open_cursor(),
            Cmd::OpenArchiveDialog => {
                let mut d = rfd::FileDialog::new().add_filter(
                    tr!("Архіви", "Archives"),
                    &["7z", "zip", "tar", "gz", "tgz", "bz2", "xz", "zst", "001", "rar"],
                );
                if let Some(dir) = self.current_dir() {
                    d = d.set_directory(dir);
                }
                if let Some(p) = d.pick_file() {
                    self.navigate(Location::Archive { file: p, inner: String::new() }, true);
                }
            }
            Cmd::Up => self.go_up(),
            Cmd::Back => self.go_back(),
            Cmd::Forward => self.go_forward(),
            Cmd::Refresh => self.refresh(),
            Cmd::SelectAll => {
                self.selected = self
                    .order
                    .iter()
                    .copied()
                    .filter(|&i| !self.rows[i].is_parent())
                    .collect();
            }
            Cmd::SelectNone => self.selected.clear(),
            Cmd::InvertSelection => {
                self.selected = self
                    .order
                    .iter()
                    .copied()
                    .filter(|&i| !self.rows[i].is_parent() && !self.selected.contains(&i))
                    .collect();
            }
            Cmd::ToggleTree => self.settings.show_tree = !self.settings.show_tree,
            Cmd::Settings => {
                let s = &self.settings;
                self.dialog = Some(Dialog::Settings(SettingsDialog {
                    lang: s.lang,
                    theme: s.theme,
                    show_tree: s.show_tree,
                    show_hidden: s.show_hidden,
                    encoding: s.encoding,
                    format: s.format,
                    level: s.level,
                    overwrite: s.overwrite,
                }));
            }
            Cmd::Benchmark => self.dialog = Some(Dialog::Bench(dialogs::BenchDialog::new())),
            Cmd::About => self.dialog = Some(Dialog::About),
        }
    }

    fn cmd_add(&mut self, mut inputs: Vec<PathBuf>) {
        if let (Location::Archive { inner, .. }, Some(view)) = (&self.loc, &self.archive) {
            if inputs.is_empty() {
                let mut d = rfd::FileDialog::new().set_title(tr!("Файли для додавання до архіву", "Files to add to archive"));
                if let Some(dir) = self.current_dir() {
                    d = d.set_directory(dir);
                }
                inputs = d.pick_files().unwrap_or_default();
            }
            if inputs.is_empty() {
                return;
            }
            let d = AddDialog::for_open_archive(inputs, view.opened.clone(), inner.clone());
            self.dialog = Some(Dialog::Add(d));
            return;
        }
        let Some(dir) = self.current_dir() else { return };
        if inputs.is_empty() {
            inputs = self.selected_fs_paths();
        }
        if inputs.is_empty() {
            let d = rfd::FileDialog::new().set_directory(&dir).set_title(tr!("Файли для архівації", "Files to archive"));
            inputs = d.pick_files().unwrap_or_default();
        }
        if inputs.is_empty() {
            return;
        }
        let out_dir = inputs
            .first()
            .and_then(|p| p.parent())
            .map(Path::to_path_buf)
            .unwrap_or(dir);
        self.dialog = Some(Dialog::Add(AddDialog::new(inputs, &out_dir, self.settings.format, self.settings.level)));
    }

    fn cmd_extract(&mut self, here: bool) {
        let source = if let (Location::Archive { inner, .. }, Some(view)) = (&self.loc, &self.archive) {
            let entries = self.selected_entries();
            let explicit = self.selected.iter().any(|&i| !self.rows[i].is_parent());
            let count = entries.len();
            ExtractSource::Open {
                archive: view.opened.clone(),
                selection: (explicit && !entries.is_empty()).then(|| Selection::new(entries)),
                selected_count: count,
                strip_prefix: inner.clone(),
            }
        } else {
            let files: Vec<PathBuf> = self
                .effective_selection()
                .into_iter()
                .filter(|r| r.is_archive())
                .filter_map(|r| match &r.target {
                    RowTarget::Fs(p) => Some(p.clone()),
                    _ => None,
                })
                .collect();
            if files.is_empty() {
                return;
            }
            ExtractSource::Files(files)
        };
        let base = self.current_dir().unwrap_or_else(home_dir);
        let dialog = ExtractDialog::new(source, &base, self.settings.overwrite);
        if here && !dialog.needs_password {
            self.start_extract(dialog);
        } else {
            self.dialog = Some(Dialog::Extract(dialog));
        }
    }

    fn start_extract(&mut self, d: ExtractDialog) {
        self.settings.overwrite = d.overwrite;
        let password = (!d.password.is_empty()).then(|| d.password.clone());
        let refresh = if matches!(self.loc, Location::Dir(_)) { OnDone::RefreshDir } else { OnDone::Nothing };
        match d.source.clone() {
            ExtractSource::Open { mut archive, selection, strip_prefix, .. } => {
                if password.is_some() {
                    archive.read.password = password.clone();
                    if let Some(v) = &mut self.archive {
                        v.opened.read.password = password;
                    }
                }
                let req = ExtractRequest {
                    archive,
                    dest: d.destination(),
                    selection: if d.only_selected { selection } else { None },
                    strip_prefix,
                    keep_paths: d.keep_paths,
                    overwrite: d.overwrite,
                };
                let title = trf!("Видобування з {}", "Extracting from {}", req.archive.source.logical_name());
                self.spawn(TaskKind::Extract, title, refresh, move |ctx| {
                    let st = ops::extract(&req, ctx)?;
                    let message = (st.skipped > 0).then(|| {
                        trf!("Видобуто файлів: {}, пропущено існуючих: {}", "Files extracted: {}, existing skipped: {}", st.files, st.skipped)
                    });
                    Ok(TaskOutput::Done { message })
                });
            }
            ExtractSource::Files(files) => {
                let base = PathBuf::from(d.base_dir.trim());
                let subfolder = d.subfolder;
                let keep_paths = d.keep_paths;
                let overwrite = d.overwrite;
                let encoding = self.settings.encoding;
                let title = if files.len() == 1 {
                    trf!("Видобування {}", "Extracting {}", files[0].file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
                } else {
                    trf!("Видобування {} архівів", "Extracting {} archives", files.len())
                };
                self.spawn(TaskKind::Extract, title, refresh, move |ctx| {
                    let mut errors = Vec::new();
                    for f in &files {
                        ctx.checkpoint()?;
                        let res = open_archive(f, ReadOptions { password: password.clone(), encoding }).and_then(|archive| {
                            let dest = if subfolder {
                                base.join(ArchiveFormat::strip_extension(&archive.source.logical_name()))
                            } else {
                                base.clone()
                            };
                            let req = ExtractRequest {
                                archive,
                                dest,
                                selection: None,
                                strip_prefix: String::new(),
                                keep_paths,
                                overwrite,
                            };
                            ops::extract(&req, ctx)
                        });
                        match res {
                            Ok(_) => {}
                            Err(ArchiveError::Cancelled) => return Err(ArchiveError::Cancelled),
                            Err(e) if files.len() == 1 => return Err(e),
                            Err(e) => errors.push(format!("{}: {e}", f.display())),
                        }
                    }
                    if errors.is_empty() {
                        Ok(TaskOutput::Done { message: None })
                    } else {
                        Err(ArchiveError::other(errors.join("\n")))
                    }
                });
            }
        }
    }

    fn cmd_test(&mut self) {
        if self.in_archive() {
            let entries = self.selected_entries();
            let explicit = self.selected.iter().any(|&i| !self.rows[i].is_parent());
            let sel = (explicit && !entries.is_empty()).then(|| Selection::new(entries));
            self.archive_op(PasswordPurpose::Test(sel));
            return;
        }
        let files: Vec<PathBuf> = self
            .effective_selection()
            .into_iter()
            .filter(|r| r.is_archive())
            .filter_map(|r| match &r.target {
                RowTarget::Fs(p) => Some(p.clone()),
                _ => None,
            })
            .collect();
        if files.is_empty() {
            return;
        }
        let encoding = self.settings.encoding;
        self.spawn(TaskKind::Test, tr!("Тестування архівів", "Testing archives"), OnDone::Nothing, move |ctx| {
            let mut text = String::new();
            for f in &files {
                ctx.checkpoint()?;
                let name = f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                match open_archive(f, ReadOptions { password: None, encoding }).and_then(|a| ops::test(&a, None, ctx)) {
                    Ok(r) => text.push_str(&test_report_text(&name, &r)),
                    Err(ArchiveError::Cancelled) => return Err(ArchiveError::Cancelled),
                    Err(e) => text.push_str(&format!("{name}: {e}")),
                }
                text.push_str("\n\n");
            }
            Ok(TaskOutput::Done { message: Some(text.trim_end().to_owned()) })
        });
    }

    fn cmd_copy(&mut self, move_mode: bool) {
        if self.in_archive() {
            // "Copy" out of an archive = extract the selection.
            self.cmd_extract(false);
            return;
        }
        let sources = self.selected_fs_paths();
        if sources.is_empty() {
            return;
        }
        let dest = self.current_dir().map(|p| p.display().to_string()).unwrap_or_default();
        self.dialog = Some(Dialog::Copy(CopyDialog {
            sources,
            dest,
            move_mode,
            overwrite: self.settings.overwrite,
        }));
    }

    fn cmd_delete(&mut self, permanent: bool) {
        let sel = self.effective_selection();
        let targets: Vec<RowTarget> = sel.iter().map(|r| r.target.clone()).collect();
        if targets.is_empty() {
            return;
        }
        let description = match sel.as_slice() {
            [one] => trf!("Видалити «{}»?", "Delete \"{}\"?", one.name),
            many => trf!("Видалити {}?", "Delete {}?", format::objects(many.len())),
        };
        self.dialog = Some(Dialog::Delete(DeleteDialog {
            targets,
            permanent,
            in_archive: self.in_archive(),
            description,
        }));
    }

    fn cmd_rename(&mut self) {
        let Some(row) = self.effective_selection().first().map(|r| (*r).clone()) else { return };
        self.dialog = Some(Dialog::Rename(InputDialog::new(
            tr!("Перейменування", "Rename"),
            &trf!("Нове ім'я для «{}»:", "New name for \"{}\":", row.name),
            row.name.clone(),
            Some(row.target),
        )));
    }

    fn cmd_properties(&mut self) {
        let sel: Vec<Row> = self.effective_selection().into_iter().cloned().collect();
        let mut lines: Vec<(String, String)> = Vec::new();
        let mut hashable = Vec::new();
        let mut stats_paths = Vec::new();
        let title;
        if let Some(view) = self.archive.as_ref().filter(|_| self.in_archive()) {
            let info = &view.opened.info;
            if sel.is_empty() {
                title = view.opened.source.logical_name();
            } else if sel.len() == 1 {
                title = sel[0].name.clone();
            } else {
                title = trf!("{} виділено", "{} selected", format::objects(sel.len()));
            }
            if sel.len() == 1 && !sel[0].is_dir {
                let r = &sel[0];
                let entry = match &r.target {
                    RowTarget::Entry(p) => info.entries.iter().find(|e| &e.path == p),
                    _ => None,
                };
                lines.push((tr!("Ім'я", "Name").into(), r.name.clone()));
                if let Some(e) = entry {
                    lines.push((tr!("Шлях в архіві", "Path in archive").into(), e.path.clone()));
                    lines.push((tr!("Розмір", "Size").into(), trf!("{} ({} байт)", "{} ({} bytes)", format::bytes_human(e.size), format::bytes_exact(e.size))));
                    if let Some(p) = e.packed_size {
                        lines.push((tr!("Стиснутий розмір", "Packed size").into(), format!("{} ({})", format::bytes_human(p), format::ratio(p, e.size))));
                    }
                    if !e.method.is_empty() {
                        lines.push((tr!("Метод", "Method").into(), e.method.clone()));
                    }
                    lines.push(("CRC32".into(), format::crc(e.crc32)));
                    lines.push((tr!("Змінено", "Modified").into(), format::time(e.modified)));
                    lines.push((tr!("Атрибути", "Attributes").into(), r.attributes.clone()));
                    lines.push((tr!("Зашифровано", "Encrypted").into(), if e.encrypted { tr!("так", "Yes") } else { tr!("ні", "No") }.into()));
                }
            } else {
                let (size, packed) = if sel.is_empty() {
                    let (s, p) = view.vfs.totals("");
                    (s, p)
                } else {
                    let s: u64 = sel.iter().filter_map(|r| r.size).sum();
                    let p: Option<u64> = sel.iter().map(|r| r.packed).sum();
                    (s, p)
                };
                if sel.is_empty() {
                    lines.push((tr!("Шлях", "Path").into(), view.opened.source.path.display().to_string()));
                    lines.push((tr!("Формат", "Format").into(), info.format.label().to_owned()));
                    let files = info.entries.iter().filter(|e| !e.is_dir).count();
                    let dirs = info.entries.iter().filter(|e| e.is_dir).count();
                    lines.push((tr!("Файлів / папок", "Files / folders").into(), format!("{files} / {dirs}")));
                    lines.push((tr!("Розмір архіву", "Archive size").into(), trf!("{} ({} байт)", "{} ({} bytes)", format::bytes_human(info.physical_size), format::bytes_exact(info.physical_size))));
                    if view.opened.source.is_multivolume() {
                        lines.push((tr!("Томів", "Volumes").into(), view.opened.source.volumes.len().to_string()));
                    }
                    lines.push((tr!("Суцільний", "Solid").into(), if info.solid { tr!("так", "Yes") } else { tr!("ні", "No") }.into()));
                    lines.push((
                        tr!("Шифрування", "Encryption").into(),
                        match (info.has_encrypted, info.encrypted_headers) {
                            (_, true) => tr!("дані та імена файлів", "data and file names"),
                            (true, false) => tr!("дані", "data"),
                            _ => tr!("немає", "none"),
                        }
                        .into(),
                    ));
                    if !info.comment.is_empty() {
                        lines.push((tr!("Коментар", "Comment").into(), info.comment.clone()));
                    }
                }
                lines.push((tr!("Розпакований розмір", "Unpacked size").into(), trf!("{} ({} байт)", "{} ({} bytes)", format::bytes_human(size), format::bytes_exact(size))));
                let packed = if sel.is_empty() { Some(info.physical_size) } else { packed };
                if let Some(p) = packed {
                    lines.push((tr!("Стиснутий розмір", "Packed size").into(), format!("{} ({})", format::bytes_human(p), format::ratio(p, size))));
                }
            }
        } else {
            let paths: Vec<PathBuf> = sel
                .iter()
                .filter_map(|r| match &r.target {
                    RowTarget::Fs(p) | RowTarget::Drive(p) => Some(p.clone()),
                    _ => None,
                })
                .collect();
            if paths.is_empty() {
                return;
            }
            title = match sel.as_slice() {
                [one] => one.name.clone(),
                many => trf!("{} виділено", "{} selected", format::objects(many.len())),
            };
            if let [p] = paths.as_slice() {
                lines.push((tr!("Шлях", "Path").into(), p.display().to_string()));
                if let Ok(m) = std::fs::metadata(p) {
                    lines.push((tr!("Тип", "Type").into(), fs_::kind_of(&title, m.is_dir())));
                    if m.is_file() {
                        lines.push((tr!("Розмір", "Size").into(), trf!("{} ({} байт)", "{} ({} bytes)", format::bytes_human(m.len()), format::bytes_exact(m.len()))));
                    }
                    lines.push((tr!("Змінено", "Modified").into(), format::time(m.modified().ok())));
                    lines.push((tr!("Створено", "Created").into(), format::time(m.created().ok())));
                    if let Some(r) = sel.first() {
                        lines.push((tr!("Атрибути", "Attributes").into(), r.attributes.clone()));
                    }
                }
            }
            hashable = paths.clone();
            if paths.len() > 1 || paths.iter().any(|p| p.is_dir()) {
                stats_paths = paths;
            }
        }
        let stats_task = if stats_paths.is_empty() {
            None
        } else {
            Some(self.spawn(TaskKind::Stats, tr!("Підрахунок розміру", "Calculating size"), OnDone::Stats, move |ctx| {
                fs_::dir_stats(&stats_paths, ctx).map(TaskOutput::DirStats)
            }))
        };
        self.dialog = Some(Dialog::Props(PropertiesDialog {
            title,
            lines,
            hashable,
            hashes: None,
            hashing: false,
            stats_task,
            stats: None,
        }));
    }

    // ------------------------------------------------------------ dialogs

    fn show_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.dialog.take() else { return };
        let outcome = match &mut dialog {
            Dialog::Add(d) => d.show(ctx),
            Dialog::Extract(d) => d.show(ctx),
            Dialog::Password(d) => d.show(ctx),
            Dialog::Rename(d) | Dialog::NewFolder(d) => d.show(ctx),
            Dialog::Delete(d) => d.show(ctx),
            Dialog::Copy(d) => d.show(ctx),
            Dialog::Props(d) => d.show(ctx),
            Dialog::Settings(d) => d.show(ctx),
            Dialog::Bench(d) => d.show(ctx),
            Dialog::About => {
                if dialogs::message(
                    ctx,
                    "about",
                    "PackCraft",
                    &trf!(
                        "PackCraft {} — настільний архіватор на Rust.\n\n\
                         Формати: 7z, zip, tar, tar.gz, tar.bz2, tar.xz, tar.zst, gz, bz2, xz, zst.\n\
                         Шифрування AES-256 (7z, zip), багатотомні архіви, паралельне стиснення.\n\n\
                         Гарячі клавіші: Enter — відкрити, Backspace — вгору, F5 — копіювати/видобути,\n\
                         F6 — перемістити, F2 — перейменувати, F7 — нова папка, Del — видалити,\n\
                         Alt+Enter — властивості, Ctrl+A — виділити все, Alt+A/E/T — додати/видобути/тест.",
                        "PackCraft {} — a desktop archiver written in Rust.\n\n\
                         Formats: 7z, zip, tar, tar.gz, tar.bz2, tar.xz, tar.zst, gz, bz2, xz, zst.\n\
                         AES-256 encryption (7z, zip), multi-volume archives, parallel compression.\n\n\
                         Hotkeys: Enter — open, Backspace — up, F5 — copy/extract,\n\
                         F6 — move, F2 — rename, F7 — new folder, Del — delete,\n\
                         Alt+Enter — properties, Ctrl+A — select all, Alt+A/E/T — add/extract/test.",
                        env!("CARGO_PKG_VERSION")
                    ),
                    false,
                ) {
                    Outcome::Cancel
                } else {
                    Outcome::None
                }
            }
        };
        match outcome {
            Outcome::None => self.dialog = Some(dialog),
            Outcome::Cancel => {
                if let Dialog::Props(d) = &dialog
                    && let Some(id) = d.stats_task
                    && let Some(t) = self.tasks.iter().find(|t| t.id == id)
                {
                    t.progress.cancel();
                }
            }
            Outcome::Hash => {
                if let Dialog::Props(d) = &mut dialog {
                    d.hashing = true;
                    let paths = d.hashable.clone();
                    self.spawn(TaskKind::Hash, tr!("Обчислення контрольних сум", "Calculating checksums"), OnDone::Hashes, move |ctx| {
                        crate::core::hash::hash_files(&paths, ctx).map(TaskOutput::Hashes)
                    });
                }
                self.dialog = Some(dialog);
            }
            Outcome::Ok => self.dialog_ok(dialog),
        }
    }

    /// Apply the options chosen in the settings window.
    fn apply_settings(&mut self, d: SettingsDialog) {
        let s = &mut self.settings;
        let lang_changed = s.lang != d.lang;
        let relist = lang_changed || s.show_hidden != d.show_hidden || s.encoding != d.encoding;
        s.lang = d.lang;
        s.theme = d.theme;
        s.show_tree = d.show_tree;
        s.show_hidden = d.show_hidden;
        s.encoding = d.encoding;
        s.format = d.format;
        s.level = d.level;
        s.overwrite = d.overwrite;
        i18n::set_lang(d.lang);
        self.egui_ctx.set_theme(d.theme.preference());
        if lang_changed {
            self.egui_ctx.send_viewport_cmd(egui::ViewportCommand::Title(window_title()));
        }
        if relist {
            // Type names and archive file names depend on the language / encoding.
            if let Some(v) = &mut self.archive {
                v.opened.read.encoding = d.encoding;
            }
            self.refresh();
        }
    }

    fn dialog_ok(&mut self, dialog: Dialog) {
        match dialog {
            Dialog::Settings(d) => self.apply_settings(d),
            Dialog::Add(d) => self.start_create(d),
            Dialog::Extract(d) => self.start_extract(d),
            Dialog::Password(d) => {
                let pw = d.password;
                match d.purpose {
                    PasswordPurpose::Open { path, inner, push_history } => {
                        self.start_listing(path, inner, push_history, Some(pw));
                    }
                    purpose => {
                        if let Some(v) = &mut self.archive {
                            v.opened.read.password = Some(pw);
                        }
                        self.archive_op(purpose);
                    }
                }
            }
            Dialog::Rename(d) => {
                let new_name = d.value.trim().to_owned();
                match d.target {
                    Some(RowTarget::Fs(p)) => {
                        let dst = p.with_file_name(&new_name);
                        if dst == p {
                            return;
                        }
                        if dst.exists() && !dst.to_string_lossy().eq_ignore_ascii_case(&p.to_string_lossy()) {
                            self.error(trf!("«{new_name}» уже існує", "\"{new_name}\" already exists"));
                            return;
                        }
                        match std::fs::rename(&p, &dst) {
                            Ok(()) => {
                                self.focus_name = Some(new_name);
                                self.refresh();
                            }
                            Err(e) => self.error(trf!("Не вдалося перейменувати: {e}", "Cannot rename: {e}")),
                        }
                    }
                    Some(RowTarget::Entry(from)) => {
                        let to = entry_join(entry_parent(&from), &new_name);
                        if to != from {
                            self.archive_op(PasswordPurpose::Rename { from, to });
                        }
                    }
                    _ => {}
                }
            }
            Dialog::NewFolder(d) => {
                if let Location::Dir(dir) = &self.loc {
                    let name = d.value.trim().to_owned();
                    match std::fs::create_dir(dir.join(&name)) {
                        Ok(()) => {
                            self.focus_name = Some(name);
                            self.refresh();
                        }
                        Err(e) => self.error(trf!("Не вдалося створити папку: {e}", "Cannot create folder: {e}")),
                    }
                }
            }
            Dialog::Delete(d) => {
                if d.in_archive {
                    let entries: Vec<String> = d
                        .targets
                        .into_iter()
                        .filter_map(|t| match t {
                            RowTarget::Entry(p) => Some(p),
                            _ => None,
                        })
                        .collect();
                    if !entries.is_empty() {
                        self.archive_op(PasswordPurpose::Delete(Selection::new(entries)));
                    }
                } else {
                    let paths: Vec<PathBuf> = d
                        .targets
                        .into_iter()
                        .filter_map(|t| match t {
                            RowTarget::Fs(p) => Some(p),
                            _ => None,
                        })
                        .collect();
                    let permanent = d.permanent;
                    self.spawn(TaskKind::Delete, tr!("Видалення", "Deleting"), OnDone::RefreshDir, move |ctx| {
                        crate::fs::ops::delete_paths(&paths, permanent, ctx)?;
                        Ok(TaskOutput::Done { message: None })
                    });
                }
            }
            Dialog::Copy(d) => {
                self.settings.overwrite = d.overwrite;
                let dest = PathBuf::from(d.dest.trim());
                if !dest.is_dir() {
                    self.error(trf!("Папка призначення не існує: {}", "Destination folder does not exist: {}", dest.display()));
                    return;
                }
                let (kind, title) = if d.move_mode {
                    (TaskKind::Move, tr!("Переміщення", "Moving"))
                } else {
                    (TaskKind::Copy, tr!("Копіювання", "Copying"))
                };
                let sources = d.sources;
                let mode = d.overwrite;
                let move_mode = d.move_mode;
                self.spawn(kind, title, OnDone::RefreshDir, move |ctx| {
                    if move_mode {
                        crate::fs::ops::move_paths(&sources, &dest, mode, ctx)?;
                    } else {
                        crate::fs::ops::copy_paths(&sources, &dest, mode, ctx)?;
                    }
                    Ok(TaskOutput::Done { message: None })
                });
            }
            Dialog::Props(_) | Dialog::Bench(_) | Dialog::About => {}
        }
    }

    fn start_create(&mut self, d: AddDialog) {
        let mut write = WriteOptions::defaults_for(d.format);
        write.level = d.level;
        write.method = d.method;
        write.threads = d.threads.max(1);
        write.password = (!d.password.is_empty() && d.format.supports_password()).then(|| d.password.clone());
        write.encrypt_names = d.encrypt_names && write.password.is_some();
        write.solid = d.solid;
        let split = d.split_bytes();
        let title = trf!(
            "Архівація в {}",
            "Archiving to {}",
            Path::new(&d.archive_path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
        );
        if let Some((mut opened, inner)) = d.into_open_archive {
            if write.password.is_some() {
                opened.read.password = write.password.clone();
            }
            let req = CreateRequest {
                dest: opened.source.path.clone(),
                write,
                split: None,
                inputs: d.inputs,
                base_in_archive: inner,
                update: Some(opened),
                delete_sources: false,
            };
            self.spawn(TaskKind::Create, title, OnDone::ReloadArchive, move |ctx| {
                let out = ops::create(&req, ctx)?;
                Ok(TaskOutput::Done { message: warnings_message(&out) })
            });
            return;
        }
        self.settings.format = d.format;
        self.settings.level = d.level;
        let dest = PathBuf::from(d.archive_path.trim());
        let dest = if dest.is_relative() {
            self.current_dir().unwrap_or_default().join(dest)
        } else {
            dest
        };
        self.focus_name = dest.file_name().map(|n| {
            let n = n.to_string_lossy().into_owned();
            if split.is_some() { format!("{n}.001") } else { n }
        });
        let inputs = d.inputs;
        let delete_sources = d.delete_after;
        let encoding = self.settings.encoding;
        self.spawn(TaskKind::Create, title, OnDone::RefreshDir, move |ctx| {
            let update = if dest.exists() {
                let read = ReadOptions { password: write.password.clone(), encoding };
                let existing = open_archive(&dest, read).map_err(|e| {
                    ArchiveError::other(trf!("Файл {} уже існує і не є архівом, який можна оновити: {e}", "File {} already exists and is not an archive that can be updated: {e}", dest.display()))
                })?;
                if existing.info.format != write.format {
                    return Err(ArchiveError::other(trf!(
                        "Файл {} уже існує і має формат {}",
                        "File {} already exists and has format {}",
                        dest.display(),
                        existing.info.format.label()
                    )));
                }
                Some(existing)
            } else {
                None
            };
            let req = CreateRequest {
                dest,
                write,
                split: if update.is_some() { None } else { split },
                inputs,
                base_in_archive: String::new(),
                update,
                delete_sources,
            };
            let out = ops::create(&req, ctx)?;
            Ok(TaskOutput::Done { message: warnings_message(&out) })
        });
    }

    // ------------------------------------------------------------ input

    fn handle_drops(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
        if dropped.is_empty() || self.dialog.is_some() {
            return;
        }
        if self.in_archive() {
            if self.can(Cmd::Add) {
                self.cmd_add(dropped);
            } else {
                self.error(tr!("Цей архів не можна змінювати (формат або багатотомний архів).", "This archive cannot be modified (format or multi-volume archive)."));
            }
            return;
        }
        if let [single] = dropped.as_slice()
            && single.is_file()
            && looks_like_archive(single)
        {
            self.navigate(Location::Archive { file: single.clone(), inner: String::new() }, true);
            return;
        }
        let dir = dropped
            .first()
            .and_then(|p| p.parent())
            .map(Path::to_path_buf)
            .or_else(|| self.current_dir())
            .unwrap_or_else(home_dir);
        self.dialog = Some(Dialog::Add(AddDialog::new(dropped, &dir, self.settings.format, self.settings.level)));
    }

    fn handle_keys(&mut self, ctx: &egui::Context) {
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        let page = 20isize;
        let mut cmds = Vec::new();
        let mut moves: Vec<(isize, bool)> = Vec::new();
        let mut typed = String::new();
        ctx.input_mut(|i| {
            let shift = i.modifiers.shift;
            for (key, delta) in [(Key::ArrowUp, -1isize), (Key::ArrowDown, 1), (Key::PageUp, -page), (Key::PageDown, page)] {
                if i.key_pressed(key) && !i.modifiers.alt {
                    moves.push((delta, shift));
                }
            }
            if i.key_pressed(Key::Home) {
                moves.push((isize::MIN / 2, shift));
            }
            if i.key_pressed(Key::End) {
                moves.push((isize::MAX / 2, shift));
            }
            let alt = Modifiers::ALT;
            let pairs: [(Modifiers, Key, Cmd); 21] = [
                (alt, Key::Enter, Cmd::Properties),
                (Modifiers::NONE, Key::Enter, Cmd::Open),
                (Modifiers::NONE, Key::Backspace, Cmd::Up),
                (alt, Key::ArrowUp, Cmd::Up),
                (alt, Key::ArrowLeft, Cmd::Back),
                (alt, Key::ArrowRight, Cmd::Forward),
                (Modifiers::COMMAND, Key::A, Cmd::SelectAll),
                (Modifiers::COMMAND, Key::R, Cmd::Refresh),
                (Modifiers::COMMAND, Key::O, Cmd::OpenArchiveDialog),
                (Modifiers::NONE, Key::F2, Cmd::Rename),
                (Modifiers::NONE, Key::F5, Cmd::Copy),
                (Modifiers::NONE, Key::F6, Cmd::Move),
                (Modifiers::NONE, Key::F7, Cmd::NewFolder),
                (Modifiers::NONE, Key::F9, Cmd::ToggleTree),
                (Modifiers::COMMAND, Key::Comma, Cmd::Settings),
                (Modifiers::SHIFT, Key::Delete, Cmd::Delete { permanent: true }),
                (Modifiers::NONE, Key::Delete, Cmd::Delete { permanent: false }),
                (alt, Key::A, Cmd::Add),
                (alt, Key::E, Cmd::Extract),
                (alt, Key::T, Cmd::Test),
                (Modifiers::COMMAND, Key::D, Cmd::SelectNone),
            ];
            for (m, k, c) in pairs {
                if i.consume_key(m, k) {
                    cmds.push(c);
                }
            }
            if !i.modifiers.command && !i.modifiers.alt {
                for ev in &i.events {
                    if let egui::Event::Text(t) = ev {
                        typed.push_str(t);
                    }
                }
            }
        });
        for (delta, shift) in moves {
            self.move_cursor(delta, shift);
        }
        for c in cmds {
            self.run(c);
        }
        let typed = typed.trim().to_lowercase();
        if !typed.is_empty() {
            let now = ctx.input(|i| i.time);
            if now - self.type_ahead.1 > 1.0 {
                self.type_ahead.0.clear();
            }
            self.type_ahead.0.push_str(&typed);
            self.type_ahead.1 = now;
            let prefix = self.type_ahead.0.clone();
            if let Some(pos) = self
                .order
                .iter()
                .position(|&i| self.rows[i].name.to_lowercase().starts_with(&prefix))
            {
                self.select_single(pos);
                self.scroll_to_cursor = true;
            }
        }
    }

    // ------------------------------------------------------------ panels

    fn menu_bar(&mut self, ui: &mut Ui) {
        let cmd = std::cell::Cell::new(None::<Cmd>);
        let lang_pick = std::cell::Cell::new(None::<Lang>);
        let shell_toggle = std::cell::Cell::new(false);
        egui::MenuBar::new().ui(ui, |ui| {
            let item = |ui: &mut Ui, label: &str, shortcut: &str, c: Cmd, enabled: bool| {
                if ui
                    .add_enabled(enabled, Button::new(label).shortcut_text(shortcut))
                    .clicked()
                {
                    cmd.set(Some(c));
                }
            };
            ui.menu_button(tr!("Файл", "File"), |ui| {
                item(ui, tr!("Відкрити архів…", "Open Archive…"), "Ctrl+O", Cmd::OpenArchiveDialog, true);
                ui.separator();
                item(ui, tr!("Додати до архіву…", "Add to Archive…"), "Alt+A", Cmd::Add, self.can(Cmd::Add));
                item(ui, tr!("Видобути…", "Extract…"), "Alt+E", Cmd::Extract, self.can(Cmd::Extract));
                item(ui, tr!("Видобути сюди", "Extract Here"), "", Cmd::ExtractHere, self.can(Cmd::ExtractHere));
                item(ui, tr!("Тестувати", "Test"), "Alt+T", Cmd::Test, self.can(Cmd::Test));
                ui.separator();
                item(ui, tr!("Властивості", "Properties"), "Alt+Enter", Cmd::Properties, true);
                ui.separator();
                if ui.button(tr!("Вихід", "Exit")).clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
            ui.menu_button(tr!("Правка", "Edit"), |ui| {
                item(ui, tr!("Копіювати…", "Copy To…"), "F5", Cmd::Copy, self.can(Cmd::Copy));
                item(ui, tr!("Перемістити…", "Move To…"), "F6", Cmd::Move, self.can(Cmd::Move));
                item(ui, tr!("Перейменувати", "Rename"), "F2", Cmd::Rename, self.can(Cmd::Rename));
                item(ui, tr!("Видалити", "Delete"), "Del", Cmd::Delete { permanent: false }, self.can(Cmd::Delete { permanent: false }));
                item(ui, tr!("Нова папка", "New Folder"), "F7", Cmd::NewFolder, self.can(Cmd::NewFolder));
                ui.separator();
                item(ui, tr!("Виділити все", "Select All"), "Ctrl+A", Cmd::SelectAll, true);
                item(ui, tr!("Зняти виділення", "Deselect All"), "Ctrl+D", Cmd::SelectNone, true);
                item(ui, tr!("Інвертувати виділення", "Invert Selection"), "", Cmd::InvertSelection, true);
            });
            ui.menu_button(tr!("Вигляд", "View"), |ui| {
                let mut tree = self.settings.show_tree;
                if ui.checkbox(&mut tree, tr!("Дерево папок (F9)", "Folder Tree (F9)")).changed() {
                    cmd.set(Some(Cmd::ToggleTree));
                }
                if ui.checkbox(&mut self.settings.show_hidden, tr!("Приховані файли", "Hidden Files")).changed() {
                    cmd.set(Some(Cmd::Refresh));
                }
                ui.menu_button(tr!("Кодування імен у старих архівах", "Name Encoding in Old Archives"), |ui| {
                    for e in NameEncoding::ALL {
                        if ui.radio_value(&mut self.settings.encoding, e, e.label()).clicked() {
                            cmd.set(Some(Cmd::Refresh));
                        }
                    }
                });
                ui.separator();
                item(ui, tr!("Оновити", "Refresh"), "Ctrl+R", Cmd::Refresh, true);
            });
            ui.menu_button(tr!("Налаштування", "Settings"), |ui| {
                item(ui, tr!("Налаштування…", "Settings…"), "Ctrl+,", Cmd::Settings, true);
                ui.menu_button(tr!("Інструменти", "Tools"), |ui| {
                    item(ui, tr!("Тестування продуктивності…", "Performance test…"), "", Cmd::Benchmark, true);
                    if cfg!(windows) {
                        let on = crate::shell::is_registered();
                        if ui.checkbox(&mut { on }, tr!("Меню Провідника Windows", "Windows Explorer context menu")).clicked() {
                            shell_toggle.set(true);
                            ui.close();
                        }
                    }
                });
                ui.menu_button(tr!("Мова інтерфейсу", "Language"), |ui| {
                    for l in Lang::ALL {
                        if ui.radio(self.settings.lang == l, l.native_name()).clicked() {
                            lang_pick.set(Some(l));
                            ui.close();
                        }
                    }
                });
            });
            ui.menu_button(tr!("Довідка", "Help"), |ui| {
                item(ui, tr!("Про програму", "About"), "", Cmd::About, true);
            });
        });
        if shell_toggle.get() {
            let r = if crate::shell::is_registered() { crate::shell::unregister() } else { crate::shell::register() };
            if let Err(e) = r {
                self.error(e);
            }
        }
        if let Some(l) = lang_pick.get()
            && l != self.settings.lang
        {
            let s = &self.settings;
            self.apply_settings(SettingsDialog {
                lang: l,
                theme: s.theme,
                show_tree: s.show_tree,
                show_hidden: s.show_hidden,
                encoding: s.encoding,
                format: s.format,
                level: s.level,
                overwrite: s.overwrite,
            });
        }
        if let Some(c) = cmd.get() {
            if c == Cmd::Refresh && self.in_archive() {
                // Encoding change requires re-listing the archive.
                if let Some(v) = &mut self.archive {
                    v.opened.read.encoding = self.settings.encoding;
                }
            }
            self.run(c);
        }
    }

    fn toolbar(&mut self, ui: &mut Ui) {
        let mut cmd = None;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            let buttons: [(&str, &str, Cmd, &str); 8] = [
                ("➕", tr!("Додати", "Add"), Cmd::Add, tr!("Створити архів або додати файли (Alt+A)", "Create an archive or add files (Alt+A)")),
                ("📤", tr!("Видобути", "Extract"), Cmd::Extract, tr!("Розпакувати архів або виділене (Alt+E)", "Extract the archive or selected items (Alt+E)")),
                ("✔", tr!("Тест", "Test"), Cmd::Test, tr!("Перевірити цілісність архіву (Alt+T)", "Test archive integrity (Alt+T)")),
                ("📋", tr!("Копіювати", "Copy"), Cmd::Copy, tr!("Копіювати / видобути виділене (F5)", "Copy / extract selected items (F5)")),
                ("✂", tr!("Перемістити", "Move"), Cmd::Move, tr!("Перемістити виділене (F6)", "Move selected items (F6)")),
                ("🗑", tr!("Видалити", "Delete"), Cmd::Delete { permanent: false }, tr!("Видалити виділене (Del)", "Delete selected items (Del)")),
                ("ℹ", tr!("Інфо", "Info"), Cmd::Properties, tr!("Властивості (Alt+Enter)", "Properties (Alt+Enter)")),
                ("📁", tr!("Нова папка", "New Folder"), Cmd::NewFolder, tr!("Створити папку (F7)", "Create a folder (F7)")),
            ];
            for (icon, label, c, tip) in buttons {
                if tool_button(ui, icon, label, self.can(c)).on_hover_text(tip).clicked() {
                    cmd = Some(c);
                }
            }
        });
        if let Some(c) = cmd {
            self.run(c);
        }
    }

    fn address_bar(&mut self, ui: &mut Ui) {
        let mut cmd = None;
        let mut go = false;
        ui.horizontal(|ui| {
            for (label, c, tip) in [("⬅", Cmd::Back, tr!("Назад (Alt+←)", "Back (Alt+←)")), ("➡", Cmd::Forward, tr!("Вперед (Alt+→)", "Forward (Alt+→)")), ("⬆", Cmd::Up, tr!("Вгору (Backspace)", "Up One Level (Backspace)"))] {
                if ui
                    .add_enabled(self.can(c), Button::new(RichText::new(label).size(16.0)).min_size([30.0, 24.0].into()))
                    .on_hover_text(tip)
                    .clicked()
                {
                    cmd = Some(c);
                }
            }
            if ui.add(Button::new(RichText::new("⟳").size(16.0)).min_size([30.0, 24.0].into())).on_hover_text(tr!("Оновити (Ctrl+R)", "Refresh (Ctrl+R)")).clicked() {
                cmd = Some(Cmd::Refresh);
            }
            let icon = if self.in_archive() { "📦" } else { "📁" };
            ui.label(icon);
            let r = ui.add(
                egui::TextEdit::singleline(&mut self.address)
                    .desired_width(ui.available_width() - 70.0)
                    .hint_text(tr!("Шлях до папки або архіву (порожньо — список дисків)", "Path to a folder or archive (empty — list of drives)")),
            );
            if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                go = true;
            }
            if ui.button(tr!("Перейти", "Go")).clicked() {
                go = true;
            }
        });
        if let Some(c) = cmd {
            self.run(c);
        }
        if go {
            match Location::parse(&self.address) {
                Some(loc) => self.navigate(loc, true),
                None => {
                    self.error(trf!("Шлях не знайдено: {}", "Path not found: {}", self.address));
                    self.address = self.loc.display();
                }
            }
        }
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let sel: Vec<&Row> = self
                .order
                .iter()
                .filter(|i| self.selected.contains(i))
                .map(|&i| &self.rows[i])
                .filter(|r| !r.is_parent())
                .collect();
            let total = self.rows.iter().filter(|r| !r.is_parent()).count();
            let (rows, prefix): (Vec<&Row>, String) = if sel.is_empty() {
                (self.rows.iter().filter(|r| !r.is_parent()).collect(), trf!("Об'єктів: {total}", "Items: {total}"))
            } else {
                (sel.clone(), trf!("Виділено {} з {total}", "Selected {} of {total}", format::objects(sel.len())))
            };
            let size: u64 = rows.iter().filter_map(|r| r.size).sum();
            let packed: Option<u64> = if self.in_archive() {
                rows.iter().map(|r| r.packed).sum()
            } else {
                None
            };
            let mut text = trf!("{prefix}  |  Розмір: {}", "{prefix}  |  Size: {}", format::bytes_human(size));
            if let Some(p) = packed {
                text.push_str(&trf!("  |  Стиснуто: {}  |  Ступінь: {}", "  |  Packed: {}  |  Ratio: {}", format::bytes_human(p), format::ratio(p, size)));
            }
            if let (true, Some(v)) = (self.in_archive(), &self.archive) {
                let info = &v.opened.info;
                text.push_str(&format!("  |  {}", info.format.label()));
                if info.solid {
                    text.push_str(tr!(", суцільний", ", solid"));
                }
                if info.has_encrypted {
                    text.push_str(", 🔒");
                }
            }
            ui.label(text);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                for t in &mut self.tasks {
                    let snap = t.progress.snapshot();
                    let pct = snap.fraction().map(|f| format!(" {:.0}%", f * 100.0)).unwrap_or_default();
                    let r = ui.add(Button::new(format!("⏳ {}{pct}", t.title)).frame(false));
                    if t.background && r.on_hover_text(tr!("Показати вікно прогресу", "Show progress window")).clicked() {
                        t.background = false;
                    }
                    ui.spinner();
                }
            });
        });
    }

    fn tree_panel(&mut self, ui: &mut Ui) {
        let mut nav: Option<Location> = None;
        let scroll_to_current = self.tree_scroll_to_current;
        self.tree_scroll_to_current = false;
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            if let (Location::Archive { file, inner }, Some(view)) = (&self.loc, &self.archive) {
                let name = view.opened.source.logical_name();
                if ui.selectable_label(inner.is_empty(), format!("📦 {name}")).clicked() {
                    nav = Some(Location::Archive { file: file.clone(), inner: String::new() });
                }
                ui.indent("arch-root", |ui| {
                    archive_tree(ui, &view.vfs, "", inner, file, &mut nav, scroll_to_current);
                });
                ui.separator();
                if let Some(parent) = file.parent()
                    && ui.selectable_label(false, tr!("⬆ Вихід з архіву", "⬆ Exit Archive")).clicked()
                {
                    nav = Some(Location::Dir(parent.to_path_buf()));
                }
                return;
            }
            let current = match &self.loc {
                Location::Dir(p) => Some(p.clone()),
                _ => None,
            };
            if ui.selectable_label(matches!(self.loc, Location::Drives), tr!("💻 Цей комп'ютер", "💻 This PC")).clicked() {
                nav = Some(Location::Drives);
            }
            let show_hidden = self.settings.show_hidden;
            for drive in fs_::drives() {
                fs_tree_node(ui, &drive, &drive.display().to_string(), current.as_deref(), &mut self.tree_cache, show_hidden, &mut nav, 0, scroll_to_current);
            }
            ui.separator();
            let home = home_dir();
            if ui.selectable_label(current.as_deref() == Some(home.as_path()), tr!("🏠 Домашня папка", "🏠 Home Folder")).clicked() {
                nav = Some(Location::Dir(home));
            }
        });
        if let Some(loc) = nav {
            self.navigate(loc, true);
        }
    }

    fn file_table(&mut self, ui: &mut Ui) {
        if let Some(e) = &self.list_error {
            ui.colored_label(ui.visuals().error_fg_color, e);
        }
        let listing = self.tasks.iter().any(|t| t.kind == TaskKind::List);
        if listing && self.rows.is_empty() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(tr!("Читання архіву…", "Reading archive…"));
            });
        }
        let in_archive = self.in_archive();
        let row_h = 20.0;
        let mut clicked: Option<(usize, Modifiers)> = None;
        let mut double: Option<usize> = None;
        let mut secondary: Option<usize> = None;
        let mut drag_start: Option<usize> = None;
        let mut sort_click: Option<Col> = None;
        let mut menu_cmd: Option<Cmd> = None;
        let modifiers = ui.input(|i| i.modifiers);
        let can: HashMap<&'static str, bool> = [
            ("extract", self.can(Cmd::Extract)),
            ("test", self.can(Cmd::Test)),
            ("add", self.can(Cmd::Add)),
            ("copy", self.can(Cmd::Copy)),
            ("move", self.can(Cmd::Move)),
            ("delete", self.can(Cmd::Delete { permanent: false })),
            ("rename", self.can(Cmd::Rename)),
        ]
        .into_iter()
        .collect();
        let scroll_to = if self.scroll_to_cursor { self.cursor } else { None };
        self.scroll_to_cursor = false;
        let (sort_col, sort_asc) = self.sort;
        let rows = &self.rows;
        let order = &self.order;
        let selected = &self.selected;
        let cursor = self.cursor;

        let mut table = TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .sense(if drag_out::SUPPORTED { Sense::click_and_drag() } else { Sense::click() })
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::initial(330.0).at_least(120.0).clip(true))
            .column(Column::initial(95.0).at_least(40.0).clip(true))
            .column(Column::initial(95.0).at_least(40.0).clip(true))
            .column(Column::initial(120.0).at_least(40.0).clip(true))
            .column(Column::initial(125.0).at_least(40.0).clip(true))
            .column(Column::initial(70.0).at_least(30.0).clip(true))
            .column(Column::remainder().at_least(60.0).clip(true))
            .min_scrolled_height(0.0)
            .auto_shrink([false, false]);
        if let Some(c) = scroll_to {
            table = table.scroll_to_row(c, None);
        }
        table
            .header(22.0, |mut header| {
                for col in Col::ALL {
                    header.col(|ui| {
                        let arrow = if col == sort_col { if sort_asc { " ▲" } else { " ▼" } } else { "" };
                        let enabled = in_archive || !matches!(col, Col::Packed | Col::Crc);
                        let text = RichText::new(format!("{}{arrow}", col.title())).strong();
                        if ui.add_enabled(enabled, Button::new(text).frame(false)).clicked() {
                            sort_click = Some(col);
                        }
                    });
                }
            })
            .body(|body| {
                body.rows(row_h, order.len(), |mut row| {
                    let pos = row.index();
                    let idx = order[pos];
                    let r = &rows[idx];
                    row.set_selected(selected.contains(&idx));
                    let is_cursor = cursor == Some(pos);
                    row.col(|ui| {
                        let icon = if r.is_parent() {
                            "⮪"
                        } else if matches!(r.target, RowTarget::Drive(_)) {
                            "🖴"
                        } else if r.is_dir {
                            "📁"
                        } else if r.is_archive() {
                            "📦"
                        } else {
                            "📄"
                        };
                        let mut text = RichText::new(format!("{icon} {}", r.name));
                        if is_cursor {
                            text = text.underline();
                        }
                        if r.encrypted {
                            text = RichText::new(format!("{icon} {} 🔒", r.name));
                        }
                        ui.label(text);
                    });
                    let right = |ui: &mut Ui, s: String| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| ui.label(s));
                    };
                    row.col(|ui| right(ui, r.size.filter(|_| !r.is_dir || in_archive).map(format::bytes_exact).unwrap_or_default()));
                    row.col(|ui| right(ui, r.packed.map(format::bytes_exact).unwrap_or_default()));
                    row.col(|ui| {
                        ui.label(&r.kind);
                    });
                    row.col(|ui| {
                        ui.label(format::time(r.modified));
                    });
                    row.col(|ui| {
                        ui.monospace(&r.attributes);
                    });
                    row.col(|ui| {
                        ui.monospace(format::crc(r.crc32));
                    });
                    let resp = row.response();
                    if resp.double_clicked() {
                        double = Some(idx);
                    } else if resp.clicked() {
                        clicked = Some((pos, modifiers));
                    }
                    if resp.secondary_clicked() {
                        secondary = Some(pos);
                    }
                    if resp.drag_started_by(egui::PointerButton::Primary)
                        && !r.is_parent()
                        && !matches!(r.target, RowTarget::Drive(_))
                    {
                        drag_start = Some(pos);
                    }
                    if !r.is_parent() {
                        resp.context_menu(|ui| {
                            let mut item = |ui: &mut Ui, label: &str, key: &str, c: Cmd| {
                                let enabled = can.get(key).copied().unwrap_or(true);
                                if ui.add_enabled(enabled, Button::new(label)).clicked() {
                                    menu_cmd = Some(c);
                                }
                            };
                            item(ui, tr!("Відкрити", "Open"), "", Cmd::Open);
                            ui.separator();
                            if in_archive {
                                item(ui, tr!("📤 Видобути…", "📤 Extract…"), "extract", Cmd::Extract);
                                item(ui, tr!("✔ Тестувати", "✔ Test"), "test", Cmd::Test);
                            } else {
                                item(ui, tr!("➕ Додати до архіву…", "➕ Add to Archive…"), "add", Cmd::Add);
                                item(ui, tr!("📤 Видобути…", "📤 Extract…"), "extract", Cmd::Extract);
                                item(ui, tr!("📤 Видобути сюди", "📤 Extract Here"), "extract", Cmd::ExtractHere);
                                item(ui, tr!("✔ Тестувати", "✔ Test"), "test", Cmd::Test);
                            }
                            ui.separator();
                            item(ui, tr!("📋 Копіювати…", "📋 Copy To…"), "copy", Cmd::Copy);
                            item(ui, tr!("✂ Перемістити…", "✂ Move To…"), "move", Cmd::Move);
                            item(ui, tr!("✏ Перейменувати", "✏ Rename"), "rename", Cmd::Rename);
                            item(ui, tr!("🗑 Видалити", "🗑 Delete"), "delete", Cmd::Delete { permanent: false });
                            ui.separator();
                            item(ui, tr!("ℹ Властивості", "ℹ Properties"), "", Cmd::Properties);
                        });
                    }
                });
            });

        if let Some(col) = sort_click {
            if self.sort.0 == col {
                self.sort.1 = !self.sort.1;
            } else {
                self.sort = (col, true);
            }
            self.apply_sort();
        }
        if let Some(pos) = secondary
            && let Some(&idx) = self.order.get(pos)
            && !self.selected.contains(&idx)
        {
            self.select_single(pos);
        }
        if let Some((pos, m)) = clicked {
            self.click_row(pos, m);
        }
        if let Some(idx) = double {
            self.open_row(idx);
        }
        if let Some(pos) = drag_start
            && let Some(&idx) = self.order.get(pos)
        {
            if !self.selected.contains(&idx) {
                self.select_single(pos);
            }
            self.drag_out();
        }
        if let Some(c) = menu_cmd {
            self.run(c);
        }
    }

    /// Drag the selection out of the window (to Explorer, the desktop, other apps).
    /// Runs a modal OLE loop; archive entries are extracted when the mouse is released.
    fn drag_out(&mut self) {
        let result = match self.loc.clone() {
            Location::Dir(_) => {
                let files = self.selected_fs_paths();
                if files.is_empty() {
                    return;
                }
                let r = drag_out::run(&files, true, None);
                if matches!(&r, Ok(r) if r.dropped) {
                    self.drag_refresh = Some((files, 0.0));
                }
                r
            }
            Location::Archive { inner, .. } => {
                let Some(view) = &self.archive else { return };
                let opened = view.opened.clone();
                if opened.info.has_encrypted && opened.read.password.is_none() {
                    self.error(tr!("Архів зашифровано: спершу введіть пароль (наприклад, відкрийте або протестуйте файл), потім перетягуйте.", "The archive is encrypted: enter the password first (e.g. open or test a file), then drag."));
                    return;
                }
                let items: Vec<(String, bool)> = self
                    .effective_selection()
                    .into_iter()
                    .filter_map(|r| match &r.target {
                        RowTarget::Entry(p) => Some((p.clone(), r.is_dir)),
                        _ => None,
                    })
                    .collect();
                if items.is_empty() {
                    return;
                }
                let dir = match drag_temp_dir() {
                    Ok(d) => d,
                    Err(e) => {
                        self.error(e);
                        return;
                    }
                };
                // Placeholders let the shell build real file items for the drag;
                // the data is extracted over them on drop.
                let mut files = Vec::new();
                for (path, is_dir) in &items {
                    let Some(rel) = safe_relative_path(entry_file_name(path)) else { continue };
                    let target = dir.join(rel);
                    let made = if *is_dir { std::fs::create_dir_all(&target) } else { std::fs::write(&target, b"") };
                    if let Err(e) = made {
                        self.error(trf!("Не вдалося підготувати {}: {e}", "Cannot prepare {}: {e}", target.display()));
                        let _ = std::fs::remove_dir_all(&dir);
                        return;
                    }
                    files.push(target);
                }
                let req = ExtractRequest {
                    archive: opened,
                    dest: dir.clone(),
                    selection: Some(Selection::new(items.into_iter().map(|(p, _)| p))),
                    strip_prefix: inner,
                    keep_paths: true,
                    overwrite: OverwriteMode::Overwrite,
                };
                let prepare: drag_out::Prepare =
                    Box::new(move || ops::extract(&req, &TaskCtx::detached()).map(|_| ()).map_err(|e| e.to_string()));
                let r = drag_out::run(&files, false, Some(prepare));
                // Nothing was dropped: the placeholders are not needed. After a drop the
                // target may still be copying, so the folder is removed on a later start.
                if !matches!(&r, Ok(r) if r.dropped) {
                    let _ = std::fs::remove_dir_all(&dir);
                }
                r
            }
            Location::Drives => return,
        };
        match result {
            Ok(r) => {
                if let Some(e) = r.error {
                    self.error(trf!("Не вдалося видобути файли для перетягування:
{e}", "Cannot extract files for dragging:
{e}"));
                }
            }
            Err(e) => self.error(e),
        }
    }

    fn poll_drag_refresh(&mut self, ctx: &egui::Context) {
        let Some((files, deadline)) = &mut self.drag_refresh else { return };
        let now = ctx.input(|i| i.time);
        if *deadline == 0.0 {
            *deadline = now + 3.0;
        }
        if now >= *deadline || files.iter().any(|p| !p.exists()) {
            self.drag_refresh = None;
            self.refresh();
        } else {
            ctx.request_repaint_after(Duration::from_millis(150));
        }
    }

    fn drop_overlay(&self, ctx: &egui::Context) {
        let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
        if !hovering {
            return;
        }
        let rect = ctx.content_rect();
        let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("drop")));
        painter.rect_filled(rect, 0.0, Color32::from_black_alpha(160));
        let text = if self.in_archive() {
            trf!("Відпустіть, щоб додати файли до «{}»", "Drop to add files to \"{}\"", self.archive_name())
        } else {
            tr!("Відпустіть, щоб створити архів (або відкрити архів)", "Drop to create an archive (or open an archive)").to_owned()
        };
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            text,
            egui::FontId::proportional(22.0),
            Color32::WHITE,
        );
    }
}

fn warnings_message(out: &ops::CreateOutcome) -> Option<String> {
    (!out.warnings.is_empty()).then(|| out.warnings.join("\n\n"))
}

fn test_report_text(name: &str, r: &ops::TestReport) -> String {
    if r.errors.is_empty() {
        trf!(
            "{name}: помилок не знайдено.\nПеревірено файлів: {}, обсяг: {}",
            "{name}: no errors found.\nFiles tested: {}, size: {}",
            r.files,
            format::bytes_human(r.bytes)
        )
    } else {
        trf!(
            "{name}: знайдено помилок: {}\n\n{}",
            "{name}: errors found: {}\n\n{}",
            r.errors.len(),
            r.errors.iter().take(50).cloned().collect::<Vec<_>>().join("\n")
        )
    }
}

/// Case-insensitive "natural" comparison (file2 < file10).
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let (mut ai, mut bi) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(c) = ai.peek().copied().filter(char::is_ascii_digit) {
                    na.push(c);
                    ai.next();
                }
                let mut nb = String::new();
                while let Some(c) = bi.peek().copied().filter(char::is_ascii_digit) {
                    nb.push(c);
                    bi.next();
                }
                let ta = na.trim_start_matches('0');
                let tb = nb.trim_start_matches('0');
                let o = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if o != std::cmp::Ordering::Equal {
                    return o;
                }
            }
            (Some(x), Some(y)) => {
                let o = x.to_lowercase().cmp(y.to_lowercase());
                if o != std::cmp::Ordering::Equal {
                    return o;
                }
                ai.next();
                bi.next();
            }
        }
    }
}

/// Large toolbar button: icon above the label.
fn tool_button(ui: &mut Ui, icon: &str, label: &str, enabled: bool) -> egui::Response {
    let size = Vec2::new(76.0, 52.0);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    if ui.is_rect_visible(rect) {
        let visuals = if enabled {
            ui.style().interact(&resp)
        } else {
            &ui.style().visuals.widgets.noninteractive
        };
        if enabled && (resp.hovered() || resp.is_pointer_button_down_on()) {
            ui.painter().rect_filled(rect, 4.0, visuals.bg_fill);
        }
        let color = if enabled {
            visuals.text_color()
        } else {
            ui.visuals().weak_text_color()
        };
        ui.painter().text(
            rect.center_top() + Vec2::new(0.0, 17.0),
            egui::Align2::CENTER_CENTER,
            icon,
            egui::FontId::proportional(24.0),
            color,
        );
        ui.painter().text(
            rect.center_bottom() - Vec2::new(0.0, 10.0),
            egui::Align2::CENTER_CENTER,
            label,
            egui::FontId::proportional(13.0),
            color,
        );
    }
    resp
}

#[allow(clippy::too_many_arguments)]
fn fs_tree_node(
    ui: &mut Ui,
    path: &Path,
    label: &str,
    current: Option<&Path>,
    cache: &mut HashMap<PathBuf, Vec<(String, PathBuf)>>,
    show_hidden: bool,
    nav: &mut Option<Location>,
    depth: usize,
    scroll_to_current: bool,
) {
    let id = ui.make_persistent_id(("fs-tree", path));
    let mut state = egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), id, false);
    // Reveal the current folder.
    if let Some(cur) = current
        && cur != path
        && cur.starts_with(path)
        && !state.is_open()
    {
        state.set_open(true);
    }
    let is_current = current == Some(path);
    let icon = if depth == 0 { "🖴" } else { "📁" };
    state
        .show_header(ui, |ui| {
            let r = ui.selectable_label(is_current, format!("{icon} {label}"));
            if is_current && current.is_some() && scroll_to_current {
                r.scroll_to_me(None);
            }
            if r.clicked() {
                *nav = Some(Location::Dir(path.to_path_buf()));
            }
        })
        .body(|ui| {
            let children = cache
                .entry(path.to_path_buf())
                .or_insert_with(|| fs_::subdirs(path, show_hidden))
                .clone();
            for (name, child) in children {
                fs_tree_node(ui, &child, &name, current, cache, show_hidden, nav, depth + 1, scroll_to_current);
            }
        });
}

fn archive_tree(ui: &mut Ui, vfs: &Vfs, dir: &str, current: &str, file: &Path, nav: &mut Option<Location>, scroll_to_current: bool) {
    for (name, path) in vfs.subdirs(dir) {
        let id = ui.make_persistent_id(("arch-tree", file, &path));
        let mut state = egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), id, false);
        if current != path && crate::core::names::entry_within(current, &path) && !state.is_open() {
            state.set_open(true);
        }
        let has_children = !vfs.subdirs(&path).is_empty();
        let is_current = current == path;
        if has_children {
            state
                .show_header(ui, |ui| {
                    let r = ui.selectable_label(is_current, format!("📁 {name}"));
                    if is_current && scroll_to_current {
                        r.scroll_to_me(None);
                    }
                    if r.clicked() {
                        *nav = Some(Location::Archive { file: file.to_path_buf(), inner: path.clone() });
                    }
                })
                .body(|ui| archive_tree(ui, vfs, &path, current, file, nav, scroll_to_current));
        } else {
            ui.horizontal(|ui| {
                ui.add_space(ui.spacing().indent);
                let r = ui.selectable_label(is_current, format!("📁 {name}"));
                if is_current && scroll_to_current {
                    r.scroll_to_me(None);
                }
                if r.clicked() {
                    *nav = Some(Location::Archive { file: file.to_path_buf(), inner: path.clone() });
                }
            });
        }
    }
}

impl eframe::App for PackCraftApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_tasks();
        self.poll_drag_refresh(&ctx);
        self.handle_drops(&ctx);
        let blocked = self.dialog.is_some()
            || !self.messages.is_empty()
            || self.tasks.iter().any(|t| t.pending.is_some());
        if !blocked {
            self.handle_keys(&ctx);
        }

        egui::Panel::top("menu").show(ui, |ui| self.menu_bar(ui));
        egui::Panel::top("toolbar").show(ui, |ui| self.toolbar(ui));
        egui::Panel::top("address").show(ui, |ui| {
            ui.add_space(2.0);
            self.address_bar(ui);
            ui.add_space(2.0);
        });
        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui));
        if self.settings.show_tree {
            egui::Panel::left("tree")
                .resizable(true)
                .default_size(240.0)
                .min_size(120.0)
                .show(ui, |ui| self.tree_panel(ui));
        }
        egui::CentralPanel::default().show(ui, |ui| self.file_table(ui));

        // Progress windows of foreground tasks.
        for t in &mut self.tasks {
            if !t.kind.is_quiet() && !t.background {
                progress::window(&ctx, t);
            }
        }
        // Questions from workers.
        let mut answered = None;
        for t in &self.tasks {
            if let Some((q, _)) = &t.pending {
                if let Some(a) = progress::question(&ctx, t.id, q) {
                    answered = Some((t.id, a));
                }
                break;
            }
        }
        if let Some((id, a)) = answered
            && let Some(t) = self.tasks.iter_mut().find(|t| t.id == id)
            && let Some((_, tx)) = t.pending.take()
        {
            let _ = tx.send(a);
        }

        self.show_dialog(&ctx);

        if let Some((title, text, is_error)) = self.messages.front().cloned()
            && dialogs::message(&ctx, "msg", &title, &text, is_error)
        {
            self.messages.pop_front();
        }
        self.drop_overlay(&ctx);

        if !self.tasks.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        let s = &self.settings;
        storage.set_string("show_tree", if s.show_tree { "1" } else { "0" }.into());
        storage.set_string("show_hidden", if s.show_hidden { "1" } else { "0" }.into());
        storage.set_string("encoding", s.encoding.key().into());
        storage.set_string("format", s.format.label().into());
        storage.set_string("level", s.level.key().into());
        storage.set_string("lang", s.lang.key().into());
        storage.set_string("theme", s.theme.key().into());
        storage.set_string("overwrite", s.overwrite.key().into());
        if let Some(d) = &s.last_dir {
            storage.set_string("last_dir", d.display().to_string());
        }
    }

}

impl Drop for PackCraftApp {
    /// Cancel running jobs and give them a moment to clean up temporary files.
    fn drop(&mut self) {
        for t in &self.tasks {
            t.progress.cancel();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        for t in &self.tasks {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            while let Ok(ev) = t.events.recv_timeout(left) {
                if let crate::worker::TaskEvent::Finished(_) = ev {
                    break;
                }
            }
        }
    }
}
