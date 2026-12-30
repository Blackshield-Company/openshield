//! Config, data, and cache directories for OpenShield.
//!
//! Unix (Linux and macOS) follows the XDG Base Directory spec. Windows keeps
//! the `dirs` crate locations. Environment lookup is injectable so tests do
//! not mutate the process environment.

use std::path::{Path, PathBuf};

const APP: &str = "openshield";
#[cfg(any(test, target_os = "macos"))]
const MIGRATED_MARKER: &str = ".xdg-migrated";

#[derive(Clone, Copy)]
enum Base {
    Config,
    Data,
    Cache,
}

impl Base {
    fn xdg_var(self) -> &'static str {
        match self {
            Self::Config => "XDG_CONFIG_HOME",
            Self::Data => "XDG_DATA_HOME",
            Self::Cache => "XDG_CACHE_HOME",
        }
    }

    fn fallback_rel(self) -> &'static str {
        match self {
            Self::Config => ".config",
            Self::Data => ".local/share",
            Self::Cache => ".cache",
        }
    }
}

/// `$XDG_CONFIG_HOME/openshield`, or `~/.config/openshield` on unix.
/// Windows: the `dirs` crate config dir plus `openshield`.
pub fn config_dir() -> Option<PathBuf> {
    configured_dir(Base::Config)
}

/// `$XDG_DATA_HOME/openshield`, or `~/.local/share/openshield` on unix.
/// Windows: the `dirs` crate data dir plus `openshield`.
pub fn data_dir() -> Option<PathBuf> {
    configured_dir(Base::Data)
}

/// `$XDG_CACHE_HOME/openshield`, or `~/.cache/openshield` on unix.
/// Windows: the `dirs` crate cache dir plus `openshield`.
pub fn cache_dir() -> Option<PathBuf> {
    configured_dir(Base::Cache)
}

/// Unit tests get folders of their own under `target/`. Run in the
/// developer's home they rewrote the real `config.toml` and `security.toml`
/// and added rows to the real `memory.db`.
#[cfg(test)]
fn configured_dir(base: Base) -> Option<PathBuf> {
    static ROOT: std::sync::LazyLock<PathBuf> = std::sync::LazyLock::new(|| {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("unit-test-home")
            .join(std::process::id().to_string())
    });
    Some(ROOT.join(base.fallback_rel()).join(APP))
}

#[cfg(all(not(test), any(windows, target_os = "android")))]
fn configured_dir(base: Base) -> Option<PathBuf> {
    let root = match base {
        Base::Config => dirs::config_dir(),
        Base::Data => dirs::data_dir(),
        Base::Cache => dirs::cache_dir(),
    };
    root.map(|path| path.join(APP))
}

#[cfg(all(not(test), unix, not(target_os = "android")))]
fn configured_dir(base: Base) -> Option<PathBuf> {
    base_dir_from(
        base,
        |key| std::env::var(key).ok(),
        dirs::home_dir().as_deref(),
    )
}

/// Resolve a user-supplied path. On Unix the portable default
/// `~/.config/openshield/...` is resolved against [`config_dir`] so
/// `XDG_CONFIG_HOME` is honored; anything else is tilde-expanded. Versions up
/// to 1.2.2 always took it literally, so a file that only exists there is used.
pub fn resolve_user_path(path: &str) -> PathBuf {
    #[cfg(all(unix, not(target_os = "android")))]
    if let Some(configured) = in_config_dir(path) {
        // Unit tests must not find the files of whoever runs them.
        if !cfg!(test) && !configured.exists() {
            let literal = PathBuf::from(shellexpand::tilde(path).as_ref());
            if literal.exists() {
                return literal;
            }
        }
        return configured;
    }
    PathBuf::from(shellexpand::tilde(path).as_ref())
}

