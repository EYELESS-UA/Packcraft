//! Windows Explorer context-menu integration.
//!
//! Registers static shell verbs under `HKCU\Software\Classes` (no admin rights needed):
//! * every file and folder → "Add to archive with PackCraft…" (`--add`)
//! * archive files → "Open", "Extract here", "Extract to folder" (`--open`, `--extract-here`, `--extract-to`)

use std::ffi::OsString;
use std::path::PathBuf;

/// What the process was asked to do from the command line.
#[derive(Debug, Clone)]
pub enum StartAction {
    Open(PathBuf),
    Add(Vec<PathBuf>),
    /// Extract archives; `true` = into a subfolder named after the archive.
    Extract(Vec<PathBuf>, bool),
}

pub enum Cli {
    Run(Option<StartAction>),
    Register,
    Unregister,
}

pub fn parse_args(args: impl IntoIterator<Item = OsString>) -> Cli {
    let mut it = args.into_iter();
    let Some(first) = it.next() else { return Cli::Run(None) };
    let rest: Vec<PathBuf> = it.map(PathBuf::from).collect();
    match first.to_string_lossy().as_ref() {
        "--register-shell" => Cli::Register,
        "--unregister-shell" => Cli::Unregister,
        "--add" if !rest.is_empty() => Cli::Run(Some(StartAction::Add(rest))),
        "--extract-here" if !rest.is_empty() => Cli::Run(Some(StartAction::Extract(rest, false))),
        "--extract-to" if !rest.is_empty() => Cli::Run(Some(StartAction::Extract(rest, true))),
        "--open" if !rest.is_empty() => Cli::Run(Some(StartAction::Open(rest[0].clone()))),
        _ => Cli::Run(Some(StartAction::Open(PathBuf::from(first)))),
    }
}

/// Explorer launches one process per selected file. The first one collects the paths of
/// the others (via a queue file) and returns them all; the rest return `None` and must exit.
pub fn coalesce(action: Option<StartAction>) -> Option<StartAction> {
    let (tag, paths) = match &action {
        Some(StartAction::Add(p)) => ("add", p.clone()),
        Some(StartAction::Extract(p, false)) => ("here", p.clone()),
        Some(StartAction::Extract(p, true)) => ("to", p.clone()),
        _ => return action,
    };
    let all = collect(tag, paths)?;
    Some(match action {
        Some(StartAction::Add(_)) => StartAction::Add(all),
        Some(StartAction::Extract(_, sub)) => StartAction::Extract(all, sub),
        other => return other,
    })
}

#[cfg(not(windows))]
fn collect(_tag: &str, paths: Vec<PathBuf>) -> Option<Vec<PathBuf>> {
    Some(paths)
}

#[cfg(windows)]
fn collect(tag: &str, paths: Vec<PathBuf>) -> Option<Vec<PathBuf>> {
    use std::io::Write;
    use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::core::HSTRING;

    let queue = std::env::temp_dir().join(format!("packcraft-ctx-{tag}.queue"));
    let mut text = String::new();
    for p in &paths {
        text.push_str(&p.to_string_lossy());
        text.push('\n');
    }
    // Queue first, then try to become the collector, so nothing is lost.
    let appended = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&queue)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .is_ok();
    if !appended {
        return Some(paths);
    }
    let name = HSTRING::from(format!("Local\\PackCraftCtx-{tag}"));
    let Ok(mutex) = (unsafe { CreateMutexW(None, true, &name) }) else { return Some(paths) };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = CloseHandle(mutex);
        }
        return None;
    }
    std::thread::sleep(std::time::Duration::from_millis(700));
    let content = std::fs::read_to_string(&queue).unwrap_or_default();
    let _ = std::fs::remove_file(&queue);
    unsafe {
        let _ = CloseHandle(mutex);
    }
    let mut all: Vec<PathBuf> = Vec::new();
    for line in content.lines().filter(|l| !l.is_empty()) {
        let p = PathBuf::from(line);
        if !all.contains(&p) {
            all.push(p);
        }
    }
    Some(if all.is_empty() { paths } else { all })
}

#[cfg(windows)]
pub use imp::{is_registered, register, unregister};

#[cfg(not(windows))]
pub fn is_registered() -> bool {
    false
}
#[cfg(not(windows))]
pub fn register() -> Result<(), String> {
    Err("Windows only".into())
}
#[cfg(not(windows))]
pub fn unregister() -> Result<(), String> {
    Err("Windows only".into())
}

