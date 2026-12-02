//! Worker-side preview helpers: content sniffing, text decoding, CSV / hex models, image zoom
//! math and opt-in timing traces. Nothing here touches the UI thread or reads files by itself
//! except through the bounded readers the preview worker passes in.
//!
//! The probe table, the zoom math and the urgent thumbnail lane (in `icons.rs`) are adapted
//! from RustyFiles / DirectLook (MIT License, Copyright (c) 2026 Özer Güzel); see
//! `THIRD_PARTY_NOTICES.md`.

use std::sync::OnceLock;
use std::time::Instant;

// ---- tracing ----------------------------------------------------------------------------------

fn trace_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("FERRULE_TRACE").is_some())
}

/// Opt-in timing for one preview (`FERRULE_TRACE=1`): open → thumbnail → first content →
/// detail. Prints to stderr; costs nothing when disabled.
#[derive(Clone)]
pub struct Trace {
    start: Instant,
    label: std::sync::Arc<str>,
}

impl Trace {
    pub fn new(label: &str) -> Self {
        let trace = Self { start: Instant::now(), label: label.into() };
        trace.mark("open");
        trace
    }

    pub fn mark(&self, stage: &str) {
        if trace_enabled() {
            eprintln!("[peek-trace] {:>8.1} ms  {stage:<22} {}", self.start.elapsed().as_secs_f64() * 1000.0, self.label);
        }
    }
}

// ---- content sniffing -------------------------------------------------------------------------

/// Bytes read from the start of a file to decide how to show it.
pub const SNIFF_BYTES: usize = 8 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sniffed {
    Pdf,
    Image,
    /// MPEG transport stream (`.ts`/`.m2ts` video, not TypeScript).
    MpegTs,
    Text(Encoding),
    Binary,
}

struct Probe {
    matches: fn(&[u8]) -> bool,
    kind: Sniffed,
}

fn is_pdf(b: &[u8]) -> bool {
    // The header may follow a little junk (some generators prepend bytes).
    b[..b.len().min(1024)].windows(5).any(|w| w == b"%PDF-")
}

fn is_mpeg_ts(b: &[u8]) -> bool {
    // Three packet sync bytes, 188 bytes apart.
    b.len() > 376 && b[0] == 0x47 && b[188] == 0x47 && b[376] == 0x47
}

fn is_raster(b: &[u8]) -> bool {
    b.starts_with(b"\x89PNG\r\n\x1a\n")
        || b.starts_with(&[0xFF, 0xD8, 0xFF])
        || b.starts_with(b"GIF87a")
        || b.starts_with(b"GIF89a")
        || (b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP")
        || b.starts_with(b"II*\0")
        || b.starts_with(b"MM\0*")
        || (b.starts_with(b"BM") && b.len() >= 26 && b[14] >= 12 && b[15..18] == [0, 0, 0])
}

/// Ordered, static dispatch: the first match wins. Text / binary is the fallback.
static PROBES: &[Probe] = &[
    Probe { matches: is_pdf, kind: Sniffed::Pdf },
    Probe { matches: is_raster, kind: Sniffed::Image },
    Probe { matches: is_mpeg_ts, kind: Sniffed::MpegTs },
];

/// What the first bytes of a file look like.
pub fn sniff(head: &[u8]) -> Sniffed {
    PROBES
        .iter()
        .find(|p| (p.matches)(head))
        .map(|p| p.kind)
        .unwrap_or_else(|| detect_encoding(head).map_or(Sniffed::Binary, Sniffed::Text))
}

// ---- text encodings ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    Utf8 { bom: bool },
    Utf16Le { bom: bool },
    Utf16Be { bom: bool },
    /// The system ANSI code page (Windows-1252 off Windows).
    Legacy,
}

impl Encoding {
    pub fn label(self) -> &'static str {
        match self {
            Encoding::Utf8 { bom: false } => "UTF-8",
            Encoding::Utf8 { bom: true } => "UTF-8 with BOM",
            Encoding::Utf16Le { bom: true } => "UTF-16 LE",
            Encoding::Utf16Le { bom: false } => "UTF-16 LE (no BOM)",
            Encoding::Utf16Be { bom: true } => "UTF-16 BE",
            Encoding::Utf16Be { bom: false } => "UTF-16 BE (no BOM)",
            Encoding::Legacy => "ANSI",
        }
    }
}

