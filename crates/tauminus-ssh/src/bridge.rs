// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Moves bytes between an SSH shell channel and a `TerminalStream`.
//!
//! Reading and writing run on separate tasks. A write waits whenever the
//! server's receive window is full, and the server only reopens it after
//! russh has read what came before; russh's reader stops when its channel
//! buffer is full. One task doing both would wait on itself after a paste
//! larger than the window into a program that echoes it.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use russh::client::Msg;
use russh::{Channel, ChannelMsg, ChannelReadHalf, ChannelWriteHalf, Sig};
use tauminus_app::ports::{
    ExecChannelStream, ExecCloseState, ExecEvent, InputDelivery, TerminalEvent, TerminalInput,
    TerminalStream, Terminator,
};
use tauminus_charset::Transcoder;
use tauminus_domain::Encoding;
use tokio::sync::{Notify, mpsc, watch};
use tracing::debug;

use crate::connection::Connection;

/// Output chunks queued toward the session pump before the bridge stops
/// reading the channel. russh then stops reading the socket, and TCP flow
/// control slows the server.
const EVENT_QUEUE: usize = 4;
const INPUT_QUEUE: usize = 64;
const CLOSE_DEADLINE: Duration = Duration::from_secs(1);

/// Starts the bridge. It holds `connection` until the shell ends; the
/// connection closes when nothing else holds it either.
pub(crate) fn spawn(
    channel: Channel<Msg>,
    connection: Arc<Connection>,
    encoding: Encoding,
    include_extended_data: bool,
) -> TerminalStream {
    start_bridge(
        channel,
        connection,
        encoding,
        include_extended_data,
        Vec::new(),
    )
}

pub(crate) fn spawn_shell(
    channel: Channel<Msg>,
    connection: Arc<Connection>,
    encoding: Encoding,
    initial: Vec<u8>,
) -> TerminalStream {
    start_bridge(channel, connection, encoding, true, initial)
}

fn start_bridge(
    channel: Channel<Msg>,
    connection: Arc<Connection>,
    encoding: Encoding,
    include_extended_data: bool,
    initial: Vec<u8>,
) -> TerminalStream {
    let (events_tx, events_rx) = mpsc::channel(EVENT_QUEUE);
    let (input_tx, input_rx) = mpsc::channel(INPUT_QUEUE);
    let close = Arc::new(Notify::new());
    tokio::spawn(run(
        channel,
        connection,
        input_rx,
        events_tx,
        Arc::clone(&close),
        encoding,
        (include_extended_data, initial),
    ));
    TerminalStream {
        input: input_tx,
        events: events_rx,
        terminator: Box::new(SshTerminator(close)),
    }
}

/// An exec channel carries raw bytes, with stderr arriving as extended data.
pub(crate) fn spawn_exec(
    channel: Channel<Msg>,
    connection: Arc<Connection>,
    stdin: Option<Vec<u8>>,
    atomic_stdin: bool,
) -> ExecChannelStream {
    let (tx, events) = mpsc::channel(EVENT_QUEUE);
    let (closed_tx, closed) = watch::channel(ExecCloseState::Open);
    let close = Arc::new(Notify::new());
    let closing = Arc::clone(&close);
    tokio::spawn(async move {
        let _connection = connection;
        run_exec(channel, stdin, atomic_stdin, tx, closing, closed_tx).await;
    });
    ExecChannelStream {
        events,
        closed,
        terminator: Box::new(SshTerminator(close)),
    }
}

