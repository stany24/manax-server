//! Deleting a save point: its series are moved to the other save points first, one at a time, on a thread of its own.
//! A file is only deleted once its copy was flushed to the disk and compared with it.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use diesel::prelude::*;
use manax_library::dto::save_point::SavePointDeletionDto;
use manax_library::logging::LogName;
use manax_library::notification::Notification;
use tokio::runtime::Handle;

use super::disk;
use crate::backup::journal;
use crate::error::{ApiError, ApiResult};
use crate::files;
use crate::hub::Audience;
use crate::schema::{every_chapter, save_points, series};
use crate::state::AppState;
use crate::visibility::{Visibility, visible_series};

/// The folder is copied again while the serie is written to, so that little is left to copy once it is held.
const UNHELD_PASSES: u32 = 3;

/// How long the files of a moved serie are left where they were: a request that found the serie there just before it
/// moved still opens them meanwhile.
const SOURCE_DELETION_DELAY: Duration = Duration::from_secs(2);

/// How far the running deletion went. Only one runs at a time, as each counts on the free space of the other save
/// points. No new serie may be created on its save point.
#[derive(Clone, Default)]
pub struct SavePointDeletions(Arc<Mutex<Option<SavePointDeletionDto>>>);

impl SavePointDeletions {
    pub fn current(&self) -> Option<SavePointDeletionDto> {
        self.lock().clone()
    }

    fn lock(&self) -> MutexGuard<'_, Option<SavePointDeletionDto>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Starts deleting the save point, unless a deletion runs already. `sizes` are those already measured, by serie id.
pub fn start(state: &AppState, id: i64, path: String, sizes: HashMap<i64, u64>) -> bool {
    let progress = SavePointDeletionDto {
        save_point_id: id,
        path,
        moved_series: 0,
        total_series: 0,
    };
    {
        let mut current = state.save_point_deletions.lock();
        if current.is_some() {
            return false;
        }
        *current = Some(progress.clone());
    }
    let mover = Mover {
        state: state.clone(),
        runtime: Handle::current(),
        source: PathBuf::from(&progress.path),
        progress,
        sizes,
        leftovers: Leftovers::default(),
    };
    // Not a Tokio blocking thread: the shutdown would wait for it however long it takes.
    std::thread::spawn(move || mover.run());
    true
}

/// The save points among these `(id, path)` the series of the one at `source` can go to: those whose folder is there,
/// and not nested in it or the other way round, where the folders of their series would be mixed up.
pub fn targets_of(source: &Path, others: Vec<(i64, String)>) -> Vec<(i64, PathBuf)> {
    let source = disk::resolve_links(source);
    others
        .into_iter()
        .map(|(id, path)| (id, PathBuf::from(path)))
        .filter(|(_, path)| {
            let resolved = disk::resolve_links(path);
            path.is_dir()
                && !disk::is_same_or_inside(&resolved, &source)
                && !disk::is_same_or_inside(&source, &resolved)
        })
        .collect()
}

/// Bytes taken by the files under a folder, none when it is missing. What cannot be read, or is deleted while the
/// folder is walked, is not counted. Gives up once `stop` is set.
pub fn size_of(folder: &Path, stop: &AtomicBool) -> u64 {
    let Ok(entries) = fs::read_dir(folder) else {
        return 0;
    };
    let mut size = 0u64;
    for entry in entries.flatten() {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => size = size.saturating_add(size_of(&entry.path(), stop)),
            Ok(_) => size = size.saturating_add(fs::metadata(entry.path()).map_or(0, |metadata| metadata.len())),
            Err(_) => {}
        }
    }
    size
}

/// Left free on a disk receiving series, so that it never fills up to the last byte.
pub fn headroom(state: &AppState) -> u64 {
    u64::from(state.limits.current().disk_headroom_mb) * 1024 * 1024
}

