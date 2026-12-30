//! Serie folders: `{save point}/{serie id}/` holds `poster`, `banner` (no extension) and its chapters, `{chapter
//! number}.{archive extension}` (`.cbz`) or `special-{chapter id}.{archive extension}` ([`ChapterFile`]), whose pages are `{index}.{image extension}`.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs::{File, Metadata};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use manax_library::dto::chapter::PageSizeDto;
use manax_library::dto::setting::{ArchiveFormat, ImageFormat};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;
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

/// The file of a chapter in its serie folder, without its extension. Displayed as its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChapterFile {
    /// By its number.
    Numbered(i64),
    /// By its id: its place may change, and its title is no file name.
    Special(i64),
}

const SPECIAL_PREFIX: &str = "special-";

impl ChapterFile {
    /// The chapter a file is of, by its name up to the extension; `None` for a file of something else.
    pub fn parse(name: &str) -> Option<Self> {
        match name.strip_prefix(SPECIAL_PREFIX) {
            Some(id) => id.parse().ok().map(Self::Special),
            None => name.parse().ok().map(Self::Numbered),
        }
    }
}

impl std::fmt::Display for ChapterFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Numbered(number) => write!(f, "{number}"),
            Self::Special(id) => write!(f, "{SPECIAL_PREFIX}{id}"),
        }
    }
}

/// The extension comes from the archive format of the settings.
pub fn chapter(save_point: &str, serie_id: i64, file: ChapterFile, format: ArchiveFormat) -> PathBuf {
    serie_folder(save_point, serie_id).join(format!("{file}.{}", format.extension()))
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
pub(crate) fn sorted_pages<R: Read + Seek>(archive: &mut ZipArchive<R>) -> Result<Vec<(usize, String)>, PageError> {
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

/// Where a page lies in its chapter archive.
#[derive(Clone, Copy, Debug)]
struct PageEntry {
    index: usize,
    media_type: &'static str,
}

/// A file's modification time and length: a cached page order counts only while both are the same.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    modified: SystemTime,
    length: u64,
}

impl Stamp {
    fn of(metadata: &Metadata) -> Self {
        Self {
            modified: metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            length: metadata.len(),
        }
    }
}

/// The page order of the chapter archives read last, so a page request neither decodes nor sorts the names of every
/// page again. Bounded: the least recently used chapter goes first.
#[derive(Default)]
pub struct PageIndexes {
    inner: Mutex<IndexesInner>,
}

#[derive(Default)]
struct IndexesInner {
    entries: HashMap<PathBuf, Indexed>,
    /// Counts the uses, to tell which entry was used last.
    clock: u64,
}

struct Indexed {
    stamp: Stamp,
    pages: Arc<[PageEntry]>,
    used: u64,
}

impl PageIndexes {
    /// The chapters whose page order is kept.
    const CAPACITY: usize = 64;

    fn get(&self, path: &Path, stamp: Stamp) -> Option<Arc<[PageEntry]>> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.clock += 1;
        let clock = inner.clock;
        let indexed = inner.entries.get_mut(path).filter(|indexed| indexed.stamp == stamp)?;
        indexed.used = clock;
        Some(indexed.pages.clone())
    }

    fn insert(&self, path: &Path, stamp: Stamp, pages: Arc<[PageEntry]>) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.clock += 1;
        let used = inner.clock;
        if inner.entries.len() >= Self::CAPACITY
            && !inner.entries.contains_key(path)
            && let Some(oldest) = inner
                .entries
                .iter()
                .min_by_key(|(_, indexed)| indexed.used)
                .map(|(path, _)| path.clone())
        {
            inner.entries.remove(&oldest);
        }
        inner.entries.insert(path.to_owned(), Indexed { stamp, pages, used });
    }
}

/// Blocking: answers the page `number` (from 0) with ETag and Last-Modified, those of its chapter archive: 304 when
/// the client's copy is current, without reading the archive.
pub fn serve_page(
    path: &Path,
    number: usize,
    request_headers: &HeaderMap,
    indexes: &PageIndexes,
) -> Result<Response, PageError> {
    let file = File::open(path)?;
    // Of the opened file: it stays the one read even if it is replaced meanwhile.
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(PageError::NoFile);
    }
    let validators = Validators::of(&metadata);
    if validators.is_current(request_headers) {
        return Ok((StatusCode::NOT_MODIFIED, validators.headers()).into_response());
    }

    let stamp = Stamp::of(&metadata);
    let mut archive = ZipArchive::new(BufReader::new(file))?;
    let pages = match indexes.get(path, stamp) {
        Some(pages) => pages,
        None => {
            let pages: Arc<[PageEntry]> = sorted_pages(&mut archive)?
                .into_iter()
                .map(|(index, name)| PageEntry {
                    index,
                    media_type: media_type_of(&name),
                })
                .collect();
            indexes.insert(path, stamp, pages.clone());
            pages
        }
    };
    let page = *pages.get(number).ok_or(PageError::NoPage)?;
    let mut entry = archive.by_index(page.index)?;
    let mut bytes = Vec::with_capacity(entry.size() as usize);
    entry.read_to_end(&mut bytes)?;
    let content_type = [(header::CONTENT_TYPE, HeaderValue::from_static(page.media_type))];
    Ok((validators.headers(), content_type, Body::from(bytes)).into_response())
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

