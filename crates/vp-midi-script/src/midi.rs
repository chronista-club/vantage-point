//! 生 MIDI バイト列 ⇄ 構造化メッセージ変換および出力フレーム（純粋データ / 計算）。

use std::collections::BTreeMap;

/// 構造化 MIDI 入力メッセージの種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MidiMsgKind {
    Cc,
    NoteOn,
    NoteOff,
    PitchBend,
    ProgramChange,
    ChannelPressure,
    PolyPressure,
    SysEx,
}

impl MidiMsgKind {
    /// Luau テーブルの `msg.kind` 文字列表現。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cc => "cc",
            Self::NoteOn => "note_on",
            Self::NoteOff => "note_off",
            Self::PitchBend => "pitch_bend",
            Self::ProgramChange => "program_change",
            Self::ChannelPressure => "channel_pressure",
            Self::PolyPressure => "poly_pressure",
            Self::SysEx => "sysex",
        }
    }
}

/// 生 MIDI バイト列から変換した構造化メッセージ。
///
/// チャンネルは音楽機材・KORG 表記に合わせて 1-based（`1..=16`）に統一する。
/// Note On with velocity 0 (`9n kk 00`) は `NoteOff` に正規化する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MidiMsg {
    pub kind: MidiMsgKind,
    /// 1-based MIDI チャンネル（`1..=16`）。SysEx は `None`。
    pub channel: Option<u8>,
    pub cc: Option<u8>,
    pub note: Option<u8>,
    pub value: Option<u8>,
    pub velocity: Option<u8>,
    /// Pitch Bend（`-8192..=8191`）。
    pub bend: Option<i16>,
    /// SysEx の生バイト列（`0xF0 .. 0xF7` 含む）。
    pub bytes: Option<Vec<u8>>,
}

impl MidiMsg {
    fn empty(kind: MidiMsgKind, channel: Option<u8>) -> Self {
        Self {
            kind,
            channel,
            cc: None,
            note: None,
            value: None,
            velocity: None,
            bend: None,
            bytes: None,
        }
    }

    /// 生 MIDI バイト列を構造化メッセージへ変換する。未対応・不正長・リアルタイムメッセージは `None`。
    pub fn parse(raw: &[u8]) -> Option<Self> {
        let &status = raw.first()?;
        if status == 0xF0 {
            if raw.len() < 2 || *raw.last()? != 0xF7 {
                return None;
            }
            if raw[1..raw.len() - 1].iter().any(|&b| b >= 0x80) {
                return None;
            }
            let mut msg = Self::empty(MidiMsgKind::SysEx, None);
            msg.bytes = Some(raw.to_vec());
            return Some(msg);
        }
        if !(0x80..0xF0).contains(&status) {
            return None;
        }
        let kind_nibble = status & 0xF0;
        let channel = (status & 0x0F) + 1;
        match kind_nibble {
            0x80 => {
                if raw.len() != 3 || raw[1] >= 0x80 || raw[2] >= 0x80 {
                    return None;
                }
                let mut msg = Self::empty(MidiMsgKind::NoteOff, Some(channel));
                msg.note = Some(raw[1]);
                msg.velocity = Some(raw[2]);
                Some(msg)
            }
            0x90 => {
                if raw.len() != 3 || raw[1] >= 0x80 || raw[2] >= 0x80 {
                    return None;
                }
                let kind = if raw[2] == 0 {
                    MidiMsgKind::NoteOff
                } else {
                    MidiMsgKind::NoteOn
                };
                let mut msg = Self::empty(kind, Some(channel));
                msg.note = Some(raw[1]);
                msg.velocity = Some(raw[2]);
                Some(msg)
            }
            0xA0 => {
                if raw.len() != 3 || raw[1] >= 0x80 || raw[2] >= 0x80 {
                    return None;
                }
                let mut msg = Self::empty(MidiMsgKind::PolyPressure, Some(channel));
                msg.note = Some(raw[1]);
                msg.value = Some(raw[2]);
                Some(msg)
            }
            0xB0 => {
                if raw.len() != 3 || raw[1] >= 0x80 || raw[2] >= 0x80 {
                    return None;
                }
                let mut msg = Self::empty(MidiMsgKind::Cc, Some(channel));
                msg.cc = Some(raw[1]);
                msg.value = Some(raw[2]);
                Some(msg)
            }
            0xC0 => {
                if raw.len() != 2 || raw[1] >= 0x80 {
                    return None;
                }
                let mut msg = Self::empty(MidiMsgKind::ProgramChange, Some(channel));
                msg.value = Some(raw[1]);
                Some(msg)
            }
            0xD0 => {
                if raw.len() != 2 || raw[1] >= 0x80 {
                    return None;
                }
                let mut msg = Self::empty(MidiMsgKind::ChannelPressure, Some(channel));
                msg.value = Some(raw[1]);
                Some(msg)
            }
            0xE0 => {
                if raw.len() != 3 || raw[1] >= 0x80 || raw[2] >= 0x80 {
                    return None;
                }
                let raw14 = ((raw[2] as i16) << 7) | (raw[1] as i16);
                let mut msg = Self::empty(MidiMsgKind::PitchBend, Some(channel));
                msg.bend = Some(raw14 - 8192);
                Some(msg)
            }
            _ => None,
        }
    }
}

