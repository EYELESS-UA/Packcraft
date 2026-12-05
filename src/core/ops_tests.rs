//! Tests of the high-level operations that the round-trip tests in `ops.rs` do not cover:
//! updating an existing archive, hostile archives, broken multi-volume sets and cancellation.
//!
//! Hostile archives are assembled byte by byte (`build_zip`, `build_tar`): the writers of
//! the libraries refuse to produce `../x` or duplicate names, and a test must not depend on
//! what a library happens to sanitise.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::thread;
use std::time::{Duration, Instant};

use super::*;
use crate::core::volume::ArchiveSource;
use crate::core::{Level, Method, ReadOptions, WriteOptions, open_archive};
use crate::worker::{
    OverwriteAnswer, OverwriteMode, Progress, ProgressSnapshot, TaskEvent, TaskKind, TaskOutput, TaskCtx, WorkerPool,
};

// ---------------------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------------------

static NEXT: AtomicUsize = AtomicUsize::new(0);

/// Unique scratch directory, removed on drop (also when the test panics).
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("packcraft-t-{}-{}-{tag}", std::process::id(), NEXT.fetch_add(1, Relaxed)));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).expect("create temp dir");
        TempDir(p)
    }

    fn unique(&self, prefix: &str) -> PathBuf {
        self.0.join(format!("{prefix}-{}", NEXT.fetch_add(1, Relaxed)))
    }
}

impl std::ops::Deref for TempDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn put(path: &Path, data: impl AsRef<[u8]>) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir");
    }
    fs::write(path, data).expect("write file");
}

/// Deterministic incompressible bytes.
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

fn zeros_file(path: &Path, mib: usize) {
    use std::io::Write as _;
    let mut f = File::create(path).expect("create zeros file");
    let chunk = vec![0u8; 1 << 20];
    for _ in 0..mib {
        f.write_all(&chunk).expect("write zeros");
    }
}

