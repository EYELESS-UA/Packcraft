//! Built-in performance test: compresses and decompresses synthetic text in memory
//! with every single-stream codec, using several threads, and reports the speed.

use std::io::{self, Cursor, Read, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::{Codec, Level};

pub const CODECS: [Codec; 4] = [Codec::Gzip, Codec::Bzip2, Codec::Xz, Codec::Zstd];

pub fn codec_label(c: Codec) -> &'static str {
    match c {
        Codec::Gzip => "gzip (deflate)",
        Codec::Bzip2 => "bzip2",
        Codec::Xz => "xz (LZMA2)",
        Codec::Zstd => "zstd",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Generate,
    Compress,
    Decompress,
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub threads: u32,
    /// Uncompressed bytes processed by each thread.
    pub bytes_per_thread: usize,
    pub level: Level,
}

/// 7-Zip-style rating in instructions per second (LZMA only).
#[derive(Clone, Copy, Debug)]
pub struct Rating {
    pub compress: f64,
    pub decompress: f64,
}

impl Rating {
    pub fn total(&self) -> f64 {
        (self.compress + self.decompress) / 2.0
    }
}

/// Same model as 7-Zip's benchmark: the cost of compressing one byte grows with the
/// dictionary size; decompression costs 220 commands per packed and 20 per unpacked byte.
pub fn lzma_rating(dict_size: u64, unpacked: f64, packed: f64, c_secs: f64, d_secs: f64) -> Rating {
    let t = (dict_size.max(1 << 18) as f64).log2() - 18.0;
    let per_byte = 1090.0 + t * t * 7.0;
    Rating {
        compress: unpacked * per_byte / c_secs,
        decompress: (packed * 220.0 + unpacked * 20.0) / d_secs,
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Row {
    /// Only set for xz (LZMA2), the codec 7-Zip rates.
    pub rating: Option<Rating>,
    pub codec: Codec,
    /// Compressed / original size.
    pub ratio: f64,
    /// Uncompressed bytes per second.
    pub compress_speed: f64,
    pub decompress_speed: f64,
}

#[derive(Default)]
pub struct State {
    pub rows: Vec<Row>,
    pub current: Option<(Codec, Phase)>,
    pub finished: bool,
    pub error: Option<String>,
    pub elapsed: Duration,
}

#[derive(Default)]
pub struct Shared {
    pub cancel: AtomicBool,
    pub state: Mutex<State>,
}

impl Shared {
    fn set_current(&self, c: Option<(Codec, Phase)>) {
        self.state.lock().unwrap().current = c;
    }
}

/// Deterministic pseudo-text: skewed word frequencies give a realistic ratio.
fn generate(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let words: Vec<Vec<u8>> = (0..2048)
        .map(|_| (0..2 + next() % 9).map(|_| b'a' + (next() % 26) as u8).collect())
        .collect();
    let mut out = Vec::with_capacity(len + 16);
    while out.len() < len {
        let a = next() % 2048;
        let b = next() % 2048;
        out.extend_from_slice(&words[(a.min(b)) as usize]);
        out.push(if next() % 12 == 0 { b'\n' } else { b' ' });
    }
    out.truncate(len);
    out
}

fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "cancelled")
}

fn write_chunks<W: Write>(w: &mut W, data: &[u8], cancel: &AtomicBool) -> io::Result<()> {
    for chunk in data.chunks(1 << 20) {
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled());
        }
        w.write_all(chunk)?;
    }
    Ok(())
}

pub fn compress(codec: Codec, level: Level, data: &[u8], cancel: &AtomicBool) -> io::Result<Vec<u8>> {
    let out = Vec::with_capacity(data.len() / 3);
    match codec {
        Codec::Gzip => {
            let mut e = flate2::write::GzEncoder::new(out, flate2::Compression::new(level.deflate()));
            write_chunks(&mut e, data, cancel)?;
            e.finish()
        }
        Codec::Bzip2 => {
            let mut e = bzip2::write::BzEncoder::new(out, bzip2::Compression::new(level.preset9().clamp(1, 9)));
            write_chunks(&mut e, data, cancel)?;
            e.finish()
        }
        Codec::Xz => {
            let mut e = lzma_rust2::XzWriter::new(out, lzma_rust2::XzOptions::with_preset(level.preset9()))?;
            write_chunks(&mut e, data, cancel)?;
            e.finish()
        }
        Codec::Zstd => {
            let mut e = zstd::stream::write::Encoder::new(out, level.zstd())?;
            write_chunks(&mut e, data, cancel)?;
            e.finish()
        }
    }
}

