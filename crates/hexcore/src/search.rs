//! Search: `memchr`'s SIMD scanners, chunked and parallelised, cancellable.
//!
//! Design notes that matter for the "instant search" goal:
//!
//! * **Prescan first.** Most searches hit within a screen or two of the cursor. A
//!   sequential prescan over the first few MB answers those in well under a
//!   millisecond, long before a 64-way parallel scan of the whole file could report.
//! * **Then fan out.** The remainder is scanned in fixed chunks, one per rayon task.
//!   Throughput scales with cores, which is what makes a full-file "not found"
//!   answer take tens of milliseconds instead of seconds.
//! * **Cancellable.** Every chunk checks one relaxed atomic load. Typing the next
//!   character in the search box therefore costs at most one chunk of wasted work,
//!   not a torn-down thread.
//! * **Overlap at chunk boundaries.** Each chunk scans `needle.len() - 1` bytes past
//!   its end but only counts matches that *start* inside it, so a match straddling a
//!   chunk edge is found exactly once.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use memchr::memmem;
use rayon::prelude::*;

use crate::buffer::ByteSource;

/// How many bytes to scan sequentially before fanning out.
const DEFAULT_PRESCAN: usize = 4 << 20;
/// Per-task chunk for the parallel phase. 8 MiB keeps task setup negligible and
/// still gives 64 chunks for a 512 MiB file (i.e. many more than the core count).
const DEFAULT_CHUNK: usize = 8 << 20;

/// All matches for one query, with the bookkeeping the UI needs.
pub struct FindAll {
    pub hits: Vec<u64>,
    /// Total matches found (may exceed `hits.len()` if `truncated`).
    pub count: u64,
    /// True when the hit cap was reached and collection stopped.
    pub truncated: bool,
    pub bytes_scanned: u64,
    pub elapsed_ns: u128,
    /// Number of bytes already inspected when a cancellable scan stopped.
    pub progress_bytes: u64,
    /// Whether cancellation interrupted this operation. Partial results are not final.
    pub cancelled: bool,
}

impl FindAll {
    pub fn bytes_per_second(&self) -> f64 {
        if self.elapsed_ns == 0 {
            return 0.0;
        }
        self.bytes_scanned as f64 / (self.elapsed_ns as f64 / 1e9)
    }
}

pub struct SearchEngine {
    pool: Arc<rayon::ThreadPool>,
    pub threads: usize,
    pub chunk: usize,
    pub prescan: usize,
}

impl Default for SearchEngine {
    fn default() -> Self {
        Self::with_threads(rayon::current_num_threads())
    }
}

