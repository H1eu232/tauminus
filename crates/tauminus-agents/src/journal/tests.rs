// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::VecDeque;
use std::sync::atomic::AtomicUsize;

use tauminus_app::ports::{BoxFuture, JournalStream};
use tauminus_domain::HostId;
use tauminus_domain::agent_journal::ReadFrom;

use super::*;

/// The identity of the `n`th restart of the first reader of a host.
fn id(n: u64) -> u64 {
    (1 << 32) | n
}

const AGENT: &str = "0123456789abcdef0123456789abcdef";
const OTHER: &str = "fedcba9876543210fedcba9876543210";

fn token(text: &str) -> LaunchToken {
    LaunchToken::parse(text).unwrap()
}

fn watched(agents: &[&str]) -> Watched {
    let watched = Watched::default();
    for agent in agents {
        watched.watch(token(agent));
    }
    watched
}

fn header(generation: u64) -> String {
    format!("{{\"generation\":{generation},\"created_ms\":1}}\n")
}

fn event(agent: &str, seq: u64, name: &str) -> String {
    format!(
        "{{\"agent\":\"{agent}\",\"seq\":{seq},\"ms\":{},\"event\":\"{name}\"}}\n",
        100_u64.saturating_add(seq)
    )
}

fn hook(seq: u64, report: HookReport) -> Evidence {
    Evidence::Hook(
        Stamp {
            seq,
            at: HostTime(100 + seq),
        },
        report,
    )
}

fn feed(decoder: &mut Decoder, text: &str) -> Vec<JournalItem> {
    let mut out = Vec::new();
    decoder.feed(text.as_bytes(), &mut out);
    out
}

fn at(generation: u64, offset: usize) -> Position {
    Position {
        generation,
        offset: offset as u64,
    }
}

#[test]
fn hook_events_map_to_the_evidence_of_adr_0037() {
    let cases = [
        ("SessionStart", None, Some(HookReport::Idle)),
        ("UserPromptSubmit", None, Some(HookReport::Working)),
        ("PreToolUse", None, Some(HookReport::Working)),
        ("PostToolUse", None, Some(HookReport::Working)),
        (
            "PermissionRequest",
            Some("permission"),
            Some(HookReport::NeedsInput(Some(InputKind::Permission))),
        ),
        (
            "Notification",
            Some("permission"),
            Some(HookReport::NeedsInput(Some(InputKind::Permission))),
        ),
        ("Notification", None, None),
        (
            "Stop",
            None,
            Some(HookReport::TurnEnded(Outcome::Completed)),
        ),
        ("Interrupt", None, Some(HookReport::Cancelled)),
        ("SessionEnd", None, Some(HookReport::SessionEnded)),
        ("SubagentStop", None, None),
    ];
    for (name, kind, expected) in cases {
        assert_eq!(hook_report(name, kind), expected, "{name} {kind:?}");
    }
}

#[test]
fn a_stream_becomes_evidence_with_the_position_after_each_line() {
    let mut decoder = Decoder::new(HostRef::Local, watched(&[AGENT]), None);
    let first = event(AGENT, 1, "SessionStart");
    let second = event(AGENT, 2, "UserPromptSubmit");
    let text = format!(
        "{{\"start\":\"restart\"}}\n{}{first}{second}{{\"caught_up\":true}}\n",
        header(1)
    );
    let end = header(1).len() + first.len() + second.len();
    assert_eq!(
        feed(&mut decoder, &text),
        [
            JournalItem::Restarted { restart: id(1) },
            JournalItem::Evidence {
                agent: token(AGENT),
                evidence: hook(1, HookReport::Idle),
                position: at(1, header(1).len() + first.len()),
                restart: id(1),
            },
            JournalItem::Evidence {
                agent: token(AGENT),
                evidence: hook(2, HookReport::Working),
                position: at(1, end),
                restart: id(1),
            },
            JournalItem::CaughtUp {
                position: at(1, end)
            },
        ]
    );
    assert_eq!(decoder.position(), Some(at(1, end)));
}

