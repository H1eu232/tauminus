// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The screen check of tmux's own client on a PTY: the one signal that a
//! client whose redraw carries no synchronized-output marks (a `Sync` that
//! terminal-overrides took away) has drawn a complete screen.
//!
//! The signal is a window title that only tmux writes. A check sets the
//! session's `set-titles` on and its `set-titles-string` to a format that
//! is a fresh 128-bit nonce for this client's terminal (`client_tty`) and
//! the session's own title for any other client, then asks for a redraw.
//! tmux 3.4 writes a client's title in exactly one place,
//! `server_client_check_redraw` (server-client.c:2659): when the client
//! needs a full redraw and its output buffer is empty (server-client.c:2599
//! defers a redraw while bytes are queued), it writes the title if the
//! expanded string changed (server-client.c:2697-2700) and then the whole
//! screen (`screen_redraw_screen`, server-client.c:2662),
//! in one synchronous pass into the client's ordered output buffer. A
//! title comes before the redraw of its pass, so one title proves nothing
//! about that redraw. Two do: once the stream showed the first nonce
//! (`N1`), its redraw is already queued behind it; the check then sets a
//! second nonce (`N2`), whose title tmux can only write in a later pass,
//! after every byte of the first redraw. `N2` marks the screen drawn.
//!
//! Pane output cannot forge it. tmux parses every byte a pane writes and
//! draws the result: a pane's own title (OSC 0 or 2) becomes `pane_title`
//! (input.c:2375),
//! which the literal nonce never names, and printed text, however it
//! repeats the nonce's characters, is never the escape sequence the reader
//! wants. Only `allow-passthrough` (off by default, input.c:2323) passes a
//! pane's raw bytes on, and those would have to carry the fresh 128-bit
//! nonce, which only a process that can run tmux commands on this server
//! can read.
//!
//! The reader of the client's stream looks for a title only while a check
//! is armed, only the latest check's nonces, and only the next one in
//! order. Each title it finds is taken out of the stream, so the view
//! never shows it, and [`TerminalEvent::Drawn`] follows the second. A
//! terminal without titles (`tsl`) gets none: the check then times out and
//! the pane stays locked.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex as StdMutex, PoisonError};
use std::time::Duration;

use tokio::sync::watch;

use crate::host_links::TmuxSessionIdentity;

/// How long tmux's own client may take to show one title before the check
/// gives up and the view asks again: a redraw tmux deferred behind a slow
/// reader comes later than an idle client's.
pub(super) const SIGNAL_WAIT: Duration = Duration::from_secs(5);

/// How tmux starts a title: `ESC ] 0 ;` (its `title` terminal feature,
/// tty-features.c:51-54), or
/// `ESC ] 2 ;` (a terminfo `tsl` that sets the window title only).
const TITLE_STARTS: [&[u8]; 2] = [b"\x1b]0;", b"\x1b]2;"];

/// How tmux ends a title: BEL (the feature's `fsl`), or ST.
const TITLE_ENDS: [&[u8]; 2] = [b"\x07", b"\x1b\\"];

/// One PTY client's check: what names it to the server, and the nonces its
/// stream's reader looks for.
#[derive(Debug)]
pub(super) struct ScreenCheck {
    pub(super) identity: TmuxSessionIdentity,
    /// The client's terminal, as the attach's own shell read it.
    pub(super) tty: String,
    pub(super) sentinel: std::sync::Arc<Sentinel>,
}

/// A check armed on the stream: its two nonces, in the order they are set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Armed {
    /// Which check this is: a later one replaces it on the sentinel.
    pub(super) generation: u64,
    pub(super) nonces: [String; 2],
}

impl ScreenCheck {
    pub(super) fn new(
        identity: TmuxSessionIdentity,
        tty: String,
        sentinel: std::sync::Arc<Sentinel>,
    ) -> Self {
        Self {
            identity,
            tty,
            sentinel,
        }
    }

    /// Two new nonces, armed on the stream before either is set.
    pub(super) fn arm(&self) -> Armed {
        let nonces = [super::attach::attach_nonce(), super::attach::attach_nonce()];
        let generation = self
            .sentinel
            .arm(nonces.iter().map(|n| n.as_bytes().to_vec()).collect());
        Armed { generation, nonces }
    }

    /// The stream of the client ended: the check names nothing any more.
    pub(super) fn ended(&self) -> bool {
        self.sentinel.ended.load(Ordering::SeqCst)
    }
}

/// The nonces a check armed, and how many of their titles the stream
/// showed.
#[derive(Debug)]
struct Wanted {
    generation: u64,
    nonces: Vec<Vec<u8>>,
    found: usize,
}

