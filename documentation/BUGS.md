# BUGS — HexForge defect tracker


## How to use this file

- **Before fixing** a confirmed defect, add an entry under *Open* in the
  same commit that fixes it (or earlier, when it is discovered/reported).
  Include enough detail to reproduce: steps, fixture, expected vs actual,
  and the file/function involved.
- Statuses: `Open` (confirmed, unworked) → `In progress` → `Fixed`
  (move to the *Fixed* section with date + commit + regression test) →
  pruned from *Fixed* once it is safely in `CHANGELOG.md` history.
  `Unverified` means reported/observed but not yet reproduced on the
  current tree — say so plainly; do not present a guess as confirmed.
- Severity: `Critical` (data loss/crash/deadlock), `Major` (wrong
  results or unusable feature), `Minor` (cosmetic/workaround exists).
- **Bug-fix commits** must: link the entry id (`BUG-001`), add/extend a
  regression test, run the negative control from `AGENTS.md`
  (re-inject the defect, watch the test fail, restore), and add a
  `CHANGELOG.md` *Fixed* entry under *Unreleased* — all in the same
  commit. Do not close an entry on a headless build alone if the bug is
  GUI-visible; record what was actually verified.
- Removing an entry from *Open* here without a *Fixed* trail (or a
  CHANGELOG entry) is not allowed — silent disappearance hides regressions.

## Open

_No open defects currently tracked._

## Fixed

<!-- Move entries here when fixed: date, commit, regression test. Prune
     once covered by CHANGELOG.md. This section is the anti-regression
     memory for the hard-won invariants in AGENTS.md. -->

- **BUG-002 — startup abort on Wayland with `Error 71 (Protocol error)`** —
  fixed 2026-12-25 (this commit). Root cause: with GTK 4.24 on KDE Plasma
  Wayland, GTK selected the Vulkan GSK renderer; Mesa's Vulkan Wayland WSI
  created 1x1 dmabuf buffers whose import KWin rejected (`wl_display.error` 7,
  "importing the supplied dmabufs failed"), aborting before the first frame.
  Fix: `configure_gsk_renderer()` in `crates/hexforge/src/main.rs` defaults
  `GSK_RENDERER=gl` before GTK initializes when the variable is unset, while
  honoring an explicit user override. Regression: unit test
  `gsk_renderer_defaults_only_when_unset` plus the real Wayland startup check
  `timeout 5 ./target/debug/hexforge` (exit 124, no protocol error). Negative
  control: `GSK_RENDERER=vulkan timeout 5 ./target/debug/hexforge` reproduces
  the original Error 71/exit 1; unsetting the default reproduces it too.
  Xvfb/X11 test suite still passes (49 hexforge tests).
- **BUG-001 — `GtkAdjustment` assertion on tiny/empty files** — fixed
  2026-12-25 (this commit). Root cause: `configure_adjustment` passed
  `page_size = visible_rows` with `upper = row_count(len).max(1)`, breaking
  GTK's `lower + page_size <= upper` invariant whenever a file had fewer
  rows than the viewport (including empty and one-row files). The page size
  is now clamped to `upper` and the value to `upper - page`, and the shared
  post-edit path reconfigures through the same function. Regression:
  `ui_regressions::keys_and_selection_band` asserts the exact
  upper/page/value and `lower + page <= upper` on the 64-byte fixture,
  after insert/delete/undo, and on an empty file under Xvfb with GTK
  initialized. Negative control: restoring the unclamped page makes that
  test fail on empty-file open with the GTK CRITICAL again (`empty file
  open: upper 4 != expected 1`).
- **Selection highlight sat one row above the selected byte** — fixed
  2026-12-05 (`dcc278d`); geometry now shared via `row_highlight_band`
  (see invariants in `AGENTS.md`). Regression: `ui_regressions::
  keys_and_selection_band` geometry/pixel assertions.
- **App abort from handler re-borrowing `AppState::inner`** — fixed
  2026-12-05 (`a02acef`); scroll handler uses `try_borrow_mut()` and
  skips when already borrowed. Regression: same Xvfb test drives a real
  scrollbar `set_value` and asserts `top_row` still updates.
- **Plugin `invoke_command` silently dropped the selection** — fixed
  2026-12-22 (`283c1f1`); `selection_bytes` is now sent as the
  documented `selection_hex` field, restoring the `xor` plugin's command
  path. Regression: `plugin::tests::
  process_invoke_command_sends_selection_hex` (negative control recorded
  in the commit message).
- **Search chunk-boundary / prescan overlap bugs** — fixed during M1
  (see `BUILD_PLAN.md` Appendix B); `needle.len() - 1` carry and
  "match starts inside this chunk" rule are invariants in `AGENTS.md`.
  Regression: randomized differential tests vs naive reference.
- **Hex-cell hit testing hit separator gaps** — fixed 2026-12-05
  (`3005497`). **Page scroll used a fixed row count instead of the
  viewport** — fixed 2026-12-05 (`735f565`).

## Entry template

```markdown
### BUG-NNN — <one-line symptom>

- **Status:** Open · **Severity:** Critical|Major|Minor
- **Repro:** <steps / fixture / command; expected vs actual>
- **Where:** <file/function>
- **Fix:** <what changed, root-cause boundary, regression test>
```
