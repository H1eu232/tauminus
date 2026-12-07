// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Herdr's generation-one input-capable viewer over the pinned raw PTY.

use super::{
    Duration, FOCUS_ON, HerdrChange, HerdrError, HerdrReply, HerdrStatus, Instant, MAX_HELD,
    TerminalEvent, TerminalInput, TerminalSize, TryRecvError, client_error, ended_after_attach,
    hold, judge_status, lost, mpsc, step2,
};
use crate::host_access::herdr_cli::screen::{frame, validate_hello, viewer_reply, viewer_request};
use crate::ports::{InputDelivery, TerminalCodec};
use tauminus_domain::RuntimeId;

const HEADER: usize = 9;
const MAX_FRAME: usize = 16 << 20;
const CREDIT: u8 = 1;
const CLOSE: u8 = 2;
const RESIZE: u8 = 3;
const FOCUS: u8 = 4;
const FACTS: u8 = 5;
const ASK_DISPLAY: &[u8] = b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b]12;?\x1b\\\x1b[16t\x1b[c";
const MODE: &[u8] = b"\x1b[?9001";
const FOCUS_OFF: &[u8] = b"\x1b[?1004l";

#[derive(serde::Deserialize)]
struct End {
    reason: String,
    exit_code: Option<u32>,
}

struct Reader {
    events: mpsc::Receiver<TerminalEvent>,
    pending: Vec<u8>,
    pos: usize,
}

impl Reader {
    async fn more(&mut self) -> Result<(), TerminalEvent> {
        match self.events.recv().await {
            Some(TerminalEvent::Output(chunk)) => {
                self.pending.drain(..self.pos);
                self.pos = 0;
                self.pending.extend(chunk);
                Ok(())
            }
            Some(end) => Err(end),
            None => Err(TerminalEvent::Closed),
        }
    }

    async fn hello(&mut self) -> Result<Vec<u8>, HerdrError> {
        loop {
            if let Some(n) = self.pending.iter().position(|&b| b == b'\n') {
                self.pos = n + 1;
                return Ok(self.pending[..n].to_vec());
            }
            if self.pending.len() > MAX_HELD {
                return Err(step2("The Herdr hello exceeded its limit."));
            }
            self.more().await.map_err(|e| match e {
                TerminalEvent::Lost => lost(),
                _ => step2(&client_error(&self.pending)),
            })?;
        }
    }

    fn ready(&mut self) -> Result<Option<(u32, u8, Vec<u8>)>, TerminalEvent> {
        let rest = &self.pending[self.pos..];
        if rest.len() < HEADER {
            return Ok(None);
        }
        let len = u32::from_le_bytes(rest[5..9].try_into().unwrap()) as usize;
        if len > MAX_FRAME {
            return Err(TerminalEvent::Lost);
        }
        let Some(data) = rest.get(HEADER..HEADER + len) else {
            return Ok(None);
        };
        let frame = (
            u32::from_le_bytes(rest[..4].try_into().unwrap()),
            rest[4],
            data.to_vec(),
        );
        self.pos += HEADER + len;
        Ok(Some(frame))
    }

    async fn next(&mut self) -> Result<(u32, u8, Vec<u8>), TerminalEvent> {
        loop {
            if let Some(frame) = self.ready()? {
                return Ok(frame);
            }
            self.more().await?;
        }
    }
}

/// Filter the viewer modes like hc attach. The core writes its private mode
/// immediately after the first full screen. Keep a partial escape across DATA
/// frames and put Drawn between the screen and any following live bytes.
#[derive(Default)]
struct Paint {
    tail: Vec<u8>,
    started: bool,
    drawn: bool,
}

impl Paint {
    fn accept(&mut self, chunk: &[u8]) -> Result<Vec<TerminalEvent>, TerminalEvent> {
        if !self.started && !chunk.is_empty() {
            if chunk[0] != 0x18 {
                return Err(TerminalEvent::Lost);
            }
            self.started = true;
        }
        let mut bytes = std::mem::take(&mut self.tail);
        bytes.extend_from_slice(chunk);
        let mut events = Vec::new();
        let mut rendered = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            let rest = &bytes[i..];
            if rest.starts_with(MODE)
                && rest
                    .get(MODE.len())
                    .is_some_and(|b| matches!(b, b'h' | b'l'))
            {
                i += MODE.len() + 1;
                if !self.drawn {
                    if !rendered.is_empty() {
                        events.push(TerminalEvent::Output(std::mem::take(&mut rendered)));
                    }
                    events.push(TerminalEvent::Drawn);
                    self.drawn = true;
                }
            } else if rest.starts_with(FOCUS_OFF) {
                rendered.extend(FOCUS_ON);
                i += FOCUS_OFF.len();
            } else if MODE.starts_with(rest) || FOCUS_OFF.starts_with(rest) {
                self.tail.extend_from_slice(rest);
                break;
            } else {
                rendered.push(bytes[i]);
                i += 1;
            }
        }
        if !rendered.is_empty() {
            events.push(TerminalEvent::Output(rendered));
        }
        Ok(events)
    }
}

pub(super) struct Viewer {
    reader: Reader,
    input: mpsc::Sender<TerminalInput>,
    early: Vec<(u32, u8, Vec<u8>)>,
    channel: u32,
}

pub(super) async fn open(
    events: mpsc::Receiver<TerminalEvent>,
    input: mpsc::Sender<TerminalInput>,
    held: Vec<u8>,
    core: &tauminus_domain::RuntimeInstance,
    terminal: &RuntimeId,
    witness: u64,
    size: TerminalSize,
) -> Result<Viewer, HerdrError> {
    let mut reader = Reader {
        events,
        pending: held,
        pos: 0,
    };
    let request = viewer_request(terminal, size.cols(), size.rows(), false);
    let line = request
        .iter()
        .position(|byte| *byte == b'\n')
        .expect("framed hello line")
        + 1;
    input
        .send(TerminalInput::Data(request[..line].to_vec()))
        .await
        .map_err(|_| lost())?;
    let hello = reader.hello().await?;
    validate_hello(&hello, core).map_err(|e| match e {
        HerdrError::Changed(HerdrChange::Reset) => HerdrError::Reset,
        HerdrError::CheckFailed(_) => step2(&client_error(&hello)),
        other => other,
    })?;
    input
        .send(TerminalInput::Data(request[line..].to_vec()))
        .await
        .map_err(|_| lost())?;
    let mut early = Vec::new();
    let mut held = 0;
    let channel = loop {
        let (ch, kind, payload) = reader.next().await.map_err(|_| lost())?;
        if ch == 0 && kind == 0 {
            if let Some(id) = viewer_reply(&payload, terminal, witness)? {
                break id;
            }
        } else {
            held += payload.len() + HEADER;
            if held > MAX_HELD {
                return Err(step2("Herdr sent too much before it attached."));
            }
            early.push((ch, kind, payload));
        }
    };
    Ok(Viewer {
        reader,
        input,
        early,
        channel,
    })
}

impl Viewer {
    /// Hold the original wire events until the pinned status check completes.
    /// This also detects a close already queued when the status reply arrives.
    pub(super) async fn confirm<F>(
        mut self,
        check: impl FnOnce() -> F,
        answered: Instant,
        rescanned: &HerdrStatus,
        chord: u8,
        input_codec: Box<dyn TerminalCodec>,
        output_codec: Box<dyn TerminalCodec>,
    ) -> Result<(mpsc::Sender<TerminalInput>, mpsc::Receiver<TerminalEvent>), HerdrError>
    where
        F: Future<Output = (Instant, Result<HerdrReply, HerdrError>)>,
    {
        let mut check = std::pin::pin!(check());
        loop {
            if self.reader.pending.len() > MAX_HELD {
                return Err(step2("Herdr sent too much before it attached."));
            }
            tokio::select! {
                biased;
                event = self.reader.events.recv() => self.hold(event)?,
                (asked, reply) = &mut check => {
                    judge_status(reply, asked.saturating_duration_since(answered), rescanned)?;
                    break;
                }
            }
        }
        loop {
            match self.reader.events.try_recv() {
                Ok(event) => self.hold(Some(event))?,
                Err(TryRecvError::Disconnected) => return Err(ended_after_attach()),
                Err(TryRecvError::Empty) => break,
            }
        }
        // A terminal CLOSE can precede an SSH EOF by an arbitrary time.
        while let Some(frame) = self.reader.ready().map_err(|_| ended_after_attach())? {
            if frame.0 == self.channel && frame.1 == CLOSE {
                return Err(ended_after_attach());
            }
            self.early.push(frame);
        }
        if self
            .early
            .iter()
            .any(|f| f.0 == self.channel && f.1 == CLOSE)
        {
            return Err(ended_after_attach());
        }
        Ok(self.start(chord, input_codec, output_codec))
    }

    fn hold(&mut self, event: Option<TerminalEvent>) -> Result<(), HerdrError> {
        match event {
            Some(TerminalEvent::Output(bytes)) => hold(&mut self.reader.pending, &bytes),
            Some(TerminalEvent::Lost) => Err(lost()),
            _ => Err(ended_after_attach()),
        }
    }

    fn start(
        self,
        chord: u8,
        input_codec: Box<dyn TerminalCodec>,
        output_codec: Box<dyn TerminalCodec>,
    ) -> (mpsc::Sender<TerminalInput>, mpsc::Receiver<TerminalEvent>) {
        let Self {
            mut reader,
            input,
            early,
            channel,
        } = self;
        let (to_view, output) = mpsc::channel(64);
        let (from_view, keys) = mpsc::channel::<TerminalInput>(64);
        tokio::spawn(forward_keys(
            keys,
            input.clone(),
            to_view.clone(),
            channel,
            chord,
            input_codec,
        ));
        tokio::spawn(async move {
            let mut codec = output_codec;
            let mut paint = Paint::default();
            let mut early = early.into_iter();
            let ending = loop {
                let (ch, kind, payload) = match early.next() {
                    Some(f) => f,
                    None => match reader.next().await {
                        Ok(f) => f,
                        Err(end) => break end,
                    },
                };
                if ch != channel {
                    continue;
                }
                if kind == CLOSE {
                    // An empty CLOSE acknowledges detaching. A finished
                    // program carries the core's exit record.
                    let end = serde_json::from_slice::<End>(&payload);
                    break match end {
                        Ok(end) if !end.reason.is_empty() => TerminalEvent::Exited {
                            code: end.exit_code,
                        },
                        _ => TerminalEvent::Closed,
                    };
                }
                if kind != 0 {
                    continue;
                }
                match paint.accept(&payload) {
                    Ok(events) => {
                        for event in events {
                            let event = match event {
                                TerminalEvent::Output(bytes) => {
                                    let utf8 = codec.decode(&bytes, false);
                                    if utf8.is_empty() {
                                        continue;
                                    }
                                    TerminalEvent::Output(utf8)
                                }
                                other => other,
                            };
                            if to_view.send(event).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(end) => break end,
                }
                let credit = u32::try_from(payload.len()).expect("bounded frame");
                if input
                    .send(TerminalInput::Data(frame(
                        channel,
                        CREDIT,
                        &credit.to_le_bytes(),
                    )))
                    .await
                    .is_err()
                {
                    break TerminalEvent::Lost;
                }
            };
            let tail = codec.decode(&[], true);
            if !tail.is_empty() {
                let _ = to_view.send(TerminalEvent::Output(tail)).await;
            }
            let _ = to_view.send(ending).await;
        });
        (from_view, output)
    }
}

async fn forward_keys(
    mut keys: mpsc::Receiver<TerminalInput>,
    wire: mpsc::Sender<TerminalInput>,
    display: mpsc::Sender<TerminalEvent>,
    channel: u32,
    chord: u8,
    codec: Box<dyn TerminalCodec>,
) {
    let mut asking = None;
    while let Some(key) = keys.recv().await {
        let (key, delivery) = key.split_delivery();
        let sensitive = matches!(
            key,
            TerminalInput::Secret(_)
                | TerminalInput::ControlLine(_)
                | TerminalInput::SecretBytes(_)
        );
        let data = match key {
            TerminalInput::Resize(size) => frame(
                channel,
                RESIZE,
                &[size.cols().to_le_bytes(), size.rows().to_le_bytes()].concat(),
            ),
            TerminalInput::Data(data) => {
                viewer_input(channel, &data, chord, &mut asking, &display).await
            }
            TerminalInput::Text(text) => {
                viewer_input(channel, &codec.encode(&text), chord, &mut asking, &display).await
            }
            TerminalInput::Secret(secret) | TerminalInput::ControlLine(secret) => {
                frame(channel, 0, &zeroize::Zeroizing::new(codec.encode(&secret)))
            }
            TerminalInput::SecretBytes(bytes) => frame(channel, 0, &bytes),
            TerminalInput::Pending(..) => unreachable!("delivery split above"),
        };
        if data.is_empty() {
            continue;
        }
        let len = u32::from_le_bytes(data[5..9].try_into().expect("encoded header"));
        let delivery = delivery.map(|d| d.with_first_frame(HEADER + len as usize));
        let data = if sensitive {
            TerminalInput::SecretBytes(zeroize::Zeroizing::new(data))
        } else {
            TerminalInput::Data(data)
        };
        if delivery.as_ref().is_some_and(InputDelivery::is_nonblocking) {
            match wire.try_reserve() {
                Ok(slot) => slot.send(data.with_delivery(delivery)),
                Err(mpsc::error::TrySendError::Full(())) => {
                    delivery.expect("nonblocking delivery").skip_busy();
                }
                Err(mpsc::error::TrySendError::Closed(())) => break,
            }
        } else if wire.send(data.with_delivery(delivery)).await.is_err() {
            break;
        }
    }
}

/// The CLI refreshes its display facts on focus. Replies to our queries
/// belong to this viewer and must never be typed into the remote program.
async fn viewer_input(
    channel: u32,
    bytes: &[u8],
    chord: u8,
    asking: &mut Option<Instant>,
    output: &mpsc::Sender<TerminalEvent>,
) -> Vec<u8> {
    let mut data = Vec::new();
    let mut at = 0;
    let mut start = 0;
    while at < bytes.len() {
        let tail = &bytes[at..];
        if asking.is_some_and(|since| since.elapsed() < Duration::from_secs(2))
            && let Some((count, facts)) = display_reply(tail)
        {
            data.extend(encode_keys(channel, &bytes[start..at], chord));
            if let Some(facts) = facts {
                data.extend(frame(channel, FACTS, facts.to_string().as_bytes()));
            } else {
                *asking = None;
            }
            at += count;
            start = at;
            continue;
        }
        if tail.starts_with(b"\x1b[I") {
            *asking = Some(Instant::now());
            let _ = output
                .send(TerminalEvent::Output(ASK_DISPLAY.to_vec()))
                .await;
        }
        at += 1;
    }
    data.extend(encode_keys(channel, &bytes[start..], chord));
    data
}

fn display_reply(tail: &[u8]) -> Option<(usize, Option<serde_json::Value>)> {
    for (prefix, name) in [
        (b"\x1b]10;", "fg"),
        (b"\x1b]11;", "bg"),
        (b"\x1b]12;", "cursor"),
    ] {
        if let Some(value) = tail.strip_prefix(prefix) {
            let end = value.iter().position(|b| matches!(b, 7 | 27))?;
            let terminator = if value[end] == 7 {
                1
            } else if value[end..].starts_with(b"\x1b\\") {
                2
            } else {
                return None;
            };
            let rgb = std::str::from_utf8(&value[..end])
                .ok()?
                .strip_prefix("rgb:")?;
            let mut fields = rgb.split('/');
            let mut c = [0; 3];
            for component in &mut c {
                let part = fields.next()?;
                let n = u16::from_str_radix(part, 16).ok()?;
                if !(1..=4).contains(&part.len()) {
                    return None;
                }
                let max = (1_u32 << (4 * part.len())) - 1;
                *component = u8::try_from(u32::from(n) * 255 / max).ok()?;
            }
            if fields.next().is_some() {
                return None;
            }
            return Some((
                prefix.len() + end + terminator,
                Some(serde_json::json!({(name):format!("#{:02x}{:02x}{:02x}",c[0],c[1],c[2])})),
            ));
        }
    }
    if let Some(body) = tail.strip_prefix(b"\x1b[6;") {
        let end = body
            .iter()
            .position(|b| !(b.is_ascii_digit() || *b == b';'))?;
        if body[end] != b't' {
            return None;
        }
        let (h, w) = std::str::from_utf8(&body[..end]).ok()?.split_once(';')?;
        return Some((
            4 + end + 1,
            Some(serde_json::json!({"cell":[w.parse::<u32>().ok()?, h.parse::<u32>().ok()?]})),
        ));
    }
    if let Some(body) = tail.strip_prefix(b"\x1b[?") {
        let end = body
            .iter()
            .position(|b| !(b.is_ascii_digit() || *b == b';'))?;
        if body[end] == b'c' {
            return Some((3 + end + 1, None));
        }
    }
    None
}

fn encode_keys(channel: u32, bytes: &[u8], chord: u8) -> Vec<u8> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut at = 0;
    while at < bytes.len() {
        let rest = &bytes[at..];
        let detach = rest[0] == chord & 0x1f || encoded_detach(rest, chord);
        let focus = rest.starts_with(b"\x1b[I") || rest.starts_with(b"\x1b[O");
        if detach || focus {
            if start < at {
                data_frames(&mut out, channel, &bytes[start..at]);
            }
            if detach {
                out.extend(frame(channel, CLOSE, &[]));
                return out;
            }
            out.extend(frame(channel, FOCUS, &[u8::from(rest[2] == b'I')]));
            at += 3;
            start = at;
        } else {
            at += 1;
        }
    }
    if start < bytes.len() {
        data_frames(&mut out, channel, &bytes[start..]);
    }
    out
}

/// Keep a conditional first line together and bound each frame so SSH can
/// admit it as one packet. The rest follows on that same decision.
fn data_frames(out: &mut Vec<u8>, channel: u32, mut data: &[u8]) {
    while !data.is_empty() {
        let window = &data[..data.len().min(4096)];
        let len = window
            .iter()
            .position(|b| matches!(b, b'\r' | b'\n'))
            .map_or(window.len(), |i| i + 1);
        out.extend(frame(channel, 0, &data[..len]));
        data = &data[len..];
    }
}

/// Kitty and modifyOtherKeys also encode the configurable Ctrl chord. Ignore
/// release events and lock modifiers, just as the CLI viewer does.
fn encoded_detach(bytes: &[u8], chord: u8) -> bool {
    let Some(csi) = bytes.strip_prefix(b"\x1b[") else {
        return false;
    };
    let Some(end) = csi.iter().position(|b| (0x40..=0x7e).contains(b)) else {
        return false;
    };
    let Ok(params) = std::str::from_utf8(&csi[..end]) else {
        return false;
    };
    let mut fields = params.split(';');
    let (Some(first), Some(mods)) = (fields.next(), fields.next()) else {
        return false;
    };
    let (mods, event) = mods.split_once(':').unwrap_or((mods, "1"));
    if !mods
        .parse::<u32>()
        .is_ok_and(|m| m > 0 && (m - 1) & !(64 | 128) == 4)
    {
        return false;
    }
    let code = match csi[end] {
        b'u' if event != "3" => first.split(':').next(),
        b'~' if first == "27" => fields.next(),
        _ => None,
    };
    code.and_then(|s| s.parse::<u8>().ok()) == Some(chord)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paints_mark_only_the_verified_boundary_for_every_transport_cut() {
        let screen = b"\x18\x1b[H\x1b[2Jprefix\r\nlast row";
        let update = b"\x1b[H\x1b[2J";
        for mode in [b"\x1b[?9001h", b"\x1b[?9001l"] {
            let bytes = [screen.as_slice(), mode, update].concat();
            for cut in 0..=bytes.len() {
                let mut paint = Paint::default();
                let mut visible = Vec::new();
                let mut marks = Vec::new();
                for chunk in [&bytes[..cut], &bytes[cut..]] {
                    for event in paint.accept(chunk).unwrap() {
                        match event {
                            TerminalEvent::Output(data) => visible.extend(data),
                            TerminalEvent::Drawn => marks.push(visible.len()),
                            _ => panic!("unexpected end"),
                        }
                    }
                }
                assert_eq!(visible, [screen.as_slice(), update].concat());
                assert_eq!(marks, [screen.len()], "cut {cut}");
            }
            for end in 0..screen.len() + mode.len() {
                let events = Paint::default().accept(&bytes[..end]).unwrap();
                assert!(!events.iter().any(|e| matches!(e, TerminalEvent::Drawn)));
            }
        }
        assert!(Paint::default().accept(b"\x1b[?9001l").is_err());
    }

    #[tokio::test]
    async fn a_truncated_frame_and_a_foreign_channel_cannot_mark_the_viewer() {
        let (wire, mut input) = mpsc::channel(16);
        let (send, events) = mpsc::channel(16);
        let viewer = Viewer {
            reader: Reader {
                events,
                pending: Vec::new(),
                pos: 0,
            },
            input: wire,
            channel: 3,
            early: vec![(4, 0, b"\x18wrong\x1b[?9001l".to_vec())],
        };
        let (_keys, mut output) = viewer.start(
            b'\\',
            Box::new(super::super::tests::Utf8),
            Box::new(super::super::tests::Utf8),
        );
        let mut bytes = frame(3, 0, b"\x18partial");
        let tail = frame(3, 0, b" delayed\x1b[?9001l");
        bytes.extend(&tail[..tail.len() - 1]);
        for piece in bytes.chunks(3) {
            send.send(TerminalEvent::Output(piece.to_vec()))
                .await
                .unwrap();
        }
        send.send(TerminalEvent::Lost).await.unwrap();
        assert!(
            matches!(output.recv().await, Some(TerminalEvent::Output(b)) if b == b"\x18partial")
        );
        assert!(matches!(output.recv().await, Some(TerminalEvent::Lost)));
        assert!(
            matches!(input.recv().await, Some(TerminalInput::Data(b)) if b == frame(3, CREDIT, &8u32.to_le_bytes()))
        );
    }

    #[tokio::test]
    async fn the_mark_follows_decoded_bytes_when_a_character_spans_two_data_frames() {
        // The fake consumes two wire bytes for one three-byte UTF-8 character.
        // Control bytes and later live text pass through unchanged.
        #[derive(Default)]
        struct Decoder {
            lead: bool,
        }
        impl TerminalCodec for Decoder {
            fn decode(&mut self, bytes: &[u8], _: bool) -> Vec<u8> {
                let mut out = Vec::new();
                for &byte in bytes {
                    if self.lead {
                        assert_eq!(byte, 0xa0);
                        out.extend("\u{3042}".as_bytes());
                        self.lead = false;
                    } else if byte == 0x82 {
                        self.lead = true;
                    } else {
                        out.push(byte);
                    }
                }
                out
            }
            fn encode(&self, _: &str) -> Vec<u8> {
                panic!("output codec handles no input")
            }
        }

        let (wire, _input) = mpsc::channel(8);
        let (_send, events) = mpsc::channel(8);
        let viewer = Viewer {
            reader: Reader {
                events,
                pending: Vec::new(),
                pos: 0,
            },
            input: wire,
            channel: 3,
            early: vec![
                (3, 0, b"\x18\x82".to_vec()),
                (3, 0, b"\xa0\x1b[?9001lupdated".to_vec()),
                (3, CLOSE, Vec::new()),
            ],
        };
        let (_keys, mut output) = viewer.start(
            b'\\',
            Box::new(super::super::tests::Utf8),
            Box::new(Decoder::default()),
        );
        let mut visible = Vec::new();
        let mut marks = Vec::new();
        while let Some(event) = output.recv().await {
            match event {
                TerminalEvent::Output(bytes) => visible.extend(bytes),
                TerminalEvent::Drawn => marks.push(visible.len()),
                TerminalEvent::Closed => break,
                event => panic!("unexpected event {event:?}"),
            }
        }
        assert_eq!(marks, [4]);
        assert_eq!(visible, "\u{18}\u{3042}updated".as_bytes());
    }

    #[tokio::test]
    async fn encoded_vault_input_remains_redacted_through_the_viewer_queue() {
        let (keys, recv) = mpsc::channel(4);
        let (wire, mut input) = mpsc::channel(4);
        let (display, _output) = mpsc::channel(4);
        keys.send(TerminalInput::Secret(crate::ports::Secret::new(
            "sensitive".into(),
        )))
        .await
        .unwrap();
        drop(keys);
        forward_keys(
            recv,
            wire,
            display,
            3,
            b'\\',
            Box::new(super::super::tests::Utf8),
        )
        .await;
        let value = input.recv().await.unwrap();
        assert_eq!(format!("{value:?}"), "Secret(..)");
        assert!(matches!(value, TerminalInput::SecretBytes(b) if *b == frame(3, 0, b"sensitive")));
    }

    #[test]
    fn focus_queries_encode_display_facts_without_typing_the_reply() {
        let color = display_reply(b"\x1b]11;rgb:ffff/0000/8888\x1b\\").unwrap();
        assert_eq!(color.1, Some(serde_json::json!({"bg":"#ff0088"})));
        assert_eq!(
            display_reply(b"\x1b[6;18;9t").unwrap().1,
            Some(serde_json::json!({"cell":[9,18]}))
        );
        assert_eq!(display_reply(b"\x1b[?62;22c").unwrap().1, None);
    }

    #[test]
    fn keys_focus_and_configured_detach_use_the_verified_channel() {
        assert_eq!(
            encode_keys(3, b"abc\x1b[I\x03", b']'),
            [
                frame(3, 0, b"abc"),
                frame(3, FOCUS, &[1]),
                frame(3, 0, b"\x03")
            ]
            .concat()
        );
        for seq in [b"\x1d".as_slice(), b"\x1b[93;5u", b"\x1b[27;5;93~"] {
            let keys = [b"abc".as_slice(), seq, b"ignored"].concat();
            assert_eq!(
                encode_keys(3, &keys, b']'),
                [frame(3, 0, b"abc"), frame(3, CLOSE, &[])].concat()
            );
        }
        assert_eq!(
            encode_keys(3, b"\x1b[93;5:3u", b']'),
            frame(3, 0, b"\x1b[93;5:3u")
        );
    }
}