#[test]
fn a_truncated_last_line_is_skipped_and_read_again_when_complete() {
    let start = header(1).len();
    let mut decoder = Decoder::new(HostRef::Local, watched(&[AGENT]), Some(at(1, start)));
    let line = event(AGENT, 1, "Stop");
    let (head, tail) = line.split_at(20);
    // Within one stream the rest completes it.
    let mut items = feed(&mut decoder, &format!("{{\"start\":\"continue\"}}\n{head}"));
    assert_eq!(items, []);
    assert_eq!(decoder.position(), Some(at(1, start)));
    items = feed(&mut decoder, tail);
    assert_eq!(items.len(), 1);

    // A stream that ends inside a line: the next one starts at the stored
    // offset, and the whole line is read once.
    let mut decoder = Decoder::new(HostRef::Local, watched(&[AGENT]), Some(at(1, start)));
    let cut = feed(&mut decoder, &format!("{{\"start\":\"continue\"}}\n{head}"));
    assert_eq!(cut, []);
    decoder.begin();
    let items = feed(&mut decoder, &format!("{{\"start\":\"continue\"}}\n{line}"));
    assert_eq!(
        items,
        [JournalItem::Evidence {
            agent: token(AGENT),
            evidence: hook(1, HookReport::TurnEnded(Outcome::Completed)),
            position: at(1, start + line.len()),
            restart: id(0),
        }]
    );
}

#[test]
fn a_long_line_or_an_unknown_key_is_dropped_and_counted() {
    let start = header(1).len();
    let mut decoder = Decoder::new(HostRef::Local, watched(&[AGENT]), Some(at(1, start)));
    let long = format!("{}\n", "x".repeat(MAX_LINE));
    let stranger = event(OTHER, 1, "SessionStart");
    let malformed = "{\"agent\":1}\n";
    let good = event(AGENT, 1, "SessionStart");
    let mut items = feed(&mut decoder, "{\"start\":\"continue\"}\n");
    // The long line arrives in pieces, so it is never held whole.
    for piece in long.as_bytes().chunks(1000) {
        decoder.feed(piece, &mut items);
    }
    items.extend(feed(&mut decoder, &format!("{stranger}{malformed}{good}")));
    let dropped = decoder.dropped();
    assert_eq!(dropped.too_long.load(Ordering::Relaxed), 1);
    assert_eq!(dropped.unknown_agent.load(Ordering::Relaxed), 1);
    assert_eq!(dropped.malformed.load(Ordering::Relaxed), 1);
    // The offset still moves past every dropped line.
    let end = start + long.len() + stranger.len() + malformed.len() + good.len();
    assert_eq!(
        items,
        [JournalItem::Evidence {
            agent: token(AGENT),
            evidence: hook(1, HookReport::Idle),
            position: at(1, end),
            restart: id(0),
        }]
    );
    // A line of exactly the limit is read.
    let mut decoder = Decoder::new(HostRef::Local, watched(&[AGENT]), Some(at(1, start)));
    let padded = format!(
        "{{\"agent\":\"{AGENT}\",\"seq\":1,\"ms\":0,\"event\":\"Stop\",\"tool\":\"{}\"}}\n",
        "t".repeat(MAX_LINE - 85)
    );
    assert_eq!(padded.len(), MAX_LINE);
    let items = feed(
        &mut decoder,
        &format!("{{\"start\":\"continue\"}}\n{padded}"),
    );
    assert_eq!(items.len(), 1);
}

#[test]
fn a_repeated_number_is_dropped_and_a_skipped_one_is_a_gap() {
    let start = header(1).len();
    let mut decoder = Decoder::new(HostRef::Local, watched(&[AGENT]), Some(at(1, start)));
    let text = format!(
        "{{\"start\":\"continue\"}}\n{}{}{}",
        event(AGENT, 1, "SessionStart"),
        event(AGENT, 1, "SessionStart"),
        event(AGENT, 4, "Stop"),
    );
    let items = feed(&mut decoder, &text);
    assert_eq!(decoder.dropped().repeated.load(Ordering::Relaxed), 1);
    assert!(matches!(items[0], JournalItem::Evidence { .. }));
    assert_eq!(
        items[1],
        JournalItem::Gap {
            agent: token(AGENT),
            last: 1,
            next: 4
        }
    );
    assert!(matches!(items[2], JournalItem::Evidence { .. }));
}

