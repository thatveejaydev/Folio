# Folio

A Windows file explorer in Rust, built on GPUI (`gpui-pre`) + gpui-component via `gpui-kit` 0.12.

## Run

    cargo run                      # debug
    cargo run --release            # optimized, no console window
    folio.exe "D:\Projects"        # open a folder
    folio.exe "%USERPROFILE%\notes.txt"     # open its folder with the file selected
    folio.exe \\nas                # list a server's shared folders

A Windows shortcut to `folio.exe` with a folder as its argument opens that folder.

Build output goes to `C:/Users/omiso/.cargo-targets/folio` (see `.cargo/config.toml`) outside the
source tree. This folder has a rustup override to `1.100.1-x86_64-pc-windows-gnu` (GPUI needs
Rust >= 1.100; no MSVC Build Tools are installed).

Settings live in `%APPDATA%\Folio\settings.json` (override the folder with `FOLIO_CONFIG_DIR`).
Debug builds default to `%APPDATA%\Folio-dev` instead, which also gives them their own single-instance
names and never touches the "Start with Windows" or "Open folders in Folio" entries, so `cargo run` runs beside an installed Folio
without forwarding to it or changing its settings, history or index.
Set `FOLIO_DEBUG=1` to log drag-and-drop diagnostics to stderr.

## Install and update

