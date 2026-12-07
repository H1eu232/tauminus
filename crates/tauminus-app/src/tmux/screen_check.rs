// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The screen check of tmux's own client on a PTY: the one signal that a
//! client whose redraw carries no synchronized-output marks (tmux before 3.2,
//! or a `Sync` that terminal-overrides took away) has drawn a complete
//! screen.
//!
//! A check asks the server, on a channel of its own, to draw this client's
//! whole screen again (`refresh-client`) and then to show a token on its
//! status line (`display-message -c`). tmux draws a client's panes before
//! its status line in one pass, and a redraw it defers while the client's
//! terminal is behind carries the message with it, so the token reaches the
//! client's terminal after every byte of that redraw. A redraw tmux drops
//! (its output buffer grew past what the terminal reads) drops the message
//! too, or the message expires first: the token then never comes, and the
//! pane stays locked until a later check's does. Measured with tmux 3.4 and
//! 3.1c on split windows, with the status line on and off, with and
//! without `Sync`, and under a reader slower than the redraw.
//!
//! tmux cuts a message to the client's width (tmux 3.4 shows the first
//! `client_width` characters, down to 1), and of several messages in one
//! command sequence it draws only the last. So the token is 11 characters,
//! more than 64 bits, sent as chunks no wider than the client's width less
//! one column, each in a command of its own: the first with the redraw, and
//! each later one once the stream showed the one before. A message drawn
//! after the first chunk's also comes after that redraw, as tmux writes a
//! client's output in order.
//!
//! The reader of the client's stream looks for a chunk only while a check
//! is armed, only for the latest check's token, which is made of fresh
//! random bits when the check is asked for, and only for the chunk after
//! the last one it found: output that came before, a token an earlier
//! check made, or a chunk out of order opens nothing. Each chunk is
//! replaced with spaces of the same width before the view gets it, and
//! [`TerminalEvent::Drawn`] follows the last one.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex as StdMutex, PoisonError};
use std::time::Duration;

use tokio::sync::watch;

use crate::host_links::TmuxSessionIdentity;

/// Characters in a token: 11, each one of the 62 letters and digits and
/// never the one before it, so 62 x 61^10, about 65 bits.
const TOKEN_CHARS: usize = 11;

/// The letters and digits a token is made of: nothing tmux's format
/// expansion or a shell's quoting reads as anything but itself.
const ALPHANUMERIC: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// Columns of the client a chunk leaves free: one, so a chunk still fits
/// when the measured width counted a column the message cannot use.
const MARGIN: u16 = 1;

/// How long tmux's own client may take to show one chunk before the check
/// gives up and the view asks again: a redraw tmux deferred behind a slow
/// reader comes later than an idle client's.
pub(super) const CHUNK_WAIT: Duration = Duration::from_secs(5);

/// How long the token stays on the status line, by attempt: short first, so
/// an idle client shows it for a moment only, and longer once a check went
/// unanswered, so a redraw that tmux deferred behind a slow reader still
/// finds the message there.
const DISPLAY_MS: [u32; 3] = [1, 250, 1000];

/// The characters of one chunk for a client `client_width` columns wide:
/// the width less [`MARGIN`], at least 1 and at most the whole token.
pub(crate) fn chunk_chars(client_width: u16) -> usize {
    usize::from(client_width.saturating_sub(MARGIN)).clamp(1, TOKEN_CHARS)
}

/// One PTY client's check: what names it to the server, and the token its
/// stream's reader looks for.
#[derive(Debug)]
pub(super) struct ScreenCheck {
    pub(super) identity: TmuxSessionIdentity,
    /// The client's terminal, as the attach's own shell read it.
    pub(super) tty: String,
    /// tmux 3.2 or later: `display-message -d` exists.
    pub(super) timed: bool,
    pub(super) sentinel: std::sync::Arc<Sentinel>,
    attempts: AtomicU32,
}

/// A check armed on the stream: its token's chunks, in the order they are
/// sent, and how long each message stays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Armed {
    /// Which check this is: a later one replaces it on the sentinel.
    pub(super) generation: u64,
    pub(super) chunks: Vec<String>,
    /// `None` before tmux 3.2, which has no `-d`.
    pub(super) display_ms: Option<u32>,
}