/// Whether series of these sizes fit on the disks of the targets, `headroom` bytes left free on each.
pub fn can_hold(source: &Path, targets: &[(i64, PathBuf)], sizes: impl Iterator<Item = u64>, headroom: u64) -> bool {
    let free: BTreeMap<String, u64> = targets
        .iter()
        .map(|(_, path)| (disk::disk_of(path), available(path)))
        .collect();
    fits(sizes.collect(), &disk::disk_of(source), free, headroom)
}

/// Moved one after the other from `source`, the largest first, each to the disk with the most free space left. A serie
/// is copied before it is deleted, so it needs room even on its own disk, which gets it back afterwards.
fn fits(mut sizes: Vec<u64>, source: &str, mut free: BTreeMap<String, u64>, headroom: u64) -> bool {
    sizes.sort_unstable_by(|a, b| b.cmp(a));
    for size in sizes {
        let Some(space) = free.values_mut().max() else {
            return false;
        };
        if space.checked_sub(headroom).is_none_or(|room| room < size) {
            return false;
        }
        *space -= size;
        // On another disk, the source gains what left it; on its own, it gets back what the copy took.
        if let Some(space) = free.get_mut(source) {
            *space = space.saturating_add(size);
        }
    }
    true
}

fn available(path: &Path) -> u64 {
    disk::space(path).map_or(0, |space| space.available)
}

/// Whether the serie could not be moved to a target for a reason another one may not have.
enum Failure {
    Target(io::Error),
    Deletion(ApiError),
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::Target(error)
    }
}

impl From<ApiError> for Failure {
    fn from(error: ApiError) -> Self {
        Self::Deletion(error)
    }
}

/// A file as it was when copied.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Version {
    length: u64,
    modified: SystemTime,
}

impl Version {
    fn of(path: &Path) -> io::Result<Self> {
        let metadata = fs::metadata(path)?;
        Ok(Self {
            length: metadata.len(),
            modified: metadata.modified()?,
        })
    }
}

/// The files copied and checked, by their path relative to the serie folder.
type Copied = HashMap<PathBuf, Version>;

struct Mover {
    state: AppState,
    runtime: Handle,
    source: PathBuf,
    progress: SavePointDeletionDto,
    sizes: HashMap<i64, u64>,
    leftovers: Leftovers,
}

