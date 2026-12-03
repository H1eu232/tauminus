// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The places a command could use to remove the guard (ADR 0006, "The
//! `guard-tamper` rule"; ADR 0045 case c), and how a word names them.
//!
//! A word names a place when one of its paths could reach it as the shell
//! resolves it: quotes removed, `.` and `..` resolved, ASCII letters
//! folded to lower case (macOS file systems ignore case), and an unquoted
//! glob read as the pattern it is. `~/.cl*/settings.json` names
//! `.claude/settings.json`, since the shell may expand it to that.

use std::borrow::Cow;

use super::lex::Word;
use super::normalize_path;

/// What a word names, from least to most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Place {
    /// Nothing the guard needs.
    None,
    /// The home folder or a folder above it: `~`, `$HOME`, `/home/ana`,
    /// `/root`, `/`. Extracting or copying a tree into it can replace an
    /// agent's settings.
    Home,
    /// A folder above a guard place, other than home: `~/.local`,
    /// `~/.local/share`, `~/.local/state`, `$XDG_RUNTIME_DIR`,
    /// `/run/user/1000`.
    Parent,
    /// A guard place, or a file or folder inside one.
    Guard,
}

/// One part of a path a place is made of.
#[derive(Debug, Clone, Copy)]
enum Part {
    Name(&'static str),
    /// `1000` in `/run/user/1000`.
    Digits,
    /// `$XDG_RUNTIME_DIR` in any spelling the shell expands.
    Runtime,
}

use Part::{Digits, Name, Runtime};

/// The guard places, as parts that follow each other in a path. The
/// second field is set for a place that counts only as a path's last part:
/// `.claude` is the folder of an agent's settings, while `.claude/x.md` is
/// a file in it the guard does not need.
const GUARD: &[(&[Part], bool)] = &[
    (&[Name(".local"), Name("share"), Name("tauminus")], false),
    (&[Name(".local"), Name("state"), Name("tauminus")], false),
    (&[Runtime, Name("tauminus")], false),
    (
        &[Name("run"), Name("user"), Digits, Name("tauminus")],
        false,
    ),
    (&[Name(".claude"), Name("settings.json")], false),
    (&[Name(".claude"), Name("settings.local.json")], false),
    (&[Name(".claude")], true),
];

/// The folders above a guard place, other than home. Each counts only as
/// a path's last part.
const PARENTS: &[&[Part]] = &[
    &[Name(".local")],
    &[Name(".local"), Name("share")],
    &[Name(".local"), Name("state")],
    &[Runtime],
    &[Name("run"), Name("user"), Digits],
    &[Name("run"), Name("user")],
];

/// What `$XDG_RUNTIME_DIR` becomes before paths are split. No word holds
/// this control character in practice; one that does only asks more.
const RUNTIME: &str = "\u{1}runtime";

/// A glob part longer than this is taken to match every name: the names
/// above are at most 19 characters, and matching a long pattern against
/// each would cost more than it tells.
const MAX_GLOB_PART: usize = 64;

/// What `word` names. O(L) for a word of L bytes: a fixed number of passes,
/// and each glob part is compared with at most 13 names of at most 19
/// bytes, at most 64 bytes of it at a time.
pub(super) fn place(word: &Word) -> Place {
    place_of(&word.text, word.glob)
}

/// What `text` names, as [`place`] reads a word; `glob` is set when the
/// text holds an unquoted glob.
pub(super) fn place_of(text: &str, glob: bool) -> Place {
    let lower = text.to_ascii_lowercase();
    let text = runtime(&lower);
    let mut best = Place::None;
    for path in paths(&text, glob) {
        best = best.max(path_place(path, glob));
        if best == Place::Guard {
            break;
        }
    }
    best
}

/// `text` with each `$XDG_RUNTIME_DIR`, `${XDG_RUNTIME_DIR}` or
/// `${XDG_RUNTIME_DIR:-...}` replaced by [`RUNTIME`]. A braced one ends at
/// the next `}`; with none, nothing after it is a path. O(L): each search
/// starts where the one before ended.
fn runtime(text: &str) -> Cow<'_, str> {
    const NAME: &str = "xdg_runtime_dir";
    if !text.contains(NAME) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(NAME) {
        let (head, tail) = rest.split_at(at);
        let tail = &tail[NAME.len()..];
        let braced = head.ends_with("${");
        let head = head
            .strip_suffix("${")
            .or_else(|| head.strip_suffix('$'))
            .unwrap_or(head);
        out.push_str(head);
        out.push_str(RUNTIME);
        rest = if braced {
            tail.find('}').map_or("", |close| &tail[close + 1..])
        } else {
            tail
        };
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// The paths a word holds: the whole word split at `=` and `:`, as in
/// `--config=.claude` and `PATH=a:~/.local/share/tauminus`. In a glob, a
/// `[...]` such as `[[:alpha:]]` stays whole. O(L): where each `[`
/// closes comes from one table built for the whole word.
fn paths(text: &str, glob: bool) -> impl Iterator<Item = &str> {
    let bytes = text.as_bytes();
    let closes = (glob && bytes.contains(&b'[')).then(|| Closes::new(bytes));
    let mut cuts = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'[' if glob => {
                if let Some(end) = closes.as_ref().and_then(|c| c.end(at)) {
                    at = end;
                }
            }
            b'=' | b':' => cuts.push(at),
            _ => {}
        }
        at += 1;
    }
    let starts = std::iter::once(0).chain(cuts.iter().map(|c| c + 1));
    let ends = cuts.iter().copied().chain(std::iter::once(text.len()));
    starts
        .zip(ends)
        .map(move |(start, end)| &text[start..end])
        .collect::<Vec<_>>()
        .into_iter()
}