impl ScreenCheck {
    pub(super) fn new(
        identity: TmuxSessionIdentity,
        tty: String,
        timed: bool,
        sentinel: std::sync::Arc<Sentinel>,
    ) -> Self {
        Self {
            identity,
            tty,
            timed,
            sentinel,
            attempts: AtomicU32::new(0),
        }
    }

    /// A new token for a client `client_width` columns wide, armed on the
    /// stream before any of it is sent.
    pub(super) fn arm(&self, client_width: u16) -> Armed {
        let attempt = self.attempts.fetch_add(1, Ordering::Relaxed) as usize;
        let token = new_token();
        let chunks: Vec<String> = token
            .as_bytes()
            .chunks(chunk_chars(client_width))
            .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
            .collect();
        let generation = self
            .sentinel
            .arm(chunks.iter().map(|c| c.as_bytes().to_vec()).collect());
        let display_ms = self
            .timed
            .then(|| DISPLAY_MS[attempt.min(DISPLAY_MS.len() - 1)]);
        Armed {
            generation,
            chunks,
            display_ms,
        }
    }

    /// The stream of the client ended: the check names nothing any more.
    pub(super) fn ended(&self) -> bool {
        self.sentinel.ended.load(Ordering::SeqCst)
    }
}

/// The token a check armed, and how many of its chunks the stream showed.
#[derive(Debug)]
struct Wanted {
    generation: u64,
    chunks: Vec<Vec<u8>>,
    found: usize,
}

/// The token the reader of one client's stream looks for, set by a check
/// and cleared when its last chunk is found.
#[derive(Debug)]
pub(super) struct Sentinel {
    wanted: StdMutex<Option<Wanted>>,
    /// The check armed last, and how many of its chunks were found; also
    /// bumped when the stream ends.
    progress: watch::Sender<(u64, usize)>,
    generations: std::sync::atomic::AtomicU64,
    ended: AtomicBool,
}

impl Default for Sentinel {
    fn default() -> Self {
        Self {
            wanted: StdMutex::default(),
            progress: watch::Sender::new((0, 0)),
            generations: std::sync::atomic::AtomicU64::new(0),
            ended: AtomicBool::new(false),
        }
    }
}

impl Sentinel {
    /// Arms `chunks` as the token to look for, replacing any other. The new
    /// check's generation.
    fn arm(&self, chunks: Vec<Vec<u8>>) -> u64 {
        let mut wanted = self.wanted.lock().unwrap_or_else(PoisonError::into_inner);
        let generation = self.generations.fetch_add(1, Ordering::SeqCst) + 1;
        *wanted = Some(Wanted {
            generation,
            chunks,
            found: 0,
        });
        self.progress.send_replace((generation, 0));
        generation
    }

    /// The chunk to look for next: the check's generation, and the chunk.
    fn next(&self) -> Option<(u64, Vec<u8>)> {
        self.wanted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(|w| Some((w.generation, w.chunks.get(w.found)?.clone())))
    }

    /// Notes that the chunk [`next`](Self::next) gave for `generation` came.
    /// Whether it was the token's last; a check armed since keeps its own.
    fn found(&self, generation: u64) -> bool {
        let mut wanted = self.wanted.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(current) = wanted.as_mut().filter(|w| w.generation == generation) else {
            return false;
        };
        current.found += 1;
        let found = current.found;
        let last = found == current.chunks.len();
        if last {
            *wanted = None;
        }
        self.progress.send_replace((generation, found));
        last
    }

    /// Waits until the stream showed `count` chunks of check `generation`.
    /// False when another check replaced it, the stream ended, or `wait`
    /// passed first.
    pub(super) async fn wait_found(&self, generation: u64, count: usize, wait: Duration) -> bool {
        let mut progress = self.progress.subscribe();
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            if self.ended.load(Ordering::SeqCst) {
                return false;
            }
            let (current, found) = *progress.borrow_and_update();
            if current != generation {
                return false;
            }
            if found >= count {
                return true;
            }
            if !matches!(
                tokio::time::timeout_at(deadline, progress.changed()).await,
                Ok(Ok(()))
            ) {
                return false;
            }
        }
    }

    pub(super) fn end(&self) {
        self.ended.store(true, Ordering::SeqCst);
        self.progress.send_modify(|_| {});
    }
}

