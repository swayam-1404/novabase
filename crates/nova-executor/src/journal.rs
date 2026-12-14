//! Streaming WAL of atomic document transactions. A frame holds one transaction.
//!
//! The log starts with a 16-byte file header carrying the absolute logical
//! offset of its first frame. Checkpoints publish a new base, then rotate the
//! log to an empty file whose header records that base. Reclamation is ordered
//! so every crash point recovers either the old log or the rotated one.
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use nova_core::{
    error::{NovaError, Result},
    Document,
};

const MAGIC: &[u8; 4] = b"NVT1";
const FILE_MAGIC: &[u8; 4] = b"NVT2";
const HEADER: usize = 16;
const FILE_HEADER: u64 = 16;
const MAX_FRAME: usize = 64 * 1024 * 1024;
const RECLAIM: &str = "database.wal.reclaim";

pub(crate) struct Journal {
    file: File,
    path: PathBuf,
    base: u64,
    frame_start: u64,
    end: u64,
}

impl Journal {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let path = path.to_path_buf();
        // A reclamation interrupted before its rename leaves only this file.
        // It never becomes visible as the live log, so it is safe to discard.
        match fs::remove_file(path.with_file_name(RECLAIM)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        let length = file.metadata()?.len();
        let (base, frame_start) = read_file_header(&path, &file, length)?;
        let mut journal = Self {
            file,
            path,
            base,
            frame_start,
            end: base
                .checked_add(length.saturating_sub(frame_start))
                .ok_or_else(|| damage("WAL offset overflow"))?,
        };
        // Synchronize the file entry before an acknowledgement can depend on it.
        // Unix exposes explicit directory synchronization. Windows relies on its
        // file flush and filesystem metadata guarantees.
        journal.file.sync_all()?;
        #[cfg(unix)]
        File::open(
            journal
                .path
                .parent()
                .ok_or_else(|| damage("missing WAL directory"))?,
        )?
        .sync_all()?;
        journal.seek_to_end()?;
        Ok(journal)
    }

    pub(crate) fn end(&self) -> u64 {
        self.end
    }

    /// Bytes retained since the most recent reclamation base.
    pub(crate) fn retained_bytes(&self) -> u64 {
        self.end.saturating_sub(self.base)
    }

    pub(crate) fn replay(
        &mut self,
        start: u64,
        mut apply: impl FnMut(Document) -> Result<()>,
    ) -> Result<()> {
        if start < self.base {
            return Err(damage(
                "checkpoint is missing required reclaimed WAL history",
            ));
        }
        if start > self.end {
            return Err(damage("checkpoint is ahead of WAL"));
        }
        if start == self.end {
            self.seek_to_end()?;
            return Ok(());
        }
        self.file.seek(SeekFrom::Start(
            self.frame_start
                .checked_add(start - self.base)
                .ok_or_else(|| damage("WAL offset overflow"))?,
        ))?;
        let mut reader = BufReader::new(&self.file);
        let mut valid = start;
        let mut payload = Vec::new();
        while valid < self.end {
            let mut header = [0; HEADER];
            if self.end - valid < HEADER as u64 {
                break;
            }
            reader.read_exact(&mut header)?;
            let number =
                |i| u32::from_be_bytes([header[i], header[i + 1], header[i + 2], header[i + 3]]);
            if &header[..4] != MAGIC || crc32fast::hash(&header[..12]) != number(12) {
                return Err(damage("invalid WAL header"));
            }
            let len = number(4) as usize;
            if !(4..=MAX_FRAME).contains(&len) {
                return Err(damage("invalid WAL transaction length"));
            }
            if self.end - valid - (HEADER as u64) < len as u64 {
                break;
            }
            payload.resize(len, 0);
            reader.read_exact(&mut payload)?;
            if crc32fast::hash(&payload) != number(8) {
                return Err(damage("WAL transaction checksum mismatch"));
            }
            let mut data = payload.as_slice();
            while !data.is_empty() {
                let [a, b, c, d, ..] = data else {
                    return Err(damage("truncated WAL record length"));
                };
                let size = u32::from_be_bytes([*a, *b, *c, *d]) as usize;
                let record = data[4..]
                    .get(..size)
                    .ok_or_else(|| damage("truncated WAL record"))?;
                apply(nova_nbf::decode(record)?)?;
                data = &data[4 + size..];
            }
            valid += HEADER as u64 + len as u64;
        }
        if valid != self.end {
            self.file.set_len(self.frame_start + (valid - self.base))?;
            self.file.sync_all()?;
            self.end = valid;
        }
        self.seek_to_end()
    }

    pub(crate) fn append(&mut self, records: &[Document]) -> Result<()> {
        let mut frame = Frame::new();
        for record in records {
            frame.push(record)?;
        }
        self.append_frame(frame)
    }

    pub(crate) fn append_frame(&mut self, frame: Frame) -> Result<()> {
        let mut bytes = frame.0;
        if bytes.len() == HEADER {
            return Ok(());
        }
        let length =
            u32::try_from(bytes.len() - HEADER).map_err(|_| damage("WAL frame too large"))?;
        let crc = crc32fast::hash(&bytes[HEADER..]);
        bytes[..4].copy_from_slice(MAGIC);
        bytes[4..8].copy_from_slice(&length.to_be_bytes());
        bytes[8..12].copy_from_slice(&crc.to_be_bytes());
        let crc = crc32fast::hash(&bytes[..12]);
        bytes[12..16].copy_from_slice(&crc.to_be_bytes());
        self.file.write_all(&bytes)?;
        self.file.sync_data()?;
        self.end += bytes.len() as u64;
        Ok(())
    }

