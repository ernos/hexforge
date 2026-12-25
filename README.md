# HexForge

A fast Linux GUI hex editor. Rust workspace with a GTK4 front end and a GUI-independent core.

**Version**: 1.0.0  
**License**: MIT OR Apache-2.0  
**Rust**: 1.83+ (edition 2021)  
**Target**: Ubuntu 22.04+, Debian 12+, RHEL 9+, current Fedora (x86_64 only)

![Screenshot of the program Hexforge](screenshot.png)

---

## Features

- **Overwrite and size-changing editing** — overwrite bytes in place, insert hex bytes by pasting with no selection, delete bytes with `Delete`, and zero-fill with `Backspace`.
- **Paste behavior** — no selection inserts the clipboard bytes before the byte at the caret (also in empty files). With a selection, a shorter/equal paste overwrites only that prefix and leaves the rest of the selection untouched. A longer paste opens a warning dialog offering “Overwrite selection + insert overflow”, “Overwrite selection only”, or Cancel; the warning and default overflow choice persist in settings.conf (`paste_overflow_warning`, `paste_overflow_insert_after`, both default on).
- **Delete / Backspace** — `Delete` removes the selection or the byte at the caret and shrinks the file; `Backspace` zero-fills the selection or byte at the caret with `0x00` without resizing (already-zero is a no-op). Both are undoable, including after emptying a file.
- **512 MiB growth ceiling** — edits that would grow a document beyond `MAX_DOCUMENT_SIZE` (512 MiB) are rejected atomically with a clear error. Files already larger than the ceiling can still be opened, edited and shrunk, but cannot grow past their original length.
- **Files up to 512 MiB** — bounded 64 KiB page cache with `mmap` + `pread`.
- **Undo/redo** — piece-table splice history with an 8 MiB soft budget that always keeps the newest transaction; `Ctrl+Z` / `Ctrl+Y` / `Ctrl+Shift+Z`.
- **Rebindable shortcuts** — Settings → Keybindings lets you record a new key or key combination (for example `Ctrl+X`) for each action, rejects conflicting bindings, and persists overrides as `keybinding.<action>=...` in `settings.conf`; Reset/Reset all restores the defaults. Existing configs keep working unchanged.
- **Search** — `memchr`/`memmem` with parallel chunked scanning, bounded Count result navigation, and cooperative cancellation.
- **Plugin system** — out-of-process JSON-over-stdio plugins (Python, Rust, Go, etc.). Plugin edit proposals are host-validated and remain overwrite-only.
- **Inspector and bookmarks** — decoded byte values, selection status, bookmarks (`Ctrl+B`, `F2` / `Shift+F2`).
- **Atomic save** — same-directory temp file, fsync, device/inode/mtime/ctime verification, rename. **Save As…** (`Ctrl+Shift+S`) writes a copy to another file and retargets the document.
- **Recent files** — File → Recents lists recently opened files (most recent first, deduplicated) and reopens one on selection; entries whose files are gone drop out. Persisted in `settings.conf`.
- **Disassembly pane** — toggle a synchronized x86/x64 disassembly view from the header “Disasm” button or View → Toggle Disassembly. It decodes live document bytes (including unsaved edits) off the main thread, highlights the current instruction, syncs clicks and caret movement with the hex grid, follows direct branch/call targets with Enter, re-anchors when the hex grid scrolls, and offers Auto/16/32/64-bit and NASM/Intel/AT&T selectors with ELF/PE detection.
- **Edit instruction (assembling)** — with the disassembly pane open in Edit Mode, click the pane's “Edit…” button, choose Edit → Edit Instruction…, or press `Ctrl+Shift+E` to edit the instruction at the caret in a dialog. Assemble encodes the text (NASM/Intel/AT&T and x86-16/32/64 matching the pane) and splices it over the old instruction bytes as a size-changing, undoable edit; invalid input is reported in the dialog without changing the document. If the new encoding is shorter than the original instruction, a warning asks whether to fill the remaining slot bytes with NOP (`0x90`) or shrink the document (or cancel).

---

## Repository Layout

