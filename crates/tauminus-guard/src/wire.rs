// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Framing and messages of the two links of ADR 0045, "Wire framing".
//!
//! A frame is a 4-byte big-endian length and that many bytes of one UTF-8
//! JSON object. The reader compares the length with its link's limit before
//! it reads the body, so a peer can make it hold at most one limit of bytes.
//! Parsing is strict: an unknown, missing, repeated or mistyped field, a
//! number at or past 2^53, invalid UTF-8 and a `\u` escape of anything but a
//! control character are all errors. Every field is checked against its
//! limit while it is parsed, so a value that reaches the broker is valid.
//!
//! Errors carry no text of the frame: serde's messages quote values, and the
//! helper must never write a command anywhere but the desktop link (G4).

use std::io::{self, Read, Write};

use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tauminus_domain::{MAX_LINE, MAX_POLICY_PATTERNS, Pattern, Policy, PolicyRevision};

/// The wire protocol number. `version` prints it, `hello` carries it.
pub(crate) const PROTOCOL: u64 = tauminus_domain::agent_journal::HELPER_PROTOCOL;
/// Most bytes in one frame between the desktop and the broker.
pub(crate) const DESKTOP_FRAME: usize = 1 << 20;
/// Most bytes in one frame between a check and the broker.
pub(crate) const SOCKET_FRAME: usize = 512 << 10;
/// Longest command, in bytes: `MAX_LINE` of ADR 0006.
pub(crate) const MAX_COMMAND: usize = MAX_LINE;
/// Longest working directory, in bytes: `PATH_MAX` on Linux.
pub(crate) const MAX_CWD: usize = 4096;
/// Longest agent name, in bytes.
pub(crate) const MAX_NAME: usize = 64;
/// Longest deny reason in a verdict, in bytes.
pub(crate) const MAX_REASON: usize = 512;
/// Most allow and deny patterns in one `policy` frame: past
/// `MAX_POLICY_PATTERNS` every line is unread, so one more changes nothing.
pub(crate) const MAX_WIRE_PATTERNS: usize = MAX_POLICY_PATTERNS + 1;
/// Longest pattern in bytes: 256 characters of at most 4 bytes.
const MAX_PATTERN_BYTES: usize = 1024;
/// Largest number on the wire, so any JSON reader reads it exactly.
pub(crate) const MAX_NUMBER: u64 = (1 << 53) - 1;

/// Why a frame could not be read. None of them carries frame text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameError {
    /// End of file before the first byte of a frame.
    Closed,
    /// End of file inside a frame.
    Truncated,
    /// The length prefix is over the link's limit.
    TooLong,
    /// The read deadline passed.
    TimedOut,
    /// Any other read error.
    Io,
    /// The body is not a valid message.
    Invalid,
}

impl From<io::Error> for FrameError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::UnexpectedEof => Self::Truncated,
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => Self::TimedOut,
            _ => Self::Io,
        }
    }
}

