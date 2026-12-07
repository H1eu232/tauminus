// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The screen of a Herdr terminal as the core paints it for a new observer,
//! for a pane to compare its own screen with (herdr-core v0.1.22).
//!
//! `hc connect` copies bytes between its stdin and stdout and the core,
//! untouched (`cli.rs`, `connect`). [`SCREEN_SCRIPT`] sends `hello` with
//! `framed: true`, then one framed `terminal.attach` with `observe: true`:
//! an observer never types and never resizes (`viewers.rs`, `Core::attach`
//! applies a size for a typing viewer only). The core queues the observer's
//! first paint in one write, before any live byte, and the paint is the
//! screen (`Screen::paint`: a fixed reset ending in `ESC [H ESC [2J`, the
//! formatter's modes, content and cursor, the title), then always
//! `ESC [?9001h` or `ESC [?9001l` (`paint_state`). The formatter writes no
//! 9001, and no cell or title holds an escape, so the first of them ends the
//! screen: [`read_screen`] keeps the bytes up to it. What follows (status
//! records, a parser continuation, live output) changes nothing visible.
//! `hc attach` strips that mode (`attach.rs`, `shown`), which is why a
//! viewer's own stream has no end of its paint, and why this reads the
//! frames itself.
//!
//! The answer is bound to the attach the app verified: `hello` names the
//! core (its id must be the key's), and the attach's `Terminal` its address
//! and creation time (the key's terminal and witness). Each check is a new
//! request, so its paint is the screen at a time after it was asked for.

use super::{
    ACTION_TIMEOUT, Arc, CoreJson, ErrorBody, ExecError, ExecOutput, ExecRequest, HerdrError,
    HostId, OpenClass, RuntimeId, RuntimeInstance, SshConnection, SshHosts, env_remove,
    exec_failure, remote_command, run_command, shown_text, take_line, terminal_id, unreadable,
};
use crate::tmux::herdr::{HerdrChange, HerdrScreen};
use serde::Deserialize;

/// Sends `$1` (a `printf` format of octal escapes: the request bytes) to
/// `hc connect` and keeps its input open for `$2` seconds, the time the
/// paint has to arrive. The same binary lookup and socket gate as an
/// attach: nothing runs unless a socket that is not a symlink is at the
/// pinned path. Every line it prints first is one of `#absent`,
/// `#nosocket` or `#client <binary>`.
pub(crate) const SCREEN_SCRIPT: &str = concat!(
    r#"c=; if command -v herdr-core >/dev/null 2>&1; then c=herdr-core; "#,
    r#"elif command -v hc >/dev/null 2>&1; then case $(hc --version 2>/dev/null) in "hc "[0-9]*.[0-9]*.[0-9]*) c=hc;; esac; fi; "#,
    r#"if [ -z "$c" ]; then printf '#absent\n'; exit 0; fi; "#,
    r#"k=${HC_SOCKET-}; { [ -n "$k" ] && [ -S "$k" ] && [ ! -L "$k" ]; } || { printf '#nosocket\n'; exit 0; }; "#,
    r#"printf '#client %s\n' "$c"; "#,
    r#"{ printf "$1"; sleep "$2"; } | "$c" connect 2>/dev/null; exit 0"#,
);

/// Seconds the paint has to arrive, by attempt: a core that paints slowly
/// gets longer on the next one.
pub(crate) const SCREEN_WAITS: [u8; 3] = [1, 2, 4];

/// Output kept: the paint fits the core's first credit window (256 KiB).
pub(crate) const MAX_SCREEN_OUTPUT: usize = 1024 * 1024;

/// herdr-core's frame: `[channel u32 LE][kind u8][len u32 LE][payload]`.
const HEADER: usize = 9;
const DATA: u8 = 0;
const CLOSE: u8 = 2;
/// The protocol generation Tauminus speaks.
const GENERATION: u32 = 1;

