// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The spool of denials made without a broker (ADR 0045). The check appends
//! a record for each denial no `call` record holds; the broker drains them
//! to the desktop and removes what the desktop acknowledged.
//!
//! A record holds the epoch, a sequence number, the agent key, the time, the
//! reason code and the SHA-256 of the command: never the command, its
//! working directory or a pattern (G4). Every reader and writer takes
//! `flock(2)` on the `.lock` file first. Each operation reads the data file
//! once and writes it at most once, O(F) for F ≤ 4096 records of under 256
//! bytes, so at most about 1 MiB.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::reason::Reason;
use crate::sys;
use crate::wire::{Key, MAX_NUMBER};

/// Records past which an append trims.
pub(crate) const MAX_RECORDS: usize = 4096;
/// Records a trim keeps.
pub(crate) const KEEP_RECORDS: usize = 2048;
/// Records in one `spooled` frame.
pub(crate) const FRAME_RECORDS: usize = 1024;
/// A data file larger than this is not a spool the helper wrote: it is
/// dropped rather than read.
const MAX_FILE: u64 = 4 << 20;

/// One denial. One-letter names keep a record under 256 bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    /// The epoch of the counter that numbered it.
    pub(crate) e: Key,
    pub(crate) n: u64,
    /// The agent key, `null` when the request had none.
    pub(crate) a: Option<Key>,
    /// Host time in milliseconds since 1970.
    pub(crate) t: u64,
    pub(crate) r: String,
    /// SHA-256 of the command in hex, `null` when there was no command.
    pub(crate) d: Option<String>,
}

impl Record {
    fn valid(&self) -> bool {
        (1..=MAX_NUMBER).contains(&self.n)
            && self.t <= MAX_NUMBER
            && Reason::from_id(&self.r).is_some()
            && self.d.as_ref().is_none_or(|d| {
                d.len() == 64
                    && d.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
    }
}

/// The counter file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Counter {
    epoch: Key,
    next: u64,
    low: u64,
    dropped: u64,
}

impl Counter {
    fn fresh() -> io::Result<Self> {
        let epoch = Key::new(&sys::random_hex(16)?).ok_or_else(|| io::Error::other("epoch"))?;
        Ok(Self {
            epoch,
            next: 1,
            low: 1,
            dropped: 0,
        })
    }

    fn valid(&self) -> bool {
        self.next >= 1
            && self.next <= MAX_NUMBER
            && (1..=self.next).contains(&self.low)
            && self.dropped <= MAX_NUMBER
    }
}

/// A `spooled` frame's content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Batch {
    pub(crate) epoch: Key,
    pub(crate) records: Vec<Record>,
    /// `None` for an older epoch.
    pub(crate) dropped: Option<u64>,
    pub(crate) upto: u64,
}

/// The three files of one spool, named from the data file
/// `<device>-<host>.jsonl`.
#[derive(Debug, Clone)]
pub(crate) struct Spool {
    folder: PathBuf,
    data: PathBuf,
    next_data: PathBuf,
    counter: PathBuf,
    next_counter: PathBuf,
    lock: PathBuf,
}

impl Spool {
    /// `None` unless `data` is absolute and named `<stem>.jsonl` with a stem
    /// of lower-case hex digits and `-`.
    pub(crate) fn new(data: &Path) -> Option<Self> {
        if !data.is_absolute() {
            return None;
        }
        let name = data.file_name()?.to_str()?;
        let stem = name.strip_suffix(".jsonl")?;
        if stem.is_empty()
            || !stem
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-')
        {
            return None;
        }
        let folder = data.parent()?.to_path_buf();
        let sibling = |suffix: &str| folder.join(format!("{stem}{suffix}"));
        Some(Self {
            data: data.to_path_buf(),
            next_data: sibling(".jsonl.new"),
            counter: sibling(".seq"),
            next_counter: sibling(".seq.new"),
            lock: sibling(".lock"),
            folder,
        })
    }

    pub(crate) fn folder(&self) -> &Path {
        &self.folder
    }

    pub(crate) fn data(&self) -> &Path {
        &self.data
    }

    /// Takes the lock by `deadline`, after the folder rule holds. A check
    /// that runs before any broker creates the folder.
    fn lock(&self, deadline: Instant) -> Option<sys::Lock> {
        let _ = sys::create_private_dir(&self.folder);
        sys::check_folder(&self.folder, sys::euid()).ok()?;
        let file = sys::open_private(&self.lock, false).ok()?;
        let lock = sys::lock_until(file, deadline).ok()?;
        (Instant::now() < deadline).then_some(lock)
    }

    /// Appends a denial. Gives up, losing the record uncounted, when the
    /// lock is not taken by `deadline` or a write fails; the denial stands
    /// either way.
    pub(crate) fn append(
        &self,
        agent: Option<&Key>,
        reason: Reason,
        command: Option<&str>,
        deadline: Instant,
    ) -> io::Result<()> {
        let _lock = self
            .lock(deadline)
            .ok_or_else(|| io::Error::other("lock"))?;
        let mut counter = self.read_counter()?;
        let mut lines = self.read_lines()?;
        if lines.len() >= MAX_RECORDS {
            let removed = lines.len() - KEEP_RECORDS;
            let mut highest = None;
            for record in lines[..removed].iter().filter_map(|(_, r)| r.as_ref()) {
                if record.e == counter.epoch && record.n >= counter.low {
                    counter.dropped += 1;
                    highest = highest.max(Some(record.n));
                }
            }
            if let Some(highest) = highest {
                counter.low = counter.low.max(highest + 1);
            }
            self.write_counter(&counter)?;
            lines.drain(..removed);
            self.rewrite(lines.iter().map(|(line, _)| line.as_str()))?;
        }
        let number = counter.next;
        counter.next += 1;
        self.write_counter(&counter)?;
        let record = Record {
            e: counter.epoch,
            n: number,
            a: agent.cloned(),
            t: now_ms(),
            r: reason.id().to_owned(),
            d: command.map(digest),
        };
        let mut line = serde_json::to_vec(&record).map_err(io::Error::other)?;
        line.push(b'\n');
        sys::open_private(&self.data, true)?.write_all(&line)
    }

