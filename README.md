# Ferrule (working name)

A Windows file explorer in Rust, built on GPUI (`gpui-pre`) + gpui-component via `gpui-kit` 0.12.

## Run

    cargo run                      # debug
    cargo run --release            # optimized, no console window
    ferrule.exe "D:\Projects"      # open a folder
    ferrule.exe "%USERPROFILE%\notes.txt"   # open its folder with the file selected
    ferrule.exe \\nas              # list a server's shared folders

A Windows shortcut to `ferrule.exe` with a folder as its argument opens that folder.

Build output goes to `C:/Users/omiso/.cargo-targets/ferrule` (see `.cargo/config.toml`) to keep it out of the
OneDrive-synced Desktop. This folder has a rustup override to `1.100.1-x86_64-pc-windows-gnu` (GPUI needs
Rust >= 1.100; no MSVC Build Tools are installed).

Settings live in `%APPDATA%\Ferrule\settings.json` (override the folder with `FERRULE_CONFIG_DIR`).
Set `FERRULE_DEBUG=1` to log drag-and-drop diagnostics to stderr.

## Features

**Files and folders**
- New folder (Ctrl+Shift+N) with inline naming; inline rename (F2). Names are validated against Windows rules
  (reserved names, `\ / : * ? " < > |`, trailing dot/space, length) with the error shown on the row.
- Cut / Copy / Paste (Ctrl+X / C / V) use the Windows file clipboard (CF_HDROP + Preferred DropEffect), so
  copying or cutting works both ways with Windows Explorer. Cut items are dimmed; a completed cut-paste clears
  the clipboard.
- Copy / move run in the background with a progress bar (bytes, current file) and Cancel; progress is announced
  in 25% steps. Same-drive moves are instant renames (no size pre-scan).
- Name collisions ask **Replace / Keep both / Skip** (optionally for all remaining) — for top-level items and
  for every file inside merged folders. Copying into the same folder makes "name - Copy". Moving a folder into
  itself or a subfolder is refused.
- Transfer safety: copies go to a hidden staging file next to the target and are published with one rename,
  so a cancelled or failed copy never damages an existing file and a file that appears meanwhile is never
  overwritten. Same-drive replace-moves are a single atomic rename. Links/junctions are never followed or
  written through. Moves that must copy delete only source files that were copied and didn't change, and
  remove folders only once empty.
- Every operation ends with a per-item outcome (done / partly done / skipped / failed / cancelled); Details
  lists problems inside folders too. **History** (Ctrl+Shift+H, saved across restarts) keeps finished operations with Details and
  **Retry** for items that didn't finish.
- **Undo** (Ctrl+Z) reverses exactly what an operation did, item by item: copies it created go to the Recycle
  Bin, moved items go back to their original names (also after "Keep both" renamed them), and a folder merged
  into an existing one only has its moved/copied children reversed — the existing folder and its other items are
  never touched. Items changed, replaced or moved since (checked by file ID and content) are skipped with a
  reason. Replacing a file can't be undone (no backup is kept); Undo says so instead of pretending. New text
  documents, new folders, renames and deletes (restored from the Recycle Bin) can be undone too.
- Closing a window with operations running asks first ("Cancel and close" / keep it open).

**Delete and recovery**
- Delete sends items to the Recycle Bin. A finished delete has a **Restore** button (and Ctrl+Z restores it).
  The sidebar's **Recycle Bin** lists your deleted items (original location, date deleted) with Restore and
  Delete permanently. Restoring never overwrites: if something has taken the original name, it says so.
- Shift+Delete asks for confirmation before deleting permanently (Cancel is the default button).
- Locations without a Recycle Bin (network shares, removable drives) are never silently deleted: Ferrule
  explains that and asks before deleting permanently. If Windows can't recycle an item for another reason
  (e.g. too large), Windows' own warning appears.

**Selection and keyboard**
- Click, Ctrl+click toggle, Shift+click range, Shift+arrows / Shift+Home/End / Shift+PageUp/Down, Ctrl+A,
  Escape to clear. Type a name to jump to it. Selected count and size appear in the status bar.
- Enter opens, Alt+Enter Properties, Shift+F10 context menu, Ctrl+Shift+C Copy as path.
- Tab reaches tabs, toolbar, address, filter, sidebar, column headers and the list, with a visible focus ring.
  Controls have accessible names/roles; selection, errors and progress are announced through a live region
  (also shown at the right of the status bar).

**Navigation**
- Tabs: Ctrl+T (opens the current folder, Home, This PC or a chosen folder — View menu), Ctrl+W / middle-click,
  Ctrl+1…8 and Ctrl+9 (last), Ctrl+Tab, drag to reorder, right-click for Duplicate (Ctrl+Shift+K) / Close
  others / Close tabs to the right. Ctrl+Shift+T reopens a closed tab with its history, filter, selection and
  scroll. Middle-click a folder (list, sidebar, breadcrumb) to open it in a background tab.