/// Where `~/.config/openshield/...` is under [`config_dir`], on every system.
/// None for any other path.
pub(crate) fn in_config_dir(path: &str) -> Option<PathBuf> {
    let rest = path.strip_prefix("~/.config/openshield")?;
    if !rest.is_empty() && !rest.starts_with(['/', '\\']) {
        return None;
    }
    let rest = rest.trim_start_matches(['/', '\\']);
    config_dir().map(|dir| if rest.is_empty() { dir } else { dir.join(rest) })
}

/// Move the files older versions kept under `~/Library` on macOS into the
/// XDG directories. Never fatal: errors are logged. Runs once per home, not
/// once per data directory. Never overwrites: a file that exists on both
/// sides stays where it is and is named in a warning. The old path is left
/// as a symlink, or a `MOVED_TO_XDG.txt` note if none can be created.
///
/// Only macOS moves anything. On other systems earlier versions already
/// followed `XDG_*_HOME`, so a value that differs from last time (a demo, a
/// test, the terminal of a snap or flatpak) is another set of files, not a
/// new home for these.
pub fn migrate_legacy() {
    #[cfg(target_os = "macos")]
    if let Err(err) = migrate_legacy_in(|key| std::env::var(key).ok(), dirs::home_dir().as_deref())
    {
        tracing::error!("moving files to the XDG directories failed: {err}");
    }
}

#[cfg(any(test, target_os = "macos"))]
fn config_dir_from(env: impl Fn(&str) -> Option<String>, home: Option<&Path>) -> Option<PathBuf> {
    base_dir_from(Base::Config, env, home)
}

#[cfg(any(test, target_os = "macos"))]
fn data_dir_from(env: impl Fn(&str) -> Option<String>, home: Option<&Path>) -> Option<PathBuf> {
    base_dir_from(Base::Data, env, home)
}

#[cfg(any(test, target_os = "macos"))]
fn cache_dir_from(env: impl Fn(&str) -> Option<String>, home: Option<&Path>) -> Option<PathBuf> {
    base_dir_from(Base::Cache, env, home)
}

#[cfg(any(test, all(unix, not(target_os = "android"))))]
fn base_dir_from(
    base: Base,
    env: impl Fn(&str) -> Option<String>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(value) = env(base.xdg_var()) {
        let path = PathBuf::from(value);
        if path.is_absolute() {
            return Some(path.join(APP));
        }
    }
    home.map(|home| home.join(base.fallback_rel()).join(APP))
}

#[cfg(any(test, target_os = "macos"))]
fn migrate_legacy_in(
    env: impl Fn(&str) -> Option<String>,
    home: Option<&Path>,
) -> std::io::Result<()> {
    let Some(home) = home else {
        return Ok(());
    };
    let old_config = home.join("Library/Application Support").join(APP);
    let old_cache = home.join("Library/Caches").join(APP);
    // The marker lies with the old files: another `XDG_DATA_HOME` later on
    // must not move them again. A moved directory is a symlink by now.
    let marker = old_config.join(MIGRATED_MARKER);
    let pending = || {
        !path_exists(&marker)
            && (real_metadata(&old_config).is_some() || real_metadata(&old_cache).is_some())
    };
    if !pending() {
        return Ok(());
    }
    let (Some(config), Some(data), Some(cache)) = (
        config_dir_from(&env, Some(home)),
        data_dir_from(&env, Some(home)),
        cache_dir_from(&env, Some(home)),
    ) else {
        return Ok(());
    };
    // One process at a time: checking that a destination is free and then
    // renaming onto it is two steps, and a second process that had seen the
    // old file would rename the symlink left there over the moved one.
    let lock = std::fs::File::create(home.join("Library").join(".openshield-xdg-migration.lock"))?;
    lock.lock()?;
    if !pending() {
        return Ok(());
    }
    relocate_data_entries(&old_config, &data)?;
    merge_tree(&old_config, &config)?;
    merge_tree(&old_cache, &cache)?;
    write_migration_marker(&marker)
}