/// Reads one frame's body of at most `limit` bytes. O(n) for an n-byte
/// body; the buffer is allocated after the length is checked, so it never
/// exceeds `limit`.
pub(crate) fn read_frame(reader: &mut impl Read, limit: usize) -> Result<Vec<u8>, FrameError> {
    let mut prefix = [0_u8; 4];
    let mut got = 0;
    while got < prefix.len() {
        match reader.read(&mut prefix[got..]) {
            Ok(0) if got == 0 => return Err(FrameError::Closed),
            Ok(0) => return Err(FrameError::Truncated),
            Ok(n) => got += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
    let length = usize::try_from(u32::from_be_bytes(prefix)).map_err(|_| FrameError::TooLong)?;
    if length > limit {
        return Err(FrameError::TooLong);
    }
    let mut body = vec![0_u8; length];
    reader.read_exact(&mut body)?;
    Ok(body)
}

/// Encodes `message` as one frame: prefix and body in one buffer, so it is
/// written with one call. `None` when the body would pass `limit`.
pub(crate) fn encode(message: &impl Serialize, limit: usize) -> Option<Vec<u8>> {
    let mut frame = vec![0_u8; 4];
    serde_json::to_writer(&mut frame, message).ok()?;
    let length = frame.len() - 4;
    if length > limit {
        return None;
    }
    let prefix = u32::try_from(length).ok()?.to_be_bytes();
    frame[..4].copy_from_slice(&prefix);
    Some(frame)
}

/// Writes `message` as one frame of at most `limit` bytes.
pub(crate) fn write_frame(
    writer: &mut impl Write,
    message: &impl Serialize,
    limit: usize,
) -> io::Result<()> {
    let frame = encode(message, limit).ok_or_else(|| io::Error::other("frame over its limit"))?;
    writer.write_all(&frame)?;
    writer.flush()
}

/// Parses one frame body as `T`. O(n) for n bytes: one UTF-8 pass, one
/// escape scan, one parse.
pub(crate) fn parse<T: DeserializeOwned>(body: &[u8]) -> Result<T, FrameError> {
    let text = std::str::from_utf8(body).map_err(|_| FrameError::Invalid)?;
    if !escapes_are_controls(text) {
        return Err(FrameError::Invalid);
    }
    serde_json::from_str(text).map_err(|_| FrameError::Invalid)
}

/// Whether every `\u` escape in `text` names a control character U+0000 to
/// U+001F, the only ones a writer may escape that way. Other escapes are
/// left to the JSON parser. O(n) in one pass: a backslash and the byte after
/// it are consumed together, so `\\u0041` is an escaped backslash and a `u`.
fn escapes_are_controls(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }
        match bytes.get(i + 1) {
            Some(b'u') => {
                let Some(hex) = bytes.get(i + 2..i + 6) else {
                    return false;
                };
                let Some(value) = std::str::from_utf8(hex)
                    .ok()
                    .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                else {
                    return false;
                };
                if !hex.iter().all(u8::is_ascii_hexdigit) || value > 0x1f {
                    return false;
                }
                i += 6;
            }
            Some(_) => i += 2,
            None => return false,
        }
    }
    true
}

/// An agent key or a session token: exactly 32 lower-case hex digits.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Key(String);

impl Key {
    /// `None` unless `text` is exactly 32 lower-case hex digits.
    pub(crate) fn new(text: &str) -> Option<Self> {
        (text.len() == 32
            && text
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        .then(|| Self(text.to_owned()))
    }

    #[cfg(test)]
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for Key {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::new(&text).ok_or_else(|| D::Error::custom("not a key"))
    }
}

impl Serialize for Key {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

/// A string of at most `MAX` bytes of UTF-8.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Text<const MAX: usize>(String);

impl<const MAX: usize> Text<MAX> {
    pub(crate) fn new(text: String) -> Option<Self> {
        (text.len() <= MAX).then_some(Self(text))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn into_string(self) -> String {
        self.0
    }
}

impl<'de, const MAX: usize> Deserialize<'de> for Text<MAX> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(String::deserialize(deserializer)?).ok_or_else(|| D::Error::custom("too long"))
    }
}

/// An agent's name as the dialog shows it: at most 64 bytes, no control
/// character.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Name(String);

impl<'de> Deserialize<'de> for Name {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        if text.len() > MAX_NAME || text.chars().any(char::is_control) {
            return Err(D::Error::custom("not a name"));
        }
        Ok(Self(text))
    }
}

/// An unsigned integer below 2^53.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Num(pub(crate) u64);

impl<'de> Deserialize<'de> for Num {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = u64::deserialize(deserializer)?;
        if value > MAX_NUMBER {
            return Err(D::Error::custom("number past 2^53"));
        }
        Ok(Self(value))
    }
}

/// A field that must be present and may be `null`. serde reads a missing
/// `Option` field as `None`; with `deserialize_with` it is an error.
fn nullable<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    Option::<T>::deserialize(deserializer)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Choice {
    Allow,
    Deny,
}

/// A frame from the desktop to the broker.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum FromDesktop {
    Hello {
        protocol: Num,
    },
    Policy {
        revision: Num,
        active: bool,
        allow: Vec<String>,
        deny: Vec<String>,
    },
    Heartbeat {
        seq: Num,
        revision: Num,
    },
    Register {
        agent: Key,
        #[serde(deserialize_with = "nullable")]
        session: Option<Key>,
        /// Checked against its limit; the broker keeps no use for it.
        #[serde(rename = "name")]
        _name: Name,
    },
    Unregister {
        agent: Key,
    },
    Answer {
        id: Num,
        revision: Num,
        decision: Choice,
    },
    SpoolAck {
        epoch: Key,
        upto: Num,
    },
}

