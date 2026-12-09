//! Native item icons and thumbnails for the UI.
//!
//! Rendering asks for an image with [`Icons::get`]; a miss queues a request and the caller
//! draws a generic fallback until the image arrives. Requests are served newest-first by
//! worker threads (separate pools for icons and for slower thumbnails), so the rows on
//! screen come first while scrolling. The cache is bounded; evicted images release their
//! GPU textures.
//!
//! The selected item's preview uses an urgent lane ([`Icons::get_urgent`]): its own worker
//! and a tiny newest-first queue, so a folder full of slow thumbnails can't delay it. (The
//! design follows RustyFiles' thumbnail service, MIT License; see `THIRD_PARTY_NOTICES.md`.)

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::SystemTime;

use gpui_kit::{App, RenderImage, Window};

use crate::fs::{self, DriveKind, Entry};
use crate::shell::{self, Bitmap, ImageMode, Special, Stock};

/// What an image is fetched from.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    /// The real item, through the shell's image factory.
    Item { path: PathBuf, mode: ImageMode, modified: Option<SystemTime> },
    /// The registered icon for a type (no disk access): `name` carries the extension.
    Type { ext: String, is_dir: bool },
    Stock(Stock),
    Special(Special),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Key {
    source: Source,
    px: u32,
}

enum Slot {
    Pending,
    Ready(Arc<RenderImage>, u64),
    Failed,
}

struct Queue {
    items: Mutex<VecDeque<Key>>,
    ready: Condvar,
    closed: AtomicBool,
}

/// Most queued requests per pool; older ones are dropped (and re-requested if still visible).
const MAX_QUEUE: usize = 600;
/// Urgent requests kept; older ones are dropped (only the newest selection matters).
const MAX_URGENT: usize = 3;
/// Most cached images per window.
const MAX_CACHED: usize = 2500;
/// Images above this size are preview thumbnails ([`PREVIEW_THUMB_PX`]), cached separately.
const LARGE_PX: u32 = 256;
/// How many preview-sized thumbnails stay cached (each up to 4 MB).
const MAX_LARGE: usize = 6;
/// The shell thumbnail shown while a preview image decodes. Windows caches photo thumbnails
/// at this size, so it's usually instant and sharp enough not to look like a placeholder.
pub const PREVIEW_THUMB_PX: u32 = 1024;

/// File types whose icon depends on the file itself (embedded resources, link targets).
const PER_ITEM: [&str; 13] = ["exe", "ico", "lnk", "url", "cur", "ani", "scr", "msc", "cpl", "appref-ms", "website", "msi", "icl"];

pub fn is_shortcut(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.ends_with(".lnk") || n.ends_with(".url")
}

/// Snaps a pixel size to a few buckets so DPI / view changes share cache entries.
pub fn bucket(px: f32) -> u32 {
    const SIZES: [u32; 11] = [16, 20, 24, 32, 40, 48, 64, 96, 128, 192, 256];
    let want = px.ceil().max(1.0) as u32;
    SIZES.into_iter().find(|s| *s >= want).unwrap_or(256)
}

/// The icon source for a list entry. Never touches the disk for cloud placeholders,
/// offline files, disconnected drives or network shares.
pub fn icon_source(e: &Entry) -> Source {
    if let Some(d) = &e.drive {
        if d.connected {
            return Source::Item { path: d.root.clone(), mode: ImageMode::Icon, modified: None };
        }
        return Source::Stock(match d.kind {
            DriveKind::Network => Stock::DriveNetOffline,
            DriveKind::Removable => Stock::DriveRemovable,
            DriveKind::CdRom => Stock::DriveCd,
            DriveKind::RamDisk => Stock::DriveRam,
            _ => Stock::DriveFixed,
        });
    }
    if e.kind == "Network share" {
        return Source::Stock(Stock::Share);
    }
    let ext = Path::new(&e.name).extension().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
    if e.original.is_some() {
        // Recycle Bin items: the type's icon, without opening the recycled data.
        return Source::Type { ext, is_dir: e.is_dir };
    }
    if e.is_dir {
        // Read-only / system folders may be customised (desktop.ini); plain ones share one icon.
        if e.attrs & (fs::ATTR_READONLY | fs::ATTR_SYSTEM) != 0 && !e.content_unavailable() {
            return Source::Item { path: e.path.clone(), mode: ImageMode::Icon, modified: None };
        }
        return Source::Type { ext: String::new(), is_dir: true };
    }
    if PER_ITEM.contains(&ext.as_str()) && !e.content_unavailable() {
        return Source::Item { path: e.path.clone(), mode: ImageMode::Icon, modified: e.modified };
    }
    Source::Type { ext, is_dir: false }
}