- All tabs (folders, This PC, Recycle Bin, servers, searches), their order and the active tab are restored on the
  next start without probing network paths; a tab that can't load offers Try again / Go up / This PC / Close.
- Back / Forward / Up (Alt+arrows, mouse side buttons; Backspace = Back) restore selection and scroll; Up
  selects the folder you left. Right-click Back/Forward (or the ⌄ next to them) for the history list. The ›
  after each breadcrumb lists that folder's subfolders.
- F6 / Shift+F6 cycle address bar → filter → navigation pane → file list.
- Window position, size and maximized state are remembered (moved back on screen if a monitor is gone).
- Address bar (Ctrl+L / Alt+D): folder completion (↑/↓ to pick, Tab to accept), relative paths (`..`,
  `sub\dir`, `\Windows`), `%VARIABLES%`, `~`, `\\server`. Unknown paths and launch failures are reported.
  The ⌄ button lists all parent folders when the breadcrumb is too long.
- Folders stream in as they're read (sorted off the UI thread) with a loading banner; Stop takes effect
  immediately and keeps what was found. Leaving a folder abandons its scan. Address completion and typed-path
  checks run in the background, so slow or dead network paths don't freeze the window.
- Folders refresh automatically when files change on disk (created, deleted, renamed), keeping selection and
  scroll. F5 refreshes manually.