/// What a screen read asks for: the terminal, the core and creation time it
/// must have, the socket the attach was pinned to, and the size an observer
/// asks with (the core paints at the terminal's own size).
pub(crate) struct ScreenRead<'a> {
    pub instance: &'a RuntimeInstance,
    pub id: &'a RuntimeId,
    pub witness: u64,
    pub socket: &'a str,
    pub cols: u16,
    pub rows: u16,
}

impl SshHosts {
    /// Reads the screen of the terminal `read` names, as its core paints it
    /// for a new observer now, waiting `wait` seconds for the paint. Never
    /// starts a core: the script runs nothing without a socket there.
    ///
    /// # Errors
    /// As [`read_screen`], and [`HerdrError::CheckFailed`] when the host
    /// could not be asked.
    pub(crate) async fn read_herdr_screen(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        read: &ScreenRead<'_>,
        wait: u8,
    ) -> Result<HerdrScreen, HerdrError> {
        let command = herdr_screen_command(read.id, read.cols, read.rows, wait, read.socket)?;
        let channels = self.exec_channels(host, connection);
        let timeout = screen_timeout(wait);
        let output = tokio::time::timeout(
            timeout,
            run_command(
                &channels,
                OpenClass::Regular,
                connection,
                &command,
                MAX_SCREEN_OUTPUT,
                timeout,
            ),
        )
        .await
        .unwrap_or(Err(ExecError::TimedOut))
        .map_err(|e| exec_failure(&e))?;
        read_screen(&output, read.instance, read.id, read.witness)
    }
}

/// The exec command that reads terminal `id`'s screen through `socket`,
/// the one [`super::SshHosts::herdr_socket`] verified, waiting `wait`
/// seconds for the paint. The id is checked here again, so the request
/// needs no quoting.
///
/// # Errors
/// [`HerdrError::CheckFailed`] for an id that is not a terminal address.
pub(crate) fn herdr_screen_command(
    id: &RuntimeId,
    cols: u16,
    rows: u16,
    wait: u8,
    socket: &str,
) -> Result<String, HerdrError> {
    if !terminal_id(id.as_str()) {
        return Err(HerdrError::CheckFailed(
            "The session id is not a Herdr terminal address.".into(),
        ));
    }
    let format = octal(&viewer_request(id, cols, rows, true));
    let mut request = ExecRequest::new(
        ["sh", "-c", SCREEN_SCRIPT, "sh", &format, &wait.to_string()]
            .map(str::to_owned)
            .to_vec(),
    );
    request.env = vec![
        ("LC_ALL".into(), "C".into()),
        ("HC_SOCKET".into(), socket.to_owned()),
    ];
    request.env_remove = env_remove(true);
    remote_command(&request).map_err(|e| exec_failure(&e))
}

/// How long the command may take: its wait, and the time an action may.
pub(crate) fn screen_timeout(wait: u8) -> std::time::Duration {
    ACTION_TIMEOUT + std::time::Duration::from_secs(u64::from(wait))
}

/// `hello` as a line, then `terminal.attach` as one frame on channel 0.
pub(crate) fn viewer_request(id: &RuntimeId, cols: u16, rows: u16, observe: bool) -> Vec<u8> {
    let mut bytes = format!(
        r#"{{"jsonrpc":"2.0","id":0,"method":"hello","params":{{"framed":true,"generation":{GENERATION}}}}}"#
    )
    .into_bytes();
    bytes.push(b'\n');
    let attach = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"terminal.attach","params":{{"terminal":"{}","observe":{observe},"history":0,"cols":{cols},"rows":{rows}}}}}"#,
        id.as_str()
    );
    bytes.extend(frame(0, DATA, attach.as_bytes()));
    bytes
}

pub(crate) fn frame(channel: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
    let len = u32::try_from(payload.len()).unwrap_or(u32::MAX);
    let mut out = Vec::with_capacity(HEADER + payload.len());
    out.extend(channel.to_le_bytes());
    out.push(kind);
    out.extend(len.to_le_bytes());
    out.extend(payload);
    out
}