Folio is installed and updated with [Velopack](https://velopack.io). Releases are published to this
repository's GitHub Releases (`thatveejaydev/folio`). Folio 0.1.0–0.1.2 used the old
`thatveejaydev/folio-releases` repository; 0.1.3 was published to both to move them over.

    .\release.ps1             # build and package into dist\releases (nothing uploaded)
    .\release.ps1 -Publish    # also publish to GitHub and tag the commit

- `dist\releases\FolioApp-win-Setup.exe` installs per user (no admin) into `%LOCALAPPDATA%\FolioApp`
  with a Start menu shortcut and an uninstall entry. Settings stay in `%APPDATA%\Folio`.
- To release: bump `version` in Cargo.toml, commit, push master, run `.\release.ps1 -Publish`. It refuses
  uncommitted changes and versions already tagged, packs only the changes since the previous release,
  and writes release notes from the commit subjects. Never edit or delete a published release.
- The installed app checks for a newer release 15 s after starting and then every 6 hours (primary
  instance only), downloads it in the background, and offers **Restart now** in Settings › About. The
  restart is refused while file operations are running; every window's tabs and placement are saved
  first. A downloaded update is never applied by a plain launch.
- Builds not installed by Setup.exe (`cargo run`, a copied exe) show the version but can't update.
- Needs the .NET 8 SDK and `vpk` (`dotnet tool install -g vpk`) to package, and `gh auth login` (or
  `GITHUB_TOKEN`) to publish.

## Features

**Files and folders**
- New folder (Ctrl+Shift+N) with inline naming; inline rename (F2). Names are validated against Windows rules
  (reserved names, `\ / : * ? " < > |`, trailing dot/space, length) with the error shown on the row.
- Cut / Copy / Paste (Ctrl+X / C / V) use the Windows file clipboard (CF_HDROP + Preferred DropEffect), so
  copying or cutting works both ways with Windows Explorer. Cut items are dimmed; a completed cut-paste clears
  the clipboard.
- Copy / move run in the background with a progress bar (percentage, bytes, current file, estimated time left)
  and Cancel; progress is announced in 25% steps. Same-drive moves are instant renames (no size pre-scan).
- Name collisions ask **Replace / Keep both / Skip** (optionally for all remaining) — for top-level items and
  for every file inside merged folders. The dialog compares both sides (type icon, size, modified date, which
  is newer or larger); Keep both is the default. Copying into the same folder makes "name - Copy". Moving a folder into
  itself or a subfolder is refused.
- Transfer safety: copies go to a hidden staging file next to the target and are published with one rename,
  so a cancelled or failed copy never damages an existing file and a file that appears meanwhile is never
  overwritten. Same-drive replace-moves are a single atomic rename. Links/junctions are never followed or
  written through. Moves that must copy delete only source files that were copied and didn't change, and
  remove folders only once empty.
- Every operation ends with a per-item outcome (done / partly done / skipped / failed / cancelled); Details
  lists problems inside folders too. **History** (Ctrl+Shift+H, saved across restarts) keeps finished operations with Details and
  **Retry** for items that didn't finish.
- Items that fail because they're open (or access is denied) name the app holding them, found through the
  Windows Restart Manager ("It's open in Microsoft Word"). Details offers **Close <app>** for windowed apps,
  which asks the app to close exactly like its close button would (it can ask to save; it's never forced, and
  Explorer, services, console programs and Folio itself are never offered), then **Retry**.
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
- Locations without a Recycle Bin (network shares, removable drives) are never silently deleted: Folio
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
  Ctrl+1…8 and Ctrl+9 (last), Ctrl+Tab, drag to reorder (or out of the window to move the tab into a new window), right-click for Duplicate (Ctrl+Shift+K) / Close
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

**Windows integration** (Settings › Windows integration)
- Open folders in Folio (off by default): Win+E and folders or drives opened from other apps open in Folio.
  Per user, no admin rights: adds an "Open in Folio" verb to folders and drives in `HKCU\Software\Classes`,
  makes it their default, and redirects Win+E's "new window" command. Turning it off (or uninstalling) removes
  only those entries. Re-applied at each start of the primary instance so it follows the installed exe; a
  shell-quoted drive root (`"C:\"`, which arrives as `C:"`) is read as `C:\`. "Show in folder" commands that
  call `SHOpenFolderAndSelectItems` still open File Explorer.
- Use Folio in Open and Save dialogs (on by default, needs the tray): other apps' file dialogs run inside
  those apps and can't be replaced, so Folio steers them instead. While an Open / Save / folder-picker dialog
  is in front, Ctrl+G (registered only then) makes it show the folder open in the Folio window used last.
  Quickdraw opened over such a dialog sends results to it: Enter on a folder shows it there, Enter on a file
  shows its folder with the name filled in (nothing is confirmed; you press Open / Save). The dialog's typed
  file name (a Save dialog's suggestion) is put back after jumping. Dialogs of apps running as administrator
  can't be steered.

**Quickdraw (Alt+Space)**
- Folio keeps running in the notification area (tray icon: Open, Search, Settings, Quit) so a global
  shortcut opens Quickdraw, a search palette, from anywhere. Launching `folio.exe` again hands its folder to the running
  instance; `--background` starts without a window, `--search` opens the palette, `--standalone` runs a
  separate process without tray or shortcut. While Folio sits in the tray with no window open, it gives
  unused memory back to Windows (a few seconds after the last window closes, and Quickdraw drops its cached
  icons after 30 s hidden). Settings: keep running in the background, start with Windows,
  the shortcut (Alt+Space, Ctrl+Alt+Space, Ctrl+Shift+Space, Alt+`, or any `hotkey` in settings.json).
- Finds files and folders on every fixed drive plus Start-menu apps (desktop and Store). Ranking: exact name,
  name without extension, prefix, start of a word, anywhere, then (only when little matched) one typo at
  the start of a word (`reciept` → receipt.pdf, words of 4+ letters) and fuzzy letters (`vsc` → Visual
  Studio Code). With several words, each must match its own part of the name, and words in the typed order
  (most when side by side) rank higher; a word that isn't in the name may instead start a word in a folder
  above it, ranked a little lower (`projects folio` finds the `folio` folder in Projects).
  What you opened from Quickdraw rises (recent use counts more and fades over weeks; what you picked for the
  same or a similar query rises most), and so do Windows' Recent items (files and folders opened in any app,
  fading over a week; Folio adds what it opens, as File Explorer does) and items in your profile; caches,
  `node_modules`, `.git` and system folders sink. The filter-box terms work (`ext:`, `type:`, `size:`,
  `modified:`, wildcards) and `proj\readme` constrains parent folders. Filters and ranking apply to every
  match before the best are kept, so a filter never hides a result. An empty query lists recent launches.