/// Written beside the file then moved over it, so that whoever reads it meanwhile gets the old content or the new one,
/// and that a power cut leaves one of them whole. The caller holds the file, so that no other writes beside it. Blocking.
pub fn write_atomically(path: &Path, bytes: &[u8]) -> io::Result<()> {
    Staged::write(path, bytes, false)?.commit()
}

/// [`write_atomically`], for a file the server alone may read, from its creation on.
pub fn write_private_atomically(path: &Path, bytes: &[u8]) -> io::Result<()> {
    Staged::write(path, bytes, true)?.commit()
}

/// The next content of a file, on the disk beside it until [`commit`](Self::commit); removed if that never comes.
pub struct Staged {
    path: PathBuf,
    /// Always the same name for a file: one left by a crash is overwritten by the next write.
    temporary: PathBuf,
    committed: bool,
}

impl Staged {
    /// Blocking. The caller holds the file until the commit.
    pub fn write(path: &Path, bytes: &[u8], private: bool) -> io::Result<Self> {
        let staged = Self {
            path: path.to_owned(),
            temporary: path.with_added_extension("tmp"),
            committed: false,
        };
        let mut options = File::options();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        if private {
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        let mut file = options.open(&staged.temporary)?;
        file.write_all(bytes)?;
        // Before the move: the name could otherwise reach the disk without the content.
        file.sync_all()?;
        Ok(staged)
    }

    /// [`commit`](Self::commit) under a name in the same folder that was not known when it was written. Blocking.
    pub fn commit_as(mut self, path: &Path) -> io::Result<()> {
        path.clone_into(&mut self.path);
        self.commit()
    }

    /// Moves it over the file. Blocking.
    pub fn commit(mut self) -> io::Result<()> {
        std::fs::rename(&self.temporary, &self.path)?;
        self.committed = true;
        // The move itself. Without it a power cut brings the previous file back, whole; not every file system can.
        if cfg!(unix)
            && let Some(folder) = self.path.parent()
            && let Err(error) = File::open(folder).and_then(|folder| folder.sync_all())
        {
            tracing::debug!(%error, "cannot flush a folder");
        }
        Ok(())
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_file(&self.temporary);
        }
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

/// What a client revalidates its copy of a file against: both change whenever the file is rewritten.
struct Validators {
    etag: String,
    modified: SystemTime,
}

impl Validators {
    fn of(metadata: &Metadata) -> Self {
        let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let since_epoch = modified.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
        Self {
            etag: format!("\"{:x}-{:x}\"", since_epoch.as_nanos(), metadata.len()),
            modified,
        }
    }

    /// Whether the client's copy is current. `If-Modified-Since` counts only without `If-None-Match`.
    fn is_current(&self, request: &HeaderMap) -> bool {
        match text(request, header::IF_NONE_MATCH) {
            Some(tags) => tags
                .split(',')
                .map(str::trim)
                .any(|tag| tag == "*" || tag.trim_start_matches("W/") == self.etag),
            None => text(request, header::IF_MODIFIED_SINCE)
                .and_then(|date| httpdate::parse_http_date(date).ok())
                .is_some_and(|date| seconds(self.modified) <= seconds(date)),
        }
    }

    /// Whether a range may be answered: with `If-Range`, only if the client's part is of this very file.
    fn allows_range(&self, request: &HeaderMap) -> bool {
        text(request, header::IF_RANGE)
            .is_none_or(|validator| validator == self.etag || validator == httpdate::fmt_http_date(self.modified))
    }

    fn headers(&self) -> [(HeaderName, HeaderValue); 3] {
        [
            (header::ETAG, header_value(&self.etag)),
            (
                header::LAST_MODIFIED,
                header_value(&httpdate::fmt_http_date(self.modified)),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("private, no-cache")),
        ]
    }
}

fn text(headers: &HeaderMap, name: HeaderName) -> Option<&str> {
    headers.get(name)?.to_str().ok()
}

fn header_value(value: &str) -> HeaderValue {
    HeaderValue::from_str(value).expect("ASCII header")
}

/// HTTP dates have no fraction of a second.
fn seconds(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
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
    let validators = Validators::of(&metadata);
    if validators.is_current(request_headers) {
        return Ok(Some((StatusCode::NOT_MODIFIED, validators.headers()).into_response()));
    }

    let bytes = match tokio::fs::read(path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let content_type = [(header::CONTENT_TYPE, HeaderValue::from_static(sniff_media_type(&bytes)))];
    Ok(Some(
        (validators.headers(), content_type, Body::from(bytes)).into_response(),
    ))
}

/// What a `Range` header asks of a file.
#[derive(Debug, PartialEq, Eq)]
enum ByteRange {
    /// All of it: no usable range. Several ranges at once are not served as such.
    Whole,
    /// From the first to the last byte, both included.
    Part(u64, u64),
    /// Starts past the end.
    Unsatisfiable,
}

fn byte_range(value: &str, length: u64) -> ByteRange {
    let number = |digits: &str| {
        let valid = !digits.is_empty() && digits.bytes().all(|digit| digit.is_ascii_digit());
        valid.then(|| digits.parse::<u64>().ok()).flatten()
    };
    let Some((first, last)) = value
        .strip_prefix("bytes=")
        .and_then(|range| range.trim().split_once('-'))
    else {
        return ByteRange::Whole;
    };
    if first.is_empty() {
        // The last `n` bytes.
        return match number(last) {
            Some(0) => ByteRange::Unsatisfiable,
            Some(_) if length == 0 => ByteRange::Unsatisfiable,
            Some(n) => ByteRange::Part(length.saturating_sub(n), length - 1),
            None => ByteRange::Whole,
        };
    }
    let (Some(first), true) = (number(first), last.is_empty() || number(last).is_some()) else {
        return ByteRange::Whole;
    };
    let last = number(last);
    if last.is_some_and(|last| last < first) {
        ByteRange::Whole
    } else if first >= length {
        ByteRange::Unsatisfiable
    } else {
        ByteRange::Part(first, last.map_or(length - 1, |last| last.min(length - 1)))
    }
}

/// Streams a file of the disk, with ETag and Last-Modified: 304 when the client's copy is current, one byte range
/// (206, or 416 past the end) so a large download can be resumed. None when the file does not exist.
pub async fn serve_file(
    path: &Path,
    content_type: &'static str,
    request_headers: &HeaderMap,
) -> std::io::Result<Option<Response>> {
    let mut file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    // Of the opened file: it stays the one sent even if it is replaced meanwhile.
    let metadata = file.metadata().await?;
    if !metadata.is_file() {
        return Ok(None);
    }
    let validators = Validators::of(&metadata);
    if validators.is_current(request_headers) {
        return Ok(Some((StatusCode::NOT_MODIFIED, validators.headers()).into_response()));
    }

    let length = metadata.len();
    let range = text(request_headers, header::RANGE)
        .filter(|_| validators.allows_range(request_headers))
        .map_or(ByteRange::Whole, |value| byte_range(value, length));
    let (status, first, size, content_range) = match range {
        ByteRange::Whole => (StatusCode::OK, 0, length, None),
        ByteRange::Part(first, last) => (
            StatusCode::PARTIAL_CONTENT,
            first,
            last - first + 1,
            Some(format!("bytes {first}-{last}/{length}")),
        ),
        ByteRange::Unsatisfiable => {
            let content_range = [(header::CONTENT_RANGE, header_value(&format!("bytes */{length}")))];
            return Ok(Some((StatusCode::RANGE_NOT_SATISFIABLE, content_range).into_response()));
        }
    };
    file.seek(SeekFrom::Start(first)).await?;
    let body = Body::from_stream(ReaderStream::new(file.take(size)));
    let mut response = (status, validators.headers(), body).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Some(content_range) = content_range {
        headers.insert(header::CONTENT_RANGE, header_value(&content_range));
    }
    Ok(Some(response))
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
    fn a_file_is_replaced_by_the_commit_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("1.cbz");
        write_atomically(&path, b"old").unwrap();

        let staged = Staged::write(&path, b"new", false).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        drop(staged);
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            1,
            "nothing is left beside"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"old");

        Staged::write(&path, b"new", false).unwrap().commit().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_private_file_is_readable_by_the_server_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("backup.json");
        write_private_atomically(&path, b"key").unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn a_chapter_file_is_known_by_its_name() {
        for file in [ChapterFile::Numbered(12), ChapterFile::Special(1 << 30)] {
            assert_eq!(ChapterFile::parse(&file.to_string()), Some(file));
        }
        assert_eq!(ChapterFile::parse("poster"), None);
        assert_eq!(ChapterFile::parse("special-"), None);
    }

    #[test]
    fn paths_take_their_extension_from_the_settings() {
        assert_eq!(
            chapter("/save", 3, ChapterFile::Numbered(12), ArchiveFormat::Cbz),
            Path::new("/save").join("3").join("12.cbz")
        );
        assert_eq!(chapter_page(4, ImageFormat::Webp), "4.webp");
        assert_eq!(chapter_page(0, ImageFormat::Jpeg), "0.jpeg");
    }

    #[test]
    fn reads_one_byte_range() {
        use ByteRange::{Part, Unsatisfiable, Whole};
        for (value, expected) in [
            ("bytes=0-3", Part(0, 3)),
            ("bytes=4-", Part(4, 9)),
            ("bytes=4-100", Part(4, 9)),
            ("bytes=-3", Part(7, 9)),
            ("bytes=-30", Part(0, 9)),
            ("bytes=10-", Unsatisfiable),
            ("bytes=-0", Unsatisfiable),
            ("bytes=5-4", Whole),
            ("bytes=0-1,3-4", Whole),
            ("bytes=+1-2", Whole),
            ("bytes=-", Whole),
            ("items=0-1", Whole),
        ] {
            assert_eq!(byte_range(value, 10), expected, "{value}");
        }
        assert_eq!(byte_range("bytes=-1", 0), Unsatisfiable);
    }

    fn write_chapter(path: &Path, pages: &[(&str, &[u8])], modified: SystemTime) {
        let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
        let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for (name, bytes) in pages {
            zip.start_file(*name, options).unwrap();
            std::io::Write::write_all(&mut zip, bytes).unwrap();
        }
        zip.finish().unwrap().set_modified(modified).unwrap();
    }

    fn body_of(response: Response) -> Vec<u8> {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let body = runtime.block_on(axum::body::to_bytes(response.into_body(), usize::MAX));
        body.unwrap().to_vec()
    }

    #[test]
    fn a_rewritten_chapter_is_indexed_again() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("1.cbz");
        let indexes = PageIndexes::default();
        let page = |number| body_of(serve_page(&path, number, &HeaderMap::new(), &indexes).unwrap());

        let modified = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        write_chapter(&path, &[("10.png", b"ten"), ("2.png", b"two")], modified);
        assert_eq!(page(0), b"two");
        assert_eq!(page(1), b"ten");

        // Same length, names swapped: only the modification time tells.
        write_chapter(&path, &[("2.png", b"ten"), ("10.png", b"two")], modified);
        assert_eq!(page(0), b"two", "the cached order, still current by its stamp");
        write_chapter(
            &path,
            &[("2.png", b"ten"), ("10.png", b"two")],
            modified + std::time::Duration::from_secs(1),
        );
        assert_eq!(page(0), b"ten");
        assert!(matches!(
            serve_page(&path, 2, &HeaderMap::new(), &indexes),
            Err(PageError::NoPage)
        ));
    }

    #[test]
    fn the_least_recently_used_chapter_goes_first() {
        let indexes = PageIndexes::default();
        let stamp = Stamp {
            modified: SystemTime::UNIX_EPOCH,
            length: 1,
        };
        let path = |number: usize| PathBuf::from(format!("{number}.cbz"));
        for number in 0..PageIndexes::CAPACITY {
            indexes.insert(&path(number), stamp, Arc::new([]));
        }
        assert!(indexes.get(&path(0), stamp).is_some());
        indexes.insert(&path(PageIndexes::CAPACITY), stamp, Arc::new([]));
        assert!(indexes.get(&path(0), stamp).is_some());
        assert!(indexes.get(&path(1), stamp).is_none());
        assert!(indexes.get(&path(PageIndexes::CAPACITY), stamp).is_some());
    }

    #[test]
    fn sniffs_formats() {
        assert_eq!(sniff_media_type(&[0xFF, 0xD8, 0xFF, 0xE0]), "image/jpeg");
        assert_eq!(sniff_media_type(b"RIFF\0\0\0\0WEBPVP8 "), "image/webp");
        assert_eq!(sniff_media_type(b"\x89PNG\r\n"), "image/png");
    }
}
