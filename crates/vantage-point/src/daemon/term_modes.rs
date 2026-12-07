//! query の除去は replay だけに掛ける — live の program が問い合わせたなら応答が要る。
//! mode を無条件に OFF にしないのは、TUI が生きている pty に attach し直す時に mouse を奪わないため。

/// xterm.js に合わせ、protocol と encoding はそれぞれ「最後に set した 1 値」で、どれを reset しても
/// NONE / DEFAULT になる。独立 flag で持つと `?1006h` の後の `?1016l` で SGR を失う。
/// 1005 / 1015 は xterm.js が無視するので追わない（追うと SGR の上書きと誤認する）。
pub const MOUSE_PROTOCOLS: &[u16] = &[1000, 1002, 1003];
pub const MOUSE_ENCODINGS: &[u16] = &[1006, 1016];

const CARRY_MAX: usize = 32;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TermModeTracker {
    protocol: Option<u16>,
    encoding: Option<u16>,
    focus: bool,
    bracketed_paste: bool,
    carry: Vec<u8>,
}

impl TermModeTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn observe(&mut self, chunk: &[u8]) {
        let mut data = std::mem::take(&mut self.carry);
        data.extend_from_slice(chunk);
        let mut i = 0;
        while i < data.len() {
            if data[i] != 0x1b {
                i += 1;
                continue;
            }
            match parse_escape(&data[i..]) {
                Parsed::Complete(len, Some(seq)) => {
                    if let Seq::Csi {
                        private: Some(b'?'),
                        params,
                        intermediates,
                        final_byte,
                    } = &seq
                        && intermediates.is_empty()
                        && matches!(final_byte, b'h' | b'l')
                    {
                        for p in params {
                            self.apply(*p, *final_byte == b'h');
                        }
                    }
                    i += len;
                }
                Parsed::Complete(len, None) => i += len,
                Parsed::Incomplete => {
                    let tail = &data[i..];
                    self.carry = if tail.len() <= CARRY_MAX {
                        tail.to_vec()
                    } else {
                        Vec::new()
                    };
                    return;
                }
            }
        }
    }

    fn apply(&mut self, mode: u16, set: bool) {
        if MOUSE_PROTOCOLS.contains(&mode) {
            self.protocol = if set { Some(mode) } else { None };
        } else if MOUSE_ENCODINGS.contains(&mode) {
            self.encoding = if set { Some(mode) } else { None };
        } else if mode == 1004 {
            self.focus = set;
        } else if mode == 2004 {
            self.bracketed_paste = set;
        }
    }

    #[cfg(test)]
    pub fn state(&self) -> (Option<u16>, Option<u16>, bool, bool) {
        (
            self.protocol,
            self.encoding,
            self.focus,
            self.bracketed_paste,
        )
    }

    /// protocol / encoding は 1 値なので、代表の reset で確実に落としてから今の値を set し直す。
    pub fn replay_suffix(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64);
        out.extend_from_slice(b"\x1b[?1000l\x1b[?1006l");
        if let Some(p) = self.protocol {
            out.extend_from_slice(format!("\x1b[?{p}h").as_bytes());
        }
        if let Some(e) = self.encoding {
            out.extend_from_slice(format!("\x1b[?{e}h").as_bytes());
        }
        let flag = |on: bool| if on { 'h' } else { 'l' };
        out.extend_from_slice(format!("\x1b[?1004{}", flag(self.focus)).as_bytes());
        out.extend_from_slice(format!("\x1b[?2004{}", flag(self.bracketed_paste)).as_bytes());
        out
    }
}

