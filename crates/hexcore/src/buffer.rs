//! Byte sources: everything the GUI needs to turn an offset into bytes.
//!
//! Two implementations, because they answer different questions:
//!
//! * [`MmapSource`] — read-only, zero-copy. One `mmap` at open, then page faults do
//!   the paging. This is the fastest possible path for a read-mostly hex editor and
//!   it is what "scroll instantly through a 500 MB file" is built on.
//! * [`PreadCache`] — a fixed-size page cache over `pread`. Needed once we overwrite
//!   bytes (a private copy of dirtied pages), and it is the safe path for files that
//!   could shrink under us: a truncated file makes `mmap` raise SIGBUS, which no
//!   amount of `Result` handling can catch. Do not use `MmapSource` for write mode.
//!
//! Both expose the same [`ByteSource`] trait so search and the GUI can be written
//! once against either.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// Page granularity for [`PreadCache`]. 64 KiB is 16 pages of 4 KiB: large enough
/// that a sequential scroll touches few syscalls, small enough that a cache miss
/// costs one `pread` of ordinary size.
pub const PAGE_SIZE: usize = 64 * 1024;

/// Random-access view of the bytes being edited.
pub trait ByteSource: Send + Sync {
    fn len(&self) -> u64;

    /// Copy up to `buf.len()` bytes starting at `offset`.
    ///
    /// Returns the number of bytes actually copied, which may be short (including
    /// due to a short OS read). A zero result before `len()` is a contract violation.
    /// Callers must handle partial reads and must not assume a full read.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

// ---------------------------------------------------------------------------
// mmap source
// ---------------------------------------------------------------------------

/// Zero-copy read-only source backed by `memmap2`.
pub struct MmapSource {
    map: memmap2::Mmap,
}

impl MmapSource {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        if len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "refusing to mmap an empty file",
            ));
        }
        // SAFETY: read-only mapping. It is only sound while nothing truncates the
        // file. That is why write mode and the "file changed on disk" check must
        // use `PreadCache` / reopen instead of trusting this mapping.
        let map = unsafe { memmap2::Mmap::map(&file)? };
        Ok(Self { map })
    }

    /// Zero-copy access to the whole file. The GUI's hot path uses this directly;
    /// `read_at` exists only so the same code can also run over `PreadCache`.
    pub fn slice(&self) -> &[u8] {
        &self.map
    }
}

impl ByteSource for MmapSource {
    fn len(&self) -> u64 {
        self.map.len() as u64
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let bytes = self.map.as_ref();
        let start = offset as usize;
        if start >= bytes.len() {
            return Ok(0);
        }
        let n = buf.len().min(bytes.len() - start);
        buf[..n].copy_from_slice(&bytes[start..start + n]);
        Ok(n)
    }
}

// ---------------------------------------------------------------------------
// pread page cache
// ---------------------------------------------------------------------------

/// A slot is either a valid cached page (`tag` = page index) or free.
struct Slot {
    tag: u64,
    valid: bool,
    filled: usize,
    data: Box<[u8]>,
}

/// Direct-mapped page cache over `pread`.
///
/// Direct-mapped (slot = page % n_slots) rather than an LRU: it is a single
/// multiply-and-mask with no bookkeeping on the hit path, and the access patterns
/// that matter here (sequential scroll, page-down, goto) are stride-1, so conflict
/// misses basically never happen. Each slot has its own mutex, so a search thread
/// and the UI thread can be pulling different pages without serialising.
pub struct PreadCache {
    file: File,
    len: u64,
    slots: Box<[Mutex<Slot>]>,
    mask: usize,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl PreadCache {
    pub fn open(path: &Path, max_pages: usize) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Self::from_file(file, len, max_pages)
    }