async fn run_exec(
    channel: Channel<Msg>,
    stdin: Option<Vec<u8>>,
    atomic_stdin: bool,
    events: mpsc::Sender<ExecEvent>,
    close: Arc<Notify>,
    closed: watch::Sender<ExecCloseState>,
) {
    // The remote wrapper admits only a complete payload with its marker.
    // EOF before the marker lets it clean up even if the peer ignores TERM.
    let may_end_incomplete_input = atomic_stdin || stdin.as_ref().is_none_or(Vec::is_empty);
    let (mut reader, writer) = channel.split();
    let writer = Arc::new(writer);
    let input = Arc::clone(&writer);
    let eof_sent = Arc::new(AtomicBool::new(false));
    let writing_eof = Arc::clone(&eof_sent);
    let admitting = Arc::new(AtomicBool::new(false));
    let writing_marker = Arc::clone(&admitting);
    let writing = tokio::spawn(async move {
        if let Some(bytes) = stdin {
            if !bytes.is_empty() && input.data_bytes(bytes).await.is_err() {
                return;
            }
            if atomic_stdin {
                // Cancellation can interrupt the enqueue after it sent the marker.
                writing_marker.store(true, Ordering::Release);
                if input.data_bytes(b"1".to_vec()).await.is_err() {
                    return;
                }
            }
        }
        if input.eof().await.is_ok() {
            writing_eof.store(true, Ordering::Release);
        }
    });
    let mut peer_closed = false;
    let last = tokio::select! {
        biased;
        () = close.notified() => None,
        last = read_exec_events(&mut reader, &events, &mut peer_closed) => last,
    };
    let interrupted = last.is_none();
    writing.abort();
    let _ = writing.await;
    let admitted = admitting.load(Ordering::Acquire);
    let peer_state = if admitted {
        ExecCloseState::PeerClosedAfterInput
    } else {
        ExecCloseState::PeerClosed
    };
    closed.send_replace(ExecCloseState::CloseRequested);
    if let Some(last) = last {
        tokio::select! {
            () = close.notified() => (),
            _ = events.send(last) => (),
        }
    }
    drop(events);
    // russh 0.65 removes a locally closed channel from its protocol table
    // immediately, so its reader cannot observe the reply to that CLOSE.
    // Request termination without removing the channel, then wait for the
    // peer to close it. russh acknowledges a peer-initiated CLOSE itself.
    if peer_closed {
        closed.send_replace(peer_state);
        return;
    }
    let drain = drain_to_peer_close(&mut reader);
    tokio::pin!(drain);
    if interrupted {
        let send_eof = may_end_incomplete_input && !admitted && !eof_sent.load(Ordering::Acquire);
        let terminate = tokio::time::timeout(CLOSE_DEADLINE, async {
            writer.signal(Sig::TERM).await?;
            if send_eof {
                writer.eof().await?;
            }
            Ok::<_, russh::Error>(())
        });
        let sent = tokio::select! {
            () = &mut drain => {
                closed.send_replace(peer_state);
                return;
            }
            sent = terminate => matches!(sent, Ok(Ok(()))),
        };
        if !sent {
            closed.send_replace(ExecCloseState::Unresolved);
        }
    }
    if tokio::time::timeout(CLOSE_DEADLINE, &mut drain)
        .await
        .is_err()
    {
        closed.send_replace(ExecCloseState::Unresolved);
        drain.await;
    }
    closed.send_replace(peer_state);
}

async fn read_exec_events(
    reader: &mut ChannelReadHalf,
    events: &mpsc::Sender<ExecEvent>,
    peer_closed: &mut bool,
) -> Option<ExecEvent> {
    let mut exit = None;
    let mut eof = false;
    while let Some(message) = reader.wait().await {
        let event = match message {
            ChannelMsg::Data { data } => ExecEvent::Stdout(data.to_vec()),
            ChannelMsg::ExtendedData { data, ext: 1 } => ExecEvent::Stderr(data.to_vec()),
            ChannelMsg::ExitStatus { exit_status } => {
                exit = Some(ExecEvent::Exited {
                    code: Some(exit_status),
                });
                if eof {
                    return exit;
                }
                continue;
            }
            ChannelMsg::ExitSignal { .. } => {
                exit = Some(ExecEvent::Exited { code: None });
                if eof {
                    return exit;
                }
                continue;
            }
            ChannelMsg::Eof => {
                eof = true;
                if exit.is_some() {
                    return exit;
                }
                continue;
            }
            ChannelMsg::Failure => return Some(ExecEvent::Rejected),
            ChannelMsg::Close => {
                *peer_closed = true;
                return exit.or(Some(ExecEvent::Lost));
            }
            _ => continue,
        };
        events.send(event).await.ok()?;
    }
    *peer_closed = true;
    exit.or(Some(ExecEvent::Lost))
}

async fn drain_to_peer_close(reader: &mut ChannelReadHalf) {
    while let Some(message) = reader.wait().await {
        if matches!(message, ChannelMsg::Close) {
            break;
        }
    }
}

/// Closes the channel, and the connection unless something else holds it. A
/// network peer cannot ignore a closed channel, so `kill` is the same as
/// `terminate`.
struct SshTerminator(Arc<Notify>);

impl Terminator for SshTerminator {
    fn terminate(&self) {
        self.0.notify_one();
    }
}

impl Drop for SshTerminator {
    fn drop(&mut self) {
        self.terminate();
    }
}

