//! Archive engine: format abstraction, metadata, streaming compression / extraction.

pub mod bench;
pub mod error;
pub mod hash;
pub mod names;
pub mod ops;
pub mod sevenz_fmt;
pub mod tar_fmt;
pub mod volume;
pub mod zip_fmt;

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;
use std::time::SystemTime;

use error::{ArchiveError, Result};
use names::NameEncoding;
use volume::{ArchiveSource, VolumeWriter};

use crate::worker::TaskCtx;

/// Supported container / stream formats.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ArchiveFormat {
    SevenZ,
    Zip,
    Tar,
    TarGz,
    TarBz2,
    TarXz,
    TarZst,
    Gz,
    Bz2,
    Xz,
    Zst,
    Rar,
}

/// Single-stream compression codecs (used by tar.* and bare .gz/.bz2/.xz/.zst).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Gzip,
    Bzip2,
    Xz,
    Zstd,
}

impl ArchiveFormat {
    /// Formats offered in the "Add to archive" dialog.
    pub const CREATABLE: [ArchiveFormat; 7] = [
        ArchiveFormat::SevenZ,
        ArchiveFormat::Zip,
        ArchiveFormat::Tar,
        ArchiveFormat::TarGz,
        ArchiveFormat::TarBz2,
        ArchiveFormat::TarXz,
        ArchiveFormat::TarZst,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ArchiveFormat::SevenZ => "7z",
            ArchiveFormat::Zip => "zip",
            ArchiveFormat::Tar => "tar",
            ArchiveFormat::TarGz => "tar.gz",
            ArchiveFormat::TarBz2 => "tar.bz2",
            ArchiveFormat::TarXz => "tar.xz",
            ArchiveFormat::TarZst => "tar.zst",
            ArchiveFormat::Gz => "gzip",
            ArchiveFormat::Bz2 => "bzip2",
            ArchiveFormat::Xz => "xz",
            ArchiveFormat::Zst => "zstd",
            ArchiveFormat::Rar => "rar",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            ArchiveFormat::SevenZ => "7z",
            ArchiveFormat::Zip => "zip",
            ArchiveFormat::Tar => "tar",
            ArchiveFormat::TarGz => "tar.gz",
            ArchiveFormat::TarBz2 => "tar.bz2",
            ArchiveFormat::TarXz => "tar.xz",
            ArchiveFormat::TarZst => "tar.zst",
            ArchiveFormat::Gz => "gz",
            ArchiveFormat::Bz2 => "bz2",
            ArchiveFormat::Xz => "xz",
            ArchiveFormat::Zst => "zst",
            ArchiveFormat::Rar => "rar",
        }
    }

    pub fn from_key(s: &str) -> Option<Self> {
        Self::CREATABLE.into_iter().find(|f| f.label() == s)
    }

    pub fn codec(self) -> Option<Codec> {
        match self {
            ArchiveFormat::TarGz | ArchiveFormat::Gz => Some(Codec::Gzip),
            ArchiveFormat::TarBz2 | ArchiveFormat::Bz2 => Some(Codec::Bzip2),
            ArchiveFormat::TarXz | ArchiveFormat::Xz => Some(Codec::Xz),
            ArchiveFormat::TarZst | ArchiveFormat::Zst => Some(Codec::Zstd),
            _ => None,
        }
    }

    pub fn is_tar(self) -> bool {
        matches!(
            self,
            ArchiveFormat::Tar
                | ArchiveFormat::TarGz
                | ArchiveFormat::TarBz2
                | ArchiveFormat::TarXz
                | ArchiveFormat::TarZst
        )
    }

    /// Can hold more than one file?
    pub fn is_multi_file(self) -> bool {
        !matches!(
            self,
            ArchiveFormat::Gz | ArchiveFormat::Bz2 | ArchiveFormat::Xz | ArchiveFormat::Zst
        )
    }

    pub fn supports_password(self) -> bool {
        matches!(self, ArchiveFormat::SevenZ | ArchiveFormat::Zip)
    }

    pub fn can_write(self) -> bool {
        self != ArchiveFormat::Rar
    }

    pub fn methods(self) -> &'static [Method] {
        match self {
            ArchiveFormat::SevenZ => &[
                Method::Lzma2,
                Method::Lzma,
                Method::Ppmd,
                Method::Bzip2,
                Method::Deflate,
            ],
            ArchiveFormat::Zip => &[Method::Deflate, Method::Zstd, Method::Bzip2],
            ArchiveFormat::Tar => &[Method::Store],
            ArchiveFormat::TarGz | ArchiveFormat::Gz => &[Method::Deflate],
            ArchiveFormat::TarBz2 | ArchiveFormat::Bz2 => &[Method::Bzip2],
            ArchiveFormat::TarXz | ArchiveFormat::Xz => &[Method::Lzma2],
            ArchiveFormat::TarZst | ArchiveFormat::Zst => &[Method::Zstd],
            ArchiveFormat::Rar => &[],
        }
    }

    pub fn supports_threads(self) -> bool {
        matches!(
            self,
            ArchiveFormat::SevenZ | ArchiveFormat::Zip | ArchiveFormat::TarXz | ArchiveFormat::Xz
        )
    }

    /// Strip a known archive extension from a file name (`a.tar.gz` -> `a`).
    pub fn strip_extension(name: &str) -> String {
        let lower = name.to_lowercase();
        let lower = lower.strip_suffix(".001").unwrap_or(&lower).to_owned();
        let name = if name.to_lowercase().ends_with(".001") {
            &name[..name.len() - 4]
        } else {
            name
        };
        for ext in [
            ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tgz", ".tbz2", ".tbz", ".txz",
            ".tzst", ".7z", ".zip", ".tar", ".gz", ".bz2", ".xz", ".zst", ".rar",
        ] {
            if lower.ends_with(ext) && name.len() > ext.len() {
                return name[..name.len() - ext.len()].to_owned();
            }
        }
        match name.rfind('.') {
            Some(i) if i > 0 => name[..i].to_owned(),
            _ => name.to_owned(),
        }
    }
}