```
crates/
├── hexcore/          # GUI-independent core (no GTK/glib)
│   ├── buffer.rs     # ByteSource, MmapSource, 64 KiB page cache
│   ├── document.rs   # Piece-table EditableDocument, splice/zero_fill, undo/redo,
│   │                 # MAX_DOCUMENT_SIZE ceiling, atomic save/Save As
│   ├── search.rs     # Parallel search with chunk-boundary carry
│   ├── format.rs     # Row formatter (hex + ASCII + byte classification)
│   └── bin/bench.rs  # Headless microbenchmarks
├── hexdisasm/        # GUI-independent x86/x64 disassembler/assembler (iced-x86)
│   ├── decode.rs     # Instruction decode + Intel/NASM/AT&T formatting
│   ├── assemble.rs   # Text→bytes encoding (legacy x86/x64, three syntaxes)
│   └── detect.rs     # ELF/PE header detection (auto bitness)
└── hexforge/           # GTK4 application (`-p hexforge`)
    ├── main.rs       # Entry point, args, self-test
    ├── ui.rs         # AppState, window, HexGrid, paste/Delete/Backspace, key handling
    ├── plugin.rs     # Plugin host: manifest, JSON protocol, process management
    ├── theme.rs      # XML theme parser/discovery (see AGENTS.md)
    └── themes/       # Built-in editable XML themes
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

# Run tests (core tests; GTK test skips without a display)
cargo test --workspace

# Run GTK tests with virtual display
xvfb-run -a cargo test -p hexforge

# Lint
cargo clippy --workspace --all-targets -- -D warnings

# Run the editor
cargo run -p hexforge --bin hexforge

# Open a specific file
cargo run -p hexforge --bin hexforge -- /path/to/file

# Or via env var
HEXFORGE_TEST_FILE=/path/to/file cargo run -p hexforge --bin hexforge

# Self-test mode (used by CI)
cargo run -p hexforge --bin hexforge -- --self-test-m3 /tmp/fixture.bin

# Headless benchmark (core only)
cargo run --release -p hexcore --bin bench -- 64 --random --workers=1,2,4
HEXBENCH_FILE=/path/to/file cargo run --release -p hexcore --bin bench
```

### GUI Smoke Test

```sh
# Runs for 10s; exit code 124 = window stayed alive (success)
timeout 10s xvfb-run -a cargo run -p hexforge --bin hexforge -- <file>
```

> A live process with no panic does **not** prove correct rendering — capture visual evidence for UI changes.

---

## Plugin System

HexForge supports **out-of-process plugins** communicating via newline-delimited JSON over stdin/stdout.

- Language-agnostic (examples in Python).
- Capabilities: `inspect`, `commands`, `transform`, `annotations`, `analyze`.
- Host validates all plugin edit proposals (edit mode required, bounds-checked, overwrite-only same-length edits).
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
| Size changes go through the core | `EditableDocument::splice` / `zero_fill`; ceiling checked before mutation; oversized files may shrink but not grow past original length |
| Shared post-edit UI bookkeeping | `after_document_change` updates geometry, bookmarks, caches; document mutex guard dropped first |
| No file I/O / search on GTK main thread | Worker threads + `std::sync::mpsc` + `glib::timeout_add_local` |
| Plugin work off main thread | Spawned on workers, polled via `glib::timeout_add_local` |
| `Mutex<EditableDocument>` not reentrant | Drop guard before calling back into `AppState` |
| `AppState::inner` is `Rc<RefCell<...>>` | Handlers use `try_borrow_mut()` to avoid reborrow panics; adjustment page clamped to upper |
| Highlight geometry shared | `row_highlight_band(row_top)` in `ui.rs` — no ad-hoc offsets |
| Atomic save | Temp file → write → fsync → verify device/inode/size/mtime/ctime → rename |
| Search correctness | `needle.len()-1` carry across chunks; straddling matches counted once |
| Plugin edits validated by host | Bounds-checked, edit-mode gated before touching document |
| Hex grid / disassembly synchronisation | Disassembly decodes a visible 4096-byte window on a worker from live `EditableDocument::read_at` (never disk); generation-guarded callbacks; grid scroll re-anchors disassembly to the top row |
| Themes cover disassembly | Disassembly snapshot colours come from the active XML theme (foreground + selection-range/caret highlight) |
| Instruction edits go through `splice` | Edit Instruction assembles via `hexdisasm::assemble`, then splices size-changing and undoable; shorter encodings warn and offer NOP padding or shrink; view-mode gated, stale/epoch checked, errors leave the document unchanged |
| GTK 4.0 APIs only | Ubuntu 22.04 ships GTK 4.6; no 4.12+ conveniences |
| Minimal dependencies | Core: `memchr`, `memmap2`, `rayon`, `libc` |

---

## Verification Gates (Pre-Commit)

```sh
cargo test --workspace                 # headless; GTK test skips
xvfb-run -a cargo test -p hexforge     # display-dependent paths
cargo clippy --workspace --all-targets -- -D warnings
timeout 10s xvfb-run -a cargo run -p hexforge --bin hexforge -- <fixture>
```

For bug fixes: re-inject the buggy expression, confirm the new test fails, restore, confirm pass.

For rendering changes: capture before/after evidence (see `qa/selection-band-highlight/`).

---

## Documentation

- [AGENTS.md](AGENTS.md) — working contract, invariants, build/test/commit workflow.
- [BUILD_PLAN.md](BUILD_PLAN.md) — product rationale, support contract, milestones.
- [TODO.md](TODO.md) — planned work queue.
- [BUGS.md](BUGS.md) — defect tracker (open entries + fixed regression trail).
- [CHANGELOG.md](CHANGELOG.md) — shipped and unreleased user-visible history.
- [PLUGIN_DEVELOPMENT.md](PLUGIN_DEVELOPMENT.md) — plugin authoring guide.

Do not duplicate bug or feature lists here: report defects in `BUGS.md`, planned work in `TODO.md`, and shipped/incoming changes in `CHANGELOG.md`.

---

## License

MIT OR Apache-2.0
