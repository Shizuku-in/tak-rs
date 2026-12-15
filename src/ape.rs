// SPDX-License-Identifier: MPL-2.0

//! `APEv2` tags stored after the last TAK frame.

use crate::{
    Error::{InvalidData, InvalidInput, Unsupported},
    Result,
};
use std::io::{Read, Seek, SeekFrom, Write};

const SIGNATURE: &[u8; 8] = b"APETAGEX";
const VERSION: u32 = 2000;
const HAS_HEADER: u32 = 1 << 31;
const IS_HEADER: u32 = 1 << 29;
const MAX_ITEMS: usize = 100;

/// A trailing `APEv2` tag containing up to 100 items.
///
/// Append a tag to the bytes returned by [`encode`](crate::encode) or the writer returned by [`Encoder::finish`](crate::Encoder::finish). A [`Decoder`](crate::Decoder) can read it before decoding audio.
///
/// # Examples
///
/// ```
/// use std::io::Cursor;
/// use tak::{ApeItem, ApeTag, ApeValue, Audio, Decoder};
///
/// let audio = Audio { rate: 48_000, channels: 1, bits: 16, samples: vec![1, 2, 3] };
/// let mut bytes = tak::encode(&audio)?;
/// let mut tag = ApeTag::default();
/// tag.items.push(ApeItem {
///     key: "Title".into(),
///     value: ApeValue::Text("Prelude".into()),
///     read_only: false,
/// });
/// tag.write(&mut bytes)?;
///
/// let mut decoder = Decoder::new(Cursor::new(bytes))?;
/// let saved = decoder.read_tags()?.unwrap();
/// assert_eq!(saved.text("title"), Some("Prelude"));
/// assert_eq!(decoder.position(), 0);
/// # Ok::<(), tak::Error>(())
/// ```
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ApeTag {
    /// Fields in file order. Keys are unique ignoring ASCII case.
    pub items: Vec<ApeItem>,
    /// Advisory read-only flag stored in the tag.
    pub read_only: bool,
}

/// One named `APEv2` field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApeItem {
    /// 2 to 255 printable ASCII characters, excluding `=`.
    pub key: String,
    /// Typed field contents.
    pub value: ApeValue,
    /// Advisory read-only flag stored in the field.
    pub read_only: bool,
}

/// Contents of an `APEv2` field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApeValue {
    /// Multiple text values are separated by NUL bytes.
    Text(String),
    /// Opaque bytes, such as embedded cover art.
    Binary(Vec<u8>),
    /// A reference to an external resource. It is never resolved.
    External(String),
}

fn word(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[..4].try_into().unwrap())
}

fn valid_key(key: &str) -> bool {
    (2..=255).contains(&key.len()) && key.bytes().all(|b| (32..=126).contains(&b) && b != b'=')
}

impl ApeTag {
    /// Maximum serialized size in bytes, excluding the optional header.
    pub const MAX_SIZE: usize = 16 * 1024 * 1024;

    /// Find a field by ASCII case-insensitive key.
    pub fn get(&self, key: &str) -> Option<&ApeValue> {
        self.items
            .iter()
            .find(|item| item.key.eq_ignore_ascii_case(key))
            .map(|item| &item.value)
    }

    /// Return a text field, preserving any NUL separators.
    pub fn text(&self, key: &str) -> Option<&str> {
        match self.get(key)? {
            ApeValue::Text(text) => Some(text),
            _ => None,
        }
    }

    /// Read a trailing tag, leaving the input at its original position.
    ///
    /// Looks for a footer at EOF or immediately before an `ID3v1` tag. Returns `Ok(None)` if neither location contains an APE footer.
    ///
    /// # Errors
    ///
    /// Returns [`Unsupported`] for another APE version, [`InvalidData`] for a malformed tag or [`Io`](crate::Error::Io) on a read or seek failure.
    pub fn read(input: &mut (impl Read + Seek)) -> Result<Option<Self>> {
        let position = input.stream_position()?;
        let result = Self::read_footer(input);
        input.seek(SeekFrom::Start(position))?;
        result
    }