/// The nonces the reader of one client's stream looks for, set by a check
/// and cleared when the last one's title is found.
#[derive(Debug)]
pub(super) struct Sentinel {
    wanted: StdMutex<Option<Wanted>>,
    /// The check armed last, and how many of its titles were found; also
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
    /// Arms `nonces` as the titles to look for, replacing any others. The
    /// new check's generation.
    fn arm(&self, nonces: Vec<Vec<u8>>) -> u64 {
        let mut wanted = self.wanted.lock().unwrap_or_else(PoisonError::into_inner);
        let generation = self.generations.fetch_add(1, Ordering::SeqCst) + 1;
        *wanted = Some(Wanted {
            generation,
            nonces,
            found: 0,
        });
        self.progress.send_replace((generation, 0));
        generation
    }

    /// The nonce to look for next: the check's generation, and the nonce.
    fn next(&self) -> Option<(u64, Vec<u8>)> {
        self.wanted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(|w| Some((w.generation, w.nonces.get(w.found)?.clone())))
    }

    /// Notes that the title of the nonce [`next`](Self::next) gave for
    /// `generation` came. Whether it was the last; a check armed since keeps
    /// its own.
    fn found(&self, generation: u64) -> bool {
        let mut wanted = self.wanted.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(current) = wanted.as_mut().filter(|w| w.generation == generation) else {
            return false;
        };
        current.found += 1;
        let found = current.found;
        let last = found == current.nonces.len();
        if last {
            *wanted = None;
        }
        self.progress.send_replace((generation, found));
        last
    }

    /// Waits until the stream showed `count` titles of check `generation`.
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

/// What the reader passes on for one read.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Piece {
    Output(Vec<u8>),
    /// The second nonce's title was here: what came before is a complete
    /// screen.
    Drawn,
}

/// The titles tmux may write for `nonce`: each start, the nonce, each end.
fn titles(nonce: &[u8]) -> Vec<Vec<u8>> {
    TITLE_STARTS
        .iter()
        .flat_map(|start| {
            TITLE_ENDS
                .iter()
                .map(move |end| [*start, nonce, *end].concat())
        })
        .collect()
}

/// The first of `titles` in `bytes` from `from` on: where, and its length.
/// O(n t) for t bytes of titles.
fn first_title(bytes: &[u8], from: usize, titles: &[Vec<u8>]) -> Option<(usize, usize)> {
    titles
        .iter()
        .filter_map(|title| {
            bytes[from..]
                .windows(title.len())
                .position(|w| w == title.as_slice())
                .map(|at| (from + at, title.len()))
        })
        .min()
}