/// Icon for a path known only by name and kind (search results): the type's icon, or the
/// item's own for programs and shortcuts.
pub fn path_source(path: &Path, is_dir: bool) -> Source {
    let ext = path.extension().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
    if !is_dir && PER_ITEM.contains(&ext.as_str()) {
        return Source::Item { path: path.to_path_buf(), mode: ImageMode::Icon, modified: None };
    }
    Source::Type { ext: if is_dir { String::new() } else { ext }, is_dir }
}

/// Thumbnail source for a file (cache-only for placeholders so nothing is downloaded).
/// Skips extensions with no registered Windows thumbnail handler so code/binary folders
/// never flood the thumbnail worker pool.
pub fn thumb_source(e: &Entry) -> Option<Source> {
    if e.is_dir || !e.is_real() {
        return None;
    }
    let ext = e.path.extension().map(|x| x.to_string_lossy()).unwrap_or_default();
    if cfg!(windows) && !shell::has_thumbnail_handler(&ext) {
        return None;
    }
    Some(Source::Item { path: e.path.clone(), mode: ImageMode::Thumbnail { cache_only: e.content_unavailable() }, modified: e.modified })
}

/// Icon for a folder path (sidebar, tabs). Network paths use a stock icon so an offline
/// share is never probed.
pub fn folder_source(p: &Path) -> Source {
    if fs::unc_server(p).is_some() {
        return Source::Stock(if p.parent().is_none() { Stock::Share } else { Stock::Folder });
    }
    Source::Item { path: p.to_path_buf(), mode: ImageMode::Icon, modified: None }
}

pub fn drive_source(d: &fs::DriveInfo) -> Source {
    icon_source(&fs::drive_entries(std::slice::from_ref(d))[0])
}

fn fetch(source: &Source, px: u32) -> Option<Bitmap> {
    match source {
        Source::Item { path, mode, .. } => shell::item_image(path, px, *mode),
        Source::Type { ext, is_dir } => {
            let name = if *is_dir { "folder".to_string() } else if ext.is_empty() { "file".to_string() } else { format!("file.{ext}") };
            shell::type_image(&name, *is_dir, px)
        }
        Source::Stock(s) => shell::stock_image(*s, px),
        Source::Special(s) => shell::special_image(*s, px),
    }
}

fn to_image(b: Bitmap) -> Option<Arc<RenderImage>> {
    let buf = image::RgbaImage::from_raw(b.width, b.height, b.bgra)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buf)])))
}

/// Result from a worker: the image, `None` when the shell had none, or `Err` when the
/// request was dropped from a full queue.
type Reply = (Key, Result<Option<Bitmap>, ()>);

pub struct Icons {
    map: HashMap<Key, Slot>,
    /// Running count of `Slot::Ready` entries with `key.px > LARGE_PX` (avoids O(N) scans on idle ticks).
    large_ready: usize,
    clock: u64,
    icons: Arc<Queue>,
    thumbs: Arc<Queue>,
    urgent: Arc<Queue>,
    /// Keys queued on the urgent lane (so repeated renders don't queue them again).
    urgent_keys: std::collections::HashSet<Key>,
    tx: mpsc::Sender<Reply>,
    rx: mpsc::Receiver<Reply>,
    /// Native images disabled (tests / non-Windows).
    pub enabled: bool,
}