    /// The next batch to send: the first older epoch in file order when one
    /// is left, otherwise the current epoch's records numbered at or above
    /// `low`. At most 1024 records, lowest numbers first.
    pub(crate) fn drain(&self, deadline: Instant) -> Option<Batch> {
        let _lock = self.lock(deadline)?;
        let counter = self.read_counter().ok()?;
        let lines = self.read_lines().ok()?;
        let records = lines.into_iter().filter_map(|(_, r)| r);
        let mut older: Option<Key> = None;
        let mut batch = Vec::new();
        let mut current = Vec::new();
        for record in records {
            if record.e != counter.epoch {
                let epoch = older.get_or_insert_with(|| record.e.clone());
                if record.e == *epoch && batch.len() < FRAME_RECORDS {
                    batch.push(record);
                }
            } else if older.is_none() && record.n >= counter.low && current.len() < FRAME_RECORDS {
                current.push(record);
            }
        }
        let (epoch, records, dropped) = match older {
            Some(epoch) => (epoch, batch, None),
            None => (counter.epoch, current, Some(counter.dropped)),
        };
        let upto = records.last()?.n;
        Some(Batch {
            epoch,
            records,
            dropped,
            upto,
        })
    }

    /// Removes what the desktop acknowledged: records of `epoch` numbered at
    /// or below `upto`, and current-epoch records below `low`. Returns
    /// whether records remain to drain.
    pub(crate) fn acknowledge(&self, epoch: &Key, upto: u64, deadline: Instant) -> Option<bool> {
        let _lock = self.lock(deadline)?;
        let mut counter = self.read_counter().ok()?;
        if *epoch == counter.epoch {
            counter.low = counter.low.max(upto.saturating_add(1).min(counter.next));
            self.write_counter(&counter).ok()?;
        }
        let lines = self.read_lines().ok()?;
        let kept: Vec<String> = lines
            .into_iter()
            .filter_map(|(line, record)| {
                let record = record?;
                let acknowledged = record.e == *epoch && record.n <= upto;
                let below = record.e == counter.epoch && record.n < counter.low;
                (!acknowledged && !below).then_some(line)
            })
            .collect();
        self.rewrite(kept.iter().map(String::as_str)).ok()?;
        Some(!kept.is_empty())
    }

    /// The counter, or a new epoch when the file is missing or does not
    /// parse. A new counter is written before any record uses it.
    fn read_counter(&self) -> io::Result<Counter> {
        let parsed = read_small(&self.counter)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Counter>(&bytes).ok())
            .filter(Counter::valid);
        if let Some(counter) = parsed {
            return Ok(counter);
        }
        let counter = Counter::fresh()?;
        self.write_counter(&counter)?;
        Ok(counter)
    }

    fn write_counter(&self, counter: &Counter) -> io::Result<()> {
        let bytes = serde_json::to_vec(counter).map_err(io::Error::other)?;
        replace(&self.next_counter, &self.counter, &bytes)
    }

    /// Every line of the data file with its record, or `None` for a line
    /// that does not parse. A missing file has no lines.
    fn read_lines(&self) -> io::Result<Vec<(String, Option<Record>)>> {
        let bytes = match read_small(&self.data) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) if error.kind() == io::ErrorKind::FileTooLarge => {
                // Not a file the helper wrote: start over.
                self.rewrite(std::iter::empty())?;
                Vec::new()
            }
            Err(error) => return Err(error),
        };
        let text = String::from_utf8_lossy(&bytes);
        Ok(text
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| {
                let record = serde_json::from_str::<Record>(line)
                    .ok()
                    .filter(Record::valid);
                (line.to_owned(), record)
            })
            .collect())
    }

    /// Writes `lines` to `.jsonl.new` and renames it over the data file.
    fn rewrite<'a>(&self, lines: impl Iterator<Item = &'a str>) -> io::Result<()> {
        let mut bytes = Vec::new();
        for line in lines {
            bytes.extend_from_slice(line.as_bytes());
            bytes.push(b'\n');
        }
        replace(&self.next_data, &self.data, &bytes)
    }
}

/// Writes `bytes` to `temporary` and renames it over `path`.
fn replace(temporary: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = sys::open_private(temporary, false)?;
    file.set_len(0)?;
    file.write_all(bytes)?;
    file.sync_data()?;
    fs::rename(temporary, path)
}

/// Reads a file of at most `MAX_FILE` bytes, never through a link.
fn read_small(path: &Path) -> io::Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    if meta.len() > MAX_FILE {
        return Err(io::Error::from(io::ErrorKind::FileTooLarge));
    }
    let mut bytes = Vec::new();
    sys::open_private(path, false)?
        .take(MAX_FILE)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// SHA-256 of `command` in lower-case hex.
pub(crate) fn digest(command: &str) -> String {
    sys::hex(&Sha256::digest(command.as_bytes()))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(MAX_NUMBER))
        .min(MAX_NUMBER)
}

#[cfg(test)]
mod tests;