**Search**
- Filter box (Ctrl+F): filters the current folder as you type (labelled "Filtering this folder · Enter: search
  subfolders"; in results it filters the results). Words, `*`/`?` wildcards and terms:
  `ext:pdf,docx`, `size:>10mb` / `size:<1kb`, `modified:today|week|month|year` or `modified:>2026-01-01`,
  `type:file|folder` — e.g. `report ext:pdf modified:week`.
- Enter in the filter box searches subfolders recursively with the same syntax, streaming results with a
  Folder column. A banner shows the root and query, progress, and Stop / Rerun / Clear search. Folders that
  couldn't be read are reported ("Incomplete", with a list). "Open file location" jumps to the item and Back
  returns to the same results, selection and scroll without searching again.

**Search palette (Alt+Space)**
- Ferrule keeps running in the notification area (tray icon: Open, Search, Settings, Quit) so a global
  shortcut opens a search palette from anywhere. Launching `ferrule.exe` again hands its folder to the running
  instance; `--background` starts without a window, `--search` opens the palette, `--standalone` runs a
  separate process without tray or shortcut. Settings: keep running in the background, start with Windows,
  the shortcut (Alt+Space, Ctrl+Alt+Space, Ctrl+Shift+Space, Alt+`, or any `hotkey` in settings.json).
- Finds files and folders on every fixed drive plus Start-menu apps (desktop and Store). Ranking: exact name,
  name without extension, prefix, start of a word, anywhere, then fuzzy letters (`vsc` → Visual Studio Code);
  apps you launch often and items in your profile rise; caches, `node_modules`, `.git` and system folders sink.
  The filter-box terms work (`ext:`, `type:`, `size:`, `modified:`, wildcards) and `projeadme` constrains
  parent folders. An empty query lists recent launches.
- Enter opens (folders open in Ferrule), Ctrl+Enter shows the item in Ferrule, Ctrl+Shift+Enter runs as
  administrator, Shift+Enter Open with, Alt+Enter Properties, Ctrl+Shift+C copies the path, Shift+F10 or
  right-click shows the Windows menu; drag a result into other apps.
- The index (`%LOCALAPPDATA%\Ferrule\index.bin`, about 40 bytes per item) loads instantly at start, is
  rescanned at background priority and kept current by watching each drive. Drives to index, "Exclude from
  search" (folder background menu) and "Re-index now" are in Settings.

**Drag and drop**
- Drag items onto folders, tabs, breadcrumbs or sidebar places. A label shows "Move to …" / "Copy to …"
  (same drive moves, other drives copy; Ctrl forces copy, Shift forces move).
- Drag files out of the window into Explorer, the desktop or other apps (native shell drag).
- Drop files from Explorer or other apps onto Ferrule. These always copy, so the shell's "+ Copy" cursor
  badge, Ferrule's label and the result agree (use Cut/Paste to move from other apps).

**Views and icons**
- Details, List, Small / Medium / Large icons: Ctrl+mouse wheel over the files (touchpads too), Ctrl+= / Ctrl+-,
  Ctrl+Shift+2…6, or the layout button. View and sort are remembered per folder (up to 500 folders; others
  use your defaults); tabs on unrelated folders are independent.
- Real Windows icons (file types, programs, shortcuts with arrows, customized folders, drives) at the screen's
  DPI, loaded in the background; image thumbnails in Medium/Large views ("Always show icons, never thumbnails"
  turns them off). Online-only files are never downloaded just for an icon or thumbnail.
- View menu: file name extensions (display only), item check boxes, Windows type names. Right-click the column
  headers to choose columns; double-click a divider to fit. Columns shrink, then hide, in narrow windows.
- Peek (Space on one selected item, or **Peek** in its context menu) shows images, scrollable text,
  Windows thumbnails, and folder sizes and item counts. Supported audio and video play automatically.
  Peek opens in a rounded window centered on the Explorer window's monitor and fits images and video
  to that screen. The translucent playback bar hides after three seconds.
  Hover over the top or bottom edge for the corresponding controls, or use Tab to focus them.
  Use Left/Right to seek and Up/Down to browse the current list. Enter opens
  the item, and Space or Esc closes Peek and stops playback.
  Page Up/Page Down scrolls text.
- Preview pane (Alt+P: images, text, shell thumbnails) and Details pane (Alt+Shift+P).
- Theme: System / Light / Dark (View menu).

**Selection**
- Box selection by dragging from empty space (Ctrl/Shift adds). Ctrl+arrows move the focus without selecting,
  Ctrl+Space toggles. Optional item check boxes. The status bar shows the selection's file size (folders are
  named separately, since their contents aren't measured there).

**Shell integration**
- Windows' own context menu (Send to, 7-Zip and other extensions): Shift+right-click, Ctrl+Shift+F10, or
  "Show more options". New > Text document, Paste shortcut (real .lnk, never overwriting), Open in Terminal
  (Windows Terminal, else PowerShell, else cmd).
- Properties: full path, type, size (folders are measured in the background), created / modified / accessed,
  attributes, plus "Windows Properties…". Open with…, Show in Windows Explorer, Copy as path.

**Drives and network**
- Sidebar and This PC show volume labels, drive type, free space bars, and disconnected network drives.
  Drive arrival / removal is detected within about 1.5 s.
- `\\server` lists its shared folders; pin shares or folders to the sidebar.

**Preferences**
- Clipboard: a pasted cut removes only the entries that actually moved,
  and leaves the clipboard alone if another app changed it meanwhile.
- Pin / unpin folders; reorder pins by dragging, Alt+Shift+Up/Down in the navigation pane, or the pin's menu.
  Pins and drives expand into a lazily loaded folder tree (optional "Expand tree to current folder").
- Startup location: Home, This PC, last location or a fixed folder (View menu). Hidden / protected-file
  visibility, sidebar width and column widths apply to every tab and window.
- "Show hidden items" (Ctrl+H) and "Show protected operating system files" (Hidden + System) are separate.

**Layout**
- Resizable sidebar and Date / Type / Size / Folder columns; full names and paths in tooltips; always-visible
  list scrollbar; tabs scroll and have an overflow list.

## Known limitations

- Drops from other apps can't move (GPUI always reports "Copy" to the drag source).
- The window doesn't repaint while a drag is outside it.
- Ferrule's Recycle Bin view reads your bin on fixed drives (the same items Windows shows); use "Windows
  Recycle Bin" for anything else.
- List view is a single compact column (not Explorer's column-wrapping List).
- Accessibility roles, names and announcements are implemented but haven't been checked with Narrator/NVDA.
- `\\server` lists shares via NetShareEnum; browsing the whole "Network" neighbourhood isn't implemented.

## Layout

- `src/main.rs` – startup, command line, windows
- `src/explorer.rs` – window state and behaviour: tabs, history, selection, operations, menus, dialogs
- `src/view.rs` – rendering
- `src/fs.rs` – listing, sorting, name validation, path resolution / completion, search
- `src/icons.rs` – native icon / thumbnail cache with background workers
- `src/shell.rs` – shell images, Windows context menu, shortcuts, terminal, Recycle Bin list / restore
- `src/ops.rs` – background copy / move / recycle / delete engine
- `src/win.rs` – Windows shell integration (clipboard, Recycle Bin, drives, shares, drag-out, launch)
- `src/prefs.rs` – persistent settings
- `src/instance.rs` – single instance (named mutex + pipe forwarding)
- `src/tray.rs` / `src/hotkey.rs` – tray icon, global shortcut, start with Windows
- `src/index.rs` – system-wide file index (crawl, watch, save / load)
- `src/apps.rs` – Start-menu apps
- `src/search.rs` – matching and ranking
- `src/launcher.rs` – the search palette window

`cargo test` runs the unit tests (filesystem rules, the operation engine with temp fixtures, Windows
clipboard-format data objects, drives, transfer undo, settings migration, native icons / shortcuts).
`cargo test -- --ignored` also sends temp files to the real Recycle Bin (one is restored again).