- To measure ranking, Quickdraw keeps a local log of each pick and its position (`quickdraw-picks.tsv` next
  to the index, never sent anywhere). `cargo test --release replay_pick_log -- --ignored --nocapture`
  replays it on the saved index and prints top-result share, top-3 share and mean reciprocal rank;
  `regression_queries` in `search.rs` holds queries that must keep their top result.
- Enter opens (folders open in Folio: switches to a tab already showing the folder, in the most recent
  window that has one, else a new tab in the most recent window, or a new window if none is open),
  Ctrl+Enter shows the item in Folio (the same way), Ctrl+Shift+Enter runs as
  administrator, Shift+Enter Open with, Alt+Enter Properties, Ctrl+Shift+C copies the path, Shift+F10 or
  right-click shows the Windows menu; drag a result into other apps. A key pressed before the results for
  the latest typing arrive waits for them (it never opens a result of the previous query).
- The index (`%LOCALAPPDATA%\Folio\index.bin`, about 30 bytes per item; each distinct name is stored
  once) loads at start and is kept current by watching each drive. On NTFS it also records the drive's
  change-journal position (read without administrator rights), so the next start lists again only the
  folders that changed meanwhile; other drives, a lost journal position or changed drives / exclusions
  mean a full rescan at background priority. Folio also rebuilds a damaged cache or one that exceeds
  its loading budget. Drives to index, "Exclude from Quickdraw" (folder background
  menu), excluded folder names (such as `node_modules, .git`, typed comma-separated; every folder with
  that name is left out wherever it is, matched case-insensitively against the whole name), excluded
  file types (extensions such as `.pek, .cfa`, typed comma-separated; matched case-insensitively against
  the end of file names, never folders) and "Quickdraw: re-index now" are in Settings. Excluded names and
  types show as pills (click one to remove it) with a search field that narrows them (for types, `p`
  matches any part, `.p` the start; Esc clears it). Indexing restarts 1.5 s after the last drive /
  exclusion change, so several changes in a row cost one rescan.

**Drag and drop**
- Drag items onto folders, tabs, breadcrumbs or sidebar places. A label shows "Move to …" / "Copy to …"
  (same drive moves, other drives copy; Ctrl forces copy, Shift forces move).
- Drag files out of the window into Explorer, the desktop or other apps (native shell drag).
- Drop files from Explorer or other apps onto Folio. These always copy, so the shell's "+ Copy" cursor
  badge, Folio's label and the result agree (use Cut/Paste to move from other apps).

**Views and icons**
- Details, List, Small / Medium / Large icons: Ctrl+mouse wheel over the files (touchpads too), Ctrl+= / Ctrl+-,
  Ctrl+Shift+2…6, or the layout button. View and sort are remembered per folder (up to 500 folders; others
  use your defaults); tabs on unrelated folders are independent.
- Real Windows icons (file types, programs, shortcuts with arrows, customized folders, drives) at the screen's
  DPI, loaded in the background; image thumbnails in Medium/Large views ("Always show icons, never thumbnails"
  turns them off). Online-only files are never downloaded just for an icon or thumbnail.
- View menu: file name extensions (display only), item check boxes, Windows type names. Right-click the column
  headers to choose columns; double-click a divider to fit. Columns shrink, then hide, in narrow windows.
- Peek (Space on one selected item) shows images, scrollable text,
  Windows thumbnails, and folder sizes and item counts. Supported audio and video play automatically.
  Peek opens in a rounded window centered on the Explorer window's monitor and fits images and video
  to that screen. The translucent playback bar shows only while the pointer is over the bottom edge.
  Moving to an MP4, MOV or M4V resizes Peek at once from the file's header, before the player has opened it.
  Other items fade in (images, text, documents). Settings > Peek sets autoplay, repeat, start muted,
  volume, full screen, the fade and a remembered size.
  Hover over the top or bottom edge for the corresponding controls, or use Tab to focus them.
  Use Left/Right to seek and Up/Down to browse the current list. Enter opens
  the item, and Space or Esc closes Peek and stops playback. Selecting another single item in the same
  folder while Peek is open shows it in Peek; selecting several items, none, or another folder closes it.
  Page Up/Page Down scrolls text.