/// [`move_tree`], or entry by entry when `dst` is there already: 1.2.2 made
/// `~/.config/openshield` on macOS for `desktop.token` alone.
#[cfg(any(test, target_os = "macos"))]
fn merge_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src == dst || real_metadata(src).is_none() {
        return Ok(());
    }
    if !path_exists(dst) {
        return move_tree(src, dst);
    }
    #[cfg(unix)]
    let data_entries = data_entry_names(src);
    for entry in std::fs::read_dir(src)? {
        let name = entry?.file_name();
        let (from, to) = (src.join(&name), dst.join(&name));
        #[cfg(unix)]
        if !path_exists(&to) && std::fs::symlink_metadata(&from).is_ok_and(|meta| meta.is_symlink())
        {
            // A dotfile manager's link stays, and works from both sides. Those
            // to the data moved just before are not needed here.
            if !data_entries.iter().any(|entry| name == entry.as_str()) {
                std::os::unix::fs::symlink(&from, &to)?;
            }
            continue;
        }
        if real_metadata(&from).is_some() && path_exists(&to) {
            // Said once and never again, so at the level shown by default.
            tracing::error!(
                "{} was not moved: {} exists already",
                from.display(),
                to.display()
            );
            continue;
        }
        move_tree(&from, &to)?;
    }
    Ok(())
}

#[cfg(any(test, target_os = "macos"))]
fn write_migration_marker(marker: &Path) -> std::io::Result<()> {
    use std::io::Write;

    if path_exists(marker) {
        return Ok(());
    }
    if let Some(parent) = marker.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let staging = staging_path(marker)?;
    if path_exists(&staging) {
        remove_path(&staging)?;
    }
    let prepared = (|| {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&staging)?;
        file.write_all(b"xdg\n")?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&staging, marker)
    })();
    if let Err(err) = prepared {
        let _ = remove_path(&staging);
        return Err(err);
    }
    Ok(())
}

#[cfg(any(test, target_os = "macos"))]
fn relocate_data_entries(from: &Path, to: &Path) -> std::io::Result<()> {
    if from == to || real_metadata(from).is_none() {
        return Ok(());
    }
    for name in data_entry_names(from) {
        // The journal of a database that stays must not end up beside the
        // other one of that name: SQLite would write it into that.
        let database = ["-wal", "-shm", "-journal"]
            .iter()
            .find_map(|suffix| name.strip_suffix(suffix));
        if let Some(database) = database
            && real_metadata(&from.join(database)).is_some()
            && path_exists(&to.join(database))
        {
            continue;
        }
        move_tree(&from.join(&name), &to.join(name))?;
    }
    Ok(())
}

#[cfg(any(test, target_os = "macos"))]
fn data_entry_names(dir: &Path) -> Vec<String> {
    let mut names = vec![
        "memory.db".to_string(),
        "memory.db-wal".to_string(),
        "memory.db-shm".to_string(),
        "memory.db-journal".to_string(),
        "sessions".to_string(),
        "openshield.log".to_string(),
        "cronjobs".to_string(),
        "memories".to_string(),
        "edit-backups".to_string(),
        "inbox".to_string(),
    ];
    let Ok(entries) = std::fs::read_dir(dir) else {
        return names;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "code_index.db" || name.starts_with("code_index.db-") {
            continue;
        }
        let is_db = name.ends_with(".db")
            || name.ends_with(".db-wal")
            || name.ends_with(".db-shm")
            || name.ends_with(".db-journal");
        if is_db && !names.iter().any(|existing| existing == &name) {
            names.push(name);
        }
    }
    names
}

#[cfg(any(test, target_os = "macos"))]
fn move_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    move_tree_with(src, dst, false, verify_tree)
}

