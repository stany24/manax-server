//! Where series are stored: the save points, the disks they are on, and the lock on each serie's folder.

pub mod deletion;
pub mod disk;
pub mod id_locks;
pub mod serie_files;
pub mod serie_folders;

use std::path::Path;

pub use id_locks::IdLocks;
pub use serie_folders::{SERIE_FOLDER_WAIT, SerieFolder, SerieFolders};

/// The save point for a new serie, by id, among these `(id, path)`: the one on the disk with the most free space for
/// each used byte. One whose folder is missing is only taken when all are. The caller leaves out a save point being
/// deleted.
pub fn choose_save_point<'a>(save_points: impl IntoIterator<Item = (i64, &'a str)>) -> Option<i64> {
    best(save_points.into_iter().map(|(id, path)| {
        let path = Path::new(path);
        let exists = path.is_dir();
        (id, exists.then(|| disk::space(path)).flatten(), exists)
    }))
}

/// Missing folders score below any existing one, and one whose space cannot be told below any whose can.
fn best(candidates: impl Iterator<Item = (i64, Option<disk::Space>, bool)>) -> Option<i64> {
    candidates
        .map(|(id, space, exists)| {
            let score = match (exists, space) {
                (false, _) => -2.0,
                (true, None) => -1.0,
                (true, Some(space)) => space.free_ratio(),
            };
            (id, score)
        })
        .max_by(|(_, a), (_, b)| a.total_cmp(b))
        .map(|(id, _)| id)
}

#[cfg(test)]
mod tests {
    use super::disk::Space;
    use super::*;

    #[test]
    fn the_emptiest_disk_wins() {
        let full = Space {
            available: 100,
            used: 900,
        };
        let empty = Space {
            available: 500,
            used: 500,
        };
        assert_eq!(
            best([(1, Some(full), true), (2, Some(empty), true)].into_iter()),
            Some(2)
        );
    }

    #[test]
    fn a_missing_folder_is_only_taken_when_all_are() {
        let full = Space {
            available: 1,
            used: 1000,
        };
        assert_eq!(best([(1, None, false), (2, Some(full), true)].into_iter()), Some(2));
        assert_eq!(best([(1, None, false)].into_iter()), Some(1));
        assert_eq!(best(std::iter::empty()), None);
    }

    #[test]
    fn existing_folders_are_chosen_from_disk() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().to_string_lossy().into_owned();
        let missing = dir.path().join("missing").to_string_lossy().into_owned();
        assert_eq!(choose_save_point([(1, missing.as_str()), (2, path.as_str())]), Some(2));
    }
}
