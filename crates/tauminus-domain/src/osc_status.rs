// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Status reports and notifications an agent writes into its terminal
//! output: OSC 7501, OSC 9, OSC 777 and BEL (spec 2.3, ADR 0037).
//!
//! [`OscScanner`] reads output chunk by chunk and keeps the state of a
//! sequence split across chunks. It understands 7-bit sequences only: an OSC
//! starts with `ESC ]` and ends with BEL or `ESC \`. The 8-bit forms (0x9D,
//! 0x9C) are not recognised, because in UTF-8 output those bytes are
//! continuation bytes of ordinary text. The UTF-8 encoding of U+009C (`C2 9C`)
//! does not end an OSC either: its bytes stay in the payload, where they make
//! an OSC 7501 value invalid.
//!
//! As in a VT parser, an ESC inside an OSC that is not followed by `\`
//! abandons the OSC and starts a new escape sequence, and CAN or SUB abandons
//! it. DCS, SOS, PM and APC strings are skipped to their `ESC \`, so a BEL
//! inside them is not a bell. Other C0 bytes inside an OSC are kept in the
//! payload, where they make an OSC 7501 value invalid.
//!
//! An OSC payload (the bytes between `ESC ]` and the terminator) longer than
//! [`MAX_OSC_PAYLOAD`] is dropped whole, and the scanner skips to its
//! terminator without buffering it. The carried state is one mode and at most
//! [`MAX_OSC_PAYLOAD`] bytes.
//!
//! OSC 7501 follows the Program Status Protocol, revision 0.4: a report is
//! `OSC 7501 ; key=value : key=value ... ST`. [`parse_osc`] keeps only what
//! the status machine and Explain status use: the state, the kind of
//! `blocked`, `app` and `id`. The free text in `title` and `msg` is checked
//! and dropped.

use data_encoding::{BASE64, BASE64_NOPAD};
use memchr::{memchr, memchr2};

use crate::agent_status::{Evidence, InputKind, Stamp};

/// Longest OSC payload read, in bytes. OSC 7501 revision 0.4 bounds the whole
/// sequence at 4096 bytes. With the 2-byte `ESC ]` and the 2-byte `ESC \`
/// that leaves 4092 for the payload. A BEL ends the sequence in 1 byte, and
/// the same payload cap keeps it within the bound.
pub const MAX_OSC_PAYLOAD: usize = 4096 - 4;

/// Longest OSC 7501 key, in bytes.
const MAX_KEY: usize = 16;
/// Longest `id`, its segment count and its segment length, in bytes.
const MAX_ID: usize = 128;
const MAX_ID_SEGMENTS: usize = 8;
const MAX_ID_SEGMENT: usize = 32;
/// Longest `app`, in bytes.
const MAX_APP: usize = 32;
/// Longest `msg` and `title`, encoded and decoded, in bytes.
const MAX_MSG: (usize, usize) = (2732, 2048);
const MAX_TITLE: (usize, usize) = (256, 192);

const BEL: u8 = 0x07;
const ESC: u8 = 0x1b;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;

/// An OSC 7501 state. `kind` exists only with `blocked`, as the protocol
/// says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StatusState {
    Idle,
    Working,
    /// `blocked`, with `kind` `permission`, `question` or `auth` when sent.
    Blocked(Option<InputKind>),
    Done,
    Error,
    /// Not a state: the program withdraws its record.
    Clear,
}

/// A parsed OSC 7501 report.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StatusReport {
    pub state: StatusState,
    /// The program's name, 1 to 32 letters, digits or `_ . + -`; `None` when
    /// absent or outside that set.
    pub app: Option<String>,
    /// The record's path, `/`-separated; `None` is the root record. An empty
    /// `id` is the root record too.
    pub id: Option<String>,
}

/// Which notification sequence an agent wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Notifier {
    /// `OSC 9 ; text`.
    Osc9,
    /// `OSC 777 ; notify ; title ; body`.
    Osc777,
}

/// What the scanner found in the output.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum OscSignal {
    Status(StatusReport),
    /// A desktop notification. Its text is not kept.
    Notification(Notifier),
    /// A BEL outside any string sequence.
    Bell,
}

impl OscSignal {
    /// The evidence this signal is: an OSC 7501 report of the root record,
    /// or weak evidence of Needs input for a notification or a bell.
    ///
    /// A report with an `id` is about a child record, such as a worker the
    /// agent started, and is not evidence of the agent's own status: a child
    /// `done` does not end the agent's turn and a child `clear` does not
    /// withdraw its status. Revision 0.4 lets root and child records exist
    /// side by side and says nothing of how a child bears on the root, so
    /// child reports give no evidence until an ADR decides what they show.
    pub const fn evidence(&self, stamp: Stamp) -> Option<Evidence> {
        match self {
            Self::Status(report) if report.id.is_none() => {
                Some(Evidence::Osc7501(stamp, report.state))
            }
            Self::Status(_) => None,
            Self::Notification(_) | Self::Bell => Some(Evidence::Weak(stamp)),
        }
    }
}