#[cfg(any(test, target_os = "macos"))]
fn move_tree_with(
    src: &Path,
    dst: &Path,
    force_copy: bool,
    verify: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let Some(meta) = real_metadata(src) else {
        return Ok(());
    };
    if src == dst || path_exists(dst) {
        return Ok(());
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    move_path(src, dst, force_copy, verify)?;
    leave_redirect(src, dst, meta.is_dir());
    Ok(())
}

#[cfg(any(test, target_os = "macos"))]
fn move_path(
    src: &Path,
    dst: &Path,
    force_copy: bool,
    verify: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    if !force_copy && !path_exists(dst) && std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    if path_exists(dst) {
        return Err(already_exists(dst));
    }

    let staging = staging_path(dst)?;
    if path_exists(&staging) {
        remove_path(&staging)?;
    }
    let prepared = (|| {
        copy_recursive(src, &staging)?;
        verify(src, &staging)?;
        if path_exists(dst) {
            return Err(already_exists(dst));
        }
        std::fs::rename(&staging, dst)
    })();
    if let Err(err) = prepared {
        let _ = remove_path(&staging);
        return Err(err);
    }

    remove_path(src)
}

#[cfg(any(test, target_os = "macos"))]
fn staging_path(dst: &Path) -> std::io::Result<PathBuf> {
    let name = dst.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("destination has no file name: {}", dst.display()),
        )
    })?;
    let mut staging = std::ffi::OsString::from(".");
    staging.push(name);
    staging.push(".xdg-migration-partial");
    Ok(dst.with_file_name(staging))
}

#[cfg(any(test, target_os = "macos"))]
fn already_exists(path: &Path) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("destination exists: {}", path.display()),
    )
}

#[cfg(any(test, target_os = "macos"))]
fn copy_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        #[cfg(unix)]
        {
            let target = std::fs::read_link(src)?;
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)?;
            }
            return std::os::unix::fs::symlink(&target, dst);
        }
        #[cfg(not(unix))]
        {
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)?;
            }
            return std::fs::copy(src, dst).map(|_| ());
        }
    }
    if meta.is_dir() {
        std::fs::create_dir(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_recursive(&entry.path(), &dst.join(entry.file_name()))?;
        }
        return Ok(());
    }
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("unsupported file type: {}", src.display()),
        ));
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(src, dst).map(|_| ())
}

#[cfg(any(test, target_os = "macos"))]
fn verify_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    let src_meta = std::fs::symlink_metadata(src)?;
    let dst_meta = std::fs::symlink_metadata(dst)?;
    if src_meta.file_type() != dst_meta.file_type() {
        return Err(verification_failed(src, dst, "file type differs"));
    }
    if src_meta.file_type().is_symlink() {
        if std::fs::read_link(src)? == std::fs::read_link(dst)? {
            return Ok(());
        }
        return Err(verification_failed(src, dst, "symlink target differs"));
    }
    if src_meta.is_dir() {
        let mut src_entries = directory_entries(src)?;
        let mut dst_entries = directory_entries(dst)?;
        src_entries.sort();
        dst_entries.sort();
        if src_entries != dst_entries {
            return Err(verification_failed(src, dst, "directory entries differ"));
        }
        for name in src_entries {
            verify_tree(&src.join(&name), &dst.join(name))?;
        }
        return Ok(());
    }
    if src_meta.is_file() {
        return verify_file(src, dst, src_meta.len(), dst_meta.len());
    }
    Err(verification_failed(src, dst, "unsupported file type"))
}

#[cfg(any(test, target_os = "macos"))]
fn directory_entries(path: &Path) -> std::io::Result<Vec<std::ffi::OsString>> {
    std::fs::read_dir(path)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect()
}

#[cfg(any(test, target_os = "macos"))]
fn verify_file(src: &Path, dst: &Path, src_len: u64, dst_len: u64) -> std::io::Result<()> {
    use std::io::Read;

    if src_len != dst_len {
        return Err(verification_failed(src, dst, "file size differs"));
    }
    let mut src_file = std::io::BufReader::new(std::fs::File::open(src)?);
    let mut dst_file = std::io::BufReader::new(std::fs::File::open(dst)?);
    let mut src_buf = [0; 64 * 1024];
    let mut dst_buf = [0; 64 * 1024];
    let mut remaining = src_len;
    while remaining > 0 {
        let chunk = remaining.min(src_buf.len() as u64) as usize;
        src_file.read_exact(&mut src_buf[..chunk])?;
        dst_file.read_exact(&mut dst_buf[..chunk])?;
        if src_buf[..chunk] != dst_buf[..chunk] {
            return Err(verification_failed(src, dst, "file contents differ"));
        }
        remaining -= chunk as u64;
    }
    let mut src_extra = [0; 1];
    let mut dst_extra = [0; 1];
    if src_file.read(&mut src_extra)? != 0 || dst_file.read(&mut dst_extra)? != 0 {
        return Err(verification_failed(src, dst, "file size changed"));
    }
    Ok(())
}

