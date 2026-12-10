<p align="center">
  <img src="../assets/banner-features.svg" alt="Folio feature reference" width="100%">
</p>

The complete, detailed list of what Folio does. For a short overview, see the [README](../README.md).


## 📁 Files and folders

- New folder (Ctrl+Shift+N) with inline naming; inline rename (F2). Names are validated against Windows rules
  (reserved names, `\ / : * ? " < > |`, trailing dot/space, length) with the error shown on the row.
- Cut / Copy / Paste (Ctrl+X / C / V) use the Windows file clipboard (CF_HDROP + Preferred DropEffect), so
  copying or cutting works both ways with Windows Explorer. Cut items are dimmed; a completed cut-paste clears
  the clipboard.
- Copy / move / recycle / delete run in the background, each on a floating card at the bottom right of the
  files (over them, so nothing shifts): title, where items go or come from, progress bar, current file,
  "107 of 607 · 17%", and for copies and moves bytes, speed and time left; minimize (–) and Cancel (✕).
  Cards stack upward; more than two running operations fold into one "3 operations · 42%" card (click to
  show them one by one, Collapse to fold again). Minimize folds the cards into a progress-ring chip in the
  focused pane's status line (click to restore); a new operation or a conflict brings them back. While an
  operation works on a tab, that pane's status line shows a thin progress line and a short label. Progress
  is announced in 25% steps. Same-drive moves are instant renames (no size pre-scan).
- A finished operation's card shows "Recycled 607 items" with **Undo** (while it's still the latest undo
  step) and fades out after 5 seconds (hovering pauses it); a cancelled one shows how many items completed.
  Failed items turn the card red and keep it until dismissed: it lists them with reasons and offers
  **Retry** for the items that didn't finish.
- Name collisions ask **Replace / Skip / Keep both** on the operation's card (with "Apply to all" when more
  may follow) — for top-level items and for every file inside merged folders. The card compares both sides
  (size, modified date, which is newer). Copying into the same folder makes "name - Copy". Moving a folder into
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

## ♻️ Delete and recovery

- Delete sends items to the Recycle Bin. A finished delete has a **Restore** button (and Ctrl+Z restores it).
  The sidebar's **Recycle Bin** lists your deleted items (original location, date deleted) with Restore and
  Delete permanently. Restoring never overwrites: if something has taken the original name, it says so.
- Shift+Delete asks for confirmation before deleting permanently (Cancel is the default button).
- Locations without a Recycle Bin (network shares, removable drives) are never silently deleted: Folio
  explains that and asks before deleting permanently. If Windows can't recycle an item for another reason
  (e.g. too large), Windows' own warning appears.

## ⌨️ Selection and keyboard

- Click, Ctrl+click toggle, Shift+click range, Shift+arrows / Shift+Home/End / Shift+PageUp/Down, Ctrl+A,
  Escape to clear. Type a name to jump to it. Selected count and size appear in the status bar.
- Enter opens, Alt+Enter Properties, Shift+F10 context menu, Ctrl+Shift+C Copy as path.
- Tab reaches tabs, toolbar, address, filter, sidebar, column headers and the list, with a visible focus ring.
  Controls have accessible names/roles; selection, errors and progress are announced through a live region
  (also shown at the right of the status bar).

## 🧭 Navigation