/// Builds the snapshot a `policy` frame carries. `None` on a revision of 0,
/// more than 401 patterns, a pattern the rules of ADR 0006 refuse, or an
/// allow pattern that does not start with a command name. O(p·m) for p
/// patterns of m characters.
pub(crate) fn policy(
    revision: Num,
    active: bool,
    allow: &[String],
    deny: &[String],
) -> Option<Policy> {
    let revision = PolicyRevision::new(revision.0)?;
    if allow.len() + deny.len() > MAX_WIRE_PATTERNS {
        return None;
    }
    let read = |list: &[String]| -> Option<Vec<Pattern>> {
        list.iter()
            .map(|text| {
                if text.len() > MAX_PATTERN_BYTES {
                    return None;
                }
                Pattern::parse(text).ok()
            })
            .collect()
    };
    let allow = read(allow)?;
    // An allow pattern names its command: `*` alone would silence every rule.
    if allow.iter().any(|pattern| {
        pattern
            .as_str()
            .split_whitespace()
            .next()
            .is_none_or(|first| first.contains(['*', '?']))
    }) {
        return None;
    }
    Some(Policy {
        active,
        allow,
        deny: read(deny)?,
        // The desktop picks the dialog from the host's `prod` tag; the
        // broker only needs the findings.
        prod: false,
        revision,
    })
}

/// A finding as the dialog shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct WireFinding {
    pub(crate) rule: &'static str,
    pub(crate) command: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Outcome {
    Allowed,
    Denied,
}

/// The helper binary as the broker found it at start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct HelperId {
    /// Decimal strings: an inode or a time in nanoseconds may pass 2^53.
    pub(crate) inode: String,
    pub(crate) mtime: String,
    pub(crate) sha256: String,
}

/// A call as `held` and `call` frames carry it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct CallFields {
    pub(crate) id: u64,
    pub(crate) revision: u64,
    pub(crate) agent: Key,
    pub(crate) session: Option<Key>,
    pub(crate) cwd: String,
    pub(crate) command: String,
    pub(crate) findings: Vec<WireFinding>,
}

/// A frame from the broker to the desktop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub(crate) enum ToDesktop {
    Hello {
        protocol: u64,
        version: &'static str,
        os: &'static str,
        arch: &'static str,
        spool: String,
        helper: HelperId,
    },
    Bound {
        socket: String,
    },
    Applied {
        revision: u64,
    },
    Registered {
        agent: Key,
    },
    RegisterRefused {
        agent: Key,
        reason: &'static str,
    },
    Heartbeat {
        seq: u64,
    },
    Held(CallFields),
    Cancelled {
        id: u64,
        reason: &'static str,
    },
    Call {
        #[serde(flatten)]
        call: CallFields,
        outcome: Outcome,
        reason: &'static str,
    },
    Probe {
        agent: Key,
    },
    Spooled {
        epoch: Key,
        records: Vec<crate::spool::Record>,
        dropped: Option<u64>,
        upto: u64,
    },
    Error {
        code: &'static str,
    },
}

/// A frame from a check to the broker.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum Request {
    Check {
        protocol: Num,
        agent: Key,
        #[serde(deserialize_with = "nullable")]
        session: Option<Key>,
        cwd: Text<MAX_CWD>,
        command: Text<MAX_COMMAND>,
    },
    Probe {
        protocol: Num,
        agent: Key,
        #[serde(deserialize_with = "nullable")]
        session: Option<Key>,
    },
}

/// The broker's answer to a check.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum Reply {
    Verdict {
        decision: Choice,
        reason: Text<MAX_REASON>,
    },
}

impl Reply {
    pub(crate) fn allow() -> Self {
        Self::Verdict {
            decision: Choice::Allow,
            reason: Text(String::new()),
        }
    }

    pub(crate) fn deny(reason: crate::reason::Reason) -> Self {
        Self::Verdict {
            decision: Choice::Deny,
            reason: Text(reason.id().to_owned()),
        }
    }
}

impl Serialize for Num {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(self.0)
    }
}

impl<const MAX: usize> Serialize for Text<MAX> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

#[cfg(test)]
mod tests;
