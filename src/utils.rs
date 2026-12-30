//! Shared utility functions.

/// Truncate a string to at most `max_bytes` bytes, respecting UTF-8 char boundaries.
///
/// Unlike `&s[..max_bytes]`, this will never panic by splitting a multi-byte character.
/// Returns a String of at most `max_bytes` bytes.
pub fn truncate_str(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    // Find the last char boundary at or before max_bytes
    match s
        .char_indices()
        .take_while(|(idx, _)| *idx <= max_bytes)
        .last()
    {
        Some((idx, c)) => {
            let end = idx + c.len_utf8();
            if end <= max_bytes {
                s[..end].to_string()
            } else {
                s[..idx].to_string()
            }
        }
        None => String::new(),
    }
}

/// Replace the contents of the file at `path` so that a crash, a kill or a
/// full disk leaves the old file or the new one, never half of one.
///
/// The bytes go to a temporary file beside the target, are synced, and are
/// renamed over it. What the file was is kept: its permissions, and when
/// `path` is a symlink the link stays and its target is replaced. A file
/// that a rename would change is written in place instead, as before: one
/// with other hard links (they would keep the old text), one owned by
/// somebody else (it would change owner), a device or pipe, and a file in a
/// directory where no temporary file can be made or renamed (a read-only
/// directory, a single-file container mount).
pub fn write_atomic(path: &std::path::Path, contents: impl AsRef<[u8]>) -> std::io::Result<()> {
    use std::io::Write;
    let contents = contents.as_ref();
    let target = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => match std::fs::canonicalize(path) {
            Ok(target) => target,
            // A link to a file that does not exist yet: nothing to protect.
            Err(_) => return std::fs::write(path, contents),
        },
        _ => path.to_path_buf(),
    };
    let existing = std::fs::metadata(&target).ok();
    if existing.as_ref().is_some_and(|meta| !renaming_keeps(meta)) {
        return write_in_place(&target, contents);
    }

    let dir = match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => std::path::PathBuf::from("."),
    };
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let temporary = dir.join(format!(
        ".{name}.tmp-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        // Never wider than the file it replaces, not even for a moment.
        options.mode(
            existing
                .as_ref()
                .map_or(0o666, |meta| meta.permissions().mode() & 0o7777),
        );
    }
    let mut file = match options.open(&temporary) {
        Ok(file) => file,
        Err(error) if disk_is_full(&error) => return Err(error),
        Err(_) => return write_in_place(&target, contents),
    };
    let written = (|| {
        if let Some(meta) = &existing {
            // The umask took bits off; the file keeps the ones it had.
            file.set_permissions(meta.permissions())?;
        }
        file.write_all(contents)?;
        file.sync_all()
    })();
    drop(file);
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&temporary, &target) {
        let _ = std::fs::remove_file(&temporary);
        if disk_is_full(&error) {
            return Err(error);
        }
        return write_in_place(&target, contents);
    }
    #[cfg(unix)]
    if let Ok(dir) = std::fs::File::open(&dir) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Whether there is no room for a new file beside the old one. Writing in
/// place would then empty the old one and fail as well.
pub(crate) fn disk_is_full(error: &std::io::Error) -> bool {
    use std::io::ErrorKind::{QuotaExceeded, StorageFull};
    matches!(error.kind(), StorageFull | QuotaExceeded)
}

/// Whether replacing this file by a rename leaves it the same file to
/// everybody else.
fn renaming_keeps(meta: &std::fs::Metadata) -> bool {
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: `geteuid` has no preconditions and cannot fail.
        let me = unsafe { libc::geteuid() };
        if meta.nlink() > 1 || meta.uid() != me {
            return false;
        }
    }
    true
}