impl Icons {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let mk = || Arc::new(Queue { items: Mutex::new(VecDeque::new()), ready: Condvar::new(), closed: AtomicBool::new(false) });
        let (icons, thumbs, urgent) = (mk(), mk(), mk());
        let enabled = cfg!(windows);
        if enabled {
            for (q, n) in [(&icons, 2), (&thumbs, 2), (&urgent, 1)] {
                for _ in 0..n {
                    let (q, tx) = (q.clone(), tx.clone());
                    std::thread::spawn(move || worker(q, tx));
                }
            }
        }
        Self {
            map: HashMap::new(),
            large_ready: 0,
            clock: 0,
            icons,
            thumbs,
            urgent,
            urgent_keys: Default::default(),
            tx,
            rx,
            enabled,
        }
    }

    /// Like [`Icons::get`], but a miss (or a request still waiting in the bulk queue) goes to
    /// the urgent lane, ahead of every folder thumbnail.
    pub fn get_urgent(&mut self, source: Source, px: u32) -> Option<Arc<RenderImage>> {
        if !self.enabled {
            return None;
        }
        self.clock += 1;
        let key = Key { source, px };
        match self.map.get_mut(&key) {
            Some(Slot::Ready(img, used)) => {
                *used = self.clock;
                return Some(img.clone());
            }
            Some(Slot::Failed) => return None,
            _ => {}
        }
        if !self.urgent_keys.insert(key.clone()) {
            return None;
        }
        self.map.entry(key.clone()).or_insert(Slot::Pending);
        let mut items = self.urgent.items.lock().unwrap();
        items.push_back(key);
        while items.len() > MAX_URGENT {
            if let Some(old) = items.pop_front() {
                self.urgent_keys.remove(&old);
                let _ = self.tx.send((old, Err(())));
            }
        }
        self.urgent.ready.notify_one();
        None
    }

    /// The image for `source` at `px` device pixels, if ready; otherwise queues it.
    pub fn get(&mut self, source: Source, px: u32) -> Option<Arc<RenderImage>> {
        if !self.enabled {
            return None;
        }
        self.clock += 1;
        let key = Key { source, px };
        match self.map.get_mut(&key) {
            Some(Slot::Ready(img, used)) => {
                *used = self.clock;
                return Some(img.clone());
            }
            Some(_) => return None,
            None => {}
        }
        let thumb = matches!(key.source, Source::Item { mode: ImageMode::Thumbnail { .. }, .. });
        self.map.insert(key.clone(), Slot::Pending);
        let q = if thumb { &self.thumbs } else { &self.icons };
        let mut items = q.items.lock().unwrap();
        items.push_back(key);
        if items.len() > MAX_QUEUE {
            if let Some(old) = items.pop_front() {
                let _ = self.tx.send((old, Err(())));
            }
        }
        q.ready.notify_one();
        None
    }

    /// True when a thumbnail was looked up and doesn't exist (draw the icon instead).
    pub fn failed(&self, source: &Source, px: u32) -> bool {
        matches!(self.map.get(&Key { source: source.clone(), px }), Some(Slot::Failed))
    }

    /// Applies finished requests. Returns true when something new can be drawn.
    pub fn pump(&mut self, window: &mut Window, cx: &mut App) -> bool {
        let mut changed = false;
        while let Ok((key, reply)) = self.rx.try_recv() {
            changed = true;
            self.urgent_keys.remove(&key);
            match reply {
                Err(()) => {
                    // Dropped from a full queue; it may still be ready (the other lane got it).
                    if matches!(self.map.get(&key), Some(Slot::Pending)) {
                        self.map.remove(&key);
                    }
                }
                // Both lanes may fetch the same key; keep the first result.
                Ok(_) if matches!(self.map.get(&key), Some(Slot::Ready(..))) => {}
                Ok(bmp) => {
                    let slot = bmp.and_then(to_image).map(|i| Slot::Ready(i, self.clock)).unwrap_or(Slot::Failed);
                    let is_large = key.px > LARGE_PX;
                    let now_ready = matches!(slot, Slot::Ready(..));
                    let prev = self.map.insert(key, slot);
                    if is_large {
                        let was_ready = matches!(prev, Some(Slot::Ready(..)));
                        if now_ready && !was_ready {
                            self.large_ready += 1;
                        } else if !now_ready && was_ready {
                            self.large_ready = self.large_ready.saturating_sub(1);
                        }
                    }
                }
            }
        }
        // Preview-sized thumbnails are megabytes each: keep only the few most recently used.
        let large = |k: &Key| k.px > LARGE_PX;
        if changed && self.large_ready > MAX_LARGE {
            let mut ready: Vec<(u64, Key)> = self.map.iter()
                .filter_map(|(k, s)| match s { Slot::Ready(_, used) if large(k) => Some((*used, k.clone())), _ => None })
                .collect();
            ready.sort_by_key(|(used, _)| std::cmp::Reverse(*used));
            for (_, k) in ready.into_iter().skip(MAX_LARGE) {
                if let Some(Slot::Ready(img, _)) = self.map.remove(&k) {
                    self.large_ready = self.large_ready.saturating_sub(1);
                    cx.drop_image(img, Some(window));
                }
            }
        }
        if self.map.len() > MAX_CACHED {
            let mut ready: Vec<(u64, Key)> =
                self.map.iter().filter_map(|(k, s)| if let Slot::Ready(_, used) = s { Some((*used, k.clone())) } else { None }).collect();
            ready.sort_by_key(|(used, _)| *used);
            for (_, k) in ready.into_iter().take(MAX_CACHED / 5) {
                let is_large = large(&k);
                if let Some(Slot::Ready(img, _)) = self.map.remove(&k) {
                    if is_large {
                        self.large_ready = self.large_ready.saturating_sub(1);
                    }
                    cx.drop_image(img, Some(window));
                }
            }
            // Forget failures too so the map can't grow without bound.
            if self.map.len() > MAX_CACHED {
                self.map.retain(|_, s| !matches!(s, Slot::Failed));
            }
        }
        changed
    }

    /// Drops every cached image and its GPU texture, and abandons queued requests (for idle
    /// trimming; anything drawn later is fetched again).
    pub fn clear(&mut self, window: &mut Window, cx: &mut App) {
        for q in [&self.icons, &self.thumbs, &self.urgent] {
            q.items.lock().unwrap().clear();
        }
        self.urgent_keys.clear();
        for (_, slot) in self.map.drain() {
            if let Slot::Ready(img, _) = slot {
                cx.drop_image(img, Some(window));
            }
        }
        self.large_ready = 0;
        self.map.shrink_to_fit();
    }

    /// Forgets thumbnails / item icons under `dir` (after changes there).
    pub fn invalidate_dir(&mut self, dir: &Path) {
        self.map.retain(|k, s| match (&k.source, s) {
            (Source::Item { path, .. }, Slot::Failed) => path.parent() != Some(dir),
            _ => true,
        });
    }
}

