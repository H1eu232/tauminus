// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The two ends of a host-to-host copy: a reader on the source and the
//! partial copy on the destination, as the app's copy loop drives them.
//!
//! The destination keeps the same part file and records an upload does (a
//! `<target>.tauminus-part-<tag>` beside the target, a small record in the
//! state folder), so a stopped copy resumes. Nothing of the file's data is
//! written on this machine.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use russh_sftp::protocol::{FileAttributes, OpenFlags};
use sha2::{Digest, Sha256};
use tauminus_app::ports::{
    BoxFuture, CopyMeta, EntryKind, HostCopy, RemoteEntry, RemoteRead, RemoteWrite, SftpError,
};
use tauminus_domain::{Source, Start, copy_mode, plan, remote_join, remote_parent};

use super::{
    OpenGuard, PartRecord, Recorded, copy_hosts, copy_record_name, create_private, fresh_part,
    is_part_name, may_discard, open_private, open_resumable, owner_path, read_owner,
    read_part_record, read_record, read_remote, remove_if_file, remove_part, resumable,
    with_suffix, write_owner,
};
use crate::sftp::{Sftp, base_name, is_eof, server_error};

/// Opens `path` for reading, as a regular file.
pub(in crate::sftp) async fn open_read(
    sftp: Sftp,
    path: &str,
) -> Result<Arc<dyn RemoteRead>, SftpError> {
    let attrs = sftp.raw.stat(path).await.map_err(server_error)?.attrs;
    // The entry reads an unknown size as 0; a copy of "nothing" would
    // publish an empty file. Refused before the destination is touched.
    if attrs.size.is_none() {
        return Err(SftpError::Server(
            "the source host does not report the file size".into(),
        ));
    }
    let mut entry = sftp.stat_path(path).await?;
    if entry.kind != EntryKind::File {
        return Err(SftpError::Server(format!("{path} is not a file")));
    }
    base_name(path).clone_into(&mut entry.name);
    let handle = sftp
        .raw
        .open(path, OpenFlags::READ, FileAttributes::default())
        .await
        .map_err(server_error)?
        .handle;
    Ok(Arc::new(Reader {
        sftp,
        handle,
        entry,
    }))
}

struct Reader {
    sftp: Sftp,
    handle: String,
    entry: RemoteEntry,
}

impl RemoteRead for Reader {
    fn entry(&self) -> &RemoteEntry {
        &self.entry
    }

    fn chunk(&self) -> u32 {
        self.sftp.read_len
    }

    fn read(&self, offset: u64, len: u32) -> BoxFuture<'_, Result<Vec<u8>, SftpError>> {
        Box::pin(async move {
            let want = len as usize;
            let mut out: Vec<u8> = Vec::new();
            while out.len() < want {
                let rest = u32::try_from(want - out.len()).unwrap_or(len);
                let at = offset + out.len() as u64;
                match self.sftp.raw.read(self.handle.as_str(), at, rest).await {
                    // The usual reply covers the request: no second copy.
                    Ok(more) if out.is_empty() && more.data.len() == want => return Ok(more.data),
                    Ok(more) if !more.data.is_empty() && more.data.len() <= rest as usize => {
                        out.reserve_exact(want - out.len());
                        out.extend_from_slice(&more.data);
                    }
                    // The file is shorter than it was when the copy began.
                    Ok(more) if more.data.is_empty() => return Err(SftpError::Changed),
                    Ok(_) => {
                        return Err(SftpError::Server(
                            "the server sent more than was asked".into(),
                        ));
                    }
                    Err(error) if is_eof(&error) => return Err(SftpError::Changed),
                    Err(error) => return Err(server_error(error)),
                }
            }
            Ok(out)
        })
    }

    fn fstat(&self) -> BoxFuture<'_, Result<RemoteEntry, SftpError>> {
        Box::pin(async move {
            let attrs = self
                .sftp
                .raw
                .fstat(self.handle.as_str())
                .await
                .map_err(server_error)?
                .attrs;
            if attrs.size.is_none() {
                return Err(SftpError::Server(
                    "the source host does not report the file size".into(),
                ));
            }
            let mut entry = crate::sftp::entry(self.entry.name.clone(), &attrs);
            entry.kind = self.entry.kind;
            Ok(entry)
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let _ = self.sftp.raw.close(self.handle.as_str()).await;
        })
    }
}

/// A SHA-256 of the part file's bytes from offset 0, as they are fed in
/// order. `None` once the bytes are not known from the start: a part file
/// that was continued (its prefix was written by an earlier run and is not
/// read back), or a feed out of sequence.
struct Hashing {
    sha: Option<Sha256>,
    upto: u64,
}

impl Hashing {
    fn from(offset: u64) -> Self {
        Self {
            sha: (offset == 0).then(Sha256::new),
            upto: offset,
        }
    }

    /// Takes the bytes at `at`: the next ones, or the digest is dropped.
    fn feed(&mut self, at: u64, data: &[u8]) {
        if self.upto != at {
            self.sha = None;
        }
        if let Some(sha) = self.sha.as_mut() {
            sha.update(data);
            self.upto += data.len() as u64;
        }
    }

    /// The digest of `[0, size)`, when exactly those bytes were fed.
    fn digest(&self, size: u64) -> Option<[u8; 32]> {
        let sha = self.sha.as_ref()?;
        (self.upto == size).then(|| sha.clone().finalize().into())
    }
}

/// The open part file.
struct Slot {
    part: String,
    handle: String,
    owner: Option<u32>,
}

struct Writer {
    sftp: Sftp,
    job: HostCopy,
    now: Source,
    record: PathBuf,
    part_record: PathBuf,
    slot: Mutex<Slot>,
    offset: AtomicU64,
    /// The prefix known whole, absolute.
    acked: AtomicU64,
    /// [`RemoteWrite::finish`] ran: nothing is left to keep or remove.
    ended: AtomicBool,
    hashing: Mutex<Hashing>,
}

