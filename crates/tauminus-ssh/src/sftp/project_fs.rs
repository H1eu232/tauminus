// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Arc;

use rand::{TryRng as _, rngs::SysRng};
use russh_sftp::protocol::{OpenFlags, Packet};
use tauminus_app::ports::{
    Admission, BoxFuture, EntryKind, FsError, FsStat, ProjectFs, ProjectReadHandle, ProjectStage,
    PublishTarget, RemoteEntry, SftpError,
};
use tauminus_domain::{HostPath, OsFamily, family_of_login_dir, from_sftp_path, remote_join};

use super::{
    FileAttributes, InFlight, LIST_AHEAD, ListError, MAX_CHUNK, RawError, Sftp, StatusCode,
    base_name, entry, is_eof, server_error,
};
mod stage_privacy;
use stage_privacy::{StageExec, StagePrivacy};

#[cfg(test)]
mod tests;

const PRIVATE_STAGE_MODE: u32 = 0o600;
const CLEANUP_TOKEN_LEN: usize = 32;
/// The filesystem operations used by the project tree and editor over SFTP.
///
/// ADR 0041 section 3 accepts same-user symlink swaps on POSIX SFTP v3.
/// REALPATH narrows that race, and FSTAT verifies the opened file's type and size.
/// SFTP v3 has no directory-relative open.
#[derive(Clone, Debug)]
pub struct SftpProjectFs {
    sftp: Arc<Sftp>,
    root: Option<Arc<RemoteRoot>>,
    detected_family: Option<OsFamily>,
    stage_privacy: Arc<StagePrivacy>,
}

#[derive(Debug)]
struct RemoteRoot {
    original: HostPath,
    canonical: HostPath,
}

impl SftpProjectFs {
    pub(crate) fn new(sftp: Sftp) -> Self {
        Self {
            sftp: Arc::new(sftp),
            root: None,
            detected_family: None,
            stage_privacy: Arc::default(),
        }
    }

    pub(crate) async fn open(
        sftp: Sftp,
        is_windows_server: bool,
        exec: Option<Arc<dyn StageExec>>,
    ) -> Self {
        let mut fs = Self::new(sftp);
        fs.stage_privacy = Arc::new(StagePrivacy::new(exec));
        if is_windows_server {
            fs.detected_family = Some(OsFamily::Windows);
        } else if let Ok(dir) = fs.realpath(".").await {
            let family = family_of_login_dir(&dir);
            if from_sftp_path(family, &dir).is_ok() {
                fs.detected_family = Some(family);
            }
        }
        fs
    }

    fn ensure_supported(&self) -> Result<(), FsError> {
        if self.family() == OsFamily::Windows {
            return Err(windows_sftp_unsupported());
        }
        Ok(())
    }

    fn raw_error(&self, path: &str, error: RawError) -> FsError {
        self.observe_error(map_raw_error(path, error))
    }

    fn observe_error(&self, error: FsError) -> FsError {
        if matches!(error, FsError::Disconnected(_)) {
            self.sftp.mark_closed();
        }
        error
    }

    async fn realpath(&self, path: &str) -> Result<String, FsError> {
        let name = self
            .sftp
            .raw
            .realpath(path)
            .await
            .map_err(|error| self.raw_error(path, error))?;
        if super::invalid_wire_name(self.sftp.take_invalid_names(name.id).as_deref(), 0) {
            return Err(FsError::Io("remote path is not valid UTF-8".into()));
        }
        name.files
            .into_iter()
            .next()
            .map(|file| file.filename)
            .ok_or_else(|| FsError::Io(format!("no path in the SFTP reply for {path}")))
    }

    async fn resolve_existing(&self, input: &HostPath) -> Result<HostPath, FsError> {
        if let Some(root) = &self.root
            && !input.within(&root.original)
            && !input.within(&root.canonical)
        {
            return Err(FsError::EscapesRoot);
        }
        let resolved = self.realpath(input.as_str()).await?;
        let resolved = HostPath::parse(OsFamily::Posix, &resolved)
            .map_err(|error| FsError::Io(error.to_string()))?;
        if let Some(root) = &self.root
            && !resolved.within(&root.canonical)
        {
            return Err(FsError::EscapesRoot);
        }
        Ok(resolved)
    }

    async fn checked_existing(&self, path: &str) -> Result<String, FsError> {
        let input = HostPath::parse(OsFamily::Posix, path)
            .map_err(|error| FsError::Io(error.to_string()))?;
        if self.root.is_none() {
            return Ok(input.as_str().to_owned());
        }
        Ok(self.resolve_existing(&input).await?.as_str().to_owned())
    }

    async fn checked_entry(&self, path: &str) -> Result<String, FsError> {
        let input = HostPath::parse(OsFamily::Posix, path)
            .map_err(|error| FsError::Io(error.to_string()))?;
        let Some(root) = &self.root else {
            return Ok(input.as_str().to_owned());
        };
        if input == root.canonical || input == root.original {
            return Ok(self.resolve_existing(&input).await?.as_str().to_owned());
        }
        let parent = input.parent().ok_or(FsError::EscapesRoot)?;
        let name = input.file_name().ok_or(FsError::EscapesRoot)?;
        let parent = self.resolve_existing(&parent).await?;
        let entry = parent
            .join(name)
            .map_err(|error| FsError::Io(error.to_string()))?;
        Ok(entry.as_str().to_owned())
    }

    fn fs_stat(path: &str, attrs: &FileAttributes) -> FsStat {
        FsStat {
            entry: entry(base_name(path).to_owned(), attrs),
            known_size: attrs.size,
            hard_links: None,
        }
    }

    async fn file_stat(&self, path: &str, handle: &str) -> Result<FsStat, FsError> {
        let attrs = self
            .sftp
            .raw
            .fstat(handle)
            .await
            .map_err(|error| self.raw_error(path, error))?
            .attrs;
        Ok(Self::fs_stat(path, &attrs))
    }

