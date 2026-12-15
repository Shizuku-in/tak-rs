// SPDX-License-Identifier: MPL-2.0

use std::io::Cursor;
use tak::{ApeItem, ApeTag, ApeValue, Decoder, cue_tracks};

const CUE: &str = "\u{feff}FILE \"audio.wav\" WAVE\r\n  TRACK 01 AUDIO\r\n    INDEX 01 00:00:00\r\n  TRACK 02 AUDIO\r\n    INDEX 00 00:00:00\r\n    INDEX 01 00:00:01\r\n";

#[test]
fn trailing_tags_and_track_selection_leave_audio_position_intact() {
    let tag = ApeTag {
        read_only: false,
        items: vec![
            ApeItem {
                key: "CueSheet".into(),
                value: ApeValue::Text(CUE.into()),
                read_only: false,
            },
            ApeItem {
                key: "Cover Art (Front)".into(),
                value: ApeValue::Binary(vec![0, 255, 1]),
                read_only: true,
            },
        ],
    };
    let mut data = include_bytes!("data/stereo.tak").to_vec();
    tag.write(&mut data).unwrap();
    data.extend(b"TAG");
    data.extend([0; 125]);
    let mut decoder = Decoder::new(Cursor::new(data)).unwrap();
    decoder.next_frame().unwrap().unwrap();
    let read = decoder.read_tags().unwrap().unwrap();
    assert_eq!(read, tag);
    let tracks = cue_tracks(read.text("CUESHEET").unwrap(), decoder.info()).unwrap();
    assert_eq!(tracks[0].end, Some(588));
    assert_eq!(tracks[1].start, 588);
    assert_eq!(tracks[1].end, Some(1037));
    assert_eq!(decoder.next_frame().unwrap().unwrap().len(), 1024);
    decoder.seek(tracks[1].start).unwrap();
    assert_eq!(
        decoder.next_frame().unwrap().unwrap().len(),
        (1024 - 588) * 2
    );
}

#[test]
fn cue_rejects_ambiguous_or_out_of_bounds_tracks() {
    let info = Decoder::new(include_bytes!("data/stereo.tak").as_slice())
        .unwrap()
        .info();
    for sheet in [
        CUE.replace("00:00:01", "00:00:00"),
        CUE.replace("00:00:01", "00:00:02"),
        CUE.replace("TRACK 02", "FILE \"other.wav\" WAVE\nTRACK 02"),
        CUE.replace("INDEX 01", "INDEX 00"),
    ] {
        assert!(cue_tracks(&sheet, info).is_err());
    }
}
