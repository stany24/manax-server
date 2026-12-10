//! The disks the save points are on: which disk a path is on, and its space.

use std::path::{Component, Path, PathBuf};

const MOUNT_INFO: &str = "/proc/self/mountinfo";

/// Bytes of a disk, as `statvfs` tells them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Space {
    /// Free for the server: the blocks reserved for root are not counted.
    pub available: u64,
    /// Taken by files.
    pub used: u64,
}

impl Space {
    /// Free bytes for each used one: higher is emptier. An unused disk is the emptiest.
    pub fn free_ratio(self) -> f64 {
        if self.used == 0 {
            return f64::INFINITY;
        }
        self.available as f64 / self.used as f64
    }
}

/// The space of the disk the path is on, none when it cannot be told (missing path, or not on Unix).
#[cfg(unix)]
pub fn space(path: &Path) -> Option<Space> {
    let stat = rustix::fs::statvfs(path).ok()?;
    let block = stat.f_frsize;
    Some(Space {
        available: stat.f_bavail.saturating_mul(block),
        used: stat.f_blocks.saturating_sub(stat.f_bfree).saturating_mul(block),
    })
}

#[cfg(not(unix))]
pub fn space(_path: &Path) -> Option<Space> {
    None
}

/// The absolute path written one way: `.` and `..` folded, no trailing separator. Links are not followed.
pub fn normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                // Above the root is the root.
                if normalized.parent().is_some() {
                    normalized.pop();
                }
            }
            other => normalized.push(other),
        }
    }
    normalized
}

/// The absolute path with its links followed. A missing part, and what follows it, is kept as written.
pub fn resolve_links(path: &Path) -> PathBuf {
    let path = normalize(path);
    for ancestor in path.ancestors() {
        if let Ok(resolved) = std::fs::canonicalize(ancestor) {
            let rest = path.strip_prefix(ancestor).unwrap_or(Path::new(""));
            return if rest.as_os_str().is_empty() {
                resolved
            } else {
                resolved.join(rest)
            };
        }
    }
    path
}

/// Whether the path is the folder or lies under it, component by component: `/a/bc` is not inside `/a/b`.
pub fn is_same_or_inside(path: &Path, folder: &Path) -> bool {
    path.starts_with(folder)
}

/// What tells apart the disk a path is on. Save points on one disk share its free space, which must only be counted
/// once. On Linux it is the device of the mount the path is on, which the bind mounts of one disk (such as Docker
/// volumes) share, or the pool of a ZFS dataset; elsewhere the device of the path on Unix, else its root. Links are
/// followed.
pub fn disk_of(path: &Path) -> String {
    let resolved = resolve_links(path);
    if cfg!(target_os = "linux")
        && let Ok(mount_info) = std::fs::read_to_string(MOUNT_INFO)
        && let Some(device) = device_of(&resolved, &mount_info)
    {
        return device;
    }
    #[cfg(unix)]
    if let Ok(metadata) = std::fs::metadata(&resolved) {
        return std::os::unix::fs::MetadataExt::dev(&metadata).to_string();
    }
    resolved
        .ancestors()
        .last()
        .unwrap_or(&resolved)
        .to_string_lossy()
        .into_owned()
}

/// `major:minor` of the last mount over the path, in `/proc/self/mountinfo` format: one mounted later on the same point
/// hides those before it.
pub fn device_of(path: &Path, mount_info: &str) -> Option<String> {
    let mut device = None;
    let mut longest = 0;
    for line in mount_info.lines() {
        // id, parent id, major:minor, root, mount point, options, optional fields, "-", type, source, ...
        let fields: Vec<&str> = line.split(' ').collect();
        if fields.len() < 5 {
            continue;
        }
        let mount_point = PathBuf::from(unescape(fields[4]));
        let length = mount_point.components().count();
        if length < longest || !is_same_or_inside(path, &mount_point) {
            continue;
        }
        longest = length;
        device = Some(zfs_pool_of(&fields).unwrap_or_else(|| fields[2].to_owned()));
    }
    device
}

