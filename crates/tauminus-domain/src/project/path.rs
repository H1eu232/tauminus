// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A folder on a host, normalised by the host's OS family.
//!
//! Normalising is lexical: it never asks the host, so a symlink is not
//! followed. That is why `..` is refused instead of resolved: with
//! `a/link -> /x`, the shell enters `/x/..` for `a/link/..`, which is not
//! `a`, so collapsing it would pick another folder than the one typed (and
//! could make two spellings of one folder look different, or the reverse).
//! The user types the folder itself. `.` and repeated or trailing separators
//! mean nothing on any host and are dropped.

use std::fmt;
use std::hash::{Hash, Hasher};

use thiserror::Error;

/// Longest path, in bytes, before and after normalising.
pub const MAX_PATH: usize = 4096;

/// How a host writes paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OsFamily {
    /// `/` separates, names are case sensitive.
    Posix,
    /// `\` or `/` separate, drive letters and UNC shares, names ignore case.
    Windows,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PathError {
    #[error("the path is empty")]
    Empty,
    #[error(
        "a path has no `..`: type the folder itself, as a link in the path would make `..` mean another folder"
    )]
    Parent,
    #[error("a path is at most {MAX_PATH} bytes")]
    TooLong,
    #[error("a path holds no NUL, control or text-direction characters")]
    Control,
    #[error("a network share (\\\\server\\share) cannot be a project on This computer")]
    Network,
    #[error(
        "the path must be absolute, from / on Linux and macOS, or from a drive or share on Windows"
    )]
    NotAbsolute,
    #[error("the path has a name Windows does not allow: {0}")]
    Name(String),
    /// A folder name to join that is empty, `.`, `..` or holds a separator.
    #[error("{0:?} is not one folder name")]
    NotAName(String),
}

/// A normalised absolute path with the family that reads it.
///
/// Equality, order and hashing use a comparison key, so `C:/Work` and
/// `c:\work` are one path on Windows while `/srv/App` and `/srv/app` are two
/// on Linux. [`HostPath::as_str`] keeps the case the user wrote.
#[derive(Debug, Clone)]
pub struct HostPath {
    family: OsFamily,
    text: String,
    key: String,
}

impl HostPath {
    /// Checks and normalises `text`: absolute, no NUL or control characters,
    /// at most [`MAX_PATH`] bytes, no `..` segment, trailing separators and
    /// `.` dropped.
    ///
    /// O(length): one pass to check, one to split, one to join.
    ///
    /// # Errors
    /// See [`PathError`].
    pub fn parse(family: OsFamily, text: &str) -> Result<Self, PathError> {
        if text.is_empty() {
            return Err(PathError::Empty);
        }
        if text.len() > MAX_PATH {
            return Err(PathError::TooLong);
        }
        if text.chars().any(|c| c.is_control() || is_direction(c)) {
            return Err(PathError::Control);
        }
        let has_parent = match family {
            OsFamily::Posix => text.split('/').any(|s| s == ".."),
            OsFamily::Windows => text.split(['/', '\\']).any(|s| s == ".."),
        };
        if has_parent {
            return Err(PathError::Parent);
        }
        let normal = match family {
            OsFamily::Posix => posix(text)?,
            OsFamily::Windows => windows(text)?,
        };
        if normal.len() > MAX_PATH {
            return Err(PathError::TooLong);
        }
        let key = match family {
            OsFamily::Posix => normal.clone(),
            OsFamily::Windows => normal.chars().flat_map(fold).collect(),
        };
        Ok(Self {
            family,
            text: normal,
            key,
        })
    }