/// Where the scanner stands between bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Text and controls.
    Ground,
    /// After ESC.
    Escape,
    /// Inside an OSC, buffering its payload.
    Osc,
    /// After ESC inside an OSC.
    OscEscape,
    /// Inside a string not read: an OSC over the cap (`bel_ends`), or a DCS,
    /// SOS, PM or APC string, which only ST ends.
    Skip { bel_ends: bool },
    /// After ESC inside a skipped string.
    SkipEscape,
}

/// Finds OSC 7501, OSC 9, OSC 777 and BEL in terminal output, across chunk
/// boundaries.
///
/// [`OscScanner::feed`] reads each byte once: O(n) time for a chunk of n
/// bytes, with `memchr` to find ESC or BEL in plain text. A finished OSC is
/// parsed once more, so each byte is touched at most twice. Memory between
/// chunks is bounded by [`MAX_OSC_PAYLOAD`].
#[derive(Debug, Clone)]
pub struct OscScanner {
    mode: Mode,
    payload: Vec<u8>,
}

impl Default for OscScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl OscScanner {
    pub const fn new() -> Self {
        Self {
            mode: Mode::Ground,
            payload: Vec::new(),
        }
    }

    /// The signals that end in `chunk`, in output order. Consecutive bells
    /// with nothing found between them in this chunk count once.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<OscSignal> {
        let mut out = Vec::new();
        let mut at = 0;
        while at < chunk.len() {
            match self.mode {
                Mode::Ground => {
                    let Some(found) = memchr2(ESC, BEL, &chunk[at..]) else {
                        break;
                    };
                    at += found;
                    if chunk[at] == BEL {
                        bell(&mut out);
                    } else {
                        self.mode = Mode::Escape;
                    }
                    at += 1;
                }
                Mode::Escape => {
                    let byte = chunk[at];
                    at += 1;
                    self.mode = match byte {
                        b']' => {
                            self.payload.clear();
                            // Allocated once, at the cap, so it never grows
                            // past it.
                            self.payload.reserve_exact(MAX_OSC_PAYLOAD);
                            Mode::Osc
                        }
                        b'P' | b'X' | b'^' | b'_' => Mode::Skip { bel_ends: false },
                        CAN | SUB => Mode::Ground,
                        BEL => {
                            // A C0 control inside an escape runs and the
                            // escape goes on.
                            bell(&mut out);
                            Mode::Escape
                        }
                        0x00..=0x1f => Mode::Escape,
                        _ => Mode::Ground,
                    };
                }
                Mode::Osc | Mode::Skip { .. } => {
                    let rest = &chunk[at..];
                    let stop = rest
                        .iter()
                        .position(|&byte| matches!(byte, BEL | ESC | CAN | SUB));
                    let run = &rest[..stop.unwrap_or(rest.len())];
                    if self.mode == Mode::Osc {
                        if self.payload.len() + run.len() > MAX_OSC_PAYLOAD {
                            self.payload.clear();
                            self.mode = Mode::Skip { bel_ends: true };
                        } else {
                            self.payload.extend_from_slice(run);
                        }
                    }
                    at += run.len();
                    if stop.is_none() {
                        break;
                    }
                    let byte = chunk[at];
                    at += 1;
                    self.mode = match (self.mode, byte) {
                        (Mode::Osc, BEL) => {
                            self.dispatch(&mut out);
                            Mode::Ground
                        }
                        (Mode::Osc, ESC) => Mode::OscEscape,
                        (Mode::Skip { bel_ends: true }, BEL) => Mode::Ground,
                        (mode @ Mode::Skip { bel_ends: false }, BEL) => mode,
                        (_, ESC) => Mode::SkipEscape,
                        _ => {
                            self.payload.clear();
                            Mode::Ground
                        }
                    };
                }
                Mode::OscEscape | Mode::SkipEscape => {
                    if chunk[at] == b'\\' {
                        at += 1;
                        if self.mode == Mode::OscEscape {
                            self.dispatch(&mut out);
                        }
                        self.mode = Mode::Ground;
                    } else {
                        // The ESC abandons the string and starts a new escape
                        // sequence; this byte is read again in it.
                        self.payload.clear();
                        self.mode = Mode::Escape;
                    }
                }
            }
        }
        out
    }

    fn dispatch(&mut self, out: &mut Vec<OscSignal>) {
        if let Some(signal) = parse_osc(&self.payload) {
            out.push(signal);
        }
        self.payload.clear();
    }
}

fn bell(out: &mut Vec<OscSignal>) {
    if out.last() != Some(&OscSignal::Bell) {
        out.push(OscSignal::Bell);
    }
}