impl Drop for Icons {
    fn drop(&mut self) {
        for q in [&self.icons, &self.thumbs, &self.urgent] {
            q.closed.store(true, Ordering::Relaxed);
            q.ready.notify_all();
        }
    }
}

fn worker(q: Arc<Queue>, tx: mpsc::Sender<Reply>) {
    crate::win::com_init_thread();
    loop {
        let key = {
            let mut items = q.items.lock().unwrap();
            loop {
                if q.closed.load(Ordering::Relaxed) {
                    return;
                }
                // Newest first: what's on screen now.
                if let Some(k) = items.pop_back() {
                    break k;
                }
                items = q.ready.wait(items).unwrap();
            }
        };
        let bmp = fetch(&key.source, key.px);
        if tx.send((key, Ok(bmp))).is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, is_dir: bool, attrs: u32) -> Entry {
        Entry {
            name: name.into(),
            path: PathBuf::from(r"C:\x").join(name),
            is_dir,
            size: 0,
            modified: None,
            kind: String::new(),
            hidden: false,
            system: false,
            attrs,
            original: None,
            folder: None,
            drive: None,
        }
    }

    #[test]
    fn sources_avoid_touching_placeholders_and_share_type_icons() {
        assert_eq!(icon_source(&entry("a.txt", false, 0)), Source::Type { ext: "txt".into(), is_dir: false });
        assert_eq!(icon_source(&entry("b.TXT", false, 0)), icon_source(&entry("a.txt", false, 0)), "one cache entry per type");
        assert!(matches!(icon_source(&entry("app.exe", false, 0)), Source::Item { .. }), "exe icons come from the file");
        // A cloud placeholder .exe isn't opened just to draw its icon.
        assert!(matches!(icon_source(&entry("app.exe", false, fs::ATTR_RECALL_ON_DATA_ACCESS)), Source::Type { .. }));
        assert_eq!(icon_source(&entry("plain", true, 0)), Source::Type { ext: String::new(), is_dir: true });
        assert!(matches!(icon_source(&entry("custom", true, fs::ATTR_READONLY)), Source::Item { .. }));
        assert!(matches!(thumb_source(&entry("p.jpg", false, fs::ATTR_OFFLINE)), Some(Source::Item { mode: ImageMode::Thumbnail { cache_only: true }, .. })));
        assert!(thumb_source(&entry("d", true, 0)).is_none());
        assert_eq!(folder_source(Path::new(r"\\nas\share\x")), Source::Stock(Stock::Folder), "no probing of network folders");
        assert_eq!(bucket(16.0), 16);
        assert_eq!(bucket(24.5), 32);
        assert_eq!(bucket(1000.0), 256);
        assert!(is_shortcut("Thing.LNK"));
    }

    #[cfg(windows)]
    #[test]
    fn thumb_source_checks_registered_thumbnail_handlers() {
        assert!(thumb_source(&entry("photo.jpg", false, 0)).is_some());
        assert!(thumb_source(&entry("song.mp3", false, 0)).is_some());
        assert!(thumb_source(&entry("nope.folio_no_such_ext_xyz", false, 0)).is_none());
        assert!(thumb_source(&entry("no_extension", false, 0)).is_none());
    }
}
