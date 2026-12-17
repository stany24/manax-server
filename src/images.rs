//! Checks of the images clients send. Clients convert and resize to the settings before sending: the server only reads
//! headers, and stores what it takes as it was sent. All of it is blocking.

use std::io::{Read, Seek};

use manax_library::dto::setting::ImageFormat;
use zip::ZipArchive;

use crate::files;

/// What an image may hold, so that decoding it cannot exhaust the memory of a reader.
const MAX_WIDTH: usize = 8000;
const MAX_HEIGHT: usize = 20000;
const MAX_PIXELS: usize = 100_000_000;

/// The limits of a chapter's archive.
const MAX_ENTRY_BYTES: u64 = 50 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 500 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum InvalidImage {
    #[error("not an image of the format {0:?}")]
    Format(ImageFormat),
    #[error("unreadable image header")]
    Header,
    #[error("the image is too large")]
    TooLarge,
    #[error("the image is {width} pixels wide, more than {max}")]
    TooWide { width: u32, max: u32 },
    #[error("archive: {0}")]
    Archive(String),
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

/// The width of an image in `format`, no wider than `max_width`.
pub fn check(bytes: &[u8], format: ImageFormat, max_width: Option<u32>) -> Result<u32, InvalidImage> {
    if format_of(bytes) != Some(format) {
        return Err(InvalidImage::Format(format));
    }
    let size = imagesize::blob_size(bytes).map_err(|_| InvalidImage::Header)?;
    if size.width == 0 || size.height == 0 {
        return Err(InvalidImage::Header);
    }
    if size.width > MAX_WIDTH || size.height > MAX_HEIGHT || size.width * size.height > MAX_PIXELS {
        return Err(InvalidImage::TooLarge);
    }
    let width = size.width as u32;
    match max_width {
        Some(max) if max > 0 && width > max => Err(InvalidImage::TooWide { width, max }),
        _ => Ok(width),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct CheckedChapter {
    pub pages: usize,
    /// The width of the narrowest page.
    pub min_page_width: u32,
}

/// A chapter is taken when every file of its archive is a page in `format`, named with its extension, and no wider
/// than `max_width`, and there are at most `max_pages` of them.
pub fn check_chapter(
    source: impl Read + Seek,
    format: ImageFormat,
    max_width: u32,
    max_pages: u32,
) -> Result<CheckedChapter, InvalidImage> {
    let archive_error = |error: &dyn std::fmt::Display| InvalidImage::Archive(error.to_string());
    let mut archive = ZipArchive::new(source).map_err(|error| archive_error(&error))?;
    if archive.len() > max_pages as usize {
        return Err(InvalidImage::Archive(format!("{} entries", archive.len())));
    }
    let pages = files::sorted_pages(&mut archive).map_err(|error| InvalidImage::Archive(format!("{error:?}")))?;
    if pages.is_empty() {
        return Err(InvalidImage::Archive("no page".to_owned()));
    }

    let mut total = 0;
    let mut min_page_width = u32::MAX;
    for (index, name) in &pages {
        // The page is served with the type its name tells.
        if files::media_type_of(name) != files::media_type_of(&files::chapter_page(0, format)) {
            return Err(InvalidImage::Format(format));
        }
        let mut bytes = Vec::new();
        // Counted as read: the size an entry announces may lie.
        let entry = archive.by_index(*index).map_err(|error| archive_error(&error))?;
        let announced = entry.size();
        entry
            .take(MAX_ENTRY_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| archive_error(&error))?;
        let read = bytes.len() as u64;
        total += read;
        if read > MAX_ENTRY_BYTES || total > MAX_TOTAL_BYTES || read != announced {
            return Err(InvalidImage::Archive("wrong or too large once extracted".to_owned()));
        }
        min_page_width = min_page_width.min(check(&bytes, format, Some(max_width))?);
    }
    Ok(CheckedChapter {
        pages: pages.len(),
        min_page_width,
    })
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};

    use image::{DynamicImage, ImageFormat as Encoded, RgbImage};
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    use super::*;

    fn picture(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(RgbImage::new(width, height))
            .write_to(&mut bytes, Encoded::Png)
            .unwrap();
        bytes.into_inner()
    }

    fn chapter(entries: &[(&str, Vec<u8>)]) -> Result<CheckedChapter, InvalidImage> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, bytes) in entries {
            writer.start_file(*name, SimpleFileOptions::default()).unwrap();
            writer.write_all(bytes).unwrap();
        }
        check_chapter(writer.finish().unwrap(), ImageFormat::Png, 100, 500)
    }

    #[test]
    fn a_chapter_of_pages_matching_the_settings_is_taken() {
        let checked = chapter(&[("1.png", picture(60, 90)), ("2.PNG", picture(100, 90))]).unwrap();
        assert_eq!(
            checked,
            CheckedChapter {
                pages: 2,
                min_page_width: 60
            }
        );
    }

    #[test]
    fn other_chapters_are_refused() {
        assert!(matches!(chapter(&[]), Err(InvalidImage::Archive(_))));
        assert!(matches!(
            chapter(&[("1.png", picture(101, 9))]),
            Err(InvalidImage::TooWide { .. })
        ));
        assert!(matches!(
            chapter(&[("1.webp", picture(4, 4))]),
            Err(InvalidImage::Format(_))
        ));
        assert!(matches!(
            chapter(&[("1.png", b"hello".to_vec())]),
            Err(InvalidImage::Format(_))
        ));
        assert!(matches!(
            check_chapter(Cursor::new(b"not a zip".to_vec()), ImageFormat::Png, 100, 500),
            Err(InvalidImage::Archive(_))
        ));
    }
}
