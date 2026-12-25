//! Headless core microbenchmarks.
//!
//! Usage:
//!   cargo run --release -p hexcore --bin bench -- [size-MiB] [--random] [--workers=1,2,4]
//!   HEXBENCH_FILE=/path/to/file cargo run --release -p hexcore --bin bench
//!
//! Synthetic fixtures are written and synced before timing. Use `--random` for a
//! deterministic pseudorandom byte pattern rather than repeated 0x41. Search output
//! separates near-hit, late-hit and absent patterns. `mmap` data is read once before
//! timed runs, so these numbers represent warm page cache, not cold storage.

use hexcore::{ByteSource, MmapSource, RowFormatter, SearchEngine};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Instant;

fn main() -> io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mib = args
        .iter()
        .find(|a| !a.starts_with("--"))
        .and_then(|a| a.parse::<usize>().ok())
        .unwrap_or(256);
    let random = args.iter().any(|a| a == "--random");
    let sparse = args.iter().any(|a| a == "--sparse");
    let workers_arg = args
        .iter()
        .find_map(|a| a.strip_prefix("--workers="))
        .unwrap_or("1,2,4,6");
    let workers: Vec<usize> = workers_arg
        .split(',')
        .filter_map(|s| s.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .collect();
    if workers.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no valid worker counts",
        ));
    }

    let (path, cleanup) = match std::env::var_os("HEXBENCH_FILE") {
        Some(p) => (PathBuf::from(p), false),
        None => {
            let path = std::env::temp_dir().join(format!(
                "hexbench-{}-{mib}-{}.bin",
                std::process::id(),
                if random { "random" } else { "repeat" }
            ));
            make_fixture(&path, mib.saturating_mul(1024 * 1024), random, sparse)?;
            (path, true)
        }
    };
    let source = MmapSource::open(&path)?;
    let size = source.len() as usize;
    let mut mapped = source.slice();

    println!(
        "file: {} ({:.1} MiB)",
        path.display(),
        size as f64 / 1_048_576.0
    );
    println!(
        "available CPUs: {}",
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
    );
    println!(
        "fixture: {}; cache: warm before timed tests",
        if sparse {
            "sparse zero-filled"
        } else if random {
            "deterministic pseudorandom"
        } else {
            "repeated 0x41"
        }
    );
    println!("workers: {workers:?}");

    // Touch every page to clearly define the search measurements as warm-cache.
    let mut page_sink = 0u8;
    for page in mapped.chunks(4096) {
        page_sink ^= page[0];
    }
    std::hint::black_box(page_sink);

    let mut random_page_sink = 0u8;
    let page_count = mapped.len().div_ceil(4096).max(1);
    let page_jumps = 10_000usize.min(page_count);
    let t = Instant::now();
    for i in 0..page_jumps {
        let page_index = (i.wrapping_mul(7919)) % page_count;
        let offset = page_index * 4096;
        random_page_sink ^= mapped[offset];
    }
    let random_page_dt = t.elapsed();
    println!("random mapped 4KiB page probes ({page_jumps}): {:.2} us/probe; checksum={random_page_sink}", random_page_dt.as_secs_f64() * 1e6 / page_jumps.max(1) as f64);

    // Random-access row formatting. The offset sequence intentionally jumps across
    // the whole mapping; output includes formatter-only cost, not disk or GTK work.
    let mut formatter = RowFormatter::new(16);
    let n_rows = (size / 16).max(1);
    let jumps = 10_000u64.min(n_rows as u64);
    let mut sink = 0u64;
    let t = Instant::now();
    for i in 0..jumps {
        let row = ((i.wrapping_mul(7919)) % n_rows as u64) * 16;
        let start = row as usize;
        let end = (start + 16).min(mapped.len());
        let (hex, ascii, _) = formatter.format_into(&mapped[start..end]);
        sink = sink
            .wrapping_add(hex[0] as u64)
            .wrapping_add(ascii[0] as u64);
    }
    let dt = t.elapsed();
    println!(
        "random row format ({jumps}): {:.2} us/row; checksum={sink}",
        dt.as_secs_f64() * 1e6 / jumps.max(1) as f64
    );

    // Build an owned search buffer. This deliberately isolates search CPU from the
    // fixture mutation and keeps the measured scan warm; the copy is not timed.
    let mut search_data = mapped.to_vec();
    let early = b"HEXEDITOR-EARLY-MARKER";
    let late = b"HEXEDITOR-LATE-MARKER";
    let absent = b"HEXEDITOR-ABSENT-MARKER";
    let early_pos = 1024usize.min(search_data.len().saturating_sub(early.len()));
    let late_pos = search_data
        .len()
        .saturating_sub(1024)
        .min(search_data.len().saturating_sub(late.len()));
    if search_data.len() < early.len().max(late.len()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "fixture too small for search patterns",
        ));
    }
    search_data[early_pos..early_pos + early.len()].copy_from_slice(early);
    search_data[late_pos..late_pos + late.len()].copy_from_slice(late);
    let cancel = AtomicBool::new(false);
    let cases: [(&str, &[u8]); 3] = [("early hit", early), ("late hit", late), ("no hit", absent)];
    let query_cases: Vec<(&str, Vec<u8>, usize, usize)> = [1usize, 2, 16]
        .into_iter()
        .map(|len| {
            let start = 2 * 1024 * 1024 + (len % 17);
            let pattern = match len {
                1 => vec![0xfe],
                2 => vec![0xfe, 0xfd],
                _ => b"HEX-PATTERN-1234".to_vec(),
            };
            ("query", pattern, start.saturating_sub(32), start)
        })
        .collect();
    for (_, pattern, _, at) in &query_cases {
        search_data[*at..*at + pattern.len()].copy_from_slice(pattern);
    }

    for &n_workers in &workers {
        let engine = SearchEngine::with_threads(n_workers);
        println!("\nsearch workers={n_workers}");
        for (name, pattern) in cases {
            // warm-up, then 5 timed samples to reduce startup/outlier influence.
            let _ = engine.find_first_slice(&search_data, pattern, 0, &cancel);
            let mut times = Vec::with_capacity(5);
            let mut found = None;
            for _ in 0..5 {
                let t = Instant::now();
                found = engine.find_first_slice(&search_data, pattern, 0, &cancel);
                times.push(t.elapsed());
            }
            times.sort_unstable();
            let median = times[times.len() / 2];
            println!(
                "  {name:>9}: {:>10.3} µs median; found={found:?}; full-file-equivalent-rate~{:.2} GiB/s",
                median.as_secs_f64() * 1e6,
                size as f64 / median.as_secs_f64() / 1_073_741_824.0
            );
        }
        for (_name, pattern, from, expected) in &query_cases {
            let reference = search_data[*expected..*expected + pattern.len()].to_vec();
            debug_assert_eq!(&reference, pattern);
            let _ = engine.find_first_slice(&search_data, pattern, *from, &cancel);
            let mut times = Vec::with_capacity(5);
            let mut found = None;
            for _ in 0..5 {
                let t = Instant::now();
                found = engine.find_first_slice(&search_data, pattern, *from, &cancel);
                times.push(t.elapsed());
            }
            times.sort_unstable();
            let median = times[times.len() / 2];
            println!(
                "  query len={:>2} from={from:>8}: {:>10.3} µs; expected={expected}; found={found:?}",
                pattern.len(),
                median.as_secs_f64() * 1e6
            );
            debug_assert_eq!(found, Some(*expected as u64));
        }
    }

    // Formatter-only 60-row viewport staging. This excludes Pango and GSK.
    let page_iters = 100_000u64;
    let mut sink2 = 0u64;
    let t = Instant::now();
    for _ in 0..page_iters {
        for row in 0..60usize {
            let start = row * 16;
            if start + 16 > search_data.len() {
                break;
            }
            let (hex, ascii, _) = formatter.format_into(&search_data[start..start + 16]);
            sink2 = sink2
                .wrapping_add(hex[0] as u64)
                .wrapping_add(ascii[0] as u64);
        }
    }
    let dt = t.elapsed();
    println!(
        "\n60-row formatter-only pass: {:.2} us/page ({page_iters} pages); checksum={sink2}",
        dt.as_secs_f64() * 1e6 / page_iters as f64
    );

    // Ensure the input file was opened and readable; keeps the file lifetime clear.
    std::hint::black_box(&mut mapped);
    drop(source);
    if cleanup {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn make_fixture(path: &Path, size: usize, random: bool, sparse: bool) -> io::Result<()> {
    let mut f = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(path)?;
    if sparse {
        // Extending by seek+set_len creates a sparse file (zero-filled holes). The
        // resulting fixture is useful for mmap/page-fault measurements but not for
        // representative high-entropy search throughput.
        f.set_len(size as u64)?;
        f.sync_all()?;
        return Ok(());
    }

    let mut block = vec![0u8; 1024 * 1024];
    if random {
        // Deterministic xorshift64* stream: avoids a test dependency, gives a diverse
        // pattern, and can be regenerated exactly. Not cryptographic randomness.
        let mut state = 0x4d59_5df4_d0f3_3173u64;
        for byte in &mut block {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            *byte = (state.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 56) as u8;
        }
    } else {
        block.fill(0x41);
    }
    let mut left = size;
    while left > 0 {
        let n = left.min(block.len());
        f.write_all(&block[..n])?;
        left -= n;
    }
    f.flush()?;
    f.sync_all()?;
    Ok(())
}

#[allow(dead_code)]
fn _file_is_available(path: &Path) -> bool {
    File::open(path).is_ok()
}
