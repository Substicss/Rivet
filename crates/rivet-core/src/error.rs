//! One error type whose message always says what failed and what to do next.

use std::fmt;
use std::io;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// Bad arguments or unsupported input.
    Usage,
    /// DNS, connect, timeouts, dropped connections after all retries.
    Network,
    /// TLS handshake or certificate validation.
    Tls,
    /// The server answered with an error status or a malformed response.
    Http,
    /// Local file system error.
    Disk,
    /// Not enough space on the destination volume.
    DiskFull,
    /// Hash mismatch.
    Integrity,
    /// Target file exists and the overwrite policy says not to touch it.
    Exists,
    /// Stopped by the user; partial data and resume state were kept.
    Interrupted,
    /// Cancelled by the user; partial data was rolled back.
    Cancelled,
    /// The file changed on the server mid-download (different validator/size).
    Changed,
    /// Anything else (e.g. the elevated helper couldn't be reached).
    Other,
}

#[derive(Debug)]
pub struct Error {
    pub kind: ErrorKind,
    pub message: String,
    pub source: Option<io::Error>,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            source: None,
        }
    }
    pub fn io(kind: ErrorKind, message: impl Into<String>, source: io::Error) -> Self {
        Self {
            kind,
            message: message.into(),
            source: Some(source),
        }
    }
    /// Map a disk I/O error, turning "disk full" into [`ErrorKind::DiskFull`].
    pub fn disk(what: impl Into<String>, e: io::Error) -> Self {
        if rivet_platform::storage::is_disk_full(&e) {
            Error::io(
                ErrorKind::DiskFull,
                format!(
                    "{}: the disk is full. Free some space or choose another destination",
                    what.into()
                ),
                e,
            )
        } else if e.kind() == io::ErrorKind::PermissionDenied {
            Error::io(
                ErrorKind::Disk,
                format!(
                    "{}: access denied. This location probably needs administrator rights; run from an elevated prompt, or choose a folder you own",
                    what.into()
                ),
                e,
            )
        } else {
            Error::io(ErrorKind::Disk, what, e)
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)?;
        if let Some(e) = &self.source {
            write!(f, " ({e})")?;
        }
        Ok(())
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_ref().map(|e| e as _)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_error_messages_say_what_to_do() {
        let e = Error::disk(
            "Couldn't create folder X",
            io::Error::from(io::ErrorKind::PermissionDenied),
        );
        assert!(e.message.contains("administrator"), "{e}");
        let e = Error::disk("Writing Y failed", io::Error::from_raw_os_error(112));
        assert_eq!(e.kind, ErrorKind::DiskFull);
    }
}
