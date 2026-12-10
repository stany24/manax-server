//! Serie folders: `{save point}/{serie id}/` holds `poster`, `banner` (no extension) and `{chapter number}.{archive
//! extension}` (`.cbz`), whose pages are `{index}.{image extension}`.

use std::cmp::Ordering;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use manax_library::dto::chapter::PageSizeDto;
use manax_library::dto::setting::{ArchiveFormat, ImageFormat};
use zip::ZipArchive;

pub fn serie_folder(save_point: &str, serie_id: i64) -> PathBuf {
    Path::new(save_point).join(serie_id.to_string())
}

pub fn poster(save_point: &str, serie_id: i64) -> PathBuf {
    serie_folder(save_point, serie_id).join("poster")
}

pub fn banner(save_point: &str, serie_id: i64) -> PathBuf {
    serie_folder(save_point, serie_id).join("banner")
}

/// The extension comes from the archive format of the settings.
pub fn chapter(save_point: &str, serie_id: i64, number: i64, format: ArchiveFormat) -> PathBuf {
    serie_folder(save_point, serie_id).join(format!("{number}.{}", format.extension()))
}

/// The name of a page inside its chapter archive, numbered from 0, which gives its image format to whoever serves it.
pub fn chapter_page(index: usize, format: ImageFormat) -> String {
    format!("{index}.{}", format.extension())
}

#[derive(Debug)]
pub enum PageError {
    NoFile,
    NoPage,
    Unreadable(String),
}

impl From<zip::result::ZipError> for PageError {
    fn from(error: zip::result::ZipError) -> Self {
        Self::Unreadable(error.to_string())
    }
}

impl From<std::io::Error> for PageError {
    fn from(error: std::io::Error) -> Self {
        if error.kind() == std::io::ErrorKind::NotFound {
            Self::NoFile
        } else {
            Self::Unreadable(error.to_string())
        }
    }
}

type Archive = ZipArchive<BufReader<File>>;

fn open(path: &Path) -> Result<Archive, PageError> {
    Ok(ZipArchive::new(BufReader::new(File::open(path)?))?)
}

/// The archive indexes of the pages, in the natural order of their names.
fn sorted_pages(archive: &mut Archive) -> Result<Vec<(usize, String)>, PageError> {
    let mut pages = Vec::with_capacity(archive.len());
    for index in 0..archive.len() {
        let entry = archive.by_index_raw(index)?;
        if !entry.is_dir() {
            pages.push((index, entry.name()?.into_owned()));
        }
    }
    pages.sort_by(|(_, a), (_, b)| natural_cmp(a, b));
    Ok(pages)
}

/// Blocking: reads the page `number` (from 0) and the media type of its image.
pub fn read_page(path: &Path, number: usize) -> Result<(Vec<u8>, &'static str), PageError> {
    let mut archive = open(path)?;
    let (index, name) = sorted_pages(&mut archive)?
        .into_iter()
        .nth(number)
        .ok_or(PageError::NoPage)?;
    let mut entry = archive.by_index(index)?;
    let mut bytes = Vec::with_capacity(entry.size() as usize);
    entry.read_to_end(&mut bytes)?;
    Ok((bytes, media_type_of(&name)))
}

/// Blocking: the size of every page, from its header alone. 0×0 for a page whose header cannot be read.
pub fn page_sizes(path: &Path) -> Result<Vec<PageSizeDto>, PageError> {
    let mut archive = open(path)?;
    let pages = sorted_pages(&mut archive)?;
    let mut sizes = Vec::with_capacity(pages.len());
    for (index, name) in pages {
        let size = page_size(&mut archive, index).unwrap_or_else(|| {
            tracing::warn!(path = %path.display(), page = name, "unreadable page size");
            PageSizeDto::default()
        });
        sizes.push(size);
    }
    Ok(sizes)
}

/// Reads more of the page until its header holds the size: some JPEG headers come after large metadata.
fn page_size(archive: &mut Archive, index: usize) -> Option<PageSizeDto> {
    let mut wanted = 4096u64;
    loop {
        let entry = archive.by_index(index).ok()?;
        let total = entry.size();
        let mut head = Vec::with_capacity(wanted.min(total) as usize);
        entry.take(wanted).read_to_end(&mut head).ok()?;
        match imagesize::blob_size(&head) {
            Ok(size) => {
                return Some(PageSizeDto {
                    width: size.width as u32,
                    height: size.height as u32,
                });
            }
            Err(_) if wanted < total => wanted = (wanted * 8).min(total),
            Err(_) => return None,
        }
    }
}

