use std::io;

use thiserror::Error;

/// Errors produced by archive / filesystem operations.
///
/// Everything here is `Send` so it can travel from a worker thread to the UI.
#[derive(Debug, Error)]
pub enum ArchiveError {
    #[error("{m}", m = tr!("Потрібен пароль", "Password required"))]
    PasswordRequired,

    #[error("{m}", m = tr!("Невірний пароль або пошкоджені дані", "Wrong password or corrupted data"))]
    WrongPassword,

    #[error("{m}", m = tr!("Операцію скасовано", "Operation cancelled"))]
    Cancelled,

    #[error("{m}: {0}", m = tr!("Не підтримується", "Not supported"))]
    Unsupported(String),

    #[error("{m}: {0}", m = tr!("Невідомий або пошкоджений формат архіву", "Unknown or corrupted archive format"))]
    UnknownFormat(String),

    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },

    #[error("ZIP: {0}")]
    Zip(String),

    #[error("7z: {0}")]
    SevenZ(String),

    #[error("{0}")]
    Other(String),
}

pub type Result<T, E = ArchiveError> = std::result::Result<T, E>;

/// Marker message used for io::Error values that represent a user cancellation.
pub const CANCELLED_MARKER: &str = "packcraft: cancelled";

/// Must NOT be `ErrorKind::Interrupted`: `io::copy`, `read_exact`, `write_all` ... treat that
/// kind as "try again", so a cancelled task would spin forever inside the standard library.
pub fn cancelled_io() -> io::Error {
    io::Error::other(CANCELLED_MARKER)
}

/// Recognised by the marker alone: libraries may re-wrap the error and change its kind.
pub fn is_cancelled_io(e: &io::Error) -> bool {
    e.to_string().contains(CANCELLED_MARKER)
}

impl ArchiveError {
    pub fn io(context: impl Into<String>, source: io::Error) -> Self {
        if is_cancelled_io(&source) {
            return ArchiveError::Cancelled;
        }
        ArchiveError::Io {
            context: context.into(),
            source,
        }
    }

    pub fn other(msg: impl Into<String>) -> Self {
        ArchiveError::Other(msg.into())
    }
}

impl From<io::Error> for ArchiveError {
    fn from(e: io::Error) -> Self {
        if is_cancelled_io(&e) {
            return ArchiveError::Cancelled;
        }
        ArchiveError::Io {
            context: tr!("Помилка вводу/виводу", "I/O error").into(),
            source: e,
        }
    }
}

impl From<zip::result::ZipError> for ArchiveError {
    fn from(e: zip::result::ZipError) -> Self {
        use zip::result::ZipError;
        match e {
            ZipError::InvalidPassword => ArchiveError::WrongPassword,
            ZipError::Io(io) => io.into(),
            ZipError::UnsupportedArchive(msg) if msg.contains("assword") => {
                ArchiveError::PasswordRequired
            }
            other => ArchiveError::Zip(other.to_string()),
        }
    }
}

impl From<sevenz_rust2::Error> for ArchiveError {
    fn from(e: sevenz_rust2::Error) -> Self {
        use sevenz_rust2::Error as E;
        match e {
            E::PasswordRequired => ArchiveError::PasswordRequired,
            E::MaybeBadPassword(_) => ArchiveError::WrongPassword,
            E::Io(io, ctx) => {
                if is_cancelled_io(&io) {
                    ArchiveError::Cancelled
                } else {
                    ArchiveError::io(ctx.to_string(), io)
                }
            }
            E::FileOpen(io, path) => ArchiveError::io(path, io),
            other => ArchiveError::SevenZ(other.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::mpsc;
    use std::time::Duration;

    /// A reader that always reports a cancellation, like `ProgressReader` after "Cancel".
    struct Cancelled;

    impl Read for Cancelled {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(cancelled_io())
        }
    }

    /// Runs `f` on a thread; a hang is reported as a failure instead of blocking the suite.
    fn within_5s<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| panic!("{what} never returned: the cancellation error is being retried"))
    }

    #[test]
    fn cancellation_error_is_not_retried_by_std_copy() {
        // `io::copy` / `read_exact` silently retry on `ErrorKind::Interrupted`; if the
        // cancellation error had that kind, a cancelled task would spin forever.
        let err = within_5s("io::copy", || io::copy(&mut Cancelled, &mut io::sink()).expect_err("must fail"));
        assert!(is_cancelled_io(&err));
        let err = within_5s("read_exact", || Cancelled.read_exact(&mut [0u8; 8]).expect_err("must fail"));
        assert!(is_cancelled_io(&err));
        let err = within_5s("buffered io::copy", || {
            let mut w = io::BufWriter::with_capacity(1 << 16, io::sink());
            let e = io::copy(&mut Cancelled, &mut w).expect_err("must fail");
            let _ = w.flush();
            e
        });
        assert!(is_cancelled_io(&err));
    }

    #[test]
    fn cancellation_is_recognised_through_every_conversion() {
        assert!(matches!(ArchiveError::from(cancelled_io()), ArchiveError::Cancelled));
        assert!(matches!(ArchiveError::io("ctx", cancelled_io()), ArchiveError::Cancelled));
        assert!(matches!(ArchiveError::from(zip::result::ZipError::Io(cancelled_io())), ArchiveError::Cancelled));
        assert!(matches!(
            ArchiveError::from(sevenz_rust2::Error::Io(cancelled_io(), "x".into())),
            ArchiveError::Cancelled
        ));
        // Ordinary I/O errors stay ordinary, whatever their kind.
        for kind in [io::ErrorKind::Interrupted, io::ErrorKind::Other, io::ErrorKind::UnexpectedEof] {
            assert!(matches!(ArchiveError::from(io::Error::new(kind, "disk on fire")), ArchiveError::Io { .. }));
        }
    }
}
