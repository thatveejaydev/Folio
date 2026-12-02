# Settings Page Redesign — Design Notes

Mockup file: [`settings.html`](./settings.html) (open directly in any browser; fully self-contained, no network dependencies).

## Design Decisions

1. **Integrated as a true Explorer tab (`Location::Settings`)**
   - Keeps Ferrule's tab strip, navigation/address row (showing the gear icon + `Settings` breadcrumb), left navigation pane (with `Settings` highlighted in the footer), and status bar.
   - Note: `src/view.rs` currently hides the toolbar (unless editing path) and status bar on `Location::Settings`. Showing both in the mockup keeps window chrome stable across tab switches and preserves Back/Forward navigation and live status announcements.

2. **Single scrolling page + sticky jump strip + "Find a setting"**
   - Avoids introducing a second left navigation sidebar beside Ferrule's existing folder/drive navigation pane.
   - A lightweight sticky segmented jump strip (`General · Appearance · Files and folders · Quickdraw · Background`) tracks scroll position and jumps directly to sections.
   - "Find a setting" filters cards and sections live and dims non-matching jump pills.

3. **WinUI 3 / Fluent 2 card & dependency patterns**
   - **Settings cards** (`4px` radius, `1px` border, `16px` padding, 20px Fluent outline icon, title + muted description, right-aligned control) give clear scan hierarchy over today's flat checkmark menu list.
   - **Connected sub-rows** visually bind dependent settings to their parent:
     - *Show protected operating system files* is nested beneath *Show hidden files and folders*, disabled when hidden files are off, and reveals a warning InfoBar when enabled.
     - *Start with Windows* is nested beneath *Keep Ferrule running in the notification area* and disabled when background mode is off.
     - *Open Ferrule to* and *New tabs open to* reveal an inline sub-row with a read-only path field and `Browse…` button only when `A specific folder…` is selected—replacing today's ambiguous "Start in: This folder" action.
   - **Positive wording**: *Show thumbnails* replaces the inverted *Always show icons, never thumbnails*.
   - **Immediate apply**: No Save/Apply buttons; changes reflect in the status bar live region, matching Windows 11 Settings and Ferrule's accessibility model.
   - **Keyboard & focus visibility**: All controls (tabs, switches, custom ComboBoxes, expanders, checkboxes, buttons) support keyboard navigation with clear `:focus-visible` focus rings.

4. **Quickdraw states & expanders**
   - *Indexed locations* and *Excluded folders* use WinUI-style expander cards with live item counts in the header so the page stays compact while still exposing per-drive checkboxes (with free space) and per-folder `Remove` actions + `Add folder…`.
   - Section-level and control-level InfoBars handle disabled background mode (with a one-click `Turn on` action), hotkey registration conflicts, and secondary-instance ownership.

## Open Questions for Review

1. **Toolbar & status bar on `Location::Settings`**: Confirm whether to keep the navigation/address row and status bar visible on Settings tabs (recommended for tab consistency and Back/Forward support) or continue hiding them as `view.rs` does today.
2. **Secondary-instance behavior for Quickdraw**: In `src/explorer.rs`, when `!Resident::primary`, Quickdraw items are currently omitted alongside disabled Background toggles. Should Quickdraw also show a disabled/managed state in secondary-instance mode, or should only Background be locked while Quickdraw edits still write to `settings.json`?
3. **Expander default state**: *Indexed locations* and *Excluded folders* are expanded by default in the mockup so all controls are immediately visible during review. Should they default to collapsed in the real app (showing the summary counts `"2 of 3 drives"` / `"2 folders"`) to keep the page shorter?
4. **Native folder picker**: Choosing `A specific folder…` or clicking `Add folder…` will need a Windows folder picker dialog (`IFileOpenDialog` with `FOS_PICKFOLDERS`). Confirm whether clicking `A specific folder…` in the ComboBox should immediately open the picker (when no folder is set yet) or wait for the user to click `Browse…`.
5. **Custom hotkey editing**: Today custom hotkeys are edited in `settings.json` and shown read-only in the list. Is keeping that model sufficient for v1, or do we eventually want an interactive key-capture dialog?

## Suggested Future Settings (Not Included in Mockup)

These exist in `Prefs` or are natural utilities, omitted from the mockup to stay strictly within the current Settings scope:

- **Default folder view** (`Prefs::default_view`: Details / List / Small / Medium / Large icons) + a button to clear per-folder remembered views (`folder_views`).
- **Details view columns** (`show_col_date`, `show_col_type`, `show_col_size`) under *Appearance* or *Files and folders*.
- **Peek default volume** (`Prefs::peek_volume`) or media autoplay preference.
- **Configuration utilities** (e.g., an *About / Advanced* footer row with `"Open settings.json"` and `"Open config folder"` buttons, useful for power users setting custom hotkeys or inspecting `index.bin`).