/// Decompress and return the number of bytes produced.
pub fn decompress(codec: Codec, packed: &[u8], cancel: &AtomicBool) -> io::Result<u64> {
    let raw: Box<dyn Read + '_> = Box::new(Cursor::new(packed));
    let mut r = super::tar_fmt::decoder(codec, raw).map_err(|e| io::Error::other(e.to_string()))?;
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled());
        }
        let n = r.read(&mut buf)?;
        if n == 0 {
            return Ok(total);
        }
        total += n as u64;
    }
}

fn run_inner(cfg: Config, shared: &Shared, on_update: &dyn Fn()) -> io::Result<()> {
    let threads = cfg.threads.max(1) as usize;
    let cancel = &shared.cancel;

    shared.set_current(Some((CODECS[0], Phase::Generate)));
    on_update();
    let inputs: Vec<Vec<u8>> = (0..threads).map(|i| generate(cfg.bytes_per_thread, i as u64 + 1)).collect();
    let total = (cfg.bytes_per_thread * threads) as f64;

    for codec in CODECS {
        shared.set_current(Some((codec, Phase::Compress)));
        on_update();
        let t = Instant::now();
        let packed: Vec<Vec<u8>> = std::thread::scope(|s| {
            inputs
                .iter()
                .map(|d| s.spawn(move || compress(codec, cfg.level, d, cancel)))
                .collect::<Vec<_>>()
                .into_iter()
                .map(|h| h.join().map_err(|_| io::Error::other("worker panicked"))?)
                .collect::<io::Result<Vec<_>>>()
        })?;
        let c_time = t.elapsed().as_secs_f64().max(1e-9);

        shared.set_current(Some((codec, Phase::Decompress)));
        on_update();
        let t = Instant::now();
        let produced: u64 = std::thread::scope(|s| {
            packed
                .iter()
                .map(|p| s.spawn(move || decompress(codec, p, cancel)))
                .collect::<Vec<_>>()
                .into_iter()
                .map(|h| h.join().map_err(|_| io::Error::other("worker panicked"))?)
                .sum::<io::Result<u64>>()
        })?;
        let d_time = t.elapsed().as_secs_f64().max(1e-9);
        if produced as f64 != total {
            return Err(io::Error::other(format!("{}: data mismatch after decompression", codec_label(codec))));
        }

        let packed_len: usize = packed.iter().map(Vec::len).sum();
        shared.state.lock().unwrap().rows.push(Row {
            codec,
            rating: (codec == Codec::Xz).then(|| {
                let dict = lzma_rust2::XzOptions::with_preset(cfg.level.preset9()).lzma_options.dict_size;
                lzma_rating(dict as u64, total, packed_len as f64, c_time, d_time)
            }),
            ratio: packed_len as f64 / total,
            compress_speed: total / c_time,
            decompress_speed: total / d_time,
        });
        on_update();
    }
    Ok(())
}

/// Run the whole test (blocking). Call from a background thread.
pub fn run(cfg: Config, shared: &Shared, on_update: &dyn Fn()) {
    let t = Instant::now();
    let res = run_inner(cfg, shared, on_update);
    let mut st = shared.state.lock().unwrap();
    st.current = None;
    st.finished = true;
    st.elapsed = t.elapsed();
    if let Err(e) = res
        && e.kind() != io::ErrorKind::Interrupted
    {
        st.error = Some(e.to_string());
    }
    drop(st);
    on_update();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_all_codecs() {
        let shared = Shared::default();
        let cfg = Config { threads: 2, bytes_per_thread: 256 * 1024, level: Level::Fast };
        run(cfg, &shared, &|| {});
        let st = shared.state.lock().unwrap();
        assert!(st.error.is_none(), "{:?}", st.error);
        assert_eq!(st.rows.len(), CODECS.len());
        for r in &st.rows {
            assert!(r.ratio > 0.0 && r.ratio < 1.0, "{:?}", r);
            assert!(r.compress_speed > 0.0 && r.decompress_speed > 0.0);
        }
    }

    #[test]
    fn cancel_stops_without_error() {
        let shared = Shared::default();
        shared.cancel.store(true, Ordering::Relaxed);
        run(Config { threads: 1, bytes_per_thread: 1 << 20, level: Level::Fast }, &shared, &|| {});
        let st = shared.state.lock().unwrap();
        assert!(st.finished && st.error.is_none() && st.rows.is_empty());
    }
}