/// Opens the destination of `job`: the part file its record names when it
/// may continue, else a new one. Nothing is replaced until
/// [`RemoteWrite::finish`].
pub(in crate::sftp) async fn open_write(
    sftp: Sftp,
    job: &HostCopy,
    source: &RemoteEntry,
) -> Result<Arc<dyn RemoteWrite>, SftpError> {
    tokio::fs::create_dir_all(&job.state).await?;
    // A swap an earlier try left half done is settled before the target is
    // looked at: its path may be empty only because the file is aside.
    reconcile_swap(&sftp, job).await?;
    // `lstat`: a link at the target is replaced by the file, never written
    // through. Only a confirmed absence is an absent target.
    let existing = target_state(
        sftp.raw.lstat(job.to.as_str()).await.map(|a| a.attrs),
        job.overwrite,
    )?;
    if !job.overwrite && existing.is_some() {
        return Err(SftpError::Exists(job.to.clone()));
    }
    let now = Source {
        host: copy_hosts(job),
        path: format!("{}\n{}", job.to, job.from),
        size: source.size,
        modified: source.modified.unwrap_or(0),
    };
    let record = job.state.join(copy_record_name(&job.to_host, &job.to));
    let part_record = with_suffix(&record, ".part");
    let recorded = read_record(&record)
        .await
        .zip(read_part_record(&part_record).await);
    // Without a time from the source, a changed file cannot be told apart.
    let resumable = job.resume && source.modified.is_some();
    let kept = match &recorded {
        Some((recorded, (part, acked, owner))) if resumable && is_part_name(part, &job.to) => {
            continue_part(&sftp, recorded, &now, part, *acked, *owner).await
        }
        _ => None,
    };
    // A dropped open (a pause or a cancel) closes the handle, and removes
    // the part file only when this try made it: one it continues stays.
    let (part, handle, offset, owner, guard) = if let Some(kept) = kept {
        let guard = OpenGuard::new(&sftp, None);
        guard.set_handle(&kept.1);
        // A resumed part file is now this run's to discard. When that
        // cannot be written the handle is closed, not left open.
        if let Err(error) = write_owner(&record, job.owner).await {
            guard.disarm();
            let _ = sftp.raw.close(kept.1.as_str()).await;
            return Err(error);
        }
        (kept.0, kept.1, kept.2, kept.3, guard)
    } else {
        // The record is about to be replaced: the partial copy it names
        // goes first, or it would be left on the server with no record.
        discard_replaced(&sftp, job, recorded.as_ref(), &record).await?;
        let (part, handle, offset, owner) =
            fresh_part(&sftp, (&job.to, job.owner), &record, &part_record, &now).await?;
        let guard = OpenGuard::new(&sftp, Some(&part));
        guard.set_handle(&handle);
        (part, handle, offset, owner, guard)
    };
    guard.disarm();
    Ok(Arc::new(Writer {
        sftp,
        job: job.clone(),
        now,
        record,
        part_record,
        slot: Mutex::new(Slot {
            part,
            handle,
            owner,
        }),
        offset: AtomicU64::new(offset),
        acked: AtomicU64::new(offset),
        ended: AtomicBool::new(false),
        hashing: Mutex::new(Hashing::from(offset)),
    }))
}

/// What `lstat` of the target says: the attributes of what is there, or
/// nothing when the server says there is no such file. Every other failure
/// is the lookup's own, and something that is there with no permissions
/// reported (so not known to be anything but a regular file) cannot be
/// replaced safely: the copy could widen it.
fn target_state(
    lookup: Result<FileAttributes, russh_sftp::client::error::Error>,
    replacing: bool,
) -> Result<Option<FileAttributes>, SftpError> {
    use russh_sftp::client::error::Error as RawError;
    use russh_sftp::protocol::StatusCode;
    match lookup {
        Ok(attrs) if replacing && attrs.permissions.is_none() => Err(SftpError::Server(
            "the destination host does not report the mode of the file to replace".into(),
        )),
        Ok(attrs) => Ok(Some(attrs)),
        Err(RawError::Status(status)) if status.status_code == StatusCode::NoSuchFile => Ok(None),
        Err(error) => Err(server_error(error)),
    }
}

/// Removes the partial copy an old record names before a new record
/// replaces it. Copies keep records of their own, so the old one is of a
/// copy to this same target (maybe of another source): its partial file is
/// no use to this one and goes. A part file that a newer owner took, or
/// that cannot be removed, fails the open and keeps the old record: it is
/// never left on the server with no record. A part file whose name is not
/// one a copy gives is not trusted and is left alone.
async fn discard_replaced(
    sftp: &Sftp,
    job: &HostCopy,
    recorded: Option<&(Source, Recorded)>,
    record: &Path,
) -> Result<(), SftpError> {
    let Some((_, (part, _, _))) = recorded else {
        return Ok(());
    };
    if !is_part_name(part, &job.to) {
        return Ok(());
    }
    if !may_discard(job.owner, read_owner(record).await) {
        return Err(SftpError::Server(
            "another transfer owns the partial copy of this target; resume or cancel it first"
                .into(),
        ));
    }
    remove_part(sftp, part).await.map_err(|error| match error {
        SftpError::Closed => error,
        other => SftpError::Server(format!(
            "could not remove the earlier partial copy ({other}); it was kept"
        )),
    })
}

/// The part file of an earlier try, open to continue, when its record
/// matches the source as it is now.
async fn continue_part(
    sftp: &Sftp,
    recorded: &Source,
    now: &Source,
    part: &str,
    acked: u64,
    owner: Option<u32>,
) -> Option<(String, String, u64, Option<u32>)> {
    let size = resumable(sftp, part).await?;
    // Writes may land out of order; only the prefix acknowledged in order
    // is known whole.
    let Start::Resume { offset } = plan(Some(recorded), now, size.min(acked)) else {
        return None;
    };
    let handle = open_resumable(sftp, part, offset, owner).await?;
    Some((part.to_owned(), handle, offset, owner))
}

impl Writer {
    fn slot(&self) -> std::sync::MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn hashing(&self) -> std::sync::MutexGuard<'_, Hashing> {
        self.hashing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The digest of the whole part file, when every byte of it was fed
    /// from offset 0 in this run.
    fn digest(&self) -> Option<[u8; 32]> {
        self.hashing().digest(self.now.size)
    }

    /// The copy is over, in place or removed: no part file or record is
    /// left to keep, and an abort has nothing to do. A copy that fails
    /// before this point keeps its part file for [`RemoteWrite::abort`]
    /// to keep or remove.
    async fn forget(&self) {
        let _ = remove_if_file(&self.record).await;
        let _ = remove_if_file(&self.part_record).await;
        let _ = remove_if_file(&owner_path(&self.record)).await;
        self.ended.store(true, Ordering::Relaxed);
    }