    async fn open_regular(&self, path: &str, flags: OpenFlags) -> Result<SftpRead, FsError> {
        let path = self.checked_existing(path).await?;
        let pre = self
            .sftp
            .raw
            .stat(&path)
            .await
            .map_err(|error| self.raw_error(&path, error))?
            .attrs;
        if super::kind(&pre) != EntryKind::File {
            return Err(FsError::NotAFile(path));
        }
        let handle = self
            .open_file(&path, flags, FileAttributes::default())
            .await?;
        let opened = SftpRead {
            fs: self.clone(),
            path,
            handle: Some(handle),
        };
        if opened.stat().await?.entry.kind != EntryKind::File {
            return Err(FsError::NotAFile(opened.path.clone()));
        }
        Ok(opened)
    }

    async fn resolve_missing_kinds(
        &self,
        dir: &str,
        checked: &str,
        entries: &mut [RemoteEntry],
    ) -> Result<(), FsError> {
        let mut pending = entries
            .iter()
            .enumerate()
            .filter(|(_, listed)| {
                listed.kind == EntryKind::Other
                    && listed.mode.is_none()
                    && !listed.name.contains('/')
            })
            .map(|(index, _)| index)
            .collect::<Vec<_>>()
            .into_iter();
        let mut ahead: InFlight<(usize, String, Result<russh_sftp::protocol::Attrs, RawError>)> =
            InFlight::new();
        let mut error = None;
        loop {
            while error.is_none() && ahead.len() < LIST_AHEAD {
                let Some(index) = pending.next() else {
                    break;
                };
                let path = remote_join(checked, &entries[index].name);
                let raw = Arc::clone(&self.sftp.raw);
                ahead.push_back(tokio::spawn(async move {
                    let reply = raw.lstat(&path).await;
                    (index, path, reply)
                }));
            }
            let Some(next) = ahead.pop_front() else {
                break;
            };
            let (index, path, reply) = next
                .await
                .map_err(|_| self.observe_error(FsError::Disconnected(dir.to_owned())))?;
            if error.is_some() {
                continue;
            }
            match reply {
                Ok(stat) => {
                    let listed = &mut entries[index];
                    let mut metadata =
                        super::entry_metadata(std::mem::take(&mut listed.name), &stat.attrs);
                    metadata.uid = metadata.uid.or(listed.uid);
                    metadata.gid = metadata.gid.or(listed.gid);
                    metadata.owner = listed.owner.take();
                    metadata.group = listed.group.take();
                    *listed = metadata;
                }
                Err(raw) if has_status(&raw, StatusCode::PermissionDenied) => {
                    entries[index].kind = EntryKind::NoAccess;
                }
                Err(raw) if has_status(&raw, StatusCode::NoSuchFile) => {}
                Err(raw) => error = Some(self.raw_error(&path, raw)),
            }
        }
        error.map_or(Ok(()), Err)
    }

    async fn open_file(
        &self,
        path: &str,
        flags: OpenFlags,
        attrs: FileAttributes,
    ) -> Result<String, FsError> {
        self.sftp
            .raw
            .open(path, flags, attrs)
            .await
            .map(|h| h.handle)
            .map_err(|error| self.raw_error(path, error))
    }

    async fn close(&self, path: &str, handle: String) -> Result<(), FsError> {
        self.sftp
            .raw
            .close(handle)
            .await
            .map(drop)
            .map_err(|error| self.raw_error(path, error))
    }

    async fn read_chunk(
        &self,
        path: &str,
        handle: &str,
        offset: u64,
        len: u32,
    ) -> Result<Option<Vec<u8>>, FsError> {
        match self.sftp.raw.read(handle, offset, len).await {
            Ok(reply) if !reply.data.is_empty() && reply.data.len() <= len as usize => {
                Ok(Some(reply.data))
            }
            Ok(_) => Err(FsError::Io(format!("invalid SFTP read length for {path}"))),
            Err(error) if is_eof(&error) => Ok(None),
            Err(error) => Err(self.raw_error(path, error)),
        }
    }

