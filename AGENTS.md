# AGENTS.md

This file provides guidance to AI coding agents when working with code in this repository.

Ferrule is a Windows-only file explorer (plus a "Quickdraw" search palette) written in Rust on GPUI via
`gpui-kit` 0.12 (`gpui-pre` + gpui-component). README.md is the authoritative feature/behaviour spec; keep it
in sync when behaviour changes.

## Toolchain and build

- Rustup override in this folder: `1.100.1-x86_64-pc-windows-gnu` (GPUI needs Rust >= 1.100; no MSVC Build
  Tools are installed — don't switch to an MSVC target).
- Build output goes to `C:/Users/omiso/.cargo-targets/ferrule` (`.cargo/config.toml`), not `./target`, to keep
  it out of the OneDrive-synced Desktop.
- Dependencies build at `opt-level = 2` even in dev; the first build is slow.

```
cargo run                         # debug (has a console)
cargo run --release               # release: windows_subsystem = "windows", no console
cargo run -- "D:\Projects"        # open a folder; a file path opens its folder with it selected; \\server lists shares
cargo run -- --standalone         # don't forward to an already running instance
cargo test                        # unit tests
cargo test <name>                 # single test (substring match), e.g. cargo test off_screen
cargo test -- --ignored           # also runs tests that touch the real Recycle Bin
```

Env vars: `FERRULE_CONFIG_DIR` overrides the settings folder (default `%APPDATA%\Ferrule`, holds
`settings.json`, history, index); `FERRULE_DEBUG=1` logs drag-and-drop and palette diagnostics to stderr.

A running primary instance receives launches from later `ferrule.exe` invocations, so when testing a
change, quit the tray-resident instance first (or use `--standalone`).

## Architecture

**Process model (`main.rs`, `instance.rs`, `tray.rs`, `hotkey.rs`).** `instance::claim()` uses a named mutex;
the first process is *primary* and listens on a named pipe, later processes forward their `Request`
(args + cwd) and exit. Only the primary may own the tray icon, global hotkey and launcher. `Resident` (a GPUI
global) tracks open Explorer windows and whether to stay alive in the tray when the last window closes.
`tray.rs` runs a hidden Win32 window on its own thread and sends `AgentEvent`s over an `async_channel`;
`main.rs` bridges these (and forwarded requests) onto the UI thread with `cx.spawn` loops.
`apply_background_prefs` starts/stops tray, hotkey and launcher together.

**Explorer window (`explorer.rs` state/behaviour, `view.rs` rendering).** One `Explorer` entity per window,
holding tabs, selection, menus, modals, operations, undo/history. All slow work (listing, search, previews,
PDF, icons, recycle-bin reads, drag-out, fs watcher via `notify`) runs on worker threads and reports back as
`Msg` variants: listings come over an `async_channel` handled immediately; everything else goes through an
`mpsc` channel drained by an 80 ms `tick`. Results carry `tab` + `generation` (or a `key`) so stale replies
from superseded loads are dropped — preserve this when adding async work. Keybindings for both windows are
registered globally in `explorer::bind_keys` / `launcher::bind_keys`.

**File operations (`ops.rs`).** Background copy/move/recycle/delete engine with progress, cancel, collision
prompts and per-item outcomes. Safety invariants documented in README (staging file + single rename,
never follow links/junctions, only delete sources that were copied unchanged, undo verified by file ID and
content) are deliberate — don't weaken them.

**Windows integration.** `win.rs` (clipboard CF_HDROP, Recycle Bin, drives, shares, drag-out, launching),
`shell.rs` (native context menu, shortcuts, terminal, recycle-bin list/restore), `icons.rs` (icon/thumbnail
cache with workers), `wic.rs`/`media.rs`/`pdf.rs`/`preview.rs` (image decode, video, PDF via WinRT, text
previews). Non-Windows code paths exist only as `#[cfg(not(windows))]` stubs.

**Quickdraw launcher (`launcher.rs`, `index.rs`, `search.rs`, `apps.rs`).** `launcher.rs` owns a global
`Launcher` with a pre-built palette window and an `Engine`: `IndexService` (own crawler over configured
roots, `notify`-based reconcile, saved/loaded index on disk), Start-menu apps, and a `Searcher` thread that
ranks results and sends them back to the palette. Started only in background mode on the primary instance.

**Settings (`prefs.rs`).** `Prefs` is a GPUI global loaded at startup and persisted to `settings.json`,
including migration of older formats (covered by tests).

## Conventions

- `use gpui_kit::*` brings in a `test` attribute that shadows the std one; test modules in files that glob-import
  it (`main.rs`, `explorer.rs`) add `use core::prelude::v1::test;` — do the same for new ones.
- Tests are unit tests inside each module (`#[cfg(test)] mod tests`); filesystem tests use temp fixtures.