pub fn media_type_of(name: &str) -> &'static str {
    let extension = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "jxl" => "image/jxl",
        "gif" => "image/gif",
        _ => "application/octet-stream",
    }
}

/// Posters have no extension: their format is read from their first bytes.
pub fn sniff_media_type(bytes: &[u8]) -> &'static str {
    match bytes {
        [0xFF, 0xD8, 0xFF, ..] => "image/jpeg",
        [0x89, b'P', b'N', b'G', ..] => "image/png",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "image/webp",
        [_, _, _, _, b'f', b't', b'y', b'p', b'a', b'v', b'i', b'f', ..] => "image/avif",
        [0xFF, 0x0A, ..] | [0, 0, 0, 0x0C, b'J', b'X', b'L', b' ', ..] => "image/jxl",
        _ => "application/octet-stream",
    }
}

/// Serves a file of the disk with ETag and Last-Modified, answering 304 when the client's copy is current.
/// None when the file does not exist.
pub async fn serve_image(path: &Path, request_headers: &HeaderMap) -> std::io::Result<Option<Response>> {
    let metadata = match tokio::fs::metadata(path).await {
        Ok(metadata) if metadata.is_file() => metadata,
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    let since_epoch = modified.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
    let etag = format!("\"{:x}-{:x}\"", since_epoch.as_nanos(), metadata.len());
    let etag_value = HeaderValue::from_str(&etag).expect("hexadecimal ETag");

    let matches = request_headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.split(',').any(|tag| tag.trim().trim_start_matches("W/") == etag));
    if matches {
        return Ok(Some(
            (StatusCode::NOT_MODIFIED, [(header::ETAG, etag_value)]).into_response(),
        ));
    }

    let bytes = match tokio::fs::read(path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let headers = [
        (header::CONTENT_TYPE, HeaderValue::from_static(sniff_media_type(&bytes))),
        (header::ETAG, etag_value),
        (
            header::LAST_MODIFIED,
            HeaderValue::from_str(&httpdate::fmt_http_date(modified)).expect("HTTP date"),
        ),
        (header::CACHE_CONTROL, HeaderValue::from_static("private, no-cache")),
    ];
    Ok(Some((headers, Body::from(bytes)).into_response()))
}

/// Orders names as people do: `2.webp` before `10.webp`.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    loop {
        match (a.first(), b.first()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let a_digits = a.iter().take_while(|c| c.is_ascii_digit()).count();
                let b_digits = b.iter().take_while(|c| c.is_ascii_digit()).count();
                let a_number = trim_zeros(&a[..a_digits]);
                let b_number = trim_zeros(&b[..b_digits]);
                let order = a_number
                    .len()
                    .cmp(&b_number.len())
                    .then_with(|| a_number.cmp(b_number))
                    .then_with(|| a_digits.cmp(&b_digits));
                if order != Ordering::Equal {
                    return order;
                }
                a = &a[a_digits..];
                b = &b[b_digits..];
            }
            (Some(x), Some(y)) => {
                let order = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase()).then(x.cmp(y));
                if order != Ordering::Equal {
                    return order;
                }
                a = &a[1..];
                b = &b[1..];
            }
        }
    }
}

fn trim_zeros(digits: &[u8]) -> &[u8] {
    let zeros = digits.iter().take_while(|&&c| c == b'0').count();
    &digits[zeros.min(digits.len().saturating_sub(1))..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorts_numbers_by_value() {
        let mut names = vec!["10.webp", "2.webp", "1.webp", "page 02.png", "page 1.png", "001.webp"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            names,
            ["1.webp", "001.webp", "2.webp", "10.webp", "page 1.png", "page 02.png"]
        );
    }

    #[test]
    fn paths_take_their_extension_from_the_settings() {
        assert_eq!(
            chapter("/save", 3, 12, ArchiveFormat::Cbz),
            Path::new("/save").join("3").join("12.cbz")
        );
        assert_eq!(chapter_page(4, ImageFormat::Webp), "4.webp");
        assert_eq!(chapter_page(0, ImageFormat::Jpeg), "0.jpeg");
    }

    #[test]
    fn sniffs_formats() {
        assert_eq!(sniff_media_type(&[0xFF, 0xD8, 0xFF, 0xE0]), "image/jpeg");
        assert_eq!(sniff_media_type(b"RIFF\0\0\0\0WEBPVP8 "), "image/webp");
        assert_eq!(sniff_media_type(b"\x89PNG\r\n"), "image/png");
    }
}