/// Any program that holds the launch key can append a line with a number near
/// `u64::MAX`. It must not make every real line after it a repeat: a number the
/// helper could not have written is dropped, counted and never stored.
#[test]
fn a_forged_number_is_dropped_and_never_freezes_the_launch() {
    use tauminus_domain::agent_status::{MAX_FIRST_SEQ, MAX_SEQ_JUMP};
    let mut decoder = Decoder::new(HostRef::Local, watched(&[AGENT]), None);
    let text = format!(
        "{{\"start\":\"continue\"}}\n{}{}{}{}",
        header(1),
        event(AGENT, 1, "UserPromptSubmit"),
        event(AGENT, u64::MAX, "Stop"),
        event(AGENT, 2, "PermissionRequest"),
    );
    let items = feed(&mut decoder, &text);
    let seqs: Vec<u64> = items
        .iter()
        .filter_map(|item| match item {
            JournalItem::Evidence {
                evidence: Evidence::Hook(stamp, _),
                ..
            } => Some(stamp.seq),
            _ => None,
        })
        .collect();
    assert_eq!(seqs, [1, 2], "the real permission request still lands");
    assert_eq!(decoder.dropped().bad_seq.load(Ordering::Relaxed), 1);
    assert_eq!(decoder.dropped().repeated.load(Ordering::Relaxed), 0);
    assert!(
        !items
            .iter()
            .any(|item| matches!(item, JournalItem::Gap { .. }))
    );

    // The jump is bounded: the last number and 1024 more is the helper's own
    // doing (events lost to a lock timeout or a rotation), one more is not.
    let last = 2;
    let ok = feed(&mut decoder, &event(AGENT, last + MAX_SEQ_JUMP, "Stop"));
    assert!(matches!(ok[0], JournalItem::Gap { .. }), "{ok:?}");
    assert_eq!(decoder.dropped().bad_seq.load(Ordering::Relaxed), 1);
    let last = last + MAX_SEQ_JUMP;
    let bad = feed(&mut decoder, &event(AGENT, last + MAX_SEQ_JUMP + 1, "Stop"));
    assert!(bad.is_empty(), "{bad:?}");
    assert_eq!(decoder.dropped().bad_seq.load(Ordering::Relaxed), 2);
    // A malformed jump moved nothing: the next real line is the next number.
    let next = feed(&mut decoder, &event(AGENT, last + 1, "UserPromptSubmit"));
    assert!(matches!(next[0], JournalItem::Evidence { .. }), "{next:?}");
    assert_eq!(decoder.dropped().repeated.load(Ordering::Relaxed), 0);

    // A launch's first line is bounded too, and the bound is the same on both
    // sides of a journal restart, which forgets the numbers.
    let mut fresh = Decoder::new(HostRef::Local, watched(&[OTHER]), None);
    let first = feed(
        &mut fresh,
        &format!(
            "{{\"start\":\"continue\"}}\n{}{}",
            header(1),
            event(OTHER, MAX_FIRST_SEQ + 1, "Stop"),
        ),
    );
    assert!(first.is_empty(), "{first:?}");
    assert_eq!(fresh.dropped().bad_seq.load(Ordering::Relaxed), 1);
    let kept = feed(&mut fresh, &event(OTHER, MAX_FIRST_SEQ, "Stop"));
    assert!(matches!(kept[0], JournalItem::Evidence { .. }), "{kept:?}");
    fresh.begin();
    let restart = feed(
        &mut fresh,
        &format!(
            "{{\"start\":\"restart\"}}\n{}{}{}",
            header(1),
            event(OTHER, u64::MAX, "Stop"),
            event(OTHER, 1, "PermissionRequest"),
        ),
    );
    assert_eq!(restart[0], JournalItem::Restarted { restart: id(1) });
    let landed = restart
        .iter()
        .filter(|item| matches!(item, JournalItem::Evidence { .. }))
        .count();
    assert_eq!(
        landed, 1,
        "the real line after the restart lands: {restart:?}"
    );
}