/// Each dataset of a pool has a device of its own, but they all share the free space of the pool.
fn zfs_pool_of(fields: &[&str]) -> Option<String> {
    let separator = 6 + fields.get(6..)?.iter().position(|field| *field == "-")?;
    if fields.get(separator + 1) != Some(&"zfs") {
        return None;
    }
    let source = unescape(fields.get(separator + 2)?);
    Some(format!("zfs:{}", source.split('/').next().unwrap_or_default()))
}

/// Spaces, tabs, new lines and backslashes are written as octal escapes (`\040`) in mountinfo.
fn unescape(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut unescaped = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escape = bytes
            .get(i + 1..i + 4)
            .filter(|digits| bytes[i] == b'\\' && digits.iter().all(|digit| (b'0'..=b'7').contains(digit)));
        match escape.and_then(|digits| u8::from_str_radix(std::str::from_utf8(digits).ok()?, 8).ok()) {
            Some(byte) => {
                unescaped.push(byte);
                i += 4;
            }
            None => {
                unescaped.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&unescaped).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOUNT_INFO: &str = "\
22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw
30 22 259:3 / /media/data rw,relatime shared:2 - ext4 /dev/nvme0n1p3 rw
31 22 259:3 /docker/volume /srv/volume rw,relatime shared:2 - ext4 /dev/nvme0n1p3 rw
40 22 0:50 / /tank/media rw,relatime shared:3 - zfs tank/media rw
41 22 0:51 / /tank/books rw,relatime shared:4 - zfs tank/books rw
50 22 8:1 / /mnt/my\\040disk rw,relatime - ext4 /dev/sda1 rw
51 50 8:17 / /mnt/my\\040disk rw,relatime - ext4 /dev/sdb1 rw";

    fn device(path: &str) -> Option<String> {
        device_of(Path::new(path), MOUNT_INFO)
    }

    #[test]
    fn the_device_is_the_one_of_the_deepest_mount() {
        assert_eq!(device("/home/user").as_deref(), Some("259:2"));
        assert_eq!(device("/media/data/manga").as_deref(), Some("259:3"));
        assert_eq!(device("/media/database").as_deref(), Some("259:2"));
    }

    #[test]
    fn bind_mounts_share_the_device_of_their_disk() {
        assert_eq!(device("/srv/volume/series"), device("/media/data"));
    }

    #[test]
    fn zfs_datasets_share_their_pool() {
        assert_eq!(device("/tank/media/a").as_deref(), Some("zfs:tank"));
        assert_eq!(device("/tank/books"), device("/tank/media"));
    }

    #[test]
    fn escaped_mount_points_are_read_and_the_last_mount_wins() {
        assert_eq!(device("/mnt/my disk/series").as_deref(), Some("8:17"));
    }

    #[test]
    fn paths_are_normalized() {
        assert_eq!(normalize(Path::new("/a/./b/../c/")), Path::new("/a/c"));
        assert_eq!(normalize(Path::new("/../a")), Path::new("/a"));
    }

    #[test]
    fn inside_is_by_component() {
        assert!(is_same_or_inside(Path::new("/a/b"), Path::new("/a/b")));
        assert!(is_same_or_inside(Path::new("/a/b/c"), Path::new("/a/b")));
        assert!(is_same_or_inside(Path::new("/a"), Path::new("/")));
        assert!(!is_same_or_inside(Path::new("/a/bc"), Path::new("/a/b")));
    }

    #[test]
    fn links_are_followed_and_missing_parts_kept() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir(root.join("real")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
            assert_eq!(resolve_links(&root.join("link/missing/x")), root.join("real/missing/x"));
        }
        assert_eq!(resolve_links(&root.join("real/./missing")), root.join("real/missing"));
    }

    #[test]
    fn the_free_ratio_prefers_emptier_disks() {
        let empty = Space { available: 10, used: 0 };
        let half = Space {
            available: 50,
            used: 50,
        };
        let full = Space {
            available: 100,
            used: 900,
        };
        assert!(empty.free_ratio() > half.free_ratio());
        assert!(half.free_ratio() > full.free_ratio());
    }

    #[cfg(unix)]
    #[test]
    fn the_space_of_an_existing_folder_is_read() {
        let dir = tempfile::TempDir::new().unwrap();
        assert!(space(dir.path()).is_some());
        assert_eq!(space(&dir.path().join("missing")), None);
    }
}
