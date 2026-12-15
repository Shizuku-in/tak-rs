// SPDX-License-Identifier: MPL-2.0

use std::{fmt, io};

/// Result of a TAK operation.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors from the codec, container and underlying I/O.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// An I/O operation failed, including unexpected end of input.
    Io(io::Error),
    /// Invalid parameters or PCM supplied by the caller.
    InvalidInput(&'static str),
    /// Malformed or inconsistent encoded data.
    InvalidData(&'static str),
    /// A format or feature the codec cannot process.
    Unsupported(&'static str),
    /// A metadata block, frame header or audio payload failed its CRC.
    CrcMismatch,
    /// The decoded PCM digest differs from the stored MD5.
    Md5Mismatch,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => e.fmt(f),
            Self::InvalidInput(s) | Self::InvalidData(s) | Self::Unsupported(s) => f.write_str(s),
            Self::CrcMismatch => f.write_str("CRC mismatch"),
            Self::Md5Mismatch => f.write_str("audio MD5 mismatch"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}
