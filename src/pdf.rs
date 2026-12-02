//! PDF viewing through Windows' own PDF engine (Windows.Data.Pdf, part of Windows 10/11).
//!
//! Each opened PDF gets one worker thread that opens the document and renders pages on
//! request; the UI never waits on it. The UI asks for the pages it shows (plus neighbours) at
//! a width rounded up to 128 physical pixels, so resizing doesn't re-render on every pixel,
//! and only the newest request set is worked on. Pages further than [`KEEP_RADIUS`] from the
//! visible ones have their textures released.
//!
//! Adapted from RustyFiles / DirectLook (`rf-win/look/pdf.rs`, `look/viewers/pdf.rs`), MIT
//! License, Copyright (c) 2026 Özer Güzel; see `THIRD_PARTY_NOTICES.md`.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};

use gpui_kit::{App, RenderImage, Window};

/// Render widths are rounded up to a multiple of this (physical pixels).
pub const WIDTH_STEP: u32 = 128;
/// Widest page rendered (physical pixels).
pub const MAX_WIDTH: u32 = 4096;
/// Rendered pages kept on each side of the visible ones; farther ones are released.
pub const KEEP_RADIUS: usize = 6;

#[derive(Debug)]
pub struct PdfInfo {
    /// Page sizes in DIPs (1/96 inch), as displayed (rotation applied).
    pub pages: Vec<(f32, f32)>,
}

pub enum Reply {
    Opened(Arc<PdfInfo>),
    Failed(String),
    Page { page: u32, width: u32, image: Option<Arc<RenderImage>> },
}

/// The render width for a page shown `width_px` physical pixels wide.
pub fn quantize(width_px: f32) -> u32 {
    let steps = (width_px.max(1.0) / WIDTH_STEP as f32).ceil() as u32;
    (steps * WIDTH_STEP).clamp(WIDTH_STEP, MAX_WIDTH)
}

/// Pages whose textures may stay: the visible range widened by [`KEEP_RADIUS`].
pub fn keep_range(visible: (usize, usize), count: usize) -> (usize, usize) {
    (visible.0.saturating_sub(KEEP_RADIUS), (visible.1 + KEEP_RADIUS).min(count.saturating_sub(1)))
}

/// UI-side state for one open PDF.
pub struct PdfView {
    pub key: u64,
    requests: mpsc::Sender<Vec<(u32, u32)>>,
    pages: HashMap<u32, (u32, Arc<RenderImage>)>,
    pending: RefCell<HashSet<(u32, u32)>>,
    failed: HashSet<(u32, u32)>,
    /// First and last page drawn in the latest frame.
    pub visible: Cell<Option<(usize, usize)>>,
}