    fn read_footer(input: &mut (impl Read + Seek)) -> Result<Option<Self>> {
        let mut end = input.seek(SeekFrom::End(0))?;
        if end < 32 {
            return Ok(None);
        }
        let mut footer = [0; 32];
        input.seek(SeekFrom::Start(end - 32))?;
        input.read_exact(&mut footer)?;
        if &footer[..8] != SIGNATURE {
            // An ID3v1 tag may follow the APE footer.
            if end < 160 {
                return Ok(None);
            }
            end -= 128;
            input.seek(SeekFrom::Start(end - 32))?;
            input.read_exact(&mut footer)?;
            let mut id = [0; 3];
            input.read_exact(&mut id)?;
            if &id != b"TAG" || &footer[..8] != SIGNATURE {
                return Ok(None);
            }
        }
        if word(&footer[8..]) != VERSION {
            return Err(Unsupported("unsupported APE tag version"));
        }
        let len = word(&footer[12..]) as usize;
        let count = word(&footer[16..]) as usize;
        let flags = word(&footer[20..]);
        if !(32..=Self::MAX_SIZE).contains(&len)
            || count > MAX_ITEMS
            || flags & !(HAS_HEADER | 1) != 0
        {
            return Err(InvalidData("invalid APEv2 footer"));
        }
        let header = flags & HAS_HEADER != 0;
        let start = end
            .checked_sub(len as u64 + if header { 32 } else { 0 })
            .ok_or(InvalidData("truncated APEv2 tag"))?;
        input.seek(SeekFrom::Start(start))?;
        if header {
            let mut head = [0; 32];
            input.read_exact(&mut head)?;
            footer[20..24].copy_from_slice(&(flags | IS_HEADER).to_le_bytes());
            if head[..24] != footer[..24] {
                return Err(InvalidData("APEv2 header and footer disagree"));
            }
        }

        let mut data = vec![0; len - 32];
        input.read_exact(&mut data)?;
        let mut data = data.as_slice();
        let mut tag = Self {
            read_only: flags & 1 != 0,
            items: Vec::with_capacity(count),
        };
        for _ in 0..count {
            let (header, rest) = data
                .split_at_checked(8)
                .ok_or(InvalidData("short APEv2 item"))?;
            let size = word(header) as usize;
            let flags = word(&header[4..]);
            let nul = rest
                .iter()
                .position(|&b| b == 0)
                .ok_or(InvalidData("missing APEv2 key"))?;
            let key =
                std::str::from_utf8(&rest[..nul]).map_err(|_| InvalidData("invalid APEv2 key"))?;
            if !valid_key(key) || tag.get(key).is_some() {
                return Err(InvalidData("invalid or duplicate APEv2 key"));
            }
            let (bytes, next) = rest[nul + 1..]
                .split_at_checked(size)
                .ok_or(InvalidData("short APEv2 value"))?;
            let string = || {
                String::from_utf8(bytes.to_vec())
                    .map_err(|_| InvalidData("invalid UTF-8 in APEv2 value"))
            };
            let value = match flags >> 1 {
                0 => ApeValue::Text(string()?),
                1 => ApeValue::Binary(bytes.to_vec()),
                2 => ApeValue::External(string()?),
                _ => return Err(InvalidData("invalid APEv2 item flags")),
            };
            tag.items.push(ApeItem {
                key: key.to_owned(),
                value,
                read_only: flags & 1 != 0,
            });
            data = next;
        }
        if !data.is_empty() {
            return Err(InvalidData("unexpected APEv2 tag length"));
        }
        Ok(Some(tag))
    }

    /// Write a header, all items and a footer at the current position.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidInput`] for invalid or duplicate keys, more than 100 items or a tag exceeding [`Self::MAX_SIZE`]. Propagates write failures.
    pub fn write(&self, out: &mut impl Write) -> Result<()> {
        if self.items.len() > MAX_ITEMS {
            return Err(InvalidInput("too many APEv2 items"));
        }
        let mut data = Vec::new();
        for (i, item) in self.items.iter().enumerate() {
            if !valid_key(&item.key)
                || self.items[..i]
                    .iter()
                    .any(|v| v.key.eq_ignore_ascii_case(&item.key))
            {
                return Err(InvalidInput("invalid or duplicate APEv2 key"));
            }
            let (kind, bytes) = match &item.value {
                ApeValue::Text(s) => (0, s.as_bytes()),
                ApeValue::Binary(b) => (1, b.as_slice()),
                ApeValue::External(s) => (2, s.as_bytes()),
            };
            if data.len() + 9 + item.key.len() + bytes.len() + 32 > Self::MAX_SIZE {
                return Err(InvalidInput("APEv2 tag too large"));
            }
            data.extend((bytes.len() as u32).to_le_bytes());
            data.extend(((kind << 1) | u32::from(item.read_only)).to_le_bytes());
            data.extend(item.key.as_bytes());
            data.push(0);
            data.extend(bytes);
        }
        let mut header = [0; 32];
        header[..8].copy_from_slice(SIGNATURE);
        header[8..12].copy_from_slice(&VERSION.to_le_bytes());
        header[12..16].copy_from_slice(&(data.len() as u32 + 32).to_le_bytes());
        header[16..20].copy_from_slice(&(self.items.len() as u32).to_le_bytes());
        let flags = HAS_HEADER | u32::from(self.read_only);
        header[20..24].copy_from_slice(&(flags | IS_HEADER).to_le_bytes());
        out.write_all(&header)?;
        out.write_all(&data)?;
        header[20..24].copy_from_slice(&flags.to_le_bytes());
        out.write_all(&header)?;
        Ok(())
    }
}