impl Mover {
    fn run(mut self) {
        let id = self.progress.save_point_id;
        let deleted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.delete()));
        // The files of the moved series are gone before it is told.
        self.leftovers.delete_all();
        let deleted = match deleted {
            Ok(Ok(deleted)) => deleted,
            Ok(Err(error)) => {
                tracing::error!(code = ?error.code, "deleting save point {id} failed");
                false
            }
            // Logged by the panic hook.
            Err(_) => false,
        };
        // Over before it is told, so that a client asking right away does not find it still running.
        *self.state.save_point_deletions.lock() = None;
        let notification = if deleted {
            tracing::info!(
                "save point {id} deleted after moving {} series",
                self.progress.moved_series
            );
            Notification::SavePointDeleted(self.progress)
        } else {
            Notification::SavePointDeletionFailed(self.progress)
        };
        self.state.hub.notify(Audience::Owner, notification);
    }

    fn delete(&mut self) -> ApiResult<bool> {
        loop {
            // Listed again once those are moved: a serie created on it just before the deletion started may only have
            // been saved since.
            let remaining = self.remaining_series()?;
            if remaining.is_empty() {
                if self.delete_if_empty()? {
                    return Ok(true);
                }
                continue;
            }
            self.progress.total_series = self.progress.moved_series + remaining.len() as i32;
            self.publish();
            for (serie_id, size) in remaining {
                self.leftovers.delete_due();
                if !self.move_serie(serie_id, size)? {
                    return Ok(false);
                }
                self.progress.moved_series += 1;
                self.publish();
            }
        }
    }

    fn publish(&self) {
        *self.state.save_point_deletions.lock() = Some(self.progress.clone());
        self.state.hub.notify(
            Audience::Owner,
            Notification::SavePointDeletionProgress(self.progress.clone()),
        );
    }

    fn query<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut crate::db::Connection) -> ApiResult<T> + Send + 'static,
    ) -> ApiResult<T> {
        self.runtime.block_on(self.state.db.run(work))
    }

    fn folder_in(&self, save_point: &Path, serie_id: i64) -> PathBuf {
        files::serie_folder(&save_point.to_string_lossy(), serie_id)
    }

    /// Those without a folder first, while the folders of the others still show that the disk is there, then the
    /// largest first, as the free space was checked for.
    fn remaining_series(&self) -> ApiResult<Vec<(i64, u64)>> {
        let id = self.progress.save_point_id;
        let ids: Vec<i64> = self.query(move |connection| {
            Ok(visible_series(Visibility::Everything)
                .filter(series::save_point_id.eq(id))
                .select(series::id)
                .load(connection)?)
        })?;
        let mut remaining: Vec<(bool, i64, u64)> = ids
            .into_iter()
            .map(|serie_id| {
                let folder = self.folder_in(&self.source, serie_id);
                let size = match self.sizes.get(&serie_id) {
                    Some(size) => *size,
                    None => size_of(&folder, &AtomicBool::new(false)),
                };
                (folder.is_dir(), serie_id, size)
            })
            .collect();
        remaining.sort_by_key(|(exists, _, size)| (*exists, std::cmp::Reverse(*size)));
        Ok(remaining.into_iter().map(|(_, id, size)| (id, size)).collect())
    }

    /// Deleting a save point deletes its series, so the statement itself checks that none is left on it.
    fn delete_if_empty(&self) -> ApiResult<bool> {
        let id = self.progress.save_point_id;
        self.query(move |connection| {
            connection.immediate_transaction(|connection| {
                let left: i64 = visible_series(Visibility::Everything)
                    .filter(series::save_point_id.eq(id))
                    .count()
                    .get_result(connection)?;
                if left > 0 {
                    return Ok(false);
                }
                diesel::delete(save_points::table.find(id)).execute(connection)?;
                Ok(true)
            })
        })
    }

    fn is_on_source(&self, serie_id: i64) -> ApiResult<bool> {
        let id = self.progress.save_point_id;
        self.query(move |connection| {
            let count: i64 = visible_series(Visibility::Everything)
                .filter(series::id.eq(serie_id))
                .filter(series::save_point_id.eq(id))
                .count()
                .get_result(connection)?;
            Ok(count > 0)
        })
    }

    /// A serie whose folder is gone while it has files is on a disk that may only be unplugged, which leaves its mount
    /// point behind, missing or empty: none of its files must be taken for no file.
    fn is_reachable(&self, serie_id: i64, had_files: bool) -> ApiResult<bool> {
        let folder = self.folder_in(&self.source, serie_id);
        if folder.is_dir() {
            return Ok(true);
        }
        let reachable = !had_files
            && has_entries(&self.source)
            && self.query(move |connection| {
                let count: i64 = every_chapter::table
                    .filter(every_chapter::serie_id.eq(serie_id))
                    .count()
                    .get_result(connection)?;
                Ok(count == 0)
            })?;
        if !reachable {
            tracing::error!(
                serie = serie_id,
                "{} cannot be reached: the disk of its save point may be unplugged",
                LogName::path(folder.to_string_lossy())
            );
        }
        Ok(reachable)
    }

    /// Those with room for the serie, the most free space first. A folder already there for it, left by something
    /// else, is neither mixed with the copy nor deleted to make room for it.
    fn targets_for(&self, serie_id: i64, size: u64) -> ApiResult<Vec<(i64, PathBuf)>> {
        let id = self.progress.save_point_id;
        let others: Vec<(i64, String)> = self.query(move |connection| {
            Ok(save_points::table
                .filter(save_points::id.ne(id))
                .select((save_points::id, save_points::path))
                .load(connection)?)
        })?;
        let headroom = headroom(&self.state);
        let mut targets: Vec<(u64, i64, PathBuf)> = targets_of(&self.source, others)
            .into_iter()
            .map(|(id, path)| (available(&path), id, path))
            .filter(|(free, _, path)| {
                if free.checked_sub(headroom).is_none_or(|room| room < size) {
                    return false;
                }
                let folder = self.folder_in(path, serie_id);
                let taken = folder.is_file() || has_entries(&folder);
                if taken {
                    tracing::warn!(
                        "{} already exists and is not empty: nothing is moved there",
                        LogName::path(folder.to_string_lossy())
                    );
                }
                !taken
            })
            .collect();
        targets.sort_by_key(|(free, _, _)| std::cmp::Reverse(*free));
        Ok(targets.into_iter().map(|(_, id, path)| (id, path)).collect())
    }

    /// Moves the folder of the serie to the first target that takes it. False when it could not be moved, in which
    /// case it is left where it was.
    fn move_serie(&mut self, serie_id: i64, size: u64) -> ApiResult<bool> {
        // Deleted since it was listed.
        if !self.is_on_source(serie_id)? {
            return Ok(true);
        }
        if !self.is_reachable(serie_id, false)? {
            return Ok(false);
        }
        let targets = self.targets_for(serie_id, size)?;
        if targets.is_empty() {
            tracing::error!(serie = serie_id, "no save point has room for its {size} bytes");
            return Ok(false);
        }
        let from = self.folder_in(&self.source, serie_id);
        for (target_id, target) in targets {
            let to = self.folder_in(&target, serie_id);
            let (from_name, to_name) = (
                LogName::path(from.to_string_lossy()),
                LogName::path(to.to_string_lossy()),
            );
            let mut copied = Copied::new();
            let mut switched = false;
            let moved = self.move_to(serie_id, target_id, &from, &to, &mut copied, &mut switched);
            // The folder was missing or empty before the copy, so all it holds is from it.
            if !switched
                && let Err(error) = fs::remove_dir_all(&to)
                && error.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!(%error, "deleting {to_name} failed");
            }
            match moved {
                Ok(moved) => {
                    if switched {
                        // Nothing is written there anymore: whoever holds the folder now finds the serie on the other
                        // save point.
                        self.leftovers.add(from.clone(), copied);
                        tracing::info!(serie = serie_id, "moved from {from_name} to {to_name}");
                    }
                    return Ok(moved);
                }
                Err(Failure::Deletion(error)) => return Err(error),
                Err(Failure::Target(error)) => {
                    if !self.is_on_source(serie_id)? {
                        return Ok(true);
                    }
                    tracing::error!(serie = serie_id, %error, "moving from {from_name} to {to_name} failed");
                }
            }
        }
        Ok(false)
    }

    /// Copies the folder while it may still be written to, then, with the folder held, brings the copy up to date and
    /// points the serie to it. The folder is only held for that last part, so writing to the serie waits for little.
    fn move_to(
        &self,
        serie_id: i64,
        target_id: i64,
        from: &Path,
        to: &Path,
        copied: &mut Copied,
        switched: &mut bool,
    ) -> Result<bool, Failure> {
        for _ in 0..UNHELD_PASSES {
            if !copy_changes(from, to, copied, false)? {
                break;
            }
        }
        let _held = self.runtime.block_on(self.state.serie_folders.acquire(serie_id));
        // Deleted while it was copied, its folder with it.
        if !self.is_on_source(serie_id)? {
            return Ok(true);
        }
        if !self.is_reachable(serie_id, !copied.is_empty())? {
            return Ok(false);
        }
        copy_changes(from, to, copied, true)?;
        sync_folders(to)?;
        self.query(move |connection| {
            diesel::update(series::table.find(serie_id))
                .set(series::save_point_id.eq(target_id))
                .execute(connection)?;
            // What it leaves behind goes from the backup at the next full compare.
            journal::serie_changed(connection, target_id, serie_id)?;
            Ok(())
        })?;
        *switched = true;
        Ok(true)
    }
}