    /// Reads a stored path, whose family its first character gives: a
    /// normalised POSIX path starts with `/`, a normalised Windows path with
    /// a drive letter or `\\`. O(length).
    ///
    /// # Errors
    /// See [`PathError`].
    pub fn parse_stored(text: &str) -> Result<Self, PathError> {
        let family = if text.starts_with('/') {
            OsFamily::Posix
        } else {
            OsFamily::Windows
        };
        Self::parse(family, text)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub fn family(&self) -> OsFamily {
        self.family
    }

    fn separator(&self) -> char {
        match self.family {
            OsFamily::Posix => '/',
            OsFamily::Windows => '\\',
        }
    }

    /// Whether this is a `\\server\share` path.
    #[must_use]
    pub fn is_network(&self) -> bool {
        self.family == OsFamily::Windows && self.text.starts_with("\\\\")
    }

    /// The last name, or `None` for a root (`/`, `C:\`, `\\server\share`).
    #[must_use]
    pub fn file_name(&self) -> Option<&str> {
        let sep = self.separator();
        let last = self.text.rsplit(sep).next()?;
        let root = match self.family {
            OsFamily::Posix => self.text == "/",
            OsFamily::Windows => self.root_len() >= self.text.len() || last.is_empty(),
        };
        (!root && !last.is_empty()).then_some(last)
    }

    /// Length of the Windows root prefix in `text`.
    fn root_len(&self) -> usize {
        if self.text.starts_with("\\\\") {
            // `\\server\share`: the second separator after the two leading.
            let rest = &self.text[2..];
            let first = rest.find('\\').unwrap_or(rest.len());
            let after = &rest[(first + 1).min(rest.len())..];
            let second = after.find('\\').unwrap_or(after.len());
            2 + first + 1 + second
        } else {
            3
        }
    }

    /// How many names lie below the root: 0 for `/`, `C:\` and
    /// `\\server\share`. Of two paths that contain a third, the deeper is
    /// the nearer. O(length).
    #[must_use]
    pub fn depth(&self) -> usize {
        let below = match self.family {
            OsFamily::Posix => self.text.as_str(),
            OsFamily::Windows => &self.text[self.root_len().min(self.text.len())..],
        };
        below
            .split(self.separator())
            .filter(|s| !s.is_empty())
            .count()
    }

    /// The folder that holds this one, or `None` for a root (`/`, `C:\`,
    /// `\\server\share`). Lexical, as everything here: for a symlinked
    /// folder it is the folder that holds the link. O(length).
    #[must_use]
    pub fn parent(&self) -> Option<Self> {
        let name = self.file_name()?;
        let cut = self.text.len() - name.len() - 1;
        let text = match self.family {
            // `/srv` drops to `/`, `C:\Work` to `C:\`.
            OsFamily::Posix if cut == 0 => "/".to_owned(),
            OsFamily::Windows if !self.text.starts_with("\\\\") && cut == 2 => {
                format!("{}\\", &self.text[..2])
            }
            _ => self.text[..cut].to_owned(),
        };
        Self::parse(self.family, &text).ok()
    }

    /// The folder `name` inside this one. `name` is one name as a listing
    /// gives it: not empty, not `.` or `..`, and without a separator of the
    /// family, so it can never climb out or point elsewhere. The result
    /// passes every check of [`HostPath::parse`]. O(length).
    ///
    /// # Errors
    /// [`PathError::NotAName`], or what [`HostPath::parse`] refuses.
    pub fn join(&self, name: &str) -> Result<Self, PathError> {
        let separator = match self.family {
            OsFamily::Posix => name.contains('/'),
            OsFamily::Windows => name.contains(['/', '\\']),
        };
        if name.is_empty() || name == "." || name == ".." || separator {
            return Err(PathError::NotAName(name.to_owned()));
        }
        let sep = self.separator();
        let text = if self.text.ends_with(sep) {
            format!("{}{name}", self.text)
        } else {
            format!("{}{sep}{name}", self.text)
        };
        Self::parse(self.family, &text)
    }

    /// The root and every folder down to this one, root first. O(d * length)
    /// for depth d.
    #[must_use]
    pub fn ancestors(&self) -> Vec<Self> {
        let mut out = vec![self.clone()];
        while let Some(up) = out.last().and_then(Self::parent) {
            out.push(up);
        }
        out.reverse();
        out
    }

    /// Whether this path is `root` or lies under it, compared on directory
    /// boundaries: `/srv/app2` is not within `/srv/app`. O(length).
    #[must_use]
    pub fn within(&self, root: &Self) -> bool {
        if self.family != root.family || !self.key.starts_with(&root.key) {
            return false;
        }
        let sep = self.separator();
        root.key.ends_with(sep)
            || self.key.len() == root.key.len()
            || self.key[root.key.len()..].starts_with(sep)
    }
}

impl PartialEq for HostPath {
    fn eq(&self, other: &Self) -> bool {
        self.family == other.family && self.key == other.key
    }
}

impl Eq for HostPath {}

impl Hash for HostPath {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.family.hash(state);
        self.key.hash(state);
    }
}