/// Compression method shown in the "Add" dialog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Store,
    Lzma2,
    Lzma,
    Ppmd,
    Bzip2,
    Deflate,
    Zstd,
}

impl Method {
    pub fn label(self) -> &'static str {
        match self {
            Method::Store => tr!("Без стиснення", "Store"),
            Method::Lzma2 => "LZMA2",
            Method::Lzma => "LZMA",
            Method::Ppmd => "PPMd",
            Method::Bzip2 => "BZip2",
            Method::Deflate => "Deflate",
            Method::Zstd => "Zstandard",
        }
    }
}

/// Compression level (7-Zip-like scale).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Store,
    Fast,
    Normal,
    Maximum,
    Ultra,
}

impl Level {
    pub const ALL: [Level; 5] = [
        Level::Store,
        Level::Fast,
        Level::Normal,
        Level::Maximum,
        Level::Ultra,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Level::Store => tr!("Без стиснення", "Store"),
            Level::Fast => tr!("Швидкий", "Fast"),
            Level::Normal => tr!("Нормальний", "Normal"),
            Level::Maximum => tr!("Максимальний", "Maximum"),
            Level::Ultra => tr!("Ультра", "Ultra"),
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Level::Store => "store",
            Level::Fast => "fast",
            Level::Normal => "normal",
            Level::Maximum => "max",
            Level::Ultra => "ultra",
        }
    }

    pub fn from_key(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|l| l.key() == s)
    }

    /// Preset on the 0..=9 scale used by LZMA / xz / deflate / bzip2.
    pub fn preset9(self) -> u32 {
        match self {
            Level::Store => 0,
            Level::Fast => 1,
            Level::Normal => 5,
            Level::Maximum => 7,
            Level::Ultra => 9,
        }
    }

    pub fn deflate(self) -> u32 {
        match self {
            Level::Store => 0,
            Level::Fast => 1,
            Level::Normal => 6,
            Level::Maximum | Level::Ultra => 9,
        }
    }

    pub fn zstd(self) -> i32 {
        match self {
            Level::Store => 1,
            Level::Fast => 1,
            Level::Normal => 3,
            Level::Maximum => 12,
            Level::Ultra => 19,
        }
    }
}

/// Metadata of one entry inside an archive.
#[derive(Clone, Debug)]
pub struct EntryInfo {
    /// Position in the archive (handler specific).
    #[allow(dead_code)]
    pub index: usize,
    /// Normalised path with `/` separators.
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub packed_size: Option<u64>,
    pub modified: Option<SystemTime>,
    /// Windows / DOS attributes.
    pub attributes: Option<u32>,
    pub unix_mode: Option<u32>,
    pub crc32: Option<u32>,
    pub encrypted: bool,
    pub method: String,
}

/// Metadata needed to write an entry.
#[derive(Clone, Debug, Default)]
pub struct EntryMeta {
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub attributes: Option<u32>,
    pub unix_mode: Option<u32>,
}

impl From<&EntryInfo> for EntryMeta {
    fn from(e: &EntryInfo) -> Self {
        EntryMeta {
            size: e.size,
            modified: e.modified,
            attributes: e.attributes,
            unix_mode: e.unix_mode,
        }
    }
}

/// Result of listing an archive.
#[derive(Clone, Debug)]
pub struct ArchiveInfo {
    pub format: ArchiveFormat,
    pub entries: Vec<EntryInfo>,
    pub solid: bool,
    pub encrypted_headers: bool,
    pub has_encrypted: bool,
    pub physical_size: u64,
    pub comment: String,
}