    /// Fails unless the open part file has no more access than `mode`,
    /// special bits included. The file's own report is the only proof: no
    /// report means no copy, and the part file stays for a resume.
    /// Returns the file's attributes as the server reports them.
    async fn verify_mode(&self, handle: &str, mode: u32) -> Result<FileAttributes, SftpError> {
        let attrs = match self.sftp.raw.fstat(handle).await {
            Ok(reply) => reply.attrs,
            // A lost link is not a refusal: the queue tries again.
            Err(error) => match server_error(error) {
                SftpError::Closed => return Err(SftpError::Closed),
                _ => FileAttributes::empty(),
            },
        };
        check_mode(attrs.permissions, mode)?;
        Ok(attrs)
    }

    /// Removes the part file and then its records. The records stay when
    /// the part file could not be removed (and was not confirmed absent), so
    /// it is never left on the server with nothing that names it.
    async fn drop_part(&self, part: &str) -> Result<(), SftpError> {
        if is_part_name(part, &self.job.to) {
            remove_part(&self.sftp, part).await?;
        }
        self.forget().await;
        Ok(())
    }

    fn swap_path(&self) -> PathBuf {
        with_suffix(&self.record, ".swap")
    }

    async fn clear_swap(&self) {
        let _ = remove_if_file(&self.swap_path()).await;
    }

    /// The copy is in place: say so in the record, which is the one proof it
    /// is ours, and delete the file it replaced. If the proof cannot be
    /// written the original stays aside, with the record as it is; a file
    /// that cannot be deleted keeps the record, and the next copy of this
    /// target deletes it.
    async fn finish_swap(&self, old: &str, proof: Option<Proof>) -> Result<(), SftpError> {
        let written = write_swap(
            &self.swap_path(),
            &Swap {
                state: SwapState::Published,
                proof: None,
                login: self.job.to_login.clone(),
                target: self.job.to.clone(),
                aside: old.to_owned(),
            },
        )
        .await;
        if let Err(error) = written {
            self.forget().await;
            // The data is in place; only the record of it is not. Say so,
            // and where the rest is, so nothing is transferred again. With
            // a digest in the `moved` record the next try proves the target
            // is this copy and settles it; without one only a person can.
            let then = if proof.is_some() {
                format!(
                    "Free space or fix {}, then copy or cancel this transfer again to settle it",
                    self.swap_path().display()
                )
            } else {
                format!(
                    "Check {}, then delete {old} if it is not needed",
                    self.job.to
                )
            };
            return Err(SftpError::Server(format!(
                "the copy is in place at {to}, and no new transfer is needed. Its record \
                 could not be saved ({error}), so the file it replaced was kept as {old}. \
                 {then}",
                to = self.job.to,
            )));
        }
        match self.sftp.raw.remove(old).await {
            Ok(_) => self.clear_swap().await,
            Err(error) if is_absent(&error) => self.clear_swap().await,
            Err(error) => {
                tracing::warn!(%old, ?error, "the file a copy replaced could not be removed");
            }
        }
        self.forget().await;
        Ok(())
    }

    /// The mode of the file moved aside, which the copy is judged by: its
    /// permissions, or nothing for a link (replaced, not followed). A file
    /// whose permissions are not reported is put back, and the copy fails.
    async fn judge_aside(&self, old: &str) -> Result<Option<u32>, SftpError> {
        let looked = target_state(self.sftp.raw.lstat(old).await.map(|a| a.attrs), true);
        match looked {
            Ok(Some(attrs)) if attrs.is_symlink() => Ok(None),
            Ok(Some(attrs)) => Ok(attrs.permissions),
            Ok(None) => Ok(None),
            Err(error) => Err(self.restore(old, error).await),
        }
    }

    /// Puts the file moved aside back with a rename that fails if
    /// something is at the target. Returns `error`, or one that names the
    /// file when it could not be put back.
    async fn restore(&self, old: &str, error: SftpError) -> SftpError {
        match self.sftp.raw.rename(old, self.job.to.as_str()).await {
            Ok(_) => {
                self.clear_swap().await;
                error
            }
            Err(back) => {
                if matches!(error, SftpError::Closed) {
                    return error;
                }
                SftpError::Server(format!(
                    "{error}; the file that was to be replaced could not be put back \
                     ({back}) and is kept as {old}"
                ))
            }
        }
    }

    /// Sets the part file's mode and time, records the proof of it when it
    /// replaces a file moved aside as `old`, and moves it to the target.
    /// Returns the outcome and the proof recorded.
    async fn publish(
        &self,
        part: &str,
        handle: &str,
        mode: u32,
        meta: &CopyMeta,
        old: Option<&str>,
    ) -> (Result<(), SftpError>, Option<Proof>) {
        let attrs = match self.prepare(handle, mode, meta).await {
            Ok(attrs) => attrs,
            Err(error) => return (Err(error), None),
        };
        let Some(old) = old else {
            return (self.place(part, handle).await, None);
        };
        // The part file is final: its bytes, and its type, mode, owner,
        // time and size as the server reports them. The record says so
        // before the rename that publishes it, so a publish whose next
        // record is lost can be told from any other file. One that cannot
        // be written stops the copy, and the original goes back.
        let proof = self
            .digest()
            .and_then(|digest| Proof::of(&attrs, digest))
            .filter(|p| p.size == self.now.size);
        let recorded = write_swap(
            &self.swap_path(),
            &Swap {
                state: SwapState::Moved,
                proof,
                login: self.job.to_login.clone(),
                target: self.job.to.clone(),
                aside: old.to_owned(),
            },
        )
        .await;
        if let Err(error) = recorded {
            return (Err(error), None);
        }
        (self.place(part, handle).await, proof)
    }

    /// Sets and verifies the open part file's mode and time. Returns its
    /// attributes as the server then reports them.
    async fn prepare(
        &self,
        handle: &str,
        mode: u32,
        meta: &CopyMeta,
    ) -> Result<FileAttributes, SftpError> {
        // Mode and time are set on the handle, so nothing at a path is
        // followed. A server may refuse the time (the copy goes on without
        // it) or both (the part file stays as private as it was made). The
        // mode is verified: a file is never published with more access than
        // it was meant to have.
        let time = meta.modified.and_then(|t| u32::try_from(t).ok());
        let attrs = FileAttributes {
            permissions: Some(mode),
            atime: time,
            mtime: time,
            ..FileAttributes::default()
        };
        if self.sftp.raw.fsetstat(handle, attrs).await.is_err() {
            let only_mode = FileAttributes {
                permissions: Some(mode),
                ..FileAttributes::default()
            };
            let _ = self.sftp.raw.fsetstat(handle, only_mode).await;
        }
        self.verify_mode(handle, mode).await
    }