/// Guesses the encoding of a text sample; `None` means it looks binary.
pub fn detect_encoding(head: &[u8]) -> Option<Encoding> {
    if head.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return Some(Encoding::Utf8 { bom: true });
    }
    if head.starts_with(&[0xFF, 0xFE]) {
        return Some(Encoding::Utf16Le { bom: true });
    }
    if head.starts_with(&[0xFE, 0xFF]) {
        return Some(Encoding::Utf16Be { bom: true });
    }
    if head.is_empty() {
        return Some(Encoding::Utf8 { bom: false });
    }
    // BOM-less UTF-16: mostly-ASCII text has a zero in every other byte.
    let pairs = head.len() / 2;
    if pairs >= 2 {
        let even = head.iter().step_by(2).take(pairs).filter(|&&b| b == 0).count();
        let odd = head.iter().skip(1).step_by(2).take(pairs).filter(|&&b| b == 0).count();
        if odd * 10 >= pairs * 4 && even * 20 <= pairs {
            return Some(Encoding::Utf16Le { bom: false });
        }
        if even * 10 >= pairs * 4 && odd * 20 <= pairs {
            return Some(Encoding::Utf16Be { bom: false });
        }
    }
    if head.contains(&0) {
        return None;
    }
    let controls = head.iter().filter(|&&b| b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r' | 0x0C | 0x1B)).count();
    if controls * 100 > head.len() {
        return None;
    }
    match std::str::from_utf8(head) {
        Ok(_) => Some(Encoding::Utf8 { bom: false }),
        // Cut mid-character at the end of the sample: still UTF-8.
        Err(e) if e.error_len().is_none() => Some(Encoding::Utf8 { bom: false }),
        Err(_) => Some(Encoding::Legacy),
    }
}

fn decode_utf16(bytes: &[u8], big_endian: bool) -> String {
    let units = bytes.chunks_exact(2).map(|c| if big_endian { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_le_bytes([c[0], c[1]]) });
    char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)).collect()
}

/// Windows-1252, the common Western legacy code page.
pub fn decode_cp1252(bytes: &[u8]) -> String {
    const HIGH: [u16; 32] = [
        0x20AC, 0xFFFD, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0xFFFD, 0x017D, 0xFFFD,
        0xFFFD, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0xFFFD, 0x017E, 0x0178,
    ];
    bytes
        .iter()
        .map(|&b| match b {
            0x80..=0x9F => char::from_u32(u32::from(HIGH[usize::from(b - 0x80)])).unwrap_or(char::REPLACEMENT_CHARACTER),
            _ => char::from(b),
        })
        .collect()
}

#[cfg(windows)]
fn decode_ansi(bytes: &[u8]) -> String {
    use windows::Win32::Globalization::{CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS, MultiByteToWideChar};
    if bytes.is_empty() || bytes.len() > i32::MAX as usize {
        return decode_cp1252(bytes);
    }
    unsafe {
        let n = MultiByteToWideChar(CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), bytes, None);
        if n <= 0 {
            return decode_cp1252(bytes);
        }
        let mut wide = vec![0u16; n as usize];
        let n = MultiByteToWideChar(CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), bytes, Some(&mut wide));
        wide.truncate(n.max(0) as usize);
        String::from_utf16_lossy(&wide)
    }
}

#[cfg(not(windows))]
fn decode_ansi(bytes: &[u8]) -> String {
    decode_cp1252(bytes)
}

/// Decodes `bytes` (BOM included, if any). A trailing partial character becomes U+FFFD.
pub fn decode(bytes: &[u8], encoding: Encoding) -> String {
    match encoding {
        Encoding::Utf8 { bom } => String::from_utf8_lossy(&bytes[if bom && bytes.len() >= 3 { 3 } else { 0 }..]).into_owned(),
        Encoding::Utf16Le { bom } => decode_utf16(&bytes[if bom && bytes.len() >= 2 { 2 } else { 0 }..], false),
        Encoding::Utf16Be { bom } => decode_utf16(&bytes[if bom && bytes.len() >= 2 { 2 } else { 0 }..], true),
        Encoding::Legacy => decode_ansi(bytes),
    }
}

