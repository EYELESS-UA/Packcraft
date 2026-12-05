//! Multi-volume ("split") archives in the 7-Zip style: the archive byte stream is
//! cut into `name.ext.001`, `name.ext.002`, ... files of a fixed size.
//!
//! [`VolumeWriter`] writes into temporary files and renames them into place on
//! [`VolumeWriter::commit`]; if dropped without commit, the temporaries are removed,
//! so a failed or cancelled operation never destroys an existing archive.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::error::{ArchiveError, Result};

/// Parse a volume size such as `100M`, `700M`, `4092M`, `1G`, `650MB`, `1440K`, `12345`.
pub fn parse_volume_size(s: &str) -> Option<u64> {
    let s = s.trim().to_ascii_uppercase().replace(' ', "");
    if s.is_empty() {
        return None;
    }
    let s = s.trim_end_matches('B');
    let (num, mul) = match s.chars().last()? {
        'K' => (&s[..s.len() - 1], 1u64 << 10),
        'M' => (&s[..s.len() - 1], 1u64 << 20),
        'G' => (&s[..s.len() - 1], 1u64 << 30),
        _ => (s, 1),
    };
    let num = num.replace(',', ".");
    let value: f64 = num.parse().ok()?;
    let bytes = (value * mul as f64) as u64;
    (bytes >= 1024).then_some(bytes)
}

fn volume_name(base: &Path, index: usize) -> PathBuf {
    let mut s = base.as_os_str().to_os_string();
    s.push(format!(".{:03}", index + 1));
    PathBuf::from(s)
}

/// Name of the temporary file a final file is written to before being renamed into place.
pub(super) fn temp_name(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(".packcraft-tmp");
    PathBuf::from(s)
}

/// Write + Seek sink that optionally splits its output into volumes.
pub struct VolumeWriter {
    final_base: PathBuf,
    split: Option<u64>,
    files: Vec<File>,
    /// (temporary path, final path)
    paths: Vec<(PathBuf, PathBuf)>,
    pos: u64,
    len: u64,
    written: Arc<AtomicU64>,
    committed: bool,
}

impl VolumeWriter {
    pub fn create(final_base: &Path, split: Option<u64>, written: Arc<AtomicU64>) -> Result<Self> {
        let mut w = VolumeWriter {
            final_base: final_base.to_path_buf(),
            split,
            files: Vec::new(),
            paths: Vec::new(),
            pos: 0,
            len: 0,
            written,
            committed: false,
        };
        w.ensure_volume(0)?;
        Ok(w)
    }

    fn ensure_volume(&mut self, index: usize) -> io::Result<()> {
        while self.files.len() <= index {
            let i = self.files.len();
            let final_path = match self.split {
                Some(_) => volume_name(&self.final_base, i),
                None => self.final_base.clone(),
            };
            let tmp = temp_name(&final_path);
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)?;
            self.files.push(file);
            self.paths.push((tmp, final_path));
        }
        Ok(())
    }

    /// Flush and move the temporary files to their final names.
    pub fn commit(mut self) -> Result<Vec<PathBuf>> {
        for f in &mut self.files {
            f.flush()
                .map_err(|e| ArchiveError::io(tr!("Не вдалося записати архів", "Cannot write archive"), e))?;
        }
        self.files.clear();
        let mut out = Vec::new();
        for (tmp, fin) in &self.paths {
            if fin.exists() {
                fs::remove_file(fin)
                    .map_err(|e| ArchiveError::io(trf!("Не вдалося замінити {}", "Cannot replace {}", fin.display()), e))?;
            }
            fs::rename(tmp, fin)
                .map_err(|e| ArchiveError::io(trf!("Не вдалося перейменувати {}", "Cannot rename {}", tmp.display()), e))?;
            out.push(fin.clone());
        }
        self.committed = true;
        Ok(out)
    }
}

impl Drop for VolumeWriter {
    fn drop(&mut self) {
        if !self.committed {
            self.files.clear();
            for (tmp, _) in &self.paths {
                let _ = fs::remove_file(tmp);
            }
        }
    }
}

impl Write for VolumeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let (index, offset, room) = match self.split {
            Some(size) => {
                let index = (self.pos / size) as usize;
                let offset = self.pos % size;
                (index, offset, (size - offset) as usize)
            }
            None => (0, self.pos, usize::MAX),
        };
        self.ensure_volume(index)?;
        let file = &mut self.files[index];
        file.seek(SeekFrom::Start(offset))?;
        let n = file.write(&buf[..buf.len().min(room)])?;
        self.pos += n as u64;
        if self.pos > self.len {
            self.len = self.pos;
            self.written.store(self.len, Ordering::Relaxed);
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        for f in &mut self.files {
            f.flush()?;
        }
        Ok(())
    }
}

