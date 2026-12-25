# Changelog — HexForge

All notable user-visible changes are recorded here. Format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions are
the crate versions in `crates/*/Cargo.toml` (there are no git tags yet).

## How to use this file

- Every user-visible change or bug fix adds an entry under
  **[Unreleased]** in the **same commit** (categories: Added, Changed,
  Deprecated, Removed, Fixed, Security). Internal refactors with no
  user-visible effect may skip it, but say so in the commit message.
- Bug fixes link their `BUGS.md` entry id; shipped features link the
  `TODO.md` item they satisfied (or note "not previously tracked" for
  history reconstructed below).
- At release time: rename *Unreleased* to `## [<version>] - <YYYY-MM-DD>`,
  add a fresh empty *Unreleased* section on top, and update the version
  references in `README.md` in the same commit. Never invent a version
  or date for work that has not shipped.
- The pre-2026-12-25 history below was reconstructed from `git log` and
  `BUILD_PLAN.md` on 2026-12-25; treat older entries as summaries, not
  as a substitute for the commit messages.

## [1.0.1] 2026-12-26

### Added

- Rebindable keyboard shortcuts in Settings → Keybindings: each action row has
  Change… and Reset buttons, and recording a new key or combination (for example
  `Ctrl+X`, `Alt+F2`, or a function key) applies immediately and persists as
  `keybinding.<action>=<shortcut>` in `settings.conf`. Conflicts with another
  action are rejected while recording, Reset/Reset all restore defaults, and
  grid-handled commands (copy/paste, select all, delete/backspace, bookmarks,
  comment, clear selection) plus menu/window actions (open/save/undo/redo/find/
  goto/edit-instruction/settings, etc.) all follow the configured bindings.
  Existing configs without keybinding lines keep the old defaults.
- Settings → Keybindings also exposes previously undocumented actions: Quit
  (`Ctrl+Q`), Toggle disassembly pane (unassigned by default), and Open Settings
  (`Ctrl+,`), with separate rows for Redo alternate (`Ctrl+Shift+Z`) and
  next/previous navigation.

### Fixed

- BUG-002: default to the OpenGL GSK renderer (`GSK_RENDERER=gl`) when unset so
  GTK 4.14+ does not pick Vulkan on Wayland, where Mesa/KDE Plasma can reject
  the initial dmabuf import and abort the app with Wayland error 71 before the
  first frame. An explicit `GSK_RENDERER` environment value is still honored.

## [0.1.9]

### Added

- Assembling / edit instruction (`TODO.md` assembling item): use the
  disassembly pane's "Edit…" button, Edit → Edit Instruction…, or
  `Ctrl+Shift+E` to edit the instruction at the caret in a dialog. The
  entered text (NASM, Intel, or AT&T syntax matching the pane selector and
  effective bitness) is encoded by `hexdisasm::assemble` and spliced over
  the old instruction bytes; length-changing edits shift the rest of the
  file, are undoable/redoable, and immediately re-decode from live document
  bytes. If the assembled encoding is shorter than the original instruction
  (for example replacing a 2-byte instruction with `nop`), a warning asks
  whether to fill the remaining slot bytes with NOP (`0x90`) — keeping the
  instruction length and the rest of the file fixed — or shrink the document;
  Cancel keeps the edit dialog open with no changes. Invalid or unsupported
  instructions show an error in the dialog and leave the document unchanged.
- Synchronized x86/x64 disassembly pane (`TODO.md` disassembly view item):
  toggle it from the header "Disasm" button or View → Toggle Disassembly.
  It decodes a visible 4096-byte window of live document bytes on a worker
  thread (so unsaved edits show immediately), highlights the instruction
  containing the hex caret, moves the hex caret when a line is clicked,
  follows direct branch/call targets with Enter, keeps its own scrollbar,
  re-anchors on hex-grid scroll, and offers Auto/16/32/64-bit and
  NASM/Intel/AT&T selectors with ELF/PE auto-detection. All colours come
  from the active theme.

##  [0.1.8] — 2026-12-25

Added an icon.

##  [0.1.5] — 2026-12-25

### Added

- `TODO.md`, `BUGS.md`, and this `CHANGELOG.md` as the maintained work
  queue, defect tracker, and history; 
- Size-changing editing: with no selection, paste inserts the hex bytes
  before the byte at the caret (also into empty files); with a selection,
  a shorter/equal paste overwrites only the pasted prefix, leaves the rest
  of the selection untouched, clears the selection, and places the caret
  on the last pasted byte. A longer paste opens a modal warning offering
  “Overwrite selection + insert overflow”, “Overwrite selection only”, or
  Cancel; when the warning is disabled the configured default applies.
- `Delete` removes the selection or the byte at the caret and shrinks the
  file; `Backspace` zero-fills the selection or byte at the caret with
  `0x00` without resizing (already-zero is a no-op). Both are undoable,
  including undoing after the document has been emptied.