fn has_entries(folder: &Path) -> bool {
    fs::read_dir(folder).is_ok_and(|mut entries| entries.next().is_some())
}

/// The folders and files under `root`, relative to it. A link to a folder is refused: following it would move, then
/// delete, files that are not the serie's.
fn walk(root: &Path) -> io::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let (mut folders, mut found) = (Vec::new(), Vec::new());
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        for entry in fs::read_dir(root.join(&relative))? {
            let entry = entry?;
            let child = relative.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_dir() {
                folders.push(child.clone());
                pending.push(child);
            } else if kind.is_symlink() && entry.path().is_dir() {
                return Err(io::Error::other(format!(
                    "{} is a link to a folder, which is not moved",
                    LogName::path(entry.path().to_string_lossy())
                )));
            } else {
                found.push(child);
            }
        }
    }
    Ok((folders, found))
}

/// Brings the copy up to date with the folder: the files missing from `copied`, or changed since they were copied, are
/// copied and checked, and those no longer in the folder go from the copy. Until the folder is `held`, a file being
/// written to or deleted is left for later. False when the copy was already up to date.
fn copy_changes(from: &Path, to: &Path, copied: &mut Copied, held: bool) -> io::Result<bool> {
    fs::create_dir_all(to)?;
    let mut changed = false;
    let mut present = HashSet::new();
    if from.is_dir() {
        let (folders, found) = walk(from)?;
        for folder in folders {
            fs::create_dir_all(to.join(folder))?;
        }
        for relative in found {
            present.insert(relative.clone());
            let source = from.join(&relative);
            let version = match Version::of(&source) {
                Ok(version) => version,
                Err(_) if !held => continue,
                Err(error) => return Err(error),
            };
            if copied.get(&relative) == Some(&version) {
                continue;
            }
            changed = true;
            copied.remove(&relative);
            if copy_checked(&source, &to.join(&relative), &version, held)? {
                copied.insert(relative, version);
            }
        }
    } else if !copied.is_empty() {
        // Its files were not deleted with the folder held: its disk is gone.
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "the folder of the serie is gone",
        ));
    }
    for relative in walk(to)?.1 {
        if present.contains(&relative) {
            continue;
        }
        fs::remove_file(to.join(&relative))?;
        copied.remove(&relative);
        changed = true;
    }
    Ok(changed)
}