    async fn read_chunks(
        &self,
        path: &str,
        handle: &str,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, FsError> {
        let mut bytes = Vec::new();
        while (bytes.len() as u64) < len {
            let received = bytes.len() as u64;
            let at = offset
                .checked_add(received)
                .ok_or_else(|| FsError::Io("SFTP read offset overflow".into()))?;
            let count = u32::try_from(len - received)
                .unwrap_or(u32::MAX)
                .min(self.sftp.read_len);
            let Some(chunk) = self.read_chunk(path, handle, at, count).await? else {
                break;
            };
            bytes.extend(chunk);
        }
        Ok(bytes)
    }

    async fn open_staged(&self, path: &str) -> Result<String, FsError> {
        self.create_file(
            path,
            FileAttributes {
                permissions: Some(PRIVATE_STAGE_MODE),
                ..FileAttributes::default()
            },
        )
        .await
    }

    async fn create_file(&self, path: &str, attrs: FileAttributes) -> Result<String, FsError> {
        match self
            .sftp
            .raw
            .open(
                path,
                OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
                attrs,
            )
            .await
        {
            Ok(handle) => Ok(handle.handle),
            Err(error) => Err(self.create_error(path, error).await),
        }
    }

    async fn create_error(&self, path: &str, error: RawError) -> FsError {
        // Version 3 has no dedicated "already exists" status.
        if has_status(&error, StatusCode::Failure) {
            match self.sftp.raw.lstat(path).await {
                Ok(_) => return FsError::AlreadyExists(path.to_owned()),
                Err(probe) => {
                    let probe = self.raw_error(path, probe);
                    if matches!(probe, FsError::Disconnected(_)) {
                        return probe;
                    }
                }
            }
        }
        self.raw_error(path, error)
    }

    async fn ensure_absent(&self, path: &str) -> Result<(), FsError> {
        match self.sftp.raw.lstat(path).await {
            Ok(_) => Err(FsError::AlreadyExists(path.to_owned())),
            Err(error) if has_status(&error, StatusCode::NoSuchFile) => Ok(()),
            Err(error) => Err(self.raw_error(path, error)),
        }
    }

    async fn write_chunks(&self, stage: &mut SftpStage, data: &[u8]) -> Result<(), FsError> {
        let mut offset = 0;
        for chunk in data.chunks(self.sftp.write_len as usize) {
            offset = stage.write_chunk(offset, chunk.to_vec()).await?;
        }
        Ok(())
    }

    async fn copy_chunks(&self, source: &SftpRead, stage: &mut SftpStage) -> Result<(), FsError> {
        let count = MAX_CHUNK.min(self.sftp.read_len).min(self.sftp.write_len);
        let mut offset = 0;
        let handle = source.handle()?;
        if self.sftp.copy_data {
            // draft-ietf-secsh-filexfer-extensions: two SSH strings and three
            // uint64 offsets/length. Zero length requests copying through EOF.
            let mut payload = Vec::new();
            for (index, value) in [handle, stage.handle()].into_iter().enumerate() {
                let length = u32::try_from(value.len())
                    .map_err(|_| FsError::Io("invalid SFTP handle".into()))?;
                payload.extend(length.to_be_bytes());
                payload.extend(value.as_bytes());
                payload.extend(0_u64.to_be_bytes());
                if index == 0 {
                    payload.extend(0_u64.to_be_bytes());
                }
            }
            // Copy to EOF has no predeclared bound, even when a previous
            // FSTAT included a size: the source may grow during the request.
            // Cleanup still requires the private stage identity or a random
            // marker written through its handle before removing the pathname.
            stage.pending.written_range = Some((0, u64::MAX));
            match self.sftp.raw.extended("copy-data", payload).await {
                Ok(Packet::Status(status)) if status.status_code == StatusCode::Ok => {
                    return Ok(());
                }
                Ok(Packet::Status(status)) | Err(RawError::Status(status))
                    if status.status_code == StatusCode::OpUnsupported =>
                {
                    stage.pending.written_range = Some((0, 0));
                }
                Ok(Packet::Status(status)) => {
                    return Err(self.raw_error(&source.path, RawError::Status(status)));
                }
                Err(error) => return Err(self.raw_error(&source.path, error)),
                Ok(_) => return Err(FsError::Io("unexpected SFTP copy-data reply".into())),
            }
        }
        while let Some(chunk) = self.read_chunk(&source.path, handle, offset, count).await? {
            offset = stage.write_chunk(offset, chunk).await?;
        }
        Ok(())
    }

    async fn staged_stat(&self, path: &str, handle: &str) -> Result<FsStat, FsError> {
        if self.sftp.fsync {
            self.sftp
                .raw
                .fsync(handle)
                .await
                .map_err(|error| self.raw_error(path, error))?;
        }
        self.file_stat(path, handle).await
    }

    async fn new_stage(
        &self,
        path: &str,
        desired_mode: Option<u32>,
    ) -> Result<Box<SftpStage>, FsError> {
        let path = self.checked_entry(path).await?;
        let remote_os = self.stage_privacy.check_parent(&path, desired_mode).await?;
        let handle = self.open_staged(&path).await?;
        let mut stage = Box::new(SftpStage {
            fs: self.clone(),
            path,
            desired_mode: desired_mode.map(|mode| mode & 0o777),
            pending: StageCleanup {
                handle: Some(handle),
                stat: None,
                // Cleanup must not write a verification token before privacy is known.
                written_range: None,
                verify_nonce: None,
                alternate_mode: None,
            },
        });
        let verified = async {
            stage.verify_private_handle(0).await?;
            if remote_os.checks_acl(desired_mode) {
                stage.probe_acl(remote_os).await?;
            }
            Ok(())
        }
        .await;
        if let Err(primary) = verified {
            return Err(stage.cleanup_after_error(primary).await);
        }
        stage.pending.stat = None;
        stage.pending.written_range = Some((0, 0));
        Ok(stage)
    }

    async fn lstat_wire(&self, path: &str) -> Result<FileAttributes, FsError> {
        self.sftp
            .raw
            .lstat(path)
            .await
            .map(|reply| reply.attrs)
            .map_err(|error| self.raw_error(path, error))
    }

    fn ensure_replace_supported(&self, to: &str) -> Result<(), FsError> {
        if !self.sftp.posix_rename {
            return Err(cannot_replace(
                to,
                "server does not support posix-rename@openssh.com",
            ));
        }
        Ok(())
    }

    async fn replace(&self, from: &str, to: &str) -> Result<(), FsError> {
        self.ensure_replace_supported(to)?;
        let target = match self.sftp.raw.lstat(to).await {
            Ok(target) => target.attrs,
            Err(error) if has_status(&error, StatusCode::NoSuchFile) => {
                return self
                    .sftp
                    .raw
                    .rename(from, to)
                    .await
                    .map(drop)
                    .map_err(|error| self.raw_error(to, error));
            }
            Err(error) => return Err(self.raw_error(to, error)),
        };
        if super::kind(&target) == EntryKind::Dir {
            return Err(FsError::NotAFile(to.to_owned()));
        }
        let source = self.lstat_wire(from).await?;
        check_replacement_owner(&source, &target, to)?;
        self.sftp
            .posix_rename(from, to)
            .await
            .map_err(|error| self.raw_error(to, error))
    }
    async fn verify_stage(&self, path: &str, staged: &FsStat) -> Result<FileAttributes, FsError> {
        let changed = || FsError::CannotReplace {
            path: path.to_owned(),
            reason: "staged file changed before publication".into(),
        };
        let current = self.lstat_wire(path).await.map_err(|_| changed())?;
        if !same_stage_identity(staged, &Self::fs_stat(path, &current)) {
            return Err(changed());
        }
        Ok(current)
    }

    async fn set_handle_mode(&self, path: &str, handle: &str, mode: u32) -> Result<(), FsError> {
        self.sftp
            .raw
            .fsetstat(
                handle,
                FileAttributes {
                    permissions: Some(mode),
                    ..FileAttributes::default()
                },
            )
            .await
            .map(drop)
            .map_err(|error| self.raw_error(path, error))
    }

    async fn rollback_closed_stage(
        &self,
        path: &str,
        expected: &mut FsStat,
    ) -> Result<Option<FsError>, FsError> {
        let mut opened = self
            .open_file(path, OpenFlags::READ, FileAttributes::default())
            .await;
        if matches!(opened, Err(FsError::PermissionDenied(_))) {
            opened = self
                .open_file(path, OpenFlags::WRITE, FileAttributes::default())
                .await;
        }
        let handle = match opened {
            Ok(handle) => handle,
            // Unlinking depends on directory access. The caller will verify
            // the unchanged stage again before unlinking it.
            Err(error @ FsError::PermissionDenied(_)) => return Ok(Some(error)),
            Err(error @ (FsError::NotFound(_) | FsError::Disconnected(_))) => return Err(error),
            Err(error) => {
                return Ok(Some(cannot_replace(
                    path,
                    &format!(
                        "could not open stage for permission rollback: {error} (permissions may remain widened)"
                    ),
                )));
            }
        };
        let verification = match self.file_stat(path, &handle).await {
            Ok(stat) if stat == *expected => None,
            Ok(_) => Some(cannot_replace(
                path,
                "staged file changed before permission rollback",
            )),
            Err(error) => Some(cannot_replace(
                path,
                &format!("could not verify stage for permission rollback: {error}"),
            )),
        };
        if let Some(error) = verification {
            let _ = self.close(path, handle).await;
            return Err(error);
        }
        let mut rollback = self
            .set_handle_mode(path, &handle, PRIVATE_STAGE_MODE)
            .await
            .err();
        match self.file_stat(path, &handle).await {
            Ok(stat) if stat.entry.mode == Some(PRIVATE_STAGE_MODE) => {
                expected.entry.mode = Some(PRIVATE_STAGE_MODE);
            }
            Ok(_) => {
                rollback.get_or_insert_with(|| cannot_replace(path,
                    "the server did not restore private stage permissions; permissions may remain widened"));
            }
            Err(error) => {
                rollback.get_or_insert(error);
                expected.entry.mode = Some(PRIVATE_STAGE_MODE);
            }
        }
        self.close(path, handle).await.map_err(|error| {
            with_rollback_failure(
                cannot_replace(
                    path,
                    &format!("could not close the permission rollback handle: {error}"),
                ),
                rollback.as_ref(),
            )
        })?;
        Ok(rollback)
    }

    async fn write_cleanup_token(
        &self,
        handle: &str,
        (acknowledged, attempted): (u64, u64),
    ) -> Option<CleanupToken> {
        let mut bytes = [0_u8; CLEANUP_TOKEN_LEN];
        SysRng.try_fill_bytes(&mut bytes).ok()?;
        self.sftp.raw.write(handle, 0, bytes.to_vec()).await.ok()?;
        Some(CleanupToken {
            min_size: acknowledged.max(CLEANUP_TOKEN_LEN as u64),
            max_size: attempted.max(CLEANUP_TOKEN_LEN as u64),
            bytes,
        })
    }

    async fn matches_stage_nonce(
        &self,
        path: &str,
        nonce: &[u8; CLEANUP_TOKEN_LEN],
    ) -> Result<bool, FsError> {
        // The caller verified the pathname with LSTAT. This check also works
        // when the server refuses FSTAT on read handles.
        let handle = self
            .open_file(path, OpenFlags::READ, FileAttributes::default())
            .await?;
        let opened = Box::new(SftpRead {
            fs: self.clone(),
            path: path.to_owned(),
            handle: Some(handle),
        });
        let result = self
            .read_chunks(path, opened.handle()?, 0, CLEANUP_TOKEN_LEN as u64)
            .await;
        let closed = opened.close().await;
        result.and_then(|bytes| closed.map(|()| bytes == *nonce))
    }

    async fn verify_stage_for_cleanup(
        &self,
        path: &str,
        pending: StageCleanup,
        current: &FsStat,
        cleanup_token: Option<&CleanupToken>,
    ) -> Result<(), FsError> {
        let unverified = || cannot_replace(path, "staged file could not be verified for cleanup");
        if current.entry.kind != EntryKind::File {
            return Err(unverified());
        }
        let nonce = if let Some(mut stat) = pending.stat {
            if pending.alternate_mode.is_some() && current.entry.mode == pending.alternate_mode {
                stat.entry.mode = pending.alternate_mode;
            }
            if !same_stage_identity(&stat, current) {
                return Err(unverified());
            }
            if let Some(ref nonce) = pending.verify_nonce
                && stat.known_size == Some(CLEANUP_TOKEN_LEN as u64)
            {
                nonce
            } else {
                return Ok(());
            }
        } else {
            let token = cleanup_token.ok_or_else(unverified)?;
            if !current
                .known_size
                .is_some_and(|size| (token.min_size..=token.max_size).contains(&size))
                || current.entry.mode.map(|mode| mode & 0o777) != Some(PRIVATE_STAGE_MODE)
            {
                return Err(unverified());
            }
            &token.bytes
        };
        if !self
            .matches_stage_nonce(path, nonce)
            .await
            .map_err(|_| unverified())?
            || Self::fs_stat(
                path,
                &self.lstat_wire(path).await.map_err(|_| unverified())?,
            ) != *current
        {
            return Err(unverified());
        }
        Ok(())
    }

    async fn rollback_open_stage(
        &self,
        path: &str,
        handle: &str,
        pending: &mut StageCleanup,
    ) -> Option<FsError> {
        // The pathname may now belong to a different file.
        let mut rollback = self
            .set_handle_mode(path, handle, PRIVATE_STAGE_MODE)
            .await
            .err();
        match self.file_stat(path, handle).await {
            Ok(stat) if rollback.is_none() && stat.entry.mode != Some(PRIVATE_STAGE_MODE) => {
                rollback = Some(cannot_replace(
                    path,
                    "the server did not restore private stage permissions; permissions may remain widened",
                ));
                pending.stat = Some(stat);
                pending.alternate_mode = None;
            }
            Ok(stat) => {
                if stat.entry.mode == Some(PRIVATE_STAGE_MODE) {
                    rollback = None;
                }
                pending.stat = Some(stat);
                pending.alternate_mode = None;
            }
            Err(_) if rollback.is_none() => {
                // LSTAT below still verifies this expected mode and the
                // staged file's other metadata before removing it.
                if let Some(stat) = &mut pending.stat {
                    stat.entry.mode = Some(PRIVATE_STAGE_MODE);
                }
                pending.alternate_mode = None;
            }
            Err(_) => {}
        }
        rollback
    }

    // A successful removal can still carry a failed permission rollback.
    async fn cleanup_stage(
        &self,
        path: &str,
        mut pending: StageCleanup,
    ) -> Result<Option<FsError>, FsError> {
        let mut cleanup_token = None;
        let mut rollback = None;
        let closed_before_cleanup = pending.handle.is_none();
        let unverified_create = pending.handle.is_some() && pending.written_range.is_none();
        if let Some(handle) = pending.handle.take() {
            if pending.alternate_mode.is_some() {
                rollback = self.rollback_open_stage(path, &handle, &mut pending).await;
            }
            if pending.stat.is_none() {
                pending.stat = self.file_stat(path, &handle).await.ok();
            }
            if pending.stat.is_none()
                && !unverified_create
                && let Some(written_range) = pending.written_range
            {
                // Mark the open file regardless of what now occupies its pathname.
                cleanup_token = self.write_cleanup_token(&handle, written_range).await;
            }
            let _ = self.close(path, handle).await;
        }
        if unverified_create
            && !pending.stat.as_ref().is_some_and(|stat| {
                stat.entry.kind == EntryKind::File && stat.known_size == Some(0)
            })
        {
            return Err(cannot_replace(
                path,
                "could not verify an empty staged file for cleanup",
            ));
        }
        let checked = self
            .checked_entry(path)
            .await
            .map_err(|error| with_rollback_failure(error, rollback.as_ref()))?;
        let current = match self.lstat_wire(&checked).await {
            Ok(current) => Self::fs_stat(&checked, &current),
            Err(FsError::NotFound(_)) => return Ok(rollback),
            Err(error) => return Err(with_rollback_failure(error, rollback.as_ref())),
        };
        let needs_path_rollback = closed_before_cleanup
            && pending
                .alternate_mode
                .is_some_and(|mode| mode != PRIVATE_STAGE_MODE && current.entry.mode == Some(mode));
        self.verify_stage_for_cleanup(&checked, pending, &current, cleanup_token.as_ref())
            .await
            .map_err(|error| with_rollback_failure(error, rollback.as_ref()))?;
        if needs_path_rollback {
            let mut expected = current.clone();
            rollback = match self.rollback_closed_stage(&checked, &mut expected).await {
                Ok(rollback) => rollback,
                Err(FsError::NotFound(_)) => return Ok(None),
                Err(error) => return Err(error),
            };
            match self.lstat_wire(&checked).await {
                Ok(attrs) => {
                    let actual = Self::fs_stat(&checked, &attrs);
                    if !(same_stage_identity(&expected, &actual)
                        || rollback.is_some() && same_stage_identity(&current, &actual))
                    {
                        return Err(with_rollback_failure(
                            cannot_replace(
                                &checked,
                                "staged file metadata changed after permission rollback; permissions may remain widened",
                            ),
                            rollback.as_ref(),
                        ));
                    }
                }
                Err(FsError::NotFound(_)) => return Ok(rollback),
                Err(error) => return Err(with_rollback_failure(error, rollback.as_ref())),
            }
        }
        match self.sftp.raw.remove(&checked).await {
            Ok(_) => Ok(rollback),
            Err(error) if has_status(&error, StatusCode::NoSuchFile) => Ok(rollback),
            Err(error) => {
                let error = self.raw_error(&checked, error);
                if let Some(rollback) = rollback {
                    return Err(FsError::Io(format!(
                        "{checked}: remove failed: {error}; permissions may remain widened after rollback failed: {rollback}"
                    )));
                }
                Err(error)
            }
        }
    }
}

fn with_rollback_failure(error: FsError, rollback: Option<&FsError>) -> FsError {
    if let Some(rollback) = rollback {
        return FsError::Io(format!(
            "{error}; permissions may remain widened after rollback failed: {rollback}"
        ));
    }
    error
}

fn cannot_replace(path: &str, reason: &str) -> FsError {
    FsError::CannotReplace {
        path: path.to_owned(),
        reason: reason.into(),
    }
}

fn windows_sftp_unsupported() -> FsError {
    FsError::Unsupported(
        "project file operations over SFTP to Windows hosts are unsupported because SFTP v3 cannot verify Windows directory junctions or enforce private Windows ACLs".into(),
    )
}

fn replacement_metadata_matches(expected: Option<u32>, actual: Option<u32>) -> bool {
    expected.is_some() && expected == actual
}

fn same_stage_identity(expected: &FsStat, current: &FsStat) -> bool {
    expected.known_size.is_some() && expected.entry.mode.is_some() && expected == current
}

fn check_replacement_owner(
    source: &FileAttributes,
    target: &FileAttributes,
    path: &str,
) -> Result<(), FsError> {
    if !replacement_metadata_matches(source.uid, target.uid)
        || !replacement_metadata_matches(source.gid, target.gid)
    {
        return Err(cannot_replace(
            path,
            "owner or group differs or is unavailable",
        ));
    }
    Ok(())
}

struct CleanupToken {
    min_size: u64,
    max_size: u64,
    bytes: [u8; CLEANUP_TOKEN_LEN],
}

#[derive(Clone)]
struct StageCleanup {
    handle: Option<String>,
    stat: Option<FsStat>,
    written_range: Option<(u64, u64)>,
    verify_nonce: Option<[u8; CLEANUP_TOKEN_LEN]>,
    alternate_mode: Option<u32>,
}

struct SftpStage {
    fs: SftpProjectFs,
    path: String,
    desired_mode: Option<u32>,
    pending: StageCleanup,
}

impl SftpStage {
    fn handle(&self) -> &str {
        self.pending
            .handle
            .as_deref()
            .expect("unpublished stage owns the open handle")
    }

