# TODO — HexForge work queue

> **Read `AGENTS.md` first.** It is the main source of truth for how agents
> work in this repository (invariants, build/test commands, commit workflow).
> This file is only the queue of unfinished work; it never overrides
> `AGENTS.md`, `BUILD_PLAN.md` (milestones/support contract), or the
> deferred/out-of-scope list in `AGENTS.md`.

## How to use this file

- Work items live here until they are done, then they are **removed** (or
  moved to *Done* with the commit/date, then pruned on the next tidy-up).
  History of shipped work belongs in `CHANGELOG.md`, not here.
- Defects go in `BUGS.md`, not here. An item here links to a `BUGS.md`
  entry when it exists (see BUG-001 below).
- Deferred/out-of-scope features (block devices, Wasm/WIT sandbox,
  ARM64/older-GTK claims) are **not** TODO items. They stay in the
  "Deferred / out of scope" section of `AGENTS.md` until the user
  explicitly promotes one.
- Every non-trivial change updates this file **in the same commit**:
  add the item when work is discovered, tick/move it when it lands, and
  record the acceptance check that proves it (see the item format below).
- Seeded from `BUILD_PLAN.md` §8 / milestone "Remaining" notes on
  2026-12-25. `BUILD_PLAN.md` milestone text can lag the code — verify an
  item against the current tree before starting it, and fix the plan in
  the same commit if it is stale.

Item format:

```markdown
- [ ] **<short imperative title>** — <why/context, milestone or BUG link>.
      Acceptance: <test, benchmark, or desktop check that proves it>.
```

## Now

- [ ] **Real-desktop validation (M2/M3/M4 gates)** — on a real Wayland
      and X11 desktop: keyboard/mouse matrix, Save/Discard/Cancel dirty
      prompts, search Count/Next/Prev result navigation, bookmarks,
      inspector updates, plugin comment dialog (`;`). Acceptance:
      checklist results recorded in `BUILD_PLAN.md` (and `qa/` evidence
      if visual), without overstating Xvfb coverage.

## Next

- [ ] **M1 performance gaps** — cold-cache numbers, sparse-file `pread`
      page-cache behaviour, repeated pattern-size × worker-count tables,
      and GUI/Pango frame timings (formatter-only numbers are not frame
      times). Acceptance: measured tables in `BUILD_PLAN.md` Appendix B
      with cache state, fixture, and machine recorded.
- [ ] **256 MiB search responsiveness on target hardware** — UI stays
      responsive during a full scan; cancel latency measured.
      Acceptance: benchmark notes in `BUILD_PLAN.md` §3 terms (warm vs
      cold stated explicitly).
- [ ] **Pango layout ring cache (M2 remaining)** — snapshot currently
      recreates layouts/row strings; cache keyed by row offset/content
      so a one-row scroll reshapes only the entering row.
      Acceptance: 60-row redraw profiled below the 16 ms frame budget
      and existing geometry tests still pass.
- [ ] **Accessibility for the custom grid (M2 remaining)** — expose a
      role/children for `HexGrid` so AT/keyboard-only use is not
      sighted-pointer-only. Acceptance: AT-SPI or GTK inspector check
      recorded; keyboard-only usability pass in M6 list.

## Later / release (M6)

- [ ] **Shipping (M6)** — AppImage/tarball (+ `.deb`/RPM if automation
      exists), SHA-256 checksums, signatures, SBOM, reproducible-build
      recipe; promote the `CHANGELOG.md` *Unreleased* section to the
      release version/date at cut time. Acceptance: artifacts built and
      checksummed, release notes generated from `CHANGELOG.md`.
- [ ] **Distro release matrix** — build in oldest-glibc env (2.34 floor),
      smoke on Ubuntu 22.04+/Debian 12+/RHEL 9+/current Fedora, verify
      glibc symbol floor (`readelf --version-info`), Wayland + X11.
      Acceptance: only tested distros are claimed in `BUILD_PLAN.md` §4.
- [ ] **Crash/diagnostic export** that redacts filenames by default.
      Acceptance: export contains no absolute paths by default; covered
      by a test or a documented manual check.

## Done

<!-- Move finished items here briefly with date/commit, then prune. -->

- **Rebindable keyboard shortcuts in Settings** — 2026-12-25 (this commit).
  Settings → Keybindings rows now have Change… (records any key/combination
  via `Shortcut::parse`/`from_event`, rejects conflicts, disables app
  accelerators while recording) and Reset/Reset all. Overrides persist as
  `keybinding.<action>=...` in `settings.conf` and drive both GTK window/menu
  accelerators and grid `handle_key` dispatch. Acceptance:
  `cargo test --workspace` passed (32 hexcore, 24 hexdisasm, 48 hexforge
  including 5 keybinding unit tests); display-dependent
  `ui_regressions::keys_and_selection_band` under
  `GDK_BACKEND=x11 xvfb-run -a cargo test -p hexforge` passed (48, covering
  Ctrl+A→Ctrl+X rebinding, conflict rejection, persistence, old-key
  deactivation, Delete rebinding, Reset, and Settings/capture dialog smoke);
  `cargo clippy --workspace --all-targets -- -D warnings` passed; Xvfb GUI
  smoke with an opened fixture stayed alive through the 10s timeout (exit
  124, no panic; only pre-existing GTK/Mesa warnings). Real-desktop
  interaction remains in Now.