/// False when the file is being written to or deleted, until the folder is held.
fn copy_checked(source: &Path, destination: &Path, version: &Version, held: bool) -> io::Result<bool> {
    let mut input = match File::open(source) {
        Ok(input) => input,
        Err(_) if !held => return Ok(false),
        Err(error) => return Err(error),
    };
    let mut output = File::create(destination)?;
    io::copy(&mut input, &mut output)?;
    // The validators clients cache posters and chapters with are made from it.
    output.set_modified(version.modified)?;
    // On the disk itself and not only in its cache, before the source can be deleted.
    output.sync_all()?;
    drop(output);
    input.rewind()?;
    if same_content(input, File::open(destination)?)? {
        return Ok(true);
    }
    if !held && Version::of(source).ok().as_ref() != Some(version) {
        return Ok(false);
    }
    Err(io::Error::other("a copy differs from its source"))
}

fn same_content(mut first: impl Read, mut second: impl Read) -> io::Result<bool> {
    let (mut a, mut b) = (vec![0; 64 * 1024], vec![0; 64 * 1024]);
    loop {
        let read = fill(&mut first, &mut a)?;
        let other = fill(&mut second, &mut b)?;
        if a[..read] != b[..other] {
            return Ok(false);
        }
        if read == 0 {
            return Ok(true);
        }
    }
}

