//! `hexcore` — the GUI-independent heart of the hex editor.
//!
//! The design rule for this crate: **nothing here knows about GTK**. The GUI asks
//! for "the bytes for the visible rows" and hands back a string + colour runs.
//! Everything that could make scrolling or searching slow is measurable without a
//! display, which is why this crate can be benchmarked on a headless machine.
//!
//! Modules:
//! - [`buffer`]  — byte sources: memory-mapped read path and a `pread` page cache.
//! - [`search`]  — pattern search built on `memchr`'s SIMD scanners, parallelised.
//! - [`format`]  — the per-frame row formatter (hex + ASCII + colour runs).

pub mod buffer;
pub mod document;
pub mod format;
pub mod search;

pub use buffer::{ByteSource, MmapSource, PreadCache, PAGE_SIZE};
pub use document::{
    ByteEdit, EditableDocument, SaveOutcome, SpliceOutcome, MAX_DOCUMENT_SIZE,
};
pub use format::{classify, ByteClass, RowFormatter};
pub use search::{FindAll, SearchEngine};