async fn run(
    channel: Channel<Msg>,
    connection: Arc<Connection>,
    input: mpsc::Receiver<TerminalInput>,
    events: mpsc::Sender<TerminalEvent>,
    close: Arc<Notify>,
    encoding: Encoding,
    (include_extended_data, initial): (bool, Vec<u8>),
) {
    let (mut reader, writer) = channel.split();
    let writer = Arc::new(writer);
    // Each direction keeps its own: output's decoder holds a character
    // split across chunks.
    let mut output = Transcoder::new(encoding);
    if !initial.is_empty() {
        let _ = events
            .send(TerminalEvent::Output(output.decode(&initial, false)))
            .await;
    }
    let writing = tokio::spawn(forward_input(
        Arc::clone(&writer),
        input,
        Transcoder::new(encoding),
    ));
    let mut code: Option<u32> = None;
    // The server reported the exit status or a signal. Only this is a confirmed
    // remote exit; the close or end-of-file that follows one keeps it.
    let mut remote_exit = false;
    // The channel ended by a close, from this side or the server's: anything
    // else that ends the channel is the connection going away.
    let mut ended = false;
    // Output goes out in the order it arrived; while the pump has no room,
    // the channel is not read, but a terminate still gets through.
    loop {
        let message = tokio::select! {
            biased;
            () = close.notified() => {
                debug!("closing ssh session");
                ended = true;
                break;
            }
            message = reader.wait() => message,
        };
        match message {
            Some(ChannelMsg::ExtendedData { .. }) if !include_extended_data => {}
            Some(ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. }) => {
                tokio::select! {
                    biased;
                    () = close.notified() => {
                        ended = true;
                        break;
                    }
                    sent = events.send(TerminalEvent::Output(output.decode(&data, false))) => {
                        if sent.is_err() {
                            break;
                        }
                    }
                }
            }
            Some(ChannelMsg::ExitStatus { exit_status }) => {
                code = Some(exit_status);
                remote_exit = true;
                ended = true;
            }
            Some(ChannelMsg::ExitSignal { .. }) => {
                code = None;
                remote_exit = true;
                ended = true;
            }
            Some(ChannelMsg::Close) => {
                ended = true;
                break;
            }
            None => break,
            Some(_) => {}
        }
    }
    writing.abort();
    // A link that only seems dead still gets the close, but a dead one
    // is not waited on.
    let _ = tokio::time::timeout(CLOSE_DEADLINE, writer.close()).await;
    drop(connection);
    // A character cut off by the end shows as a replacement, not nothing.
    let rest = output.decode(&[], true);
    if !rest.is_empty() {
        let _ = events.send(TerminalEvent::Output(rest)).await;
    }
    let last = if remote_exit {
        TerminalEvent::Exited { code }
    } else if ended {
        // A local close or a close with no report: the program may still run.
        TerminalEvent::Closed
    } else {
        debug!("ssh connection lost");
        TerminalEvent::Lost
    };
    let _ = events.send(last).await;
}