- Preview pane (Alt+P: images, text, shell thumbnails) and Details pane (Alt+Shift+P). While Quickdraw is
  on, the Details pane adds "Quickdraw: Not indexed (…)" for an item or open folder Quickdraw skips, naming
  why: an excluded folder or folder name, an excluded file type, a Windows system folder, or a drive it
  doesn't index.
- Ctrl+Shift+B shows or hides the command bar (New, Cut, Copy, … Sort, View); also in the View menu and
  Settings → Appearance. Its commands stay available from the right-click menu and shortcuts.
- Theme: System / Light / Dark (View menu). Accent color (Settings › Appearance): Blue, Teal, Green,
  Purple, Pink, Red, Orange, Yellow or Graphite, used for toggles, focused text boxes, the Settings page
  marker and other highlights (a lighter shade on dark themes, a deeper one on light themes).

**Selection**
- Box selection by dragging from empty space (Ctrl/Shift adds). Ctrl+arrows move the focus without selecting,
  Ctrl+Space toggles. Optional item check boxes. The status bar shows the selection's file size (folders are
  named separately, since their contents aren't measured there).

**Shell integration**
- Right-clicking empty space (or the ⋯ button) groups View › and Sort by › into submenus, like Explorer
  (hover, click, Right or Enter opens one; Left or Escape closes it). Tooltips stay hidden while a menu or
  dialog is open.
- Dialogs follow Windows 11's: title, a sentence or two, and a footer with one accent default button.
  Destructive confirmations (delete permanently, delete collection, closing with operations running) make the
  safe choice the default.
- Windows' own context menu (Send to, 7-Zip and other extensions): Shift+right-click, Ctrl+Shift+F10, or
  "Show more options". New > Text document, Paste shortcut (real .lnk, never overwriting), Open in Terminal
  (Windows Terminal, else PowerShell, else cmd).
- Properties: full path, type, size (folders are measured in the background), created / modified / accessed,
  attributes, with filesystem details loaded in the background, plus "Windows Properties…". Open with…, Show in Windows Explorer, Copy as path.

**Drives and network**
- Sidebar and This PC show volume labels, drive type and disconnected network drives (sidebar items have no
  tooltips; free space is shown on This PC). This PC always shows drives as tiles (icon, name, usage bar, "free of total"; red above 90% full).
  Drive arrival / removal is detected within about 1.5 s.
- `\\server` lists its shared folders; add shares or folders to a collection. The sidebar's Network section
  ("Open a server…") can be hidden in Settings → Files and folders (typing `\\server` still works).

**Preferences**
- Clipboard: a pasted cut removes only the entries that actually moved,
  and leaves the clipboard alone if another app changed it meanwhile.
- The sidebar's sections, in order: **Quick access** (Desktop, Downloads, Documents, Pictures, Videos, Music and
  the Recycle Bin), **Drives** (This PC and every drive), and one section per **collection**. Click a heading to
  collapse or expand its section; collapsed sections keep only their heading, are skipped by the keyboard, and
  stay collapsed across restarts and in every window.
- Drives expand into a lazily loaded folder tree (optional "Expand tree to current folder"); Quick access and
  collection folders don't expand.

**Collections**
- A collection is a named, ordered group of files and folders. Every collection that isn't hidden is its own
  sidebar section, so several can be open at once; collapse the ones you don't need right now. Collapsing and
  hiding apply to every window. Collapsed collections are dimmed until pointed at.
- Clicking a folder in a collection opens it; clicking a file opens it in its app (Enter does the same). A
  file's menu has Open, Open with… and Open file location (also middle-click: its folder in a new tab with the
  file selected). Files aren't drop targets.
- A collection's heading has a ⋯ button (also on right-click): Open all in tabs (a tab per folder after the
  existing ones; files are skipped), Collapse / Expand, Hide from sidebar, Rename…, Colour and icon…, New
  collection…, Manage collections… and Delete….
- Add with "Add to collection…" (item, background and sidebar menus): a picker with checkmarks where picking a
  checked collection removes the items again, and "New collection…" creates one containing them. Or drag files
  and folders from the file list, or folders from the drive tree or the drives, onto a collection's heading
  (other drops still copy / move). A selection is added only if every item in it is a real file or folder
  (not a drive, share or Recycle Bin item). An item can be in several collections, once in each. Whether an
  item is a file is recorded when it's added, so the sidebar never asks the disk.