fn write_in_place(target: &std::path::Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::File::create(target)?;
    file.write_all(contents)?;
    // A device or a pipe cannot be synced; the data is written all the same.
    let _ = file.sync_all();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_full_disk_is_told_apart_from_a_rename_that_cannot_work() {
        let error = std::io::Error::from_raw_os_error;
        assert!(disk_is_full(&error(libc::ENOSPC)) && disk_is_full(&error(libc::EDQUOT)));
        for other in [libc::EACCES, libc::EROFS, libc::EBUSY, libc::EXDEV] {
            assert!(!disk_is_full(&error(other)));
        }
    }

    #[test]
    fn write_atomic_replaces_the_file_and_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        write_atomic(&path, "one").unwrap();
        write_atomic(&path, "two").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("a.txt")]);
        // A missing directory is an error, as with a plain write.
        assert!(write_atomic(&dir.path().join("missing").join("x"), "x").is_err());
        assert!(write_atomic(dir.path(), "x").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_keeps_mode_links_and_hard_links() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let mode = |path: &std::path::Path| std::fs::metadata(path).unwrap().mode() & 0o7777;

        for wanted in [0o600, 0o640, 0o755, 0o666] {
            let path = dir.path().join(format!("m{wanted:o}"));
            std::fs::write(&path, "old").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(wanted)).unwrap();
            write_atomic(&path, "new").unwrap();
            assert_eq!(mode(&path), wanted, "mode {wanted:o}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        }

        // Through a symlink: the link stays a link, its target changes.
        let real = dir.path().join("real.txt");
        let link = dir.path().join("link.txt");
        std::fs::write(&real, "old").unwrap();
        std::os::unix::fs::symlink("real.txt", &link).unwrap();
        write_atomic(&link, "new").unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "new");
        // A link to a file that is not there yet creates it.
        let dangling = dir.path().join("dangling");
        std::os::unix::fs::symlink("later.txt", &dangling).unwrap();
        write_atomic(&dangling, "made").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("later.txt")).unwrap(),
            "made"
        );

        // A second name for the same file sees the new text too.
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        std::fs::write(&first, "old").unwrap();
        std::fs::hard_link(&first, &second).unwrap();
        write_atomic(&first, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "new");
        assert_eq!(std::fs::metadata(&first).unwrap().nlink(), 2);

        // A device is written to, not replaced by a file.
        write_atomic(std::path::Path::new("/dev/null"), "x").unwrap();
        assert!(!std::fs::metadata("/dev/null").unwrap().is_file());
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_still_writes_where_no_temporary_file_can_be_made() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        let path = locked.join("a.txt");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = write_atomic(&path, "new");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        result.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
    }

    #[test]
    fn test_truncate_ascii() {
        assert_eq!(truncate_str("hello world", 5), "hello");
        assert_eq!(truncate_str("hello", 10), "hello");
        assert_eq!(truncate_str("hello", 5), "hello");
    }

    #[test]
    fn test_truncate_utf8_multibyte() {
        // "café" = c(1) a(1) f(1) é(2) = 5 bytes
        let s = "café";
        assert_eq!(truncate_str(s, 5), "café");
        // Truncate at byte 4 — splits é, should land at byte 3 (just "caf")
        assert_eq!(truncate_str(s, 4), "caf");
        assert_eq!(truncate_str(s, 3), "caf");
        assert_eq!(truncate_str(s, 2), "ca");
    }

    #[test]
    fn test_truncate_emoji() {
        // "🛡🎹" = 4 bytes each = 8 bytes total
        let s = "🛡🎹";
        assert_eq!(truncate_str(s, 8), "🛡🎹");
        assert_eq!(truncate_str(s, 5), "🛡");
        assert_eq!(truncate_str(s, 4), "🛡");
        assert_eq!(truncate_str(s, 3), "");
    }

    #[test]
    fn test_truncate_empty() {
        assert_eq!(truncate_str("", 0), "");
        assert_eq!(truncate_str("", 10), "");
    }

    #[test]
    fn test_truncate_zero() {
        assert_eq!(truncate_str("hello", 0), "");
    }
}