/// Every regular file below `root` (absolute paths).
fn all_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let p = e.path();
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(p);
            } else {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

fn rel_slash(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .expect("inside root")
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

fn assert_no_leftovers(root: &Path) {
    let left: Vec<_> = all_files(root)
        .into_iter()
        .filter(|p| p.to_string_lossy().ends_with(".packcraft-tmp"))
        .collect();
    assert!(left.is_empty(), "temporary files left behind: {left:?}");
}

fn write_opts(format: ArchiveFormat) -> WriteOptions {
    let mut w = WriteOptions::defaults_for(format);
    w.threads = 2;
    w
}

fn create_req(dest: &Path, format: ArchiveFormat, inputs: Vec<PathBuf>) -> CreateRequest {
    CreateRequest {
        dest: dest.to_path_buf(),
        write: write_opts(format),
        split: None,
        inputs,
        base_in_archive: String::new(),
        update: None,
        delete_sources: false,
    }
}

/// Write `files` (relative `/` paths) under a fresh source folder; return the top-level inputs.
fn stage(tmp: &TempDir, files: &[(&str, &[u8])]) -> Vec<PathBuf> {
    let src = tmp.unique("src");
    let mut inputs: Vec<PathBuf> = Vec::new();
    for (rel, data) in files {
        put(&src.join(rel), data);
        let top = src.join(rel.split('/').next().expect("non-empty"));
        if !inputs.contains(&top) {
            inputs.push(top);
        }
    }
    inputs
}

fn make_archive(tmp: &TempDir, name: &str, format: ArchiveFormat, files: &[(&str, &[u8])]) -> PathBuf {
    let dest = tmp.join(name);
    let req = create_req(&dest, format, stage(tmp, files));
    create(&req, &TaskCtx::detached()).expect("create base archive");
    dest
}

fn update_archive(
    tmp: &TempDir,
    archive: &Path,
    format: ArchiveFormat,
    base: &str,
    files: &[(&str, &[u8])],
    password: Option<&str>,
    ctx: &TaskCtx,
) -> Result<CreateOutcome> {
    let inputs = stage(tmp, files);
    let read = ReadOptions {
        password: password.map(str::to_owned),
        ..Default::default()
    };
    let opened = open_archive(archive, read)?;
    let mut write = write_opts(format);
    write.password = password.map(str::to_owned);
    write.encrypt_names = password.is_some() && format == ArchiveFormat::SevenZ;
    create(
        &CreateRequest {
            dest: archive.to_path_buf(),
            write,
            split: None,
            inputs,
            base_in_archive: base.to_owned(),
            update: Some(opened),
            delete_sources: false,
        },
        ctx,
    )
}

fn extract_all(opened: &OpenedArchive, dest: &Path, overwrite: OverwriteMode, ctx: &TaskCtx) -> Result<ExtractStats> {
    extract(
        &ExtractRequest {
            archive: opened.clone(),
            dest: dest.to_path_buf(),
            selection: None,
            strip_prefix: String::new(),
            keep_paths: true,
            overwrite,
        },
        ctx,
    )
}

/// Open `archive`, check that it is internally consistent and return `path -> bytes` of every file.
fn contents(tmp: &TempDir, archive: &Path, password: Option<&str>) -> BTreeMap<String, Vec<u8>> {
    let read = ReadOptions {
        password: password.map(str::to_owned),
        ..Default::default()
    };
    let opened = open_archive(archive, read).expect("open archive");
    let mut seen = HashSet::new();
    for e in &opened.info.entries {
        assert!(seen.insert(e.path.clone()), "duplicate entry {:?} in {}", e.path, archive.display());
    }
    let ctx = TaskCtx::detached();
    let report = test(&opened, None, &ctx).expect("test archive");
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let out = tmp.unique("out");
    extract_all(&opened, &out, OverwriteMode::Overwrite, &ctx).expect("extract");
    all_files(&out)
        .into_iter()
        .map(|p| (rel_slash(&out, &p), fs::read(&p).expect("read extracted")))
        .collect()
}

fn map(files: &[(&str, &[u8])]) -> BTreeMap<String, Vec<u8>> {
    files.iter().map(|(n, d)| ((*n).to_owned(), d.to_vec())).collect()
}

/// Run `job` on a thread and request cancellation as soon as `cond` holds for its progress.
/// Returns the job's result and whether the cancellation was requested while it still ran.
fn cancel_when<T: Send + 'static>(
    ctx: &TaskCtx,
    cond: impl Fn(&ProgressSnapshot) -> bool,
    job: impl FnOnce(&TaskCtx) -> T + Send + 'static,
) -> (T, bool) {
    let worker_ctx = ctx.clone();
    let handle = thread::spawn(move || job(&worker_ctx));
    let started = Instant::now();
    let mut cancelled = false;
    while !handle.is_finished() {
        if cond(&ctx.progress.snapshot()) {
            ctx.progress.cancel();
            cancelled = true;
            break;
        }
        if started.elapsed() > Duration::from_secs(60) {
            ctx.progress.cancel();
            panic!("timed out waiting for the progress condition");
        }
        thread::sleep(Duration::from_micros(200));
    }
    (handle.join().expect("worker panicked"), cancelled)
}

fn cancelled_ctx() -> TaskCtx {
    let ctx = TaskCtx::detached();
    ctx.progress.cancel();
    ctx
}

/// Run an extraction-like job on the real worker pool, answering its overwrite questions.
/// Returns the paths it asked about and the job's message.
fn run_asking(
    answers: &[OverwriteAnswer],
    job: impl FnOnce(&TaskCtx) -> Result<String> + Send + 'static,
) -> (Vec<PathBuf>, Result<String>) {
    let mut pool = WorkerPool::new(egui::Context::default());
    let handle = pool.spawn(TaskKind::Extract, "test", move |ctx| {
        job(ctx).map(|m| TaskOutput::Done { message: Some(m) })
    });
    let mut answers = answers.iter().copied();
    let mut asked = Vec::new();
    loop {
        match handle.events.recv_timeout(Duration::from_secs(30)).expect("worker hung") {
            TaskEvent::Ask(Question::Overwrite { path, .. }, reply) => {
                asked.push(path);
                reply.send(answers.next().expect("more questions than prepared answers")).expect("reply");
            }
            TaskEvent::Finished(result) => {
                return (
                    asked,
                    result.map(|o| match o {
                        TaskOutput::Done { message } => message.unwrap_or_default(),
                        _ => String::new(),
                    }),
                );
            }
        }
    }
}

// --- raw archive builders ---------------------------------------------------------------

struct ZipEnt {
    name: Vec<u8>,
    method: u16,
    crc: u32,
    data: Vec<u8>,
    /// Sizes written into the headers (may lie).
    declared_size: u64,
    declared_packed: u64,
    zip64: bool,
}

impl ZipEnt {
    fn stored(name: &str, data: &[u8]) -> Self {
        ZipEnt {
            name: name.as_bytes().to_vec(),
            method: 0,
            crc: crc32fast::hash(data),
            data: data.to_vec(),
            declared_size: data.len() as u64,
            declared_packed: data.len() as u64,
            zip64: false,
        }
    }

    fn dir(name: &str) -> Self {
        Self::stored(name, b"")
    }
}

fn build_zip(entries: &[ZipEnt]) -> Vec<u8> {
    fn u16le(v: &mut Vec<u8>, x: u16) {
        v.extend(x.to_le_bytes());
    }
    fn u32le(v: &mut Vec<u8>, x: u32) {
        v.extend(x.to_le_bytes());
    }
    let mut out = Vec::new();
    let mut central = Vec::new();
    for e in entries {
        let offset = out.len() as u32;
        let (size32, packed32, extra) = if e.zip64 {
            let mut x = Vec::new();
            u16le(&mut x, 1);
            u16le(&mut x, 16);
            x.extend(e.declared_size.to_le_bytes());
            x.extend(e.declared_packed.to_le_bytes());
            (u32::MAX, u32::MAX, x)
        } else {
            (e.declared_size as u32, e.declared_packed as u32, Vec::new())
        };
        let version = if e.zip64 { 45 } else { 20 };
        // local file header
        u32le(&mut out, 0x0403_4b50);
        u16le(&mut out, version);
        u16le(&mut out, 0x0800); // UTF-8 names
        u16le(&mut out, e.method);
        u16le(&mut out, 0);
        u16le(&mut out, 0x21); // 1980-01-01
        u32le(&mut out, e.crc);
        u32le(&mut out, packed32);
        u32le(&mut out, size32);
        u16le(&mut out, e.name.len() as u16);
        u16le(&mut out, extra.len() as u16);
        out.extend(&e.name);
        out.extend(&extra);
        out.extend(&e.data);
        // central directory header
        u32le(&mut central, 0x0201_4b50);
        u16le(&mut central, version);
        u16le(&mut central, version);
        u16le(&mut central, 0x0800);
        u16le(&mut central, e.method);
        u16le(&mut central, 0);
        u16le(&mut central, 0x21);
        u32le(&mut central, e.crc);
        u32le(&mut central, packed32);
        u32le(&mut central, size32);
        u16le(&mut central, e.name.len() as u16);
        u16le(&mut central, extra.len() as u16);
        u16le(&mut central, 0); // comment
        u16le(&mut central, 0); // disk
        u16le(&mut central, 0); // internal attrs
        u32le(&mut central, 0); // external attrs
        u32le(&mut central, offset);
        central.extend(&e.name);
        central.extend(&extra);
    }
    let cd_offset = out.len() as u32;
    out.extend(&central);
    u32le(&mut out, 0x0605_4b50);
    u16le(&mut out, 0);
    u16le(&mut out, 0);
    u16le(&mut out, entries.len() as u16);
    u16le(&mut out, entries.len() as u16);
    u32le(&mut out, central.len() as u32);
    u32le(&mut out, cd_offset);
    u16le(&mut out, 0);
    out
}

fn build_tar(entries: &[(&str, tar::EntryType, &[u8], &str)]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for (name, kind, data, link) in entries {
        let mut h = tar::Header::new_gnu();
        {
            // Raw fields: `set_path` would refuse exactly the names we want to test.
            let old = h.as_old_mut();
            old.name[..name.len()].copy_from_slice(name.as_bytes());
            old.linkname[..link.len()].copy_from_slice(link.as_bytes());
        }
        h.set_entry_type(*kind);
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_mtime(1_000_000_000);
        h.set_cksum();
        b.append(&h, *data).expect("append");
    }
    b.into_inner().expect("finish tar")
}

fn file(name: &'static str, data: &'static [u8]) -> (&'static str, tar::EntryType, &'static [u8], &'static str) {
    (name, tar::EntryType::Regular, data, "")
}

fn open(path: &Path) -> OpenedArchive {
    open_archive(path, ReadOptions::default()).expect("open archive")
}

const MIB: usize = 1 << 20;

// ---------------------------------------------------------------------------------------
// updating an existing archive (`CreateRequest::update`)
// ---------------------------------------------------------------------------------------

#[test]
fn update_replaces_equal_names_and_adds_new_ones() {
    for format in [ArchiveFormat::Zip, ArchiveFormat::SevenZ, ArchiveFormat::TarGz, ArchiveFormat::TarZst] {
        let tmp = TempDir::new("upd");
        let archive = make_archive(
            &tmp,
            &format!("a.{}", format.extension()),
            format,
            &[("a.txt", b"old a"), ("b.txt", b"old b"), ("dir/c.txt", b"old c")],
        );
        let out = update_archive(&tmp, &archive, format, "", &[("a.txt", b"NEW A"), ("d.txt", b"new d")], None, &TaskCtx::detached())
            .unwrap_or_else(|e| panic!("{format:?}: {e}"));
        assert_eq!(out.paths, vec![archive.clone()], "{format:?}");
        assert!(out.warnings.is_empty(), "{format:?}: {:?}", out.warnings);
        assert_eq!(
            contents(&tmp, &archive, None),
            map(&[("a.txt", b"NEW A"), ("b.txt", b"old b"), ("dir/c.txt", b"old c"), ("d.txt", b"new d")]),
            "{format:?}"
        );
        assert_no_leftovers(&tmp);
    }
}

#[test]
fn update_twice_with_the_same_file_keeps_a_single_entry() {
    let tmp = TempDir::new("upd-twice");
    let archive = make_archive(&tmp, "a.zip", ArchiveFormat::Zip, &[("keep.txt", b"keep")]);
    for round in 0..3u8 {
        let data = [b'v', b'0' + round];
        update_archive(&tmp, &archive, ArchiveFormat::Zip, "", &[("same.txt", &data)], None, &TaskCtx::detached()).expect("update");
    }
    assert_eq!(contents(&tmp, &archive, None), map(&[("keep.txt", b"keep"), ("same.txt", b"v2")]));
}

#[test]
fn update_into_a_subfolder_of_the_archive() {
    let tmp = TempDir::new("upd-sub");
    let archive = make_archive(&tmp, "a.zip", ArchiveFormat::Zip, &[("root.txt", b"r"), ("docs/x.txt", b"old x")]);
    update_archive(
        &tmp,
        &archive,
        ArchiveFormat::Zip,
        "docs/sub",
        &[("x.txt", b"in sub"), ("pic/y.bin", b"y")],
        None,
        &TaskCtx::detached(),
    )
    .expect("update");
    assert_eq!(
        contents(&tmp, &archive, None),
        map(&[("root.txt", b"r"), ("docs/x.txt", b"old x"), ("docs/sub/x.txt", b"in sub"), ("docs/sub/pic/y.bin", b"y")])
    );
}

#[test]
fn update_with_a_folder_merges_without_duplicate_entries() {
    for format in [ArchiveFormat::Zip, ArchiveFormat::SevenZ, ArchiveFormat::Tar] {
        let tmp = TempDir::new("upd-dir");
        let archive = make_archive(
            &tmp,
            &format!("a.{}", format.extension()),
            format,
            &[("Папка/один.txt", b"1"), ("Папка/два.txt", b"2"), ("Папка/вкладена/три.txt", b"3")],
        );
        update_archive(
            &tmp,
            &archive,
            format,
            "",
            &[("Папка/два.txt", b"2 updated"), ("Папка/чотири.txt", b"4"), ("Папка/вкладена/п'ять.txt", b"5")],
            None,
            &TaskCtx::detached(),
        )
        .unwrap_or_else(|e| panic!("{format:?}: {e}"));
        // `contents` also asserts that no path occurs twice (folders included).
        assert_eq!(
            contents(&tmp, &archive, None),
            map(&[
                ("Папка/один.txt", b"1"),
                ("Папка/два.txt", b"2 updated"),
                ("Папка/чотири.txt", b"4"),
                ("Папка/вкладена/три.txt", b"3"),
                ("Папка/вкладена/п'ять.txt", b"5"),
            ]),
            "{format:?}"
        );
    }
}

#[test]
fn update_keeps_encryption() {
    for (format, name) in [(ArchiveFormat::Zip, "e.zip"), (ArchiveFormat::SevenZ, "e.7z")] {
        let tmp = TempDir::new("upd-enc");
        let inputs = stage(&tmp, &[("secret.txt", b"top secret"), ("other.txt", b"other")]);
        let archive = tmp.join(name);
        let mut req = create_req(&archive, format, inputs);
        req.write.password = Some("пароль".into());
        req.write.encrypt_names = format == ArchiveFormat::SevenZ;
        create(&req, &TaskCtx::detached()).expect("create encrypted");

        update_archive(&tmp, &archive, format, "", &[("added.txt", b"added"), ("other.txt", b"changed")], Some("пароль"), &TaskCtx::detached())
            .unwrap_or_else(|e| panic!("{format:?}: {e}"));

        let expected = map(&[("secret.txt", b"top secret"), ("other.txt", b"changed"), ("added.txt", b"added")]);
        assert_eq!(contents(&tmp, &archive, Some("пароль")), expected, "{format:?}");
        // Still protected: no password / wrong password must not give access.
        let no_pw = open_archive(&archive, ReadOptions::default());
        let wrong = open_archive(&archive, ReadOptions { password: Some("wrong".into()), ..Default::default() });
        for attempt in [no_pw, wrong] {
            match attempt {
                Err(_) => {}
                Ok(o) => {
                    let ctx = TaskCtx::detached();
                    let out = tmp.unique("denied");
                    assert!(extract_all(&o, &out, OverwriteMode::Overwrite, &ctx).is_err(), "{format:?}: extracted without the password");
                }
            }
        }
    }
}

#[test]
fn update_refuses_multivolume_archives_and_keeps_them() {
    let tmp = TempDir::new("upd-vol");
    let inputs = stage(&tmp, &[("data.bin", &noise(200 * 1024, 7))]);
    let base = tmp.join("v.7z");
    let mut req = create_req(&base, ArchiveFormat::SevenZ, inputs);
    req.write.level = Level::Store;
    req.split = Some(32 * 1024);
    let first = create(&req, &TaskCtx::detached()).expect("create split").paths;
    assert!(first.len() >= 4, "{first:?}");
    let before: Vec<_> = first.iter().map(|p| fs::read(p).expect("read volume")).collect();

    let err = update_archive(&tmp, &first[0], ArchiveFormat::SevenZ, "", &[("x.txt", b"x")], None, &TaskCtx::detached())
        .expect_err("multi-volume update must be refused");
    assert!(matches!(err, ArchiveError::Unsupported(_)), "{err:?}");
    for (p, bytes) in first.iter().zip(&before) {
        assert_eq!(&fs::read(p).expect("read volume"), bytes, "{} changed", p.display());
    }
    assert_no_leftovers(&tmp);
}

#[test]
fn update_of_a_single_stream_archive_fails_and_keeps_the_original() {
    let tmp = TempDir::new("upd-gz");
    let archive = make_archive(&tmp, "one.txt.gz", ArchiveFormat::Gz, &[("one.txt", b"only file")]);
    let before = fs::read(&archive).expect("read");
    let result = update_archive(&tmp, &archive, ArchiveFormat::Gz, "", &[("two.txt", b"second")], None, &TaskCtx::detached());
    assert!(result.is_err(), "a .gz cannot take a second file");
    assert_eq!(fs::read(&archive).expect("read"), before);
    assert_no_leftovers(&tmp);
}

#[test]
fn update_does_not_pack_the_archive_into_itself() {
    let tmp = TempDir::new("upd-self");
    let folder = tmp.join("work");
    put(&folder.join("a.txt"), "a");
    let archive = folder.join("out.zip");
    create(&create_req(&archive, ArchiveFormat::Zip, vec![folder.join("a.txt")]), &TaskCtx::detached()).expect("create");

    put(&folder.join("b.txt"), "b");
    let opened = open(&archive);
    let mut req = create_req(&archive, ArchiveFormat::Zip, vec![folder.clone()]);
    req.update = Some(opened);
    create(&req, &TaskCtx::detached()).expect("update with the folder that holds the archive");
    // The old top-level `a.txt` stays; the folder is added as `work/...`; the archive itself
    // (which lives in that folder) must never become a member.
    let names: Vec<String> = contents(&tmp, &archive, None).into_keys().collect();
    assert_eq!(names, ["a.txt", "work/a.txt", "work/b.txt"]);
}

// ---------------------------------------------------------------------------------------
// hostile archives
// ---------------------------------------------------------------------------------------

/// Names that try to leave the destination or hit Windows special cases.
const HOSTILE_NAMES: &[&str] = &[
    "../../evil1.txt",
    "..\\..\\evil2.txt",
    "/abs/evil3.txt",
    "\\\\server\\share\\evil4.txt",
    "C:\\evil5.txt",
    "C:/Windows/evil6.txt",
    "a/../../../evil7.txt",
    "./../evil8.txt",
    "evil9.txt:hidden-stream",
    "../../../../../../../../../../../../../../packcraft-escape-marker.txt",
    "CON",
    "nul.txt",
    "dir/AUX",
    "com1",
    "LPT1.log",
    "trailing-dot. ",
    "q?*<>|name.txt",
    "ok/normal.txt",
];

/// Nothing below `sandbox` may exist outside `dest`, except the `allowed` input files.
fn check_confined(sandbox: &Path, dest: &Path, allowed: &[&Path]) {
    for f in all_files(sandbox) {
        assert!(f.starts_with(dest) || allowed.contains(&f.as_path()), "extraction escaped the destination: {}", f.display());
    }
    for ancestor in dest.ancestors().skip(1) {
        assert!(!ancestor.join("packcraft-escape-marker.txt").exists(), "marker written to {}", ancestor.display());
    }
}

fn assert_no_reserved_names(dest: &Path) {
    for f in all_files(dest) {
        for comp in f.strip_prefix(dest).expect("inside").components() {
            let stem = comp.as_os_str().to_string_lossy().to_ascii_uppercase();
            let stem = stem.split('.').next().unwrap_or("").trim_end().to_owned();
            assert!(
                !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") && !(stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.as_bytes()[3].is_ascii_digit()),
                "reserved device name on disk: {}",
                f.display()
            );
        }
    }
}

/// Extract an archive full of `HOSTILE_NAMES` and check that everything stays inside `dest`
/// and that no payload is lost.
fn check_hostile_extract(tmp: &TempDir, archive: &Path, payloads: &[Vec<u8>]) {
    let _ = fs::remove_file(std::env::temp_dir().join("packcraft-escape-marker.txt"));
    let dest = tmp.join("x").join("y").join("dest");
    let opened = open(archive);
    let stats = extract_all(&opened, &dest, OverwriteMode::AutoRename, &TaskCtx::detached()).expect("extract hostile archive");
    check_confined(tmp, &dest, &[archive]);
    assert_no_reserved_names(&dest);
    assert_eq!(stats.files as usize, payloads.len(), "every file entry must be extracted somewhere safe");
    let found: Vec<Vec<u8>> = all_files(&dest).iter().map(|p| fs::read(p).expect("read")).collect();
    for p in payloads {
        assert!(found.contains(p), "payload {:?} was lost", String::from_utf8_lossy(p));
    }
}

#[test]
fn zip_slip_names_never_leave_the_destination_zip() {
    let tmp = TempDir::new("slip-zip");
    let payloads: Vec<Vec<u8>> = (0..HOSTILE_NAMES.len()).map(|i| format!("payload #{i}").into_bytes()).collect();
    let entries: Vec<ZipEnt> = HOSTILE_NAMES.iter().zip(&payloads).map(|(n, d)| ZipEnt::stored(n, d)).collect();
    let archive = tmp.join("evil.zip");
    put(&archive, build_zip(&entries));
    check_hostile_extract(&tmp, &archive, &payloads);
}

#[test]
fn zip_slip_names_never_leave_the_destination_tar() {
    let tmp = TempDir::new("slip-tar");
    let payloads: Vec<Vec<u8>> = (0..HOSTILE_NAMES.len()).map(|i| format!("payload #{i}").into_bytes()).collect();
    let entries: Vec<_> = HOSTILE_NAMES
        .iter()
        .zip(&payloads)
        .map(|(n, d)| (*n, tar::EntryType::Regular, d.as_slice(), ""))
        .collect();
    let archive = tmp.join("evil.tar");
    put(&archive, build_tar(&entries));
    check_hostile_extract(&tmp, &archive, &payloads);
}

#[test]
fn zip_slip_names_never_leave_the_destination_7z() {
    let tmp = TempDir::new("slip-7z");
    let payloads: Vec<Vec<u8>> = (0..HOSTILE_NAMES.len()).map(|i| format!("payload #{i}").into_bytes()).collect();
    let archive = tmp.join("evil.7z");
    let handler = handler_for(ArchiveFormat::SevenZ).expect("handler");
    let sink = VolumeWriter::create(&archive, None, Default::default()).expect("sink");
    let mut w = handler.writer(sink, &write_opts(ArchiveFormat::SevenZ)).expect("writer");
    for (name, data) in HOSTILE_NAMES.iter().zip(&payloads) {
        let meta = EntryMeta { size: data.len() as u64, ..Default::default() };
        w.add_file(name, &meta, &mut data.as_slice()).expect("add");
    }
    w.finish().expect("finish").commit().expect("commit");
    check_hostile_extract(&tmp, &archive, &payloads);
}

#[test]
fn hostile_directory_entries_stay_inside_the_destination() {
    let tmp = TempDir::new("slip-dirs");
    let archive = tmp.join("evil.zip");
    put(
        &archive,
        build_zip(&[
            ZipEnt::dir("../../outdir/"),
            ZipEnt::dir("/rooted/"),
            ZipEnt::dir("C:\\drive\\"),
            ZipEnt::dir("../"),
            ZipEnt::dir(".."),
            ZipEnt::dir("CON/"),
            ZipEnt::stored("../../outdir/f.txt", b"f"),
        ]),
    );
    let dest = tmp.join("x").join("y").join("dest");
    extract_all(&open(&archive), &dest, OverwriteMode::Overwrite, &TaskCtx::detached()).expect("extract");
    check_confined(&tmp, &dest, &[&archive]);
    assert_eq!(fs::read(dest.join("outdir").join("f.txt")).expect("read"), b"f");
    assert_no_reserved_names(&dest);
}

#[test]
fn hostile_names_are_also_safe_without_keeping_paths() {
    let tmp = TempDir::new("slip-flat");
    let archive = tmp.join("evil.zip");
    put(&archive, build_zip(&[ZipEnt::stored("../../flat.txt", b"1"), ZipEnt::stored("C:\\x\\flat2.txt", b"2")]));
    let dest = tmp.join("x").join("y").join("dest");
    let ereq = ExtractRequest {
        archive: open(&archive),
        dest: dest.clone(),
        selection: None,
        strip_prefix: String::new(),
        keep_paths: false,
        overwrite: OverwriteMode::Overwrite,
    };
    extract(&ereq, &TaskCtx::detached()).expect("extract");
    check_confined(&tmp, &dest, &[&archive]);
    assert_eq!(fs::read(dest.join("flat.txt")).expect("read"), b"1");
    assert_eq!(fs::read(dest.join("flat2.txt")).expect("read"), b"2");
}

#[test]
fn tar_symlinks_are_never_created_or_followed() {
    let tmp = TempDir::new("slip-link");
    let outside = tmp.join("outside");
    fs::create_dir_all(&outside).expect("mkdir");
    let target = outside.to_string_lossy().into_owned();
    let archive = tmp.join("evil.tar");
    put(
        &archive,
        build_tar(&[
            ("link", tar::EntryType::Symlink, b"", target.as_str()),
            ("hard", tar::EntryType::Link, b"", "/etc/passwd"),
            // If `link` had been created this would be written into `outside`.
            file("link/pwned.txt", b"pwned"),
            file("fine.txt", b"fine"),
        ]),
    );
    let dest = tmp.join("dest");
    extract_all(&open(&archive), &dest, OverwriteMode::Overwrite, &TaskCtx::detached()).expect("extract");
    assert!(all_files(&outside).is_empty(), "something was written through a symlink");
    assert!(fs::symlink_metadata(dest.join("link")).is_ok_and(|m| m.is_dir()), "`link` must be an ordinary folder");
    assert_eq!(fs::read(dest.join("link").join("pwned.txt")).expect("read"), b"pwned");
    assert_eq!(fs::read(dest.join("fine.txt")).expect("read"), b"fine");
}

#[test]
fn file_and_folder_with_the_same_name_fail_cleanly() {
    let cases: [(&str, [(&str, tar::EntryType, &[u8], &str); 2]); 2] = [
        // `a` is a file, then `a/b.txt` needs `a` to be a folder.
        ("file-then-dir", [file("a", b"file"), file("a/b.txt", b"nested")]),
        // `a/b.txt` first, then a file named `a`.
        ("dir-then-file", [file("a/b.txt", b"nested"), file("a", b"file")]),
    ];
    for (name, entries) in cases {
        let tmp = TempDir::new(name);
        let archive = tmp.join("clash.tar");
        put(&archive, build_tar(&entries));
        let dest = tmp.join("dest");
        let result = extract_all(&open(&archive), &dest, OverwriteMode::Overwrite, &TaskCtx::detached());
        assert!(result.is_err(), "{name}: the conflict must be reported, not ignored");
        check_confined(&tmp, &dest, &[&archive]);
        assert_no_leftovers(&tmp);
    }
}

#[test]
fn duplicate_names_follow_the_overwrite_mode() {
    let tmp = TempDir::new("dups");
    let archive = tmp.join("dups.tar");
    put(&archive, build_tar(&[file("x.txt", b"first"), file("x.txt", b"second"), file("x.txt", b"third")]));
    let opened = open(&archive);

    let run = |mode: OverwriteMode| {
        let dest = tmp.unique("dest");
        let stats = extract_all(&opened, &dest, mode, &TaskCtx::detached()).expect("extract");
        let files: BTreeMap<String, Vec<u8>> = all_files(&dest)
            .into_iter()
            .map(|p| (rel_slash(&dest, &p), fs::read(&p).expect("read")))
            .collect();
        (stats, files)
    };

    let (stats, files) = run(OverwriteMode::Overwrite);
    assert_eq!(files, map(&[("x.txt", b"third")]), "the last duplicate wins");
    assert_eq!(stats.files, 3);

    let (stats, files) = run(OverwriteMode::Skip);
    assert_eq!(files, map(&[("x.txt", b"first")]), "the first duplicate wins");
    assert_eq!((stats.files, stats.skipped), (1, 2));

    let (stats, files) = run(OverwriteMode::AutoRename);
    assert_eq!(files, map(&[("x.txt", b"first"), ("x (1).txt", b"second"), ("x (2).txt", b"third")]), "nothing may be lost");
    assert_eq!(stats.files, 3);
}

#[test]
fn names_differing_only_in_case_are_never_lost() {
    let tmp = TempDir::new("case");
    let archive = tmp.join("case.tar");
    put(&archive, build_tar(&[file("Readme.txt", b"one"), file("README.TXT", b"two")]));
    // Whether these collide depends on the file system; with auto-rename both survive anyway.
    let dest = tmp.join("dest");
    extract_all(&open(&archive), &dest, OverwriteMode::AutoRename, &TaskCtx::detached()).expect("extract");
    let mut data: Vec<Vec<u8>> = all_files(&dest).iter().map(|p| fs::read(p).expect("read")).collect();
    data.sort();
    assert_eq!(data, vec![b"one".to_vec(), b"two".to_vec()]);
}

#[test]
fn duplicate_names_in_a_zip_are_handled_without_losing_data() {
    let tmp = TempDir::new("dups-zip");
    let archive = tmp.join("dups.zip");
    put(&archive, build_zip(&[ZipEnt::stored("x.txt", b"first"), ZipEnt::stored("x.txt", b"second")]));
    // The zip library may reject such an archive or merge the duplicates into one entry.
    // Either is acceptable, but what the listing shows must be exactly what gets extracted:
    // nothing may be listed and then dropped, or extracted without being listed.
    let Ok(opened) = open_archive(&archive, ReadOptions::default()) else {
        return;
    };
    let listed = opened.info.entries.iter().filter(|e| !e.is_dir).count();
    assert!(listed >= 1);
    let dest = tmp.join("dest");
    let stats = extract_all(&opened, &dest, OverwriteMode::AutoRename, &TaskCtx::detached()).expect("extract");
    assert_eq!(stats.files as usize, listed);
    let data: Vec<Vec<u8>> = all_files(&dest).iter().map(|p| fs::read(p).expect("read")).collect();
    assert_eq!(data.len(), listed);
    for d in &data {
        assert!(d == b"first" || d == b"second", "unexpected content {d:?}");
    }
}

#[test]
fn colliding_input_names_do_not_corrupt_a_new_archive() {
    // `a/x.txt` and `b/x.txt` both become `x.txt` at the top level of the archive.
    for format in [ArchiveFormat::Zip, ArchiveFormat::SevenZ, ArchiveFormat::Tar] {
        let tmp = TempDir::new("collide");
        let a = tmp.join("a").join("x.txt");
        let b = tmp.join("b").join("x.txt");
        put(&a, "from a");
        put(&b, "from b");
        let dest = tmp.join(format!("out.{}", format.extension()));
        let result = create(&create_req(&dest, format, vec![a, b]), &TaskCtx::detached());
        match result {
            // Rejecting is fine, but then nothing may be left behind.
            Err(_) => {
                assert!(!dest.exists(), "{format:?}: a failed create must not leave an archive");
                assert_no_leftovers(&tmp);
            }
            // Accepting is fine only if the archive stays readable and both versions survive.
            Ok(out) => {
                let opened = open(&out.paths[0]);
                let report = test(&opened, None, &TaskCtx::detached()).expect("test");
                assert!(report.errors.is_empty(), "{format:?}: {:?}", report.errors);
                let extracted = tmp.unique("dest");
                extract_all(&opened, &extracted, OverwriteMode::AutoRename, &TaskCtx::detached()).expect("extract");
                let mut data: Vec<Vec<u8>> = all_files(&extracted).iter().map(|p| fs::read(p).expect("read")).collect();
                data.sort();
                assert_eq!(data, vec![b"from a".to_vec(), b"from b".to_vec()], "{format:?}");
            }
        }
    }
}

// --- bombs ------------------------------------------------------------------------------

#[test]
fn highly_compressible_archive_is_processed_as_a_stream() {
    // 48 MiB of zeros packs to a few dozen KiB: ratio > 1000:1.
    for format in [ArchiveFormat::Zip, ArchiveFormat::SevenZ, ArchiveFormat::TarGz] {
        let tmp = TempDir::new("bomb");
        let src = tmp.join("zeros.bin");
        zeros_file(&src, 48);
        let archive = tmp.join(format!("zeros.{}", format.extension()));
        let mut req = create_req(&archive, format, vec![src]);
        req.write.level = Level::Fast;
        create(&req, &TaskCtx::detached()).expect("create");
        let packed = fs::metadata(&archive).expect("meta").len();
        assert!(packed < 2 * MIB as u64, "{format:?}: {packed} bytes");

        let opened = open(&archive);
        let ctx = TaskCtx::detached();
        let report = test(&opened, None, &ctx).expect("test");
        assert!(report.errors.is_empty(), "{format:?}: {:?}", report.errors);
        assert_eq!(report.bytes, 48 * MIB as u64, "{format:?}");

        let dest = tmp.join("dest");
        let stats = extract_all(&opened, &dest, OverwriteMode::Overwrite, &ctx).expect("extract");
        assert_eq!(stats.bytes, 48 * MIB as u64, "{format:?}");
        assert_eq!(fs::metadata(dest.join("zeros.bin")).expect("meta").len(), 48 * MIB as u64);
    }
}

/// A deflate stream of `mib` MiB of zeros.
fn deflated_zeros(mib: usize) -> Vec<u8> {
    use std::io::Write as _;
    let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
    let chunk = vec![0u8; MIB];
    for _ in 0..mib {
        enc.write_all(&chunk).expect("deflate");
    }
    enc.finish().expect("finish deflate")
}

#[test]
fn entry_that_inflates_beyond_its_declared_size_is_rejected_and_cleaned_up() {
    let tmp = TempDir::new("liar");
    let archive = tmp.join("liar.zip");
    let packed = deflated_zeros(16);
    put(
        &archive,
        build_zip(&[ZipEnt {
            name: b"liar.bin".to_vec(),
            method: 8,
            crc: crc32fast::hash(&[0u8; 16]),
            data: packed.clone(),
            declared_size: 16,
            declared_packed: packed.len() as u64,
            zip64: false,
        }]),
    );
    let opened = open(&archive);

    let report = test(&opened, None, &TaskCtx::detached()).expect("test must not fail hard");
    assert!(!report.errors.is_empty(), "a lying header must be reported by the integrity test");

    let dest = tmp.join("dest");
    let result = extract_all(&opened, &dest, OverwriteMode::Overwrite, &TaskCtx::detached());
    match result {
        Err(_) => assert!(all_files(&dest).is_empty(), "no partial file may remain: {:?}", all_files(&dest)),
        Ok(_) => {
            // Only acceptable if the reader capped the output at the declared size.
            for f in all_files(&dest) {
                assert!(fs::metadata(&f).expect("meta").len() <= 16, "{} grew beyond the declared size", f.display());
            }
        }
    }
}

#[test]
fn absurd_declared_sizes_do_not_panic_the_size_accounting() {
    // Two entries claim 2^63 bytes each; summing the totals for the progress bar overflows u64.
    let tmp = TempDir::new("huge");
    let archive = tmp.join("huge.zip");
    let huge = |name: &str| ZipEnt {
        name: name.as_bytes().to_vec(),
        method: 0,
        crc: 0,
        data: Vec::new(),
        declared_size: 1 << 63,
        declared_packed: 0,
        zip64: true,
    };
    put(&archive, build_zip(&[huge("a.bin"), huge("b.bin")]));
    // Rejecting the archive is fine; panicking (a debug-build overflow) is not.
    let Ok(opened) = open_archive(&archive, ReadOptions::default()) else {
        return;
    };
    let ctx = TaskCtx::detached();
    let dest = tmp.join("dest");
    let _ = extract_all(&opened, &dest, OverwriteMode::Overwrite, &ctx);
    let _ = test(&opened, None, &ctx);
    let _ = delete_entries(&opened, &Selection::new(["a.bin".to_owned()]), &ctx);
    assert_no_leftovers(&tmp);
}

// ---------------------------------------------------------------------------------------
// missing / damaged volumes
// ---------------------------------------------------------------------------------------

fn split_archive(tmp: &TempDir) -> Vec<PathBuf> {
    let data = noise(300 * 1024, 42);
    let inputs = stage(tmp, &[("data.bin", &data), ("more/notes.txt", b"notes")]);
    let mut req = create_req(&tmp.join("vol.7z"), ArchiveFormat::SevenZ, inputs);
    req.write.level = Level::Store;
    req.write.method = Method::Lzma2;
    req.split = Some(32 * 1024);
    let paths = create(&req, &TaskCtx::detached()).expect("create split").paths;
    assert!(paths.len() >= 8, "need many volumes: {paths:?}");
    for (i, p) in paths.iter().enumerate() {
        assert!(p.to_string_lossy().ends_with(&format!(".7z.{:03}", i + 1)), "{p:?}");
    }
    paths
}

#[test]
fn intact_volume_set_is_detected_and_readable() {
    let tmp = TempDir::new("vol-ok");
    let vols = split_archive(&tmp);
    let src = ArchiveSource::new(&vols[0]);
    assert_eq!(src.volumes, vols);
    let got = contents(&tmp, &vols[0], None);
    assert_eq!(got["data.bin"], noise(300 * 1024, 42));
    assert_eq!(got["more/notes.txt"], b"notes");
}

#[test]
fn missing_volume_is_an_error_not_a_partial_listing() {
    for missing in [1usize, 3, 7] {
        let tmp = TempDir::new("vol-missing");
        let vols = split_archive(&tmp);
        fs::remove_file(&vols[missing]).expect("remove volume");
        // Index 7 is the last volume (with the header); index 1/3 are in the middle.
        let attempt = open_archive(&vols[0], ReadOptions::default());
        match attempt {
            Err(_) => {}
            Ok(opened) => {
                // If listing still works, extraction and the test must expose the damage.
                let ctx = TaskCtx::detached();
                let report = test(&opened, None, &ctx).expect("test");
                assert!(!report.errors.is_empty(), "volume {} missing but nothing was reported", missing + 1);
                let dest = tmp.join("dest");
                assert!(extract_all(&opened, &dest, OverwriteMode::Overwrite, &ctx).is_err());
            }
        }
        assert_no_leftovers(&tmp);
    }
}

#[test]
fn opening_a_later_volume_directly_is_refused() {
    let tmp = TempDir::new("vol-second");
    let vols = split_archive(&tmp);
    assert!(open_archive(&vols[1], ReadOptions::default()).is_err());
}

#[test]
fn volume_vanishing_after_listing_fails_the_extraction_cleanly() {
    let tmp = TempDir::new("vol-vanish");
    let vols = split_archive(&tmp);
    let opened = open(&vols[0]);
    assert_eq!(opened.source.volumes.len(), vols.len());
    // The listing is in memory; now the disk loses a volume (unplugged USB stick, antivirus...).
    fs::remove_file(&vols[2]).expect("remove volume");
    let ctx = TaskCtx::detached();

    let dest = tmp.join("dest");
    let err = extract_all(&opened, &dest, OverwriteMode::Overwrite, &ctx).expect_err("extraction must fail");
    assert!(!matches!(err, ArchiveError::Cancelled), "{err:?}");
    assert!(all_files(&dest).is_empty(), "no partial output: {:?}", all_files(&dest));

    let report = test(&opened, None, &ctx).expect("test reports instead of failing");
    assert!(!report.errors.is_empty());
}

#[test]
fn damaged_volume_is_detected_by_test_and_extract() {
    let tmp = TempDir::new("vol-damaged");
    let vols = split_archive(&tmp);
    // Same length (so every offset still matches and the header stays valid), wrong content.
    let mut bytes = fs::read(&vols[2]).expect("read");
    for b in bytes.iter_mut().skip(100).take(2000) {
        *b ^= 0xA5;
    }
    fs::write(&vols[2], bytes).expect("write");

    let opened = open(&vols[0]);
    let ctx = TaskCtx::detached();
    let report = test(&opened, None, &ctx).expect("test");
    assert!(!report.errors.is_empty(), "damage went unnoticed");
    let dest = tmp.join("dest");
    assert!(extract_all(&opened, &dest, OverwriteMode::Overwrite, &ctx).is_err());
}

#[test]
fn truncated_last_volume_cannot_be_opened() {
    let tmp = TempDir::new("vol-trunc");
    let vols = split_archive(&tmp);
    let last = vols.last().expect("volumes");
    let bytes = fs::read(last).expect("read");
    fs::write(last, &bytes[..bytes.len() / 2]).expect("truncate");
    assert!(open_archive(&vols[0], ReadOptions::default()).is_err());
}

// ---------------------------------------------------------------------------------------
// cancellation
// ---------------------------------------------------------------------------------------

#[test]
fn cancelled_before_start_creates_nothing() {
    for (format, split) in [
        (ArchiveFormat::Zip, None),
        (ArchiveFormat::SevenZ, None),
        (ArchiveFormat::SevenZ, Some(4096)),
        (ArchiveFormat::TarGz, None),
        (ArchiveFormat::Gz, None),
    ] {
        let tmp = TempDir::new("cancel-pre");
        let src = tmp.join("src");
        put(&src.join("f.bin"), noise(100_000, 3));
        let dest = tmp.join(format!("out.{}", format.extension()));
        let mut req = create_req(&dest, format, vec![src.join("f.bin")]);
        req.split = split;
        let err = create(&req, &cancelled_ctx()).expect_err("must be cancelled");
        assert!(matches!(err, ArchiveError::Cancelled), "{format:?}: {err:?}");
        let files = all_files(&tmp);
        assert_eq!(files, vec![src.join("f.bin")], "{format:?}/{split:?}: stray files {files:?}");
    }
}

#[test]
fn cancelled_during_create_leaves_no_archive_and_no_temporaries() {
    for (format, split) in [
        (ArchiveFormat::Zip, None),
        (ArchiveFormat::SevenZ, Some(256 * 1024)),
        (ArchiveFormat::TarZst, None),
    ] {
        let tmp = TempDir::new("cancel-create");
        let big = tmp.join("src").join("big.bin");
        fs::create_dir_all(big.parent().expect("parent")).expect("mkdir");
        zeros_file(&big, 64);
        let dest = tmp.join(format!("out.{}", format.extension()));
        let mut req = create_req(&dest, format, vec![big.clone()]);
        req.write.level = Level::Fast;
        req.split = split;

        let ctx = TaskCtx::detached();
        let (result, cancelled) = cancel_when(&ctx, |p| p.done >= 4 * MIB as u64, move |c| create(&req, c));
        assert!(cancelled, "{format:?}: the job finished before it could be cancelled");
        assert!(matches!(result, Err(ArchiveError::Cancelled)), "{format:?}: {:?}", result.map(|o| o.paths));
        assert_eq!(all_files(&tmp), vec![big.clone()], "{format:?}: stray files");
    }
}

#[test]
fn cancelled_update_keeps_the_original_archive_byte_for_byte() {
    for format in [ArchiveFormat::Zip, ArchiveFormat::SevenZ, ArchiveFormat::TarGz] {
        let tmp = TempDir::new("cancel-update");
        let archive = make_archive(
            &tmp,
            &format!("keep.{}", format.extension()),
            format,
            &[("one.txt", b"one"), ("dir/two.bin", &noise(50_000, 5))],
        );
        let before = fs::read(&archive).expect("read");

        let big_dir = tmp.join("bigsrc");
        fs::create_dir_all(&big_dir).expect("mkdir");
        let big = big_dir.join("big.bin");
        zeros_file(&big, 64);
        let opened = open(&archive);
        let mut write = write_opts(format);
        write.level = Level::Fast;
        let req = CreateRequest {
            dest: archive.clone(),
            write,
            split: None,
            inputs: vec![big],
            base_in_archive: String::new(),
            update: Some(opened),
            delete_sources: false,
        };
        let ctx = TaskCtx::detached();
        let (result, cancelled) = cancel_when(
            &ctx,
            |p| p.current == "big.bin" && p.file_done >= 2 * MIB as u64,
            move |c| create(&req, c),
        );
        assert!(cancelled, "{format:?}: finished before it could be cancelled");
        assert!(matches!(result, Err(ArchiveError::Cancelled)), "{format:?}: {:?}", result.map(|o| o.paths));
        assert_eq!(fs::read(&archive).expect("read"), before, "{format:?}: the archive was modified");
        assert_no_leftovers(&tmp);
        assert_eq!(contents(&tmp, &archive, None).len(), 2, "{format:?}");
    }
}

#[test]
fn cancelled_delete_rename_and_test_leave_the_archive_alone() {
    for format in [ArchiveFormat::Zip, ArchiveFormat::SevenZ, ArchiveFormat::Tar] {
        let tmp = TempDir::new("cancel-modify");
        let archive = make_archive(
            &tmp,
            &format!("m.{}", format.extension()),
            format,
            &[("a.txt", b"a"), ("b.txt", b"b"), ("dir/c.txt", b"c")],
        );
        let before = fs::read(&archive).expect("read");
        let opened = open(&archive);
        let ctx = cancelled_ctx();

        let err = delete_entries(&opened, &Selection::new(["a.txt".to_owned()]), &ctx).expect_err("delete");
        assert!(matches!(err, ArchiveError::Cancelled), "{format:?}: {err:?}");
        let err = rename_entry(&opened, "dir", "renamed", &ctx).expect_err("rename");
        assert!(matches!(err, ArchiveError::Cancelled), "{format:?}: {err:?}");
        let err = test(&opened, None, &ctx).map(|_| ()).expect_err("test");
        assert!(matches!(err, ArchiveError::Cancelled), "{format:?}: {err:?}");

        assert_eq!(fs::read(&archive).expect("read"), before, "{format:?}");
        assert_no_leftovers(&tmp);
    }
}

#[test]
fn cancelled_extraction_removes_the_partial_file() {
    let tmp = TempDir::new("cancel-extract");
    let src = tmp.join("src");
    fs::create_dir_all(&src).expect("mkdir");
    zeros_file(&src.join("big.bin"), 64);
    put(&src.join("small.txt"), "small");
    let archive = tmp.join("big.zip");
    create(&create_req(&archive, ArchiveFormat::Zip, vec![src.join("big.bin"), src.join("small.txt")]), &TaskCtx::detached())
        .expect("create");

    let opened = open(&archive);
    let dest = tmp.join("dest");
    let ctx = TaskCtx::detached();
    let (result, cancelled) = cancel_when(
        &ctx,
        |p| p.current == "big.bin" && p.file_done >= 2 * MIB as u64,
        {
            let dest = dest.clone();
            move |c| extract_all(&opened, &dest, OverwriteMode::Overwrite, c)
        },
    );
    assert!(cancelled, "finished before it could be cancelled");
    assert!(matches!(result, Err(ArchiveError::Cancelled)), "{:?}", result.map(|s| s.files));
    assert!(!dest.join("big.bin").exists(), "a half-written file must not stay on disk");
    assert!(!dest.join("small.txt").exists(), "nothing may be extracted after the cancellation");
}

#[test]
fn cancelled_overwrite_does_not_destroy_the_existing_file() {
    // The user chose to overwrite `big.bin`, then pressed Cancel halfway through.
    // They must be left with the old file or the complete new one — never with neither.
    let tmp = TempDir::new("cancel-overwrite");
    let src = tmp.join("src");
    fs::create_dir_all(&src).expect("mkdir");
    zeros_file(&src.join("big.bin"), 64);
    let archive = tmp.join("big.zip");
    create(&create_req(&archive, ArchiveFormat::Zip, vec![src.join("big.bin")]), &TaskCtx::detached()).expect("create");

    let dest = tmp.join("dest");
    put(&dest.join("big.bin"), "precious original");
    let opened = open(&archive);
    let ctx = TaskCtx::detached();
    let (result, cancelled) = cancel_when(
        &ctx,
        |p| p.current == "big.bin" && p.file_done >= 2 * MIB as u64,
        {
            let dest = dest.clone();
            move |c| extract_all(&opened, &dest, OverwriteMode::Overwrite, c)
        },
    );
    assert!(cancelled && matches!(result, Err(ArchiveError::Cancelled)));
    assert_eq!(fs::read(dest.join("big.bin")).expect("the original must still exist"), b"precious original");
    assert_no_leftovers(&tmp);
}

#[test]
fn answering_cancel_to_an_overwrite_question_stops_the_extraction() {
    let tmp = TempDir::new("cancel-ask");
    let archive = tmp.join("three.tar");
    put(&archive, build_tar(&[file("a.txt", b"A"), file("b.txt", b"B"), file("c.txt", b"C")]));
    let dest = tmp.join("dest");
    put(&dest.join("b.txt"), "existing b");
    let opened = open(&archive);

    let job_dest = dest.clone();
    let (asked, result) = run_asking(&[OverwriteAnswer::Cancel], move |ctx| {
        extract_all(&opened, &job_dest, OverwriteMode::Ask, ctx).map(|s| s.files.to_string())
    });
    assert!(matches!(result, Err(ArchiveError::Cancelled)), "{result:?}");
    assert_eq!(asked, vec![dest.join("b.txt")]);
    assert_eq!(fs::read(dest.join("a.txt")).expect("a"), b"A", "files before the question are kept");
    assert_eq!(fs::read(dest.join("b.txt")).expect("b"), b"existing b", "the file in question is untouched");
    assert!(!dest.join("c.txt").exists(), "nothing after the cancellation may be extracted");
}

#[test]
fn sticky_answers_are_asked_once_for_duplicates() {
    let tmp = TempDir::new("sticky");
    let archive = tmp.join("dups.tar");
    put(&archive, build_tar(&[file("x.txt", b"1"), file("x.txt", b"2"), file("x.txt", b"3")]));

    let cases: [(OverwriteAnswer, BTreeMap<String, Vec<u8>>); 3] = [
        (OverwriteAnswer::YesToAll, map(&[("x.txt", b"3")])),
        (OverwriteAnswer::NoToAll, map(&[("x.txt", b"1")])),
        (OverwriteAnswer::RenameAll, map(&[("x.txt", b"1"), ("x (1).txt", b"2"), ("x (2).txt", b"3")])),
    ];
    for (answer, expected) in cases {
        let dest = tmp.unique("dest");
        let opened = open(&archive);
        let job_dest = dest.clone();
        let (asked, result) = run_asking(&[answer], move |ctx| {
            extract_all(&opened, &job_dest, OverwriteMode::Ask, ctx).map(|s| s.files.to_string())
        });
        result.unwrap_or_else(|e| panic!("{answer:?}: {e}"));
        assert_eq!(asked.len(), 1, "{answer:?}: asked {asked:?}");
        let got: BTreeMap<String, Vec<u8>> = all_files(&dest)
            .into_iter()
            .map(|p| (rel_slash(&dest, &p), fs::read(&p).expect("read")))
            .collect();
        assert_eq!(got, expected, "{answer:?}");
    }
}

#[test]
fn cancelling_a_paused_task_does_not_deadlock() {
    let progress = std::sync::Arc::new(Progress::new());
    progress.set_paused(true);
    let (tx, rx) = std::sync::mpsc::channel();
    let p = progress.clone();
    thread::spawn(move || {
        let _ = tx.send(p.checkpoint());
    });
    assert!(rx.recv_timeout(Duration::from_millis(150)).is_err(), "a paused task must block");
    progress.cancel();
    let result = rx.recv_timeout(Duration::from_secs(5)).expect("cancel must wake a paused task");
    let err = ArchiveError::from(result.expect_err("cancelled"));
    assert!(matches!(err, ArchiveError::Cancelled));
    assert!(!progress.is_paused(), "cancel releases the pause");
}