/// Reads until the buffer is full or the end.
fn fill(reader: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

/// Flushes the entries of the copy and of the folder holding it, which a flush of the files does not cover.
fn sync_folders(root: &Path) -> io::Result<()> {
    if cfg!(unix) {
        for folder in walk(root)?.0 {
            File::open(root.join(folder))?.sync_all()?;
        }
        File::open(root)?.sync_all()?;
        if let Some(parent) = root.parent() {
            File::open(parent)?.sync_all()?;
        }
    }
    Ok(())
}

/// The source files of the moved series, waiting to be deleted.
#[derive(Default)]
struct Leftovers(VecDeque<(Instant, PathBuf, Copied)>);

impl Leftovers {
    fn add(&mut self, folder: PathBuf, copied: Copied) {
        self.0
            .push_back((Instant::now() + SOURCE_DELETION_DELAY, folder, copied));
    }

    fn delete_due(&mut self) {
        while self.0.front().is_some_and(|(due, _, _)| *due <= Instant::now()) {
            if let Some((_, folder, copied)) = self.0.pop_front() {
                delete_copied(&folder, &copied);
            }
        }
    }

    /// Waits for those not due yet.
    fn delete_all(&mut self) {
        while let Some((due, folder, copied)) = self.0.pop_front() {
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
            delete_copied(&folder, &copied);
        }
    }
}

/// Only the files checked against their copy and left as they were since: anything else stays.
fn delete_copied(folder: &Path, copied: &Copied) {
    for (relative, version) in copied {
        let path = folder.join(relative);
        match Version::of(&path) {
            Ok(current) if current == *version => {
                if let Err(error) = fs::remove_file(&path) {
                    tracing::warn!(%error, "deleting {} failed", LogName::path(path.to_string_lossy()));
                }
            }
            Ok(_) => tracing::warn!(
                "{} changed after it was copied and was left in place",
                LogName::path(path.to_string_lossy())
            ),
            Err(_) => {}
        }
    }
    delete_empty_folders(folder);
}

/// Never recursive on files: fails on anything left in them.
fn delete_empty_folders(folder: &Path) {
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            delete_empty_folders(&entry.path());
        }
    }
    if let Err(error) = fs::remove_dir(folder) {
        tracing::warn!(%error, "deleting {} failed", LogName::path(folder.to_string_lossy()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1024 * 1024 * 1024;
    const HEADROOM: u64 = 100 * 1024 * 1024;

    fn free(disks: &[(&str, u64)]) -> BTreeMap<String, u64> {
        disks
            .iter()
            .map(|(disk, bytes)| ((*disk).to_owned(), bytes + HEADROOM))
            .collect()
    }

    #[test]
    fn series_fit_with_the_headroom_kept_free() {
        assert!(fits(vec![], "a", free(&[]), HEADROOM));
        assert!(!fits(vec![1], "a", free(&[]), HEADROOM));
        assert!(fits(vec![GB], "a", free(&[("b", GB)]), HEADROOM));
        assert!(!fits(vec![GB + 1], "a", free(&[("b", GB)]), HEADROOM));
        assert!(!fits(vec![3 * GB, 3 * GB], "a", free(&[("b", 5 * GB)]), HEADROOM));
    }

    #[test]
    fn the_source_disk_gets_each_moved_serie_back_and_the_largest_go_first() {
        assert!(fits(vec![3 * GB, 3 * GB], "a", free(&[("a", 3 * GB)]), HEADROOM));
        assert!(fits(
            vec![3 * GB, 5 * GB],
            "a",
            free(&[("b", 5 * GB), ("c", 3 * GB)]),
            HEADROOM
        ));
    }

    #[test]
    fn only_unchanged_copied_files_are_deleted() {
        let dir = tempfile::TempDir::new().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        fs::create_dir_all(from.join("sub")).unwrap();
        fs::write(from.join("kept"), "one").unwrap();
        fs::write(from.join("sub/moved"), "two").unwrap();
        let mut copied = Copied::new();
        assert!(copy_changes(&from, &to, &mut copied, false).unwrap());
        assert!(!copy_changes(&from, &to, &mut copied, true).unwrap());
        assert_eq!(fs::read_to_string(to.join("sub/moved")).unwrap(), "two");

        fs::write(from.join("kept"), "changed").unwrap();
        delete_copied(&from, &copied);
        assert!(from.join("kept").exists());
        assert!(!from.join("sub").exists());

        assert!(copy_changes(&from, &to, &mut copied, true).unwrap());
        assert_eq!(fs::read_to_string(to.join("kept")).unwrap(), "changed");
        assert!(!to.join("sub/moved").exists());
    }
}