    /// Closes the part file and moves it to the target with a rename that
    /// fails if anything is there: [`SftpError::Exists`] then.
    async fn place(&self, part: &str, handle: &str) -> Result<(), SftpError> {
        self.sftp.raw.close(handle).await.map_err(server_error)?;
        if let Err(error) = self.sftp.raw.rename(part, self.job.to.as_str()).await {
            // The target is in the way only when it can be seen there. Any
            // other failure (a lost connection, a refusal) keeps the part
            // file and its records, so the copy resumes.
            if self.sftp.raw.lstat(self.job.to.as_str()).await.is_ok() {
                return Err(SftpError::Exists(self.job.to.clone()));
            }
            return Err(server_error(error));
        }
        Ok(())
    }

    /// The target is in the way: the partial copy goes, and the copy ends
    /// as Exists. When the part file cannot go, the records stay and the
    /// error says so.
    async fn conflict(&self, part: &str, handle: &str) -> Result<(), SftpError> {
        let _ = self.sftp.raw.close(handle).await;
        match self.drop_part(part).await {
            Ok(()) => Err(SftpError::Exists(self.job.to.clone())),
            Err(SftpError::Closed) => Err(SftpError::Closed),
            Err(error) => Err(SftpError::Server(format!(
                "{} already exists, and the partial copy could not be removed ({error}); \
                 it is kept",
                self.job.to
            ))),
        }
    }

    async fn save(&self) -> std::io::Result<()> {
        let (part, owner) = {
            let slot = self.slot();
            (slot.part.clone(), slot.owner)
        };
        PartRecord {
            path: &self.part_record,
            part: &part,
            acked: &self.acked,
            uid: owner,
        }
        .save()
        .await
    }
}

impl RemoteWrite for Writer {
    fn offset(&self) -> u64 {
        self.offset.load(Ordering::Relaxed)
    }

    fn chunk(&self) -> u32 {
        self.sftp.write_len
    }

    fn tail(&self, from: u64, to: u64) -> BoxFuture<'_, Option<Vec<u8>>> {
        let part = self.slot().part.clone();
        Box::pin(async move { read_remote(&self.sftp, &part, from, to).await })
    }

    fn restart(&self) -> BoxFuture<'_, Result<(), SftpError>> {
        Box::pin(async move {
            let (old, handle) = {
                let slot = self.slot();
                (slot.part.clone(), slot.handle.clone())
            };
            let _ = self.sftp.raw.close(handle.as_str()).await;
            // The old part file goes before its record is replaced; if it
            // cannot, the record stays and the error is the copy's.
            if is_part_name(&old, &self.job.to) {
                remove_part(&self.sftp, &old).await?;
            }
            let (part, handle, _, owner) = fresh_part(
                &self.sftp,
                (&self.job.to, self.job.owner),
                &self.record,
                &self.part_record,
                &self.now,
            )
            .await?;
            *self.slot() = Slot {
                part,
                handle,
                owner,
            };
            self.offset.store(0, Ordering::Relaxed);
            self.acked.store(0, Ordering::Relaxed);
            *self.hashing() = Hashing::from(0);
            Ok(())
        })
    }

    fn feed(&self, at: u64, data: &[u8]) {
        self.hashing().feed(at, data);
    }

    fn write(&self, offset: u64, data: Vec<u8>) -> BoxFuture<'_, Result<(), SftpError>> {
        let handle = self.slot().handle.clone();
        Box::pin(async move {
            self.sftp
                .raw
                .write(handle, offset, data)
                .await
                .map(drop)
                .map_err(server_error)
        })
    }

    fn acked(&self, upto: u64) {
        self.acked.fetch_max(upto, Ordering::Relaxed);
    }

    fn checkpoint(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let _ = self.save().await;
        })
    }

    fn finish(&self, meta: CopyMeta) -> BoxFuture<'_, Result<(), SftpError>> {
        Box::pin(async move {
            let (part, handle) = {
                let slot = self.slot();
                (slot.part.clone(), slot.handle.clone())
            };
            // The target as it is now, not as it was when the copy opened.
            let current = target_state(
                self.sftp
                    .raw
                    .lstat(self.job.to.as_str())
                    .await
                    .map(|a| a.attrs),
                self.job.overwrite,
            )?;
            if !self.job.overwrite && current.is_some() {
                return self.conflict(&part, &handle).await;
            }
            // Replacing is a swap that fixes the file whose mode this
            // copy is judged by: it is moved aside under a private name
            // (a rename that fails if the name is taken), judged there, and
            // the part is then published with a rename that fails if
            // anything is at the target. SFTP has no conditional replace,
            // and a replace after a look would publish a wider file over
            // one that appeared since. The cost: while it runs the target
            // path does not exist, and a crash then leaves the old file
            // under its `.tauminus-old-` name.
            let mut aside = None;
            let mut judged_by = None;
            if self.job.overwrite && current.is_some() {
                if current.as_ref().is_some_and(FileAttributes::is_dir) {
                    return Err(SftpError::Server(format!(
                        "{} is a folder, and a copy does not replace a folder",
                        self.job.to
                    )));
                }
                plan_publish(
                    true,
                    true,
                    rename_refuses_existing(&self.sftp, &self.job.to).await?,
                )?;
                let name = aside_name(&self.job.to);
                // The swap is written down before the target moves: a
                // reply that is lost after the server did it must not leave
                // the original with nothing that names it.
                write_swap(
                    &self.swap_path(),
                    &Swap {
                        state: SwapState::Moved,
                        // Written again with the proof once the part file
                        // has its final mode and time.
                        proof: None,
                        login: self.job.to_login.clone(),
                        target: self.job.to.clone(),
                        aside: name.clone(),
                    },
                )
                .await?;
                match self
                    .sftp
                    .raw
                    .rename(self.job.to.as_str(), name.as_str())
                    .await
                {
                    Ok(_) => {
                        judged_by = self.judge_aside(&name).await?;
                        aside = Some(name);
                    }
                    // Gone meanwhile: nothing was moved.
                    Err(error) if is_absent(&error) => self.clear_swap().await,
                    // Maybe done, maybe not: the record stays for the next
                    // try to settle.
                    Err(error) => return Err(server_error(error)),
                }
            }
            let mode = copy_mode(meta.mode, judged_by);
            let (published, proof) = self
                .publish(&part, &handle, mode, &meta, aside.as_deref())
                .await;
            match (published, aside) {
                (Ok(()), None) => {
                    self.forget().await;
                    Ok(())
                }
                (Ok(()), Some(old)) => self.finish_swap(&old, proof).await,
                (Err(SftpError::Exists(_)), None) if !self.job.overwrite => {
                    self.conflict(&part, &handle).await
                }
                (Err(SftpError::Exists(_)), None) => Err(SftpError::Server(
                    "a file appeared at the target while the copy was finishing, \
                     so it was not replaced; try again"
                        .into(),
                )),
                (Err(SftpError::Exists(_)), Some(old)) => Err(SftpError::Server(format!(
                    "a file appeared at {} while the copy was finishing, so it was not \
                     replaced; the file it was to replace is kept as {old}",
                    self.job.to
                ))),
                (Err(error), Some(old)) => Err(self.restore(&old, error).await),
                (Err(error), None) => Err(error),
            }
        })
    }

    fn abort(&self, keep: bool) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if self.ended.load(Ordering::Relaxed) {
                return;
            }
            let (part, handle) = {
                let slot = self.slot();
                (slot.part.clone(), slot.handle.clone())
            };
            let _ = self.sftp.raw.close(handle.as_str()).await;
            if keep {
                // A resume starts where every byte before is known written.
                let _ = self.save().await;
            } else {
                // Nothing will come back for it: leave no partial file. One
                // that cannot be removed keeps its records, for a later
                // discard.
                if self.drop_part(&part).await.is_err() {
                    let _ = self.save().await;
                }
            }
        })
    }
}