/// `LedReconciler` が差分比較に使う LED 出力キー（1-based チャンネル）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LedKey {
    Cc { channel: u8, cc: u8 },
    Note { channel: u8, note: u8 },
}

/// `render_leds(state, out)` が 1 tick で宣言した出力フレーム。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MidiOutFrame {
    /// 宣言された LED 出力（キー昇順で決定的に送信される）。
    pub leds: BTreeMap<LedKey, [u8; 3]>,
    /// 即時送出キューに積まれた SysEx 列。
    pub sysex: Vec<Vec<u8>>,
}

fn validate_channel(ch: u8) -> Result<u8, String> {
    if (1..=16).contains(&ch) {
        Ok(ch - 1)
    } else {
        Err(format!("channel must be in 1..=16, got {ch}"))
    }
}

fn validate_data7(name: &str, v: u8) -> Result<u8, String> {
    if v <= 127 {
        Ok(v)
    } else {
        Err(format!("{name} must be in 0..=127, got {v}"))
    }
}

impl MidiOutFrame {
    pub fn push_cc(&mut self, ch: u8, cc: u8, value: u8) -> Result<(), String> {
        let ch0 = validate_channel(ch)?;
        let cc = validate_data7("cc", cc)?;
        let value = validate_data7("value", value)?;
        self.leds
            .insert(LedKey::Cc { channel: ch, cc }, [0xB0 | ch0, cc, value]);
        Ok(())
    }

    pub fn push_note(&mut self, ch: u8, note: u8, velocity: u8) -> Result<(), String> {
        let ch0 = validate_channel(ch)?;
        let note = validate_data7("note", note)?;
        let velocity = validate_data7("velocity", velocity)?;
        self.leds.insert(
            LedKey::Note { channel: ch, note },
            [0x90 | ch0, note, velocity],
        );
        Ok(())
    }

    pub fn push_note_off(&mut self, ch: u8, note: u8, velocity: u8) -> Result<(), String> {
        let ch0 = validate_channel(ch)?;
        let note = validate_data7("note", note)?;
        let velocity = validate_data7("velocity", velocity)?;
        self.leds.insert(
            LedKey::Note { channel: ch, note },
            [0x80 | ch0, note, velocity],
        );
        Ok(())
    }

