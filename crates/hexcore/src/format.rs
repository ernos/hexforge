//! Fast, allocation-free row formatting for the GTK draw callback.
//!
//! Each byte is rendered as two hex digits plus a separator. In v1, the GUI can
//! either draw individual glyphs via one reusable Pango layout per row, or consume
//! `RowFormatter::format_into`'s stable ASCII string and apply byte-class colors as
//! Pango attribute runs. The returned structure tells the UI exactly where each
//! byte belongs without allocating per cell.

/// Semantic byte class used for syntax-like coloring in the hex and ASCII panes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ByteClass {
    Zero,
    Printable,
    Whitespace,
    Control,
    High,
}

/// Classify one byte for optional subtle highlighting.
#[inline]
pub fn classify(b: u8) -> ByteClass {
    match b {
        0 => ByteClass::Zero,
        b' ' | b'\t' | b'\n' | b'\r' => ByteClass::Whitespace,
        b'!'..=b'~' => ByteClass::Printable,
        0x01..=0x1f | 0x7f => ByteClass::Control,
        _ => ByteClass::High,
    }
}

/// Reusable formatter. Construct once when opening a file; call `format_into` once
/// per visible row as the viewport is redrawn.
pub struct RowFormatter {
    bytes_per_row: usize,
    hex: Vec<u8>,
    ascii: Vec<u8>,
    classes: Vec<ByteClass>,
}

impl RowFormatter {
    pub fn new(bytes_per_row: usize) -> Self {
        let n = bytes_per_row.max(1);
        Self {
            bytes_per_row: n,
            hex: vec![b' '; n * 3 - 1],
            ascii: vec![b' '; n],
            classes: vec![ByteClass::Control; n],
        }
    }

    pub fn bytes_per_row(&self) -> usize {
        self.bytes_per_row
    }