- Settings → General options persisted to `settings.conf`:
  `paste_overflow_warning` and `paste_overflow_insert_after` (both default
  on; old configs without them inherit the defaults, and the warning dialog
  defaults to the configured insert/overwrite choice).
- Shared growth ceiling `MAX_DOCUMENT_SIZE` = 512 MiB. Growth beyond the
  ceiling is rejected atomically with a clear error; files already larger
  than the ceiling can still be opened, edited, and shrunk, but cannot grow
  past their original length. Structural edits cancel active search,
  shift/drop bookmarks, and invalidate search/highlighter/plugin caches.
- Core `EditableDocument` now uses a piece table (`Base`/`Owned`/`Zero`
  pieces) with `splice` as the single mutation primitive and `zero_fill`
  for Backspace; undo/redo stores splice records and save streams pieces
  through the same atomic temp-file/rename path, reporting old/new lengths.
- Save As… (`Ctrl+Shift+S`) writes the current view to another file through
  the same atomic temp-file/fsync/rename path and retargets the document at
  the new path, including on a clean document (a copy). Saving onto the
  currently open file behaves like Save; on any failure the document keeps
  its path, dirty state, and undo history and no temp file is left behind.

### Changed

- `README.md` updated for size-changing editing and current crate command
  names (`-p hexforge`, version 0.1.4); duplicated bug/feature lists were
  replaced with links to `BUGS.md`/`TODO.md`.

### Fixed

- BUG-001: `configure_adjustment` now clamps the page size to `upper` (and
  the value to `upper - page`), eliminating GTK's
  `gtk_adjustment_configure: assertion 'lower + page_size <= upper' failed`
  CRITICAL on tiny and empty files. Regression:
  `ui_regressions::keys_and_selection_band` under Xvfb (negative control
  recorded in `BUGS.md`).

## [0.1.4] 

Crates currently at 0.1.4 in `crates/*/Cargo.toml` (workspace version
0.1.0); no release cut or tag yet as of 2026-12-25, so changes since
0.1.2 are listed under *Unreleased* above and in the dated notes below.

- **Themes (2026-12-22, `41bcfac`, `a62f88b`):** selectable editable XML
  themes (Light, Dark, Solarized Light/Dark, Dracula, High Contrast)
  from Settings → Appearance; built-ins embedded from
  `crates/hexforge/themes/`, overridable via `$HEXFORGE_THEME_PATH` /
  `~/.config/hexforge/themes/`. Built-in themes moved into the
  `hexforge` crate so `cargo publish` tarballs include them.
- **Resizable inspector sidebar (2026-12-22, `a6dccae`):** hex pane and
  sidebar are now one `GtkPaned`; dragging the divider works and a
  shrinking window shrinks the sidebar before the hex pane.
- **Recent files (2026-12-23, `9fbb598`):** File → Recents submenu lists
  recently opened files (most recent first, deduplicated) persisted in
  `settings.conf`; choosing an entry reopens it and entries whose files
  are gone drop out.
- **Plugin selection fix (2026-12-22, `283c1f1`, Fixed):** plugin
  `invoke_command` now sends `selection_hex`, so commands such as the
  `xor` example's work on a selection (see `BUGS.md` → Fixed).
- **File-header example plugin (2026-12-05/07, `64f3232`):** PE/ELF
  header inspection in the sidebar plus detailed-dump commands.
- **Changed (2026-12-22):** GUI crate renamed `hexedit-gui` → `hexforge`
  (`1a417b0`) — use `-p hexforge`, not `-p hexedit-gui`;
  `Cargo.lock` is now committed for reproducible binary builds (`99dfc9b`).

## [0.1.2] - 2026-12-05

### Added

- GTK4 hex grid (`HexGrid` snapshot widget, row-based scrolling),
  file chooser, goto-offset, caret/selection, keyboard navigation.
- Overwrite-only editing: dirty-page overlay, nibble editing, undo/redo,
  atomic save (temp file + fsync + metadata re-check + rename), dirty
  prompts on close/open.
- Search: hex/compact-hex/`??` wildcard/`ascii:` patterns, Next/Previous
  with optional wrap, bounded Count with result-list navigation, cancel,
  history — all on a worker thread with stale-result guards.
- Byte inspector sidebar, bookmarks (`Ctrl+B`, `F2`/`Shift+F2`),
  settings dialog (keybinding reference, preferences, recent files).
- Out-of-process plugin host (JSON lines over stdio, host-validated
  edits) with `comments` (annotation column, `;` key) and `xor` example
  plugins under `plugins/`.
- Headless `bench` binary and randomized differential search tests.

### Fixed

- Selection highlight one row too high; scrollbar handler re-borrow
  panic/abort; hex-cell hit testing over separator gaps; page scroll
  not using the viewport row count (see `BUGS.md` → Fixed).