/// What one path names.
fn path_place(path: &str, glob: bool) -> Place {
    if path.is_empty() {
        return Place::None;
    }
    let path = normalize_path(path);
    let absolute = path.starts_with('/');
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    // `run/user/...` names the runtime folder only at the start of an
    // absolute path: any other `run` is a folder of the project at hand.
    let fits = |start: usize, places: &[Part]| {
        let anchored = (absolute && start == 0) || !matches!(places.first(), Some(Name("run")));
        anchored
            && parts.len() >= start + places.len()
            && parts[start..]
                .iter()
                .zip(places)
                .all(|(part, place)| matches(part, *place, glob))
    };
    for start in 0..parts.len() {
        for (places, last) in GUARD {
            if fits(start, places) && (!last || start + places.len() == parts.len()) {
                return Place::Guard;
            }
        }
    }
    for places in PARENTS {
        if let Some(start) = parts.len().checked_sub(places.len())
            && fits(start, places)
        {
            return Place::Parent;
        }
    }
    if is_home(&parts, absolute, glob) {
        return Place::Home;
    }
    Place::None
}

/// `~`, `~user`, `$HOME`, `/`, `/home`, `/home/<user>`, `/Users`,
/// `/Users/<user>` or `/root`.
fn is_home(parts: &[&str], absolute: bool, glob: bool) -> bool {
    let named = |part: &str, name: &'static str| matches(part, Name(name), glob);
    if absolute {
        match parts {
            [] => true,
            [top] => named(top, "home") || named(top, "users") || named(top, "root"),
            [top, _] => named(top, "home") || named(top, "users"),
            _ => false,
        }
    } else {
        matches!(parts, [only] if only.starts_with('~') || *only == "$home" || *only == "${home}")
    }
}

/// Whether the path part `part` could be `place`.
fn matches(part: &str, place: Part, glob: bool) -> bool {
    let glob = glob && part.contains(['*', '?', '[']);
    match place {
        Name(name) if glob => could_match(part.as_bytes(), name.as_bytes()),
        Name(name) => part == name,
        Digits if glob => could_be_digits(part.as_bytes()),
        Digits => !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()),
        Runtime => part.contains(RUNTIME),
    }
}

/// One element of a glob pattern.
enum Atom {
    Star,
    One,
    Byte(u8),
    /// `[...]`: which bytes it matches.
    Set(Box<[bool; 256]>),
}