#[cfg(windows)]
mod imp {
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR};
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, REG_SZ, RegCloseKey, RegDeleteTreeW, RegOpenKeyExW, RegSetKeyValueW,
    };
    use windows::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
    use windows::core::{HSTRING, PCWSTR};

    const ARCHIVE_EXTS: &[&str] = &[
        ".7z", ".zip", ".tar", ".gz", ".tgz", ".bz2", ".tbz", ".tbz2", ".xz", ".txz", ".zst", ".tzst", ".rar",
        ".jar",
    ];
    /// Targets of the "add" verb: all files and all folders.
    const ADD_ROOTS: &[&str] = &["*", "Directory"];
    const ADD_VERB: &str = "PackCraft.Add";
    const ARCHIVE_VERB: &str = "PackCraft.Archive";
    const BASE: &str = "Software\\Classes";

    fn check(e: WIN32_ERROR) -> Result<(), String> {
        if e == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(format!("Registry error {}", e.0))
        }
    }

    fn set(key: &str, name: Option<&str>, value: &str) -> Result<(), String> {
        let key = HSTRING::from(key);
        let name = name.map(HSTRING::from);
        let data: Vec<u16> = value.encode_utf16().chain(Some(0)).collect();
        let bytes = unsafe { std::slice::from_raw_parts(data.as_ptr() as *const u8, data.len() * 2) };
        check(unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                &key,
                name.as_ref().map(|n| PCWSTR(n.as_ptr())).unwrap_or(PCWSTR::null()),
                REG_SZ.0,
                Some(bytes.as_ptr() as *const _),
                bytes.len() as u32,
            )
        })
    }

    /// A cascading "PackCraft" menu entry with the given sub-items `(id, label, args)`.
    fn submenu(
        parent: &str,
        applies_to: Option<&str>,
        exe: &str,
        items: &[(&str, &str, &str)],
    ) -> Result<(), String> {
        let icon = format!("\"{exe}\",0");
        set(parent, Some("MUIVerb"), "PackCraft")?;
        set(parent, Some("Icon"), &icon)?;
        set(parent, Some("SubCommands"), "")?;
        if let Some(q) = applies_to {
            set(parent, Some("AppliesTo"), q)?;
        }
        for (id, label, args) in items {
            // Explorer starts one process per selected item; `coalesce` merges them.
            let key = format!("{parent}\\shell\\{id}");
            set(&key, None, label)?;
            set(&key, Some("Icon"), &icon)?;
            set(&format!("{key}\\command"), None, &format!("\"{exe}\" {args}"))?;
        }
        Ok(())
    }

    pub fn register() -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let exe = exe.to_string_lossy().trim_start_matches(r"\?\").to_string();
        // Start clean so renamed/removed verbs from older versions do not linger.
        let _ = unregister_quiet();
        let uk = !crate::i18n::is_en();
        let add = if uk { "Додати до архіву…" } else { "Add to archive…" };
        let open = if uk { "Відкрити" } else { "Open" };
        let here = if uk { "Видобути тут" } else { "Extract here" };
        let to = if uk { "Видобути в папку" } else { "Extract to folder" };
        let add_item = ("4Add", add, "--add \"%1\"");

        // Plain files (archives get their own, fuller submenu below) and folders.
        let not_archive = format!(
            "NOT ({})",
            ARCHIVE_EXTS.iter().map(|e| format!("System.FileExtension:=\"{e}\"")).collect::<Vec<_>>().join(" OR ")
        );
        submenu(&format!("{BASE}\\*\\shell\\{ADD_VERB}"), Some(&not_archive), &exe, &[add_item])?;
        submenu(&format!("{BASE}\\Directory\\shell\\{ADD_VERB}"), None, &exe, &[add_item])?;
        for ext in ARCHIVE_EXTS {
            let parent = format!("{BASE}\\SystemFileAssociations\\{ext}\\shell\\{ARCHIVE_VERB}");
            let items = [
                ("1Open", open, "--open \"%1\""),
                ("2ExtractHere", here, "--extract-here \"%1\""),
                ("3ExtractTo", to, "--extract-to \"%1\""),
                add_item,
            ];
            submenu(&parent, None, &exe, &items)?;
        }
        notify();
        Ok(())
    }

    fn delete_tree(key: &str) -> Result<(), String> {
        let key = HSTRING::from(key);
        let e = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &key) };
        if e == ERROR_FILE_NOT_FOUND { Ok(()) } else { check(e) }
    }

    fn unregister_quiet() -> Result<(), String> {
        let mut first_err = Ok(());
        let mut del = |k: String| {
            if let Err(e) = delete_tree(&k) {
                first_err = Err(e);
            }
        };
        for root in ADD_ROOTS {
            del(format!("{BASE}\\{root}\\shell\\{ADD_VERB}"));
        }
        for ext in ARCHIVE_EXTS {
            let shell = format!("{BASE}\\SystemFileAssociations\\{ext}\\shell");
            del(format!("{shell}\\{ARCHIVE_VERB}"));
            // Flat verbs registered by earlier versions.
            for id in ["Open", "ExtractHere", "ExtractTo"] {
                del(format!("{shell}\\PackCraft.{id}"));
            }
        }
        first_err
    }

    pub fn unregister() -> Result<(), String> {
        let r = unregister_quiet();
        notify();
        r
    }

    pub fn is_registered() -> bool {
        let key = HSTRING::from(format!("{BASE}\\*\\shell\\{ADD_VERB}"));
        let mut h = HKEY::default();
        let e = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, &key, None, KEY_READ, &mut h) };
        if e == ERROR_SUCCESS {
            unsafe {
                let _ = RegCloseKey(h);
            }
            true
        } else {
            false
        }
    }

    fn notify() {
        unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    }
}
