//! Conversion of images to the formats of the settings (the C# `ImageFixService`, on the `image` crate instead of
//! ImageMagick). Reads JPEG, PNG, WebP, GIF (first frame) and JPEG XL; AVIF is refused. All of it is blocking and
//! CPU bound.
//!
//! The metadata of the source is dropped, so the EXIF orientation is applied to the pixels.

use std::io::{Cursor, Read, Seek, Write};

use fast_image_resize::Resizer;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageReader, Limits, Rgb, RgbImage};
use jxl_oxide::integration::JxlDecoder;
use manax_library::dto::setting::ImageFormat;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::files;

/// The C# `ImageLimits`: what an image may hold, so that a small file cannot exhaust the memory.
const MAX_WIDTH: u32 = 8000;
const MAX_HEIGHT: u32 = 20000;
const MAX_PIXELS: u64 = 100_000_000;
const MAX_MEMORY: u64 = 256 * 1024 * 1024;

/// The C# limits of a chapter's archive.
const MAX_ENTRIES: usize = 500;
const MAX_ENTRY_BYTES: u64 = 50 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 500 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ConvertError {
    #[error("not an image of a known format")]
    UnknownFormat,
    #[error("{0}")]
    Image(#[from] image::ImageError),
    #[error("the image is too large")]
    TooLarge,
    #[error("resizing failed: {0}")]
    Resize(#[from] fast_image_resize::ResizeError),
    #[error("WebP encoding failed: {0}")]
    Webp(String),
    #[error("archive: {0}")]
    Archive(String),
}

impl From<zip::result::ZipError> for ConvertError {
    fn from(error: zip::result::ZipError) -> Self {
        Self::Archive(error.to_string())
    }
}

impl From<std::io::Error> for ConvertError {
    fn from(error: std::io::Error) -> Self {
        Self::Archive(error.to_string())
    }
}

/// The format of an image the settings offer, from its first bytes; None for any other.
pub fn format_of(bytes: &[u8]) -> Option<ImageFormat> {
    match files::sniff_media_type(bytes) {
        "image/jpeg" => Some(ImageFormat::Jpeg),
        "image/png" => Some(ImageFormat::Png),
        "image/webp" => Some(ImageFormat::Webp),
        _ => None,
    }
}

/// The pixels of an image, upright, 8 bits per channel.
pub fn decode(bytes: &[u8]) -> Result<DynamicImage, ConvertError> {
    if files::sniff_media_type(bytes) == "image/jxl" {
        // Its orientation is part of the format, applied by the decoder: that of its EXIF must be ignored.
        let mut decoder = JxlDecoder::new(Cursor::new(bytes))?;
        check_size(&mut decoder)?;
        return Ok(eight_bits(DynamicImage::from_decoder(decoder)?));
    }
    let reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    if reader.format().is_none() {
        return Err(ConvertError::UnknownFormat);
    }
    let mut decoder = reader.into_decoder()?;
    check_size(&mut decoder)?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(eight_bits(image))
}

/// Refuses an image over the limits from its header, before its pixels are decoded.
fn check_size(decoder: &mut impl ImageDecoder) -> Result<(), ConvertError> {
    let (width, height) = decoder.dimensions();
    if width > MAX_WIDTH
        || height > MAX_HEIGHT
        || u64::from(width) * u64::from(height) > MAX_PIXELS
        || decoder.total_bytes() > MAX_MEMORY
    {
        return Err(ConvertError::TooLarge);
    }
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_MEMORY);
    decoder.set_limits(limits)?;
    Ok(())
}

fn eight_bits(image: DynamicImage) -> DynamicImage {
    use DynamicImage::*;
    match image {
        ImageLuma8(_) | ImageLumaA8(_) | ImageRgb8(_) | ImageRgba8(_) => image,
        ImageLuma16(_) => DynamicImage::ImageLuma8(image.into_luma8()),
        ImageLumaA16(_) => DynamicImage::ImageLumaA8(image.into_luma_alpha8()),
        _ if image.color().has_alpha() => DynamicImage::ImageRgba8(image.into_rgba8()),
        _ => DynamicImage::ImageRgb8(image.into_rgb8()),
    }
}

/// Resizes an image wider than `max_width` down to it, keeping its ratio; never enlarges.
pub fn shrink(image: DynamicImage, max_width: u32) -> Result<DynamicImage, ConvertError> {
    let (width, height) = (image.width(), image.height());
    if width <= max_width || max_width == 0 {
        return Ok(image);
    }
    let scaled = (u64::from(height) * u64::from(max_width) + u64::from(width) / 2) / u64::from(width);
    let mut shrunk = DynamicImage::new(max_width, (scaled as u32).max(1), image.color());
    Resizer::new().resize(&image, &mut shrunk, None)?;
    Ok(shrunk)
}

/// Encodes in `format`. The quality, from 1 to 100, is ignored by PNG.
pub fn encode(image: &DynamicImage, format: ImageFormat, quality: u32) -> Result<Vec<u8>, ConvertError> {
    let mut bytes = Vec::new();
    match format {
        ImageFormat::Jpeg => {
            let encoder = JpegEncoder::new_with_quality(&mut bytes, quality.clamp(1, 100) as u8);
            match image {
                DynamicImage::ImageLuma8(_) | DynamicImage::ImageRgb8(_) => image.write_with_encoder(encoder)?,
                _ => DynamicImage::ImageRgb8(on_white(image)).write_with_encoder(encoder)?,
            }
        }
        ImageFormat::Png => image.write_with_encoder(PngEncoder::new(&mut bytes))?,
        ImageFormat::Webp => bytes = encode_webp(image, quality)?,
    }
    Ok(bytes)
}

/// JPEG has no transparency: what shows through is white, as the page behind.
fn on_white(image: &DynamicImage) -> RgbImage {
    let source = image.to_rgba8();
    RgbImage::from_fn(source.width(), source.height(), |x, y| {
        let [red, green, blue, alpha] = source.get_pixel(x, y).0;
        let over =
            |channel: u8| ((u32::from(channel) * u32::from(alpha) + 255 * (255 - u32::from(alpha)) + 127) / 255) as u8;
        Rgb([over(red), over(green), over(blue)])
    })
}

/// Lossy: the `image` crate only writes lossless WebP.
fn encode_webp(image: &DynamicImage, quality: u32) -> Result<Vec<u8>, ConvertError> {
    let (width, height) = (image.width(), image.height());
    let pixels;
    let encoder = if image.color().has_alpha() {
        pixels = image.to_rgba8().into_raw();
        webp::Encoder::from_rgba(&pixels, width, height)
    } else {
        pixels = image.to_rgb8().into_raw();
        webp::Encoder::from_rgb(&pixels, width, height)
    };
    // Fails over 16383 pixels a side, which the format cannot hold.
    let encoded = encoder
        .encode_simple(false, quality as f32)
        .map_err(|error| ConvertError::Webp(format!("{error:?}")))?;
    Ok(encoded.to_vec())
}

/// An uploaded poster or banner, converted to the format and quality of the settings.
pub fn convert(bytes: &[u8], format: ImageFormat, quality: u32) -> Result<Vec<u8>, ConvertError> {
    encode(&decode(bytes)?, format, quality)
}

/// A chapter converted to the settings, ready to be written.
#[derive(Debug)]
pub struct ConvertedChapter {
    /// The cbz: pages `0.webp`, `1.webp`…, stored uncompressed.
    pub file: Vec<u8>,
    pub pages: usize,
    /// The width of the narrowest page.
    pub min_page_width: u32,
}

/// Converts every page of an uploaded archive, in the natural order of their names, shrinking those wider than
/// `max_width`. One page is decoded at a time. Refused as a whole when a page cannot be read.
pub fn convert_chapter(
    source: impl Read + Seek,
    format: ImageFormat,
    quality: u32,
    max_width: u32,
) -> Result<ConvertedChapter, ConvertError> {
    let mut archive = ZipArchive::new(source)?;
    if archive.len() > MAX_ENTRIES {
        return Err(ConvertError::Archive(format!("{} entries", archive.len())));
    }
    let pages = files::sorted_pages(&mut archive).map_err(|error| ConvertError::Archive(format!("{error:?}")))?;
    if pages.is_empty() {
        return Err(ConvertError::Archive("no page".to_owned()));
    }

    let mut file = ZipWriter::new(Cursor::new(Vec::new()));
    // The images are compressed already: deflating them again would cost time for next to no space.
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    let mut total = 0;
    let mut min_page_width = u32::MAX;
    for (number, (index, _)) in pages.iter().enumerate() {
        let mut bytes = Vec::new();
        // Counted as read: the size an entry announces may lie.
        archive
            .by_index(*index)?
            .take(MAX_ENTRY_BYTES + 1)
            .read_to_end(&mut bytes)?;
        total += bytes.len() as u64;
        if bytes.len() as u64 > MAX_ENTRY_BYTES || total > MAX_TOTAL_BYTES {
            return Err(ConvertError::Archive("too large once extracted".to_owned()));
        }
        let page = shrink(decode(&bytes)?, max_width)?;
        min_page_width = min_page_width.min(page.width());
        file.start_file(files::chapter_page(number, format), stored)?;
        file.write_all(&encode(&page, format, quality)?)?;
    }
    Ok(ConvertedChapter {
        file: file.finish()?.into_inner(),
        pages: pages.len(),
        min_page_width,
    })
}

#[cfg(test)]
mod tests {
    use image::{GrayImage, ImageEncoder, Rgba, RgbaImage};

    use super::*;

    const FORMATS: [ImageFormat; 3] = [ImageFormat::Jpeg, ImageFormat::Png, ImageFormat::Webp];

    /// A 4×2 red image, from `magick -size 4x2 xc:red -depth 8 red.jxl`.
    const JXL: &[u8] = &[
        0xff, 0x0a, 0x08, 0xf0, 0x01, 0x00, 0x13, 0x88, 0x02, 0x00, 0x68, 0x00, 0xb5, 0x9f, 0xe0, 0x25, 0x8c, 0xcd,
        0xf6, 0xc2, 0x20, 0x21, 0xe1, 0x0c, 0x36, 0x2e, 0x7a, 0xf8, 0xe6, 0x2c, 0x8d, 0x4c, 0x67, 0x40, 0x42, 0x2a,
        0x49, 0x00,
    ];

    fn picture(width: u32, height: u32, format: ImageFormat) -> Vec<u8> {
        let image = DynamicImage::ImageRgb8(RgbImage::from_pixel(width, height, Rgb([200, 30, 30])));
        encode(&image, format, 90).unwrap()
    }

    fn archive(entries: &[(&str, Vec<u8>)]) -> Cursor<Vec<u8>> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, bytes) in entries {
            writer.start_file(*name, SimpleFileOptions::default()).unwrap();
            writer.write_all(bytes).unwrap();
        }
        let mut cursor = writer.finish().unwrap();
        cursor.set_position(0);
        cursor
    }

    /// Name, bytes and whether it is stored uncompressed, of each entry.
    fn entries(file: Vec<u8>) -> Vec<(String, Vec<u8>, bool)> {
        let mut archive = ZipArchive::new(Cursor::new(file)).unwrap();
        (0..archive.len())
            .map(|index| {
                let mut entry = archive.by_index(index).unwrap();
                let stored = entry.compression() == CompressionMethod::Stored;
                let name = entry.name().unwrap().into_owned();
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes).unwrap();
                (name, bytes, stored)
            })
            .collect()
    }

    #[test]
    fn jpeg_and_png_chapters_are_converted_to_each_format() {
        for source in [ImageFormat::Jpeg, ImageFormat::Png] {
            for target in FORMATS {
                let upload = archive(&[
                    ("10.img", picture(60, 90, source)),
                    ("2.img", picture(120, 180, source)),
                ]);
                let chapter = convert_chapter(upload, target, 80, 100).unwrap();
                assert_eq!(chapter.pages, 2);
                assert_eq!(chapter.min_page_width, 60, "{source:?} to {target:?}");
                let pages = entries(chapter.file);
                let sizes: Vec<_> = pages
                    .iter()
                    .map(|(name, bytes, stored)| {
                        assert!(*stored, "{name} is compressed");
                        assert_eq!(format_of(bytes), Some(target), "{source:?} to {target:?}");
                        let page = decode(bytes).unwrap();
                        (name.clone(), page.width(), page.height())
                    })
                    .collect();
                let extension = target.extension();
                assert_eq!(
                    sizes,
                    [
                        // 120×180 was too wide, 60×90 is not enlarged.
                        (format!("0.{extension}"), 100, 150),
                        (format!("1.{extension}"), 60, 90),
                    ]
                );
            }
        }
    }

    #[test]
    fn a_chapter_with_an_unreadable_page_or_no_page_is_refused() {
        let broken = archive(&[("0.png", picture(4, 4, ImageFormat::Png)), ("1.txt", b"hello".to_vec())]);
        assert!(matches!(
            convert_chapter(broken, ImageFormat::Webp, 80, 100),
            Err(ConvertError::UnknownFormat)
        ));
        assert!(matches!(
            convert_chapter(archive(&[]), ImageFormat::Webp, 80, 100),
            Err(ConvertError::Archive(_))
        ));
        assert!(matches!(
            convert_chapter(Cursor::new(b"not a zip".to_vec()), ImageFormat::Webp, 80, 100),
            Err(ConvertError::Archive(_))
        ));
    }

    #[test]
    fn lowering_the_quality_makes_lossy_files_smaller() {
        let noise = GrayImage::from_fn(64, 64, |x, y| image::Luma([((x * 37 + y * 91 + x * y) % 256) as u8]));
        let noise = DynamicImage::ImageLuma8(noise);
        for format in [ImageFormat::Jpeg, ImageFormat::Webp] {
            let high = encode(&noise, format, 95).unwrap().len();
            let low = encode(&noise, format, 20).unwrap().len();
            assert!(low < high, "{format:?}: {low} not below {high}");
        }
    }

    #[test]
    fn transparency_becomes_white_in_jpeg_and_is_kept_elsewhere() {
        let clear = DynamicImage::ImageRgba8(RgbaImage::from_pixel(8, 8, Rgba([0, 0, 0, 0])));
        let jpeg = decode(&encode(&clear, ImageFormat::Jpeg, 90).unwrap()).unwrap();
        assert!(jpeg.to_rgb8().get_pixel(0, 0).0.iter().all(|&channel| channel > 250));
        for format in [ImageFormat::Png, ImageFormat::Webp] {
            let kept = decode(&encode(&clear, format, 90).unwrap()).unwrap();
            assert_eq!(kept.to_rgba8().get_pixel(0, 0).0[3], 0, "{format:?}");
        }
    }

    #[test]
    fn the_exif_orientation_is_applied() {
        // A TIFF header with one tag: orientation 6, a quarter turn.
        let exif = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0".to_vec();
        let mut bytes = Vec::new();
        let mut encoder = JpegEncoder::new(&mut bytes);
        encoder.set_exif_metadata(exif).unwrap();
        encoder
            .write_image(&[0; 8 * 4 * 3], 8, 4, image::ExtendedColorType::Rgb8)
            .unwrap();
        let image = decode(&bytes).unwrap();
        assert_eq!((image.width(), image.height()), (4, 8));
    }

    #[test]
    fn gif_and_jpeg_xl_are_read_and_avif_is_not() {
        let mut gif = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(RgbaImage::from_pixel(3, 5, Rgba([1, 2, 3, 255])))
            .write_to(&mut gif, image::ImageFormat::Gif)
            .unwrap();
        assert_eq!(decode(gif.get_ref()).unwrap().width(), 3);

        let jxl = decode(JXL).unwrap();
        assert_eq!((jxl.width(), jxl.height()), (4, 2));

        assert!(decode(b"\0\0\0\x1cftypavif\0\0\0\0").is_err());
    }

    #[test]
    fn an_image_over_the_limits_is_refused() {
        // Only the header: the size is refused before the pixels are read.
        let mut header = Cursor::new(Vec::new());
        DynamicImage::ImageLuma8(GrayImage::new(MAX_WIDTH + 1, 1))
            .write_to(&mut header, image::ImageFormat::Png)
            .unwrap();
        assert!(matches!(decode(header.get_ref()), Err(ConvertError::TooLarge)));
    }
}
