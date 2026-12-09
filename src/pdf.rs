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

/// Upper bound on an encoded rendered-page buffer so a corrupt/huge stream can't OOM.
const MAX_STREAM_BYTES: u64 = 256 * 1024 * 1024;

/// Decodes a Windows BMP rendered by `Windows.Data.Pdf` directly into top-down BGRA bytes
/// with opaque alpha (255), avoiding PNG compression/decompression and R/B swapping.
fn decode_bmp_to_bgra(bmp: &[u8]) -> Result<image::RgbaImage, String> {
    if bmp.len() < 54 || &bmp[0..2] != b"BM" {
        return Err("Invalid BMP header.".into());
    }
    let u16_le = |off: usize| u16::from_le_bytes([bmp[off], bmp[off + 1]]);
    let u32_le = |off: usize| u32::from_le_bytes([bmp[off], bmp[off + 1], bmp[off + 2], bmp[off + 3]]);
    let i32_le = |off: usize| i32::from_le_bytes([bmp[off], bmp[off + 1], bmp[off + 2], bmp[off + 3]]);

    let data_offset = u32_le(10) as usize;
    let header_size = u32_le(14) as usize;
    let raw_w = i32_le(18);
    let raw_h = i32_le(22);
    let bpp = u16_le(28);
    let compression = u32_le(30);

    if header_size < 40 || raw_w <= 0 || raw_h == 0 || data_offset < 14 + header_size || data_offset > bmp.len() {
        return Err("Unsupported BMP dimensions.".into());
    }
    let width = raw_w as u32;
    let top_down = raw_h < 0;
    let height = raw_h.unsigned_abs();
    let dst_row_bytes = (width as usize).checked_mul(4).ok_or_else(|| "BMP row overflow.".to_string())?;
    let total_bytes = dst_row_bytes.checked_mul(height as usize).ok_or_else(|| "BMP size overflow.".to_string())?;

    // BI_RGB (0) for 24/32bpp, or BI_BITFIELDS (3) for 32bpp standard BGRA masks
    // (V3 40-byte header with trailing masks at 54..66, or V4/V5 header_size >= 52).
    let standard_bgra_bitfields = compression == 3 && bpp == 32 && bmp.len() >= 66 && {
        let (r, g, b) = (u32_le(54), u32_le(58), u32_le(62));
        r == 0x00FF_0000 && g == 0x0000_FF00 && b == 0x0000_00FF
    };

    if (compression == 0 && (bpp == 32 || bpp == 24)) || standard_bgra_bitfields {
        let src_bytes_per_px = (bpp / 8) as usize;
        let src_row_stride = ((width as usize).checked_mul(src_bytes_per_px).ok_or_else(|| "BMP stride overflow.".to_string())? + 3) & !3;
        let needed = src_row_stride.checked_mul(height as usize).and_then(|n| data_offset.checked_add(n)).ok_or_else(|| "BMP data overflow.".to_string())?;
        if needed > bmp.len() {
            return Err("Truncated BMP pixel data.".into());
        }
        let mut out = vec![0u8; total_bytes];
        for y in 0..height as usize {
            let src_y = if top_down { y } else { (height as usize) - 1 - y };
            let src_row = &bmp[data_offset + src_y * src_row_stride..data_offset + src_y * src_row_stride + (width as usize) * src_bytes_per_px];
            let dst_row = &mut out[y * dst_row_bytes..(y + 1) * dst_row_bytes];
            if bpp == 32 {
                dst_row.copy_from_slice(src_row);
                // 32bpp BI_RGB BMPs often leave the 4th byte as 0; PDF pages are opaque on white.
                for px in dst_row.chunks_exact_mut(4) {
                    px[3] = 255;
                }
            } else {
                for (src, dst) in src_row.chunks_exact(3).zip(dst_row.chunks_exact_mut(4)) {
                    dst[0] = src[0];
                    dst[1] = src[1];
                    dst[2] = src[2];
                    dst[3] = 255;
                }
            }
        }
        return image::RgbaImage::from_raw(width, height, out).ok_or_else(|| "Invalid BMP buffer.".into());
    }

    // Fallback for uncommon BMP encodings.
    let mut image = image::load_from_memory_with_format(bmp, image::ImageFormat::Bmp).map_err(|e| e.to_string())?.into_rgba8();
    for pixel in image.chunks_exact_mut(4) {
        pixel.swap(0, 2);
        pixel[3] = 255;
    }
    Ok(image)
}

#[cfg(windows)]
mod native {
    use std::path::Path;

