// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A copy from one server to another, through this machine (spec 13.1-R2).
//!
//! A reader on the source feeds a writer on the destination. Nothing goes
//! to disk here: the bytes live in memory from the moment a read returns
//! until the write that carries them is acknowledged, and a byte budget of
//! [`BUDGET`] (8 MiB) bounds what is in memory at once. A read takes its
//! length from the budget before it is sent and the write that carries it
//! gives it back when the destination acknowledges it, so a slow
//! destination stops the reads instead of growing a queue.
//!
//! The destination writes a part file beside the target, with a record in
//! the local state folder: a copy that stops resumes from the end of the
//! prefix that was acknowledged in order, after the last
//! [`tauminus_domain::TAIL_CHECK`] bytes match on both servers.
//!
//! Complexity: n bytes in chunks of c take ceil(n / c) reads and as many
//! writes, each O(1) bookkeeping in the queues; no byte is copied, the
//! buffers move. Time is O(n / c) requests, bound by the slower link.
//! Memory is O([`BUDGET`]) whatever n is: at most [`MAX_REQUESTS`] reads and
//! as many writes are in flight, and together they hold at most the budget.
//! The budget counts the logical bytes of file data. Resident memory is a
//! small multiple of it: the allocator rounds buffers up, and the
//! transport holds packets of its own while a request is in flight.
//!
//! Limits, as for uploads: a checkpoint records the SFTP write
//! acknowledgement and no `fsync@openssh.com` is sent, so a crash of the
//! destination can lose data inside the acknowledged prefix beyond what
//! the tail check reads back. A source edited in place with the same size
//! within the same second as its opening time cannot be told from the
//! file that was opened (SFTP gives times in seconds).
//!
//! A pause or a cancel is taken at every step before the bytes move too:
//! the check of the destination, opening the source and opening the
//! destination (see the notes in `copy_within`).
//!
//! Once the bytes are all written, `finish` is not cancellable: it is a
//! few requests that set the mode and time and rename, and a cancel that
//! arrives meanwhile is seen after it, with the file fully in place.

use std::collections::VecDeque;
use std::sync::Arc;

use tauminus_domain::{remote_join, tail_start};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::JoinHandle;

use crate::ports::{
    CopyMeta, HostCopy, RemoteRead, RemoteWrite, SftpError, SftpPort, TransferProgress,
};

/// Most bytes of file data in memory at once, per copy.
pub const BUDGET: usize = 8 * 1024 * 1024;

/// Bytes between saves of the acknowledged prefix.
const SAVE_EVERY: u64 = 32 * 1024 * 1024;

/// Most reads, and most writes, in flight at once.
const MAX_REQUESTS: usize = 64;

/// A task that stops when it is dropped, so a cancelled copy leaves no
/// request running on a handle it is about to close.
struct Task<T>(JoinHandle<T>);

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Copies `job.from` on `from` to `job.to` on `to`. Returns the bytes moved
/// this time. A cancel (the sender dropped) stops it with
/// [`SftpError::Cancelled`] and leaves the part file for a resume or a
/// discard.
///
/// # Errors
/// Whatever either server or the check of the source after the copy says.
pub async fn copy(
    from: &dyn SftpPort,
    to: &dyn SftpPort,
    job: &HostCopy,
    progress: watch::Sender<TransferProgress>,
    cancel: watch::Receiver<()>,
) -> Result<u64, SftpError> {
    copy_within(
        from,
        to,
        job,
        progress,
        cancel,
        Arc::new(Semaphore::new(BUDGET)),
    )
    .await
}

