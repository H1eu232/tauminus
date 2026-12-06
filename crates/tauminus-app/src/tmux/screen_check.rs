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
//! The reader of the client's stream looks for the token only while a check
//! is armed, and only for the token of the latest check, which is made of
//! fresh random bits when the check is asked for: output that came before,
//! or a token an earlier check made, opens nothing. The token is replaced
//! with spaces of the same width before the view gets it, and
//! [`TerminalEvent::Drawn`] follows it.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex as StdMutex, PoisonError};

use crate::host_links::TmuxSessionIdentity;

/// Characters in a token: 24, each one of 16 and never the one before it,
/// about 94 bits.
const TOKEN_CHARS: usize = 24;

/// How long the token stays on the status line, by attempt: short first, so
/// an idle client shows it for a moment only, and longer once a check went
/// unanswered, so a redraw that tmux deferred behind a slow reader still
/// finds the message there.
const DISPLAY_MS: [u32; 3] = [1, 250, 1000];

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

    /// A new token, armed on the stream before it is sent, and how long the
    /// message stays (`None` before tmux 3.2, which has no `-d`).
    pub(super) fn arm(&self) -> (String, Option<u32>) {
        let attempt = self.attempts.fetch_add(1, Ordering::Relaxed) as usize;
        let token = new_token();
        self.sentinel.arm(token.as_bytes().to_vec());
        let display = self
            .timed
            .then(|| DISPLAY_MS[attempt.min(DISPLAY_MS.len() - 1)]);
        (token, display)
    }

    /// The stream of the client ended: the check names nothing any more.
    pub(super) fn ended(&self) -> bool {
        self.sentinel.ended.load(Ordering::SeqCst)
    }
}

/// The token the reader of one client's stream looks for, set by a check
/// and cleared when found.
#[derive(Debug, Default)]
pub(super) struct Sentinel {
    armed: StdMutex<Option<Vec<u8>>>,
    ended: AtomicBool,
}

impl Sentinel {
    fn arm(&self, token: Vec<u8>) {
        *self.armed.lock().unwrap_or_else(PoisonError::into_inner) = Some(token);
    }

    fn armed(&self) -> Option<Vec<u8>> {
        self.armed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Clears `token` if it is still the armed one: a later check's stays.
    fn disarm(&self, token: &[u8]) {
        let mut armed = self.armed.lock().unwrap_or_else(PoisonError::into_inner);
        if armed.as_deref() == Some(token) {
            *armed = None;
        }
    }

    pub(super) fn end(&self) {
        self.ended.store(true, Ordering::SeqCst);
    }
}

/// What the reader passes on for one chunk.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Piece {
    Output(Vec<u8>),
    /// The token was here: what came before is a complete screen.
    Drawn,
}

/// Scans a client's stream for the armed token. While a token is armed, the
/// longest end of a chunk that could begin it is held back until the next
/// chunk, so a token split across chunks is found and blanked whole; the
/// caller flushes what is held when no chunk follows soon. O(n) per chunk
/// for a token of fixed length.
#[derive(Debug, Default)]
pub(super) struct Scan {
    held: Vec<u8>,
}

impl Scan {
    /// The pieces to pass on for `chunk`, in order.
    pub(super) fn feed(&mut self, sentinel: &Sentinel, chunk: Vec<u8>) -> Vec<Piece> {
        let Some(token) = sentinel.armed() else {
            return self.flush_with(chunk);
        };
        let mut seen = std::mem::take(&mut self.held);
        seen.extend_from_slice(&chunk);
        if let Some(at) = seen
            .windows(token.len())
            .position(|w| w == token.as_slice())
        {
            sentinel.disarm(&token);
            let end = at + token.len();
            seen[at..end].fill(b' ');
            let rest = seen.split_off(end);
            let mut pieces = vec![Piece::Output(seen), Piece::Drawn];
            if !rest.is_empty() {
                pieces.push(Piece::Output(rest));
            }
            return pieces;
        }
        let keep = (1..token.len().min(seen.len() + 1))
            .rev()
            .find(|&n| seen.ends_with(&token[..n]))
            .unwrap_or(0);
        self.held = seen.split_off(seen.len() - keep);
        if seen.is_empty() {
            Vec::new()
        } else {
            vec![Piece::Output(seen)]
        }
    }