    use gpui_kit::RenderImage;
    use windows::Data::Pdf::{PdfDocument, PdfPageRenderOptions};
    use windows::Storage::StorageFile;
    use windows::Storage::Streams::{DataReader, InMemoryRandomAccessStream};
    use windows::Win32::Graphics::Imaging::CLSID_WICBmpEncoder;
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
            options.SetBitmapEncoderId(CLSID_WICBmpEncoder)?;
            page.RenderWithOptionsToStreamAsync(&stream, &options)?.join()?;
            let raw_size = stream.Size()?;
            if raw_size > super::MAX_STREAM_BYTES {
                return Err(windows::core::Error::from(windows::Win32::Foundation::E_OUTOFMEMORY));
            }
            let size = raw_size as u32;
            let reader = DataReader::CreateDataReader(&stream.GetInputStreamAt(0)?)?;
            reader.LoadAsync(size)?.join()?;
            let mut bmp = vec![0u8; size as usize];
            reader.ReadBytes(&mut bmp)?;
            Ok(bmp)
        };
        let bmp = run().map_err(|e| e.message().to_string())?;
        let image = super::decode_bmp_to_bgra(&bmp)?;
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

    #[test]
    fn decodes_bmp_bottom_up_top_down_and_24bpp() {
        let make_bmp = |w: i32, h: i32, bpp: u16, pixels: &[u8]| {
            let mut out = vec![0u8; 54];
            out[0..2].copy_from_slice(b"BM");
            out[10..14].copy_from_slice(&54u32.to_le_bytes());
            out[14..18].copy_from_slice(&40u32.to_le_bytes());
            out[18..22].copy_from_slice(&w.to_le_bytes());
            out[22..26].copy_from_slice(&h.to_le_bytes());
            out[26..28].copy_from_slice(&1u16.to_le_bytes());
            out[28..30].copy_from_slice(&bpp.to_le_bytes());
            out.extend_from_slice(pixels);
            out
        };
        // 1x2 bottom-up 32bpp BI_RGB with alpha=0 (row 0 in file is bottom pixel, row 1 is top pixel)
        let bmp32 = make_bmp(1, 2, 32, &[10, 20, 30, 0, 40, 50, 60, 0]);
        let img = decode_bmp_to_bgra(&bmp32).unwrap();
        assert_eq!(img.dimensions(), (1, 2));
        assert_eq!(img.as_raw(), &[40, 50, 60, 255, 10, 20, 30, 255]);

        // 1x2 top-down 32bpp
        let bmp32_td = make_bmp(1, -2, 32, &[40, 50, 60, 0, 10, 20, 30, 0]);
        let img_td = decode_bmp_to_bgra(&bmp32_td).unwrap();
        assert_eq!(img_td.as_raw(), &[40, 50, 60, 255, 10, 20, 30, 255]);

        // 1x2 bottom-up 24bpp (each 3-byte row padded to 4 bytes)
        let bmp24 = make_bmp(1, 2, 24, &[1, 2, 3, 0, 4, 5, 6, 0]);
        let img24 = decode_bmp_to_bgra(&bmp24).unwrap();
        assert_eq!(img24.as_raw(), &[4, 5, 6, 255, 1, 2, 3, 255]);

        // V3 40-byte BI_BITFIELDS header with BGRA masks at 54..66
        let mut bmp_bf = vec![0u8; 66];
        bmp_bf[0..2].copy_from_slice(b"BM");
        bmp_bf[10..14].copy_from_slice(&66u32.to_le_bytes());
        bmp_bf[14..18].copy_from_slice(&40u32.to_le_bytes());
        bmp_bf[18..22].copy_from_slice(&1i32.to_le_bytes());
        bmp_bf[22..26].copy_from_slice(&1i32.to_le_bytes());
        bmp_bf[26..28].copy_from_slice(&1u16.to_le_bytes());
        bmp_bf[28..30].copy_from_slice(&32u16.to_le_bytes());
        bmp_bf[30..34].copy_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
        bmp_bf[54..58].copy_from_slice(&0x00FF_0000u32.to_le_bytes());
        bmp_bf[58..62].copy_from_slice(&0x0000_FF00u32.to_le_bytes());
        bmp_bf[62..66].copy_from_slice(&0x0000_00FFu32.to_le_bytes());
        bmp_bf.extend_from_slice(&[200, 100, 50, 0]);
        let img_bf = decode_bmp_to_bgra(&bmp_bf).unwrap();
        assert_eq!(img_bf.as_raw(), &[200, 100, 50, 255]);

        // Invalid/truncated and overlapping data_offset
        assert!(decode_bmp_to_bgra(b"not a bmp").is_err());
        assert!(decode_bmp_to_bgra(&bmp32[..56]).is_err());
        let mut bad_off = bmp32.clone();
        bad_off[10..14].copy_from_slice(&20u32.to_le_bytes());
        assert!(decode_bmp_to_bgra(&bad_off).is_err());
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
        let path = std::env::temp_dir().join(format!("folio-pdf-{}.pdf", std::process::id()));
        tiny_pdf(&path);
        let doc = native::open(&path).unwrap();
        assert_eq!(native::page_count(&doc), 1);
        let (w, h) = native::page_size(&doc, 0);
        assert!((w - 266.7).abs() < 1.0 && (h - 133.3).abs() < 1.0, "{w} x {h}");
        let image = native::render(&doc, 0, 400).unwrap();
        let size = image.size(0);
        assert_eq!((size.width.0, size.height.0), (400, 200));
        // Center of the 200x100 page is inside the solid blue rectangle (0 0 1 rg):
        // BGRA must have high B, low G/R, and opaque alpha (255).
        let bytes = image.as_bytes(0).unwrap();
        let center = (100 * 400 + 200) * 4;
        let [b, g, r, a] = [bytes[center], bytes[center + 1], bytes[center + 2], bytes[center + 3]];
        assert!(b > 200 && g < 50 && r < 50 && a == 255, "expected opaque blue BGRA, got [{b}, {g}, {r}, {a}]");
        // Corner (5, 5) is outside the rectangle: opaque white.
        let corner = (5 * 400 + 5) * 4;
        assert_eq!(&bytes[corner..corner + 4], &[255, 255, 255, 255]);
        drop(doc);
        let _ = std::fs::remove_file(&path);
        let bad = std::env::temp_dir().join(format!("folio-pdf-bad-{}.pdf", std::process::id()));
        std::fs::write(&bad, b"%PDF-1.4 broken").unwrap();
        assert!(native::open(&bad).is_err());
        let _ = std::fs::remove_file(&bad);
    }
}