    /// Format bytes into reusable buffers.
    ///
    /// Returns `(hex_bytes, ascii_bytes, classes)`; each slice is valid only until
    /// the next call on this formatter. The hex layout is `XX XX XX`, no trailing
    /// spaces. At EOF, missing bytes are spaces, not zeroes.
    pub fn format_into(&mut self, data: &[u8]) -> (&[u8], &[u8], &[ByteClass]) {
        self.hex.fill(b' ');
        self.ascii.fill(b' ');
        let n = data.len().min(self.bytes_per_row);
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        for (i, &b) in data[..n].iter().enumerate() {
            let at = i * 3;
            self.hex[at] = HEX[(b >> 4) as usize];
            self.hex[at + 1] = HEX[(b & 0x0f) as usize];
            self.ascii[i] = if (0x20..=0x7e).contains(&b) { b } else { b'.' };
            self.classes[i] = classify(b);
        }
        (&self.hex, &self.ascii, &self.classes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_simple_row() {
        let mut f = RowFormatter::new(4);
        let (hex, ascii, classes) = f.format_into(&[0x41, 0x00, 0xff, 0x20]);
        assert_eq!(hex, b"41 00 FF 20");
        assert_eq!(ascii, b"A.. ");
        assert_eq!(
            classes,
            &[
                ByteClass::Printable,
                ByteClass::Zero,
                ByteClass::High,
                ByteClass::Whitespace
            ]
        );
    }

    #[test]
    fn eof_padding_is_spaces() {
        let mut f = RowFormatter::new(4);
        let (hex, ascii, _) = f.format_into(&[0x01]);
        assert_eq!(hex, b"01         ");
        assert_eq!(ascii, b".   ");
    }
}

#[cfg(test)]
mod search_tests {
    use crate::search::SearchEngine;
    use std::sync::atomic::AtomicBool;

    fn naive_find_first(hay: &[u8], needle: &[u8], from: usize) -> Option<u64> {
        if needle.is_empty() || from > hay.len() {
            return None;
        }
        hay[from..]
            .windows(needle.len())
            .position(|window| window == needle)
            .map(|offset| (from + offset) as u64)
    }

    fn naive_overlapping(hay: &[u8], needle: &[u8], from: usize) -> Vec<u64> {
        if needle.is_empty() || from > hay.len() {
            return Vec::new();
        }
        if needle.len() > hay.len() - from {
            return Vec::new();
        }
        hay[from..]
            .windows(needle.len())
            .enumerate()
            .filter_map(|(i, window)| (window == needle).then_some((from + i) as u64))
            .collect()
    }

    fn naive_greedy_count(hay: &[u8], needle: &[u8]) -> u64 {
        if needle.is_empty() {
            return 0;
        }
        let mut count = 0;
        let mut cursor = 0;
        while cursor + needle.len() <= hay.len() {
            if let Some(found) = hay[cursor..]
                .windows(needle.len())
                .position(|window| window == needle)
            {
                cursor += found + needle.len();
                count += 1;
            } else {
                break;
            }
        }
        count
    }

    #[test]
    fn chunk_boundary_counting() {
        let engine = SearchEngine::with_config(2, 4, 0);
        let cancel = AtomicBool::new(false);
        assert_eq!(engine.count_slice(b"aaaabaa", b"ab", &cancel), Some(1));
    }

    #[test]
    fn match_across_chunk_boundary() {
        let engine = SearchEngine::with_config(2, 4, 0);
        let cancel = AtomicBool::new(false);
        assert_eq!(engine.count_slice(b"0123ABCDEF", b"3A", &cancel), Some(1));
        assert_eq!(
            engine.find_first_slice(b"0123ABCDEF", b"3A", 0, &cancel),
            Some(3)
        );
    }

    #[test]
    fn first_match_crossing_prescan_boundary_is_found() {
        let engine = SearchEngine::with_config(2, 4, 4);
        let cancel = AtomicBool::new(false);
        assert_eq!(
            engine.find_first_slice(b"0123ABCDEF", b"3A", 0, &cancel),
            Some(3)
        );
    }

    #[test]
    fn count_preserves_global_greedy_non_overlap() {
        let engine = SearchEngine::with_config(2, 2, 0);
        let cancel = AtomicBool::new(false);
        assert_eq!(engine.count_slice(b"abbb", b"bb", &cancel), Some(1));
    }

    #[test]
    fn cancelled_first_search_returns_none() {
        let engine = SearchEngine::default();
        let cancel = AtomicBool::new(true);
        assert_eq!(
            engine.find_first_slice(b"find me", b"find", 0, &cancel),
            None
        );
        assert_eq!(engine.count_slice(b"find me", b"missing", &cancel), None);
    }

    #[test]
    fn deterministic_randomized_inputs_match_naive_reference() {
        let cancel = AtomicBool::new(false);
        let alphabet = [0u8, 1, 0x41];
        let mut state = 0x7f4a_7c15_d1ce_4e5b_u64;

        for case in 0..100 {
            let hay_len = (next_random(&mut state) as usize) % 512;
            let mut hay = vec![0u8; hay_len];
            for byte in &mut hay {
                *byte = alphabet[(next_random(&mut state) as usize) % alphabet.len()];
            }
            let needle_len = (next_random(&mut state) as usize % 12) + 1;
            let needle: Vec<u8> = (0..needle_len)
                .map(|_| alphabet[(next_random(&mut state) as usize) % alphabet.len()])
                .collect();
            let from = if hay.is_empty() {
                0
            } else {
                (next_random(&mut state) as usize) % (hay.len() + 1)
            };
            let expected_first = naive_find_first(&hay, &needle, from);
            let expected_all = naive_overlapping(&hay, &needle, from);
            let expected_count = Some(naive_greedy_count(&hay, &needle));

            for chunk in [1, 7, 17, 64] {
                let engine = SearchEngine::with_config(2, chunk, 8);
                assert_eq!(
                    engine.find_first_slice(&hay, &needle, from, &cancel),
                    expected_first,
                    "case={case} first mismatch hay={hay:?} needle={needle:?} from={from} chunk={chunk}"
                );
                let actual = engine.find_all_slice(&hay, &needle, from, usize::MAX, &cancel);
                assert_eq!(
                    actual.hits, expected_all,
                    "case={case} all mismatch chunk={chunk}"
                );
                assert_eq!(actual.count, expected_all.len() as u64);
                assert_eq!(
                    engine.count_slice(&hay, &needle, &cancel),
                    expected_count,
                    "case={case} count mismatch chunk={chunk}"
                );
            }
        }
    }

    fn next_random(state: &mut u64) -> u64 {
        *state ^= *state >> 12;
        *state ^= *state << 25;
        *state ^= *state >> 27;
        state.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    #[test]
    fn count_all_document_matches_slice_count_and_boundaries() {
        use crate::buffer::ByteSource;
        use crate::search::SearchEngine;
        use std::sync::atomic::AtomicBool;

        struct Mem(Vec<u8>);
        impl ByteSource for Mem {
            fn len(&self) -> u64 {
                self.0.len() as u64
            }
            fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
                let offset = offset as usize;
                if offset >= self.0.len() {
                    return Ok(0);
                }
                let n = buf.len().min(self.0.len() - offset);
                buf[..n].copy_from_slice(&self.0[offset..offset + n]);
                Ok(n)
            }
        }
        let engine = SearchEngine::with_config(2, 4, 0);
        let cancel = AtomicBool::new(false);
        let source = Mem(b"abbb-abbb".to_vec());
        let result = engine
            .count_all_document(&source, b"bb", 0, 10, &cancel, |_, _| {})
            .unwrap();
        assert_eq!(result.hits, vec![1, 2, 6, 7]);
        assert_eq!(result.count, 4);
        assert_eq!(result.progress_bytes, source.len());
        let capped = engine
            .count_all_document(&source, b"bb", 0, 2, &cancel, |_, _| {})
            .unwrap();
        assert_eq!(capped.hits, vec![1, 2]);
        assert_eq!(capped.count, 4);
        assert!(capped.truncated);
    }

    #[test]
    fn find_all_reports_boundary_hits_and_cancellation() {
        let engine = SearchEngine::with_config(2, 4, 0);
        let cancel = AtomicBool::new(false);
        let result = engine.find_all_slice(b"0123ABCDEF", b"3A", 0, 10, &cancel);
        assert_eq!(result.hits, vec![3]);
        assert_eq!(result.count, 1);
        assert!(!result.cancelled);

        let overlaps = engine.find_all_slice(b"aaa", b"aa", 0, 10, &cancel);
        assert_eq!(overlaps.hits, vec![0, 1]);
        assert_eq!(overlaps.count, 2);
        assert_eq!(engine.count_slice(b"aaa", b"aa", &cancel), Some(1));

        let boundary_overlaps = engine.find_all_slice(b"abbb", b"bb", 0, 10, &cancel);
        assert_eq!(boundary_overlaps.hits, vec![1, 2]);
        assert_eq!(boundary_overlaps.count, 2);
        assert_eq!(engine.count_slice(b"abbb", b"bb", &cancel), Some(1));

        let cancelled = AtomicBool::new(true);
        let result = engine.find_all_slice(b"0123ABCDEF", b"3A", 0, 10, &cancelled);
        assert!(result.hits.is_empty());
        assert_eq!(result.count, 0);
        assert!(result.cancelled);
    }
}

// Keep `io` in this module's import namespace for API docs and to make it obvious
// that the GTK adapter must handle fallible reads (external truncation / I/O errors).
#[allow(unused_imports)]
use std::io;