/// What the reader passes on for one chunk.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Piece {
    Output(Vec<u8>),
    /// The token's last chunk was here: what came before is a complete
    /// screen.
    Drawn,
}

/// Scans a client's stream for the armed token's next chunk, in the text the
/// stream prints: a chunk's characters inside an escape sequence (a cursor
/// move's digits, an SGR's `m`, a title) are no chunk, and are never
/// blanked. While a chunk is armed, the longest end of a read that could
/// begin it is held back until the next read, so a chunk split across reads
/// is found and blanked whole; the caller flushes what is held when no read
/// follows soon. O(n c) per read of n bytes, for chunks of c, at most
/// [`TOKEN_CHARS`], bytes.
#[derive(Debug, Default)]
pub(super) struct Scan {
    held: Vec<u8>,
    /// Where the escape sequence parser is before `held`, or before the next
    /// read when nothing is held.
    vt: Vt,
}

/// Where a byte of the stream falls: printed text, or inside an escape
/// sequence. Enough of ECMA-48 to tell the two apart in what tmux writes:
/// `ESC` sequences with intermediates, CSI, and the strings (OSC, DCS, APC,
/// PM, SOS) up to BEL or ST.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Vt {
    #[default]
    Ground,
    Escape,
    Intermediate,
    Csi,
    Str,
    StrEscape,
}

impl Vt {
    fn next(self, byte: u8) -> Self {
        match (self, byte) {
            (Self::Str, 0x07) | (Self::StrEscape, b'\\') => Self::Ground,
            (Self::Str | Self::StrEscape, 0x1b) => Self::StrEscape,
            (Self::Str | Self::StrEscape, _) | (Self::Escape, b']' | b'P' | b'_' | b'^' | b'X') => {
                Self::Str
            }
            (_, 0x1b) => Self::Escape,
            (Self::Escape, b'[') => Self::Csi,
            (Self::Escape | Self::Intermediate, 0x20..=0x2f) => Self::Intermediate,
            (Self::Csi, 0x40..=0x7e | 0x18 | 0x1a)
            | (Self::Escape | Self::Intermediate | Self::Ground, _) => Self::Ground,
            (Self::Csi, _) => Self::Csi,
        }
    }
}

/// The parser's state before each byte of `bytes`, and after the last,
/// from `start`. O(n).
fn states(start: Vt, bytes: &[u8]) -> Vec<Vt> {
    let mut before = Vec::with_capacity(bytes.len() + 1);
    let mut vt = start;
    for &byte in bytes {
        before.push(vt);
        vt = vt.next(byte);
    }
    before.push(vt);
    before
}

/// Where `needle` first occurs in `bytes` from `from` on as printed text:
/// every byte of it in [`Vt::Ground`] by `before`. O(n m).
fn find_text(bytes: &[u8], before: &[Vt], from: usize, needle: &[u8]) -> Option<usize> {
    let len = needle.len();
    (from..(bytes.len() + 1).saturating_sub(len)).find(|&at| {
        bytes[at..at + len] == *needle && before[at..at + len].iter().all(|&s| s == Vt::Ground)
    })
}

/// Where `needle` first occurs from `from` on in the text a stream that
/// starts in [`Vt::Ground`] prints, for tests that read a real client.
#[cfg(test)]
pub(crate) fn find_printed(bytes: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    find_text(bytes, &states(Vt::Ground, bytes), from, needle)
}

/// The bytes a stream that starts in [`Vt::Ground`] prints, escape
/// sequences left out, for tests that read a real client.
#[cfg(test)]
pub(crate) fn printed_text(bytes: &[u8]) -> Vec<u8> {
    let before = states(Vt::Ground, bytes);
    bytes
        .iter()
        .zip(&before)
        .filter(|&(&byte, &vt)| vt == Vt::Ground && byte != 0x1b)
        .map(|(&byte, _)| byte)
        .collect()
}