impl PdfView {
    /// Starts the worker for `path`. `send` delivers replies to the UI.
    pub fn open(key: u64, path: PathBuf, cancel: Arc<AtomicBool>, send: impl Fn(Reply) + Send + 'static) -> Self {
        let (requests, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("pdf".into())
            .spawn(move || worker(path, rx, cancel, send))
            .ok();
        Self { key, requests, pages: HashMap::new(), pending: RefCell::default(), failed: HashSet::new(), visible: Cell::new(None) }
    }

    /// The best texture for `page` so far (possibly at another width while a new one renders).
    pub fn image(&self, page: usize) -> Option<Arc<RenderImage>> {
        self.pages.get(&(page as u32)).map(|(_, image)| image.clone())
    }

    /// Asks for `pages` at `width`; already rendered, failed or queued ones are skipped. The
    /// worker drops older request sets, so scrolling past pages doesn't queue work.
    pub fn want(&self, pages: impl Iterator<Item = usize>, width: u32) {
        let wanted: Vec<(u32, u32)> = pages
            .map(|p| (p as u32, width))
            .filter(|(p, w)| self.pages.get(p).is_none_or(|(have, _)| have != w) && !self.failed.contains(&(*p, *w)))
            .collect();
        let mut pending = self.pending.borrow_mut();
        if wanted.is_empty() || wanted.iter().all(|w| pending.contains(w)) {
            return;
        }
        *pending = wanted.iter().copied().collect();
        let _ = self.requests.send(wanted);
    }

    pub fn page_rendered(&mut self, page: u32, width: u32, image: Option<Arc<RenderImage>>, window: &mut Window, cx: &mut App) {
        self.pending.borrow_mut().remove(&(page, width));
        match image {
            Some(image) => {
                if let Some((_, old)) = self.pages.insert(page, (width, image)) {
                    cx.drop_image(old, Some(window));
                }
            }
            None => {
                self.failed.insert((page, width));
            }
        }
    }

    /// Releases textures of pages far from the visible ones.
    pub fn evict(&mut self, count: usize, window: &mut Window, cx: &mut App) {
        let Some(visible) = self.visible.get() else { return };
        let (lo, hi) = keep_range(visible, count);
        let far: Vec<u32> = self.pages.keys().copied().filter(|&p| (p as usize) < lo || (p as usize) > hi).collect();
        for page in far {
            if let Some((_, image)) = self.pages.remove(&page) {
                cx.drop_image(image, Some(window));
            }
        }
    }

    /// Releases every texture (the PDF is no longer shown).
    pub fn release(&mut self, window: &mut Window, cx: &mut App) {
        for (_, (_, image)) in self.pages.drain() {
            cx.drop_image(image, Some(window));
        }
    }
}

fn worker(path: PathBuf, rx: mpsc::Receiver<Vec<(u32, u32)>>, cancel: Arc<AtomicBool>, send: impl Fn(Reply)) {
    let doc = match native::open(&path) {
        Ok(doc) => doc,
        Err(message) => {
            if !cancel.load(Ordering::Relaxed) {
                send(Reply::Failed(message));
            }
            return;
        }
    };
    let info = Arc::new(PdfInfo { pages: (0..native::page_count(&doc)).map(|i| native::page_size(&doc, i)).collect() });
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    send(Reply::Opened(info));
    let mut queue = std::collections::VecDeque::new();
    loop {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let next = if queue.is_empty() { rx.recv_timeout(std::time::Duration::from_millis(250)).map_err(|e| matches!(e, mpsc::RecvTimeoutError::Disconnected)) } else { rx.try_recv().map_err(|e| matches!(e, mpsc::TryRecvError::Disconnected)) };
        match next {
            Ok(set) => {
                // Only the newest request set matters.
                queue = set.into();
                while let Ok(set) = rx.try_recv() {
                    queue = set.into();
                }
            }
            Err(true) => return,
            Err(false) => {}
        }
        let Some((page, width)) = queue.pop_front() else { continue };
        let image = native::render(&doc, page, width).ok().map(|bgra| Arc::new(bgra));
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        send(Reply::Page { page, width, image });
    }
}

#[cfg(windows)]
mod native {
    use std::path::Path;

    use gpui_kit::RenderImage;
    use windows::Data::Pdf::{PdfDocument, PdfPageRenderOptions};
    use windows::Storage::StorageFile;
    use windows::Storage::Streams::{DataReader, InMemoryRandomAccessStream};
    use windows::core::HSTRING;

    pub fn open(path: &Path) -> Result<PdfDocument, String> {
        crate::win::com_init_thread();
        let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(path.as_os_str()))
            .and_then(|op| op.join())
            .map_err(|e| format!("Can't open this PDF: {}", e.message()))?;
        match PdfDocument::LoadFromFileAsync(&file).and_then(|op| op.join()) {
            Ok(doc) => Ok(doc),
            // ERROR_WRONG_PASSWORD
            Err(e) if e.code().0 as u32 == 0x8007_052B => Err("This PDF is protected with a password.".into()),
            Err(_) => Err("This file can't be read as a PDF.".into()),
        }
    }

    pub fn page_count(doc: &PdfDocument) -> u32 {
        doc.PageCount().unwrap_or(0)
    }