impl PartialOrd for HostPath {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HostPath {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.family, &self.key).cmp(&(other.family, &other.key))
    }
}

impl fmt::Display for HostPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

/// Characters that change how text reads or breaks lines: they let a path
/// display as another one.
fn is_direction(c: char) -> bool {
    matches!(
        c,
        '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}' | '\u{2029}'
            | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

/// Folds one character the way NTFS compares names, as near as a table
/// free rule gets: ASCII and simple case pairs. A fold that would turn a
/// non-ASCII character into ASCII (the Kelvin sign into `k`) is not made,
/// because NTFS keeps those names apart.
fn fold(c: char) -> impl Iterator<Item = char> {
    let mut lower = c.to_lowercase();
    let one = match (lower.next(), lower.next()) {
        (Some(l), None) if c.is_ascii() || !l.is_ascii() => l,
        _ => c,
    };
    std::iter::once(one)
}

/// Resolves `.` and `..` over `parts` below a root: `..` at the root
/// removes nothing.
fn resolve<'a>(parts: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut out: Vec<&str> = Vec::new();
    for part in parts {
        match part {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            name => out.push(name),
        }
    }
    out
}

fn posix(text: &str) -> Result<String, PathError> {
    if !text.starts_with('/') {
        return Err(PathError::NotAbsolute);
    }
    let parts = resolve(text.split('/'));
    if parts.is_empty() {
        return Ok("/".to_owned());
    }
    let mut out = String::with_capacity(text.len());
    for part in parts {
        out.push('/');
        out.push_str(part);
    }
    Ok(out)
}

fn windows(text: &str) -> Result<String, PathError> {
    let unified = text.replace('/', "\\");
    let bytes = unified.as_bytes();
    let (prefix, rest, unc) = if let Some(unc) = unified.strip_prefix("\\\\") {
        let mut parts = unc.splitn(3, '\\');
        let server = parts.next().unwrap_or_default();
        let share = parts.next().unwrap_or_default();
        if server.is_empty() || share.is_empty() {
            return Err(PathError::NotAbsolute);
        }
        for name in [server, share] {
            check_name(name)?;
            if name == "." || name == ".." {
                return Err(PathError::Name(name.to_owned()));
            }
        }
        (
            format!("\\\\{server}\\{share}"),
            parts.next().unwrap_or_default().to_owned(),
            true,
        )
    } else if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes[2] == b'\\'
    {
        (
            format!("{}:", char::from(bytes[0].to_ascii_uppercase())),
            unified[3..].to_owned(),
            false,
        )
    } else {
        return Err(PathError::NotAbsolute);
    };
    let parts = resolve(rest.split('\\'));
    for name in &parts {
        check_name(name)?;
    }
    let mut out = prefix;
    if parts.is_empty() {
        if !unc {
            out.push('\\');
        }
        return Ok(out);
    }
    for part in parts {
        out.push('\\');
        out.push_str(part);
    }
    Ok(out)
}

/// A name Windows refuses: reserved characters, which also keeps out
/// alternate data streams (`:`) and the `\\?\` and `\\.\` device prefixes;
/// a trailing dot or space, which Windows drops, so `foo.` and `foo` would
/// be one folder under two spellings; and device names (`CON`, `NUL`,
/// `COM1`, ...) with or without an extension.
fn check_name(name: &str) -> Result<(), PathError> {
    let bad = name
        .chars()
        .any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        || name.ends_with(['.', ' '])
        || is_device(name);
    if bad {
        return Err(PathError::Name(name.to_owned()));
    }
    Ok(())
}

fn is_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    // COM and LPT open the device with a superscript ¹ ² ³ as well, the
    // rule `sftp::local_name` applies to names a server sends (ADR 0010).
    let numbered = |prefix: &str| {
        upper.strip_prefix(prefix).is_some_and(|rest| {
            matches!(
                rest,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    };
    matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || numbered("COM")
        || numbered("LPT")
}
