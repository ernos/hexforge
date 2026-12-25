//! Editable regular-file document with a piece-table overlay.
//!
//! The source file is never mutated before an explicit `save()`. The current
//! document is an ordered list of pieces: ranges of the opened file plus owned
//! chunks for inserted or replaced bytes. That makes size-changing splices
//! (insert/delete) as cheap as byte overwrites, without loading the whole file.
//!
//! Saving streams the pieces through the same atomic same-directory temp-file
//! and rename path used for overwrites, after an optimistic conflict check
//! against the file metadata captured at open.

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicU8, Ordering};

use crate::buffer::ByteSource;

/// Maximum size a document may grow to. The open path can still open larger
/// files (they were supported before size-changing edits); such documents may
/// be edited/shrunk but not grown past their original size. Keep this tied to
/// the documented max-file support ceiling and revisit it if that ceiling moves.
pub const MAX_DOCUMENT_SIZE: u64 = 512 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ByteEdit {
    pub offset: u64,
    pub before: u8,
    pub after: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SaveOutcome {
    /// New logical length (also the number of bytes written).
    pub bytes_written: u64,
    /// Number of bytes currently held in owned (inserted/replaced) pieces.
    pub dirty_bytes: usize,
    pub old_len: u64,
    pub new_len: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SpliceOutcome {
    pub changed: bool,
    pub old_len: u64,
    pub new_len: u64,
    pub removed: u64,
    pub inserted: u64,
}

#[derive(Clone, Debug)]
enum Piece {
    Base { start: u64, len: u64 },
    Owned {
        data: Arc<[u8]>,
        start: usize,
        len: usize,
    },
    Zero {
        len: u64,
    },
}

impl Piece {
    fn len(&self) -> u64 {
        match self {
            Piece::Base { len, .. } => *len,
            Piece::Owned { len, .. } => *len as u64,
            Piece::Zero { len } => *len,
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Split this piece at logical offset `at` (0 < at < len).
    fn split(&self, at: u64) -> (Piece, Piece) {
        debug_assert!(at > 0 && at < self.len());
        match self {
            Piece::Base { start, len } => (
                Piece::Base {
                    start: *start,
                    len: at,
                },
                Piece::Base {
                    start: start + at,
                    len: len - at,
                },
            ),
            Piece::Owned { data, start, len } => {
                let at = usize::try_from(at).expect("offset fits usize");
                (
                    Piece::Owned {
                        data: Arc::clone(data),
                        start: *start,
                        len: at,
                    },
                    Piece::Owned {
                        data: Arc::clone(data),
                        start: *start + at,
                        len: len - at,
                    },
                )
            }
            Piece::Zero { len } => (Piece::Zero { len: at }, Piece::Zero { len: len - at }),
        }
    }
}

/// One primitive size-changing edit: replace `remove_len` bytes at `offset`
/// with `inserted`. Kept for undo/redo; pieces are cheap reference-counted
/// slices, so storing them does not copy file-sized data.
struct SpliceRecord {
    offset: u64,
    removed: Vec<Piece>,
    inserted: Vec<Piece>,
}

impl SpliceRecord {
    fn owned_bytes(&self) -> usize {
        self.removed
            .iter()
            .chain(self.inserted.iter())
            .map(|piece| match piece {
                Piece::Owned { len, .. } => *len,
                Piece::Zero { .. } | Piece::Base { .. } => 0,
            })
            .sum()
    }

    fn inserted_len(&self) -> u64 {
        piece_len(&self.inserted)
    }

    fn removed_len(&self) -> u64 {
        piece_len(&self.removed)
    }
}

fn piece_len(pieces: &[Piece]) -> u64 {
    pieces.iter().map(Piece::len).sum()
}

struct Transaction {
    records: Vec<SpliceRecord>,
    owned_bytes: usize,
}

struct FileStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    ctime_sec: i64,
    ctime_nsec: i64,
    atime_sec: i64,
    atime_nsec: i64,
    mtime_sec_saved: i64,
    mtime_nsec_saved: i64,
}

impl FileStamp {
    fn from_metadata(metadata: &Metadata) -> Self {
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            len: metadata.len(),
            mtime_sec: metadata.mtime(),
            mtime_nsec: metadata.mtime_nsec(),
            ctime_sec: metadata.ctime(),
            ctime_nsec: metadata.ctime_nsec(),
            atime_sec: metadata.atime(),
            atime_nsec: metadata.atime_nsec(),
            mtime_sec_saved: metadata.mtime(),
            mtime_nsec_saved: metadata.mtime_nsec(),
        }
    }

    fn matches(&self, metadata: &Metadata) -> bool {
        self.dev == metadata.dev()
            && self.ino == metadata.ino()
            && self.len == metadata.len()
            && self.mtime_sec == metadata.mtime()
            && self.mtime_nsec == metadata.mtime_nsec()
            && self.ctime_sec == metadata.ctime()
            && self.ctime_nsec == metadata.ctime_nsec()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SaveFaultPoint {
    CreateTemp = 1,
    Write = 2,
    SyncTemp = 3,
    SetTimestamps = 4,
    BeforeRename = 5,
    Rename = 6,
}

pub struct EditableDocument {
    path: PathBuf,
    file: File,
    len: u64,
    pieces: Vec<Piece>,
    /// Logical start offset of each piece (parallel to `pieces`).
    starts: Vec<u64>,
    stamp: FileStamp,
    mode: u32,
    undo: Vec<Transaction>,
    redo: Vec<Transaction>,
    max_undo_bytes: usize,
    undo_bytes: usize,
    #[cfg(test)]
    save_fault: AtomicU8,
}

impl EditableDocument {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "only regular files can be edited",
            ));
        }
        let file = OpenOptions::new().read(true).open(&path)?;
        let opened_metadata = file.metadata()?;
        // Detect a path replacement between lstat and open; retain the opened
        // descriptor as the base snapshot and refuse unsafe saves later.
        if metadata.dev() != opened_metadata.dev() || metadata.ino() != opened_metadata.ino() {
            return Err(io::Error::other("file changed while opening; retry"));
        }
        let len = opened_metadata.len();
        let pieces = if len == 0 {
            Vec::new()
        } else {
            vec![Piece::Base { start: 0, len }]
        };
        let starts = if len == 0 { Vec::new() } else { vec![0] };
        Ok(Self {
            path,
            file,
            len,
            pieces,
            starts,
            stamp: FileStamp::from_metadata(&opened_metadata),
            mode: opened_metadata.permissions().mode(),
            undo: Vec::new(),
            redo: Vec::new(),
            max_undo_bytes: 8 * 1024 * 1024,
            undo_bytes: 0,
            #[cfg(test)]
            save_fault: AtomicU8::new(0),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Bytes currently held in owned pieces (inserted/replaced content).
    pub fn dirty_bytes(&self) -> usize {
        self.modified_bytes()
    }

    pub fn is_dirty(&self) -> bool {
        if self.stamp.len == 0 {
            self.len != 0 || !self.pieces.is_empty()
        } else {
            !(self.len == self.stamp.len
                && matches!(
                    self.pieces.as_slice(),
                    [Piece::Base { start: 0, len }] if *len == self.stamp.len
                ))
        }
    }

    pub fn undo_depth(&self) -> usize {
        self.undo.len()
    }

    pub fn redo_depth(&self) -> usize {
        self.redo.len()
    }

    pub fn read_byte(&self, offset: u64) -> io::Result<u8> {
        if offset >= self.len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "offset past end",
            ));
        }
        let mut byte = [0u8; 1];
        let index = self.piece_index(offset);
        self.copy_piece_range(index, offset - self.starts[index], &mut byte)?;
        Ok(byte[0])
    }

    /// Replace `remove_len` bytes at `offset` with `inserted`, as one undo
    /// transaction. Returns `changed == false` without touching history when
    /// the replacement is a no-op or identical to the removed bytes.
    pub fn splice(
        &mut self,
        offset: u64,
        remove_len: u64,
        inserted: &[u8],
    ) -> io::Result<SpliceOutcome> {
        let old_len = self.len;
        let Some(record) = self.splice_record(offset, remove_len, inserted, false)? else {
            return Ok(SpliceOutcome {
                changed: false,
                old_len,
                new_len: old_len,
                removed: remove_len,
                inserted: inserted.len() as u64,
            });
        };
        self.push_transaction(Transaction {
            owned_bytes: record.owned_bytes(),
            records: vec![record],
        });
        Ok(SpliceOutcome {
            changed: true,
            old_len,
            new_len: self.len,
            removed: remove_len,
            inserted: inserted.len() as u64,
        })
    }

    /// Overwrite `len` bytes at `offset` with `0x00` without changing the file
    /// length. Uses a zero-run piece, so a large selection does not allocate a
    /// same-sized buffer. Returns `changed == false` if the range was already
    /// all zero.
    pub fn zero_fill(&mut self, offset: u64, len: u64) -> io::Result<SpliceOutcome> {
        let old_len = self.len;
        if len == 0 {
            return Ok(SpliceOutcome {
                changed: false,
                old_len,
                new_len: old_len,
                removed: 0,
                inserted: 0,
            });
        }
        self.validate_splice(offset, len, len)?;
        if self.range_all_zero(offset, len)? {
            return Ok(SpliceOutcome {
                changed: false,
                old_len,
                new_len: old_len,
                removed: len,
                inserted: len,
            });
        }
        let start = self.split_at(offset);
        let end = self.split_at(offset + len);
        let removed: Vec<Piece> = self.pieces.drain(start..end).collect();
        self.pieces.insert(start, Piece::Zero { len });
        if self.len == self.stamp.len
            && self.base_pieces_aligned()
            && self.base_matches_zero(offset, len)
        {
            self.pieces[start] = Piece::Base {
                start: offset,
                len,
            };
        }
        let inserted = vec![self.pieces[start].clone()];
        self.coalesce();
        let record = SpliceRecord {
            offset,
            removed,
            inserted,
        };
        let owned_bytes = record.owned_bytes();
        self.push_transaction(Transaction {
            records: vec![record],
            owned_bytes,
        });
        Ok(SpliceOutcome {
            changed: true,
            old_len,
            new_len: self.len,
            removed: len,
            inserted: len,
        })
    }

    pub fn apply_edit(&mut self, offset: u64, before: u8, after: u8) -> io::Result<bool> {
        if offset >= self.len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "edit offset past end",
            ));
        }
        let current = self.read_byte(offset)?;
        if current != before {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("stale edit at {offset}: expected {before:02X}, found {current:02X}"),
            ));
        }
        if before == after {
            return Ok(false);
        }
        let record = self
            .splice_record(offset, 1, &[after], true)?
            .expect("different byte always changes the document");
        self.push_transaction(Transaction {
            owned_bytes: record.owned_bytes(),
            records: vec![record],
        });
        Ok(true)
    }

    /// Apply adjacent edits as one undo transaction (used for paste and nibble pair).
    pub fn apply_transaction(&mut self, edits: Vec<ByteEdit>) -> io::Result<bool> {
        if edits.is_empty() {
            return Ok(false);
        }
        for edit in &edits {
            if edit.offset >= self.len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "edit offset past end",
                ));
            }
            let current = self.read_byte(edit.offset)?;
            if current != edit.before {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "transaction base byte changed",
                ));
            }
        }
        let edits: Vec<_> = edits
            .into_iter()
            .filter(|e| e.before != e.after)
            .collect();
        if edits.is_empty() {
            return Ok(false);
        }
        let mut records = Vec::with_capacity(edits.len());
        for edit in edits {
            let record = self
                .splice_record(edit.offset, 1, &[edit.after], true)?
                .expect("different byte always changes the document");
            records.push(record);
        }
        let owned_bytes = records.iter().map(SpliceRecord::owned_bytes).sum();
        self.push_transaction(Transaction {
            records,
            owned_bytes,
        });
        Ok(true)
    }

    pub fn undo(&mut self) -> io::Result<bool> {
        let Some(transaction) = self.undo.pop() else {
            return Ok(false);
        };
        for record in transaction.records.iter().rev() {
            self.replace_range_with_pieces(
                record.offset,
                record.inserted_len(),
                record.removed.clone(),
            );
        }
        self.undo_bytes = self.undo_bytes.saturating_sub(transaction.owned_bytes);
        self.redo.push(transaction);
        Ok(true)
    }

    pub fn redo(&mut self) -> io::Result<bool> {
        let Some(transaction) = self.redo.pop() else {
            return Ok(false);
        };
        for record in &transaction.records {
            self.replace_range_with_pieces(
                record.offset,
                record.removed_len(),
                record.inserted.clone(),
            );
        }
        self.undo_bytes = self.undo_bytes.saturating_add(transaction.owned_bytes);
        self.undo.push(transaction);
        self.trim_undo();
        Ok(true)
    }

    pub fn save(&mut self) -> io::Result<SaveOutcome> {
        if !self.is_dirty() {
            return Ok(SaveOutcome {
                bytes_written: 0,
                dirty_bytes: 0,
                old_len: self.len,
                new_len: self.len,
            });
        }
        self.check_for_external_change()?;
        let path = self.path.clone();
        self.atomic_replace(&path, true)
    }

    /// Write the current (possibly edited) contents to `dest` atomically and
    /// retarget this document at `dest`.
    ///
    /// Unlike [`Self::save`], this also succeeds on a clean document (a copy)
    /// and never refuses because the *source* changed on disk: the edited
    /// view is written to a new file instead. An existing `dest` is replaced
    /// by the same-directory temp-file rename used by `save`. Saving onto the
    /// currently open file delegates to `save` (keeping its conflict check
    /// and timestamp preservation). On any failure the document keeps its
    /// path, dirty pieces, and undo history, and no temp file is left behind.
    pub fn save_as(&mut self, dest: impl AsRef<Path>) -> io::Result<SaveOutcome> {
        let dest = dest.as_ref().to_path_buf();
        if dest.file_name().is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "save-as destination has no file name",
            ));
        }
        if dest.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "save-as destination is a directory",
            ));
        }
        if self.is_same_file(&dest) {
            return self.save();
        }
        self.atomic_replace(&dest, false)
    }

    fn is_same_file(&self, dest: &Path) -> bool {
        if dest == self.path {
            return true;
        }
        fs::metadata(dest).is_ok_and(|m| m.dev() == self.stamp.dev && m.ino() == self.stamp.ino)
    }

    /// Atomically replace `dest` with the current view. With `check_source`,
    /// the open file's stamp is re-verified before the rename and its
    /// timestamps are preserved on the result (plain `save`); without it the
    /// destination gets fresh timestamps (save-as to a new file).
    /// `self.path` is only retargeted after the rename succeeds.
    fn atomic_replace(&mut self, dest: &Path, check_source: bool) -> io::Result<SaveOutcome> {
        let parent = dest.parent().unwrap_or_else(|| Path::new("."));
        let name = dest
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("hexforge-file");
        let mut temp_path = None;
        let mut temp_file = None;
        #[cfg(test)]
        self.fail_if(SaveFaultPoint::CreateTemp)?;
        for attempt in 0..32u8 {
            let candidate = parent.join(format!(
                ".{name}.hexforge-{}-{attempt}.tmp",
                std::process::id()
            ));
            match OpenOptions::new()
                .write(true)
                .read(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(file) => {
                    temp_path = Some(candidate);
                    temp_file = Some(file);
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        let temp_path = temp_path.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "could not allocate save temporary file",
            )
        })?;
        let mut output = temp_file.expect("temp path and file are created together");
        let old_len = self.stamp.len;
        let new_len = self.len;
        let dirty_bytes = self.modified_bytes();
        let save_result = (|| {
            output.set_permissions(fs::Permissions::from_mode(self.mode))?;
            let mut offset = 0u64;
            let mut chunk = vec![0u8; 1024 * 1024];
            while offset < self.len {
                #[cfg(test)]
                self.fail_if(SaveFaultPoint::Write)?;
                let size = (self.len - offset).min(chunk.len() as u64) as usize;
                self.read_at(offset, &mut chunk[..size])?;
                output.write_all(&chunk[..size])?;
                offset += size as u64;
            }
            #[cfg(test)]
            self.fail_if(SaveFaultPoint::SyncTemp)?;
            output.sync_all()?;
            if check_source {
                #[cfg(test)]
                self.fail_if(SaveFaultPoint::SetTimestamps)?;
                set_file_times(
                    &output,
                    self.stamp.atime_sec,
                    self.stamp.atime_nsec,
                    self.stamp.mtime_sec_saved,
                    self.stamp.mtime_nsec_saved,
                )?;
                output.sync_all()?;
            }
            drop(output);

            if check_source {
                // Recheck the pathname immediately before rename. This avoids replacing
                // a file another process swapped in during the temp write.
                self.check_for_external_change()?;
            }
            #[cfg(test)]
            self.fail_if(SaveFaultPoint::BeforeRename)?;
            #[cfg(test)]
            self.fail_if(SaveFaultPoint::Rename)?;
            fs::rename(&temp_path, dest)?;
            if let Ok(dir) = File::open(parent) {
                let _ = dir.sync_all();
            }
            Ok(())
        })();

        if let Err(error) = save_result {
            let _ = fs::remove_file(&temp_path);
            return Err(error);
        }

        let new_file = OpenOptions::new().read(true).open(dest)?;
        let metadata = new_file.metadata()?;
        self.file = new_file;
        self.path = dest.to_path_buf();
        self.mode = metadata.permissions().mode();
        self.stamp = FileStamp::from_metadata(&metadata);
        self.len = metadata.len();
        self.pieces = if self.len == 0 {
            Vec::new()
        } else {
            vec![Piece::Base {
                start: 0,
                len: self.len,
            }]
        };
        self.starts = if self.len == 0 { Vec::new() } else { vec![0] };
        self.undo.clear();
        self.redo.clear();
        self.undo_bytes = 0;
        Ok(SaveOutcome {
            bytes_written: new_len,
            dirty_bytes,
            old_len: if check_source { old_len } else { new_len },
            new_len,
        })
    }

    #[cfg(test)]
    fn set_save_fault(&mut self, point: SaveFaultPoint) {
        self.save_fault.store(point as u8, Ordering::SeqCst);
    }

    #[cfg(test)]
    fn fail_if(&self, point: SaveFaultPoint) -> io::Result<()> {
        if self
            .save_fault
            .compare_exchange(point as u8, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return Err(io::Error::other(format!("injected save fault: {point:?}")));
        }
        Ok(())
    }

    fn check_for_external_change(&self) -> io::Result<()> {
        let metadata = fs::symlink_metadata(&self.path)?;
        if !metadata.file_type().is_file() || !self.stamp.matches(&metadata) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "file changed on disk since open; save refused to avoid overwriting external changes",
            ));
        }
        Ok(())
    }

    fn modified_bytes(&self) -> usize {
        self.pieces
            .iter()
            .map(|piece| match piece {
                Piece::Owned { len, .. } => *len,
                Piece::Zero { len } => *len as usize,
                Piece::Base { .. } => 0,
            })
            .sum()
    }

    fn piece_index(&self, offset: u64) -> usize {
        debug_assert!(offset < self.len);
        let index = self.starts.partition_point(|&start| start <= offset);
        index.saturating_sub(1)
    }

    fn rebuild_starts(&mut self) {
        self.starts.clear();
        self.starts.reserve(self.pieces.len());
        let mut pos = 0u64;
        for piece in &self.pieces {
            self.starts.push(pos);
            pos += piece.len();
        }
        debug_assert_eq!(pos, self.len);
    }

    /// Split at logical offset `pos`; return the index of the piece starting there.
    fn split_at(&mut self, pos: u64) -> usize {
        if pos == 0 {
            return 0;
        }
        if pos == self.len {
            return self.pieces.len();
        }
        let index = self.piece_index(pos);
        let offset_in_piece = pos - self.starts[index];
        if offset_in_piece == 0 {
            return index;
        }
        let (left, right) = self.pieces[index].split(offset_in_piece);
        self.pieces[index] = left;
        self.pieces.insert(index + 1, right);
        self.rebuild_starts();
        index + 1
    }

    fn coalesce(&mut self) {
        let old = std::mem::take(&mut self.pieces);
        let mut merged: Vec<Piece> = Vec::with_capacity(old.len());
        for piece in old {
            if piece.is_empty() {
                continue;
            }
            if let Some(last) = merged.last_mut() {
                let merged_now = match (last, &piece) {
                    (
                        Piece::Base {
                            start: last_start,
                            len: last_len,
                        },
                        Piece::Base { start, len },
                    ) if *last_start + *last_len == *start => {
                        *last_len += *len;
                        true
                    }
                    (
                        Piece::Owned {
                            data: last_data,
                            start: last_start,
                            len: last_len,
                        },
                        Piece::Owned {
                            data,
                            start,
                            len,
                        },
                    ) if Arc::ptr_eq(last_data, data) && *last_start + *last_len == *start => {
                        *last_len += *len;
                        true
                    }
                    (Piece::Zero { len: last_len }, Piece::Zero { len }) => {
                        *last_len += *len;
                        true
                    }
                    _ => false,
                };
                if merged_now {
                    continue;
                }
            }
            merged.push(piece);
        }
        self.pieces = merged;
        self.rebuild_starts();
    }

    fn replace_range_with_pieces(
        &mut self,
        offset: u64,
        remove_len: u64,
        new_pieces: Vec<Piece>,
    ) {
        let inserted_len = piece_len(&new_pieces);
        let start = self.split_at(offset);
        let end = self.split_at(offset + remove_len);
        self.pieces.splice(start..end, new_pieces);
        self.len = self.len - remove_len + inserted_len;
        self.coalesce();
    }

    fn validate_splice(&self, offset: u64, remove_len: u64, inserted_len: u64) -> io::Result<()> {
        if offset > self.len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "edit offset past end",
            ));
        }
        let remaining = self.len - offset;
        if remove_len > remaining {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "edit range past end",
            ));
        }
        let new_len = self
            .len
            .checked_sub(remove_len)
            .and_then(|n| n.checked_add(inserted_len))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "edit would overflow file length")
            })?;
        let ceiling = MAX_DOCUMENT_SIZE.max(self.stamp.len);
        if new_len > ceiling {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "edit would make the document {} bytes, above the {} byte ceiling",
                    new_len, ceiling
                ),
            ));
        }
        Ok(())
    }

    /// Core splice. Validation and the identical-content check happen before any
    /// mutation; after mutation only infallible work runs.
    fn splice_record(
        &mut self,
        offset: u64,
        remove_len: u64,
        inserted: &[u8],
        skip_equal_check: bool,
    ) -> io::Result<Option<SpliceRecord>> {
        let inserted_len = inserted.len() as u64;
        self.validate_splice(offset, remove_len, inserted_len)?;
        if remove_len == 0 && inserted.is_empty() {
            return Ok(None);
        }
        if !skip_equal_check
            && remove_len == inserted_len
            && remove_len > 0
            && self.range_equals(offset, inserted)?
        {
            return Ok(None);
        }

        let old_len = self.len;
        let start = self.split_at(offset);
        let end = self.split_at(offset + remove_len);
        let removed: Vec<Piece> = self.pieces.drain(start..end).collect();

        if !inserted.is_empty() {
            self.pieces.insert(
                start,
                Piece::Owned {
                    data: Arc::from(inserted),
                    start: 0,
                    len: inserted.len(),
                },
            );
        }
        self.len = old_len - remove_len + inserted_len;

        // A restore-to-original (or an overwrite with the original byte) should
        // return to the clean baseline and merge back into a Base piece.
        if !inserted.is_empty() && self.len == self.stamp.len {
            let aligned = self.base_pieces_aligned();
            if aligned && self.base_matches(offset, inserted) {
                self.pieces[start] = Piece::Base {
                    start: offset,
                    len: inserted_len,
                };
            }
        }

        let inserted_pieces = if inserted.is_empty() {
            Vec::new()
        } else {
            vec![self.pieces[start].clone()]
        };
        self.coalesce();
        Ok(Some(SpliceRecord {
            offset,
            removed,
            inserted: inserted_pieces,
        }))
    }

    fn range_equals(&self, offset: u64, expected: &[u8]) -> io::Result<bool> {
        let mut chunk = [0u8; 8192];
        let mut done = 0usize;
        while done < expected.len() {
            let size = (expected.len() - done).min(chunk.len());
            self.read_at(offset + done as u64, &mut chunk[..size])?;
            if chunk[..size] != expected[done..done + size] {
                return Ok(false);
            }
            done += size;
        }
        Ok(true)
    }

    fn range_all_zero(&self, offset: u64, len: u64) -> io::Result<bool> {
        let mut chunk = [0u8; 8192];
        let mut done = 0u64;
        while done < len {
            let size = ((len - done) as usize).min(chunk.len());
            self.read_at(offset + done, &mut chunk[..size])?;
            if chunk[..size].iter().any(|&b| b != 0) {
                return Ok(false);
            }
            done += size as u64;
        }
        Ok(true)
    }

    fn base_matches_zero(&self, offset: u64, len: u64) -> bool {
        let mut chunk = [0u8; 8192];
        let mut done = 0u64;
        while done < len {
            let size = ((len - done) as usize).min(chunk.len());
            if read_exact_at(&self.file, &mut chunk[..size], offset + done).is_err() {
                return false;
            }
            if chunk[..size].iter().any(|&b| b != 0) {
                return false;
            }
            done += size as u64;
        }
        true
    }

    /// True when every Base piece still maps to its original file offset, so
    /// the document's logical offsets line up with the opened file again.
    fn base_pieces_aligned(&self) -> bool {
        let mut pos = 0u64;
        for piece in &self.pieces {
            if let Piece::Base { start, .. } = piece {
                if *start != pos {
                    return false;
                }
            }
            pos += piece.len();
        }
        pos == self.stamp.len
    }

    fn base_matches(&self, offset: u64, expected: &[u8]) -> bool {
        let mut chunk = [0u8; 8192];
        let mut done = 0usize;
        while done < expected.len() {
            let size = (expected.len() - done).min(chunk.len());
            if read_exact_at(&self.file, &mut chunk[..size], offset + done as u64).is_err() {
                return false;
            }
            if chunk[..size] != expected[done..done + size] {
                return false;
            }
            done += size;
        }
        true
    }

    fn push_transaction(&mut self, transaction: Transaction) {
        self.undo_bytes = self.undo_bytes.saturating_add(transaction.owned_bytes);
        self.undo.push(transaction);
        self.redo.clear();
        self.trim_undo();
    }

    fn trim_undo(&mut self) {
        // Always keep the newest transaction, even if an oversized paste would
        // exceed the soft budget, so a large edit remains undoable.
        while self.undo.len() > 1 && self.undo_bytes > self.max_undo_bytes {
            let old = self.undo.remove(0);
            self.undo_bytes = self.undo_bytes.saturating_sub(old.owned_bytes);
        }
    }

    fn copy_piece_range(&self, index: usize, within: u64, buffer: &mut [u8]) -> io::Result<()> {
        match &self.pieces[index] {
            Piece::Base { start, .. } => read_exact_at(&self.file, buffer, start + within),
            Piece::Owned { data, start, .. } => {
                let from = *start + within as usize;
                buffer.copy_from_slice(&data[from..from + buffer.len()]);
                Ok(())
            }
            Piece::Zero { .. } => {
                buffer.fill(0);
                Ok(())
            }
        }
    }
}