/// Name part of a file a copy moved aside while it replaces it.
const OLD: &str = ".tauminus-old";

/// Longest file name SFTP servers take.
const MAX_NAME: usize = 255;

/// Where a file that a copy replaces is kept while it runs: its own name
/// and a tag, or, when that would be too long a name, a short one in the
/// same folder.
fn aside_name(target: &str) -> String {
    let tag = tag();
    let (folder, base) = target.rsplit_once('/').unwrap_or((".", target));
    let suffix = format!("{OLD}-{tag:016x}");
    if base.len() + suffix.len() > MAX_NAME {
        let folder = if folder.is_empty() { "/" } else { folder };
        return remote_join(folder, &suffix);
    }
    format!("{target}{suffix}")
}

/// How far a swap got. `Moved` is written before the target moves aside;
/// `Published` only after the part file was renamed to the target, which is
/// the one proof that this swap made the file now at the target. If the
/// rewrite is lost the state stays `Moved`, which errs on the safe side: the
/// original is kept and the next try reports it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SwapState {
    Moved,
    Published,
}

/// A swap in progress, kept in the state folder so one that a lost
/// connection cut short is settled on the next try, and the original is
/// never taken for an absent file.
struct Swap {
    state: SwapState,
    /// The finished part file's digest and attributes, written after its
    /// mode and time are set and before the rename that publishes it, so a
    /// copy published but not recorded as such can be told from any other
    /// file. `None` before that point, and when the part file's bytes are
    /// not all known (a continued part file) or the server left out an
    /// attribute.
    proof: Option<Proof>,
    /// The destination's login fingerprint: a swap of another is not ours.
    login: String,
    target: String,
    aside: String,
}

const SWAP_VERSION: &str = "tauminus-swap 5";

/// The file a swap publishes: its bytes (SHA-256) and the attributes the
/// server reported for the finished part file. A target is taken for it
/// only when both match: equal bytes with a wider mode, another owner or
/// another time are not the copy, and neither are equal attributes with
/// other bytes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Proof {
    size: u64,
    digest: [u8; 32],
    /// Permission bits, special bits included (`& 0o7777`).
    mode: u32,
    uid: u32,
    gid: u32,
    mtime: u32,
}

impl Proof {
    /// The proof of a regular file with `attrs` and `digest`, or `None`
    /// when the server left out any attribute it is judged by.
    fn of(attrs: &FileAttributes, digest: [u8; 32]) -> Option<Self> {
        let permissions = attrs.permissions?;
        (permissions & 0o170_000 == 0o100_000).then_some(())?;
        Some(Self {
            size: attrs.size?,
            digest,
            mode: permissions & 0o7777,
            uid: attrs.uid?,
            gid: attrs.gid?,
            mtime: attrs.mtime?,
        })
    }

    /// Whether `attrs` (from `lstat`) are a regular file with every
    /// attribute of this proof. Nothing is read.
    fn matches(&self, attrs: &FileAttributes) -> bool {
        attrs
            .permissions
            .is_some_and(|p| p & 0o170_000 == 0o100_000 && p & 0o7777 == self.mode)
            && attrs.size == Some(self.size)
            && attrs.uid == Some(self.uid)
            && attrs.gid == Some(self.gid)
            && attrs.mtime == Some(self.mtime)
    }

    fn line(&self) -> String {
        format!(
            "{} {} {} {} {} {}",
            self.size,
            data_encoding::HEXLOWER.encode(&self.digest),
            self.mode,
            self.uid,
            self.gid,
            self.mtime
        )
    }

    fn parse(line: &str) -> Option<Self> {
        let fields: Vec<&str> = line.split(' ').collect();
        let [size, digest, mode, uid, gid, mtime] = fields[..] else {
            return None;
        };
        let digest = data_encoding::HEXLOWER.decode(digest.as_bytes()).ok()?;
        Some(Self {
            size: size.parse().ok()?,
            digest: digest.try_into().ok()?,
            mode: mode.parse().ok()?,
            uid: uid.parse().ok()?,
            gid: gid.parse().ok()?,
            mtime: mtime.parse().ok()?,
        })
    }
}

async fn write_swap(path: &Path, swap: &Swap) -> Result<(), SftpError> {
    let hex = |text: &str| data_encoding::HEXLOWER.encode(text.as_bytes());
    let text = format!(
        "{SWAP_VERSION}\n{}\n{}\n{}\n{}\n{}\n",
        match swap.state {
            SwapState::Moved => "moved",
            SwapState::Published => "published",
        },
        swap.proof.map_or_else(|| "-".to_owned(), |p| p.line()),
        hex(&swap.login),
        hex(&swap.target),
        hex(&swap.aside),
    );
    let next = with_suffix(path, ".next");
    remove_if_file(&next).await?;
    let mut file = create_private(&next).await?;
    tokio::io::AsyncWriteExt::write_all(&mut file, text.as_bytes()).await?;
    file.sync_all().await?;
    drop(file);
    tokio::fs::rename(&next, path).await?;
    Ok(())
}

/// The error for a record that cannot be trusted: it is kept, named, and
/// the destination is not touched.
fn bad_swap(path: &Path, why: &str) -> SftpError {
    SftpError::Server(format!(
        "the record of a file replacement at {} {why}; it was kept, and the copy \
         stops until it is dealt with",
        path.display()
    ))
}