/// A reader that was disconnected misses more than 1024 events and a rotation
/// removes the earlier lines: it reconnects with a restart of the journal, a
/// verified break, and the first retained line of a launch carries a number far
/// above anything the bound allows. That line is the launch's new baseline, once,
/// and the bound applies from it; without a break the same jump is refused.
#[test]
fn after_a_restart_the_first_line_of_a_launch_is_its_baseline_at_any_number() {
    use tauminus_domain::agent_status::MAX_SEQ_JUMP;
    let mut decoder = Decoder::new(HostRef::Local, watched(&[AGENT]), None);
    feed(
        &mut decoder,
        &format!(
            "{{\"start\":\"continue\"}}\n{}{}{}",
            header(1),
            event(AGENT, 1, "SessionStart"),
            event(AGENT, 2, "UserPromptSubmit"),
        ),
    );
    // Without a break, a jump of 5000 is refused (the freeze defence).
    let refused = feed(&mut decoder, &event(AGENT, 5002, "PermissionRequest"));
    assert!(refused.is_empty(), "{refused:?}");
    assert_eq!(decoder.dropped().bad_seq.load(Ordering::Relaxed), 1);

    // The reader reconnects: the journal restarts, and the retained lines of the
    // launch begin at 5001. A line that is not an event of the helper does not
    // take the baseline; the permission request does, and the line after it
    // follows from it.
    decoder.begin();
    let items = feed(
        &mut decoder,
        &format!(
            "{{\"start\":\"restart\"}}\n{}{}{}{}",
            header(5),
            event(AGENT, 5000, "SubagentStop"),
            event(AGENT, 5001, "PermissionRequest"),
            event(AGENT, 5002, "PostToolUse"),
        ),
    );
    assert_eq!(items[0], JournalItem::Restarted { restart: id(1) });
    let seqs: Vec<u64> = items
        .iter()
        .filter_map(|item| match item {
            JournalItem::Evidence {
                evidence: Evidence::Hook(stamp, _),
                ..
            } => Some(stamp.seq),
            _ => None,
        })
        .collect();
    assert_eq!(seqs, [5001, 5002], "{items:?}");
    assert_eq!(decoder.dropped().bad_seq.load(Ordering::Relaxed), 2);

    // Once: a forged line right after the baseline cannot move the barrier more
    // than the bound, and a second jump needs a new break.
    let forged = feed(&mut decoder, &event(AGENT, u64::MAX, "Stop"));
    assert!(forged.is_empty(), "{forged:?}");
    let jump = feed(&mut decoder, &event(AGENT, 5002 + MAX_SEQ_JUMP + 1, "Stop"));
    assert!(jump.is_empty(), "{jump:?}");
    let real = feed(&mut decoder, &event(AGENT, 5003, "Stop"));
    assert!(matches!(real[0], JournalItem::Evidence { .. }), "{real:?}");

    // A launch's baseline is its own: another launch takes one too.
    let mut two = Decoder::new(HostRef::Local, watched(&[AGENT, OTHER]), None);
    two.begin();
    let items = feed(
        &mut two,
        &format!(
            "{{\"start\":\"restart\"}}\n{}{}{}{}",
            header(2),
            event(AGENT, 9000, "PermissionRequest"),
            event(OTHER, 7000, "PermissionRequest"),
            event(OTHER, 7000 + MAX_SEQ_JUMP + 1, "Stop"),
        ),
    );
    let landed = items
        .iter()
        .filter(|item| matches!(item, JournalItem::Evidence { .. }))
        .count();
    assert_eq!(landed, 2, "{items:?}");

    // What a forger gains by timing a line right after a real break: it can be the
    // baseline, and the real lines after it are then repeats. This is the known
    // limit: the same user can write the journal, and the status is advisory.
    let mut timed = Decoder::new(HostRef::Local, watched(&[AGENT]), None);
    timed.begin();
    let items = feed(
        &mut timed,
        &format!(
            "{{\"start\":\"restart\"}}\n{}{}{}",
            header(2),
            event(AGENT, u64::MAX, "Stop"),
            event(AGENT, 5001, "PermissionRequest"),
        ),
    );
    assert_eq!(
        items
            .iter()
            .filter(|item| matches!(item, JournalItem::Evidence { .. }))
            .count(),
        1,
        "the forged baseline lands and the real line is a repeat"
    );
    // A new break ends it.
    timed.begin();
    let items = feed(
        &mut timed,
        &format!(
            "{{\"start\":\"restart\"}}\n{}{}",
            header(3),
            event(AGENT, 5001, "PermissionRequest")
        ),
    );
    assert!(
        items
            .iter()
            .any(|item| matches!(item, JournalItem::Evidence { .. }))
    );
}

#[test]
fn a_rotation_resets_the_offset_and_a_restart_forgets_the_numbers() {
    let start = header(1).len();
    let mut decoder = Decoder::new(HostRef::Local, watched(&[AGENT]), Some(at(1, start)));
    let text = format!(
        "{{\"start\":\"continue\"}}\n{}{}{}",
        event(AGENT, 5, "SessionStart"),
        header(2),
        event(AGENT, 6, "Stop"),
    );
    feed(&mut decoder, &text);
    assert_eq!(
        decoder.position(),
        Some(at(2, header(2).len() + event(AGENT, 6, "Stop").len()))
    );
    // The journal was recreated: numbers start again at 1.
    decoder.begin();
    let text = format!(
        "{{\"start\":\"restart\"}}\n{}{}",
        header(1),
        event(AGENT, 1, "SessionStart"),
    );
    let items = feed(&mut decoder, &text);
    assert_eq!(items[0], JournalItem::Restarted { restart: id(1) });
    assert!(matches!(items[1], JournalItem::Evidence { .. }));
    assert_eq!(decoder.dropped().repeated.load(Ordering::Relaxed), 0);
}