/// Scans a client's stream for the armed check's next title, byte for
/// byte: tmux writes no raw escape sequence of a pane's, so a title in the
/// stream is tmux's own. While a check is armed, the longest end of a read
/// that could begin the title is held back until the next read, so a title
/// split across reads is found and taken out whole; the caller flushes what
/// is held when no read follows soon. O(n t) per read of n bytes, for the 4
/// forms of a title of at most 38 bytes.
#[derive(Debug, Default)]
pub(super) struct Scan {
    held: Vec<u8>,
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
        let mut pieces = Vec::new();
        let mut from = 0;
        while let Some((generation, nonce)) = sentinel.next() {
            let forms = titles(&nonce);
            if let Some((at, len)) = first_title(&seen, from, &forms) {
                if at > from {
                    pieces.push(Piece::Output(seen[from..at].to_vec()));
                }
                from = at + len;
                if sentinel.found(generation) {
                    pieces.push(Piece::Drawn);
                }
                continue;
            }
            let end = seen.len();
            let longest = forms.iter().map(Vec::len).max().unwrap_or(0);
            let keep = (1..longest.min(end - from + 1))
                .rev()
                .find(|&n| forms.iter().any(|form| form.starts_with(&seen[end - n..])))
                .unwrap_or(0);
            self.held = seen.split_off(end - keep);
            break;
        }
        if from == 0 && !seen.is_empty() {
            pieces.push(Piece::Output(seen));
        } else if seen.len() > from {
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
        Some(std::mem::take(&mut self.held))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const N1: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f0";
    const N2: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f90";

    fn armed() -> Sentinel {
        let sentinel = Sentinel::default();
        sentinel.arm(vec![N1.as_bytes().to_vec(), N2.as_bytes().to_vec()]);
        sentinel
    }

    fn out(bytes: &[u8]) -> Piece {
        Piece::Output(bytes.to_vec())
    }

    fn title(nonce: &str) -> Vec<u8> {
        format!("\x1b]0;{nonce}\x07").into_bytes()
    }

    fn check(sentinel: std::sync::Arc<Sentinel>) -> ScreenCheck {
        let identity = TmuxSessionIdentity {
            key: tauminus_domain::SessionKey::new(
                tauminus_domain::HostRef::Saved(tauminus_domain::HostId::parse("host-a").unwrap()),
                tauminus_domain::RuntimeInstance::parse("tmux:42:1700000000").unwrap(),
                tauminus_domain::RuntimeId::parse("$1").unwrap(),
            ),
            created_seconds: 1,
        };
        ScreenCheck::new(identity, "/dev/pts/3".into(), sentinel)
    }

    #[test]
    fn a_check_arms_two_fresh_128_bit_nonces() {
        let sentinel = std::sync::Arc::new(Sentinel::default());
        let check = check(std::sync::Arc::clone(&sentinel));
        let mut seen = std::collections::HashSet::new();
        for _ in 0..500 {
            let armed = check.arm();
            for nonce in &armed.nonces {
                assert_eq!(nonce.len(), 32);
                assert!(nonce.bytes().all(|b| b.is_ascii_hexdigit()), "{nonce}");
                assert!(seen.insert(nonce.clone()), "{nonce} again");
            }
            assert_eq!(
                sentinel.next(),
                Some((armed.generation, armed.nonces[0].clone().into_bytes()))
            );
        }
    }

    #[test]
    fn nothing_is_looked_for_while_no_check_is_armed() {
        let sentinel = Sentinel::default();
        let mut scan = Scan::default();
        let stream = [&b"0a1b2c3d"[..], &title(N1)].concat();
        assert_eq!(scan.feed(&sentinel, stream.clone()), vec![out(&stream)]);
        assert!(!scan.holding());
    }

    #[test]
    fn printed_nonces_and_the_alphabet_over_and_over_mark_nothing() {
        // What a pane can make tmux draw: any text, the nonces' characters
        // in order, alone, one per row, one per status message, and the
        // nonces inside sequences that are no title.
        let sentinel = armed();
        let mut scan = Scan::default();
        let mut pending = Vec::new();
        for _ in 0..64 {
            pending.extend_from_slice(b"0123456789abcdefghijklmnopqrstuvwxyz\r\n");
        }
        for nonce in [N1, N2] {
            pending.extend_from_slice(nonce.as_bytes());
            for c in nonce.bytes() {
                pending.extend_from_slice(b"\x1b[24;1H\x1b[30m\x1b[43m");
                pending.push(c);
                pending.extend_from_slice(b"\x1b[m\r\n");
            }
            for wrong in ["\x1b]1;", "\x1b]7;", "\x1b]52;c;", "\x1b]0; ", "]0;"] {
                pending.extend_from_slice(wrong.as_bytes());
                pending.extend_from_slice(nonce.as_bytes());
                pending.push(0x07);
            }
        }
        let pieces = scan.feed(&sentinel, pending.clone());
        assert_eq!(pieces, vec![out(&pending)]);
        assert_eq!(sentinel.next().map(|n| n.1), Some(N1.as_bytes().to_vec()));
    }

    #[test]
    fn the_first_title_alone_marks_nothing_and_the_second_marks_the_screen_drawn() {
        let sentinel = armed();
        let mut scan = Scan::default();
        let first = [&b"old"[..], &title(N1), b"\x1b[?25l\x1b[Hredraw"].concat();
        assert_eq!(
            scan.feed(&sentinel, first),
            vec![out(b"old"), out(b"\x1b[?25l\x1b[Hredraw")]
        );
        assert_eq!(sentinel.next().map(|n| n.1), Some(N2.as_bytes().to_vec()));
        let second = [&b" end\x1b[?25h"[..], &title(N2), b"\x1b[?25l\x1b[Hagain"].concat();
        assert_eq!(
            scan.feed(&sentinel, second),
            vec![
                out(b" end\x1b[?25h"),
                Piece::Drawn,
                out(b"\x1b[?25l\x1b[Hagain")
            ]
        );
        assert_eq!(sentinel.next(), None);
        // Found once: the same title again is output.
        assert_eq!(scan.feed(&sentinel, title(N2)), vec![out(&title(N2))]);
    }

    #[test]
    fn the_second_title_before_the_first_counts_for_nothing() {
        let sentinel = armed();
        let mut scan = Scan::default();
        assert_eq!(scan.feed(&sentinel, title(N2)), vec![out(&title(N2))]);
        assert_eq!(scan.feed(&sentinel, title(N1)), Vec::<Piece>::new());
        assert_eq!(scan.feed(&sentinel, title(N2)), vec![Piece::Drawn]);
    }

    #[test]
    fn every_form_of_a_title_tmux_writes_is_found() {
        for (start, end) in [
            ("\x1b]0;", "\x07"),
            ("\x1b]2;", "\x07"),
            ("\x1b]0;", "\x1b\\"),
            ("\x1b]2;", "\x1b\\"),
        ] {
            let sentinel = armed();
            let mut scan = Scan::default();
            let stream = format!("a{start}{N1}{end}b{start}{N2}{end}c").into_bytes();
            assert_eq!(
                scan.feed(&sentinel, stream),
                vec![out(b"a"), out(b"b"), Piece::Drawn, out(b"c")],
                "{start:?} {end:?}"
            );
        }
    }

    #[test]
    fn a_title_split_across_reads_is_found_and_taken_out_whole() {
        let sentinel = armed();
        let mut scan = Scan::default();
        let whole = [&b"screen"[..], &title(N1), b"x", &title(N2), b"rest"].concat();
        // Every byte a read of its own.
        let mut pieces = Vec::new();
        for byte in whole {
            pieces.extend(scan.feed(&sentinel, vec![byte]));
        }
        let mut shown = Vec::new();
        let mut drawn_at = None;
        for piece in pieces {
            match piece {
                Piece::Output(bytes) => shown.extend(bytes),
                Piece::Drawn => drawn_at = Some(shown.len()),
            }
        }
        assert_eq!(shown, b"screenxrest");
        assert_eq!(drawn_at, Some(b"screenx".len()));
    }

    #[test]
    fn output_held_back_as_a_possible_start_goes_on_when_flushed_or_unmatched() {
        let sentinel = armed();
        let mut scan = Scan::default();
        assert_eq!(
            scan.feed(&sentinel, b"$ \x1b]0;0f".to_vec()),
            vec![out(b"$ ")]
        );
        assert!(scan.holding());
        assert_eq!(scan.flush(), Some(b"\x1b]0;0f".to_vec()));
        assert_eq!(scan.feed(&sentinel, b"\x1b]".to_vec()), Vec::<Piece>::new());
        assert_eq!(
            scan.feed(&sentinel, b"1;x\x07".to_vec()),
            vec![out(b"\x1b]1;x\x07")]
        );
        assert!(!scan.holding());
    }

    #[test]
    fn only_the_latest_check_s_nonces_count() {
        let sentinel = armed();
        // A second check replaced the first before its titles came.
        sentinel.arm(vec![b"ff".repeat(16), b"ee".repeat(16)]);
        let mut scan = Scan::default();
        let late = [title(N1), title(N2)].concat();
        assert_eq!(scan.feed(&sentinel, late.clone()), vec![out(&late)]);
        let pieces = scan.feed(
            &sentinel,
            [title(&"ff".repeat(16)), title(&"ee".repeat(16))].concat(),
        );
        assert_eq!(pieces, vec![Piece::Drawn]);
        assert_eq!(sentinel.next(), None);
    }

    #[tokio::test]
    async fn a_check_waits_for_each_title_and_stops_for_a_newer_check_or_an_ended_stream() {
        let sentinel = std::sync::Arc::new(Sentinel::default());
        let first = sentinel.arm(vec![N1.as_bytes().to_vec(), N2.as_bytes().to_vec()]);
        let short = Duration::from_millis(20);
        assert!(!sentinel.wait_found(first, 1, short).await, "nothing came");
        let waiting = tokio::spawn({
            let sentinel = std::sync::Arc::clone(&sentinel);
            async move { sentinel.wait_found(first, 1, SIGNAL_WAIT).await }
        });
        tokio::task::yield_now().await;
        let mut scan = Scan::default();
        scan.feed(&sentinel, title(N1));
        assert!(waiting.await.unwrap(), "the first title came");

        let waiting = tokio::spawn({
            let sentinel = std::sync::Arc::clone(&sentinel);
            async move { sentinel.wait_found(first, 2, SIGNAL_WAIT).await }
        });
        tokio::task::yield_now().await;
        let second = sentinel.arm(vec![b"ff".repeat(16), b"ee".repeat(16)]);
        assert!(!waiting.await.unwrap(), "a newer check replaced it");

        let waiting = tokio::spawn({
            let sentinel = std::sync::Arc::clone(&sentinel);
            async move { sentinel.wait_found(second, 1, SIGNAL_WAIT).await }
        });
        tokio::task::yield_now().await;
        sentinel.end();
        assert!(!waiting.await.unwrap(), "the stream ended");
    }
}