    /// Bytes held back, if any.
    pub(super) fn holding(&self) -> bool {
        !self.held.is_empty()
    }

    /// What is held back, to pass on now.
    pub(super) fn flush(&mut self) -> Option<Vec<u8>> {
        (!self.held.is_empty()).then(|| std::mem::take(&mut self.held))
    }

    fn flush_with(&mut self, chunk: Vec<u8>) -> Vec<Piece> {
        let mut out = std::mem::take(&mut self.held);
        if out.is_empty() {
            out = chunk;
        } else {
            out.extend_from_slice(&chunk);
        }
        if out.is_empty() {
            Vec::new()
        } else {
            vec![Piece::Output(out)]
        }
    }
}

/// A token for one check: 24 lowercase hex digits, no two neighbours equal,
/// so no terminal shorthand for a repeated character can split it. The bits
/// come from the process's randomly keyed hasher, a counter and the clock,
/// as the attach's nonce.
fn new_token() -> String {
    use std::hash::{BuildHasher as _, Hasher as _};
    static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    const HEX: &[u8; 16] = b"0123456789abcdef";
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
        let digit = match last {
            None => {
                let d = (pool % 16) as usize;
                pool /= 16;
                d
            }
            // One of the 15 digits that differ from the last.
            Some(previous) => {
                let pick = (pool % 15) as usize;
                pool /= 15;
                if pick >= previous { pick + 1 } else { pick }
            }
        };
        out.push(char::from(HEX[digit]));
        last = Some(digit);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn armed(token: &str) -> Sentinel {
        let sentinel = Sentinel::default();
        sentinel.arm(token.as_bytes().to_vec());
        sentinel
    }

    fn out(bytes: &[u8]) -> Piece {
        Piece::Output(bytes.to_vec())
    }

    #[test]
    fn a_token_has_24_hex_digits_and_no_equal_neighbours() {
        let tokens: std::collections::HashSet<String> = (0..1000).map(|_| new_token()).collect();
        assert_eq!(tokens.len(), 1000);
        for token in &tokens {
            assert_eq!(token.len(), TOKEN_CHARS);
            assert!(
                token
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            );
            assert!(token.as_bytes().windows(2).all(|w| w[0] != w[1]), "{token}");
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
        let sentinel = armed("0a1b2c3d4e5f");
        let mut scan = Scan::default();
        let pieces = scan.feed(&sentinel, b"\x1b[1;1Hleft$ \xe2\x94\x82 right$".to_vec());
        assert!(!pieces.contains(&Piece::Drawn));
        assert_eq!(sentinel.armed().as_deref(), Some(&b"0a1b2c3d4e5f"[..]));
    }

    #[test]
    fn the_token_after_the_redraw_is_blanked_and_marks_the_screen_drawn() {
        let sentinel = armed("0a1b2c3d4e5f");
        let mut scan = Scan::default();
        let pieces = scan.feed(
            &sentinel,
            b"screen\x1b[30m\x1b[43m\r\n0a1b2c3d4e5f   \x1b[Hafter".to_vec(),
        );
        assert_eq!(
            pieces,
            vec![
                out(b"screen\x1b[30m\x1b[43m\r\n            "),
                Piece::Drawn,
                out(b"   \x1b[Hafter"),
            ]
        );
        // Found once: the same bytes again are output.
        assert_eq!(
            scan.feed(&sentinel, b"0a1b2c3d4e5f".to_vec()),
            vec![out(b"0a1b2c3d4e5f")]
        );
    }

    #[test]
    fn a_token_split_across_chunks_is_found_and_blanked_whole() {
        let sentinel = armed("0a1b2c3d4e5f");
        let mut scan = Scan::default();
        assert_eq!(
            scan.feed(&sentinel, b"screen\r\n0a1b".to_vec()),
            vec![out(b"screen\r\n")]
        );
        assert!(scan.holding());
        assert_eq!(scan.feed(&sentinel, b"2c3d".to_vec()), Vec::<Piece>::new());
        assert_eq!(
            scan.feed(&sentinel, b"4e5f  ".to_vec()),
            vec![out(b"            "), Piece::Drawn, out(b"  ")]
        );
    }

    #[test]
    fn output_held_back_as_a_possible_start_goes_on_when_flushed_or_unmatched() {
        let sentinel = armed("0a1b2c3d4e5f");
        let mut scan = Scan::default();
        assert_eq!(scan.feed(&sentinel, b"$ 0a".to_vec()), vec![out(b"$ ")]);
        assert_eq!(scan.flush(), Some(b"0a".to_vec()));
        assert_eq!(scan.feed(&sentinel, b"0a".to_vec()), Vec::<Piece>::new());
        assert_eq!(scan.feed(&sentinel, b"x".to_vec()), vec![out(b"0ax")]);
        assert!(!scan.holding());
    }

    #[test]
    fn a_token_printed_before_the_check_was_armed_opens_nothing() {
        // The pane's program printed what later is the token: no check was
        // armed, so it went on as output.
        let sentinel = Sentinel::default();
        let mut scan = Scan::default();
        assert_eq!(
            scan.feed(&sentinel, b"0a1b2c3d4e5f".to_vec()),
            vec![out(b"0a1b2c3d4e5f")]
        );
        sentinel.arm(b"0a1b2c3d4e5f".to_vec());
        let pieces = scan.feed(&sentinel, b"\x1b[Hredraw".to_vec());
        assert!(!pieces.contains(&Piece::Drawn));
    }

    #[test]
    fn only_the_latest_check_token_marks_the_screen() {
        let sentinel = armed("0a1b2c3d4e5f");
        // A second check replaced the first before its token came.
        sentinel.arm(b"f5e4d3c2b1a0".to_vec());
        let mut scan = Scan::default();
        let late = scan.feed(&sentinel, b"\r\n0a1b2c3d4e5f\x1b[H".to_vec());
        assert!(!late.contains(&Piece::Drawn));
        let pieces = scan.feed(&sentinel, b"\r\nf5e4d3c2b1a0".to_vec());
        assert_eq!(pieces, vec![out(b"\r\n            "), Piece::Drawn]);
        assert_eq!(sentinel.armed(), None);
    }

    #[test]
    fn a_check_without_display_time_leaves_tmux_its_own() {
        let identity = TmuxSessionIdentity {
            key: tauminus_domain::SessionKey::new(
                tauminus_domain::HostRef::Saved(tauminus_domain::HostId::parse("host-a").unwrap()),
                tauminus_domain::RuntimeInstance::parse("tmux:42:1700000000").unwrap(),
                tauminus_domain::RuntimeId::parse("$1").unwrap(),
            ),
            created_seconds: 1,
        };
        let sentinel = std::sync::Arc::new(Sentinel::default());
        let old = ScreenCheck::new(
            identity.clone(),
            "/dev/pts/3".into(),
            false,
            sentinel.clone(),
        );
        let (token, display) = old.arm();
        assert_eq!(display, None);
        assert_eq!(sentinel.armed(), Some(token.into_bytes()));
        let new = ScreenCheck::new(identity, "/dev/pts/3".into(), true, sentinel);
        let shown: Vec<Option<u32>> = (0..4).map(|_| new.arm().1).collect();
        assert_eq!(shown, [Some(1), Some(250), Some(1000), Some(1000)]);
    }
}