/// A `printf` format that prints exactly `bytes`: every byte an octal
/// escape, so no `%` or backslash of the request is read as a directive.
fn octal(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 4);
    for byte in bytes {
        let _ = write!(out, "\\{byte:03o}");
    }
    out
}

#[derive(Deserialize)]
struct HelloReply {
    id: u64,
    jsonrpc: String,
    #[serde(default)]
    result: Option<HelloResult>,
    #[serde(default)]
    error: Option<ErrorBody>,
}

#[derive(Deserialize)]
struct HelloResult {
    generation: u32,
    core: CoreJson,
    version: String,
    framed: bool,
}

#[derive(Deserialize)]
struct AttachReply {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    result: Option<AttachResult>,
    #[serde(default)]
    error: Option<RpcError>,
}

#[derive(Deserialize)]
struct RpcError {
    message: String,
    #[serde(default)]
    data: Option<RpcErrorData>,
}

#[derive(Deserialize)]
struct RpcErrorData {
    #[serde(default)]
    kind: String,
}

#[derive(Deserialize)]
struct AttachResult {
    channel: u32,
    terminal: AttachedTerminal,
}

#[derive(Deserialize)]
struct AttachedTerminal {
    address: String,
    state: String,
    created_ms: u64,
    cols: u16,
    rows: u16,
}

/// Reads what [`SCREEN_SCRIPT`] printed for terminal `id` of the core
/// `instance`, created at `witness`. O(output).
///
/// # Errors
/// [`HerdrError::NotInstalled`], [`HerdrError::NeedsUpdate`],
/// [`HerdrError::Changed`] when the core, the terminal or its creation time
/// is not the key's, [`HerdrError::Refused`] with what the core said, and
/// [`HerdrError::CheckFailed`] when no socket was there, the answer cannot
/// be read, or the paint did not arrive whole.
pub(crate) fn read_screen(
    output: &ExecOutput,
    instance: &RuntimeInstance,
    id: &RuntimeId,
    witness: u64,
) -> Result<HerdrScreen, HerdrError> {
    let mut rest = output.stdout.as_slice();
    let first = take_line(&mut rest).ok_or_else(unreadable)?;
    match first {
        b"#absent" => return Err(HerdrError::NotInstalled),
        b"#nosocket" => {
            return Err(HerdrError::CheckFailed(
                "No Herdr core listens at its socket.".into(),
            ));
        }
        b"#client herdr-core" | b"#client hc" => {}
        _ => return Err(unreadable()),
    }
    let hello = take_line(&mut rest).ok_or_else(unreadable)?;
    validate_hello(hello, instance)?;
    let frames = frames(rest);
    // Channel 0 may carry notifications too: the reply is the message with
    // the attach's id.
    let reply = frames
        .iter()
        .filter(|(channel, kind, _)| *channel == 0 && *kind == DATA)
        .filter_map(|(_, _, payload)| serde_json::from_slice::<AttachReply>(payload).ok())
        .find(|reply| reply.id == Some(1))
        .ok_or_else(unread_paint)?;
    let attached = validate_attach(reply, id, witness)?;
    let terminal = &attached.terminal;
    let mut stream = Vec::new();
    for (channel, kind, payload) in &frames {
        if *channel != attached.channel {
            continue;
        }
        if *kind == CLOSE {
            break;
        }
        if *kind == DATA {
            stream.extend_from_slice(payload);
            if paint_end(&stream).is_some() {
                break;
            }
        }
    }
    // The paint starts with CAN and ends with the mode that follows the screen.
    if stream.first() != Some(&0x18) {
        return Err(unread_paint());
    }
    let end = paint_end(&stream).ok_or_else(unread_paint)?;
    stream.truncate(end);
    Ok(HerdrScreen {
        cols: terminal.cols,
        rows: terminal.rows,
        paint: stream,
    })
}