#[cfg(any(test, target_os = "macos"))]
fn verification_failed(src: &Path, dst: &Path, reason: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!(
            "migration verification failed for {} -> {}: {reason}",
            src.display(),
            dst.display()
        ),
    )
}

#[cfg(any(test, target_os = "macos"))]
fn remove_path(path: &Path) -> std::io::Result<()> {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return Ok(());
    };
    if meta.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

#[cfg(any(test, target_os = "macos"))]
fn leave_redirect(src: &Path, dst: &Path, source_is_dir: bool) {
    #[cfg(unix)]
    if let Err(err) = std::os::unix::fs::symlink(dst, src) {
        tracing::warn!(
            "failed to symlink {} -> {}: {err}; writing MOVED_TO_XDG.txt",
            src.display(),
            dst.display()
        );
        if let Err(note_err) = write_moved_note(src, dst, source_is_dir) {
            tracing::warn!("failed to write MOVED_TO_XDG.txt: {note_err}");
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (src, dst, source_is_dir);
    }
}

#[cfg(any(test, target_os = "macos"))]
#[cfg(unix)]
fn write_moved_note(src: &Path, dst: &Path, source_is_dir: bool) -> std::io::Result<()> {
    use std::io::Write;

    let note = if source_is_dir {
        src.join("MOVED_TO_XDG.txt")
    } else if let Some(parent) = src.parent() {
        parent.join("MOVED_TO_XDG.txt")
    } else {
        PathBuf::from("MOVED_TO_XDG.txt")
    };
    if let Some(parent) = note.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&note)?;
    writeln!(file, "{} -> {}", src.display(), dst.display())?;
    Ok(())
}

#[cfg(any(test, target_os = "macos"))]
fn path_exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

#[cfg(any(test, target_os = "macos"))]
fn real_metadata(path: &Path) -> Option<std::fs::Metadata> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() {
        None
    } else {
        Some(meta)
    }
}