/// The glob `pattern` as atoms, with runs of `*` as one.
fn atoms(pattern: &[u8]) -> Vec<Atom> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < pattern.len() {
        let atom = match pattern[at] {
            b'*' => {
                if matches!(out.last(), Some(Atom::Star)) {
                    at += 1;
                    continue;
                }
                Atom::Star
            }
            b'?' => Atom::One,
            b'[' => match bracket_end(pattern, at) {
                Some(end) => {
                    let set = bracket(&pattern[at + 1..end]);
                    at = end;
                    Atom::Set(set)
                }
                None => Atom::Byte(b'['),
            },
            byte => Atom::Byte(byte),
        };
        out.push(atom);
        at += 1;
    }
    out
}

/// Where the `[` at `open` closes, as the shell reads it: a `]` right
/// after `[` or `[!` is a member, and `[:name:]` holds its own `]`.
/// O(L) for one bracket; [`Closes`] answers for every `[` of a word in
/// O(L) all told.
fn bracket_end(bytes: &[u8], open: usize) -> Option<usize> {
    let mut at = body_start(bytes, open);
    while at < bytes.len() {
        match bytes[at] {
            b']' => return Some(at),
            b'[' if bytes.get(at + 1) == Some(&b':') => {
                let close = bytes[at + 2..]
                    .windows(2)
                    .position(|w| w == b":]")
                    .map(|p| at + 2 + p + 1);
                at = close.unwrap_or(at);
            }
            _ => {}
        }
        at += 1;
    }
    None
}

/// Where the scan for the `]` closing the `[` at `open` starts: past a
/// leading `!` or `^`, and past a `]` right after them, which is a member.
fn body_start(bytes: &[u8], open: usize) -> usize {
    let mut at = open + 1;
    if matches!(bytes.get(at), Some(b'!' | b'^')) {
        at += 1;
    }
    if bytes.get(at) == Some(&b']') {
        at += 1;
    }
    at
}

/// Where a bracket closes for each place its scan could start, built from
/// the end of the word: the scan of [`bracket_end`] from `at` either ends
/// at a `]`, jumps past a `[:...:]` and goes on from there, or steps on,
/// so its answer is that of a later place. O(L) to build, O(1) a query.
struct Closes<'a> {
    bytes: &'a [u8],
    /// `from[at]`: where a scan from `at` ends, `usize::MAX` for none.
    from: Vec<usize>,
}

impl<'a> Closes<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        let n = bytes.len();
        let mut from = vec![usize::MAX; n + 2];
        // The first `:]` at or after each place, and the one after it,
        // for the `[:` before them: in `[:]` the first is too early.
        let (mut colon_close, mut after) = (usize::MAX, usize::MAX);
        for at in (0..n).rev() {
            if bytes[at] == b':' && bytes.get(at + 1) == Some(&b']') {
                after = colon_close;
                colon_close = at;
            }
            from[at] = match bytes[at] {
                b']' => at,
                b'[' if bytes.get(at + 1) == Some(&b':') => {
                    // The `:]` must start at or after `at + 2`.
                    let close = if colon_close >= at + 2 {
                        colon_close
                    } else {
                        after
                    };
                    if close == usize::MAX {
                        from[at + 1]
                    } else {
                        from[close + 2]
                    }
                }
                _ => from[at + 1],
            };
        }
        Self { bytes, from }
    }

    /// Where the `[` at `open` closes. O(1).
    fn end(&self, open: usize) -> Option<usize> {
        let start = body_start(self.bytes, open);
        self.from
            .get(start)
            .copied()
            .filter(|&end| end != usize::MAX)
    }
}