pub(crate) fn validate_hello(hello: &[u8], instance: &RuntimeInstance) -> Result<(), HerdrError> {
    let hello: HelloReply = serde_json::from_slice(hello).map_err(|_| unreadable())?;
    if hello.id != 0 || hello.jsonrpc != "2.0" {
        return Err(unreadable());
    }
    let hello = match (hello.result, hello.error) {
        (Some(result), None) => result,
        (None, Some(error)) => return Err(HerdrError::Refused(error.message)),
        _ => return Err(unreadable()),
    };
    if !super::super::herdr_scan::supported_version(&hello.version) {
        return Err(HerdrError::NeedsUpdate(
            shown_text(&hello.version, 32).trim().to_owned(),
        ));
    }
    let core = RuntimeInstance::herdr(&hello.core.id).map_err(|_| unreadable())?;
    if core != *instance {
        return Err(HerdrError::Changed(HerdrChange::Reset));
    }
    if !hello.framed || hello.generation != GENERATION {
        return Err(unreadable());
    }
    Ok(())
}

pub(crate) fn viewer_reply(
    payload: &[u8],
    id: &RuntimeId,
    witness: u64,
) -> Result<Option<u32>, HerdrError> {
    let reply: AttachReply = serde_json::from_slice(payload).map_err(|_| unreadable())?;
    if reply.id != Some(1) {
        return Ok(None);
    }
    validate_attach(reply, id, witness).map(|attached| Some(attached.channel))
}

fn validate_attach(
    reply: AttachReply,
    id: &RuntimeId,
    witness: u64,
) -> Result<AttachResult, HerdrError> {
    let attached = match (reply.result, reply.error) {
        (Some(result), None) => result,
        (None, Some(error)) => {
            return Err(match error.data.map(|d| d.kind).as_deref() {
                Some("not_found") => HerdrError::Changed(HerdrChange::Gone),
                Some("finished") => HerdrError::Changed(HerdrChange::Finished),
                _ => HerdrError::Refused(shown_text(&error.message, 200).trim().to_owned()),
            });
        }
        _ => return Err(unreadable()),
    };
    let terminal = &attached.terminal;
    if terminal.address != id.as_str() || attached.channel == 0 {
        return Err(unreadable());
    }
    if terminal.created_ms != witness {
        return Err(HerdrError::Changed(HerdrChange::WitnessChanged));
    }
    if terminal.state != "live" {
        return Err(HerdrError::Changed(HerdrChange::Finished));
    }
    if terminal.cols == 0 || terminal.rows == 0 {
        return Err(unreadable());
    }
    Ok(attached)
}

/// Where the first `ESC [?9001h` or `ESC [?9001l` ends. O(bytes).
pub(crate) fn paint_end(bytes: &[u8]) -> Option<usize> {
    const MODE: &[u8] = b"\x1b[?9001";
    bytes
        .windows(MODE.len() + 1)
        .position(|w| w.starts_with(MODE) && matches!(w[MODE.len()], b'h' | b'l'))
        .map(|at| at + MODE.len() + 1)
}

/// The whole frames in `bytes`, in order: a frame cut short at the end is
/// left out. O(bytes).
fn frames(mut bytes: &[u8]) -> Vec<(u32, u8, &[u8])> {
    let mut out = Vec::new();
    while bytes.len() >= HEADER {
        let channel = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let kind = bytes[4];
        let len = u32::from_le_bytes([bytes[5], bytes[6], bytes[7], bytes[8]]);
        let Ok(len) = usize::try_from(len) else {
            break;
        };
        let Some(payload) = bytes.get(HEADER..HEADER.saturating_add(len)) else {
            break;
        };
        out.push((channel, kind, payload));
        bytes = &bytes[HEADER + len..];
    }
    out
}