- Reorder a collection's items by dragging, Alt+Shift+Up/Down in the navigation pane, or the item's menu,
  which also has "Remove from <collection>". Dragging an item onto another collection's heading moves it there
  (onto one of its items: to that position); hold Ctrl to copy instead. Reorder the collections themselves by
  dragging a heading onto another.
- When two items in a collection have the same name, each shows where it is after its name, faintly: the
  parent folder's name, or its full path when those match too.
- Renaming or moving an item in Folio (including undoing that) updates every collection that lists it or
  something inside it; an item that would then be listed twice is kept once. Changes made outside Folio aren't
  followed (the item shows as "Not available").
- Settings → Collections creates, shows / hides ("Show in sidebar"), renames, reorders and deletes collections
  and edits any collection's items (Add folder… / Add file…). Deleting asks first and only forgets the list
  (files and folders aren't touched); the last collection can't be deleted. Names are trimmed, up to 60
  characters, and unique ignoring case.
- Each collection can have a colour and an icon ("Colour and icon…" in its menu — a row of swatches and a grid
  of icons — or the palette button in Settings → Collections), shown on its sidebar heading, in pickers and in
  Quickdraw.
- Items on unplugged drives or unreachable shares are kept. Local collection items are checked on a worker
  thread (when the lists change and when drives come or go) and missing ones are dimmed ("Not available");
  drawing never touches the disk, and shares aren't checked. Pinned folders from older versions become the
  "General" collection, minus the Quick access folders (moved out once; new installs start with an empty General).
  Settings saved by versions that called collections "workspaces" are read as they are.
- Quickdraw lists collections whose names match (above apps): Enter shows it in the most recent window's sidebar
  (unhiding and expanding it, scrolled into view), Ctrl+Enter opens all its folders in tabs there; with no window
  open, a new one opens. Collections aren't added to the recent list, but picking one ranks it higher for that
  query.
- Startup location: Home, This PC, last location or a fixed folder (View menu). Hidden / protected-file
  visibility, sidebar width and column widths apply to every tab and window.
- "Show hidden items" (Ctrl+H) and "Show protected operating system files" (Hidden + System) are separate.

**Layout**
- Resizable sidebar and Name / Date / Type / Size / Folder columns (as in Explorer, a column's divider is on
  its right edge and dragging it moves the columns after it; space after the last column stays empty); full names and paths in tooltips; always-visible
  list scrollbar; tabs scroll and have an overflow list.

## Known limitations

- Drops from other apps can't move (GPUI always reports "Copy" to the drag source).
- The window doesn't repaint while a drag is outside it.
- Folio's Recycle Bin view reads your bin on fixed drives (the same items Windows shows); use "Windows
  Recycle Bin" for anything else.
- List view is a single compact column (not Explorer's column-wrapping List).
- Accessibility roles, names and announcements are implemented but haven't been checked with Narrator/NVDA.
- `\\server` lists shares via NetShareEnum; browsing the whole "Network" neighbourhood isn't implemented.

## Layout

- `src/main.rs` – startup, command line, windows
- `src/explorer.rs` – window state and behaviour: tabs, history, selection, operations, menus, dialogs
- `src/view.rs` – rendering
- `src/settings.rs` – the Settings page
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
- `src/launcher.rs` – Quickdraw, the search palette window
- `src/filedialog.rs` – steering other apps' Open / Save dialogs (Ctrl+G, Quickdraw results)
- `src/update.rs` – Velopack install hooks, update check / download, restart to update
- `release.ps1` – build, package and publish a release
- `build.rs` – embeds `assets/ferrule-open-fit.ico` as the application icon (exe, windows, tray); needs
  `windres` from MinGW-w64 on `PATH` (or set `WINDRES`)

`cargo test` runs the unit tests (filesystem rules, the operation engine with temp fixtures, Windows
clipboard-format data objects, drives, transfer undo, settings migration, native icons / shortcuts).
`cargo test -- --ignored` also sends temp files to the real Recycle Bin (one is restored again).