    pub fn push_sysex(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        if bytes.len() < 2 || bytes[0] != 0xF0 || *bytes.last().unwrap() != 0xF7 {
            return Err("sysex must start with 0xF0 and end with 0xF7".into());
        }
        if bytes[1..bytes.len() - 1].iter().any(|&b| b >= 0x80) {
            return Err("sysex payload bytes must be 7-bit (0..=127)".into());
        }
        self.sysex.push(bytes);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cc_with_1_based_channel() {
        let msg = MidiMsg::parse(&[0xB0, 32, 127]).expect("CC on ch1");
        assert_eq!(msg.kind, MidiMsgKind::Cc);
        assert_eq!(msg.channel, Some(1));
        assert_eq!(msg.cc, Some(32));
        assert_eq!(msg.value, Some(127));

        let ch16 = MidiMsg::parse(&[0xBF, 20, 0]).expect("CC on ch16");
        assert_eq!(ch16.channel, Some(16));
        assert_eq!(ch16.cc, Some(20));
        assert_eq!(ch16.value, Some(0));
    }

    #[test]
    fn normalizes_note_on_velocity_zero_to_note_off() {
        let on = MidiMsg::parse(&[0x92, 60, 100]).expect("note on");
        assert_eq!(on.kind, MidiMsgKind::NoteOn);
        assert_eq!(on.channel, Some(3));
        assert_eq!(on.note, Some(60));
        assert_eq!(on.velocity, Some(100));

        let off_via_zero = MidiMsg::parse(&[0x92, 60, 0]).expect("note on vel 0");
        assert_eq!(off_via_zero.kind, MidiMsgKind::NoteOff);
        assert_eq!(off_via_zero.channel, Some(3));
        assert_eq!(off_via_zero.note, Some(60));
        assert_eq!(off_via_zero.velocity, Some(0));

        let off = MidiMsg::parse(&[0x82, 60, 64]).expect("note off");
        assert_eq!(off.kind, MidiMsgKind::NoteOff);
        assert_eq!(off.velocity, Some(64));
    }

    #[test]
    fn parses_pitch_bend_program_pressure_and_sysex() {
        let center = MidiMsg::parse(&[0xE0, 0x00, 0x40]).expect("center bend");
        assert_eq!(center.kind, MidiMsgKind::PitchBend);
        assert_eq!(center.bend, Some(0));

        let min = MidiMsg::parse(&[0xE0, 0x00, 0x00]).expect("min bend");
        assert_eq!(min.bend, Some(-8192));

        let max = MidiMsg::parse(&[0xE0, 0x7F, 0x7F]).expect("max bend");
        assert_eq!(max.bend, Some(8191));

        let pc = MidiMsg::parse(&[0xC4, 12]).expect("program change");
        assert_eq!(pc.kind, MidiMsgKind::ProgramChange);
        assert_eq!(pc.channel, Some(5));
        assert_eq!(pc.value, Some(12));

        let cp = MidiMsg::parse(&[0xD1, 88]).expect("channel pressure");
        assert_eq!(cp.kind, MidiMsgKind::ChannelPressure);
        assert_eq!(cp.channel, Some(2));
        assert_eq!(cp.value, Some(88));

        let pp = MidiMsg::parse(&[0xA0, 64, 99]).expect("poly pressure");
        assert_eq!(pp.kind, MidiMsgKind::PolyPressure);
        assert_eq!(pp.note, Some(64));
        assert_eq!(pp.value, Some(99));

        let sx = MidiMsg::parse(&[0xF0, 0x42, 0x40, 0xF7]).expect("sysex");
        assert_eq!(sx.kind, MidiMsgKind::SysEx);
        assert_eq!(sx.channel, None);
        assert_eq!(sx.bytes, Some(vec![0xF0, 0x42, 0x40, 0xF7]));
    }

    #[test]
    fn ignores_malformed_or_realtime_messages() {
        assert_eq!(MidiMsg::parse(&[]), None);
        assert_eq!(MidiMsg::parse(&[0xF8]), None);
        assert_eq!(MidiMsg::parse(&[0xB0, 1]), None);
        assert_eq!(MidiMsg::parse(&[0xB0, 128, 0]), None);
        assert_eq!(MidiMsg::parse(&[0xF0, 0x42]), None);
        assert_eq!(MidiMsg::parse(&[0xF0, 0x80, 0xF7]), None);
    }

    #[test]
    fn midi_out_frame_validates_ranges_and_encodes_bytes() {
        let mut frame = MidiOutFrame::default();
        frame.push_cc(1, 32, 127).unwrap();
        frame.push_note(16, 60, 0).unwrap();
        frame.push_note_off(2, 61, 64).unwrap();
        frame.push_sysex(vec![0xF0, 0x42, 0xF7]).unwrap();

        assert_eq!(
            frame.leds.get(&LedKey::Cc { channel: 1, cc: 32 }),
            Some(&[0xB0, 32, 127])
        );
        assert_eq!(
            frame.leds.get(&LedKey::Note {
                channel: 16,
                note: 60
            }),
            Some(&[0x9F, 60, 0])
        );
        assert_eq!(
            frame.leds.get(&LedKey::Note {
                channel: 2,
                note: 61
            }),
            Some(&[0x81, 61, 64])
        );
        assert_eq!(frame.sysex, vec![vec![0xF0, 0x42, 0xF7]]);

        assert!(frame.push_cc(0, 32, 127).is_err());
        assert!(frame.push_cc(17, 32, 127).is_err());
        assert!(frame.push_cc(1, 128, 0).is_err());
        assert!(frame.push_cc(1, 32, 128).is_err());
        assert!(frame.push_sysex(vec![0x42, 0xF7]).is_err());
        assert!(frame.push_sysex(vec![0xF0, 0x80, 0xF7]).is_err());
    }
}