    async fn verify_private_handle(&mut self, size: u64) -> Result<(), FsError> {
        let stat = self
            .fs
            .file_stat(&self.path, self.handle())
            .await
            .map_err(|error| {
                cannot_replace(
                    &self.path,
                    &format!("cannot verify the open staged file: {error}"),
                )
            })?;
        let valid = stat.entry.kind == EntryKind::File
            && stat.entry.mode.map(|mode| mode & 0o777) == Some(PRIVATE_STAGE_MODE)
            && stat.known_size == Some(size);
        self.pending.stat = Some(stat);
        if valid {
            Ok(())
        } else {
            Err(cannot_replace(
                &self.path,
                "the open staged file has an unexpected type, size, or mode",
            ))
        }
    }

    async fn probe_acl(&mut self, os: stage_privacy::RemoteOs) -> Result<(), FsError> {
        let mut nonce = [0; CLEANUP_TOKEN_LEN];
        SysRng.try_fill_bytes(&mut nonce).map_err(|_| {
            cannot_replace(
                &self.path,
                "cannot generate a staged file verification nonce",
            )
        })?;
        let size = CLEANUP_TOKEN_LEN as u64;
        // The server can write some of the nonce before reporting an error.
        // Cleanup must ask the handle for fresh metadata in that case.
        self.pending.stat = None;
        self.pending.verify_nonce = None;
        self.pending.written_range = Some((0, size));
        self.fs
            .sftp
            .raw
            .write(self.handle(), 0, nonce.to_vec())
            .await
            .map_err(|error| {
                cannot_replace(
                    &self.path,
                    &format!("cannot write the stage verification nonce: {error}"),
                )
            })?;
        self.pending.written_range = Some((size, size));
        self.verify_private_handle(size).await?;
        self.pending.verify_nonce = Some(nonce);
        self.fs
            .stage_privacy
            .check_stage_nonce_acl(&self.path, os, &nonce)
            .await?;
        // The truncate can take effect even if its reply is lost.
        self.pending.stat = None;
        self.pending.verify_nonce = None;
        self.pending.written_range = Some((0, size));
        self.fs
            .sftp
            .raw
            .fsetstat(
                self.handle(),
                FileAttributes {
                    size: Some(0),
                    ..FileAttributes::default()
                },
            )
            .await
            .map_err(|error| {
                cannot_replace(
                    &self.path,
                    &format!("cannot reset the staged file after verification: {error}"),
                )
            })?;
        self.verify_private_handle(0).await?;
        self.pending.written_range = Some((0, 0));
        Ok(())
    }

