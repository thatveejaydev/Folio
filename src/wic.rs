//! Image decoding through Windows Imaging Component, for formats the `image` crate doesn't
//! read (HEIF/AVIF with the Store extensions, camera RAW codecs, JPEG XR, DDS). Which formats
//! work depends on the codecs installed; a failure falls back to the shell thumbnail.
//!
//! WIC scales before pixels are copied out, so the output buffer is display-sized; how much
//! memory a codec uses internally is up to the codec.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::explorer::DecodedImage;

/// Largest source decoded at full size (either side), matching the `image` crate limits.
const FULL_MAX: u32 = 8192;

/// Decodes `path` scaled to fit `bounds` (`None`: full size, capped at [`FULL_MAX`]).
/// `embedded` asks for the file's embedded preview (camera RAW) instead of the main image.
#[cfg(windows)]
pub fn decode(path: &Path, bounds: Option<(u32, u32)>, embedded: bool, cancel: &AtomicBool) -> Option<DecodedImage> {
    use windows::Win32::Foundation::GENERIC_READ;
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::core::{HSTRING, Interface, w};

    crate::win::com_init_thread();
    unsafe {
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let decoder = factory
            .CreateDecoderFromFilename(&HSTRING::from(path.as_os_str()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let (mut sw, mut sh) = (0u32, 0u32);
        frame.GetSize(&mut sw, &mut sh).ok()?;
        let orientation = frame
            .GetMetadataQueryReader()
            .ok()
            .and_then(|reader| {
                let mut value = PROPVARIANT::default();
                reader.GetMetadataByName(w!("System.Photo.Orientation"), &mut value).ok()?;
                u16::try_from(&value).ok()
            })
            .unwrap_or(1);
        let source: IWICBitmapSource = if embedded {
            decoder.GetPreview().or_else(|_| frame.GetThumbnail()).ok()?
        } else {
            frame.cast().ok()?
        };
        let (mut w, mut h) = (0u32, 0u32);
        source.GetSize(&mut w, &mut h).ok()?;
        if w == 0 || h == 0 {
            return None;
        }
        // Bounds apply to the displayed (oriented) image.
        let turned = matches!(orientation, 5..=8);
        let (bw, bh) = match bounds {
            Some((bw, bh)) if turned => (bh, bw),
            Some(b) => b,
            None => (FULL_MAX, FULL_MAX),
        };
        let scale = (f64::from(bw) / f64::from(w)).min(f64::from(bh) / f64::from(h)).min(1.0);
        let (tw, th) = (((f64::from(w) * scale).round() as u32).max(1), ((f64::from(h) * scale).round() as u32).max(1));
        let scaled: IWICBitmapSource = if (tw, th) != (w, h) {
            let scaler = factory.CreateBitmapScaler().ok()?;
            scaler.Initialize(&source, tw, th, WICBitmapInterpolationModeFant).ok()?;
            scaler.cast().ok()?
        } else {
            source
        };
        let converter = factory.CreateFormatConverter().ok()?;
        converter
            .Initialize(&scaled, &GUID_WICPixelFormat32bppBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)
            .ok()?;
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let stride = tw * 4;
        let mut pixels = vec![0u8; (stride * th) as usize];
        converter.CopyPixels(std::ptr::null(), stride, &mut pixels).ok()?;
        let alpha = pixels.chunks_exact(4).any(|p| p[3] != 255);
        let buffer = image::RgbaImage::from_raw(tw, th, pixels)?;
        let mut image = image::DynamicImage::ImageRgba8(buffer);
        if let Some(o) = image::metadata::Orientation::from_exif(orientation as u8) {
            image.apply_orientation(o);
        }
        let buffer = image.into_rgba8();
        let dimensions = if turned { (sh, sw) } else { (sw, sh) };
        let full = !embedded && buffer.dimensions() == dimensions;
        let mut info = vec![("Dimensions".to_string(), format!("{} × {} px", dimensions.0, dimensions.1))];
        if let Some(ext) = path.extension() {
            info.insert(0, ("Format".to_string(), ext.to_string_lossy().to_uppercase()));
        }
        Some(DecodedImage { image: gpui_kit::RenderImage::new(vec![image::Frame::new(buffer)]), dimensions, alpha, full, info })
    }
}

#[cfg(not(windows))]
pub fn decode(_: &Path, _: Option<(u32, u32)>, _: bool, _: &AtomicBool) -> Option<DecodedImage> {
    None
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn decodes_with_windows_codecs_and_scales() {
        use image::ImageEncoder;
        // BMP is always installed; a red 40 × 20 image scaled to fit 10 × 10.
        let path = std::env::temp_dir().join(format!("ferrule-wic-{}.bmp", std::process::id()));
        let mut bytes = Vec::new();
        image::codecs::bmp::BmpEncoder::new(&mut bytes).write_image(&[255, 0, 0].repeat(40 * 20), 40, 20, image::ExtendedColorType::Rgb8).unwrap();
        std::fs::write(&path, bytes).unwrap();
        let cancel = AtomicBool::new(false);
        let decoded = decode(&path, Some((10, 10)), false, &cancel).unwrap();
        assert_eq!(decoded.dimensions, (40, 20));
        assert_eq!(decoded.image.size(0).width.0, 10);
        assert!(!decoded.full && !decoded.alpha);
        assert_eq!(&decoded.image.as_bytes(0).unwrap()[..4], &[0, 0, 255, 255], "BGRA");
        let _ = std::fs::remove_file(&path);
    }
}