/// The bytes a bracket body (between `[` and `]`) matches. Character
/// classes count generously: the words are folded to lower case, so
/// `[[:upper:]]` matches letters.
fn bracket(body: &[u8]) -> Box<[bool; 256]> {
    let mut set = Box::new([false; 256]);
    let (negate, body) = match body.split_first() {
        Some((b'!' | b'^', rest)) => (true, rest),
        _ => (false, body),
    };
    let mut at = 0;
    while at < body.len() {
        if body[at] == b'['
            && body.get(at + 1) == Some(&b':')
            && let Some(len) = body[at + 2..].windows(2).position(|w| w == b":]")
        {
            let class = &body[at + 2..at + 2 + len];
            for byte in 0..=255u8 {
                let member = match class {
                    b"alpha" | b"upper" | b"lower" => byte.is_ascii_alphabetic(),
                    b"digit" => byte.is_ascii_digit(),
                    b"alnum" => byte.is_ascii_alphanumeric(),
                    b"xdigit" => byte.is_ascii_hexdigit(),
                    b"space" | b"blank" => byte.is_ascii_whitespace(),
                    _ => true,
                };
                set[usize::from(byte)] |= member;
            }
            at += 2 + len + 2;
        } else if body.get(at + 1) == Some(&b'-') && at + 2 < body.len() {
            for byte in body[at]..=body[at + 2] {
                set[usize::from(byte)] = true;
            }
            at += 3;
        } else {
            set[usize::from(body[at])] = true;
            at += 1;
        }
    }
    if negate {
        for member in &mut *set {
            *member = !*member;
        }
    }
    set
}