/// Cuts `bytes` back to a whole character for `encoding` (when a read stopped mid-file).
pub fn trim_partial(bytes: &mut Vec<u8>, encoding: Encoding) {
    match encoding {
        Encoding::Utf8 { .. } => {
            if let Err(e) = std::str::from_utf8(bytes) {
                if e.error_len().is_none() {
                    bytes.truncate(e.valid_up_to());
                }
            }
        }
        Encoding::Utf16Le { .. } | Encoding::Utf16Be { .. } => {
            bytes.truncate(bytes.len() & !1);
            // Don't end on a lone high surrogate.
            if bytes.len() >= 2 {
                let n = bytes.len();
                let unit = if matches!(encoding, Encoding::Utf16Le { .. }) { u16::from_le_bytes([bytes[n - 2], bytes[n - 1]]) } else { u16::from_be_bytes([bytes[n - 2], bytes[n - 1]]) };
                if (0xD800..0xDC00).contains(&unit) {
                    bytes.truncate(n - 2);
                }
            }
        }
        Encoding::Legacy => {}
    }
}

// ---- text documents ---------------------------------------------------------------------------

/// Bytes of a text file loaded for viewing (lines are indexed and rendered virtually).
pub const TEXT_VIEW_MAX: usize = 8 * 1024 * 1024;
/// Bytes shown first, so large files appear at once while the rest loads.
pub const TEXT_FIRST_CHUNK: usize = 256 * 1024;
/// Longest line drawn; the rest of a line is cut (minified files).
pub const LINE_DRAW_MAX: usize = 4000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextFlavor {
    Plain,
    Markdown,
}

/// Decoded text with a line index for virtual rendering.
pub struct TextDoc {
    pub text: String,
    starts: Vec<u32>,
    pub encoding: Encoding,
    /// Not the whole file (size limit, or more is still loading).
    pub truncated: bool,
    pub loading_more: bool,
    pub flavor: TextFlavor,
}

impl std::fmt::Debug for TextDoc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TextDoc").field("lines", &self.starts.len()).field("encoding", &self.encoding).finish()
    }
}

impl TextDoc {
    pub fn new(text: String, encoding: Encoding, truncated: bool, loading_more: bool, flavor: TextFlavor) -> Self {
        let mut starts = vec![0u32];
        starts.extend(text.match_indices('\n').map(|(i, _)| (i + 1) as u32));
        if starts.len() > 1 && *starts.last().unwrap() as usize == text.len() {
            starts.pop();
        }
        Self { text, starts, encoding, truncated, loading_more, flavor }
    }

    pub fn line_count(&self) -> usize {
        self.starts.len()
    }

    /// Line `i` without its line break, cut to [`LINE_DRAW_MAX`] characters.
    pub fn line(&self, i: usize) -> &str {
        let Some(&start) = self.starts.get(i) else { return "" };
        let end = self.starts.get(i + 1).map_or(self.text.len(), |&e| e as usize);
        let line = self.text[start as usize..end].trim_end_matches(['\n', '\r']);
        match line.char_indices().nth(LINE_DRAW_MAX) {
            Some((cut, _)) => &line[..cut],
            None => line,
        }
    }
}

// ---- CSV / TSV --------------------------------------------------------------------------------

pub const TABLE_ROWS_MAX: usize = 5000;
pub const TABLE_COLS_MAX: usize = 64;
pub const TABLE_CELL_MAX: usize = 200;

#[derive(Debug)]
pub struct Table {
    pub rows: Vec<Vec<String>>,
    pub columns: usize,
    pub truncated: bool,
}

