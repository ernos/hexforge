# HexForge

A fast Linux GUI hex editor. Rust workspace with a GTK4 front end and a GUI-independent core.

**Version**: 0.1.2  
**License**: MIT OR Apache-2.0  
**Rust**: 1.75+ (edition 2021)  
**Target**: Ubuntu 22.04+, Debian 12+, RHEL 9+, current Fedora (x86_64 only)

![Screenshot of the program Hexforge](screenshot.png)

---

## Features

- **Overwrite-only editing** — modify bytes in place (no insert/delete/resize in v1).
- **Files up to 512 MiB** — bounded 64 KiB page cache with `mmap` + `pread`.
- **Undo/redo** — per-byte-edit history with atomic save.
- **Search** — `memchr`/`memmem` with parallel chunked scanning and cooperative cancellation.
- **Plugin system** — out-of-process JSON-over-stdio plugins (Python, Rust, Go, etc.).
- **Custom widgets** — `HexGrid` with selection highlighting, glyph layout sharing.
- **Atomic save** — same-directory temp file, fsync, device/inode/mtime verification, rename.

---

## Repository Layout

```
crates/
├── hexcore/          # GUI-independent core (no GTK/glib)
│   ├── buffer.rs     # ByteSource, MmapSource, 64 KiB page cache
│   ├── document.rs   # EditableDocument, dirty-page overlay, undo/redo
│   ├── search.rs     # Parallel search with chunk-boundary carry
│   ├── format.rs     # Row formatter (hex + ASCII + byte classification)
│   └── bin/bench.rs  # Headless microbenchmarks
└── hexgtk/           # GTK4 application
    ├── main.rs       # Entry point, args, self-test
    ├── ui.rs         # AppState, window, HexGrid widget, key handling
    └── plugin.rs     # Plugin host: manifest, JSON protocol, process management
plugins/              # Example plugins (discovered from ./plugins)
├── xor/              # XOR transform (transform/command/inspect)
├── comments/         # Per-byte comment column (; to add)
└── file-header/      # PE/ELF header info
qa/                   # Screenshots & evidence (untracked by convention)
```

---

## Build, Test, Run

```sh
# Build everything
cargo build --workspace

# Run tests (core tests; GTK test skips without display)
cargo test --workspace

# Run GTK tests with virtual display
xvfb-run -a cargo test -p hexgtk

# Lint
cargo clippy --workspace --all-targets -- -D warnings

# Run the editor
cargo run -p hexgtk --bin hexforge

# Open a specific file
cargo run -p hexgtk --bin hexforge -- /path/to/file

# Or via env var
HEXFORGE_TEST_FILE=/path/to/file cargo run -p hexgtk --bin hexforge

# Self-test mode (used by CI)
cargo run -p hexgtk --bin hexforge -- --self-test-m3 /tmp/fixture.bin

# Headless benchmark (core only)
cargo run --release -p hexcore --bin bench -- 64 --random --workers=1,2,4
HEXBENCH_FILE=/path/to/file cargo run --release -p hexcore --bin bench
```

### GUI Smoke Test

```sh
# Runs for 10s; exit code 124 = window stayed alive (success)
timeout 10s xvfb-run -a cargo run -p hexgtk --bin hexforge -- <file>
```

> A live process with no panic does **not** prove correct rendering — capture visual evidence for UI changes.

---

## Plugin System

HexForge supports **out-of-process plugins** communicating via newline-delimited JSON over stdin/stdout.

- Language-agnostic (examples in Python).
- Capabilities: `inspect`, `commands`, `transform`, `annotations`, `analyze`.
- Host validates all edits (bounds-checked, overwrite-only).
- Plugins discovered from `$HEXFORGE_PLUGIN_PATH`, `~/.local/share/hexforge/plugins`, `./plugins`.

See **[PLUGIN_DEVELOPMENT.md](PLUGIN_DEVELOPMENT.md)** for full protocol spec and authoring guide.

### Example Plugins (in `plugins/`)

| Plugin | Capabilities | Description |
|--------|--------------|-------------|
| `xor` | transform, commands, inspect | XOR selection with 0xFF |
| `comments` | inspect, commands, annotations, analyze | Per-byte comments (`;` key) |
| `file-header` | inspect, commands | PE/ELF header info panel |

---

## Architecture Invariants

| Rule | Enforcement |
|------|-------------|
| `hexcore` never depends on GTK/glib | `cargo build -p hexcore` has no GTK features |
| No file I/O / search on GTK main thread | Worker threads + `std::sync::mpsc` + `glib::timeout_add_local` |
| Plugin work off main thread | Spawned on workers, polled via `glib::timeout_add_local` |
| `Mutex<EditableDocument>` not reentrant | Drop guard before calling back into `AppState` |
| `AppState::inner` is `Rc<RefCell<...>>` | Handlers use `try_borrow_mut()` to avoid reborrow panics |
| Highlight geometry shared | `row_highlight_band(row_top)` in `ui.rs` — no ad-hoc offsets |
| Atomic save | Temp file → write → fsync → verify device/inode/size/mtime/ctime → rename |
| Search correctness | `needle.len()-1` carry across chunks; straddling matches counted once |
| Plugin edits validated by host | Bounds-checked before touching document |
| GTK 4.0 APIs only | Ubuntu 22.04 ships GTK 4.6; no 4.12+ conveniences |
| Minimal dependencies | Core: `memchr`, `memmap2`, `rayon`, `libc` |

---

## Verification Gates (Pre-Commit)

```sh
cargo test --workspace                 # headless; GTK test skips
xvfb-run -a cargo test -p hexgtk       # display-dependent paths
cargo clippy --workspace --all-targets -- -D warnings
timeout 10s xvfb-run -a cargo run -p hexgtk --bin hexforge -- <fixture>
```

For bug fixes: re-inject the buggy expression, confirm new test fails, restore, confirm pass.

For rendering changes: capture before/after evidence (see `qa/selection-band-highlight/`).

---

## Known Bugs

*None currently listed.*

---

## Future Features (v2+)

- Save As (deferred; Save replaces only the opened file).
- Insert/delete/resize (changes file size).
- Block devices, diff/compare, disassembly, carving.
- Wasm/WIT plugin runtime + OS-level sandboxing.
- ARM64 / older-GTK distro support (requires CI/hardware evidence).

---

## Commit Workflow

1. Write commit message to `commit-message.md`.
2. Stage only files belonging to the change (not `qa/`, not `commit-message.md`).
3. Commit with `git commit -F commit-message.md`.
4. One logical change per commit.

**Message format**:

```markdown
# <imperative one-line summary>

**Root cause:** <the line, formula, or reentrancy that caused the defect>
**Fix:** <what changed and why that is the root-cause boundary>
**Validation:**
- <exact commands run and their result>
- <negative control: re-injecting the defect makes the new test fail>
```

For features, replace `Root cause` with what the feature does and why.

---

## Documentation

- [PLUGIN_DEVELOPMENT.md](PLUGIN_DEVELOPMENT.md) — Plugin authoring guide.
- [AGENTS.md](AGENTS.md) — Working contract for agents (this repo's conventions).
- [BUILD_PLAN.md](BUILD_PLAN.md) — Support contract, milestones, performance targets.

---

## License

MIT OR Apache-2.0