async fn forward_input(
    writer: Arc<ChannelWriteHalf<Msg>>,
    mut input: mpsc::Receiver<TerminalInput>,
    codec: Transcoder,
) {
    while let Some(message) = input.recv().await {
        let (message, delivery) = message.split_delivery();
        let whole = matches!(message, TerminalInput::ControlLine(_));
        let bytes = match message {
            TerminalInput::Text(text) => codec.encode(&text),
            TerminalInput::Secret(secret) | TerminalInput::ControlLine(secret) => {
                codec.encode(&secret)
            }
            TerminalInput::Data(bytes) => bytes,
            TerminalInput::SecretBytes(bytes) => bytes.to_vec(),
            TerminalInput::Resize(size) => {
                if writer
                    .window_change(u32::from(size.cols()), u32::from(size.rows()), 0, 0)
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
            TerminalInput::Pending(..) => unreachable!("delivery split above"),
        };
        if let Some(delivery) = delivery.as_ref().filter(|d| d.is_conditional()) {
            match hand_off(writer.as_ref(), delivery, &bytes, whole).await {
                Handed::Sent | Handed::Refused => {}
                Handed::Broken => break,
            }
        } else if writer.data_bytes(bytes).await.is_err() {
            break;
        }
    }
}

/// The three calls a conditional handoff makes on the channel.
trait Link {
    /// The largest data packet the channel sends.
    fn packet(&self) -> usize;
    /// Queue `bytes` as one packet now, or queue nothing and spend no
    /// window; `WouldBlock` when the channel cannot take it now.
    fn try_send(&self, bytes: Vec<u8>) -> Result<(), russh::Error>;
    fn send(&self, bytes: Vec<u8>) -> impl Future<Output = Result<(), russh::Error>> + Send;
}

impl Link for ChannelWriteHalf<Msg> {
    fn packet(&self) -> usize {
        self.max_packet_size()
    }

    fn try_send(&self, bytes: Vec<u8>) -> Result<(), russh::Error> {
        self.try_data_bytes(bytes)
    }

    fn send(&self, bytes: Vec<u8>) -> impl Future<Output = Result<(), russh::Error>> + Send {
        self.data_bytes(bytes)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Handed {
    Sent,
    Refused,
    Broken,
}

/// Bytes up to and including the first line break, or all of them: a shell
/// line ends at CR, a tmux control line at LF.
fn first_line(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .position(|b| matches!(b, b'\r' | b'\n'))
        .map_or(bytes.len(), |end| end + 1)
}

/// The bytes a conditional write must hand to the channel in one packet at
/// its decision, or `None` if no packet of `packet` bytes can hold them. A
/// tmux control line (`whole`) goes whole. Ordinary input goes as its first
/// line, or as one full packet of a line longer than that; the packets
/// after it follow on the same decision.
fn first_packet(bytes: &[u8], whole: bool, packet: usize) -> Option<usize> {
    let line = first_line(bytes);
    if packet == 0 || (whole && line > packet) {
        None
    } else {
        Some(line.min(packet))
    }
}

fn would_block(error: &russh::Error) -> bool {
    matches!(error, russh::Error::IO(e) if e.kind() == std::io::ErrorKind::WouldBlock)
}

/// Hand a conditional write to the channel. Its [`first_packet`] is queued
/// inside the decision, under the lock the decision holds: russh reserves a
/// place in the session queue, spends the window only with it in hand and
/// queues the packet, with no await in between. A full queue or a short
/// window is a busy refusal that spends no window and leaves nothing queued
/// to go out later, so no prefix of a line leaves on an old decision. The
/// rest of the write follows on the same decision.
async fn hand_off<L: Link>(
    link: &L,
    delivery: &InputDelivery,
    bytes: &[u8],
    whole: bool,
) -> Handed {
    use std::task::Poll;
    if bytes.is_empty() {
        delivery.begin();
        return Handed::Sent;
    }
    let first = match delivery.first_frame() {
        Some(len) => (len > 0 && len <= link.packet() && len <= bytes.len()).then_some(len),
        None => first_packet(bytes, whole, link.packet()),
    };
    let Some(first) = first else {
        let _ = delivery.poll_start(|| Poll::Ready(()), |()| false);
        return Handed::Refused;
    };
    let head = bytes[..first].to_vec();
    let started = delivery.poll_start(
        || match link.try_send(head) {
            Err(error) if would_block(&error) => Poll::Pending,
            queued => Poll::Ready(queued),
        },
        Result::is_ok,
    );
    match started {
        Poll::Ready(Some(Ok(()))) => {}
        Poll::Ready(Some(Err(_))) => return Handed::Broken,
        // The check refused, or the channel was busy; either is answered.
        Poll::Ready(None) | Poll::Pending => return Handed::Refused,
    }
    if first < bytes.len() && link.send(bytes[first..].to_vec()).await.is_err() {
        return Handed::Broken;
    }
    Handed::Sent
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh::keys::{Algorithm, PrivateKey, PublicKeyOrCertificate};
    use russh::{ChannelId, client, server};
    use std::future::{Future, ready};

    struct Client;

    impl client::Handler for Client {
        type Error = russh::Error;

        fn check_server_key(
            &mut self,
            _: &PublicKeyOrCertificate,
        ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
            ready(Ok(true))
        }
    }

    #[derive(Default)]
    struct Server(Vec<u8>);

    impl server::Handler for Server {
        type Error = russh::Error;

        fn auth_none(
            &mut self,
            _: &str,
        ) -> impl Future<Output = Result<server::Auth, Self::Error>> + Send {
            ready(Ok(server::Auth::Accept))
        }

        async fn channel_open_session(
            &mut self,
            _: Channel<server::Msg>,
            reply: server::ChannelOpenHandle,
            _: &mut server::Session,
        ) -> Result<(), Self::Error> {
            reply.accept().await;
            Ok(())
        }

        fn exec_request(
            &mut self,
            channel: ChannelId,
            command: &[u8],
            session: &mut server::Session,
        ) -> impl Future<Output = Result<(), Self::Error>> + Send {
            let result = match command {
                b"rejected" => session
                    .channel_failure(channel)
                    .and_then(|()| session.close(channel)),
                b"stall peer" => session
                    .channel_success(channel)
                    .and_then(|()| session.data(channel, b"waiting".as_slice())),
                b"close without status" => session.close(channel),
                b"backpressure" => session.channel_success(channel).and_then(|()| {
                    for _ in 0..EVENT_QUEUE * 4 {
                        session.data(channel, vec![b'x'; 8192])?;
                    }
                    Ok(())
                }),
                _ => session.channel_success(channel),
            };
            if command == b"stall peer" {
                self.0 = b"stalled".to_vec();
            }
            ready(result)
        }

        fn data(
            &mut self,
            _: ChannelId,
            bytes: &[u8],
            _: &mut server::Session,
        ) -> impl Future<Output = Result<(), Self::Error>> + Send {
            self.0.extend_from_slice(bytes);
            ready(Ok(()))
        }

        async fn channel_eof(
            &mut self,
            channel: ChannelId,
            session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            if self.0 == b"stalled" {
                tokio::time::sleep(CLOSE_DEADLINE + Duration::from_millis(400)).await;
            } else if self.0 == b"batch1" {
                // The peer has accepted all bytes but has not confirmed exit.
                session.data(channel, b"buffered".as_slice())?;
                return Ok(());
            }
            session
                .exit_status_request(channel, 7)
                .and_then(|()| session.data(channel, std::mem::take(&mut self.0)))
                .and_then(|()| session.extended_data(channel, 1, b"separate stderr\0".as_slice()))
                .and_then(|()| session.eof(channel))
                .and_then(|()| session.close(channel))
        }

        fn signal(
            &mut self,
            channel: ChannelId,
            _: Sig,
            session: &mut server::Session,
        ) -> impl Future<Output = Result<(), Self::Error>> + Send {
            // This peer finishes its accepted command despite termination.
            ready(if self.0 == b"batch1" {
                session.close(channel)
            } else {
                Ok(())
            })
        }
    }

    async fn exec_test_channel() -> (client::Handle<Client>, Channel<Msg>) {
        let (left, right) = tokio::io::duplex(64 * 1024);
        let config = Arc::new(server::Config {
            keys: vec![PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap()],
            ..server::Config::default()
        });
        tokio::spawn(async move {
            let server = server::run_stream(config, right, Server::default())
                .await
                .unwrap();
            let _ = server.await;
        });
        let mut client = client::connect_stream(Arc::new(client::Config::default()), left, Client)
            .await
            .unwrap();
        assert!(client.authenticate_none("test").await.unwrap().success());
        let channel = client.channel_open_session().await.unwrap();
        (client, channel)
    }

    #[tokio::test]
    async fn exec_stream_sends_raw_stdin_before_eof_and_separates_extended_data() {
        let (_client, channel) = exec_test_channel().await;
        channel.exec(true, "echo input after eof").await.unwrap();

        let input = b"message\n\xff\0";
        let (tx, mut rx) = mpsc::channel(4);
        let (closed_tx, mut closed) = watch::channel(ExecCloseState::Open);
        tokio::spawn(run_exec(
            channel,
            Some(input.to_vec()),
            false,
            tx,
            Arc::new(Notify::new()),
            closed_tx,
        ));
        let events = tokio::time::timeout(Duration::from_secs(5), async {
            let mut output = Vec::new();
            while let Some(event) = rx.recv().await {
                output.push(event);
            }
            output
        })
        .await
        .unwrap();
        closed
            .wait_for(|state| *state == ExecCloseState::PeerClosed)
            .await
            .unwrap();
        assert_eq!(
            events,
            [
                ExecEvent::Stdout(input.to_vec()),
                ExecEvent::Stderr(b"separate stderr\0".to_vec()),
                ExecEvent::Exited { code: Some(7) },
            ]
        );
    }
    #[tokio::test]
    async fn exec_rejection_and_close_without_exit_status_are_distinct() {
        for (command, expected) in [
            ("rejected", ExecEvent::Rejected),
            ("close without status", ExecEvent::Lost),
        ] {
            let (_client, channel) = exec_test_channel().await;
            channel.exec(true, command).await.unwrap();
            let (tx, mut rx) = mpsc::channel(1);
            let (closed_tx, mut closed) = watch::channel(ExecCloseState::Open);
            tokio::spawn(run_exec(
                channel,
                None,
                false,
                tx,
                Arc::new(Notify::new()),
                closed_tx,
            ));
            let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap();
            assert_eq!(event, Some(expected));
            closed
                .wait_for(|state| *state == ExecCloseState::PeerClosed)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn exec_close_remains_unresolved_until_a_stalled_peer_can_reply() {
        let (client, channel) = exec_test_channel().await;
        channel.exec(true, "stall peer").await.unwrap();
        let (tx, mut rx) = mpsc::channel(4);
        let (closed_tx, mut closed) = watch::channel(ExecCloseState::Open);
        let cancel = Arc::new(Notify::new());
        tokio::spawn(run_exec(
            channel,
            None,
            false,
            tx,
            Arc::clone(&cancel),
            closed_tx,
        ));
        assert!(matches!(rx.recv().await, Some(ExecEvent::Stdout(_))));
        cancel.notify_one();
        let _client = client;
        for expected in [
            ExecCloseState::CloseRequested,
            ExecCloseState::Unresolved,
            ExecCloseState::PeerClosed,
        ] {
            tokio::time::timeout(
                Duration::from_secs(5),
                closed.wait_for(|state| *state == expected),
            )
            .await
            .unwrap()
            .unwrap();
        }
    }

    #[tokio::test]
    async fn atomic_exec_close_after_full_delivery_reports_possible_admission() {
        let (_client, channel) = exec_test_channel().await;
        channel.exec(true, "atomic").await.unwrap();
        let (tx, mut rx) = mpsc::channel(4);
        let (closed_tx, mut closed) = watch::channel(ExecCloseState::Open);
        let cancel = Arc::new(Notify::new());
        tokio::spawn(run_exec(
            channel,
            Some(b"batch".to_vec()),
            true,
            tx,
            Arc::clone(&cancel),
            closed_tx,
        ));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap(),
            Some(ExecEvent::Stdout(b"buffered".to_vec())),
        );
        cancel.notify_one();
        let state = tokio::time::timeout(
            Duration::from_secs(5),
            closed.wait_for(|state| state.is_peer_closed()),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(*state, ExecCloseState::PeerClosedAfterInput);
    }

    #[tokio::test]
    async fn exec_bridge_signals_close_when_cancelled_with_a_full_output_queue() {
        let (_client, channel) = exec_test_channel().await;
        channel.exec(true, "backpressure").await.unwrap();
        let (tx, rx) = mpsc::channel(1);
        let (closed_tx, mut closed) = watch::channel(ExecCloseState::Open);
        let cancel = Arc::new(Notify::new());
        tokio::spawn(run_exec(
            channel,
            None,
            false,
            tx,
            Arc::clone(&cancel),
            closed_tx,
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            while rx.is_empty() {
                tokio::task::yield_now().await;
            }
            cancel.notify_one();
            closed
                .wait_for(|state| *state == ExecCloseState::PeerClosed)
                .await
                .unwrap();
        })
        .await
        .unwrap();
    }

    /// The packet limit of the fake channel, russh's default.
    const PACKET: usize = 32_768;

    /// A channel as the patched russh keeps one. `try_send` takes a place
    /// in the session queue and then the window, or neither. `send` takes
    /// window first, then waits for a place in the queue. Queued packets
    /// are recorded.
    struct FakeLink {
        window: std::sync::atomic::AtomicUsize,
        queue: tokio::sync::Semaphore,
        fail: AtomicBool,
        sent: std::sync::Mutex<Vec<Vec<u8>>>,
    }

    impl FakeLink {
        fn with_room(window: usize) -> Self {
            let link = Self::with_full_queue(window);
            link.drain();
            link
        }

        /// The session queue is full until [`Self::drain`].
        fn with_full_queue(window: usize) -> Self {
            Self {
                window: window.into(),
                queue: tokio::sync::Semaphore::new(0),
                fail: AtomicBool::new(false),
                sent: std::sync::Mutex::default(),
            }
        }

        fn drain(&self) {
            self.queue.add_permits(64);
        }

        fn window(&self) -> usize {
            self.window.load(Ordering::SeqCst)
        }

        fn sent(&self) -> Vec<Vec<u8>> {
            self.sent.lock().unwrap().clone()
        }
    }

    impl Link for FakeLink {
        fn packet(&self) -> usize {
            PACKET
        }

        fn try_send(&self, bytes: Vec<u8>) -> Result<(), russh::Error> {
            let would_block = || russh::Error::IO(std::io::ErrorKind::WouldBlock.into());
            if self.fail.load(Ordering::SeqCst) {
                return Err(russh::Error::SendError);
            }
            assert!(bytes.len() <= PACKET, "one packet at most");
            let slot = self.queue.try_acquire().map_err(|_| would_block())?;
            if self.window() < bytes.len() {
                return Err(would_block());
            }
            slot.forget();
            self.window.fetch_sub(bytes.len(), Ordering::SeqCst);
            self.sent.lock().unwrap().push(bytes);
            Ok(())
        }

        async fn send(&self, bytes: Vec<u8>) -> Result<(), russh::Error> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(russh::Error::SendError);
            }
            let taken = bytes.len().min(self.window());
            self.window.fetch_sub(taken, Ordering::SeqCst);
            self.queue.acquire().await.expect("open").forget();
            self.sent.lock().unwrap().push(bytes);
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_conditional_viewer_frame_cannot_admit_just_its_binary_header() {
        use tauminus_app::ports::TestOutcome;
        // A length byte can itself be LF. The remote viewer needs the
        // entire frame before any key reaches the program.
        let frame = b"\x03\0\0\0\0\x0a\0\0\0abcdefghij";
        let link = FakeLink::with_room(9);
        let (decision, result) = InputDelivery::for_test(false, || true);
        let decision = decision.with_first_frame(frame.len());
        assert_eq!(
            hand_off(&link, &decision, frame, false).await,
            Handed::Refused
        );
        assert_eq!(result.recv().unwrap(), TestOutcome::Busy);
        assert_eq!(link.sent(), Vec::<Vec<u8>>::new());
    }

    #[tokio::test(start_paused = true)]
    async fn a_line_wider_than_the_window_sends_no_prefix_and_is_busy() {
        use tauminus_app::ports::TestOutcome;
        let link = FakeLink::with_room(1);
        let (delivery, outcome) = InputDelivery::for_test(false, || true);
        let started = tokio::time::Instant::now();
        let handed = hand_off(&link, &delivery, b"ls\r", false).await;
        assert_eq!(handed, Handed::Refused);
        assert_eq!(started.elapsed(), Duration::ZERO, "never waits");
        assert_eq!(link.sent(), Vec::<Vec<u8>>::new());
        assert_eq!(link.window(), 1, "a refusal spends no window");
        assert_eq!(outcome.try_recv(), Ok(TestOutcome::Busy));
    }

    #[tokio::test(start_paused = true)]
    async fn a_prompt_change_while_only_a_prefix_fits_sends_nothing() {
        use tauminus_app::ports::TestOutcome;
        // A guarded tmux line with room for its first four bytes: nothing
        // leaves, and once the window opens the prompt has changed, so the
        // retry is refused before any byte.
        let command = b"send-keys -t %1 -H 79 0d\n";
        let link = FakeLink::with_room(4);
        let (delivery, outcome) = InputDelivery::for_test(false, || true);
        assert_eq!(
            hand_off(&link, &delivery, command, true).await,
            Handed::Refused
        );
        assert_eq!(outcome.try_recv(), Ok(TestOutcome::Busy));
        link.window.store(64, Ordering::SeqCst);
        let (retry, outcome) = InputDelivery::for_test(false, || false);
        assert_eq!(
            hand_off(&link, &retry, command, true).await,
            Handed::Refused
        );
        assert_eq!(outcome.try_recv(), Ok(TestOutcome::Refused));
        assert_eq!(link.sent(), Vec::<Vec<u8>>::new());
        assert_eq!(link.window(), 64);
    }

    #[tokio::test(start_paused = true)]
    async fn a_line_that_fits_goes_out_as_one_packet() {
        use tauminus_app::ports::TestOutcome;
        let link = FakeLink::with_room(64);
        let (delivery, outcome) = InputDelivery::for_test(false, || true);
        let handed = hand_off(&link, &delivery, b"echo hi\r", false).await;
        assert_eq!(handed, Handed::Sent);
        assert_eq!(link.sent(), vec![b"echo hi\r".to_vec()]);
        assert_eq!(outcome.try_recv(), Ok(TestOutcome::Sent));
        drop(delivery);
        assert!(outcome.try_recv().is_err(), "reported once");
    }

    #[tokio::test(start_paused = true)]
    async fn the_rest_follows_once_the_first_line_went_out() {
        let link = FakeLink::with_room(3);
        let (delivery, _outcome) = InputDelivery::for_test(false, || true);
        let handed = hand_off(&link, &delivery, b"ls\rpwd\r", false).await;
        assert_eq!(handed, Handed::Sent);
        assert_eq!(link.sent(), vec![b"ls\r".to_vec(), b"pwd\r".to_vec()]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_interrupt_leaves_the_window_for_the_next_key() {
        use tauminus_app::ports::TestOutcome;
        // One byte of window and a full session queue: the refusal makes no
        // russh call, so the byte is still there for the key typed next.
        let link = FakeLink::with_full_queue(1);
        let (delivery, outcome) = InputDelivery::for_test(true, || false);
        assert_eq!(
            hand_off(&link, &delivery, b"\x03", false).await,
            Handed::Refused
        );
        assert_eq!(outcome.try_recv(), Ok(TestOutcome::Refused));
        assert_eq!(link.window(), 1);
        link.drain();
        link.send(b"q".to_vec()).await.unwrap();
        assert_eq!(link.sent(), vec![b"q".to_vec()]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_interrupt_behind_a_full_queue_is_busy_and_never_sent_late() {
        use tauminus_app::ports::TestOutcome;
        // The gate allows it, but the session queue has no place: nothing is
        // queued, no window is spent, and draining the queue later sends
        // nothing. The manual key typed next still has its byte of window.
        let link = FakeLink::with_full_queue(1);
        let (delivery, outcome) = InputDelivery::for_test(true, || true);
        let started = tokio::time::Instant::now();
        assert_eq!(
            hand_off(&link, &delivery, b"\x03", false).await,
            Handed::Refused
        );
        assert_eq!(started.elapsed(), Duration::ZERO, "never waits");
        assert_eq!(outcome.try_recv(), Ok(TestOutcome::Busy));
        assert_eq!(link.window(), 1, "a busy write spends no window");
        drop(delivery);
        link.drain();
        tokio::task::yield_now().await;
        assert_eq!(link.sent(), Vec::<Vec<u8>>::new(), "nothing left queued");
        assert!(
            !outcome.try_iter().any(|seen| seen == TestOutcome::Sent),
            "never reported sent"
        );
        link.send(b"q".to_vec()).await.unwrap();
        assert_eq!(link.sent(), vec![b"q".to_vec()]);
        assert_eq!(link.window(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_confirmed_control_line_behind_a_full_queue_is_never_sent_to_a_later_prompt() {
        use tauminus_app::ports::TestOutcome;
        // A tmux answer the user confirmed meets a full session queue. It is
        // busy at once; by the time the queue drains the prompt has moved
        // on, so the retry is refused and the answer never leaves.
        let command = b"send-keys -t %1 -H 79 0d\n";
        let link = FakeLink::with_full_queue(64);
        let (delivery, outcome) = InputDelivery::for_test(false, || true);
        assert_eq!(
            hand_off(&link, &delivery, command, true).await,
            Handed::Refused
        );
        assert_eq!(outcome.try_recv(), Ok(TestOutcome::Busy));
        drop(delivery);
        link.drain();
        tokio::task::yield_now().await;
        assert!(!outcome.try_iter().any(|seen| seen == TestOutcome::Sent));
        let (retry, outcome) = InputDelivery::for_test(false, || false);
        assert_eq!(
            hand_off(&link, &retry, command, true).await,
            Handed::Refused
        );
        assert_eq!(outcome.try_recv(), Ok(TestOutcome::Refused));
        assert_eq!(link.sent(), Vec::<Vec<u8>>::new());
        assert_eq!(link.window(), 64);
    }

    #[tokio::test(start_paused = true)]
    async fn a_control_line_longer_than_any_packet_is_refused_as_failed() {
        use tauminus_app::ports::TestOutcome;
        let link = FakeLink::with_room(usize::MAX);
        let (delivery, outcome) = InputDelivery::for_test(false, || true);
        let long = vec![b'a'; PACKET + 1];
        assert_eq!(
            hand_off(&link, &delivery, &long, true).await,
            Handed::Refused
        );
        assert_eq!(outcome.try_recv(), Ok(TestOutcome::Failed));
        assert_eq!(link.sent(), Vec::<Vec<u8>>::new());
    }

    #[tokio::test(start_paused = true)]
    async fn a_snippet_line_longer_than_a_packet_goes_out_in_packets() {
        use tauminus_app::ports::TestOutcome;
        // A 40 KiB one-line snippet on a direct shell: one full packet on
        // the decision, the rest after it.
        let mut snippet = vec![b'a'; 40 * 1024];
        snippet.push(b'\r');
        let link = FakeLink::with_room(64 * 1024);
        let (delivery, outcome) = InputDelivery::for_test(false, || true);
        assert_eq!(
            hand_off(&link, &delivery, &snippet, false).await,
            Handed::Sent
        );
        let sent = link.sent();
        assert_eq!(sent[0].len(), PACKET);
        assert_eq!(sent.concat(), snippet);
        assert_eq!(outcome.try_recv(), Ok(TestOutcome::Sent));
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_snippet_line_waits_for_a_full_packet_of_window() {
        use tauminus_app::ports::TestOutcome;
        let link = FakeLink::with_room(PACKET - 1);
        let (delivery, outcome) = InputDelivery::for_test(false, || true);
        let long = vec![b'a'; PACKET + 1];
        assert_eq!(
            hand_off(&link, &delivery, &long, false).await,
            Handed::Refused
        );
        assert_eq!(outcome.try_recv(), Ok(TestOutcome::Busy));
        assert_eq!(link.sent(), Vec::<Vec<u8>>::new());
        assert_eq!(link.window(), PACKET - 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_first_send_reports_the_target_failed() {
        use tauminus_app::ports::TestOutcome;
        let link = FakeLink::with_room(64);
        link.fail.store(true, Ordering::SeqCst);
        let (delivery, outcome) = InputDelivery::for_test(false, || true);
        let handed = hand_off(&link, &delivery, b"ls\r", false).await;
        assert_eq!(handed, Handed::Broken);
        drop(delivery);
        assert_eq!(outcome.try_recv(), Ok(TestOutcome::Failed));
        assert!(outcome.try_recv().is_err(), "reported once");
    }

    #[tokio::test]
    async fn a_conditional_write_goes_through_a_russh_channel() {
        use tauminus_app::ports::TestOutcome;
        let (_client, channel) = exec_test_channel().await;
        channel.exec(true, "echo").await.unwrap();
        let (mut reader, writer) = channel.split();
        assert!(writer.packet() > 0);
        let (delivery, outcome) = InputDelivery::for_test(false, || true);
        assert_eq!(
            hand_off(&writer, &delivery, b"ls\rpwd\r", false).await,
            Handed::Sent
        );
        assert_eq!(outcome.try_recv(), Ok(TestOutcome::Sent));
        writer.eof().await.unwrap();
        // The test server sends back what it received once input ends.
        let echoed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match reader.wait().await {
                    Some(ChannelMsg::Data { data }) => break data.to_vec(),
                    Some(_) => {}
                    None => panic!("closed before the echo"),
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(echoed, b"ls\rpwd\r");
    }

    #[test]
    fn a_channel_with_no_packet_takes_no_conditional_write() {
        assert_eq!(first_packet(b"ls\r", false, 0), None);
        assert_eq!(first_packet(b"ls\rpwd\r", false, 64), Some(3));
        assert_eq!(first_packet(b"abcdef", false, 4), Some(4));
        assert_eq!(first_packet(b"abcdef\n", true, 4), None);
    }
}