/// A listed archive together with what was needed to open it.
#[derive(Clone, Debug)]
pub struct OpenedArchive {
    pub source: ArchiveSource,
    pub info: ArchiveInfo,
    pub read: ReadOptions,
}

#[derive(Clone, Debug, Default)]
pub struct ReadOptions {
    pub password: Option<String>,
    pub encoding: NameEncoding,
}

/// Options for writing a new archive.
#[derive(Clone, Debug)]
pub struct WriteOptions {
    pub format: ArchiveFormat,
    pub level: Level,
    pub method: Method,
    pub threads: u32,
    pub password: Option<String>,
    pub encrypt_names: bool,
    pub solid: bool,
}

impl WriteOptions {
    pub fn defaults_for(format: ArchiveFormat) -> Self {
        WriteOptions {
            format,
            level: Level::Normal,
            method: format.methods().first().copied().unwrap_or(Method::Store),
            threads: default_threads(),
            password: None,
            encrypt_names: false,
            solid: true,
        }
    }
}

pub fn default_threads() -> u32 {
    std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(1)
}

/// Visitor decision.
pub enum Visit {
    Continue,
    Stop,
}

/// Callback receiving every entry with its data (`None` for directories).
pub type EntryVisitor<'a> = dyn FnMut(&EntryInfo, Option<&mut dyn Read>) -> Result<Visit> + 'a;

/// Abstraction over one archive format.
pub trait ArchiveHandler: Send + Sync {
    /// Read the table of contents.
    fn list(&self, src: &ArchiveSource, opts: &ReadOptions) -> Result<ArchiveInfo>;

    /// Stream all entries in archive order.
    fn read_entries(
        &self,
        src: &ArchiveSource,
        opts: &ReadOptions,
        visit: &mut EntryVisitor<'_>,
    ) -> Result<()>;

    /// Start writing a new archive into `dst`.
    fn writer(&self, dst: VolumeWriter, opts: &WriteOptions) -> Result<Box<dyn EntryWriter>>;
}

/// A file taken from disk for packing.
#[derive(Clone, Debug)]
pub struct DiskFile {
    pub path: std::path::PathBuf,
    pub name: String,
    pub meta: EntryMeta,
}

/// Incremental archive writer.
pub trait EntryWriter {
    fn add_dir(&mut self, name: &str, meta: &EntryMeta) -> Result<()>;
    fn add_file(&mut self, name: &str, meta: &EntryMeta, data: &mut dyn Read) -> Result<()>;

    /// Add files from disk; formats that can compress in parallel override this.
    fn add_disk_files(&mut self, files: &[DiskFile], ctx: &TaskCtx) -> Result<()> {
        for f in files {
            ctx.checkpoint()?;
            ctx.progress.set_current(f.name.clone(), f.meta.size);
            let file = File::open(&f.path)
                .map_err(|e| ArchiveError::io(trf!("Не вдалося відкрити {}", "Cannot open {}", f.path.display()), e))?;
            let mut reader = ctx.reader(BufReader::with_capacity(1 << 20, file));
            self.add_file(&f.name, &f.meta, &mut reader)?;
            ctx.progress.file_finished();
        }
        Ok(())
    }

    /// Finish the archive and give the sink back for committing.
    fn finish(self: Box<Self>) -> Result<VolumeWriter>;
}

pub fn handler_for(format: ArchiveFormat) -> Result<Box<dyn ArchiveHandler>> {
    Ok(match format {
        ArchiveFormat::Zip => Box::new(zip_fmt::ZipHandler),
        ArchiveFormat::SevenZ => Box::new(sevenz_fmt::SevenZHandler),
        ArchiveFormat::Rar => {
            return Err(ArchiveError::Unsupported(
                tr!(
                    "RAR: ця збірка не містить бібліотеки unrar (потрібен C++ компілятор). \
                     Розпакуйте архів у WinRAR/7-Zip або зберіть програму з підтримкою unrar.",
                    "RAR: this build does not include the unrar library (a C++ compiler is required). \
                     Extract the archive with WinRAR/7-Zip or build the program with unrar support."
                )
                .into(),
            ));
        }
        f => Box::new(tar_fmt::TarHandler::new(f)),
    })
}