    pub fn from_file(file: File, len: u64, max_pages: usize) -> io::Result<Self> {
        let n_slots = max_pages.max(1).next_power_of_two();
        let slots = (0..n_slots)
            .map(|_| {
                Mutex::new(Slot {
                    tag: u64::MAX,
                    valid: false,
                    filled: 0,
                    data: vec![0u8; PAGE_SIZE].into_boxed_slice(),
                })
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Ok(Self {
            file,
            len,
            slots,
            mask: n_slots - 1,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        })
    }

    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    pub fn misses(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }
}

impl ByteSource for PreadCache {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let mut done = 0usize;
        while done < buf.len() {
            let off = offset + done as u64;
            if off >= self.len {
                break;
            }
            let page = off / PAGE_SIZE as u64;
            let in_page = (off % PAGE_SIZE as u64) as usize;
            let slot_idx = (page as usize) & self.mask;
            let page_remaining = (self.len - off).min((PAGE_SIZE - in_page) as u64) as usize;

            let mut slot = self.slots[slot_idx].lock().unwrap();
            if !slot.valid || slot.tag != page {
                let page_start = page * PAGE_SIZE as u64;
                let want = (self.len - page_start).min(PAGE_SIZE as u64) as usize;
                let mut n = 0;
                while n < want {
                    match self
                        .file
                        .read_at(&mut slot.data[n..want], page_start + n as u64)
                    {
                        Ok(0) => break,
                        Ok(got) => n += got,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e),
                    }
                }
                slot.filled = n;
                slot.tag = page;
                slot.valid = true;
                self.misses.fetch_add(1, Ordering::Relaxed);
            } else {
                self.hits.fetch_add(1, Ordering::Relaxed);
            }

            let avail = slot.filled.saturating_sub(in_page);
            if avail == 0 {
                break;
            }
            let n = avail.min(buf.len() - done).min(page_remaining);
            buf[done..done + n].copy_from_slice(&slot.data[in_page..in_page + n]);
            done += n;
        }
        Ok(done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};
    use std::path::PathBuf;

    fn temp_file(bytes: &[u8]) -> (PathBuf, File) {
        let path = std::env::temp_dir().join(format!(
            "hexcore-buffer-{}-{}.bin",
            std::process::id(),
            bytes.len()
        ));
        let mut f = File::create(&path).unwrap();
        f.write_all(bytes).unwrap();
        f.flush().unwrap();
        f.seek(SeekFrom::Start(0)).unwrap();
        let file = File::open(&path).unwrap();
        (path, file)
    }

    #[test]
    fn pread_cache_reads_across_pages_and_records_hits() {
        let mut bytes = vec![0u8; PAGE_SIZE + 128];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        let (path, file) = temp_file(&bytes);
        let cache = PreadCache::from_file(file, bytes.len() as u64, 4).unwrap();
        let mut got = vec![0u8; 100];
        let offset = PAGE_SIZE as u64 - 37;
        let n = cache.read_at(offset, &mut got).unwrap();
        assert_eq!(
            n,
            got.len(),
            "got {n} bytes instead of {}, misses={}, hits={}, buffer={got:?}",
            got.len(),
            cache.misses(),
            cache.hits()
        );
        assert_eq!(got, bytes[offset as usize..offset as usize + got.len()]);
        assert_eq!(cache.misses(), 2);
        let mut got_again = vec![0u8; 100];
        assert_eq!(cache.read_at(offset, &mut got_again).unwrap(), 100);
        assert_eq!(got_again, got);
        assert_eq!(cache.hits(), 2);
        drop(cache);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn pread_cache_handles_eof_and_short_last_page() {
        let bytes = b"short fixture";
        let (path, file) = temp_file(bytes);
        let cache = PreadCache::from_file(file, bytes.len() as u64, 2).unwrap();
        let mut buf = [0u8; 64];
        assert_eq!(cache.read_at(0, &mut buf).unwrap(), bytes.len());
        assert_eq!(&buf[..bytes.len()], bytes);
        assert_eq!(cache.read_at(bytes.len() as u64, &mut buf).unwrap(), 0);
        drop(cache);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn mmap_rejects_empty_file_and_reads_nonempty() {
        let path = std::env::temp_dir().join(format!("hexcore-empty-{}.bin", std::process::id()));
        File::create(&path).unwrap();
        let err = match MmapSource::open(&path) {
            Ok(_) => panic!("empty file should not be mmaped"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        std::fs::remove_file(&path).unwrap();

        let bytes = b"mapped bytes";
        let (path, _) = temp_file(bytes);
        let map = MmapSource::open(&path).unwrap();
        assert_eq!(map.slice(), bytes);
        std::fs::remove_file(&path).unwrap();
    }
}
