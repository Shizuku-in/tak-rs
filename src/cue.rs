// SPDX-License-Identifier: MPL-2.0

use crate::{
    Error::{InvalidData, Unsupported},
    Result, StreamInfo,
};

/// A single-file CUE track from INDEX 01 up to the next INDEX 01.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CueTrack {
    /// Track number as declared by the sheet.
    pub number: u8,
    /// Start sample per channel, inclusive.
    pub start: u64,
    /// End sample per channel, exclusive. May be unknown for the last track.
    pub end: Option<u64>,
}

fn position(time: &str, rate: u32) -> Option<u64> {
    let mut parts = time.split(':');
    let minutes = parts.next()?.parse::<u32>().ok()?;
    let seconds = parts.next()?.parse::<u32>().ok()?;
    let frames = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() || seconds >= 60 || frames >= 75 {
        return None;
    }
    let ticks = (u64::from(minutes) * 60 + u64::from(seconds)) * 75 + u64::from(frames);
    Some(ticks.checked_mul(u64::from(rate))? / 75)
}

/// Parse the audio tracks of a single-file cue sheet. FILE names are never opened.
pub fn cue_tracks(sheet: &str, info: StreamInfo) -> Result<Vec<CueTrack>> {
    let mut tracks: Vec<CueTrack> = Vec::new();
    let mut pending = None;
    let mut file = false;
    for line in sheet.trim_start_matches('\u{feff}').lines() {
        let mut fields = line.split_ascii_whitespace();
        let Some(kind) = fields.next() else { continue };
        if kind.eq_ignore_ascii_case("FILE") {
            if file || pending.is_some() || !tracks.is_empty() {
                return Err(Unsupported("multi-file cue sheets are unsupported"));
            }
            file = true;
        } else if kind.eq_ignore_ascii_case("TRACK") {
            if pending.is_some() {
                return Err(InvalidData("CUE track missing INDEX 01"));
            }
            let number = fields
                .next()
                .and_then(|s| s.parse::<u8>().ok())
                .filter(|&n| n != 0 && tracks.last().is_none_or(|t| n > t.number))
                .ok_or(InvalidData("invalid CUE track number"))?;
            if !fields
                .next()
                .is_some_and(|s| s.eq_ignore_ascii_case("AUDIO"))
            {
                return Err(Unsupported("expected an audio CUE track"));
            }
            pending = Some(number);
        } else if kind.eq_ignore_ascii_case("INDEX")
            && fields.next().is_some_and(|s| matches!(s, "01" | "1"))
        {
            let number = pending.take().ok_or(InvalidData("unexpected CUE index"))?;
            let start = fields
                .next()
                .and_then(|s| position(s, info.format.rate))
                .filter(|&s| info.total_samples.is_none_or(|n| s < n))
                .ok_or(InvalidData("invalid CUE position"))?;
            if let Some(last) = tracks.last_mut() {
                if start <= last.start {
                    return Err(InvalidData("unordered CUE tracks"));
                }
                last.end = Some(start);
            }
            tracks.push(CueTrack {
                number,
                start,
                end: info.total_samples,
            });
        }
    }
    if pending.is_some() || tracks.is_empty() {
        return Err(InvalidData("CUE track missing INDEX 01"));
    }
    Ok(tracks)
}