/// Detect the format of an archive by its signature (falls back to the extension).
pub fn detect_format(src: &ArchiveSource) -> Result<ArchiveFormat> {
    let mut head = [0u8; 600];
    let mut r = src.open()?;
    let mut n = 0;
    while n < head.len() {
        let k = r
            .read(&mut head[n..])
            .map_err(|e| ArchiveError::io(tr!("Не вдалося прочитати файл", "Cannot read file"), e))?;
        if k == 0 {
            break;
        }
        n += k;
    }
    let h = &head[..n];
    let fmt = if h.starts_with(b"7z\xBC\xAF\x27\x1C") {
        Some(ArchiveFormat::SevenZ)
    } else if h.starts_with(b"PK\x03\x04") || h.starts_with(b"PK\x05\x06") || h.starts_with(b"PK\x07\x08") {
        Some(ArchiveFormat::Zip)
    } else if h.starts_with(b"Rar!\x1A\x07") {
        Some(ArchiveFormat::Rar)
    } else if h.starts_with(&[0x1F, 0x8B]) {
        Some(tar_or(src, Codec::Gzip, ArchiveFormat::TarGz, ArchiveFormat::Gz))
    } else if h.starts_with(b"BZh") {
        Some(tar_or(src, Codec::Bzip2, ArchiveFormat::TarBz2, ArchiveFormat::Bz2))
    } else if h.starts_with(&[0xFD, b'7', b'z', b'X', b'Z', 0x00]) {
        Some(tar_or(src, Codec::Xz, ArchiveFormat::TarXz, ArchiveFormat::Xz))
    } else if h.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        Some(tar_or(src, Codec::Zstd, ArchiveFormat::TarZst, ArchiveFormat::Zst))
    } else if h.len() >= 262 && &h[257..262] == b"ustar" {
        Some(ArchiveFormat::Tar)
    } else {
        None
    };
    if let Some(f) = fmt {
        return Ok(f);
    }
    // Some zips (self-extracting, with prefix data) — try by extension.
    let name = src.logical_name().to_lowercase();
    if name.ends_with(".zip") || name.ends_with(".jar") || name.ends_with(".docx") {
        return Ok(ArchiveFormat::Zip);
    }
    if name.ends_with(".tar") {
        return Ok(ArchiveFormat::Tar);
    }
    Err(ArchiveError::UnknownFormat(src.logical_name()))
}

fn tar_or(src: &ArchiveSource, codec: Codec, tar: ArchiveFormat, bare: ArchiveFormat) -> ArchiveFormat {
    let name = src.logical_name().to_lowercase();
    if name.contains(".tar.") || [".tgz", ".tbz", ".tbz2", ".txz", ".tzst"].iter().any(|e| name.ends_with(e)) {
        return tar;
    }
    // Peek into the decompressed stream for a tar header.
    let peek = || -> Option<bool> {
        let r = src.open().ok()?;
        let mut dec = tar_fmt::decoder(codec, Box::new(BufReader::new(r))).ok()?;
        let mut buf = [0u8; 512];
        let mut n = 0;
        while n < buf.len() {
            let k = dec.read(&mut buf[n..]).ok()?;
            if k == 0 {
                break;
            }
            n += k;
        }
        Some(n >= 262 && &buf[257..262] == b"ustar")
    };
    if peek().unwrap_or(false) { tar } else { bare }
}

/// Is this path likely an archive we can open (by extension)?
pub fn looks_like_archive(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    [
        ".7z", ".zip", ".tar", ".gz", ".tgz", ".bz2", ".tbz", ".tbz2", ".xz", ".txz", ".zst",
        ".tzst", ".rar", ".7z.001", ".zip.001", ".jar",
    ]
    .iter()
    .any(|e| name.ends_with(e))
}

/// Open and list an archive.
pub fn open_archive(path: &Path, read: ReadOptions) -> Result<OpenedArchive> {
    let source = ArchiveSource::new(path);
    let format = detect_format(&source)?;
    let handler = handler_for(format)?;
    let mut info = handler.list(&source, &read)?;
    info.format = format;
    info.physical_size = source.total_size();
    Ok(OpenedArchive { source, info, read })
}

/// Convert a Windows FILETIME-like attribute set to the `RHSAD` string.
pub fn attr_string(attrs: Option<u32>, unix_mode: Option<u32>, is_dir: bool) -> String {
    if let Some(a) = attrs {
        let mut s = String::new();
        for (bit, ch) in [(0x1, 'R'), (0x2, 'H'), (0x4, 'S'), (0x10, 'D'), (0x20, 'A')] {
            if a & bit != 0 {
                s.push(ch);
            }
        }
        if s.is_empty() && is_dir {
            s.push('D');
        }
        return s;
    }
    if let Some(m) = unix_mode {
        let mut s = String::with_capacity(10);
        s.push(if is_dir { 'd' } else { '-' });
        for shift in [6, 3, 0] {
            let bits = (m >> shift) & 7;
            s.push(if bits & 4 != 0 { 'r' } else { '-' });
            s.push(if bits & 2 != 0 { 'w' } else { '-' });
            s.push(if bits & 1 != 0 { 'x' } else { '-' });
        }
        return s;
    }
    if is_dir { "D".into() } else { String::new() }
}