    /// Atomically starts a new log whose first frame is at `base`.
    ///
    /// The caller must have already published a checkpoint taken at `base`.
    /// A crash before the rename keeps the old log; a crash after it leaves a
    /// log that starts exactly at the checkpoint offset. Neither requires
    /// replaying records that the checkpoint already contains.
    pub(crate) fn reclaim(&mut self, base: u64) -> Result<()> {
        if base != self.end {
            return Err(NovaError::InvalidArgument(
                "WAL reclamation requires a checkpoint at the current end".into(),
            ));
        }
        let pending = self.path.with_file_name(RECLAIM);
        match fs::remove_file(&pending) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let mut replacement = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&pending)?;
        replacement.write_all(&file_header(base))?;
        replacement.sync_all()?;
        fs::rename(&pending, &self.path)?;
        // Keep the handle that was published. No fallible reopen can leave us
        // appending to the previous, now unlinked log.
        self.file = replacement;
        self.base = base;
        self.frame_start = FILE_HEADER;
        self.end = base;
        #[cfg(unix)]
        File::open(
            self.path
                .parent()
                .ok_or_else(|| damage("missing WAL directory"))?,
        )?
        .sync_all()?;
        Ok(())
    }

    fn seek_to_end(&mut self) -> Result<()> {
        let position = self
            .frame_start
            .checked_add(self.end - self.base)
            .ok_or_else(|| damage("WAL offset overflow"))?;
        self.file.seek(SeekFrom::Start(position))?;
        Ok(())
    }
}

fn read_file_header(path: &Path, file: &File, length: u64) -> Result<(u64, u64)> {
    if length == 0 {
        let mut file = OpenOptions::new().write(true).open(path)?;
        file.write_all(&file_header(0))?;
        file.sync_all()?;
        return Ok((0, FILE_HEADER));
    }
    let mut header = [0; HEADER];
    let read = usize::try_from(length.min(FILE_HEADER)).map_err(|_| damage("WAL too large"))?;
    read_exact_at(file, &mut header[..read])?;
    if length < FILE_HEADER {
        if header[..read].starts_with(FILE_MAGIC) {
            // A crash while the initial header was being written cannot have
            // left a complete frame behind, so restart the empty log.
            let mut file = OpenOptions::new().write(true).open(path)?;
            file.set_len(0)?;
            file.write_all(&file_header(0))?;
            file.sync_all()?;
            return Ok((0, FILE_HEADER));
        }
        // A legacy log torn before its first full frame; replay truncates it.
        return Ok((0, 0));
    }
    if &header[..4] == FILE_MAGIC {
        let stored = u32::from_be_bytes([header[12], header[13], header[14], header[15]]);
        if crc32fast::hash(&header[..12]) != stored {
            return Err(damage("invalid WAL file header checksum"));
        }
        let base = u64::from_be_bytes(
            header[4..12]
                .try_into()
                .map_err(|_| damage("invalid WAL base"))?,
        );
        return Ok((base, FILE_HEADER));
    }
    // Pre-header logs start their first frame at byte zero.
    Ok((0, 0))
}

fn read_exact_at(file: &File, bytes: &mut [u8]) -> Result<()> {
    let mut file = file;
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(bytes)?;
    Ok(())
}

fn file_header(base: u64) -> [u8; HEADER] {
    let mut header = [0; HEADER];
    header[..4].copy_from_slice(FILE_MAGIC);
    header[4..12].copy_from_slice(&base.to_be_bytes());
    let crc = crc32fast::hash(&header[..12]);
    header[12..].copy_from_slice(&crc.to_be_bytes());
    header
}

pub(crate) struct Frame(Vec<u8>);

impl Frame {
    pub(crate) fn new() -> Self {
        Self(vec![0; HEADER])
    }

    pub(crate) fn push(&mut self, record: &Document) -> Result<()> {
        let encoded = encode_record(record)?;
        if self.0.len().saturating_add(encoded.len() + 4) > MAX_FRAME + HEADER {
            return Err(NovaError::InvalidArgument(
                "WAL transaction exceeds 64 MiB".into(),
            ));
        }
        let length = u32::try_from(encoded.len()).map_err(|_| damage("WAL record too large"))?;
        self.0.extend_from_slice(&length.to_be_bytes());
        self.0.extend_from_slice(&encoded);
        Ok(())
    }
}

fn encode_record(record: &Document) -> Result<Vec<u8>> {
    let encoded = nova_nbf::encode(record)?;
    // Every durable record must also fit in a slotted checkpoint page.
    if encoded.len() > nova_storage::Page::new(nova_storage::PageId::new(0)).free_space() {
        return Err(NovaError::InvalidArgument(
            "record cannot fit on a checkpoint page".into(),
        ));
    }
    Ok(encoded)
}

fn damage(message: &str) -> NovaError {
    NovaError::Corruption(message.to_owned())
}