/// Parses one OSC payload: the bytes between `ESC ]` and the terminator.
/// Returns `None` for any OSC that is not a well-formed OSC 7501 report, an
/// OSC 9 notification or an OSC 777 `notify`. The command number must match
/// exactly (`7501`, `9`, `777`). O(n) in the payload.
pub fn parse_osc(payload: &[u8]) -> Option<OscSignal> {
    if payload.len() > MAX_OSC_PAYLOAD {
        return None;
    }
    let split = memchr(b';', payload)?;
    let (code, rest) = (&payload[..split], &payload[split + 1..]);
    match code {
        b"7501" => parse_status(rest).map(OscSignal::Status),
        b"9" if !is_conemu(rest) => Some(OscSignal::Notification(Notifier::Osc9)),
        b"777" if rest.split(|&byte| byte == b';').next() == Some(b"notify") => {
            Some(OscSignal::Notification(Notifier::Osc777))
        }
        _ => None,
    }
}

/// `ConEmu`'s OSC 9 commands (`9;4;1;50` is progress, `9;9;path` the working
/// folder) start with a number and a `;` or end there. They are not
/// notifications, and neither is a notification whose whole text is a number.
fn is_conemu(rest: &[u8]) -> bool {
    let digits = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
    digits > 0 && matches!(rest.get(digits), None | Some(b';'))
}

/// Parses the pairs of an OSC 7501 report, after `7501;`.
///
/// Follows the protocol: pairs are separated by `:`; a key is lower-case
/// letters; a value is letters, digits and `_ . , + / = -`; whitespace around
/// either is removed; a malformed pair is skipped; an unknown key is ignored;
/// the last of a repeated key wins; a report with no known `state` is
/// ignored; `kind` outside `blocked` or with an unknown value is none. A key
/// over 16 bytes, an `id` over its bounds or with a byte outside the value
/// set, and a `title` or `msg` over its bounds, not base64 of UTF-8, or
/// holding a control character discard the whole report. A query (`?`) is
/// not a report. O(n).
fn parse_status(rest: &[u8]) -> Option<StatusReport> {
    if rest.first() == Some(&b'?') {
        return None;
    }
    let mut state: Option<&[u8]> = None;
    let mut kind: Option<&[u8]> = None;
    let mut app: Option<&[u8]> = None;
    let mut id: Option<&[u8]> = None;
    for pair in rest.split(|&byte| byte == b':') {
        let Some(eq) = memchr(b'=', pair) else {
            continue;
        };
        let key = pair[..eq].trim_ascii();
        let value = pair[eq + 1..].trim_ascii();
        if key.len() > MAX_KEY {
            return None;
        }
        if key.is_empty() || !key.iter().all(u8::is_ascii_lowercase) {
            continue;
        }
        let legal = value.iter().all(|&byte| is_value_byte(byte));
        match key {
            b"id" => {
                if !legal || !is_id(value) {
                    return None;
                }
                id = Some(value);
            }
            b"msg" | b"title" => {
                let bounds = if key == b"msg" { MAX_MSG } else { MAX_TITLE };
                if !is_text(value, bounds) {
                    return None;
                }
            }
            _ if !legal || value.is_empty() => {}
            b"state" => state = Some(value),
            b"kind" => kind = Some(value),
            b"app" => app = Some(value),
            _ => {}
        }
    }
    let state = match state? {
        b"idle" => StatusState::Idle,
        b"working" => StatusState::Working,
        b"blocked" => StatusState::Blocked(kind.and_then(input_kind)),
        b"done" => StatusState::Done,
        b"error" => StatusState::Error,
        b"clear" => StatusState::Clear,
        _ => return None,
    };
    let text = |value: &[u8]| String::from_utf8_lossy(value).into_owned();
    Some(StatusReport {
        state,
        app: app.filter(|app| is_app(app)).map(text),
        id: id.filter(|id| !id.is_empty()).map(text),
    })
}

fn input_kind(value: &[u8]) -> Option<InputKind> {
    match value {
        b"permission" => Some(InputKind::Permission),
        b"question" => Some(InputKind::Question),
        b"auth" => Some(InputKind::SignIn),
        _ => None,
    }
}

const fn is_value_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b',' | b'+' | b'/' | b'=' | b'-')
}

fn is_app(value: &[u8]) -> bool {
    value.len() <= MAX_APP
        && value
            .iter()
            .all(|&byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'+' | b'-'))
}

/// An `id` within its bounds. Empty is the root record.
fn is_id(value: &[u8]) -> bool {
    value.len() <= MAX_ID
        && value.split(|&byte| byte == b'/').count() <= MAX_ID_SEGMENTS
        && value
            .split(|&byte| byte == b'/')
            .all(|segment| segment.len() <= MAX_ID_SEGMENT)
}

/// A `title` or `msg`: base64 with optional padding, within `(encoded,
/// decoded)` bytes, decoding to UTF-8 with no control character.
fn is_text(value: &[u8], (encoded, decoded): (usize, usize)) -> bool {
    if value.len() > encoded {
        return false;
    }
    let engine = if value.ends_with(b"=") {
        &BASE64
    } else {
        &BASE64_NOPAD
    };
    let Ok(bytes) = engine.decode(value) else {
        return false;
    };
    bytes.len() <= decoded
        && std::str::from_utf8(&bytes).is_ok_and(|text| !text.chars().any(char::is_control))
}

#[cfg(test)]
mod tests;
