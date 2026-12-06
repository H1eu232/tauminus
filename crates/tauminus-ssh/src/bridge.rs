// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Moves bytes between an SSH shell channel and a `TerminalStream`.
//!
//! Reading and writing run on separate tasks. A write waits whenever the
//! server's receive window is full, and the server only reopens it after
//! russh has read what came before; russh's reader stops when its channel
//! buffer is full. One task doing both would wait on itself after a paste
//! larger than the window into a program that echoes it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use russh::client::Msg;
use russh::{Channel, ChannelMsg, ChannelReadHalf, ChannelWriteHalf, Sig};
use tauminus_app::ports::{
    ExecChannelStream, ExecCloseState, ExecEvent, TerminalEvent, TerminalInput, TerminalStream,
    Terminator,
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
        let sent = match message {
            TerminalInput::Text(text) => writer.data_bytes(codec.encode(&text)).await,
            TerminalInput::Secret(secret) => writer.data_bytes(codec.encode(&secret)).await,
            TerminalInput::Data(bytes) => writer.data_bytes(bytes).await,
            TerminalInput::Resize(size) => {
                writer
                    .window_change(u32::from(size.cols()), u32::from(size.rows()), 0, 0)
                    .await
            }
        };
        if sent.is_err() {
            break;
        }
    }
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
}