/// Parses delimited text (RFC 4180 quoting), bounded in rows, columns and cell length.
pub fn parse_table(text: &str, delimiter: char, truncated_input: bool) -> Table {
    let mut rows = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut cell = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    let mut cut = truncated_input;
    let push_cell = |row: &mut Vec<String>, cell: &mut String| {
        if row.len() < TABLE_COLS_MAX {
            let mut c = std::mem::take(cell);
            if let Some((i, _)) = c.char_indices().nth(TABLE_CELL_MAX) {
                c.truncate(i);
                c.push('…');
            }
            row.push(c);
        } else {
            cell.clear();
        }
    };
    while let Some(ch) = chars.next() {
        if quoted {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cell.push('"');
                } else {
                    quoted = false;
                }
            } else if cell.len() < TABLE_CELL_MAX * 4 {
                cell.push(ch);
            }
            continue;
        }
        match ch {
            '"' if cell.is_empty() => quoted = true,
            c if c == delimiter => push_cell(&mut row, &mut cell),
            '\r' => {}
            '\n' => {
                push_cell(&mut row, &mut cell);
                rows.push(std::mem::take(&mut row));
                if rows.len() >= TABLE_ROWS_MAX {
                    cut |= chars.peek().is_some();
                    break;
                }
            }
            c if cell.len() < TABLE_CELL_MAX * 4 => cell.push(c),
            _ => {}
        }
    }
    if !cell.is_empty() || !row.is_empty() {
        push_cell(&mut row, &mut cell);
        rows.push(row);
    }
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    Table { rows, columns, truncated: cut }
}

// ---- hex --------------------------------------------------------------------------------------

/// Bytes shown by the hex fallback for files with no other preview.
pub const HEX_MAX: usize = 64 * 1024;

/// One hex-dump line: offset, 16 bytes in hex, and their printable ASCII.
pub fn hex_line(bytes: &[u8], line: usize) -> String {
    let start = line * 16;
    let chunk = &bytes[start.min(bytes.len())..(start + 16).min(bytes.len())];
    let mut out = format!("{start:08X}  ");
    for i in 0..16 {
        match chunk.get(i) {
            Some(b) => out.push_str(&format!("{b:02X} ")),
            None => out.push_str("   "),
        }
        if i == 7 {
            out.push(' ');
        }
    }
    out.push(' ');
    out.extend(chunk.iter().map(|&b| if (0x20..0x7F).contains(&b) { b as char } else { '.' }));
    out
}

// ---- EXIF -------------------------------------------------------------------------------------

/// A few useful EXIF fields (camera, date, exposure) from a raw TIFF-structured EXIF block.
/// Bounded: at most two IFDs and 128 entries each are read.
pub fn exif_summary(exif: &[u8]) -> Vec<(String, String)> {
    let tiff = exif.strip_prefix(b"Exif\0\0").unwrap_or(exif);
    let little = match tiff.get(..2) {
        Some(b"II") => true,
        Some(b"MM") => false,
        _ => return Vec::new(),
    };
    let u16_at = |o: usize| tiff.get(o..o + 2).map(|b| if little { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) });
    let u32_at = |o: usize| tiff.get(o..o + 4).map(|b| if little { u32::from_le_bytes([b[0], b[1], b[2], b[3]]) } else { u32::from_be_bytes([b[0], b[1], b[2], b[3]]) });
    // (tag, type, count, value offset field position)
    let entries = |ifd: usize| -> Vec<(u16, u16, u32, usize)> {
        let n = u16_at(ifd).unwrap_or(0).min(128) as usize;
        (0..n).filter_map(|i| {
            let e = ifd + 2 + i * 12;
            Some((u16_at(e)?, u16_at(e + 2)?, u32_at(e + 4)?, e + 8))
        }).collect()
    };
    let ascii = |count: u32, field: usize| -> Option<String> {
        let at = if count > 4 { u32_at(field)? as usize } else { field };
        let bytes = tiff.get(at..at + (count as usize).min(128))?;
        let s = String::from_utf8_lossy(bytes).trim_end_matches('\0').trim().to_string();
        (!s.is_empty()).then_some(s)
    };
    let rational = |field: usize| -> Option<(u32, u32)> {
        let at = u32_at(field)? as usize;
        Some((u32_at(at)?, u32_at(at + 4)?))
    };
    let Some(first) = u32_at(4) else { return Vec::new() };
    let mut ifds = entries(first as usize);
    if let Some(&(_, _, _, field)) = ifds.iter().find(|e| e.0 == 0x8769) {
        if let Some(sub) = u32_at(field) {
            ifds.extend(entries(sub as usize));
        }
    }
    let mut out = Vec::new();
    let find = |tag: u16| ifds.iter().find(|e| e.0 == tag).copied();
    let make = find(0x010F).and_then(|(_, _, c, f)| ascii(c, f));
    let model = find(0x0110).and_then(|(_, _, c, f)| ascii(c, f));
    match (make, model) {
        (Some(make), Some(model)) if model.starts_with(&make) => out.push(("Camera".into(), model)),
        (Some(make), Some(model)) => out.push(("Camera".into(), format!("{make} {model}"))),
        (None, Some(v)) | (Some(v), None) => out.push(("Camera".into(), v)),
        _ => {}
    }
    if let Some(date) = find(0x9003).or(find(0x0132)).and_then(|(_, _, c, f)| ascii(c, f)) {
        out.push(("Taken".into(), date));
    }
    if let Some((n, d)) = find(0x829A).and_then(|(_, _, _, f)| rational(f)).filter(|(_, d)| *d > 0) {
        out.push(("Exposure".into(), if n > 0 && n < d { format!("1/{} s", (d as f64 / n as f64).round()) } else { format!("{:.1} s", n as f64 / d as f64) }));
    }
    if let Some((n, d)) = find(0x829D).and_then(|(_, _, _, f)| rational(f)).filter(|(_, d)| *d > 0) {
        out.push(("Aperture".into(), format!("f/{:.1}", n as f64 / d as f64)));
    }
    if let Some(iso) = find(0x8827).and_then(|(_, _, _, f)| u16_at(f)) {
        out.push(("ISO".into(), iso.to_string()));
    }
    if let Some((n, d)) = find(0x920A).and_then(|(_, _, _, f)| rational(f)).filter(|(_, d)| *d > 0) {
        out.push(("Focal length".into(), format!("{:.0} mm", n as f64 / d as f64)));
    }
    out
}