    pub fn page_size(doc: &PdfDocument, index: u32) -> (f32, f32) {
        doc.GetPage(index).and_then(|p| p.Size()).map(|s| (s.Width.max(1.0), s.Height.max(1.0))).unwrap_or((816.0, 1056.0))
    }

    /// Page `index` rendered `width` pixels wide (on white), as a BGRA texture.
    pub fn render(doc: &PdfDocument, index: u32, width: u32) -> Result<RenderImage, String> {
        let run = || -> windows::core::Result<Vec<u8>> {
            let page = doc.GetPage(index)?;
            let stream = InMemoryRandomAccessStream::new()?;
            let options = PdfPageRenderOptions::new()?;
            options.SetDestinationWidth(width.clamp(16, super::MAX_WIDTH))?;
            page.RenderWithOptionsToStreamAsync(&stream, &options)?.join()?;
            let size = u32::try_from(stream.Size()?).unwrap_or(u32::MAX);
            let reader = DataReader::CreateDataReader(&stream.GetInputStreamAt(0)?)?;
            reader.LoadAsync(size)?.join()?;
            let mut png = vec![0u8; size as usize];
            reader.ReadBytes(&mut png)?;
            Ok(png)
        };
        let png = run().map_err(|e| e.message().to_string())?;
        let mut image = image::load_from_memory_with_format(&png, image::ImageFormat::Png).map_err(|e| e.to_string())?.into_rgba8();
        for pixel in image.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        Ok(RenderImage::new(vec![image::Frame::new(image)]))
    }
}

#[cfg(not(windows))]
mod native {
    use std::path::Path;

    use gpui_kit::RenderImage;

    pub struct Doc;
    pub fn open(_: &Path) -> Result<Doc, String> {
        Err("PDF preview requires Windows.".into())
    }
    pub fn page_count(_: &Doc) -> u32 {
        0
    }
    pub fn page_size(_: &Doc, _: u32) -> (f32, f32) {
        (816.0, 1056.0)
    }
    pub fn render(_: &Doc, _: u32, _: u32) -> Result<RenderImage, String> {
        Err(String::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widths_round_up_to_steps() {
        assert_eq!(quantize(1.0), 128);
        assert_eq!(quantize(128.0), 128);
        assert_eq!(quantize(129.0), 256);
        assert_eq!(quantize(100_000.0), MAX_WIDTH);
    }

    #[test]
    fn keeps_a_radius_around_visible_pages() {
        assert_eq!(keep_range((0, 1), 100), (0, 7));
        assert_eq!(keep_range((50, 52), 100), (44, 58));
        assert_eq!(keep_range((98, 99), 100), (92, 99));
    }

    /// A one-page 200 × 100 pt PDF with a blue rectangle.
    #[cfg(windows)]
    fn tiny_pdf(path: &std::path::Path) {
        let content = "0 0 1 rg 20 20 160 60 re f";
        let objs = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Contents 4 0 R >>".to_string(),
            format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
        ];
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, o) in objs.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{o}\nendobj\n", i + 1).as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
        for o in offsets {
            out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objs.len() + 1).as_bytes());
        std::fs::write(path, out).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn opens_and_renders_with_windows_pdf() {
        let path = std::env::temp_dir().join(format!("ferrule-pdf-{}.pdf", std::process::id()));
        tiny_pdf(&path);
        let doc = native::open(&path).unwrap();
        assert_eq!(native::page_count(&doc), 1);
        let (w, h) = native::page_size(&doc, 0);
        assert!((w - 266.7).abs() < 1.0 && (h - 133.3).abs() < 1.0, "{w} x {h}");
        let image = native::render(&doc, 0, 400).unwrap();
        let size = image.size(0);
        assert_eq!((size.width.0, size.height.0), (400, 200));
        drop(doc);
        let _ = std::fs::remove_file(&path);
        let bad = std::env::temp_dir().join(format!("ferrule-pdf-bad-{}.pdf", std::process::id()));
        std::fs::write(&bad, b"%PDF-1.4 broken").unwrap();
        assert!(native::open(&bad).is_err());
        let _ = std::fs::remove_file(&bad);
    }
}