/// Append one timestamped line to an owner-only (0600 on Unix) log file,
/// creating it and its directory if needed. Secrets that
/// [`crate::security::redact_secrets`] recognises are masked first: the debug
/// log captures provider error bodies and tool output. Best effort; errors
/// are ignored.
pub fn append_private_log(path: &Path, msg: &str) {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    if let Ok(mut f) = options.open(path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Tighten logs created 0644 by older versions.
            let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        let line = crate::security::redact_secrets(msg);
        let _ = writeln!(f, "[{}] {}", chrono::Utc::now().to_rfc3339(), line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn append_private_log_is_owner_only_and_redacted() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("openshield-log-{}", uuid::Uuid::new_v4().simple()));
        let path = dir.join("nested").join("openshield.log");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "old line\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let key = format!("sk-proj-{}", "k".repeat(40));
        append_private_log(&path, &format!("provider said: bad key {key}"));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("old line\n"));
        assert!(text.contains("provider said"));
        assert!(!text.contains(&key));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn xdg_env_honored_when_absolute() {
        let home = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let env = |key: &str| match key {
            "XDG_CONFIG_HOME" => Some(config.path().to_string_lossy().into_owned()),
            "XDG_DATA_HOME" => Some(data.path().to_string_lossy().into_owned()),
            "XDG_CACHE_HOME" => Some(cache.path().to_string_lossy().into_owned()),
            _ => None,
        };
        assert_eq!(
            config_dir_from(env, Some(home.path())),
            Some(config.path().join("openshield"))
        );
        assert_eq!(
            data_dir_from(env, Some(home.path())),
            Some(data.path().join("openshield"))
        );
        assert_eq!(
            cache_dir_from(env, Some(home.path())),
            Some(cache.path().join("openshield"))
        );
    }

    #[test]
    fn relative_xdg_value_ignored() {
        let home = tempfile::tempdir().unwrap();
        let env = |key: &str| match key {
            "XDG_CONFIG_HOME" => Some("relative/config".to_string()),
            "XDG_DATA_HOME" => Some("./relative/data".to_string()),
            "XDG_CACHE_HOME" => Some("cache".to_string()),
            _ => None,
        };
        assert_eq!(
            config_dir_from(env, Some(home.path())),
            Some(home.path().join(".config/openshield"))
        );
        assert_eq!(
            data_dir_from(env, Some(home.path())),
            Some(home.path().join(".local/share/openshield"))
        );
        assert_eq!(
            cache_dir_from(env, Some(home.path())),
            Some(home.path().join(".cache/openshield"))
        );
    }

    #[test]
    fn fallback_without_xdg_env() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(
            config_dir_from(no_env, Some(home.path())),
            Some(home.path().join(".config/openshield"))
        );
        assert_eq!(
            data_dir_from(no_env, Some(home.path())),
            Some(home.path().join(".local/share/openshield"))
        );
        assert_eq!(
            cache_dir_from(no_env, Some(home.path())),
            Some(home.path().join(".cache/openshield"))
        );
        assert_eq!(config_dir_from(no_env, None), None);
    }

    /// Files that are already in XDG directories are where they belong, also
    /// when XDG_*_HOME now names others (a demo, a test, a snap's terminal).
    #[test]
    fn migration_leaves_xdg_directories_alone() {
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let files = [
            ".config/openshield/config.toml",
            ".config/openshield/memory.db",
            ".local/share/openshield/memory.db",
            ".cache/openshield/response_cache.json",
        ];
        for file in files {
            let path = home.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, file).unwrap();
        }
        let env = |key: &str| {
            key.starts_with("XDG_")
                .then(|| elsewhere.path().join(key).to_string_lossy().into_owned())
        };
        migrate_legacy_in(env, Some(home.path())).unwrap();
        for file in files {
            let path = home.path().join(file);
            assert!(real_metadata(path.parent().unwrap()).is_some(), "{file}");
            assert_eq!(std::fs::read_to_string(path).unwrap(), file);
        }
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
    }

    /// 1.2.2 made ~/.config/openshield on macOS for desktop.token alone; the
    /// settings beside it must still arrive there.
    #[test]
    fn migration_merges_into_an_existing_config_directory() {
        let home = tempfile::tempdir().unwrap();
        let old = home.path().join("Library/Application Support/openshield");
        let new = home.path().join(".config/openshield");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(old.join("config.toml"), b"settings").unwrap();
        std::fs::write(old.join("security.toml"), b"policy").unwrap();
        std::fs::write(new.join("desktop.token"), b"token").unwrap();

        migrate_legacy_in(no_env, Some(home.path())).unwrap();

        for (file, text) in [
            ("config.toml", b"settings".as_slice()),
            ("security.toml", b"policy"),
            ("desktop.token", b"token"),
        ] {
            assert_eq!(std::fs::read(new.join(file)).unwrap(), text, "{file}");
        }
    }

    #[test]
    fn migration_moves_macos_library_paths() {
        let home = tempfile::tempdir().unwrap();
        let app_support = home.path().join("Library/Application Support/openshield");
        std::fs::create_dir_all(&app_support).unwrap();
        std::fs::write(app_support.join("config.toml"), b"cfg").unwrap();
        std::fs::write(app_support.join("memory.db"), b"db").unwrap();
        std::fs::create_dir_all(app_support.join("sessions")).unwrap();
        std::fs::write(app_support.join("sessions/a.json"), b"{}").unwrap();
        let caches = home.path().join("Library/Caches/openshield");
        std::fs::create_dir_all(&caches).unwrap();
        std::fs::write(caches.join("response_cache.json"), b"cache").unwrap();

        migrate_legacy_in(no_env, Some(home.path())).unwrap();

        assert_eq!(
            std::fs::read(home.path().join(".config/openshield/config.toml")).unwrap(),
            b"cfg"
        );
        assert_eq!(
            std::fs::read(home.path().join(".local/share/openshield/memory.db")).unwrap(),
            b"db"
        );
        assert_eq!(
            std::fs::read(home.path().join(".local/share/openshield/sessions/a.json")).unwrap(),
            b"{}"
        );
        assert_eq!(
            std::fs::read(home.path().join(".cache/openshield/response_cache.json")).unwrap(),
            b"cache"
        );
        #[cfg(unix)]
        {
            assert!(
                app_support
                    .symlink_metadata()
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert!(caches.symlink_metadata().unwrap().file_type().is_symlink());
        }
    }

    #[test]
    fn migration_does_not_overwrite_existing_destination() {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join(".config/openshield");
        let data = home.path().join(".local/share/openshield");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(config.join("memory.db"), b"legacy").unwrap();
        std::fs::write(data.join("memory.db"), b"current").unwrap();

        let old_cache = home.path().join("Library/Caches/openshield");
        let new_cache = home.path().join(".cache/openshield");
        std::fs::create_dir_all(&old_cache).unwrap();
        std::fs::create_dir_all(&new_cache).unwrap();
        std::fs::write(old_cache.join("a.txt"), b"old").unwrap();
        std::fs::write(new_cache.join("a.txt"), b"new").unwrap();

        migrate_legacy_in(no_env, Some(home.path())).unwrap();

        assert_eq!(std::fs::read(data.join("memory.db")).unwrap(), b"current");
        assert_eq!(std::fs::read(config.join("memory.db")).unwrap(), b"legacy");
        assert_eq!(std::fs::read(new_cache.join("a.txt")).unwrap(), b"new");
        assert_eq!(std::fs::read(old_cache.join("a.txt")).unwrap(), b"old");
    }

    #[cfg(unix)]
    #[test]
    fn migration_keeps_linked_settings_and_journals_with_their_database() {
        let home = tempfile::tempdir().unwrap();
        let old = home.path().join("Library/Application Support/openshield");
        let new = home.path().join(".config/openshield");
        let data = home.path().join(".local/share/openshield");
        for dir in [&old, &new, &data] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let dotfile = home.path().join("dotfiles-security.toml");
        std::fs::write(&dotfile, b"policy").unwrap();
        std::os::unix::fs::symlink("../../../dotfiles-security.toml", old.join("security.toml"))
            .unwrap();
        std::fs::write(old.join("skills.db"), b"moves").unwrap();
        std::fs::write(new.join("desktop.token"), b"token").unwrap();
        std::fs::write(old.join("memory.db"), b"old").unwrap();
        std::fs::write(old.join("memory.db-wal"), b"old journal").unwrap();
        std::fs::write(data.join("memory.db"), b"new").unwrap();

        migrate_legacy_in(no_env, Some(home.path())).unwrap();

        assert_eq!(std::fs::read(new.join("security.toml")).unwrap(), b"policy");
        assert_eq!(std::fs::read(data.join("memory.db")).unwrap(), b"new");
        assert!(!path_exists(&data.join("memory.db-wal")));
        assert_eq!(std::fs::read(data.join("skills.db")).unwrap(), b"moves");
        assert!(!path_exists(&new.join("skills.db")));
        // The one that lost its place is kept, whole.
        assert_eq!(std::fs::read(new.join("memory.db")).unwrap(), b"old");
        assert_eq!(
            std::fs::read(new.join("memory.db-wal")).unwrap(),
            b"old journal"
        );
    }

    #[test]
    fn migration_is_idempotent_via_marker() {
        let home = tempfile::tempdir().unwrap();
        let old = home.path().join("Library/Application Support/openshield");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("memory.db"), b"one").unwrap();
        let data = home.path().join(".local/share/openshield");
        // With a file on the other side the old directory stays one.
        let config = home.path().join(".config/openshield");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("desktop.token"), b"token").unwrap();
        let marker = old.join(MIGRATED_MARKER);
        let marker_staging = staging_path(&marker).unwrap();
        std::fs::write(&marker_staging, b"interrupted").unwrap();

        migrate_legacy_in(no_env, Some(home.path())).unwrap();

        assert_eq!(std::fs::read(data.join("memory.db")).unwrap(), b"one");
        assert_eq!(std::fs::read(&marker).unwrap(), b"xdg\n");
        assert!(!path_exists(&marker_staging));
        std::fs::create_dir_all(old.join("sessions")).unwrap();
        std::fs::write(old.join("sessions/late.json"), b"late").unwrap();
        migrate_legacy_in(no_env, Some(home.path())).unwrap();

        assert!(old.join("sessions/late.json").is_file());
        assert!(!data.join("sessions").exists());
    }

    #[test]
    fn forced_copy_verifies_tree_before_removing_source() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("legacy");
        let dst = temp.path().join("current");
        std::fs::create_dir_all(src.join("nested/empty")).unwrap();
        std::fs::write(src.join("memory.db"), b"mem\0db").unwrap();
        std::fs::write(src.join("nested/session.json"), b"{\"ok\":true}").unwrap();

        move_tree_with(&src, &dst, true, verify_tree).unwrap();

        assert_eq!(std::fs::read(dst.join("memory.db")).unwrap(), b"mem\0db");
        assert_eq!(
            std::fs::read(dst.join("nested/session.json")).unwrap(),
            b"{\"ok\":true}"
        );
        assert!(dst.join("nested/empty").is_dir());
        assert!(real_metadata(&src).is_none());
        assert!(!path_exists(&staging_path(&dst).unwrap()));
        #[cfg(unix)]
        assert!(
            std::fs::symlink_metadata(&src)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn verification_failure_preserves_source_and_removes_partial_copy() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("legacy");
        let dst = temp.path().join("current");
        std::fs::create_dir_all(src.join("nested")).unwrap();
        std::fs::write(src.join("nested/payload.bin"), b"payload").unwrap();

        let result = move_tree_with(&src, &dst, true, |source, copied| {
            std::fs::write(copied.join("nested/payload.bin"), b"corrupt")?;
            verify_tree(source, copied)
        });

        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(
            std::fs::read(src.join("nested/payload.bin")).unwrap(),
            b"payload"
        );
        assert!(!path_exists(&dst));
        assert!(!path_exists(&staging_path(&dst).unwrap()));
    }

    #[test]
    fn copy_fallback_never_overwrites_destination() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("legacy.txt");
        let dst = temp.path().join("current.txt");
        std::fs::write(&src, b"legacy").unwrap();

        let result = move_tree_with(&src, &dst, true, |source, copied| {
            verify_tree(source, copied)?;
            std::fs::write(&dst, b"current")
        });

        assert_eq!(
            result.unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read(&src).unwrap(), b"legacy");
        assert_eq!(std::fs::read(&dst).unwrap(), b"current");
        assert!(!path_exists(&staging_path(&dst).unwrap()));
    }

    #[test]
    fn interrupted_partial_copy_is_safe_to_retry() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("legacy");
        let dst = temp.path().join("current");
        let staging = staging_path(&dst).unwrap();
        std::fs::create_dir_all(src.join("sessions")).unwrap();
        std::fs::write(src.join("sessions/complete.json"), b"complete").unwrap();
        std::fs::create_dir_all(staging.join("sessions")).unwrap();
        std::fs::write(staging.join("sessions/partial.json"), b"partial").unwrap();

        move_tree_with(&src, &dst, true, verify_tree).unwrap();
        move_tree_with(&src, &dst, true, verify_tree).unwrap();

        assert_eq!(
            std::fs::read(dst.join("sessions/complete.json")).unwrap(),
            b"complete"
        );
        assert!(!path_exists(&dst.join("sessions/partial.json")));
        assert!(!path_exists(&staging));
        assert!(real_metadata(&src).is_none());
    }
}