/// The record, or `None` only when it is confirmed missing. Every other
/// failure to open, read, parse or accept it is an error.
async fn read_swap(path: &Path) -> Result<Option<Swap>, SftpError> {
    use tokio::io::AsyncReadExt;
    let mut file = match open_private(path).await {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(bad_swap(path, &format!("cannot be opened ({error})"))),
    };
    if file
        .metadata()
        .await
        .map_err(|e| bad_swap(path, &e.to_string()))?
        .len()
        > 64 * 1024
    {
        return Err(bad_swap(path, "is too large"));
    }
    let mut text = String::new();
    file.read_to_string(&mut text)
        .await
        .map_err(|e| bad_swap(path, &format!("cannot be read ({e})")))?;
    let mut lines = text.lines();
    if lines.next() != Some(SWAP_VERSION) {
        return Err(bad_swap(path, "is of an unknown version or damaged"));
    }
    let state = match lines.next() {
        Some("moved") => SwapState::Moved,
        Some("published") => SwapState::Published,
        _ => return Err(bad_swap(path, "has no known state")),
    };
    let proof = match lines.next() {
        Some("-") => None,
        Some(text) => {
            let Some(proof) = Proof::parse(text) else {
                return Err(bad_swap(path, "has a damaged proof"));
            };
            Some(proof)
        }
        None => return Err(bad_swap(path, "is damaged")),
    };
    let mut field = || {
        let bytes = data_encoding::HEXLOWER
            .decode(lines.next()?.as_bytes())
            .ok()?;
        String::from_utf8(bytes).ok()
    };
    let (Some(login), Some(target), Some(aside)) = (field(), field(), field()) else {
        return Err(bad_swap(path, "is damaged"));
    };
    if lines.next().is_some() {
        return Err(bad_swap(path, "has unexpected fields"));
    }
    Ok(Some(Swap {
        state,
        proof,
        login,
        target,
        aside,
    }))
}

/// The swap record of the target of `job`.
fn swap_record(job: &HostCopy) -> PathBuf {
    with_suffix(
        &job.state.join(copy_record_name(&job.to_host, &job.to)),
        ".swap",
    )
}

/// Settles a swap an earlier try left in the state folder, before anything
/// looks at the target. The file moved aside goes back when the target is
/// empty, so the next try judges the original and never an absent path. With
/// both there, the old file is deleted only when the record says the part
/// was published; otherwise it is kept and the error names it. A record that
/// cannot be read or understood stops the copy before the destination is
/// touched and is kept. Lookups that fail keep the record (and a lost link
/// is [`SftpError::Closed`], so the queue tries again).
pub(super) async fn reconcile_swap(sftp: &Sftp, job: &HostCopy) -> Result<(), SftpError> {
    let path = swap_record(job);
    let Some(swap) = read_swap(&path).await? else {
        return Ok(());
    };
    // A record of another account's swap, or one whose aside name is not
    // one a copy gives, is not acted on, and not dropped either.
    if swap.target != job.to || swap.login != job.to_login || !swap.aside.contains(OLD) {
        return Err(bad_swap(&path, "is not for this destination"));
    }
    let look = |name: String| async move {
        target_state(sftp.raw.lstat(name.as_str()).await.map(|a| a.attrs), false)
    };
    let target = look(swap.target.clone()).await?;
    let aside = look(swap.aside.clone()).await?;
    let done = || async {
        let _ = remove_if_file(&path).await;
    };
    match (target.is_some(), aside.is_some()) {
        // The original is aside and the target is empty: put it back, in
        // whatever state the swap was cut.
        (false, true) => {
            // The target was empty at the look, and only a rename that
            // fails on an existing file keeps it from replacing one that
            // appeared since. The swap was made on a server whose rename
            // does; one that changed since is not trusted to.
            if !rename_refuses_existing(sftp, &swap.target).await? {
                return Err(SftpError::Server(format!(
                    "the file a copy was to replace is kept as {aside}, and was not put back \
                     at {target} because this server's rename replaces files; move it back \
                     if {target} is still empty",
                    aside = swap.aside,
                    target = swap.target
                )));
            }
            match sftp
                .raw
                .rename(swap.aside.as_str(), swap.target.as_str())
                .await
            {
                Ok(_) => done().await,
                Err(error) => {
                    // Something took the target meanwhile: it is not ours.
                    if look(swap.target.clone()).await?.is_some() {
                        return Err(kept_aside(&swap));
                    }
                    return Err(server_error(error));
                }
            }
            Ok(())
        }
        (true, true) => match swap.state {
            // This swap published the file at the target: only the old
            // file is left to delete.
            SwapState::Published => {
                match sftp.raw.remove(swap.aside.as_str()).await {
                    Ok(_) => {}
                    Err(error) if is_absent(&error) => {}
                    Err(error) => return Err(server_error(error)),
                }
                done().await;
                Ok(())
            }
            // The publish may have succeeded with the record of it lost: a
            // target with the bytes and every attribute of the finished
            // part file is that file, and deleting the original then is
            // what a finished copy does. Anything else (the same bytes with
            // a wider mode included) is not proven ours, and the original
            // is never deleted on a guess.
            SwapState::Moved => {
                let ours = match (&target, swap.proof) {
                    (Some(attrs), Some(proof)) => holds(sftp, &swap.target, attrs, proof).await?,
                    _ => false,
                };
                if !ours {
                    return Err(kept_aside(&swap));
                }
                match sftp.raw.remove(swap.aside.as_str()).await {
                    Ok(_) => {}
                    Err(error) if is_absent(&error) => {}
                    Err(error) => return Err(server_error(error)),
                }
                tracing::info!(aside = %swap.aside, "settled a replacement whose record was lost");
                done().await;
                Ok(())
            }
        },
        // Nothing aside: the swap was settled, or never moved anything.
        (_, false) => {
            done().await;
            Ok(())
        }
    }
}