- Tabs: Ctrl+T (opens the current folder, Home, This PC or a chosen folder — View menu), Ctrl+W / middle-click,
  Ctrl+1…8 and Ctrl+9 (last), Ctrl+Tab (within the focused pane, see Panes), drag to reorder (an accent bar marks where the tab will land, a grey one where it would stay put, the same as when dropping it onto another window's tabs; or out of the window to move the tab into a new window), right-click for Duplicate (Ctrl+Shift+K) / Close
  others / Close tabs to the right. Ctrl+Shift+T reopens a closed tab with its history, filter, selection and
  scroll. Middle-click a folder (list, sidebar, breadcrumb) to open it in a background tab.
- All tabs (folders, This PC, Recycle Bin, servers, searches), their order and the active tab are restored on the
  next start without probing network paths; a tab that can't load offers Try again / Go up / This PC / Close.
  With several panes the arrangement is restored too (see Panes below).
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

## 🪟 Panes

- A window shows up to four panes, side by side and / or stacked, each with its own tab strip, address row,
  column headers, file list and status line. Each tab keeps its own location, Back / Forward history,
  filter, selection, view and scroll in whichever pane it is; the panes never share them.
- The focused pane receives actions from the keyboard, the sidebar, the command
  bar and the Preview / Details pane. Shortcuts such as Ctrl+T act on it. Pressing anywhere in another pane
  focuses that pane first, so a click, right-click, drag or Ctrl+wheel there acts on that pane. Only the focused
  pane has the live address and filter boxes; the others show their path and filter text (click to edit there).
- The top panes' tab strips share the title bar with the window controls. If the rightmost strip is too narrow,
  it sits below the controls. The command bar, when shown, sits below the panes in split view
  (beside the sidebar, which keeps the full window height).
- Layouts: **Single**, **Side by side** and **Four panes** (the layout button next to the tabs in a single-pane
  window, the View menu, or a pane's ⋯ menu). Switching keeps every tab: the focused
  pane comes first, panes beyond the new count hand their tabs to it, and new panes open a copy of the focused
  pane's tab.
- Splitters between panes drag to resize (each side keeps at least a quarter); Tab reaches a splitter, and the
  arrow keys move it by 5%.
- Maximize (the pane's ⤢ button, or Ctrl+Shift+M) shows one pane alone; the others keep their tabs and come back
  with Restore (same button / keys), another layout, Ctrl+F6, or by switching to one of their tabs.
- Drag a tab to rearrange: onto a pane's tab strip to insert it there (an accent bar marks the spot, grey where it
  would stay put), onto the middle of another pane to add it there, or near one of a pane's four edges (within a
  quarter of it) to split that pane and put the tab in a new pane on that side. While dragging, the half that
  would split off (or the whole pane) is outlined with what will happen ("Move tab · Split right"); places that
  can't take it say why (five panes; splitting a pane by its only tab). Hold Ctrl (pressing or releasing it
  mid-drag updates the preview) to drop a copy with its own history, filter, selection and scroll instead; Esc
  cancels the drag. Releasing outside the window still moves the tab to another Folio window or a new one; a tab
  dropped on another window's pane strip (or title bar: its focused pane) joins that pane.
- A pane closes when its last tab is closed or moved out; the window's last tab still closes the window.
- A pane's ⋯ menu (Alt+Shift+M) and a tab's right-click menu have Split right / Split below (a copy of the tab
  in a new pane), Move tab to pane N (by its title), Maximize / Restore and the layouts.
- Keyboard: Ctrl+F6 / Ctrl+Shift+F6 focus the next / previous pane (and its file list); Ctrl+\\ splits right,
  Ctrl+Shift+\\ splits below; Ctrl+Alt+PageDown / PageUp move the shown tab to the next / previous pane;
  Ctrl+Shift+PageUp / PageDown move it left / right in its strip. Ctrl+Tab, Ctrl+1…9 and Close other tabs work
  within the focused pane. Tab / Shift+Tab move through the focused pane's controls (plus the sidebar), and F6
  keeps cycling address → filter → navigation pane → file list of the focused pane.
- Files: drag items between panes to copy / move them with the usual engine (same rules, labels, progress,
  collision prompts, undo and safety); every pane showing an affected folder refreshes live. What arrived is
  selected only in the tab it was pasted or dropped into (its list or breadcrumbs, or that tab in a strip,
  even one not shown; a sidebar drop counts as the focused tab), and only if that tab still
  shows the destination when the operation ends. Other tabs on the same folder keep their own selection; the
  same goes for Undo of a rename and for Recycle Bin restores. Cut / Copy / Paste work between panes the same
  way. A click or check box acts only on the item it was drawn for, in that pane's tab: after a refresh it
  follows the item, and if the item is gone (or the press didn't make that pane the focused one, e.g. with a
  menu open) nothing happens; the same holds for presses on a pane's empty space (box selection, its menu).
- The panes, their tabs, each pane's shown tab, the splitter positions and the focused pane are restored on the
  next start. They're saved next to the flat tab list (pane by pane), so older versions still restore every tab
  in one pane, and a saved arrangement that doesn't match the tabs (or can't be read) falls back to one pane.

## 🔎 Search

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

## 🔍 Quickdraw (Alt+Space)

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
  window that has one, else a new tab in the most recent window, or a new window if none is open; an app
  that already has a window brings its most recently used one forward, restored if minimized, else launches.
  A window counts by its AppUserModelID, or, for apps without one, by its program when the Start menu
  entry runs it without arguments and it isn't a host like cmd or explorer; when unsure it launches),
  Ctrl+Enter shows the item in Folio (the same way), Ctrl+Shift+Enter runs as
  administrator, Shift+Enter Open with, Alt+Enter Properties, Ctrl+Shift+C copies the path, Shift+F10 or
  right-click shows the Windows menu; drag a result into other apps. A key pressed before the results for
  the latest typing arrive waits for them (it never opens a result of the previous query).