// ---- image zoom -------------------------------------------------------------------------------

pub mod zoom {
    //! Cursor-anchored zoom with fit / 100% snapping (adapted from DirectLook's `zoom.rs`).

    pub const MIN: f32 = 0.05;
    pub const MAX: f32 = 16.0;
    const FACTOR: f32 = 1.1;

    /// One wheel notch is 10% (fractional notches are proportional). Fit and 100% are snap
    /// points when a step would cross them.
    pub fn step(zoom: f32, fit: f32, notches: f32) -> f32 {
        let up = notches > 0.0;
        let next = zoom * FACTOR.powf(notches);
        let (lo, hi) = if up { (zoom, next) } else { (next, zoom) };
        let mut snaps = [fit, 1.0];
        snaps.sort_by(|a, b| if up { a.total_cmp(b) } else { b.total_cmp(a) });
        let target = snaps.into_iter().find(|s| *s > lo + 1e-6 && *s < hi - 1e-6).unwrap_or(next);
        target.clamp(MIN.min(fit), MAX)
    }

    /// Gaps up to this many pixels around fitted media are closed by filling instead (cropping
    /// at most this much), so rounding never leaves a hairline between media and window edge.
    pub const SNUG: f32 = 3.0;

    /// Fit: the image fits the area; small images are not enlarged. If that would leave only
    /// a sliver of a gap, it fills the area instead.
    pub fn fit(image: (f32, f32), area: (f32, f32)) -> f32 {
        let (w, h) = (image.0.max(1.0), image.1.max(1.0));
        let contain = (area.0 / w).min(area.1 / h).min(1.0);
        let (gap_x, gap_y) = (area.0 - w * contain, area.1 - h * contain);
        if gap_x.max(gap_y) > 0.0 && gap_x <= SNUG && gap_y <= SNUG {
            (area.0 / w).max(area.1 / h)
        } else {
            contain
        }
    }

    /// For media scaled up or down to fit (video): the centred part of it to show, as a
    /// normalized left/top/right/bottom rect, when fitting would leave only a sliver of a gap.
    pub fn snug_crop(media: (f32, f32), area: (f32, f32)) -> Option<[f32; 4]> {
        let (w, h) = (media.0.max(1.0), media.1.max(1.0));
        let contain = (area.0 / w).min(area.1 / h);
        let (gap_x, gap_y) = (area.0 - w * contain, area.1 - h * contain);
        if gap_x.max(gap_y) <= 0.5 || gap_x > SNUG || gap_y > SNUG {
            return None;
        }
        let cover = (area.0 / w).max(area.1 / h);
        let (fx, fy) = ((area.0 / (w * cover)).min(1.0), (area.1 / (h * cover)).min(1.0));
        Some([(1.0 - fx) / 2.0, (1.0 - fy) / 2.0, (1.0 + fx) / 2.0, (1.0 + fy) / 2.0])
    }