/// Whether the file at `path` is the one `proof` describes: a regular
/// file, not a link, with its mode, owner, group, time and size (the
/// cheap filter, nothing is read otherwise) and its SHA-256. After the
/// read, the open file's attributes and then the path's are checked again
/// against the proof. A lost link is [`SftpError::Closed`], so the queue
/// tries again; any other failure is a no, and the original stays.
///
/// A window remains after the last check. SFTP has no compare-and-delete
/// and reports no file identity (inode), so a file put at the path after
/// the read with every attribute of the copy, or a change between the last
/// check and the delete of the original, is not seen. It is accepted:
/// either needs another process to forge the copy's owner, mode and time
/// on purpose within those few requests, and at the last check the path
/// held a file attribute for attribute like the one published, read back
/// byte for byte through the handle just closed.
///
/// Cost: O(size) bytes read and hashed, in chunks of the server's read
/// length, so memory is O(chunk) whatever the size. It runs only on this
/// recovery path (a `moved` record with both files there), never on a
/// normal copy.
async fn holds(
    sftp: &Sftp,
    path: &str,
    attrs: &FileAttributes,
    proof: Proof,
) -> Result<bool, SftpError> {
    if attrs.is_symlink() || !proof.matches(attrs) {
        return Ok(false);
    }
    let handle = match sftp
        .raw
        .open(path, OpenFlags::READ, FileAttributes::default())
        .await
    {
        Ok(opened) => opened.handle,
        Err(error) => return lost_or_no(error),
    };
    let read = digest_of(sftp, &handle, proof.size).await;
    #[cfg(any(test, feature = "testing"))]
    crate::testing::verify_read(path);
    // The file read must still be the published one after the read: a
    // mode, owner, time or size changed meanwhile is not the copy.
    let open = sftp.raw.fstat(handle.as_str()).await.map(|a| a.attrs);
    let _ = sftp.raw.close(handle.as_str()).await;
    let read_ours = match (read, open) {
        (Ok(Some(digest)), Ok(open)) => digest == proof.digest && proof.matches(&open),
        (Err(error), _) | (_, Err(error)) => return lost_or_no(error),
        (Ok(None), Ok(_)) => false,
    };
    if !read_ours {
        return Ok(false);
    }
    // And the path must still name a file like it: the handle keeps a file
    // that was renamed away, and the path may name another one now.
    match sftp.raw.lstat(path).await {
        Ok(now) => Ok(!now.attrs.is_symlink() && proof.matches(&now.attrs)),
        Err(error) => lost_or_no(error),
    }
}

/// The SHA-256 of `[0, size)` of an open file, or `None` when it ends
/// before `size`.
async fn digest_of(
    sftp: &Sftp,
    handle: &str,
    size: u64,
) -> Result<Option<[u8; 32]>, russh_sftp::client::error::Error> {
    let mut sha = Sha256::new();
    let mut at = 0;
    while at < size {
        let len = u32::try_from((size - at).min(u64::from(sftp.read_len))).unwrap_or(u32::MAX);
        match sftp.raw.read(handle, at, len).await {
            Ok(data) if !data.data.is_empty() && data.data.len() <= len as usize => {
                sha.update(&data.data);
                at += data.data.len() as u64;
            }
            Ok(_) => return Ok(None),
            Err(error) if is_eof(&error) => return Ok(None),
            Err(error) => return Err(error),
        }
    }
    Ok(Some(sha.finalize().into()))
}

fn lost_or_no(error: russh_sftp::client::error::Error) -> Result<bool, SftpError> {
    match server_error(error) {
        SftpError::Closed => Err(SftpError::Closed),
        _ => Ok(false),
    }
}

fn kept_aside(swap: &Swap) -> SftpError {
    SftpError::Server(format!(
        "a file is at {target} that this copy cannot prove it made; the file it was to \
         replace is kept as {aside}. Check {target}: if it is the file you want, delete \
         {aside}; if not, move {aside} back to {target}. Then try again",
        target = swap.target,
        aside = swap.aside
    ))
}

fn tag() -> u64 {
    use rand::RngExt;
    rand::rng().random()
}

fn is_absent(error: &russh_sftp::client::error::Error) -> bool {
    use russh_sftp::client::error::Error as RawError;
    matches!(error, RawError::Status(s) if s.status_code == russh_sftp::protocol::StatusCode::NoSuchFile)
}

/// What a copy does with the target. An absent target is published with a
/// rename that fails if one appears. A present one is swapped aside, which
/// needs a rename that fails if its destination exists: a server whose
/// rename replaces cannot do that safely, and the file is not replaced.
fn plan_publish(
    present: bool,
    overwrite: bool,
    rename_refuses_existing: bool,
) -> Result<(), SftpError> {
    if present && overwrite && !rename_refuses_existing {
        return Err(SftpError::Server(
            "this server cannot replace a file safely; delete it first or copy to another name"
                .into(),
        ));
    }
    Ok(())
}

/// Whether this server's `rename` fails when its destination exists, tried
/// on two new files beside the target and removed again.
async fn rename_refuses_existing(sftp: &Sftp, target: &str) -> Result<bool, SftpError> {
    // Short names in the target's folder, not derived from its name: a
    // long file name leaves no room to add to it.
    let tag = u32::try_from(tag() & 0xffff_ffff).unwrap_or_default();
    let folder = remote_parent(target).unwrap_or(".");
    let (a, b) = (
        remote_join(folder, &format!(".tmp-{tag:08x}")),
        remote_join(folder, &format!(".tmp-{tag:08x}b")),
    );
    let mut made = Vec::new();
    let mut outcome = Ok(false);
    for name in [&a, &b] {
        let created = sftp
            .raw
            .open(
                name.as_str(),
                OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
                FileAttributes {
                    permissions: Some(0o600),
                    ..FileAttributes::default()
                },
            )
            .await;
        match created {
            Ok(opened) => {
                let _ = sftp.raw.close(opened.handle.as_str()).await;
                made.push(name.clone());
            }
            Err(error) => {
                outcome = Err(server_error(error));
                break;
            }
        }
    }
    if outcome.is_ok() {
        outcome = Ok(sftp.raw.rename(a.as_str(), b.as_str()).await.is_err());
    }
    for name in &made {
        let _ = sftp.raw.remove(name.as_str()).await;
    }
    outcome
}