pub fn strip_queries(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if data[i] != 0x1b {
            out.push(data[i]);
            i += 1;
            continue;
        }
        match parse_escape(&data[i..]) {
            Parsed::Complete(len, Some(seq)) => {
                if !seq.is_query() {
                    out.extend_from_slice(&data[i..i + len]);
                }
                i += len;
            }
            Parsed::Complete(len, None) => {
                out.extend_from_slice(&data[i..i + len]);
                i += len;
            }
            Parsed::Incomplete => {
                out.extend_from_slice(&data[i..]);
                break;
            }
        }
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
enum Seq {
    Csi {
        private: Option<u8>,
        params: Vec<u16>,
        intermediates: Vec<u8>,
        final_byte: u8,
    },
    Osc(Vec<u8>),
    Dcs(Vec<u8>),
    DecId,
}

impl Seq {
    fn is_query(&self) -> bool {
        match self {
            Seq::Csi {
                private,
                params,
                intermediates,
                final_byte,
            } => match (final_byte, private, intermediates.as_slice()) {
                (b'c', None | Some(b'>') | Some(b'='), []) => true,
                (b'n', None | Some(b'?'), []) => true,
                (b'q', Some(b'>'), []) => true,
                (b'p', None | Some(b'?'), [b'$']) => true,
                (b'u', Some(b'?'), []) => true,
                (b't', None, []) => matches!(params.first(), Some(14 | 16 | 18 | 19 | 20 | 21)),
                _ => false,
            },
            Seq::Osc(body) => {
                let s = String::from_utf8_lossy(body);
                let mut it = s.split(';');
                let num = it.next().unwrap_or("").parse::<u16>().ok();
                let rest: Vec<&str> = it.collect();
                match num {
                    Some(10..=19) => rest.first().is_some_and(|a| a.starts_with('?')),
                    Some(4) => rest.contains(&"?"),
                    _ => false,
                }
            }
            Seq::Dcs(body) => body.starts_with(b"$q") || body.starts_with(b"+q"),
            Seq::DecId => true,
        }
    }
}

enum Parsed {
    Complete(usize, Option<Seq>),
    Incomplete,
}

fn parse_escape(data: &[u8]) -> Parsed {
    debug_assert_eq!(data.first(), Some(&0x1b));
    let Some(&kind) = data.get(1) else {
        return Parsed::Incomplete;
    };
    match kind {
        b'[' => parse_csi(data),
        b']' => parse_string_seq(data).map_or(Parsed::Incomplete, |(len, body)| {
            Parsed::Complete(len, Some(Seq::Osc(body)))
        }),
        b'P' => parse_string_seq(data).map_or(Parsed::Incomplete, |(len, body)| {
            Parsed::Complete(len, Some(Seq::Dcs(body)))
        }),
        b'Z' => Parsed::Complete(2, Some(Seq::DecId)),
        b'(' | b')' | b'*' | b'+' => {
            if data.len() >= 3 {
                Parsed::Complete(3, None)
            } else {
                Parsed::Incomplete
            }
        }
        _ => Parsed::Complete(2, None),
    }
}

fn parse_csi(data: &[u8]) -> Parsed {
    let mut i = 2;
    let mut private = None;
    if let Some(&b) = data.get(i)
        && matches!(b, b'?' | b'>' | b'=' | b'<')
    {
        private = Some(b);
        i += 1;
    }
    let mut params = Vec::new();
    let mut cur: Option<u16> = None;
    loop {
        let Some(&b) = data.get(i) else {
            return Parsed::Incomplete;
        };
        match b {
            b'0'..=b'9' => {
                let d = u16::from(b - b'0');
                cur = Some(cur.unwrap_or(0).saturating_mul(10).saturating_add(d));
                i += 1;
            }
            b';' | b':' => {
                params.push(cur.take().unwrap_or(0));
                i += 1;
            }
            0x20..=0x2F => break,
            0x40..=0x7E => break,
            _ => return Parsed::Complete(1, None),
        }
    }
    if let Some(c) = cur {
        params.push(c);
    }
    let mut intermediates = Vec::new();
    loop {
        let Some(&b) = data.get(i) else {
            return Parsed::Incomplete;
        };
        match b {
            0x20..=0x2F => {
                intermediates.push(b);
                i += 1;
            }
            0x40..=0x7E => {
                return Parsed::Complete(
                    i + 1,
                    Some(Seq::Csi {
                        private,
                        params,
                        intermediates,
                        final_byte: b,
                    }),
                );
            }
            _ => return Parsed::Complete(1, None),
        }
    }
}

fn parse_string_seq(data: &[u8]) -> Option<(usize, Vec<u8>)> {
    let mut i = 2;
    while i < data.len() {
        match data[i] {
            0x07 => return Some((i + 1, data[2..i].to_vec())),
            0x1b if data.get(i + 1) == Some(&b'\\') => return Some((i + 2, data[2..i].to_vec())),
            _ => i += 1,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_every_query_kind_and_keeps_drawing() {
        let input = b"\x1b[31mred\x1b[0m\x1b[c\x1b[>c\x1b[=c\x1b[6n\x1b[?6n\x1b[5n\x1b[>q\x1b[?2004$p\x1b[2$p\x1b[?u\x1b[14t\x1b[18t\x1bZ\x1b]11;?\x07\x1b]10;?\x1b\\\x1b]4;1;?\x07\x1bP$qm\x1b\\\x1bP+q544e\x1b\\tail";
        assert_eq!(strip_queries(input), b"\x1b[31mred\x1b[0mtail");
    }

    #[test]
    fn keeps_responses_mode_sets_and_non_query_window_ops() {
        let input =
            b"\x1b[?1;2c\x1b[?1004h\x1b[?1000l\x1b]0;title\x07\x1b]4;1;rgb:00/00/00\x07\x1b[22;0t\x1bPq#0\x1b\\\x1b[2J";
        assert_eq!(strip_queries(input), input);
    }

    #[test]
    fn incomplete_tail_is_preserved() {
        let input = b"abc\x1b[?100";
        assert_eq!(strip_queries(input), input);
        let input = b"abc\x1b]11;?";
        assert_eq!(strip_queries(input), input);
    }

    #[test]
    fn tracker_models_mouse_protocol_and_encoding_as_single_values() {
        let mut t = TermModeTracker::new();
        t.observe(b"\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h\x1b[?25l");
        assert_eq!(t.state(), (Some(1003), Some(1006), false, false));
        t.observe(b"\x1b[?1000l");
        assert_eq!(t.state(), (None, Some(1006), false, false));
        t.observe(b"\x1b[?1004;2004h\x1b[?1006l");
        assert_eq!(t.state(), (None, None, true, true));
        t.observe(b"\x1b[?1006h\x1b[?1015h\x1b[?1005l");
        assert_eq!(t.state().1, Some(1006));
    }

    #[test]
    fn tracker_carries_sequence_split_across_chunks() {
        let mut t = TermModeTracker::new();
        t.observe(b"text\x1b[?10");
        assert!(!t.state().2, "途中では確定しない");
        t.observe(b"04h more");
        assert!(t.state().2);
    }

    #[test]
    fn replay_suffix_reproduces_final_state_in_xterm_model() {
        let mut t = TermModeTracker::new();
        t.observe(b"\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h");
        let mut xterm = TermModeTracker::new();
        xterm.observe(&t.replay_suffix());
        assert_eq!(xterm.state(), (Some(1003), Some(1006), false, false));
        let mut xterm_on = t.clone();
        xterm_on.observe(&TermModeTracker::new().replay_suffix());
        assert_eq!(xterm_on.state(), (None, None, false, false));
        let mut t2 = TermModeTracker::new();
        t2.observe(b"\x1b[?1002h\x1b[?1016h\x1b[?2004h");
        let mut x2 = TermModeTracker::new();
        x2.observe(&t2.replay_suffix());
        assert_eq!(x2.state(), (Some(1002), Some(1016), false, true));
    }
}