impl Scan {
    /// The pieces to pass on for `chunk`, in order.
    pub(super) fn feed(&mut self, sentinel: &Sentinel, chunk: Vec<u8>) -> Vec<Piece> {
        // The chunk itself when nothing is held, as is usual: no copy.
        let mut seen = std::mem::take(&mut self.held);
        if seen.is_empty() {
            seen = chunk;
        } else {
            seen.extend(chunk);
        }
        let before = states(self.vt, &seen);
        let vt = before[seen.len()];
        let text = |at: usize, len: usize| before[at..at + len].iter().all(|&s| s == Vt::Ground);
        let mut pieces = Vec::new();
        let mut from = 0;
        while let Some((generation, token)) = sentinel.next() {
            let len = token.len();
            if let Some(at) = find_text(&seen, &before, from, &token) {
                seen[at..at + len].fill(b' ');
                pieces.push(Piece::Output(seen[from..at + len].to_vec()));
                from = at + len;
                if sentinel.found(generation) {
                    pieces.push(Piece::Drawn);
                }
                continue;
            }
            let end = seen.len();
            let keep = (1..len.min(end - from + 1))
                .rev()
                .find(|&n| seen[end - n..] == token[..n] && text(end - n, n))
                .unwrap_or(0);
            self.held = seen.split_off(end - keep);
            self.vt = before[end - keep];
            if seen.len() > from {
                pieces.push(Piece::Output(seen[from..].to_vec()));
            }
            return pieces;
        }
        self.vt = vt;
        if seen.len() > from {
            pieces.push(Piece::Output(seen[from..].to_vec()));
        }
        pieces
    }

    /// Bytes held back, if any.
    pub(super) fn holding(&self) -> bool {
        !self.held.is_empty()
    }

    /// What is held back, to pass on now.
    pub(super) fn flush(&mut self) -> Option<Vec<u8>> {
        if self.held.is_empty() {
            return None;
        }
        let held = std::mem::take(&mut self.held);
        self.vt = held.iter().fold(self.vt, |vt, &byte| vt.next(byte));
        Some(held)
    }
}