impl ByteSource for EditableDocument {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
        if offset >= self.len || buffer.is_empty() {
            return Ok(0);
        }
        let wanted = buffer.len().min((self.len - offset) as usize);
        let mut copied = 0usize;
        let mut index = self.piece_index(offset);
        let mut within = offset - self.starts[index];
        while copied < wanted {
            let available = (self.pieces[index].len() - within) as usize;
            let count = (wanted - copied).min(available);
            self.copy_piece_range(index, within, &mut buffer[copied..copied + count])?;
            copied += count;
            within += count as u64;
            if within == self.pieces[index].len() {
                index += 1;
                within = 0;
            }
        }
        Ok(copied)
    }
}

fn set_file_times(
    file: &File,
    atime_sec: i64,
    atime_nsec: i64,
    mtime_sec: i64,
    mtime_nsec: i64,
) -> io::Result<()> {
    let times = [
        libc::timespec {
            tv_sec: atime_sec as libc::time_t,
            tv_nsec: atime_nsec as libc::c_long,
        },
        libc::timespec {
            tv_sec: mtime_sec as libc::time_t,
            tv_nsec: mtime_nsec as libc::c_long,
        },
    ];
    // SAFETY: fd belongs to the live temporary file; `times` is a valid two-item
    // array in the order required by futimens (atime, mtime).
    let result = unsafe { libc::futimens(file.as_raw_fd(), times.as_ptr()) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn read_exact_at(file: &File, buffer: &mut [u8], mut offset: u64) -> io::Result<()> {
    let mut done = 0;
    while done < buffer.len() {
        match file.read_at(&mut buffer[done..], offset) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "short positional read",
                ))
            }
            Ok(n) => {
                done += n;
                offset += n as u64;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn fixture(bytes: &[u8]) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "hexforge-document-{}-{nonce}.bin",
            std::process::id()
        ));
        fs::write(&path, bytes).unwrap();
        path
    }

    fn read_all(document: &EditableDocument) -> Vec<u8> {
        let mut bytes = vec![0u8; document.len() as usize];
        let mut offset = 0;
        while offset < bytes.len() {
            let n = document.read_at(offset as u64, &mut bytes[offset..]).unwrap();
            assert!(n > 0);
            offset += n;
        }
        bytes
    }

    fn temp_dest(name: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "hexforge-{name}-{}-{nonce}.bin",
            std::process::id()
        ))
    }

    #[test]
    fn edits_are_overlayed_and_undo_redo_is_transactional() {
        let path = fixture(b"abcdef");
        let mut document = EditableDocument::open(&path).unwrap();
        assert!(document.apply_edit(2, b'c', b'X').unwrap());
        assert_eq!(document.read_byte(2).unwrap(), b'X');
        assert_eq!(fs::read(&path).unwrap(), b"abcdef");
        assert!(document.undo().unwrap());
        assert_eq!(document.read_byte(2).unwrap(), b'c');
        assert!(document.redo().unwrap());
        assert_eq!(document.read_byte(2).unwrap(), b'X');
        drop(document);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn reverting_a_byte_clears_dirty_data_but_keeps_undo_history() {
        let path = fixture(b"abcdef");
        let mut document = EditableDocument::open(&path).unwrap();
        document.apply_edit(1, b'b', b'B').unwrap();
        document.apply_edit(1, b'B', b'b').unwrap();
        assert!(!document.is_dirty());
        assert_eq!(document.read_byte(1).unwrap(), b'b');
        assert_eq!(document.undo_depth(), 2);
        assert!(document.undo().unwrap());
        assert_eq!(document.read_byte(1).unwrap(), b'B');
        assert!(document.is_dirty());
        drop(document);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn insert_and_delete_shift_content_and_are_undoable() {
        let path = fixture(b"abcdef");
        let mut document = EditableDocument::open(&path).unwrap();

        let outcome = document.splice(2, 0, b"XYZ").unwrap();
        assert!(outcome.changed);
        assert_eq!(outcome.old_len, 6);
        assert_eq!(outcome.new_len, 9);
        assert_eq!(read_all(&document), b"abXYZcdef");
        assert_eq!(fs::read(&path).unwrap(), b"abcdef", "disk untouched");

        let outcome = document.splice(0, 2, b"").unwrap();
        assert_eq!(outcome.new_len, 7);
        assert_eq!(read_all(&document), b"XYZcdef");

        assert!(document.undo().unwrap());
        assert_eq!(read_all(&document), b"abXYZcdef");
        assert!(document.undo().unwrap());
        assert_eq!(read_all(&document), b"abcdef");
        assert!(!document.is_dirty());
        assert!(document.redo().unwrap());
        assert_eq!(read_all(&document), b"abXYZcdef");
        assert!(document.is_dirty());
        drop(document);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn insert_into_empty_file_and_delete_everything() {
        let path = fixture(b"");
        let mut document = EditableDocument::open(&path).unwrap();
        assert_eq!(read_all(&document), b"");
        assert!(!document.is_dirty());
        document.splice(0, 0, b"hello").unwrap();
        assert_eq!(read_all(&document), b"hello");
        assert!(document.is_dirty());
        document.splice(0, 5, b"").unwrap();
        assert_eq!(read_all(&document), b"");
        assert!(!document.is_dirty());
        assert!(document.undo().unwrap());
        assert_eq!(read_all(&document), b"hello");
        drop(document);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn zero_fill_is_reversible_and_already_zero_is_noop() {
        let path = fixture(b"abcdef");
        let mut document = EditableDocument::open(&path).unwrap();
        let outcome = document.zero_fill(1, 3).unwrap();
        assert!(outcome.changed);
        assert_eq!(outcome.new_len, 6);
        assert_eq!(read_all(&document), b"a\0\0\0ef");
        let depth = document.undo_depth();
        assert!(!document.zero_fill(1, 2).unwrap().changed);
        assert_eq!(document.undo_depth(), depth);
        assert!(document.undo().unwrap());
        assert_eq!(read_all(&document), b"abcdef");
        assert!(!document.is_dirty());
        assert!(document.redo().unwrap());
        assert_eq!(read_all(&document), b"a\0\0\0ef");
        let outcome = document.save().unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"a\0\0\0ef");
        assert_eq!(outcome.bytes_written, 6);
        drop(document);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn splice_boundaries_coalesce_and_ignore_identical_overwrites() {
        let path = fixture(b"abcdef");
        let mut document = EditableDocument::open(&path).unwrap();
        let outcome = document.splice(3, 0, b"").unwrap();
        assert!(!outcome.changed);
        let outcome = document.splice(1, 3, b"bcd").unwrap();
        assert!(!outcome.changed);
        assert_eq!(document.undo_depth(), 0);
        assert!(!document.is_dirty());

        document.splice(0, 0, b"X").unwrap();
        document.splice(7, 0, b"Y").unwrap();
        assert_eq!(read_all(&document), b"XabcdefY");
        assert!(document.pieces.len() <= 3, "pieces should coalesce: {:?}", document.pieces.len());

        document.splice(1, 1, b"A").unwrap();
        assert_eq!(read_all(&document), b"XAbcdefY");
        // overwrite in the middle with same byte is a no-op
        let depth = document.undo_depth();
        assert!(!document.splice(2, 1, b"b").unwrap().changed);
        assert_eq!(document.undo_depth(), depth);
        drop(document);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn invalid_splices_are_rejected_without_mutation() {
        let path = fixture(b"abc");
        let mut document = EditableDocument::open(&path).unwrap();
        assert!(document.splice(4, 0, b"x").is_err());
        assert!(document.splice(2, 2, b"").is_err());
        assert!(document.splice(u64::MAX, 0, b"x").is_err());
        assert_eq!(read_all(&document), b"abc");
        assert!(!document.is_dirty());
        assert_eq!(document.undo_depth(), 0);
        drop(document);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn growth_ceiling_rejects_atomically_and_oversized_files_only_shrink() {
        let path = fixture(b"");
        // Use sparse files so testing the 512 MiB ceiling needs no large heap
        // allocation and no large disk write.
        {
            let file = OpenOptions::new().write(true).open(&path).unwrap();
            file.set_len(MAX_DOCUMENT_SIZE).unwrap();
        }
        let mut document = EditableDocument::open(&path).unwrap();
        assert_eq!(document.len(), MAX_DOCUMENT_SIZE);
        let error = document.splice(0, 0, b"x").unwrap_err();
        assert!(
            error.to_string().contains("ceiling"),
            "clear ceiling error, got: {error}"
        );
        assert_eq!(document.len(), MAX_DOCUMENT_SIZE);
        assert!(!document.is_dirty());
        assert_eq!(document.undo_depth(), 0, "rejected growth must not enter history");
        drop(document);

        // A file opened beyond the ceiling stays editable and can shrink, but
        // cannot grow past its original length.
        let oversized = MAX_DOCUMENT_SIZE + 4096;
        {
            let file = OpenOptions::new().write(true).open(&path).unwrap();
            file.set_len(oversized).unwrap();
        }
        let mut document = EditableDocument::open(&path).unwrap();
        assert!(document.splice(0, 0, b"grow").is_err());
        assert!(document.splice(oversized - 1, 2, b"").is_err());
        assert_eq!(document.len(), oversized);
        assert!(!document.is_dirty());
        assert_eq!(document.read_byte(0).unwrap(), 0);
        assert_eq!(document.read_byte(oversized - 1).unwrap(), 0);
        assert!(document.splice(0, 4, b"").unwrap().changed);
        assert_eq!(document.len(), oversized - 4);
        assert!(document.undo().unwrap());
        assert_eq!(document.len(), oversized);
        assert!(document.splice(0, 1, b"Z").unwrap().changed);
        assert_eq!(document.read_byte(0).unwrap(), b'Z');
        assert_eq!(document.len(), oversized);
        drop(document);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn randomized_splices_match_a_vec_and_replay_undo_redo() {
        let path = fixture(b"0123456789");
        let mut document = EditableDocument::open(&path).unwrap();
        let mut reference = b"0123456789".to_vec();
        let mut history: Vec<Vec<u8>> = vec![reference.clone()];
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..400 {
            let len = reference.len() + 1;
            let offset = (next() as usize) % len;
            let max_remove = reference.len() - offset.min(reference.len());
            let remove_len = if offset == reference.len() {
                0
            } else {
                (next() as usize) % (max_remove + 1)
            };
            let insert_len = (next() as usize) % 5;
            let inserted: Vec<u8> = (0..insert_len)
                .map(|_| b'a' + (next() % 26) as u8)
                .collect();
            let outcome = document
                .splice(offset as u64, remove_len as u64, &inserted)
                .unwrap();
            let mut expected = reference.clone();
            expected.splice(offset..offset + remove_len, inserted.iter().copied());
            if expected == reference {
                assert!(!outcome.changed);
            } else {
                history.push(expected.clone());
            }
            reference = expected;
            assert_eq!(read_all(&document), reference);
        }
        while history.len() > 1 {
            history.pop();
            assert!(document.undo().unwrap());
            assert_eq!(read_all(&document), *history.last().unwrap());
        }
        assert!(!document.undo().unwrap());
        assert_eq!(read_all(&document), b"0123456789");
        assert!(!document.is_dirty());
        while document.redo().unwrap() {}
        assert_eq!(read_all(&document), reference);
        drop(document);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn save_writes_overlay_then_reopens_and_clears_undo() {
        let path = fixture(b"abcdef");
        let mut document = EditableDocument::open(&path).unwrap();
        document
            .apply_transaction(vec![
                ByteEdit {
                    offset: 1,
                    before: b'b',
                    after: b'B',
                },
                ByteEdit {
                    offset: 2,
                    before: b'c',
                    after: b'C',
                },
            ])
            .unwrap();
        let outcome = document.save().unwrap();
        assert_eq!(outcome.bytes_written, 6);
        assert_eq!(outcome.dirty_bytes, 2);
        assert_eq!(outcome.old_len, 6);
        assert_eq!(outcome.new_len, 6);
        assert_eq!(fs::read(&path).unwrap(), b"aBCdef");
        assert!(!document.is_dirty());
        assert_eq!(document.undo_depth(), 0);
        drop(document);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn save_after_resize_writes_new_length_and_clears_dirty() {
        let path = fixture(b"abcdef");
        let mut document = EditableDocument::open(&path).unwrap();
        document.splice(1, 0, b"XYZ").unwrap();
        document.splice(4, 3, b"").unwrap();
        assert_eq!(read_all(&document), b"aXYZef");
        let outcome = document.save().unwrap();
        assert_eq!(outcome.bytes_written, 6);
        assert_eq!(outcome.new_len, 6);
        assert_eq!(fs::read(&path).unwrap(), b"aXYZef");
        assert!(!document.is_dirty());
        assert_eq!(read_all(&document), b"aXYZef");

        document.splice(0, 0, b"++").unwrap();
        let outcome = document.save().unwrap();
        assert_eq!(outcome.bytes_written, 8);
        assert_eq!(outcome.old_len, 6);
        assert_eq!(outcome.new_len, 8);
        assert_eq!(fs::read(&path).unwrap(), b"++aXYZef");
        drop(document);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn external_replacement_or_modification_refuses_save() {
        let path = fixture(b"abcdef");
        let mut document = EditableDocument::open(&path).unwrap();
        document.apply_edit(0, b'a', b'A').unwrap();
        fs::write(&path, b"other").unwrap();
        let err = document.save().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        let parent = path.parent().unwrap();
        let filename = path.file_name().unwrap().to_string_lossy();
        let temps: Vec<_> = fs::read_dir(parent)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .contains(&format!(".{filename}.hexforge-"))
            })
            .collect();
        assert!(
            temps.is_empty(),
            "failed save left temporary files: {temps:?}"
        );
        drop(document);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn save_preserves_file_mode_and_conflict_leaves_no_temp() {
        let path = fixture(b"content");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let mut document = EditableDocument::open(&path).unwrap();
        document.apply_edit(0, b'c', b'C').unwrap();
        document.save().unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(fs::read(&path).unwrap(), b"Content");
        drop(document);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn save_faults_preserve_original_dirty_state_and_cleanup_temp() {
        for point in [
            SaveFaultPoint::Write,
            SaveFaultPoint::SyncTemp,
            SaveFaultPoint::SetTimestamps,
            SaveFaultPoint::BeforeRename,
            SaveFaultPoint::Rename,
        ] {
            let path = fixture(b"abcdef");
            let mut document = EditableDocument::open(&path).unwrap();
            document.splice(1, 0, b"XYZ").unwrap();
            document.set_save_fault(point);
            let err = document.save().unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::Other, "fault {point:?}");
            assert_eq!(fs::read(&path).unwrap(), b"abcdef", "fault {point:?}");
            assert!(document.is_dirty(), "fault {point:?} cleared dirty state");
            assert_eq!(read_all(&document), b"aXYZbcdef", "fault {point:?}");
            let name = path.file_name().unwrap().to_string_lossy();
            let temps: Vec<_> = fs::read_dir(path.parent().unwrap())
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .contains(&format!(".{name}.hexforge-"))
                })
                .collect();
            assert!(
                temps.is_empty(),
                "fault {point:?} left temp files: {temps:?}"
            );
            drop(document);
            fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn save_as_writes_edited_copy_retargets_and_leaves_original() {
        let path = fixture(b"abcdef");
        let dest = temp_dest("save-as");
        let mut document = EditableDocument::open(&path).unwrap();
        document.apply_edit(1, b'b', b'B').unwrap();
        let outcome = document.save_as(&dest).unwrap();
        assert_eq!(outcome.bytes_written, 6);
        assert_eq!(outcome.dirty_bytes, 1);
        assert_eq!(fs::read(&dest).unwrap(), b"aBcdef");
        assert_eq!(
            fs::read(&path).unwrap(),
            b"abcdef",
            "original must be untouched"
        );
        assert_eq!(document.path(), dest.as_path());
        assert!(!document.is_dirty());
        assert_eq!(document.undo_depth(), 0);
        // Later edits/saves go to the new file only.
        document.apply_edit(0, b'a', b'A').unwrap();
        document.save().unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"ABcdef");
        assert_eq!(fs::read(&path).unwrap(), b"abcdef");
        drop(document);
        fs::remove_file(path).unwrap();
        fs::remove_file(dest).unwrap();
    }

    #[test]
    fn save_as_clean_document_copies_and_overwrites_existing_dest() {
        let path = fixture(b"abcdef");
        let dest = temp_dest("save-as-clean");
        fs::write(&dest, b"stale contents, longer than the copy").unwrap();
        let mut document = EditableDocument::open(&path).unwrap();
        let outcome = document.save_as(&dest).unwrap();
        assert_eq!(outcome.bytes_written, 6);
        assert_eq!(outcome.dirty_bytes, 0);
        assert_eq!(fs::read(&dest).unwrap(), b"abcdef");
        assert_eq!(document.path(), dest.as_path());
        drop(document);
        fs::remove_file(path).unwrap();
        fs::remove_file(dest).unwrap();
    }

    #[test]
    fn save_as_onto_open_file_behaves_like_save() {
        let path = fixture(b"abcdef");
        let mut document = EditableDocument::open(&path).unwrap();
        document.apply_edit(0, b'a', b'A').unwrap();
        let outcome = document.save_as(&path).unwrap();
        assert_eq!(outcome.dirty_bytes, 1);
        assert_eq!(fs::read(&path).unwrap(), b"Abcdef");
        assert!(!document.is_dirty());
        drop(document);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn save_as_failures_preserve_path_dirty_state_and_leave_no_temp() {
        let path = fixture(b"abcdef");
        let mut document = EditableDocument::open(&path).unwrap();
        document.apply_edit(1, b'b', b'B').unwrap();

        // Destination is a directory.
        let err = document.save_as(std::env::temp_dir()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        // Destination parent does not exist.
        assert!(document
            .save_as(temp_dest("no-such-dir").join("x.bin"))
            .is_err());
        // Injected rename fault.
        let dest = temp_dest("save-as-fault");
        document.set_save_fault(SaveFaultPoint::Rename);
        assert!(document.save_as(&dest).is_err());
        assert!(!dest.exists(), "failed save-as created the destination");

        assert_eq!(document.path(), path.as_path());
        assert!(document.is_dirty());
        assert_eq!(fs::read(&path).unwrap(), b"abcdef");
        let name = dest.file_name().unwrap().to_string_lossy();
        let temps: Vec<_> = fs::read_dir(dest.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .contains(&format!(".{name}.hexforge-"))
            })
            .collect();
        assert!(
            temps.is_empty(),
            "failed save-as left temp files: {temps:?}"
        );
        drop(document);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejects_directory() {
        let path = std::env::temp_dir();
        let error = match EditableDocument::open(path) {
            Ok(_) => panic!("directories cannot be edited"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}