#[test]
fn a_restart_while_following_forgets_the_position_and_the_numbers() {
    let mut decoder = Decoder::new(HostRef::Local, watched(&[AGENT]), None);
    let text = format!(
        "{{\"start\":\"restart\"}}\n{}{}{{\"caught_up\":true}}\n",
        header(1),
        event(AGENT, 1, "SessionStart"),
    );
    feed(&mut decoder, &text);
    // Generation 2 was rotated away before the stream reached it.
    let text = format!(
        "{{\"start\":\"restart\"}}\n{}{}{}{}{{\"caught_up\":true}}\n",
        header(3),
        event(AGENT, 7, "UserPromptSubmit"),
        header(4),
        event(AGENT, 8, "Stop"),
    );
    let items = feed(&mut decoder, &text);
    let position = at(4, header(4).len() + event(AGENT, 8, "Stop").len());
    assert_eq!(items[0], JournalItem::Restarted { restart: id(2) });
    // No gap from 1 to 7: the numbers before the restart are forgotten.
    assert!(
        !items
            .iter()
            .any(|item| matches!(item, JournalItem::Gap { .. })),
        "{items:?}"
    );
    assert_eq!(items.last(), Some(&JournalItem::CaughtUp { position }));
    assert_eq!(decoder.position(), Some(position));
    assert_eq!(decoder.dropped().malformed.load(Ordering::Relaxed), 0);
}

/// A host's journal files, streamed the way `tauminus-guard journal` does,
/// in small pieces. Each stream ends after the backlog: the link drops.
#[derive(Default)]
struct FakeHost {
    /// Oldest first: the previous file, then the current one.
    files: Mutex<Vec<(u64, String)>>,
    opened: Mutex<Vec<Option<Position>>>,
    /// Bytes per piece.
    piece: usize,
    /// Every `next` call, across streams.
    reads: Arc<AtomicUsize>,
    /// Keep the stream open after the backlog instead of ending it.
    hold: bool,
}

impl FakeHost {
    fn new(piece: usize) -> Self {
        Self {
            files: Mutex::new(vec![(1, header(1))]),
            piece,
            ..Self::default()
        }
    }

    fn append(&self, line: &str) {
        self.files
            .lock()
            .unwrap()
            .last_mut()
            .unwrap()
            .1
            .push_str(line);
    }

    fn rotate(&self) {
        let mut files = self.files.lock().unwrap();
        let generation = files.last().unwrap().0 + 1;
        files.push((generation, header(generation)));
        if files.len() > 2 {
            files.remove(0);
        }
    }

    fn stream_bytes(&self, from: Option<Position>) -> String {
        let files = self.files.lock().unwrap();
        let (generation, current) = files.last().unwrap();
        let previous = files.len().checked_sub(2).map(|i| &files[i].1);
        let mut out = String::new();
        match ReadFrom::plan(from, *generation) {
            ReadFrom::Current { offset } => {
                out.push_str("{\"start\":\"continue\"}\n");
                out.push_str(&current[usize::try_from(offset).unwrap()..]);
            }
            ReadFrom::Previous { offset } => {
                out.push_str("{\"start\":\"continue\"}\n");
                out.push_str(&previous.unwrap()[usize::try_from(offset).unwrap()..]);
                out.push_str(current);
            }
            ReadFrom::Restart => {
                out.push_str("{\"start\":\"restart\"}\n");
                out.push_str(previous.map_or("", String::as_str));
                out.push_str(current);
            }
        }
        out.push_str("{\"caught_up\":true}\n");
        out
    }
}

struct FakeStream {
    pieces: VecDeque<Vec<u8>>,
    reads: Arc<AtomicUsize>,
    hold: bool,
}

impl JournalStream for FakeStream {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, EventSourceError>> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        let piece = self.pieces.pop_front();
        let hold = self.hold;
        Box::pin(async move {
            if piece.is_none() && hold {
                std::future::pending::<()>().await;
            }
            Ok(piece)
        })
    }
}

impl AgentEventSource for FakeHost {
    fn open<'a>(
        &'a self,
        _host: &'a HostRef,
        from: Option<Position>,
    ) -> BoxFuture<'a, Result<Box<dyn JournalStream>, EventSourceError>> {
        self.opened.lock().unwrap().push(from);
        let bytes = self.stream_bytes(from).into_bytes();
        let pieces = bytes.chunks(self.piece).map(<[u8]>::to_vec).collect();
        let stream = FakeStream {
            pieces,
            reads: Arc::clone(&self.reads),
            hold: self.hold,
        };
        Box::pin(async move { Ok(Box::new(stream) as Box<dyn JournalStream>) })
    }
}