- **Size-changing editing (paste insert/overflow, Backspace zero-fill,
  Delete shrink, 512 MiB growth ceiling)** — 2026-12-25 (this commit).
  Acceptance: `cargo test --workspace` passed (32 hexcore including
  piece-table differential/zero-fill/resize-save/sparse 512 MiB ceiling
  tests + 36 GUI tests); `xvfb-run -a cargo test -p hexforge` passed (36
  tests); `ui_regressions::keys_and_selection_band` covers insert,
  short/prefix paste, overflow dialog choices and stale-response
  revalidation, Backspace, Delete, empty-file paste/delete/undo/redo/save,
  and adjustment geometry; Xvfb GUI smokes on 64-byte and empty fixtures
  stayed alive through the 10s timeout (`dbus-run-session -- xvfb-run -a
  cargo run -p hexforge --bin hexforge -- <fixture>`, exit 124, no panic or
  CRITICAL); README/AGENTS/BUILD_PLAN/CHANGELOG updated.
  `cargo clippy --workspace --all-targets -- -D warnings -A dead_code`
  passed; strict Clippy without the allowance still stops only on the
  pre-existing unreferenced `theme.rs` module from HEAD (not touched here).
  Real-desktop GUI interaction remains uncovered (see Now).
- **Save As… (`Ctrl+Shift+S`, atomic save to another file)** — 2026-12-25
  (this commit). Acceptance: `cargo test --workspace` passed (32 hexcore
  tests including `save_as_writes_edited_copy_retargets_and_leaves_original`,
  `save_as_clean_document_copies_and_overwrites_existing_dest`,
  `save_as_onto_open_file_behaves_like_save`, and
  `save_as_failures_preserve_path_dirty_state_and_leave_no_temp`); File →
  Save As… menu item, toolbar button, and `win.save-as` action wired to a
  `FileChooserNative` save chooser; `cargo clippy --workspace --all-targets
  -- -D warnings` passed; Xvfb GUI smoke stayed alive (exit 124).
- **BUG-001 fixed** — 2026-12-25 (this commit): `configure_adjustment`
  clamps page size to upper; Xvfb regression and negative control recorded
  in `BUGS.md`.
- **Stale user docs fixed** — 2026-12-25 (this commit): `README.md` now
  says version 0.1.5, uses `-p hexforge` for all commands, documents
  size-changing editing/ceiling, and links to `BUGS.md`/`TODO.md` instead
  of duplicating stale lists.
- **x86/x64 disassembly core crate (`hexdisasm`)** — 2026-12-25 (this
  commit): GUI-independent `iced-x86` decode (`disassemble`,
  `DecodedInstruction`, `Bitness`, `Syntax`, `FlowControl`) with
  Intel/NASM/AT&T formatting, direct branch/call target resolution,
  one-byte `(bad)` entries for undecodable bytes, and x86 ELF/PE header
  detection (`detect`, `Detected`, `Format`). Acceptance:
  `cargo test -p hexdisasm` passed (15 tests: decode/format/flow/target/
  invalid-sweep/gas-syntax/ELF/PE/unknown); `cargo clippy --workspace
  --all-targets -- -D warnings` passed; `cargo test --workspace` passed
  (41 GTK + core). No GUI yet — the disassembly pane is the next phase.
- **Assembling (`hexdisasm` phase 3, edit instruction)** — 2026-12-25
  (this commit): `hexdisasm::assemble(text, ip, bitness, syntax)` encodes
  x86/x64 text through `iced-x86` `Encoder` across NASM/Intel/AT&T syntaxes
  (register/immediate/memory/RIP-relative operands, branches with
  short/near selection, string ops, prefixes), with errors for invalid or
  unsupported forms. GUI: disassembly pane "Edit…" button and
  Edit → Edit Instruction… / `win.edit-instruction` (`Ctrl+Shift+E`) open a
  dialog prefilled from the instruction at the caret; Assemble splices the
  result as a size-changing, undoable edit and re-decodes live document
  bytes; errors stay in the dialog without touching the document. A shorter
  encoding warns and offers filling the remaining slot bytes with NOP
  (`0x90`) or shrinking the document (or Cancel).
  Acceptance: `cargo test --workspace` passed (24 `hexdisasm` including
  decode→edit→assemble round-trips across all three syntaxes and
  16/32/64-bit modes, plus `hexforge`/`hexcore`);
  `xvfb-run -a cargo test -p hexforge` passed (43, including the assembling
  grow/shrink/NOP-fill/undo/redo dialog scenario and negative control);
  `cargo clippy --workspace --all-targets -- -D warnings` passed (only
  pre-existing `package.tags` manifest warnings).
- **Disassembly view (`hexdisasm` phase 2)** — 2026-12-25 (this commit):
  synchronized disassembly pane in the outer vertical `GtkPaned` (toggle
  via header "Disasm" button or View → Toggle Disassembly), hidden by
  default. Decodes a 4096-byte window anchored at the first visible hex
  row on a worker thread from live `EditableDocument::read_at` bytes (never
  the disk file), guarded by `disasm_generation`; auto-detects bitness from
  live ELF/PE headers with Auto/16/32/64 and NASM/Intel/AT&T selectors plus
  a status summary. Current instruction highlighted from theme colours;
  clicking a line moves the hex caret, Enter follows direct branch/call
  targets, the pane has its own scrollbar/wheel scrolling, hex scroll
  re-anchors the disassembly top, and edits invalidate/re-decode live bytes.
  Acceptance: `cargo test --workspace` passed (15 `hexdisasm`, 43
  `hexforge` including display-dependent test, plus `hexcore`);
  `xvfb-run -a cargo test -p hexforge` passed (43); `cargo clippy
  --workspace --all-targets -- -D warnings` passed; Xvfb GUI smoke on an
  opened fixture stayed alive through the timeout (exit 124); screenshot
  evidence in `qa/disassembly-pane/pane.png`. Assembling (text→bytes) is
  still deferred (TODO Later).