    async fn write_chunk(&mut self, offset: u64, chunk: Vec<u8>) -> Result<u64, FsError> {
        let next = offset
            .checked_add(chunk.len() as u64)
            .ok_or_else(|| FsError::Io("SFTP write offset overflow".into()))?;
        self.pending.written_range = Some((offset, next));
        self.fs
            .sftp
            .raw
            .write(self.handle(), offset, chunk)
            .await
            .map_err(|error| self.fs.raw_error(&self.path, error))?;
        self.pending.written_range = Some((next, next));
        Ok(next)
    }

    async fn seal(&mut self, written: Result<(), FsError>) -> Result<(), FsError> {
        let result = async {
            written?;
            self.pending.stat = Some(self.fs.staged_stat(&self.path, self.handle()).await?);
            Ok(())
        }
        .await;
        match result {
            Ok(()) => Ok(()),
            Err(primary) => Err(self.cleanup_after_error(primary).await),
        }
    }

    async fn cleanup(&mut self) -> Result<Option<FsError>, FsError> {
        let result = self
            .fs
            .cleanup_stage(&self.path, self.pending.clone())
            .await;
        self.pending.handle.take();
        self.pending.stat.take();
        self.pending.written_range.take();
        self.pending.verify_nonce.take();
        self.pending.alternate_mode = None;
        result
    }