/// Whether the permission bits a server reports for the part file (all of
/// them: setuid, setgid and sticky too) are within `requested`.
fn check_mode(actual: Option<u32>, requested: u32) -> Result<(), SftpError> {
    let Some(actual) = actual.map(|p| p & 0o7777) else {
        return Err(SftpError::Server(format!(
            "the destination host did not confirm the file's mode, so the copy \
             (asked to be {requested:04o}) was not published"
        )));
    };
    if actual & !requested == 0 {
        return Ok(());
    }
    Err(SftpError::Server(format!(
        "the destination host would not set the file's mode to {requested:04o} \
         (it is {actual:04o}), so the copy was not published"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(code: russh_sftp::protocol::StatusCode) -> russh_sftp::client::error::Error {
        russh_sftp::client::error::Error::Status(russh_sftp::protocol::Status {
            id: 1,
            status_code: code,
            error_message: String::new(),
            language_tag: String::new(),
        })
    }

    #[test]
    fn a_digest_covers_exactly_the_bytes_fed_from_offset_zero() {
        let whole: [u8; 32] = Sha256::digest(b"abcdef").into();
        let mut hashing = Hashing::from(0);
        hashing.feed(0, b"abc");
        assert_eq!(hashing.digest(6), None, "not all of it yet");
        hashing.feed(3, b"def");
        assert_eq!(hashing.digest(6), Some(whole));
        assert_eq!(hashing.digest(7), None, "a size it was not fed");
        // A gap, or a repeat, drops it for good.
        let mut gap = Hashing::from(0);
        gap.feed(0, b"abc");
        gap.feed(4, b"ef");
        gap.feed(3, b"def");
        assert_eq!(gap.digest(6), None);
        // A continued part file: its prefix was never fed.
        let mut continued = Hashing::from(3);
        continued.feed(3, b"def");
        assert_eq!(continued.digest(6), None);
        // Restarted at 0, it is whole again.
        let mut restarted = Hashing::from(0);
        restarted.feed(0, b"abcdef");
        assert_eq!(restarted.digest(6), Some(whole));
        assert_eq!(Hashing::from(0).digest(0), Some(Sha256::digest(b"").into()));
    }

    fn file(mode: u32) -> FileAttributes {
        FileAttributes {
            size: Some(6),
            uid: Some(1000),
            gid: Some(1001),
            permissions: Some(0o100_000 | mode),
            mtime: Some(42),
            ..FileAttributes::default()
        }
    }

    #[test]
    fn a_proof_needs_every_attribute_and_matches_only_all_of_them() {
        let digest = [7; 32];
        let proof = Proof::of(&file(0o600), digest).unwrap();
        assert_eq!(Proof::parse(&proof.line()), Some(proof));
        assert!(proof.matches(&file(0o600)));
        let differs: [(&str, FileAttributes); 6] = [
            ("mode", file(0o640)),
            ("setuid", file(0o4600)),
            (
                "size",
                FileAttributes {
                    size: Some(7),
                    ..file(0o600)
                },
            ),
            (
                "uid",
                FileAttributes {
                    uid: Some(0),
                    ..file(0o600)
                },
            ),
            (
                "gid",
                FileAttributes {
                    gid: Some(0),
                    ..file(0o600)
                },
            ),
            (
                "mtime",
                FileAttributes {
                    mtime: Some(43),
                    ..file(0o600)
                },
            ),
        ];
        for (what, attrs) in differs {
            assert!(!proof.matches(&attrs), "{what}");
        }
        let link = FileAttributes {
            permissions: Some(0o120_600),
            ..file(0o600)
        };
        assert!(!proof.matches(&link), "a link");
        assert_eq!(Proof::of(&link, digest), None, "only a regular file");
        let missing: [FileAttributes; 5] = [
            FileAttributes {
                size: None,
                ..file(0o600)
            },
            FileAttributes {
                uid: None,
                ..file(0o600)
            },
            FileAttributes {
                gid: None,
                ..file(0o600)
            },
            FileAttributes {
                mtime: None,
                ..file(0o600)
            },
            FileAttributes {
                permissions: None,
                ..file(0o600)
            },
        ];
        for attrs in missing {
            assert_eq!(Proof::of(&attrs, digest), None);
            assert!(!proof.matches(&attrs));
        }
        assert_eq!(Proof::parse("6 07 384 1000 1001"), None, "a field short");
    }

    #[test]
    fn a_server_whose_rename_replaces_cannot_replace_a_file_safely() {
        assert!(plan_publish(true, true, true).is_ok());
        let Err(SftpError::Server(why)) = plan_publish(true, true, false) else {
            panic!("an existing file must not be replaced");
        };
        assert!(why.contains("cannot replace a file safely"), "{why}");
        // An absent target, or no replacing, never needs it.
        assert!(plan_publish(false, true, false).is_ok());
        assert!(plan_publish(true, false, false).is_ok());
    }

    #[test]
    fn only_a_confirmed_absence_is_an_absent_target() {
        use russh_sftp::protocol::StatusCode;
        assert!(matches!(
            target_state(Err(status(StatusCode::NoSuchFile)), true),
            Ok(None)
        ));
        // Any other failed lookup is the lookup's own: nothing is replaced.
        for code in [
            StatusCode::PermissionDenied,
            StatusCode::Failure,
            StatusCode::ConnectionLost,
        ] {
            assert!(target_state(Err(status(code)), true).is_err(), "{code:?}");
            assert!(target_state(Err(status(code)), false).is_err(), "{code:?}");
        }
        let timeout = target_state(Err(russh_sftp::client::error::Error::Timeout), true);
        assert!(matches!(timeout, Err(SftpError::Closed)), "{timeout:?}");
        // What is there must say its permissions before it is replaced.
        let silent = FileAttributes::default();
        let Err(SftpError::Server(why)) = target_state(Ok(silent.clone()), true) else {
            panic!("a target without permissions must be refused");
        };
        assert!(why.contains("mode"), "{why}");
        assert!(matches!(target_state(Ok(silent), false), Ok(Some(_))));
        let known = FileAttributes {
            permissions: Some(0o100_600),
            ..FileAttributes::default()
        };
        assert!(matches!(target_state(Ok(known), true), Ok(Some(_))));
    }

    #[test]
    fn the_mode_must_be_confirmed_and_no_wider_than_asked() {
        assert!(check_mode(Some(0o600), 0o600).is_ok());
        assert!(
            check_mode(Some(0o100_400), 0o644).is_ok(),
            "the file type is not a mode"
        );
        assert!(check_mode(Some(0o400), 0o644).is_ok(), "narrower is fine");
        // Wider, by a permission bit or by a special bit.
        assert!(check_mode(Some(0o600), 0o400).is_err());
        assert!(check_mode(Some(0o4600), 0o600).is_err(), "setuid is wider");
        assert!(check_mode(Some(0o2600), 0o600).is_err(), "setgid is wider");
        assert!(check_mode(Some(0o1600), 0o600).is_err(), "sticky is wider");
        assert!(check_mode(Some(0o4600), 0o4755).is_ok());
        // No report: nothing is assumed.
        let Err(SftpError::Server(why)) = check_mode(None, 0o600) else {
            panic!("an omitted mode must fail");
        };
        assert!(why.contains("did not confirm"), "{why}");
    }
}