- Web searches: a provider's keyword, a space and a query (`youtube minecraft building tutorial`) shows
  only "Search YouTube for “…”"; Enter (any action key) opens the address in the default browser, and
  Ctrl+Shift+C copies it. The keyword matches case-insensitively and needs the space after it; the keyword
  with nothing after it opens the site's home page. `{q}` in the provider's address is replaced by the
  query as percent-encoded UTF-8 (spaces as `%20`; everything but letters, digits and `-_.~` encoded), so
  spaces, `&`, `#`, `+` and non-English text reach the site intact. Settings › Quickdraw › Web searches
  adds, edits (title, keyword, address with `{q}`, a built-in icon or an image file, enabled),
  turns on / off, reorders and deletes providers; keywords are unique and can't contain spaces, and
  addresses must be http(s) and contain `{q}`. Folio comes with Google (`google`), DuckDuckGo (`ddg`),
  YouTube (`youtube`), GitHub (`github`) and Reddit (`reddit`), added once (also to older settings, after
  the user's own and skipping keywords already in use), so deleted ones stay deleted. They show the sites
  logos in full colour (bundled in `assets/brands`: Simple Icons, CC0, with solid fills, and Google's four-colour G; also offered in the
  icon grid; built-in searches added before the logos existed get theirs once, unless given another icon). A fallback provider
  (Google by default, set once also for older settings that had none; Off turns it off for good) adds
  "Search … for “query”" to every search without a keyword: at the end when something matched strongly
  (an app or collection, or a file or folder whose name equals or starts with the query, `-_.` counting
  as spaces; queries with filter terms, wildcards or `\` always count), otherwise first, so Enter searches
  the web. Web searches are
  never saved in the recent list, usage or pick log.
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

## 🖱️ Drag and drop

- Drag items onto folders, tabs, breadcrumbs or sidebar places. A label shows "Move to …" / "Copy to …"
  (same drive moves, other drives copy; Ctrl forces copy, Shift forces move). While dragging items within
  Folio, pressing or releasing Ctrl or Shift updates the label at once, without moving the pointer, and the
  drop does exactly what the label showed when the button was released.
- Drag files out of the window into Explorer, the desktop or other apps (native shell drag).
- Drop files from Explorer or other apps onto Folio. These always copy, so the shell's "+ Copy" cursor
  badge, Folio's label and the result agree (use Cut/Paste to move from other apps).

## 🎨 Views and icons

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
- Settings → Appearance → Text size sets the size of file pane and sidebar labels together in all windows.
  Choose Small (the default), Medium or Large. The change applies immediately.

## ☑️ Selection

- Box selection by dragging from empty space (Ctrl/Shift adds). Ctrl+arrows move the focus without selecting,
  Ctrl+Space toggles. Optional item check boxes. The status bar shows the selection's file size (folders are
  named separately, since their contents aren't measured there).

## 🐚 Shell integration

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

## 💾 Drives and network

- Sidebar and This PC show volume labels, drive type and disconnected network drives (sidebar items have no
  tooltips; free space is shown on This PC). This PC always shows drives as tiles (icon, name, usage bar, "free of total"; red above 90% full).
  Drive arrival / removal is detected within about 1.5 s.
- `\\server` lists its shared folders; add shares or folders to a collection. The sidebar's Network section
  ("Open a server…") can be hidden in Settings → Files and folders (typing `\\server` still works).

## ⚙️ Preferences

- Clipboard: a pasted cut removes only the entries that actually moved,
  and leaves the clipboard alone if another app changed it meanwhile.
- **Home** is the first sidebar item and opens the user's profile folder, the same destination as the Home
  setting for startup and new tabs. Below it are **Quick access** (Desktop, Downloads, Documents, Pictures,
  Videos, Music and the Recycle Bin), **This PC** with indented drives, and one section per **collection**.
- Click the This PC label or icon to open its drive overview. Its chevron and the Left and Right navigation
  keys collapse and expand the drive list. Quick access and collection headings toggle their sections.
  Collapsed rows are skipped by keyboard navigation, and sections stay collapsed across restarts and windows.
- Drives expand into a lazily loaded folder tree (optional "Expand tree to current folder"); Quick access and
  collection folders don't expand.

## 📚 Collections

- A collection is a named, ordered group of files and folders. Every collection that isn't hidden is its own
  sidebar section, so several can be open at once; collapse the ones you don't need right now. Collapsing and
  hiding apply to every window. Collapsed collections are dimmed until pointed at.
- Clicking a folder in a collection (or Enter, or its menu's Open) switches to the tab in this window already
  showing it, or else opens it in a new active tab; the current tab keeps its location. Open in new tab and
  middle-click always add a tab. Clicking a collection file opens it in its app (Enter does the same). A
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
  (onto one of its items: before or after it, as a line marks; grey where an item would stay put); hold Ctrl to copy instead. Reorder the collections themselves by
  dragging a heading: a line marks where it will land (above a heading: before it; over a collection's
  items, or the lower half of a collapsed heading: after it; grey where it would stay put).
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

## 📐 Layout

- Resizable sidebar and Name / Date / Type / Size / Folder columns (as in Explorer, a column's divider is on
  its right edge and dragging it moves the columns after it; space after the last column stays empty); full names and paths in tooltips; always-visible
  list scrollbar; tabs scroll and have an overflow list.