    async fn cleanup_after_error(&mut self, mut primary: FsError) -> FsError {
        if self.pending.handle.is_none() && self.pending.stat.is_none() {
            return primary;
        }
        let details = match self.cleanup().await {
            Ok(None) => return primary,
            Ok(Some(rollback)) => format!(
                "; permission rollback failed before removing the staged file at {}: {rollback}",
                self.path
            ),
            Err(cleanup) => format!("; staged file may remain at {}: {cleanup}", self.path),
        };
        match &mut primary {
            FsError::CannotReplace { reason, .. }
            | FsError::NotFound(reason)
            | FsError::PermissionDenied(reason)
            | FsError::AlreadyExists(reason)
            | FsError::NotADirectory(reason)
            | FsError::NotAFile(reason)
            | FsError::Disconnected(reason)
            | FsError::Io(reason) => reason.push_str(&details),
            _ => return FsError::Io(format!("{primary}{details}")),
        }
        primary
    }

    async fn check_publish_replace(
        &self,
        from: &str,
        to: &str,
        expected: PublishTarget,
    ) -> Result<(), FsError> {
        self.fs.ensure_replace_supported(to)?;
        let source = self.fs.verify_stage(from, self.stat()).await?;
        let target = self.fs.lstat_wire(to).await?;
        let kind = super::kind(&target);
        if kind != expected.kind {
            return Err(cannot_replace(to, "target type changed before replacement"));
        }
        if kind == EntryKind::File {
            let mode = target.permissions.map(|mode| mode & 0o777);
            if !replacement_metadata_matches(expected.mode, mode)
                || !replacement_metadata_matches(self.desired_mode, mode)
            {
                return Err(cannot_replace(
                    to,
                    "target permissions changed before replacement",
                ));
            }
        }
        if kind == EntryKind::Dir {
            return Err(FsError::NotAFile(to.to_owned()));
        }
        check_replacement_owner(&source, &target, to)
    }

    async fn check_publish(
        &self,
        from: &str,
        to: &str,
        expected: Option<PublishTarget>,
    ) -> Result<(), FsError> {
        if let Some(expected) = expected {
            self.check_publish_replace(from, to, expected).await
        } else {
            self.fs.ensure_absent(to).await?;
            self.fs.verify_stage(from, self.stat()).await?;
            Ok(())
        }
    }