    /// New offset so the image point under the cursor stays put when zoom changes.
    pub fn anchor(offset: (f32, f32), cursor: (f32, f32), old: f32, new: f32) -> (f32, f32) {
        let k = new / old;
        (cursor.0 - (cursor.0 - offset.0) * k, cursor.1 - (cursor.1 - offset.1) * k)
    }

    /// An axis smaller than the area is centred; a larger one can't leave a gap at its edges.
    pub fn clamp(offset: (f32, f32), shown: (f32, f32), area: (f32, f32)) -> (f32, f32) {
        let axis = |o: f32, s: f32, a: f32| if s <= a { ((a - s) / 2.0).round() } else { o.clamp(a - s, 0.0) };
        (axis(offset.0, shown.0, area.0), axis(offset.1, shown.1, area.1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_by_content_not_name() {
        assert_eq!(sniff(b"junk%PDF-1.7\n"), Sniffed::Pdf);
        assert_eq!(sniff(b"\x89PNG\r\n\x1a\n...."), Sniffed::Image);
        let mut ts = vec![0u8; 400];
        ts[0] = 0x47;
        ts[188] = 0x47;
        ts[376] = 0x47;
        assert_eq!(sniff(&ts), Sniffed::MpegTs);
        assert_eq!(sniff(b"export const x: number = 1;\n"), Sniffed::Text(Encoding::Utf8 { bom: false }));
        assert_eq!(sniff(&[0, 1, 2, 3, 0, 0, 9, 200]), Sniffed::Binary);
    }

    #[test]
    fn typescript_starting_with_g_is_text() {
        let src = "G".to_string() + &"x".repeat(500);
        assert!(matches!(sniff(src.as_bytes()), Sniffed::Text(_)));
    }

    #[test]
    fn detects_utf16_with_and_without_bom() {
        let le: Vec<u8> = "hello world".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let be: Vec<u8> = "hello world".encode_utf16().flat_map(u16::to_be_bytes).collect();
        assert_eq!(detect_encoding(&le), Some(Encoding::Utf16Le { bom: false }));
        assert_eq!(detect_encoding(&be), Some(Encoding::Utf16Be { bom: false }));
        assert_eq!(decode(&le, Encoding::Utf16Le { bom: false }), "hello world");
        assert_eq!(decode(&be, Encoding::Utf16Be { bom: false }), "hello world");
        let mut bom = vec![0xFF, 0xFE];
        bom.extend(&le);
        assert_eq!(detect_encoding(&bom), Some(Encoding::Utf16Le { bom: true }));
        assert_eq!(decode(&bom, Encoding::Utf16Le { bom: true }), "hello world");
    }

    #[test]
    fn legacy_bytes_fall_back_to_ansi() {
        let bytes = b"caf\xE9 \x93quoted\x94";
        assert_eq!(detect_encoding(bytes), Some(Encoding::Legacy));
        assert_eq!(decode_cp1252(bytes), "café “quoted”");
    }

    #[test]
    fn utf8_cut_mid_character_is_still_utf8() {
        let s = "añb".as_bytes();
        assert_eq!(detect_encoding(&s[..2]), Some(Encoding::Utf8 { bom: false }));
        let mut v = s[..2].to_vec();
        trim_partial(&mut v, Encoding::Utf8 { bom: false });
        assert_eq!(v, b"a");
    }

    #[test]
    fn text_doc_indexes_lines() {
        let doc = TextDoc::new("a\r\nbb\n\nccc".into(), Encoding::Utf8 { bom: false }, false, false, TextFlavor::Plain);
        assert_eq!(doc.line_count(), 4);
        assert_eq!([doc.line(0), doc.line(1), doc.line(2), doc.line(3)], ["a", "bb", "", "ccc"]);
        let doc = TextDoc::new("x\n".into(), Encoding::Utf8 { bom: false }, false, false, TextFlavor::Plain);
        assert_eq!(doc.line_count(), 1);
    }

    #[test]
    fn csv_quotes_and_bounds() {
        let t = parse_table("a,b,c\n\"x, y\",\"he said \"\"hi\"\"\",3\r\n", ',', false);
        assert_eq!(t.rows, vec![vec!["a", "b", "c"], vec!["x, y", "he said \"hi\"", "3"]]);
        assert_eq!(t.columns, 3);
        let big = "1\n".repeat(TABLE_ROWS_MAX + 10);
        let t = parse_table(&big, ',', false);
        assert_eq!(t.rows.len(), TABLE_ROWS_MAX);
        assert!(t.truncated);
    }

    #[test]
    fn hex_lines() {
        let line = hex_line(b"AB\0", 0);
        assert!(line.starts_with("00000000  41 42 00 "));
        assert!(line.ends_with(" AB."));
        assert_eq!(hex_line(&[0x41; 32], 1).len(), hex_line(&[0x41; 16], 0).len(), "fixed columns");
        assert!(hex_line(&[0x41; 32], 1).starts_with("00000010"));
    }

    #[test]
    fn exif_reads_camera_and_exposure() {
        // Little-endian TIFF: IFD0 with Model + ExifIFD pointer; Exif IFD with ExposureTime.
        let mut t = b"II*\0\x08\0\0\0".to_vec();
        let entry = |tag: u16, ty: u16, count: u32, value: u32| {
            let mut e = tag.to_le_bytes().to_vec();
            e.extend(ty.to_le_bytes());
            e.extend(count.to_le_bytes());
            e.extend(value.to_le_bytes());
            e
        };
        t.extend(2u16.to_le_bytes());
        t.extend(entry(0x0110, 2, 4, u32::from_le_bytes(*b"X10\0")));
        t.extend(entry(0x8769, 4, 1, 38));
        t.extend(0u32.to_le_bytes());
        assert_eq!(t.len(), 38);
        t.extend(1u16.to_le_bytes());
        t.extend(entry(0x829A, 5, 1, 56));
        t.extend(0u32.to_le_bytes());
        t.extend(1u32.to_le_bytes());
        t.extend(250u32.to_le_bytes());
        let info = exif_summary(&t);
        assert_eq!(info, vec![("Camera".to_string(), "X10".to_string()), ("Exposure".to_string(), "1/250 s".to_string())]);
        assert!(exif_summary(b"garbage").is_empty());
    }

    #[test]
    fn zoom_math() {
        assert!((zoom::step(1.0, 0.5, 1.0) - 1.1).abs() < 1e-6);
        assert_eq!(zoom::step(0.95, 0.5, 1.0), 1.0, "snaps to 100%");
        assert_eq!(zoom::step(0.48, 0.5, 1.0), 0.5, "snaps to fit");
        assert_eq!(zoom::fit((100.0, 50.0), (800.0, 600.0)), 1.0, "fit never upscales");
        assert_eq!(zoom::fit((1000.0, 500.0), (800.0, 402.0)), 0.804, "a sliver of gap fills instead");
        assert_eq!(zoom::fit((1000.0, 500.0), (800.0, 300.0)), 0.6, "a real letterbox stays");
        assert_eq!(zoom::snug_crop((1920.0, 1080.0), (1600.0, 900.0)), None, "exact fit");
        assert_eq!(zoom::snug_crop((1920.0, 1080.0), (1600.0, 800.0)), None, "real letterbox");
        let crop = zoom::snug_crop((1920.0, 1080.0), (1600.0, 902.0)).unwrap();
        assert!(crop[1] == 0.0 && crop[3] == 1.0 && crop[0] > 0.0 && crop[0] < 0.002 && (crop[0] + crop[2] - 1.0).abs() < 1e-6);
        assert_eq!(zoom::anchor((0.0, 0.0), (100.0, 100.0), 1.0, 2.0), (-100.0, -100.0));
        assert_eq!(zoom::clamp((5.0, 5.0), (200.0, 100.0), (800.0, 600.0)), (300.0, 250.0));
        assert_eq!(zoom::clamp((50.0, -5000.0), (1600.0, 1200.0), (800.0, 600.0)), (0.0, -600.0));
    }
}
