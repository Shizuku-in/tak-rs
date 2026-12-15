// SPDX-License-Identifier: MPL-2.0

use std::{fmt, io};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    Io(io::Error),
    InvalidInput(&'static str),
    InvalidData(&'static str),
    Unsupported(&'static str),
    CrcMismatch,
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