    fn publish(
        mut self: Box<Self>,
        to: &str,
        expected: Option<PublishTarget>,
        admit: Option<Admission>,
    ) -> BoxFuture<'static, Result<(), FsError>> {
        let to = to.to_owned();
        Box::pin(async move {
            let result = async {
                let from = self.fs.checked_entry(&self.path).await?;
                let to = self.fs.checked_entry(&to).await?;
                let replace = expected.is_some();
                self.check_publish(&from, &to, expected).await?;
                if let Some(mode) = self.desired_mode
                    && self.stat().entry.mode != Some(mode)
                {
                    self.pending.alternate_mode = Some(mode);
                    self.fs.set_handle_mode(&from, self.handle(), mode).await?;
                    let stat = self.fs.file_stat(&from, self.handle()).await?;
                    let mut expected = self.stat().clone();
                    expected.entry.mode = Some(mode);
                    if !same_stage_identity(&expected, &stat) {
                        return Err(cannot_replace(
                            &from,
                            "could not verify the staged file after setting its permissions",
                        ));
                    }
                    self.pending.stat = Some(stat);
                    self.fs.verify_stage(&from, self.stat()).await?;
                }
                // CLOSE can report deferred write failures. Once publication
                // begins, cleanup must only address the unpublished pathname.
                let handle = self
                    .pending
                    .handle
                    .take()
                    .expect("stage owns the open handle");
                self.fs.close(&self.path, handle).await?;
                self.check_publish(&from, &to, expected).await?;
                // The last word, with nothing awaited between it and the
                // rename: a host guarded since the policy was read keeps the
                // original, and the staged file is removed.
                if let Some(admit) = admit {
                    admit().map_err(FsError::NotAdmitted)?;
                }
                let renamed = if replace {
                    self.fs.sftp.posix_rename(&from, &to).await
                } else {
                    self.fs.sftp.raw.rename(&from, &to).await.map(drop)
                };
                if let Err(error) = renamed {
                    return Err(if replace {
                        self.fs.raw_error(&to, error)
                    } else {
                        self.fs.create_error(&to, error).await
                    });
                }
                Ok(())
            }
            .await;
            match result {
                Ok(()) => {
                    self.pending.stat.take();
                    Ok(())
                }
                Err(primary) => Err(self.cleanup_after_error(primary).await),
            }
        })
    }
}

impl Drop for SftpStage {
    fn drop(&mut self) {
        if (self.pending.handle.is_some() || self.pending.stat.is_some())
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let (fs, path, pending) = (self.fs.clone(), self.path.clone(), self.pending.clone());
            runtime.spawn(async move {
                let _ = fs.cleanup_stage(&path, pending).await;
            });
        }
    }
}

impl ProjectStage for SftpStage {
    fn stat(&self) -> &FsStat {
        self.pending
            .stat
            .as_ref()
            .expect("sealed stage has metadata")
    }

    fn publish_replace_if(
        self: Box<Self>,
        to: &str,
        expected: PublishTarget,
        admit: Option<Admission>,
    ) -> BoxFuture<'static, Result<(), FsError>> {
        self.publish(to, Some(expected), admit)
    }

    fn publish_no_replace(self: Box<Self>, to: &str) -> BoxFuture<'static, Result<(), FsError>> {
        self.publish(to, None, None)
    }

    fn discard(mut self: Box<Self>) -> BoxFuture<'static, Result<(), FsError>> {
        Box::pin(async move { self.cleanup().await.map(drop) })
    }
}

struct SftpRead {
    fs: SftpProjectFs,
    path: String,
    handle: Option<String>,
}

impl SftpRead {
    fn handle(&self) -> Result<&str, FsError> {
        self.handle
            .as_deref()
            .ok_or_else(|| FsError::Io("SFTP handle is closed".into()))
    }

    fn begin_close(&mut self) -> Option<tokio::task::JoinHandle<Result<(), FsError>>> {
        let handle = self.handle.take()?;
        let fs = self.fs.clone();
        let path = self.path.clone();
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        Some(runtime.spawn(async move { fs.close(&path, handle).await }))
    }
}

impl Drop for SftpRead {
    fn drop(&mut self) {
        self.begin_close();
    }
}

impl ProjectReadHandle for SftpRead {
    fn stat(&self) -> BoxFuture<'_, Result<FsStat, FsError>> {
        Box::pin(async { self.fs.file_stat(&self.path, self.handle()?).await })
    }

    fn read_at(&self, offset: u64, len: u64) -> BoxFuture<'_, Result<Vec<u8>, FsError>> {
        Box::pin(async move {
            self.fs
                .read_chunks(&self.path, self.handle()?, offset, len)
                .await
        })
    }

    fn close(mut self: Box<Self>) -> BoxFuture<'static, Result<(), FsError>> {
        let closed = self.begin_close();
        Box::pin(async move {
            match closed {
                Some(task) => task.await.map_err(|error| FsError::Io(error.to_string()))?,
                None => Ok(()),
            }
        })
    }
}

fn has_status(error: &RawError, code: StatusCode) -> bool {
    matches!(error, RawError::Status(status) if status.status_code == code)
}

fn map_raw_error(path: &str, error: RawError) -> FsError {
    if let RawError::Status(status) = &error {
        match status.status_code {
            StatusCode::NoSuchFile => return FsError::NotFound(path.to_owned()),
            StatusCode::PermissionDenied => return FsError::PermissionDenied(path.to_owned()),
            StatusCode::NoConnection | StatusCode::ConnectionLost => {
                return FsError::Disconnected(path.to_owned());
            }
            _ => {}
        }
    }
    mapped_error(path, server_error(error))
}

fn mapped_error(path: &str, error: SftpError) -> FsError {
    match error {
        SftpError::Closed => FsError::Disconnected(path.to_owned()),
        SftpError::TooMany(limit) => FsError::TooManyEntries(limit),
        error => FsError::Io(format!("{path}: {error}")),
    }
}

impl ProjectFs for SftpProjectFs {
    fn is_open(&self) -> bool {
        self.sftp.is_open()
    }

