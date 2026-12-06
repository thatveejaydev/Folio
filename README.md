# Folio

**A fast, modern file explorer for Windows, written in Rust.**

Folio replaces the everyday parts of File Explorer with something quicker and more flexible: multiple tabs, a built-in instant search (Quickdraw), quick previews, safe file operations with Undo, and sidebar collections for the folders you use most.

> Windows 10/11 · Installs per user, no admin rights needed

## 💡 Why Folio?

- ⚡ **Fast.** Folders stream in as they load, and nothing freezes on slow or disconnected network drives.
- 🛡️ **Safe.** Copies and moves can be cancelled without damaging files, and almost everything can be undone with Ctrl+Z.
- 🔍 **Find anything instantly.** Press **Alt+Space** from any app to search every file, folder and app on your PC.
- ⌨️ **Keyboard-friendly.** Nearly everything has a shortcut, and it works well with a mouse too.
- 🪟 **Plays nicely with Windows.** It shares the clipboard and drag and drop with File Explorer, and uses the normal Windows right-click menu.

## ✨ Core features

| | |
|---|---|
| 🗂️ **Tabs** | Open many folders in one window. Drag tabs to reorder them or pull them into a new window. Closed tabs can be reopened, and your tabs are restored on the next start. |
| 🔍 **Quickdraw (Alt+Space)** | A global search palette. It finds files, folders and Start-menu apps, forgives typos, and learns what you open most. |
| 🧭 **Powerful search** | Filter the current folder as you type, or search subfolders. Use terms like `report ext:pdf modified:week` or `size:>10mb`. |
| 🛡️ **Safe file operations** | Background copy and move with progress, a Replace / Keep both / Skip dialog, and a History of past operations with Retry. |
| ♻️ **Undo and Recycle Bin** | Undo copies, moves, renames and deletes. Deleted files go to the Recycle Bin, and you can restore them from inside Folio. |
| 👀 **Peek (Space)** | Preview images, text, audio and video without opening an app. |
| 📚 **Collections** | Group files and folders from anywhere into named sections in the sidebar, with their own colors and icons. |
| 🎨 **Views and themes** | Details, List, and Small, Medium or Large icons with real Windows icons and thumbnails. Light, Dark or System theme, plus accent colors. |
| 🪟 **Windows integration** | Optionally open Win+E and folders from other apps in Folio. Steer other apps' Open and Save dialogs to the folder you have open (Ctrl+G). |
| 💾 **Drives and network** | See drive usage on This PC, and browse `\server` shares. |

📖 The complete list, with every shortcut and detail, is in the **[feature reference](docs/FEATURES.md)**.

## 🚀 Quick start

### 📦 Install

1. Go to the [**Releases**](https://github.com/thatveejaydev/folio/releases) page.
2. Download `FolioApp-win-Setup.exe` and run it. It installs for your user only and adds a Start menu shortcut. (A portable zip is also available.)
3. Launch **Folio** from the Start menu.

Folio checks for updates in the background and offers a **Restart now** button in Settings › About when one is ready.

### ⌨️ Handy shortcuts

| Action | Shortcut |
|---|---|
| Open Quickdraw search (anywhere) | `Alt+Space` |
| New tab / close tab / reopen closed tab | `Ctrl+T` / `Ctrl+W` / `Ctrl+Shift+T` |
| New folder / rename | `Ctrl+Shift+N` / `F2` |
| Cut / Copy / Paste / Undo | `Ctrl+X` / `Ctrl+C` / `Ctrl+V` / `Ctrl+Z` |
| Filter or search | `Ctrl+F` |
| Go to address bar | `Ctrl+L` |
| Peek at the selected item | `Space` |
| Operation history | `Ctrl+Shift+H` |

### 💻 Open a folder from the command line

```powershell
folio.exe "D:\Projects"                  # open a folder
folio.exe "%USERPROFILE%\notes.txt"      # open its folder with the file selected
folio.exe \nas                          # list a server's shared folders
```

## ⚙️ Settings

Settings are stored in `%APPDATA%\Folio\settings.json`. Most options are in the app under **Settings**: appearance, startup location, Quickdraw, the tray icon, and Windows integration.

## 🛠️ Building from source

**📋 Requirements**

- Rust 1.100 or newer (the repo pins `1.100.1-x86_64-pc-windows-gnu` through a rustup override)
- `windres` from MinGW-w64 on your `PATH` (or set `WINDRES`), used to embed the app icon

**▶️ Build and run**

```powershell
cargo run                # debug build
cargo run --release      # optimized build, no console window
cargo test               # run the unit tests
```

Debug builds use a separate settings folder (`%APPDATA%\Folio-dev`) and never touch your Windows startup or "Open folders in Folio" settings. This means `cargo run` can run next to an installed Folio. Set `FOLIO_CONFIG_DIR` to use a different settings folder, or `FOLIO_DEBUG=1` to log drag and drop diagnostics.

Build output goes outside the source tree (see `.cargo/config.toml`).

**🏷️ Making a release** (maintainers)

Releases are packaged with [Velopack](https://velopack.io) and need the .NET 8 SDK, `vpk` (`dotnet tool install -g vpk`) and a signed-in `gh` (or `GITHUB_TOKEN`) to publish.

```powershell
.\release.ps1             # build and package into dist\releases (nothing uploaded)
.\release.ps1 -Publish    # also publish to GitHub and tag the commit
```

Bump `version` in `Cargo.toml`, commit and push `master` first. The script refuses uncommitted changes and versions that are already tagged. Never edit or delete a published release.

## 🗂️ Project layout

| Path | What it does |
|---|---|
| `src/main.rs` | Startup, command line, windows |
| `src/explorer.rs` | Window state and behavior: tabs, history, selection, operations, menus |
| `src/view.rs` | Rendering |
| `src/settings.rs`, `src/prefs.rs` | The Settings page and saved preferences |
| `src/fs.rs` | Listing, sorting, name rules, path completion, search |
| `src/ops.rs` | Background copy, move, recycle and delete engine |
| `src/win.rs`, `src/shell.rs` | Windows integration: clipboard, Recycle Bin, drives, shares, context menu |
| `src/icons.rs` | Native icon and thumbnail cache |
| `src/index.rs`, `src/search.rs`, `src/apps.rs`, `src/launcher.rs` | Quickdraw: file index, ranking, Start-menu apps, the palette window |
| `src/instance.rs`, `src/tray.rs`, `src/hotkey.rs` | Single instance, tray icon, global shortcut |
| `src/filedialog.rs` | Steering other apps' Open and Save dialogs |
| `src/update.rs` | Install hooks and updates |

Built with [GPUI](https://www.gpui.rs) and gpui-component, through `gpui-kit`.

## ⚠️ Known limitations

- Drops from other apps always copy; they can't move.
- The window doesn't repaint while a drag is outside it.
- The Recycle Bin view shows items from fixed drives only. Use "Windows Recycle Bin" for anything else.
- List view is a single compact column, not Explorer's column-wrapping list.
- Accessibility labels and announcements are implemented but haven't been checked with Narrator or NVDA.
- Browsing the whole "Network" neighborhood isn't implemented. Type `\server` to open a specific one.