impl SearchEngine {
    /// Build an engine with a dedicated Rayon pool. This makes worker-count
    /// comparisons real and avoids silently depending on Rayon global settings.
    pub fn with_threads(threads: usize) -> Self {
        let threads = threads.max(1);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("hex-search-{i}"))
            .build()
            .expect("a positive search worker count should create a Rayon pool");
        Self {
            pool: Arc::new(pool),
            threads,
            chunk: DEFAULT_CHUNK,
            prescan: DEFAULT_PRESCAN,
        }
    }

    /// Configure chunk and prescan sizes, primarily useful for tests and tuning.
    pub fn with_config(threads: usize, chunk: usize, prescan: usize) -> Self {
        let mut engine = Self::with_threads(threads);
        engine.chunk = chunk.max(1);
        engine.prescan = prescan;
        engine
    }

    fn install_pool<R: Send>(&self, f: impl FnOnce() -> R + Send) -> R {
        self.pool.install(f)
    }

    /// Find the first match at or after `from`.
    ///
    /// Returns the absolute offset of the earliest match in the file, not merely
    /// the first one any thread happened to see.
    pub fn find_first_slice(
        &self,
        hay: &[u8],
        needle: &[u8],
        from: usize,
        cancel: &AtomicBool,
    ) -> Option<u64> {
        if needle.is_empty() || from >= hay.len() || cancel.load(Ordering::Relaxed) {
            return None;
        }
        let hay = &hay[from..];

        // Phase 1: the common case — a hit within the first few MB.
        let prescan = self.prescan.min(hay.len());
        // Include enough lookahead that a candidate beginning inside the prescan
        // window but ending just beyond it is still visible. Only accept starts
        // whose first byte lies inside the intended window.
        let prescan_scan_end = (prescan + needle.len().saturating_sub(1)).min(hay.len());
        if let Some(p) = memmem::find(&hay[..prescan_scan_end], needle) {
            if p < prescan {
                return Some((from + p) as u64);
            }
        }
        if cancel.load(Ordering::Relaxed) {
            return None;
        }

        // Phase 2: every remaining chunk in parallel, then take the lowest chunk
        // that has a hit. Deterministic, complete, and no cancellation hazards.
        let chunk = self.chunk.max(needle.len()).max(1);
        // Scan disjoint start ranges with needle-length overlap. A match belongs
        // to the chunk containing its first byte, even when its tail crosses the
        // boundary. This preserves first-hit ordering and finds every boundary hit.
        let n_chunks = hay.len().div_ceil(chunk);
        let per_chunk: Vec<Option<usize>> = self.install_pool(|| {
            (0..n_chunks)
                .into_par_iter()
                .map(|i| {
                    if cancel.load(Ordering::Relaxed) {
                        return None;
                    }
                    let start = i * chunk;
                    let end = ((i + 1) * chunk).min(hay.len());
                    let scan_end = (end + needle.len().saturating_sub(1)).min(hay.len());
                    memmem::find(&hay[start..scan_end], needle)
                        .filter(|p| start + *p < end)
                        .map(|p| start + p)
                })
                .collect()
        });

        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        per_chunk
            .into_iter()
            .flatten()
            .min()
            .map(|p| (from + p) as u64)
    }

    /// Count every non-overlapping match in `hay` (the `grep -o` convention: a
    /// self-overlapping pattern like "aa" in "aaa" counts once).
    pub fn count_slice(&self, hay: &[u8], needle: &[u8], cancel: &AtomicBool) -> Option<u64> {
        if needle.is_empty() || hay.is_empty() {
            return Some(0);
        }
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        // Global greedy non-overlap is stateful across boundaries. Scan once from
        // the last accepted match end; memmem::find uses optimized native scanners.
        // Unlike repeated whole-tail searches, this advances monotonically and stays
        // linear in the input size even when matches are dense.
        let mut count = 0u64;
        let mut cursor = 0usize;
        while cursor + needle.len() <= hay.len() {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            match memmem::find(&hay[cursor..], needle) {
                Some(found) => {
                    cursor += found + needle.len();
                    count += 1;
                }
                None => break,
            }
        }
        if cancel.load(Ordering::Relaxed) {
            None
        } else {
            Some(count)
        }
    }

    /// Collect all (including overlapping) matches with a cap, for the results pane.
    /// Results are sorted by file offset. This operation runs on a worker thread;
    /// cancellation clears partial data and is reported in `FindAll::cancelled`.
    pub fn find_all_slice(
        &self,
        hay: &[u8],
        needle: &[u8],
        from: usize,
        limit: usize,
        cancel: &AtomicBool,
    ) -> FindAll {
        let start_time = Instant::now();
        let mut hits = Vec::with_capacity(limit.min(4096));
        let mut truncated = false;

        if needle.is_empty() || from >= hay.len() || limit == 0 || cancel.load(Ordering::Relaxed) {
            return FindAll {
                hits,
                count: 0,
                truncated: false,
                bytes_scanned: 0,
                elapsed_ns: start_time.elapsed().as_nanos(),
                progress_bytes: 0,
                cancelled: cancel.load(Ordering::Relaxed),
            };
        }

        let hay = &hay[from..];
        let plen = needle.len().max(1);
        let chunk = self.chunk.max(plen).max(1);
        let n = hay.len();
        let n_chunks = n.div_ceil(chunk);
        let bounded_limit = limit.min(1_000_000);

        // Chunks are scanned in parallel but results must be reported in file order,
        // so each chunk returns its own hit list, capped globally after collection.
        let per_chunk: Vec<Vec<u64>> = self.install_pool(|| {
            (0..n_chunks)
                .into_par_iter()
                .map(|i| {
                    let mut local = Vec::new();
                    if cancel.load(Ordering::Relaxed) {
                        return local;
                    }
                    let start = i * chunk;
                    let end = ((i + 1) * chunk).min(n);
                    let scan_end = (end + plen - 1).min(n);
                    let mut search_from = start;
                    while search_from < scan_end {
                        match memmem::find(&hay[search_from..scan_end], needle) {
                            Some(rel) => {
                                let found = search_from + rel;
                                if found >= end {
                                    break;
                                }
                                local.push((from + found) as u64);
                                search_from = found + 1; // allow overlapping matches
                            }
                            None => break,
                        }
                    }
                    local
                })
                .collect()
        });

        let mut count = 0u64;
        for local in per_chunk {
            count += local.len() as u64;
            for h in local {
                if hits.len() < bounded_limit {
                    hits.push(h);
                } else {
                    truncated = true;
                }
            }
        }

        let cancelled = cancel.load(Ordering::Relaxed);
        FindAll {
            hits: if cancelled { Vec::new() } else { hits },
            count: if cancelled { 0 } else { count },
            truncated: !cancelled && truncated,
            bytes_scanned: if cancelled { 0 } else { n as u64 },
            elapsed_ns: start_time.elapsed().as_nanos(),
            progress_bytes: if cancelled { 0 } else { n as u64 },
            cancelled,
        }
    }

    /// Count all overlapping matches and retain only the first `limit` offsets.
    /// A zero `limit` still counts matches. Cancellation returns an explicit flag and
    /// no partial count, while `progress_bytes` reports completed chunk coverage.
    pub fn count_all_slice(
        &self,
        hay: &[u8],
        needle: &[u8],
        from: usize,
        limit: usize,
        cancel: &AtomicBool,
    ) -> FindAll {
        let started = Instant::now();
        let mut result = FindAll {
            hits: Vec::with_capacity(limit.min(4096)),
            count: 0,
            truncated: false,
            bytes_scanned: 0,
            elapsed_ns: 0,
            progress_bytes: 0,
            cancelled: false,
        };
        if needle.is_empty() || from >= hay.len() {
            result.elapsed_ns = started.elapsed().as_nanos();
            return result;
        }
        if cancel.load(Ordering::Relaxed) {
            result.cancelled = true;
            result.elapsed_ns = started.elapsed().as_nanos();
            return result;
        }
        let data = &hay[from..];
        let chunk = self.chunk.max(needle.len()).max(1);
        let mut cursor = 0usize;
        while cursor < data.len() {
            if cancel.load(Ordering::Relaxed) {
                result.hits.clear();
                result.count = 0;
                result.truncated = false;
                result.cancelled = true;
                result.elapsed_ns = started.elapsed().as_nanos();
                return result;
            }
            let end = (cursor + chunk).min(data.len());
            let scan_end = (end + needle.len().saturating_sub(1)).min(data.len());
            let mut search_from = cursor;
            while search_from < scan_end {
                let Some(rel) = memmem::find(&data[search_from..scan_end], needle) else {
                    break;
                };
                let found = search_from + rel;
                if found >= end {
                    break;
                }
                result.count = result.count.saturating_add(1);
                if result.hits.len() < limit {
                    result.hits.push((from + found) as u64);
                } else {
                    result.truncated = true;
                }
                search_from = found + 1;
            }
            result.progress_bytes = end as u64;
            cursor = end;
        }
        result.bytes_scanned = data.len() as u64;
        result.elapsed_ns = started.elapsed().as_nanos();
        result
    }

    /// Count all overlapping matches from a byte source, retaining only `limit`
    /// offsets. `progress` is called from this worker thread after each chunk and
    /// must not block or touch UI state.
    pub fn count_all_document(
        &self,
        src: &dyn ByteSource,
        needle: &[u8],
        from: u64,
        limit: usize,
        cancel: &AtomicBool,
        mut progress: impl FnMut(u64, u64),
    ) -> io::Result<FindAll> {
        let started = Instant::now();
        let len = src.len();
        let mut result = FindAll {
            hits: Vec::with_capacity(limit.min(4096)),
            count: 0,
            truncated: false,
            bytes_scanned: 0,
            elapsed_ns: 0,
            progress_bytes: 0,
            cancelled: false,
        };
        if needle.is_empty() || from >= len {
            result.elapsed_ns = started.elapsed().as_nanos();
            return Ok(result);
        }
        if cancel.load(Ordering::Relaxed) {
            result.cancelled = true;
            result.elapsed_ns = started.elapsed().as_nanos();
            return Ok(result);
        }
        let chunk = self.chunk.max(needle.len()).max(1);
        let mut buffer = vec![0u8; chunk + needle.len().saturating_sub(1)];
        let mut carry = 0usize;
        let mut offset = from;
        while offset < len {
            if cancel.load(Ordering::Relaxed) {
                result.hits.clear();
                result.count = 0;
                result.truncated = false;
                result.cancelled = true;
                result.elapsed_ns = started.elapsed().as_nanos();
                return Ok(result);
            }
            let want = chunk.min((len - offset) as usize);
            let n = src.read_at(offset, &mut buffer[carry..carry + want])?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "byte source returned 0 before its advertised length",
                ));
            }
            let scan_len = carry + n;
            let valid_starts_end = scan_len.saturating_sub(needle.len().saturating_sub(1));
            let mut search_from = 0usize;
            while search_from < valid_starts_end {
                if cancel.load(Ordering::Relaxed) {
                    result.hits.clear();
                    result.count = 0;
                    result.truncated = false;
                    result.cancelled = true;
                    result.elapsed_ns = started.elapsed().as_nanos();
                    return Ok(result);
                }
                let Some(rel) = memmem::find(&buffer[search_from..scan_len], needle) else {
                    break;
                };
                let found = search_from + rel;
                if found >= valid_starts_end {
                    break;
                }
                result.count = result.count.saturating_add(1);
                if result.hits.len() < limit {
                    result
                        .hits
                        .push(offset.saturating_sub(carry as u64) + found as u64);
                } else {
                    result.truncated = true;
                }
                search_from = found + 1;
            }
            let keep = needle.len().saturating_sub(1).min(scan_len);
            buffer.copy_within(scan_len - keep..scan_len, 0);
            carry = keep;
            offset += n as u64;
            result.progress_bytes = offset.saturating_sub(from);
            progress(result.progress_bytes, len - from);
        }
        result.bytes_scanned = len - from;
        result.elapsed_ns = started.elapsed().as_nanos();
        Ok(result)
    }

    /// Search any [`ByteSource`] without requiring a memory map: reads `chunk`-sized
    /// blocks, carrying `needle.len()-1` bytes across the boundary. This is the path
    /// used on write-mode buffers and block devices.
    pub fn find_first_source(
        &self,
        src: &dyn ByteSource,
        needle: &[u8],
        from: u64,
        cancel: &AtomicBool,
    ) -> io::Result<Option<u64>> {
        if needle.is_empty() || from >= src.len() {
            return Ok(None);
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "search cancelled",
            ));
        }
        let plen = needle.len();
        let carry_max = plen - 1;
        let chunk = self.chunk.max(plen).max(1);
        let mut buf = vec![0u8; chunk + carry_max];
        let mut carry = 0usize;
        let mut off = from;

        while off < src.len() {
            if cancel.load(Ordering::Relaxed) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "search cancelled",
                ));
            }
            let want = chunk.min((src.len() - off) as usize);
            let n = src.read_at(off, &mut buf[carry..carry + want])?;
            if n == 0 {
                // A zero-byte read before the advertised length is reached violates
                // ByteSource's EOF contract; report it instead of silently treating
                // a truncated/inconsistent source as a clean "not found".
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "byte source returned 0 before its advertised length",
                ));
            }
            let scan_len = carry + n;
            if let Some(p) = memmem::find(&buf[..scan_len], needle) {
                let abs = off - carry as u64 + p as u64;
                // A match wholly inside the carry was already reported or is behind us.
                if abs >= from {
                    return Ok(Some(abs));
                }
            }
            // Keep the tail so the next chunk can complete a straddling match.
            let keep = carry_max.min(scan_len);
            buf.copy_within(scan_len - keep..scan_len, 0);
            carry = keep;
            off += n as u64;
        }
        if cancel.load(Ordering::Relaxed) {
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "search cancelled",
            ))
        } else {
            Ok(None)
        }
    }
}