fn host() -> HostRef {
    HostRef::Saved(HostId::parse("web-1").unwrap())
}

fn drain(rx: &mut mpsc::Receiver<JournalItem>) -> Vec<JournalItem> {
    let mut items = Vec::new();
    while let Ok(item) = rx.try_recv() {
        items.push(item);
    }
    items
}

fn seqs(items: &[JournalItem]) -> Vec<u64> {
    items
        .iter()
        .filter_map(|item| match item {
            JournalItem::Evidence { evidence, .. } => Some(evidence.stamp().seq),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn events_written_while_the_link_was_down_arrive_in_order_after_reconnect() {
    let host_journal = FakeHost::new(7);
    host_journal.append(&event(AGENT, 1, "SessionStart"));
    let (tx, mut rx) = journal_channel();
    let mut reader = JournalReader::new(host(), watched(&[AGENT]), None);
    assert_eq!(reader.read(&host_journal, &tx).await, ReadEnd::Ended);
    let first = drain(&mut rx);
    assert_eq!(first[0], JournalItem::Restarted { restart: id(1) });
    assert_eq!(seqs(&first), [1]);
    assert!(matches!(first.last(), Some(JournalItem::CaughtUp { .. })));

    // The link is down: the agent goes on, and the journal rotates once.
    host_journal.append(&event(AGENT, 2, "UserPromptSubmit"));
    host_journal.append(&event(AGENT, 3, "PreToolUse"));
    host_journal.rotate();
    host_journal.append(&event(AGENT, 4, "Stop"));

    assert_eq!(reader.read(&host_journal, &tx).await, ReadEnd::Ended);
    let second = drain(&mut rx);
    assert!(
        !second
            .iter()
            .any(|item| matches!(item, JournalItem::Restarted { .. }))
    );
    assert_eq!(seqs(&second), [2, 3, 4]);
    // The second stream asked for the stored position, one generation back.
    let opened = host_journal.opened.lock().unwrap().clone();
    assert_eq!(opened[0], None);
    assert_eq!(opened[1].map(|p| p.generation), Some(1));
    assert_eq!(
        reader.position(),
        Some(at(2, header(2).len() + event(AGENT, 4, "Stop").len()))
    );
}

#[tokio::test]
async fn a_full_channel_holds_the_reader_back_and_never_the_host() {
    let mut host_journal = FakeHost::new(usize::MAX);
    host_journal.hold = true;
    let total = EVIDENCE_CAPACITY * 3;
    for seq in 1..=total as u64 {
        host_journal.append(&event(AGENT, seq, "PreToolUse"));
    }
    // One line per piece.
    host_journal.piece = event(AGENT, 1, "PreToolUse").len();
    let host_journal = Arc::new(host_journal);
    let reads = Arc::clone(&host_journal.reads);
    let (tx, mut rx) = journal_channel();
    let reader_host = Arc::clone(&host_journal);
    let task = tokio::spawn(async move {
        let mut reader = JournalReader::new(host(), watched(&[AGENT]), None);
        reader.read(reader_host.as_ref(), &tx).await
    });
    // Nobody receives: the reader stops at the channel's capacity.
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    let read_while_full = reads.load(Ordering::Relaxed);
    assert!(read_while_full < total / 2, "{read_while_full}");
    assert!(!task.is_finished());
    // The host still appends: a hook never waits on the reader.
    host_journal.append(&event(OTHER, 1, "SessionStart"));
    // Draining lets every line through, in order.
    let mut got = Vec::new();
    while got.len() < total {
        if let Some(JournalItem::Evidence { evidence, .. }) = rx.recv().await {
            got.push(evidence.stamp().seq);
        }
    }
    assert_eq!(got, (1..=total as u64).collect::<Vec<_>>());
    task.abort();
}

/// Events of a key that is not watched are kept, bounded, and given to the key
/// when it is watched, oldest first; a key that is never watched gets nothing into
/// a row.
#[test]
fn the_events_of_a_key_watched_later_are_kept_in_order_within_the_caps() {
    use crate::journal::KEPT_PER_KEY;
    let watched = Watched::default();
    let mut decoder = Decoder::new(host(), watched.clone(), None);
    let mut items = feed(&mut decoder, "{\"start\":\"continue\"}\n");
    items.extend(feed(&mut decoder, "{\"generation\":1,\"created_ms\":1}\n"));
    // More than a key may keep, then the prompt.
    for seq in 1..=(KEPT_PER_KEY as u64 + 10) {
        items.extend(feed(&mut decoder, &event(OTHER, seq, "UserPromptSubmit")));
    }
    items.extend(feed(&mut decoder, &event(OTHER, 99, "PermissionRequest")));
    assert!(
        items.is_empty(),
        "nothing reaches a row for an unwatched key"
    );
    assert!(watched.kept() <= KEPT_PER_KEY);
    let taken = watched.watch_and_take(&host(), &token(OTHER));
    // The cap dropped the oldest, and the row is told.
    assert_eq!(taken.first(), Some(&Replay::Gap));
    assert_eq!(taken.len(), KEPT_PER_KEY + 1);
    let seqs = seqs_of(&taken);
    assert!(seqs.windows(2).all(|w| w[0] < w[1]));
    assert_eq!(*seqs.last().unwrap(), 99);
    assert_eq!(watched.kept(), 0);
    // Once watched, a line is accepted as before.
    let more = feed(&mut decoder, &event(OTHER, 100, "Stop"));
    assert_eq!(more.len(), 1);
    // A forgotten key keeps nothing.
    decoder.feed(event(AGENT, 1, "Stop").as_bytes(), &mut Vec::new());
    assert_eq!(watched.kept(), 1);
    watched.forget(&token(AGENT));
    assert_eq!(watched.watch_and_take(&host(), &token(AGENT)).len(), 0);
}

fn seqs_of(taken: &[Replay]) -> Vec<u64> {
    taken
        .iter()
        .filter_map(|item| match item {
            Replay::Evidence(Evidence::Hook(stamp, _), _) => Some(stamp.seq),
            _ => None,
        })
        .collect()
}

/// Nothing ages out: the blocked agent's prompt is still there when the agent is
/// restored long after, and the cap that bounds a host does not push it out for
/// agents that write more: the key with the most events gives up its oldest first.
#[test]
fn a_blocked_agents_prompt_survives_other_agents_chatter() {
    use crate::journal::{KEPT_PER_HOST, KEPT_PER_KEY};
    let watched = Watched::default();
    let mut decoder = Decoder::new(host(), watched.clone(), None);
    feed(&mut decoder, "{\"start\":\"continue\"}\n");
    feed(&mut decoder, &header(1));
    feed(&mut decoder, &event(OTHER, 1, "PermissionRequest"));
    // Far more than a host keeps, from 40 other agents that are never restored.
    let keys: Vec<LaunchToken> = (0..40_u8)
        .map(|n| LaunchToken::from_bytes([n; 16]))
        .collect();
    for round in 0..(KEPT_PER_KEY as u64) {
        for key in &keys {
            let line = format!(
                "{{\"agent\":\"{key}\",\"seq\":{},\"ms\":1,\"event\":\"Stop\"}}\n",
                round + 1
            );
            decoder.feed(line.as_bytes(), &mut Vec::new());
        }
    }
    assert!(watched.kept_on(&host()) <= KEPT_PER_HOST);
    assert!(watched.kept() <= KEPT_PER_HOST);
    let taken = watched.watch_and_take(&host(), &token(OTHER));
    assert_eq!(taken.len(), 1, "the blocked agent lost nothing: {taken:?}");
    assert_eq!(seqs_of(&taken), [1]);
    // Every chatty key still has events, none was emptied by the cap.
    for key in &keys {
        assert_ne!(watched.watch_and_take(&host(), key).len(), 0);
    }
}

/// What one host's journal wrote for a key is not given to the key on another
/// host, and each host has its own cap.
#[test]
fn kept_events_belong_to_the_host_whose_journal_wrote_them() {
    use crate::journal::KEPT_PER_HOST;
    let watched = Watched::default();
    let other_host = HostRef::Saved(HostId::parse("db").unwrap());
    let mut on_web = Decoder::new(host(), watched.clone(), None);
    let mut on_db = Decoder::new(other_host.clone(), watched.clone(), None);
    for decoder in [&mut on_web, &mut on_db] {
        feed(decoder, "{\"start\":\"continue\"}\n");
        feed(decoder, &header(1));
    }
    feed(&mut on_web, &event(OTHER, 1, "PermissionRequest"));
    assert_eq!(watched.kept_on(&other_host), 0);
    assert!(
        watched
            .watch_and_take(&other_host, &token(OTHER))
            .is_empty(),
        "web's line is not db's"
    );
    // The key was watched by that call: db's later lines are accepted, web's kept
    // line was not taken.
    assert_eq!(watched.kept_on(&host()), 1);
    // A host that fills its cap does not push out another host's events.
    let watched = Watched::default();
    let mut on_web = Decoder::new(host(), watched.clone(), None);
    let mut on_db = Decoder::new(other_host.clone(), watched.clone(), None);
    for decoder in [&mut on_web, &mut on_db] {
        feed(decoder, "{\"start\":\"continue\"}\n");
        feed(decoder, &header(1));
    }
    feed(&mut on_db, &event(OTHER, 1, "PermissionRequest"));
    for n in 0..=255_u8 {
        for round in 1..=3_u64 {
            let key = LaunchToken::from_bytes([n, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            let line =
                format!("{{\"agent\":\"{key}\",\"seq\":{round},\"ms\":1,\"event\":\"Stop\"}}\n");
            on_web.feed(line.as_bytes(), &mut Vec::new());
        }
    }
    assert!(watched.kept_on(&host()) <= KEPT_PER_HOST);
    assert_eq!(watched.kept_on(&other_host), 1);
}

/// Events that straddle a verified restart of the journal come back with the
/// restart between them, so the events after it get a baseline of their own.
#[test]
fn a_restart_of_the_journal_is_marked_between_the_kept_events() {
    let watched = Watched::default();
    let mut decoder = Decoder::new(host(), watched.clone(), None);
    feed(&mut decoder, "{\"start\":\"continue\"}\n");
    feed(&mut decoder, &header(1));
    feed(&mut decoder, &event(OTHER, 3000, "UserPromptSubmit"));
    // A key with nothing kept gets no marker, and two restarts in a row make one.
    let items = feed(&mut decoder, "{\"start\":\"restart\"}\n");
    assert_eq!(items, [JournalItem::Restarted { restart: id(1) }]);
    feed(&mut decoder, "{\"start\":\"restart\"}\n");
    feed(&mut decoder, &header(2));
    feed(&mut decoder, &event(OTHER, 9000, "PermissionRequest"));
    let taken = watched.watch_and_take(&host(), &token(OTHER));
    assert_eq!(taken.len(), 3, "{taken:?}");
    assert!(matches!(taken[0], Replay::Evidence(..)));
    assert_eq!(taken[1], Replay::Restarted(id(1)));
    assert!(matches!(taken[2], Replay::Evidence(..)));
    assert_eq!(seqs_of(&taken), [3000, 9000]);
}

/// Each reader of a host has an epoch of its own, so the restarts of a reader that
/// replaced another (a host deleted and saved again) are after every restart of
/// the one before, whatever the old one counted.
#[test]
fn the_restarts_of_a_later_reader_of_a_host_are_after_those_of_an_earlier_one() {
    let watched = Watched::default();
    let mut first = Decoder::new(host(), watched.clone(), None);
    let mut second = Decoder::new(host(), watched.clone(), None);
    let restart = "{\"start\":\"restart\"}\n";
    let mut last = 0;
    for _ in 0..3 {
        let items = feed(&mut first, restart);
        let [JournalItem::Restarted { restart }] = items[..] else {
            panic!("{items:?}");
        };
        last = restart;
    }
    let items = feed(&mut second, restart);
    let [JournalItem::Restarted { restart }] = items[..] else {
        panic!("{items:?}");
    };
    assert!(restart > last, "{restart} after {last}");
    // Another host counts its own epochs.
    let other = HostRef::Saved(HostId::parse("db").unwrap());
    let items = feed(&mut Decoder::new(other, watched, None), restart_line());
    assert_eq!(items, [JournalItem::Restarted { restart: id(1) }]);
}

fn restart_line() -> &'static str {
    "{\"start\":\"restart\"}\n"
}

/// A reader that opens with no cursor and is told to continue has missed what came
/// before its first line: its open is a break. One that opens at its cursor, and a
/// decoder that is not a reader's, have none.
#[test]
fn the_open_of_a_reader_with_no_cursor_is_a_break_and_the_open_at_a_cursor_is_not() {
    let continue_line = "{\"start\":\"continue\"}\n";
    let mut cursorless = Decoder::new(HostRef::Local, watched(&[AGENT]), None).open_is_a_break();
    assert_eq!(
        feed(&mut cursorless, continue_line),
        [JournalItem::Restarted { restart: id(1) }]
    );
    let mut resumed =
        Decoder::new(HostRef::Local, watched(&[AGENT]), Some(at(1, 10))).open_is_a_break();
    assert_eq!(feed(&mut resumed, continue_line), []);
    let mut plain = Decoder::new(HostRef::Local, watched(&[AGENT]), None);
    assert_eq!(feed(&mut plain, continue_line), []);
    // Only the first start line of a reader is its open.
    cursorless.begin();
    assert_eq!(feed(&mut cursorless, continue_line), []);
}