/// [`copy`] with the byte budget given, so a test can see that every byte
/// of it comes back however the copy ends.
async fn copy_within(
    from: &dyn SftpPort,
    to: &dyn SftpPort,
    job: &HostCopy,
    progress: watch::Sender<TransferProgress>,
    mut cancel: watch::Receiver<()>,
    budget: Arc<Semaphore>,
) -> Result<u64, SftpError> {
    if job.from_host == job.to_host {
        let checked = tokio::select! {
            checked = same_file(from, to, job) => checked,
            _ = cancel.changed() => return Err(SftpError::Cancelled),
        };
        match checked {
            Ok(true) => return Err(SftpError::Exists(job.to.clone())),
            // A lost link is not a refusal: the queue tries again.
            Err(SftpError::Closed) => return Err(SftpError::Closed),
            // Replacing is what a copy onto itself would ruin, and nothing
            // else protects it: fail closed. Without replacing, an
            // existing target is refused when the copy opens it.
            Err(error) if job.overwrite => {
                return Err(SftpError::Server(format!(
                    "could not check that the destination is a different file ({error}); \
                     try again, or copy without replacing"
                )));
            }
            Ok(false) | Err(_) => {}
        }
    }
    // The opening steps are requests of up to 30 s each, and a pause or a
    // cancel must not wait for them. An open that loses the race is
    // dropped, and the adapter's guards close what it had opened and remove
    // the part file it had made. The reader is closed in the background.
    let reader = tokio::select! {
        reader = from.open_read(&job.from) => reader?,
        _ = cancel.changed() => return Err(SftpError::Cancelled),
    };
    let entry = reader.entry().clone();
    let opened = tokio::select! {
        writer = to.open_write(job, &entry) => Some(writer),
        _ = cancel.changed() => None,
    };
    let writer = match opened {
        Some(Ok(writer)) => writer,
        Some(Err(error)) => {
            reader.close().await;
            return Err(error);
        }
        None => {
            tokio::spawn(async move { reader.close().await });
            return Err(SftpError::Cancelled);
        }
    };
    let outcome = tokio::select! {
        outcome = run(&reader, &writer, &progress, &budget) => outcome,
        _ = cancel.changed() => Err(SftpError::Cancelled),
    };
    // Not cancellable: see the module notes.
    let outcome = match outcome {
        Ok(moved) => finish(from, &*reader, &*writer, &job.from)
            .await
            .map(|()| moved),
        Err(error) => Err(error),
    };
    reader.close().await;
    if outcome.is_err() {
        writer.abort(job.resume).await;
    }
    outcome
}

/// Whether the destination of `job` is its source on one saved host, as the
/// server resolves the paths (links and `..` included). A destination that
/// does not exist yet is its folder's real path and its name. `None` when
/// a path could not be resolved.
async fn same_file(
    from: &dyn SftpPort,
    to: &dyn SftpPort,
    job: &HostCopy,
) -> Result<bool, SftpError> {
    // The source is the file its path names: what that resolves to (a link
    // is followed) and the path itself, its folder resolved. A copy that
    // replaces the path replaces the link, so the destination is compared
    // with both.
    let referent = from.canonicalize(&job.from).await?;
    let (source_folder, source_name) = match job.from.trim_end_matches('/').rsplit_once('/') {
        Some(("", name)) => ("/", name),
        Some(split) => split,
        None => (".", job.from.as_str()),
    };
    let own_path = remote_join(&from.canonicalize(source_folder).await?, source_name);
    let (folder, name) = match job.to.rsplit_once('/') {
        Some(("", name)) => ("/", name),
        Some(split) => split,
        None => (".", job.to.as_str()),
    };
    let folder = to.canonicalize(folder).await?;
    let target = remote_join(&folder, name);
    Ok(target == referent || target == own_path)
}

/// The source must be the file that was copied, and the destination takes
/// the metadata both ends can keep.
async fn finish(
    from: &dyn SftpPort,
    reader: &dyn RemoteRead,
    writer: &dyn RemoteWrite,
    path: &str,
) -> Result<(), SftpError> {
    let entry = reader.entry();
    // By path, a file replaced by another; by handle, the open file edited.
    let named = from.stat(path).await?;
    let open = reader.fstat().await?;
    for after in [&named, &open] {
        if after.size != entry.size || after.modified != entry.modified {
            return Err(SftpError::Changed);
        }
    }
    writer
        .finish(CopyMeta {
            mode: entry.mode,
            modified: entry.modified,
        })
        .await
}