impl Seek for VolumeWriter {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let new = match pos {
            SeekFrom::Start(p) => p as i128,
            SeekFrom::End(d) => self.len as i128 + d as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
        };
        if new < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "seek before start"));
        }
        self.pos = new as u64;
        Ok(self.pos)
    }
}

/// Where an archive lives on disk (one file or a set of volumes).
#[derive(Clone, Debug)]
pub struct ArchiveSource {
    /// The path the user opened (`a.7z` or `a.7z.001`).
    pub path: PathBuf,
    pub volumes: Vec<PathBuf>,
}

impl ArchiveSource {
    pub fn new(path: &Path) -> Self {
        let volumes = detect_volumes(path);
        ArchiveSource {
            path: path.to_path_buf(),
            volumes,
        }
    }

    pub fn is_multivolume(&self) -> bool {
        self.volumes.len() > 1
    }

    /// File name without the `.001` volume suffix.
    pub fn logical_name(&self) -> String {
        let name = self
            .path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        if self.is_multivolume() || is_first_volume_name(&name) {
            if let Some(stripped) = name.strip_suffix(".001") {
                return stripped.to_owned();
            }
        }
        name
    }

    pub fn total_size(&self) -> u64 {
        self.volumes
            .iter()
            .filter_map(|p| fs::metadata(p).ok())
            .map(|m| m.len())
            .sum()
    }

    pub fn open(&self) -> Result<VolumeReader> {
        VolumeReader::open(&self.volumes)
    }
}

fn is_first_volume_name(name: &str) -> bool {
    name.ends_with(".001")
}

fn detect_volumes(path: &Path) -> Vec<PathBuf> {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !is_first_volume_name(&name) {
        return vec![path.to_path_buf()];
    }
    let base = &name[..name.len() - 4];
    let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let mut out = vec![path.to_path_buf()];
    for i in 2..10_000 {
        let p = dir.join(format!("{base}.{i:03}"));
        if p.is_file() {
            out.push(p);
        } else {
            break;
        }
    }
    out
}

/// Read + Seek over the concatenation of all volumes.
pub struct VolumeReader {
    files: Vec<(File, u64, u64)>, // (file, start offset, len)
    total: u64,
    pos: u64,
}

impl VolumeReader {
    pub fn open(paths: &[PathBuf]) -> Result<Self> {
        let mut files = Vec::with_capacity(paths.len());
        let mut start = 0;
        for p in paths {
            let f = File::open(p)
                .map_err(|e| ArchiveError::io(trf!("Не вдалося відкрити {}", "Cannot open {}", p.display()), e))?;
            let len = f
                .metadata()
                .map_err(|e| ArchiveError::io(trf!("Не вдалося прочитати {}", "Cannot read {}", p.display()), e))?
                .len();
            files.push((f, start, len));
            start += len;
        }
        Ok(VolumeReader {
            files,
            total: start,
            pos: 0,
        })
    }
}

impl Read for VolumeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.total || buf.is_empty() {
            return Ok(0);
        }
        let idx = self
            .files
            .iter()
            .position(|(_, start, len)| self.pos < start + len)
            .unwrap_or(self.files.len().saturating_sub(1));
        let Some((file, start, len)) = self.files.get_mut(idx) else {
            return Ok(0);
        };
        let offset = self.pos - *start;
        file.seek(SeekFrom::Start(offset))?;
        let room = (*len - offset) as usize;
        let max = buf.len().min(room);
        let n = file.read(&mut buf[..max])?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for VolumeReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let new = match pos {
            SeekFrom::Start(p) => p as i128,
            SeekFrom::End(d) => self.total as i128 + d as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
        };
        if new < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "seek before start"));
        }
        self.pos = new as u64;
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_volume_size("100M"), Some(100 << 20));
        assert_eq!(parse_volume_size("1G"), Some(1 << 30));
        assert_eq!(parse_volume_size("1.5 MB"), Some(3 << 19));
        assert_eq!(parse_volume_size(""), None);
        assert_eq!(parse_volume_size("abc"), None);
    }

    #[test]
    fn split_roundtrip() {
        let dir = std::env::temp_dir().join(format!("packcraft-vol-test-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("tmp dir");
        let base = dir.join("data.bin");
        let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let mut w = VolumeWriter::create(&base, Some(4096), Arc::new(AtomicU64::new(0))).expect("create");
        w.write_all(&data).expect("write");
        w.seek(SeekFrom::Start(10)).expect("seek");
        w.write_all(b"HELLO").expect("patch");
        let paths = w.commit().expect("commit");
        assert_eq!(paths.len(), 3);
        let src = ArchiveSource::new(&paths[0]);
        assert_eq!(src.volumes.len(), 3);
        let mut r = src.open().expect("open");
        let mut back = Vec::new();
        r.read_to_end(&mut back).expect("read");
        let mut expected = data.clone();
        expected[10..15].copy_from_slice(b"HELLO");
        assert_eq!(back, expected);
        let _ = fs::remove_dir_all(&dir);
    }
}