    fn closed(&self) -> BoxFuture<'static, ()> {
        self.sftp.closed()
    }

    fn bind_root(
        self: Arc<Self>,
        root: &str,
    ) -> BoxFuture<'_, Result<Arc<dyn ProjectFs>, FsError>> {
        Box::pin(async move {
            let family = self
                .detected_family
                .unwrap_or_else(|| family_of_login_dir(root));
            if family == OsFamily::Windows {
                return Err(windows_sftp_unsupported());
            }
            let original = HostPath::parse(OsFamily::Posix, root)
                .map_err(|error| FsError::Io(error.to_string()))?;
            let wire = self.realpath(original.as_str()).await?;
            if self.detected_family.is_none() && family_of_login_dir(&wire) == OsFamily::Windows {
                return Err(windows_sftp_unsupported());
            }
            let canonical = HostPath::parse(OsFamily::Posix, &wire)
                .map_err(|error| FsError::Io(error.to_string()))?;
            Ok(Arc::new(Self {
                sftp: Arc::clone(&self.sftp),
                root: Some(Arc::new(RemoteRoot {
                    original,
                    canonical,
                })),
                detected_family: self.detected_family,
                stage_privacy: Arc::clone(&self.stage_privacy),
            }) as Arc<dyn ProjectFs>)
        })
    }

    fn family(&self) -> OsFamily {
        self.detected_family.unwrap_or(OsFamily::Posix)
    }

    fn canonicalize<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<String, FsError>> {
        Box::pin(async move {
            self.ensure_supported()?;
            let input = HostPath::parse(OsFamily::Posix, path)
                .map_err(|error| FsError::Io(error.to_string()))?;
            Ok(self.resolve_existing(&input).await?.as_str().to_owned())
        })
    }

    fn stat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<FsStat, FsError>> {
        Box::pin(async move {
            self.ensure_supported()?;
            let checked = self.checked_existing(path).await?;
            let attrs = self
                .sftp
                .raw
                .stat(&checked)
                .await
                .map_err(|error| self.raw_error(path, error))?
                .attrs;
            Ok(Self::fs_stat(path, &attrs))
        })
    }

    fn lstat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<FsStat, FsError>> {
        Box::pin(async move {
            self.ensure_supported()?;
            let checked = self.checked_entry(path).await?;
            let attrs = self
                .sftp
                .raw
                .lstat(&checked)
                .await
                .map_err(|error| self.raw_error(path, error))?
                .attrs;
            Ok(Self::fs_stat(path, &attrs))
        })
    }

    fn list<'a>(&'a self, dir: &'a str) -> BoxFuture<'a, Result<Vec<RemoteEntry>, FsError>> {
        Box::pin(async move {
            self.ensure_supported()?;
            let checked = self.checked_existing(dir).await?;
            let mut entries = self
                .sftp
                .list_dir(&checked)
                .await
                .map_err(|error| match error {
                    ListError::Raw(error) => self.raw_error(dir, error),
                    error => self.observe_error(mapped_error(dir, error.into())),
                })?;
            self.resolve_missing_kinds(dir, &checked, &mut entries)
                .await?;
            Ok(entries)
        })
    }

    fn open_read<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Box<dyn ProjectReadHandle>, FsError>> {
        Box::pin(async move {
            self.ensure_supported()?;
            Ok(Box::new(self.open_regular(path, OpenFlags::READ).await?)
                as Box<dyn ProjectReadHandle>)
        })
    }

    fn probe_writable<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        Box::pin(async move {
            self.ensure_supported()?;
            Box::new(self.open_regular(path, OpenFlags::WRITE).await?)
                .close()
                .await
        })
    }

    fn write_staged<'a>(
        &'a self,
        path: &'a str,
        data: &'a [u8],
        mode: Option<u32>,
    ) -> BoxFuture<'a, Result<Box<dyn ProjectStage>, FsError>> {
        Box::pin(async move {
            self.ensure_supported()?;
            let mut stage = self.new_stage(path, mode).await?;
            let written = self.write_chunks(&mut stage, data).await;
            stage.seal(written).await?;
            Ok(stage as Box<dyn ProjectStage>)
        })
    }

    fn copy_to_staged<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
        mode: Option<u32>,
    ) -> BoxFuture<'a, Result<Box<dyn ProjectStage>, FsError>> {
        Box::pin(async move {
            self.ensure_supported()?;
            let source = Box::new(self.open_regular(from, OpenFlags::READ).await?);
            let mut stage = self.new_stage(to, mode).await?;
            let copied = self.copy_chunks(&source, &mut stage).await;
            let source_closed = source.close().await;
            stage.seal(copied.and(source_closed)).await?;
            Ok(stage as Box<dyn ProjectStage>)
        })
    }

    fn rename_no_replace<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
    ) -> BoxFuture<'a, Result<(), FsError>> {
        Box::pin(async move {
            self.ensure_supported()?;
            let from = &self.checked_entry(from).await?;
            let to = &self.checked_entry(to).await?;
            self.ensure_absent(to).await?;
            match self.sftp.raw.rename(from, to).await {
                Ok(_) => Ok(()),
                Err(error) => Err(self.create_error(to, error).await),
            }
        })
    }

    fn rename_replace<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
    ) -> BoxFuture<'a, Result<(), FsError>> {
        Box::pin(async move {
            self.ensure_supported()?;
            let from = self.checked_entry(from).await?;
            let to = self.checked_entry(to).await?;
            self.replace(&from, &to).await
        })
    }

    fn mkdir<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        Box::pin(async move {
            self.ensure_supported()?;
            let path = &self.checked_entry(path).await?;
            self.ensure_absent(path).await?;
            match self.sftp.raw.mkdir(path, FileAttributes::default()).await {
                Ok(_) => Ok(()),
                Err(error) => Err(self.create_error(path, error).await),
            }
        })
    }

    fn create_empty_file<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        Box::pin(async move {
            self.ensure_supported()?;
            let path = &self.checked_entry(path).await?;
            self.ensure_absent(path).await?;
            let handle = self.create_file(path, FileAttributes::default()).await?;
            // The server already acknowledged creation with the exclusive open.
            let _ = self.close(path, handle).await;
            Ok(())
        })
    }
}
