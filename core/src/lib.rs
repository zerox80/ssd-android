//! Access to exFAT partitions on USB drives.
//!
//! A drive is read-only until [`exfat::Volume::enable_writing`] has checked the
//! whole file system. After that, new files and folders can be created. There
//! is no code that deletes, renames or overwrites what is already there.

pub mod block;
pub mod exfat;
pub mod partition;
pub mod scsi;
pub mod session;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub mod usbfs;
pub mod write;
#[cfg(target_os = "android")]
mod jni;

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// USB or drive error.
    Device(String),
    /// Unexpected or damaged structures on the drive.
    Format(String),
    NotFound(String),
    Exists(String),
    /// No space left.
    Full,
    /// The request is not allowed, nothing was changed.
    Refused(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Device(m) | Error::Format(m) | Error::Refused(m) => f.write_str(m),
            Error::Exists(p) => write!(f, "Already exists: {p}"),
            Error::Full => f.write_str("There is not enough space on the drive"),
            Error::NotFound(p) => write!(f, "Not found: {p}"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T, E = Error> = std::result::Result<T, E>;

pub(crate) fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

pub(crate) fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

pub(crate) fn le64(b: &[u8], at: usize) -> u64 {
    u64::from(le32(b, at)) | u64::from(le32(b, at + 4)) << 32
}