/// Checks a resume point, then moves `[offset, size)`.
async fn run(
    reader: &Arc<dyn RemoteRead>,
    writer: &Arc<dyn RemoteWrite>,
    progress: &watch::Sender<TransferProgress>,
    budget: &Arc<Semaphore>,
) -> Result<u64, SftpError> {
    let size = reader.entry().size;
    let mut offset = writer.offset();
    if offset > 0 {
        let from = tail_start(offset);
        let here = reader
            .read(from, u32::try_from(offset - from).unwrap_or(0))
            .await;
        let there = writer.tail(from, offset).await;
        if here.ok().as_ref() != there.as_ref() || there.is_none() {
            writer.restart().await?;
            offset = 0;
        }
    }
    progress.send_replace(TransferProgress {
        done: offset,
        total: size,
        resumed_from: offset,
    });
    pipe(reader, writer, offset, size, progress, budget).await
}

/// One read that came back: where, its bytes, and the budget it holds.
struct Chunk {
    at: u64,
    want: usize,
    data: Vec<u8>,
    held: OwnedSemaphorePermit,
}

type Read = Task<Result<Chunk, SftpError>>;
type Write = Task<Result<u64, SftpError>>;

/// Moves `[offset, size)`: reads in order, writes in order of issue,
/// acknowledgements taken oldest first so each one extends the prefix that
/// is known whole.
async fn pipe(
    reader: &Arc<dyn RemoteRead>,
    writer: &Arc<dyn RemoteWrite>,
    offset: u64,
    size: u64,
    progress: &watch::Sender<TransferProgress>,
    budget: &Arc<Semaphore>,
) -> Result<u64, SftpError> {
    // A chunk over the budget could never take its length from it.
    let chunk = u64::from(reader.chunk().min(writer.chunk()).max(1)).min(BUDGET as u64);
    let mut asking: VecDeque<Read> = VecDeque::new();
    let mut waiting: VecDeque<Chunk> = VecDeque::new();
    let mut sending: VecDeque<Write> = VecDeque::new();
    let mut next = offset;
    let mut done = offset;
    let mut saved = offset;
    loop {
        while next < size && asking.len() < MAX_REQUESTS {
            let len = (size - next).min(chunk);
            let Ok(held) =
                Arc::clone(budget).try_acquire_many_owned(u32::try_from(len).unwrap_or(u32::MAX))
            else {
                // The writes in flight give it back.
                break;
            };
            let (reader, at) = (Arc::clone(reader), next);
            let len = u32::try_from(len).unwrap_or(u32::MAX);
            asking.push_back(Task(tokio::spawn(async move {
                let data = reader.read(at, len).await?;
                Ok(Chunk {
                    at,
                    want: len as usize,
                    data,
                    held,
                })
            })));
            next += u64::from(len);
        }
        while sending.len() < MAX_REQUESTS
            && let Some(Chunk { at, data, held, .. }) = waiting.pop_front()
        {
            // In order of offset: `waiting` holds the reads as issued.
            writer.feed(at, &data);
            let writer = Arc::clone(writer);
            sending.push_back(Task(tokio::spawn(async move {
                let len = data.len() as u64;
                writer.write(at, data).await?;
                // Acknowledged: the bytes are gone and the budget is back.
                drop(held);
                Ok(len)
            })));
        }
        if asking.is_empty() && waiting.is_empty() && sending.is_empty() {
            return Ok(done - offset);
        }
        tokio::select! {
            read = front(&mut asking) => {
                asking.pop_front();
                let chunk = read?;
                // A reader gives what was asked or fails; a short answer
                // would leave a hole in the copy.
                if chunk.data.len() != chunk.want {
                    return Err(SftpError::Changed);
                }
                waiting.push_back(chunk);
            }
            write = front(&mut sending) => {
                sending.pop_front();
                let len = write?;
                done += len;
                writer.acked(done);
                progress.send_modify(|p| p.done = done);
                if done - saved >= SAVE_EVERY {
                    writer.checkpoint().await;
                    saved = done;
                }
            }
        }
    }
}

/// The oldest task of `queue`, or never when it is empty. Cancel-safe:
/// the task stays at the front until it is taken.
async fn front<T>(queue: &mut VecDeque<Task<Result<T, SftpError>>>) -> Result<T, SftpError> {
    match queue.front_mut() {
        Some(task) => (&mut task.0).await.map_err(|_| SftpError::Closed)?,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests;