fn unread_paint() -> HerdrError {
    HerdrError::CheckFailed("The Herdr core's paint of the screen did not arrive whole.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELLO: &str = r#"{"jsonrpc":"2.0","id":0,"result":{"generation":1,"version":"0.1.22","core":{"id":"core-1","name":"gpu"},"framed":true,"methods":[],"features":[]}}"#;
    const WITNESS: u64 = 1_700_000_000_123;
    /// A screen as `Screen::paint` writes one: the fixed reset, the
    /// formatter's content and cursor, then the mode that ends it.
    const SCREEN: &[u8] =
        b"\x18\x1b[!p\x1b[?1004l\x1b[H\x1b[2J$ make\r\n\x1b[1mbuilt\x1b[0m\r\n$ \x1b[3;3H";

    fn t1() -> RuntimeId {
        RuntimeId::parse("t1").unwrap()
    }

    fn core() -> RuntimeInstance {
        RuntimeInstance::herdr("core-1").unwrap()
    }

    fn attach_reply(channel: u32, created_ms: u64) -> String {
        format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"channel":{channel},"resize_notifications":false,"automatic_input":true,"terminal":{{"address":"t1","labels":{{}},"argv":["bash"],"cwd":"/","state":"live","created_ms":{created_ms},"screen":"$ ","cols":80,"rows":24}}}}}}"#
        )
    }

    fn output(client: &str, hello: &str, frames: &[Vec<u8>]) -> ExecOutput {
        let mut stdout = format!("#client {client}\n{hello}\n").into_bytes();
        for f in frames {
            stdout.extend(f);
        }
        ExecOutput {
            code: Some(0),
            post_pin_error: None,
            stdout,
            stderr: Vec::new(),
            truncated: false,
            stopped_at_cap: false,
        }
    }

    fn painted(stream: &[&[u8]]) -> ExecOutput {
        let mut frames = vec![frame(0, DATA, attach_reply(3, WITNESS).as_bytes())];
        frames.extend(stream.iter().map(|bytes| frame(3, DATA, bytes)));
        output("herdr-core", HELLO, &frames)
    }

    #[test]
    fn the_screen_is_the_paint_up_to_the_mode_that_ends_it() {
        let after = b"\x1b]7501;state=idle\x1b\\live output";
        let mut stream = SCREEN.to_vec();
        stream.extend(b"\x1b[?9001l");
        stream.extend(after);
        let screen = read_screen(&painted(&[&stream]), &core(), &t1(), WITNESS).unwrap();
        assert_eq!(screen.cols, 80);
        assert_eq!(screen.rows, 24);
        let mut whole = SCREEN.to_vec();
        whole.extend(b"\x1b[?9001l");
        assert_eq!(screen.paint, whole);
    }

    #[test]
    fn a_paint_in_several_frames_is_joined_and_cut_after_its_end() {
        let screen = read_screen(
            &painted(&[&SCREEN[..9], &SCREEN[9..], b"\x1b[?90", b"01hlive"]),
            &core(),
            &t1(),
            WITNESS,
        )
        .unwrap();
        let mut whole = SCREEN.to_vec();
        whole.extend(b"\x1b[?9001h");
        assert_eq!(screen.paint, whole);
    }

    #[test]
    fn a_paint_without_its_end_is_no_screen() {
        // Cut anywhere before the mode, by the wait or by the output cap: no
        // screen, however much of it came.
        for cut in [1, SCREEN.len() / 2, SCREEN.len()] {
            let error =
                read_screen(&painted(&[&SCREEN[..cut]]), &core(), &t1(), WITNESS).unwrap_err();
            assert!(
                matches!(&error, HerdrError::CheckFailed(m) if m.contains("did not arrive whole")),
                "{cut}: {error:?}"
            );
        }
        // The mode cut in two at the end of the output.
        let mut cut = SCREEN.to_vec();
        cut.extend(b"\x1b[?9001");
        assert!(read_screen(&painted(&[&cut]), &core(), &t1(), WITNESS).is_err());
        // A frame cut short is left out, its bytes too.
        let mut short = painted(&[SCREEN]);
        let mut last = frame(3, DATA, b"\x1b[?9001l");
        last.truncate(last.len() - 1);
        short.stdout.extend(last);
        assert!(read_screen(&short, &core(), &t1(), WITNESS).is_err());
    }

    #[test]
    fn a_stream_that_does_not_start_with_a_paint_is_no_screen() {
        assert!(read_screen(&painted(&[b"live\x1b[?9001l"]), &core(), &t1(), WITNESS).is_err());
    }

    #[test]
    fn only_the_attached_channel_is_the_paint() {
        let mut frames = vec![frame(0, DATA, attach_reply(3, WITNESS).as_bytes())];
        frames.push(frame(4, DATA, b"\x18other\x1b[?9001l"));
        frames.push(frame(3, DATA, SCREEN));
        frames.push(frame(3, DATA, b"\x1b[?9001l"));
        let screen = read_screen(&output("hc", HELLO, &frames), &core(), &t1(), WITNESS).unwrap();
        assert!(screen.paint.starts_with(SCREEN));
        // A stream the core closed before its paint ended is no screen.
        let frames = vec![
            frame(0, DATA, attach_reply(3, WITNESS).as_bytes()),
            frame(3, DATA, SCREEN),
            frame(3, CLOSE, b"{}"),
            frame(3, DATA, b"\x1b[?9001l"),
        ];
        assert!(read_screen(&output("hc", HELLO, &frames), &core(), &t1(), WITNESS).is_err());
    }

    #[test]
    fn another_core_terminal_or_creation_time_is_a_changed_session() {
        let other = HELLO.replace("core-1", "core-2");
        let mut stream = SCREEN.to_vec();
        stream.extend(b"\x1b[?9001l");
        let frames = vec![
            frame(0, DATA, attach_reply(3, WITNESS).as_bytes()),
            frame(3, DATA, &stream),
        ];
        assert!(matches!(
            read_screen(&output("hc", &other, &frames), &core(), &t1(), WITNESS),
            Err(HerdrError::Changed(HerdrChange::Reset))
        ));
        let frames = vec![
            frame(0, DATA, attach_reply(3, WITNESS + 1).as_bytes()),
            frame(3, DATA, &stream),
        ];
        assert!(matches!(
            read_screen(&output("hc", HELLO, &frames), &core(), &t1(), WITNESS),
            Err(HerdrError::Changed(HerdrChange::WitnessChanged))
        ));
        let t2 = RuntimeId::parse("t2").unwrap();
        assert!(matches!(
            read_screen(&painted(&[&stream]), &core(), &t2, WITNESS),
            Err(HerdrError::CheckFailed(_))
        ));
        let gone = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"no t1","data":{"kind":"not_found"}}}"#;
        assert!(matches!(
            read_screen(
                &output("hc", HELLO, &[frame(0, DATA, gone.as_bytes())]),
                &core(),
                &t1(),
                WITNESS
            ),
            Err(HerdrError::Changed(HerdrChange::Gone))
        ));
        let finished = gone.replace("not_found", "finished");
        assert!(matches!(
            read_screen(
                &output("hc", HELLO, &[frame(0, DATA, finished.as_bytes())]),
                &core(),
                &t1(),
                WITNESS
            ),
            Err(HerdrError::Changed(HerdrChange::Finished))
        ));
    }

    #[test]
    fn a_host_without_herdr_or_its_socket_or_an_old_core_reads_no_screen() {
        let mut absent = painted(&[]);
        absent.stdout = b"#absent\n".to_vec();
        assert!(matches!(
            read_screen(&absent, &core(), &t1(), WITNESS),
            Err(HerdrError::NotInstalled)
        ));
        absent.stdout = b"#nosocket\n".to_vec();
        assert!(matches!(
            read_screen(&absent, &core(), &t1(), WITNESS),
            Err(HerdrError::CheckFailed(_))
        ));
        let old = HELLO.replace("0.1.22", "0.1.3");
        assert!(matches!(
            read_screen(&output("hc", &old, &[]), &core(), &t1(), WITNESS),
            Err(HerdrError::NeedsUpdate(_))
        ));
        assert!(read_screen(&output("sh", HELLO, &[]), &core(), &t1(), WITNESS).is_err());
    }

    #[test]
    fn the_request_is_hello_then_an_observer_attach_frame_as_octal_escapes() {
        let bytes = viewer_request(&t1(), 100, 30, true);
        let line = bytes.iter().position(|&b| b == b'\n').unwrap();
        let hello: serde_json::Value = serde_json::from_slice(&bytes[..line]).unwrap();
        assert_eq!(hello["method"], "hello");
        assert_eq!(hello["params"]["framed"], true);
        let rest = &bytes[line + 1..];
        let frames = frames(rest);
        assert_eq!(frames.len(), 1);
        let (channel, kind, payload) = frames[0];
        assert_eq!((channel, kind), (0, DATA));
        assert_eq!(HEADER + payload.len(), rest.len());
        let attach: serde_json::Value = serde_json::from_slice(payload).unwrap();
        assert_eq!(attach["method"], "terminal.attach");
        assert_eq!(attach["params"]["terminal"], "t1");
        assert_eq!(attach["params"]["observe"], true);
        assert_eq!(attach["params"]["history"], 0);
        // Every byte is an octal escape: nothing in it is a directive.
        let format = octal(&bytes);
        assert_eq!(format.len(), bytes.len() * 4);
        assert!(
            format
                .split('\\')
                .skip(1)
                .all(|e| e.len() == 3 && e.bytes().all(|b| (b'0'..=b'7').contains(&b)))
        );
        assert!(!format.contains('%'));
    }

    #[test]
    fn the_command_pins_the_socket_and_takes_only_a_terminal_address() {
        let command = herdr_screen_command(&t1(), 80, 24, 2, "/run/user/1000/hc.sock").unwrap();
        assert!(command.contains("HC_SOCKET=/run/user/1000/hc.sock"));
        assert!(command.contains("connect"));
        assert!(!command.contains("attach t1"));
        assert!(herdr_screen_command(&RuntimeId::parse("main").unwrap(), 80, 24, 2, "/s").is_err());
    }

    /// The command under `sh`: the request reaches `hc connect` byte for
    /// byte, on the pinned socket, and a missing or linked socket runs
    /// nothing.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "a plain test runs `sh` and waits for it, outside any runtime"
    )]
    fn the_script_sends_the_request_byte_for_byte_and_only_to_a_socket() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let got = dir.path().join("got");
        let hc = bin.join("herdr-core");
        std::fs::write(
            &hc,
            format!(
                "#!/bin/sh\n[ \"$1\" = connect ] || exit 9\nprintf '%s' \"$HC_SOCKET\" > '{}.socket'\ncat > '{}'\nprintf ok\n",
                got.display(),
                got.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&hc, std::fs::Permissions::from_mode(0o755)).unwrap();
        let socket = dir.path().join("hc.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let bytes = viewer_request(&t1(), 80, 24, true);
        // The whole exec command, as the login shell runs it.
        let run = |socket: &std::path::Path| {
            let command = herdr_screen_command(&t1(), 80, 24, 0, socket.to_str().unwrap()).unwrap();
            std::process::Command::new("sh")
                .args(["-c", &command])
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .env("HC_SOCKET", "/elsewhere")
                .output()
                .unwrap()
        };
        let out = run(&socket);
        assert_eq!(out.stdout, b"#client herdr-core\nok");
        assert_eq!(std::fs::read(&got).unwrap(), bytes);
        let pinned = std::fs::read_to_string(dir.path().join("got.socket")).unwrap();
        assert_eq!(pinned, socket.to_str().unwrap());
        std::fs::remove_file(&got).unwrap();
        let link = dir.path().join("link.sock");
        std::os::unix::fs::symlink(&socket, &link).unwrap();
        for path in [link.as_path(), dir.path().join("none").as_path()] {
            let out = run(path);
            assert_eq!(out.stdout, b"#nosocket\n");
            assert!(!got.exists());
        }
    }
}