/// A token for one check: [`TOKEN_CHARS`] letters and digits, no two
/// neighbours equal, so no terminal shorthand for a repeated character can
/// split it. The bits come from the process's randomly keyed hasher, a
/// counter and the clock, as the attach's nonce.
fn new_token() -> String {
    use std::hash::{BuildHasher as _, Hasher as _};
    static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    let mut bits = [0_u64; 2];
    for (lane, word) in (0_u8..).zip(bits.iter_mut()) {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u8(lane);
        hasher.write_u64(count);
        hasher.write_u128(nanos);
        *word = hasher.finish();
    }
    let mut pool = u128::from(bits[0]) << 64 | u128::from(bits[1]);
    let mut out = String::with_capacity(TOKEN_CHARS);
    let mut last: Option<usize> = None;
    while out.len() < TOKEN_CHARS {
        let index = match last {
            None => {
                let d = (pool % 62) as usize;
                pool /= 62;
                d
            }
            // One of the 61 characters that differ from the last.
            Some(previous) => {
                let pick = (pool % 61) as usize;
                pool /= 61;
                if pick >= previous { pick + 1 } else { pick }
            }
        };
        out.push(char::from(ALPHANUMERIC[index]));
        last = Some(index);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn armed(chunks: &[&str]) -> Sentinel {
        let sentinel = Sentinel::default();
        sentinel.arm(chunks.iter().map(|c| c.as_bytes().to_vec()).collect());
        sentinel
    }

    fn out(bytes: &[u8]) -> Piece {
        Piece::Output(bytes.to_vec())
    }

    fn check(timed: bool, sentinel: std::sync::Arc<Sentinel>) -> ScreenCheck {
        let identity = TmuxSessionIdentity {
            key: tauminus_domain::SessionKey::new(
                tauminus_domain::HostRef::Saved(tauminus_domain::HostId::parse("host-a").unwrap()),
                tauminus_domain::RuntimeInstance::parse("tmux:42:1700000000").unwrap(),
                tauminus_domain::RuntimeId::parse("$1").unwrap(),
            ),
            created_seconds: 1,
        };
        ScreenCheck::new(identity, "/dev/pts/3".into(), timed, sentinel)
    }

    #[test]
    fn a_token_has_11_alphanumerics_no_equal_neighbours_and_over_64_bits() {
        // 62 choices for the first character, 61 for each later one.
        assert!(62 * 61_u128.pow(10) > 1 << 64);
        let tokens: std::collections::HashSet<String> = (0..1000).map(|_| new_token()).collect();
        assert_eq!(tokens.len(), 1000);
        for token in &tokens {
            assert_eq!(token.len(), TOKEN_CHARS);
            assert!(token.bytes().all(|b| b.is_ascii_alphanumeric()), "{token}");
            assert!(token.as_bytes().windows(2).all(|w| w[0] != w[1]), "{token}");
        }
    }

    #[test]
    fn a_chunk_fits_the_client_less_one_column_down_to_one_character() {
        let widths = [0, 1, 2, 3, 10, 11, 12, 23, 80, u16::MAX];
        let chars: Vec<usize> = widths.into_iter().map(chunk_chars).collect();
        assert_eq!(chars, [1, 1, 1, 2, 9, 10, 11, 11, 11, 11]);
    }

    #[test]
    fn a_check_splits_its_token_into_chunks_that_fit_the_client() {
        let sentinel = std::sync::Arc::new(Sentinel::default());
        let check = check(true, std::sync::Arc::clone(&sentinel));
        for (width, sizes) in [
            (80, vec![11]),
            (23, vec![11]),
            (10, vec![9, 2]),
            (4, vec![3, 3, 3, 2]),
            (2, vec![1; 11]),
            (1, vec![1; 11]),
        ] {
            let armed = check.arm(width);
            let lengths: Vec<usize> = armed.chunks.iter().map(String::len).collect();
            assert_eq!(lengths, sizes, "{width}");
            assert_eq!(armed.chunks.concat().len(), TOKEN_CHARS);
            assert_eq!(
                sentinel.next(),
                Some((armed.generation, armed.chunks[0].clone().into_bytes()))
            );
        }
    }

    #[test]
    fn nothing_is_looked_for_while_no_check_is_armed() {
        let sentinel = Sentinel::default();
        let mut scan = Scan::default();
        assert_eq!(
            scan.feed(&sentinel, b"0a1b2c3d".to_vec()),
            vec![out(b"0a1b2c3d")]
        );
        assert!(!scan.holding());
    }

    #[test]
    fn a_partial_redraw_without_the_token_marks_nothing() {
        let sentinel = armed(&["Q7kM2xP9aLz"]);
        let mut scan = Scan::default();
        let pieces = scan.feed(&sentinel, b"\x1b[1;1Hleft$ \xe2\x94\x82 right$".to_vec());
        assert!(!pieces.contains(&Piece::Drawn));
        assert_eq!(sentinel.next().map(|n| n.1), Some(b"Q7kM2xP9aLz".to_vec()));
    }

    #[test]
    fn the_token_after_the_redraw_is_blanked_and_marks_the_screen_drawn() {
        let sentinel = armed(&["Q7kM2xP9aLz"]);
        let mut scan = Scan::default();
        let pieces = scan.feed(
            &sentinel,
            b"screen\x1b[30m\x1b[43m\r\nQ7kM2xP9aLz   \x1b[Hafter".to_vec(),
        );
        assert_eq!(
            pieces,
            vec![
                out(b"screen\x1b[30m\x1b[43m\r\n           "),
                Piece::Drawn,
                out(b"   \x1b[Hafter"),
            ]
        );
        // Found once: the same bytes again are output.
        assert_eq!(
            scan.feed(&sentinel, b"Q7kM2xP9aLz".to_vec()),
            vec![out(b"Q7kM2xP9aLz")]
        );
    }

    #[test]
    fn chunks_mark_the_screen_only_all_of_them_and_in_order() {
        let sentinel = armed(&["Q7k", "M2x", "P9"]);
        let mut scan = Scan::default();
        // A later chunk before the first is output, and counts for nothing.
        assert_eq!(scan.feed(&sentinel, b"M2x ".to_vec()), vec![out(b"M2x ")]);
        assert_eq!(
            scan.feed(&sentinel, b"\r\nQ7k\x1b[m".to_vec()),
            vec![out(b"\r\n   "), out(b"\x1b[m")]
        );
        assert_eq!(sentinel.next().map(|n| n.1), Some(b"M2x".to_vec()));
        // The last before the middle one: still output.
        assert_eq!(scan.feed(&sentinel, b"P9 ".to_vec()), vec![out(b"P9 ")]);
        assert_eq!(
            scan.feed(&sentinel, b"\r\nM2x".to_vec()),
            vec![out(b"\r\n   ")]
        );
        assert_eq!(
            scan.feed(&sentinel, b"\r\nP9\x1b[m".to_vec()),
            vec![out(b"\r\n  "), Piece::Drawn, out(b"\x1b[m")]
        );
        assert_eq!(sentinel.next(), None);
    }

    #[test]
    fn one_character_chunks_need_every_one_in_order() {
        let token = "Q7kM2xP9aLz";
        let chunks: Vec<String> = token.chars().map(String::from).collect();
        let sentinel = armed(&chunks.iter().map(String::as_str).collect::<Vec<_>>());
        let mut scan = Scan::default();
        let mut drawn = 0;
        for (i, c) in token.chars().enumerate() {
            let pieces = scan.feed(&sentinel, format!("\r\n{c}").into_bytes());
            assert_eq!(pieces.first(), Some(&out(b"\r\n ")), "{i}");
            drawn += pieces.iter().filter(|p| **p == Piece::Drawn).count();
            assert_eq!(drawn, usize::from(i + 1 == token.len()), "{i}");
        }
    }

    #[test]
    fn a_chunk_inside_an_escape_sequence_is_no_chunk_and_stays_as_it_is() {
        // An SGR's `m`, a cursor move's digits, a title: none is printed.
        let sentinel = armed(&["m", "43m", "Q7k", "H"]);
        let mut scan = Scan::default();
        let stream = b"\x1b[30m\x1b[43m\x1b]2;Q7k 43m\x07\x1bP=1s\x1b\\\x1b(B\x1b[24;1H\r\nm";
        assert_eq!(
            scan.feed(&sentinel, stream.to_vec()),
            vec![out(&[&stream[..stream.len() - 1], &b" "[..]].concat())]
        );
        // Split across reads, mid sequence: still inside it.
        assert_eq!(
            scan.feed(&sentinel, b"\x1b[4".to_vec()),
            vec![out(b"\x1b[4")]
        );
        assert_eq!(scan.feed(&sentinel, b"3m43m".to_vec()), vec![out(b"3m   ")]);
        assert_eq!(
            scan.feed(&sentinel, b"\x1b]0;".to_vec()),
            vec![out(b"\x1b]0;")]
        );
        assert_eq!(
            scan.feed(&sentinel, b"Q7k\x1b\\Q7".to_vec()),
            vec![out(b"Q7k\x1b\\")]
        );
        assert_eq!(
            scan.feed(&sentinel, b"k\x1b[1;1H".to_vec()),
            vec![out(b"   "), out(b"\x1b[1;1H")]
        );
        assert_eq!(
            scan.feed(&sentinel, b"H".to_vec()),
            vec![out(b" "), Piece::Drawn]
        );
    }

    #[test]
    fn a_token_split_across_reads_is_found_and_blanked_whole() {
        let sentinel = armed(&["Q7kM2xP9aLz"]);
        let mut scan = Scan::default();
        assert_eq!(
            scan.feed(&sentinel, b"screen\r\nQ7kM".to_vec()),
            vec![out(b"screen\r\n")]
        );
        assert!(scan.holding());
        assert_eq!(scan.feed(&sentinel, b"2xP".to_vec()), Vec::<Piece>::new());
        assert_eq!(
            scan.feed(&sentinel, b"9aLz  ".to_vec()),
            vec![out(b"           "), Piece::Drawn, out(b"  ")]
        );
    }

    #[test]
    fn output_held_back_as_a_possible_start_goes_on_when_flushed_or_unmatched() {
        let sentinel = armed(&["Q7kM2xP9aLz"]);
        let mut scan = Scan::default();
        assert_eq!(scan.feed(&sentinel, b"$ Q7".to_vec()), vec![out(b"$ ")]);
        assert_eq!(scan.flush(), Some(b"Q7".to_vec()));
        assert_eq!(scan.feed(&sentinel, b"Q7".to_vec()), Vec::<Piece>::new());
        assert_eq!(scan.feed(&sentinel, b"x".to_vec()), vec![out(b"Q7x")]);
        assert!(!scan.holding());
    }

    #[test]
    fn a_token_printed_before_the_check_was_armed_opens_nothing() {
        // The pane's program printed what later is the token: no check was
        // armed, so it went on as output.
        let sentinel = Sentinel::default();
        let mut scan = Scan::default();
        assert_eq!(
            scan.feed(&sentinel, b"Q7kM2xP9aLz".to_vec()),
            vec![out(b"Q7kM2xP9aLz")]
        );
        sentinel.arm(vec![b"Q7kM2xP9aLz".to_vec()]);
        let pieces = scan.feed(&sentinel, b"\x1b[Hredraw".to_vec());
        assert!(!pieces.contains(&Piece::Drawn));
    }

    #[test]
    fn only_the_latest_check_token_marks_the_screen() {
        let sentinel = armed(&["Q7kM2xP9aLz"]);
        // A second check replaced the first before its token came.
        sentinel.arm(vec![b"zLa9Px2Mk7Q".to_vec()]);
        let mut scan = Scan::default();
        let late = scan.feed(&sentinel, b"\r\nQ7kM2xP9aLz\x1b[H".to_vec());
        assert!(!late.contains(&Piece::Drawn));
        let pieces = scan.feed(&sentinel, b"\r\nzLa9Px2Mk7Q".to_vec());
        assert_eq!(pieces, vec![out(b"\r\n           "), Piece::Drawn]);
        assert_eq!(sentinel.next(), None);
    }

    #[tokio::test]
    async fn a_check_waits_for_each_chunk_and_stops_for_a_newer_check_or_an_ended_stream() {
        let sentinel = std::sync::Arc::new(Sentinel::default());
        let first = sentinel.arm(vec![b"Q7k".to_vec(), b"M2x".to_vec()]);
        let short = Duration::from_millis(20);
        assert!(!sentinel.wait_found(first, 1, short).await, "nothing came");
        let waiting = tokio::spawn({
            let sentinel = std::sync::Arc::clone(&sentinel);
            async move { sentinel.wait_found(first, 1, CHUNK_WAIT).await }
        });
        tokio::task::yield_now().await;
        let mut scan = Scan::default();
        scan.feed(&sentinel, b"Q7k".to_vec());
        assert!(waiting.await.unwrap(), "the first chunk came");

        let waiting = tokio::spawn({
            let sentinel = std::sync::Arc::clone(&sentinel);
            async move { sentinel.wait_found(first, 2, CHUNK_WAIT).await }
        });
        tokio::task::yield_now().await;
        let second = sentinel.arm(vec![b"zLa".to_vec()]);
        assert!(!waiting.await.unwrap(), "a newer check replaced it");

        let waiting = tokio::spawn({
            let sentinel = std::sync::Arc::clone(&sentinel);
            async move { sentinel.wait_found(second, 1, CHUNK_WAIT).await }
        });
        tokio::task::yield_now().await;
        sentinel.end();
        assert!(!waiting.await.unwrap(), "the stream ended");
    }

    #[test]
    fn a_check_without_display_time_leaves_tmux_its_own() {
        let sentinel = std::sync::Arc::new(Sentinel::default());
        let old = check(false, std::sync::Arc::clone(&sentinel));
        let armed = old.arm(80);
        assert_eq!(armed.display_ms, None);
        assert_eq!(
            sentinel.next(),
            Some((armed.generation, armed.chunks[0].clone().into_bytes()))
        );
        let new = check(true, sentinel);
        let shown: Vec<Option<u32>> = (0..4).map(|_| new.arm(80).display_ms).collect();
        assert_eq!(shown, [Some(1), Some(250), Some(1000), Some(1000)]);
    }
}