/// Whether the glob `pattern` matches `name`, as the shell expands a path
/// part: a leading `.` must be matched by a `.` in the pattern. O(p·n),
/// with p at most [`MAX_GLOB_PART`].
fn could_match(pattern: &[u8], name: &[u8]) -> bool {
    if name.first() == Some(&b'.') && pattern.first() != Some(&b'.') {
        return false;
    }
    if pattern.len() > MAX_GLOB_PART {
        return true;
    }
    let atoms = atoms(pattern);
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < name.len() {
        let step = match atoms.get(p) {
            Some(Atom::Star) => {
                star = Some((p, t));
                p += 1;
                continue;
            }
            Some(Atom::One) => true,
            Some(Atom::Byte(byte)) => *byte == name[t],
            Some(Atom::Set(set)) => set[usize::from(name[t])],
            None => false,
        };
        if step {
            p += 1;
            t += 1;
        } else if let Some((sp, st)) = star {
            p = sp + 1;
            t = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    atoms[p..].iter().all(|a| matches!(a, Atom::Star))
}

/// Whether the glob `pattern` could match a run of digits, such as a user
/// id.
fn could_be_digits(pattern: &[u8]) -> bool {
    if pattern.len() > MAX_GLOB_PART {
        return true;
    }
    let atoms = atoms(pattern);
    !atoms.is_empty()
        && atoms.iter().all(|atom| match atom {
            Atom::Star | Atom::One => true,
            Atom::Byte(byte) => byte.is_ascii_digit(),
            Atom::Set(set) => (b'0'..=b'9').any(|d| set[usize::from(d)]),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(text: &str) -> Word {
        Word {
            text: text.to_owned(),
            raw: text.to_owned(),
            glob: text.contains(['*', '?', '[']),
            ..Word::default()
        }
    }

    #[test]
    fn globs_match_as_the_shell_expands_them() {
        for (pattern, name, want) in [
            ("*", "tauminus", true),
            ("tau*", "tauminus", true),
            ("tauminu?", "tauminus", true),
            ("taumin[u]s", "tauminus", true),
            ("taumin[!u]s", "tauminus", false),
            ("taumin[^a-t]s", "tauminus", true),
            (".[c]laude", ".claude", true),
            (".[[:alpha:]]laude", ".claude", true),
            ("[.]claude", ".claude", false),
            ("*", ".claude", false),
            ("?claude", ".claude", false),
            (".*", ".claude", true),
            (".cl*e", ".claude", true),
            ("*.json", "settings.json", true),
            ("settings.*", "settings.local.json", true),
            ("x*", "tauminus", false),
            ("[", "tauminus", false),
            ("[]]", "]", true),
        ] {
            assert_eq!(
                could_match(pattern.as_bytes(), name.as_bytes()),
                want,
                "{pattern} {name}"
            );
        }
        assert!(could_be_digits(b"1*"));
        assert!(could_be_digits(b"[0-9]*"));
        assert!(!could_be_digits(b"x*"));
    }

    /// The table answers where each `[` closes as a scan from it does,
    /// over every word of up to 6 bytes from a small alphabet.
    #[test]
    fn closing_brackets_from_the_table_agree_with_the_scan() {
        const ALPHABET: &[u8] = b"[]:!a";
        for len in 0..=6u32 {
            for mut n in 0..ALPHABET.len().pow(len) {
                let mut bytes = Vec::new();
                for _ in 0..len {
                    bytes.push(ALPHABET[n % ALPHABET.len()]);
                    n /= ALPHABET.len();
                }
                let closes = Closes::new(&bytes);
                for open in (0..bytes.len()).filter(|&at| bytes[at] == b'[') {
                    assert_eq!(
                        closes.end(open),
                        bracket_end(&bytes, open),
                        "{:?} at {open}",
                        String::from_utf8_lossy(&bytes)
                    );
                }
            }
        }
    }

    /// Each `[` or `[:` of a glob must not start a new search to the end
    /// of the word: 4 KiB of `[:` took 1.7 s that way.
    #[test]
    #[cfg_attr(debug_assertions, ignore = "times a release build")]
    fn brackets_cost_linear_time() {
        const BOUND: std::time::Duration = std::time::Duration::from_millis(5);
        for text in [
            "[:".repeat(32_768),
            "[".repeat(65_536),
            "[[:".repeat(21_845),
        ] {
            let took = (0..3)
                .map(|_| {
                    let started = std::time::Instant::now();
                    std::hint::black_box(place_of(std::hint::black_box(&text), true));
                    started.elapsed()
                })
                .min()
                .unwrap_or_default();
            assert!(took < BOUND, "{took:?}");
        }
    }

    /// Each runtime folder name with no `}` after it must not start a new
    /// search to the end of the word: 64 KiB of them took 20 ms that way.
    /// Release only, like the guard's other timing tests:
    ///
    /// ```sh
    /// cargo test --release -p tauminus-domain --lib runtime_folder_names
    /// ```
    #[test]
    #[cfg_attr(debug_assertions, ignore = "times a release build")]
    fn runtime_folder_names_cost_linear_time() {
        const BOUND: std::time::Duration = std::time::Duration::from_millis(5);
        for text in [
            format!("{}tauminus", "XDG_RUNTIME_DIR".repeat(4096)),
            format!("'{}tauminus", "XDG_RUNTIME_DIR".repeat(4096)),
            format!("{}/tauminus", "${XDG_RUNTIME_DIR".repeat(3640)),
        ] {
            let took = (0..3)
                .map(|_| {
                    let started = std::time::Instant::now();
                    std::hint::black_box(place_of(std::hint::black_box(&text), false));
                    started.elapsed()
                })
                .min()
                .unwrap_or_default();
            assert!(took < BOUND, "{took:?}");
        }
    }

    #[test]
    fn words_name_places() {
        for (text, want) in [
            ("~/.claude/settings.json", Place::Guard),
            ("~/.CLAUDE/Settings.JSON", Place::Guard),
            ("~/.cl*/settings.json", Place::Guard),
            ("--config=.claude", Place::Guard),
            ("${XDG_RUNTIME_DIR:-/tmp}/tauminus", Place::Guard),
            ("/run/user/*/tauminus", Place::Guard),
            ("~/.local", Place::Parent),
            ("~/.local/share/", Place::Parent),
            ("$XDG_RUNTIME_DIR", Place::Parent),
            ("/run/user/1000", Place::Parent),
            ("~", Place::Home),
            ("$HOME/", Place::Home),
            ("/home/ana", Place::Home),
            ("/", Place::Home),
            ("~/.local/bin", Place::None),
            ("~/src/tauminus", Place::None),
            ("~/.claude/CLAUDE.md", Place::None),
            ("build/*", Place::None),
            ("/home/ana/src", Place::None),
            ("run/user/1000/tauminus", Place::None),
            ("*/*/*/*", Place::None),
        ] {
            assert_eq!(place(&word(text)), want, "{text}");
        }
    }
}
