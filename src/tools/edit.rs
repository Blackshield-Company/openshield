use super::Tool;
use crate::config::EditConfig;
use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDateTime, Utc};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once};

type BackupPair = (PathBuf, PathBuf);
type BackupStore = Arc<Mutex<Option<BackupPair>>>;

static LAST_BACKUP: std::sync::OnceLock<BackupStore> = std::sync::OnceLock::new();
static EDIT_CONFIG: std::sync::OnceLock<Mutex<EditConfig>> = std::sync::OnceLock::new();
static PRE_BACKUP_PRUNE: Once = Once::new();

fn edit_config_cell() -> &'static Mutex<EditConfig> {
    EDIT_CONFIG.get_or_init(|| Mutex::new(EditConfig::default()))
}

pub(crate) fn set_edit_config(config: &EditConfig) {
    *edit_config_cell().lock().unwrap() = config.clone();
}

fn current_edit_config() -> EditConfig {
    edit_config_cell().lock().unwrap().clone()
}

#[cfg(test)]
thread_local! {
    static TEST_BACKUP_ROOT: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

fn get_backup_store() -> BackupStore {
    LAST_BACKUP
        .get_or_init(|| Arc::new(Mutex::new(None)))
        .clone()
}

fn backup_root() -> Result<PathBuf> {
    #[cfg(test)]
    if let Some(root) = TEST_BACKUP_ROOT.with(|root| root.borrow().clone()) {
        return Ok(root);
    }
    crate::paths::data_dir()
        .map(|dir| dir.join("edit-backups").join("v1"))
        .context("No OpenShield data directory is available for edit backups")
}

#[derive(Debug)]
struct Snapshot {
    key: String,
    path: PathBuf,
    created: DateTime<Utc>,
    size: u64,
    pending: bool,
}

fn valid_key(name: &str) -> bool {
    name.len() == 64 && name.chars().all(|ch| matches!(ch, '0'..='9' | 'a'..='f'))
}

fn snapshot_timestamp(name: &str) -> Option<DateTime<Utc>> {
    let stem = name.strip_suffix(".snapshot")?;
    let (timestamp, id) = stem.split_once('-')?;
    if id.len() != 36 || uuid::Uuid::parse_str(id).is_err() {
        return None;
    }
    NaiveDateTime::parse_from_str(timestamp, "%Y%m%dT%H%M%S%.9fZ")
        .ok()
        .map(|value| value.and_utc())
}

fn compare_snapshots(left: &Snapshot, right: &Snapshot) -> std::cmp::Ordering {
    left.created
        .cmp(&right.created)
        .then_with(|| left.key.cmp(&right.key))
        .then_with(|| left.path.file_name().cmp(&right.path.file_name()))
}

fn snapshot_inventory(
    root: &Path,
    pending: Option<&BackupPair>,
) -> Result<(BTreeSet<String>, Vec<Snapshot>)> {
    let mut keys = BTreeSet::new();
    let mut snapshots = Vec::new();
    let metadata = match fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((keys, snapshots));
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Failed to inspect backup root {}", root.display()));
        }
    };
    if !metadata.is_dir() {
        anyhow::bail!("Backup root is not a directory: {}", root.display());
    }
    for entry in fs::read_dir(root)
        .with_context(|| format!("Failed to scan backup root {}", root.display()))?
    {
        let entry = entry?;
        let Some(key) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !valid_key(&key) || !entry.file_type()?.is_dir() {
            continue;
        }
        keys.insert(key.clone());
        let directory = root.join(&key);
        for child in fs::read_dir(&directory)
            .with_context(|| format!("Failed to scan backup directory {}", directory.display()))?
        {
            let child = child?;
            if !child.file_type()?.is_file() {
                continue;
            }
            let name = child.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let Some(created) = snapshot_timestamp(name) else {
                continue;
            };
            let path = child.path();
            let metadata = fs::symlink_metadata(&path)?;
            if !metadata.is_file() {
                continue;
            }
            let is_pending = pending.is_some_and(|(_, backup)| backup == &path);
            snapshots.push(Snapshot {
                key: key.clone(),
                path,
                created,
                size: metadata.len(),
                pending: is_pending,
            });
        }
    }
    snapshots.sort_by(compare_snapshots);
    Ok((keys, snapshots))
}

fn remove_snapshot(snapshot: &Snapshot) -> Result<bool> {
    let metadata = match fs::symlink_metadata(&snapshot.path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Ok(false);
    }
    fs::remove_file(&snapshot.path)
        .with_context(|| format!("Failed to prune snapshot {}", snapshot.path.display()))?;
    Ok(true)
}

fn prune_snapshots(
    root: &Path,
    config: &EditConfig,
    now: &DateTime<Utc>,
    pending: Option<&BackupPair>,
) -> Result<()> {
    if config.undo_retention_days == 0
        && config.undo_max_snapshots_per_file == 0
        && config.undo_max_total_bytes == 0
    {
        return Ok(());
    }
    let cutoff = (config.undo_retention_days > 0)
        .then(|| i64::try_from(config.undo_retention_days).ok())
        .flatten()
        .filter(|days| *days <= i64::MAX / 86_400)
        .map(chrono::Duration::days)
        .and_then(|duration| now.checked_sub_signed(duration));
    let (keys, snapshots) = snapshot_inventory(root, pending)?;
    let mut recent = Vec::new();
    for snapshot in snapshots {
        let expired = cutoff.is_some_and(|cutoff| snapshot.created < cutoff);
        if expired && !snapshot.pending && remove_snapshot(&snapshot)? {
            continue;
        }
        recent.push(snapshot);
    }

    let mut counted = Vec::new();
    if config.undo_max_snapshots_per_file > 0 {
        let mut by_key: BTreeMap<String, Vec<Snapshot>> = BTreeMap::new();
        for snapshot in recent {
            by_key
                .entry(snapshot.key.clone())
                .or_default()
                .push(snapshot);
        }
        for (_, group) in by_key {
            let keep: HashSet<PathBuf> = group
                .iter()
                .rev()
                .take(config.undo_max_snapshots_per_file)
                .map(|snapshot| snapshot.path.clone())
                .collect();
            for snapshot in group {
                if !keep.contains(&snapshot.path)
                    && !snapshot.pending
                    && remove_snapshot(&snapshot)?
                {
                    continue;
                }
                counted.push(snapshot);
            }
        }
        counted.sort_by(compare_snapshots);
    } else {
        counted = recent;
    }

    if config.undo_max_total_bytes > 0 {
        let mut newest: BTreeMap<String, PathBuf> = BTreeMap::new();
        for snapshot in &counted {
            newest.insert(snapshot.key.clone(), snapshot.path.clone());
        }
        let recent_newest: HashSet<PathBuf> = counted
            .iter()
            .filter(|snapshot| {
                newest.get(&snapshot.key) == Some(&snapshot.path)
                    && cutoff.is_some_and(|cutoff| snapshot.created >= cutoff)
            })
            .map(|snapshot| snapshot.path.clone())
            .collect();
        let mut total = counted
            .iter()
            .fold(0u64, |total, snapshot| total.saturating_add(snapshot.size));
        for snapshot in &counted {
            if total <= config.undo_max_total_bytes {
                break;
            }
            if snapshot.pending || recent_newest.contains(&snapshot.path) {
                continue;
            }
            if remove_snapshot(snapshot)? {
                total = total.saturating_sub(snapshot.size);
            }
        }
    }

    for key in keys {
        let directory = root.join(key);
        if let Err(error) = fs::remove_dir(&directory)
            && error.kind() != std::io::ErrorKind::NotFound
            && error.kind() != std::io::ErrorKind::DirectoryNotEmpty
        {
            tracing::debug!(
                "Failed to remove empty backup directory {}: {}",
                directory.display(),
                error
            );
        }
    }
    Ok(())
}

fn backup_before_edit(path: &Path) -> Result<PathBuf> {
    backup_before_edit_with_pruner(
        path,
        &backup_root()?,
        &get_backup_store(),
        &current_edit_config(),
        &PRE_BACKUP_PRUNE,
        &Utc::now(),
        prune_snapshots,
    )
}

#[cfg(test)]
fn backup_before_edit_in(path: &Path, root: &Path, store: &BackupStore) -> Result<PathBuf> {
    backup_before_edit_with_pruner(
        path,
        root,
        store,
        &EditConfig::default(),
        &Once::new(),
        &Utc::now(),
        prune_snapshots,
    )
}

fn backup_before_edit_with_pruner(
    path: &Path,
    root: &Path,
    store: &BackupStore,
    config: &EditConfig,
    first_prune: &Once,
    now: &DateTime<Utc>,
    pruner: impl Fn(&Path, &EditConfig, &DateTime<Utc>, Option<&BackupPair>) -> Result<()>,
) -> Result<PathBuf> {
    let mut guard = store.lock().unwrap();
    first_prune.call_once(|| {
        if let Err(error) = pruner(root, config, now, guard.as_ref()) {
            tracing::warn!("Edit backup pruning failed: {error:#}");
        }
    });
    let original = fs::canonicalize(path)
        .with_context(|| format!("Failed to resolve {} for backup", path.display()))?;
    let key = blake3::hash(original.as_os_str().as_encoded_bytes())
        .to_hex()
        .to_string();
    let directory = root.join(key);
    fs::create_dir_all(&directory).with_context(|| {
        format!(
            "Failed to create edit backup directory {}",
            directory.display()
        )
    })?;
    // A copy has the mode of the file, but not the closed folder around it.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(error) = fs::set_permissions(root, fs::Permissions::from_mode(0o700)) {
            tracing::warn!("Edit backups may be readable by others: {error}");
        }
    }
    let id = uuid::Uuid::new_v4();
    let timestamp = Utc::now().format("%Y%m%dT%H%M%S%.9fZ");
    let backup_path = directory.join(format!("{timestamp}-{id}.snapshot"));
    let temporary_path = directory.join(format!(".{id}.tmp"));
    fs::copy(&original, &temporary_path)
        .with_context(|| format!("Failed to create backup of {}", path.display()))?;
    if let Err(error) = fs::rename(&temporary_path, &backup_path) {
        let _ = fs::remove_file(&temporary_path);
        return Err(error)
            .with_context(|| format!("Failed to finalize edit backup {}", backup_path.display()));
    }
    *guard = Some((original, backup_path.clone()));
    if let Err(error) = pruner(root, config, now, guard.as_ref()) {
        tracing::warn!("Edit backup pruning failed: {error:#}");
    }
    Ok(backup_path)
}

pub fn undo_last_edit() -> Result<String> {
    undo_last_edit_from(&get_backup_store())
}

fn undo_last_edit_from(store: &BackupStore) -> Result<String> {
    let mut guard = store.lock().unwrap();
    let Some((original, backup)) = guard.as_ref() else {
        return Ok("Nothing to undo".to_string());
    };
    // Copying over the file empties it first; a failure half-way would leave
    // neither the edit nor the original.
    let saved =
        fs::read(backup).with_context(|| format!("Failed to read backup {}", backup.display()))?;
    crate::utils::write_atomic(original, saved)
        .with_context(|| format!("Failed to restore backup to {}", original.display()))?;
    let _ = fs::remove_file(backup);
    let (original, _) = guard.take().expect("backup was present");
    Ok(format!("Undo successful: restored {}", original.display()))
}

fn normalized_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect()
}

fn replacement_miss(path: &str, content: &str, old: &str, kind: &str) -> String {
    let mut message = format!(
        "{kind} not found in {path}. Exact text, whitespace, and newlines are required; no edit was made."
    );
    let old_lines = normalized_lines(old);
    let content_lines = normalized_lines(content);
    let raw_lines: Vec<&str> = content.lines().collect();
    let mut candidate = None;
    let mut whitespace_only = false;
    if !old_lines.is_empty() && old_lines.iter().any(|line| !line.is_empty()) {
        for start in 0..=content_lines.len().saturating_sub(old_lines.len()) {
            if content_lines.get(start..start + old_lines.len()) == Some(old_lines.as_slice()) {
                candidate = Some(start);
                whitespace_only = true;
                break;
            }
        }
        if candidate.is_none()
            && let Some(token) = old
                .split_whitespace()
                .filter(|token| token.len() >= 3)
                .max_by_key(|token| token.len())
        {
            candidate = raw_lines.iter().position(|line| line.contains(token));
        }
    }
    if let Some(start) = candidate {
        let context_start = start.saturating_sub(1);
        let context_end = (start + old_lines.len().max(1) + 1).min(raw_lines.len());
        if whitespace_only {
            message.push_str(" The numbered lines differ only in whitespace:");
        } else {
            message.push_str(" Closest numbered context:");
        }
        for (index, line) in raw_lines
            .iter()
            .enumerate()
            .take(context_end)
            .skip(context_start)
        {
            message.push_str(&format!("\n{:6} | {}", index + 1, line));
        }
        message.push_str(&format!(
            "\nRetry with exact old_string; inspect with: fs cat {path} {context_start} {}",
            context_end - context_start
        ));
    } else {
        message.push_str(&format!(
            " Inspect a narrow numbered range with: fs cat {path} 0 {}",
            super::fs::DEFAULT_READ_LIMIT
        ));
    }
    message
}

fn replacement_match_error(path: &str, content: &str, old: &str, kind: &str) -> Option<String> {
    if old.is_empty() {
        return Some("old_string must not be empty; no edit was made.".to_string());
    }
    let mut matches = content.match_indices(old);
    let Some((first, _)) = matches.next() else {
        return Some(replacement_miss(path, content, old, kind));
    };
    let count = 1 + matches.count();
    if count > 1 {
        let line = content[..first].lines().count() + 1;
        return Some(format!(
            "{kind} matched {count} locations in {path} (first at line {line}); include more surrounding context so old_string is unique. No edit was made."
        ));
    }
    None
}

/// The line ending most lines of `text` have.
fn line_ending(text: &str) -> &'static str {
    let dos = text.matches("\r\n").count();
    if dos > 0 && dos * 2 >= text.matches('\n').count() {
        "\r\n"
    } else {
        "\n"
    }
}

/// `old` and `new` with the line endings `content` has. File reads do not show
/// a CRLF ending, so text copied from one never matched more than one line of
/// such a file, and new text got LF endings in the middle of it.
pub(crate) fn with_line_endings_of(content: &str, old: &str, new: &str) -> (String, String) {
    let as_given = (old.to_string(), new.to_string());
    if line_ending(content) == "\n" || old.contains('\r') || new.contains('\r') {
        return as_given;
    }
    // Looked for in this form first: text that starts with a line break is
    // also found as given, but behind the CR, which would then stay alone.
    let crlf = |text: &str| text.replace('\n', "\r\n");
    if old.contains('\n') && !content.contains(&crlf(old)) && content.contains(old) {
        return as_given;
    }
    (crlf(old), crlf(new))
}

/// Put an edited file back together. Lines taken from the file still have
/// their ending; new ones get `eol`, and the last one keeps or loses its
/// newline as `final_newline` says.
fn join_lines(eol: &str, lines: &[&str], final_newline: bool) -> String {
    let mut out = String::with_capacity(lines.iter().map(|line| line.len() + 2).sum());
    for line in lines {
        out.push_str(line);
        if !line.ends_with('\n') {
            out.push_str(eol);
        }
    }
    if !final_newline && out.ends_with('\n') {
        out.pop();
        if out.ends_with('\r') {
            out.pop();
        }
    }
    out
}

fn has_final_newline(content: &str) -> bool {
    content.is_empty() || content.ends_with('\n')
}

/// `~/x` as a path under the home directory, like the fs tool reads it.
fn expand_user_path(path: &str) -> String {
    shellexpand::tilde(path).into_owned()
}

/// `content` with every hunk of a unified diff applied, and how many there
/// were. `Err` says what is wrong with the diff.
///
/// Context and removed lines must be what the file holds at that place: a
/// hunk made against an older copy would otherwise delete whatever now sits
/// at those line numbers. The line counts in the headers are not relied on,
/// because models often get them wrong.
///
/// A diff that has CR at the end of some body lines, but not of its headers,
/// shows the endings of the file: its new lines are then taken as they are.
/// In any other diff they get the ending most lines of the file have.
fn apply_hunks(content: &str, diff: &str) -> std::result::Result<(String, usize), String> {
    let hunk_re = Regex::new(r"^@@ -(\d+)(?:,(\d+))? \+\d+(?:,\d+)? @@").unwrap();
    let diff_lines: Vec<&str> = diff.lines().collect();
    let raw_lines: Vec<&str> = diff
        .split_inclusive('\n')
        .map(|line| line.strip_suffix('\n').unwrap_or(line))
        .collect();
    let shows_endings = raw_lines.iter().any(|line| line.ends_with('\r'))
        && !raw_lines
            .iter()
            .any(|line| line.starts_with("@@") && line.ends_with('\r'));
    let eol = if shows_endings {
        "\n"
    } else {
        line_ending(content)
    };
    let mut hunks: Vec<(usize, Vec<(&str, &str)>)> = Vec::new();
    let mut i = 0;
    while i < diff_lines.len() {
        let Some(header) = hunk_re.captures(diff_lines[i]) else {
            if diff_lines[i].starts_with("@@") {
                return Err(format!(
                    "No valid diff hunks found: `{}` is not a @@ -start,count +start,count @@ header.",
                    diff_lines[i]
                ));
            }
            i += 1;
            continue;
        };
        // An unreadable number is past the end of every file.
        let line: usize = header[1].parse().unwrap_or(usize::MAX);
        // `-N,0` means "after line N"; every other start is the first line.
        let start = if header.get(2).is_some_and(|count| count.as_str() == "0") {
            line
        } else {
            line.saturating_sub(1)
        };
        let mut body = Vec::new();
        i += 1;
        while i < diff_lines.len() && !hunk_re.is_match(diff_lines[i]) {
            let line = diff_lines[i];
            let next = |n: usize| diff_lines.get(i + n).copied().unwrap_or("");
            if line.starts_with("diff --git ")
                || (line.starts_with("--- ")
                    && next(1).starts_with("+++ ")
                    && hunk_re.is_match(next(2)))
            {
                return Err("The diff changes more than one file; send one diff per file.".into());
            }
            if !line.is_empty() && !line.starts_with([' ', '+', '-']) && !line.starts_with("\\ ") {
                return Err(format!(
                    "Line {} of the diff, `{line}`, starts with none of ' ', '+' and '-'; an unchanged line needs a space in front.",
                    i + 1
                ));
            }
            body.push((line, raw_lines[i]));
            i += 1;
        }
        hunks.push((start, body));
    }
    if hunks.is_empty() {
        return Err(
            "No valid diff hunks found. Expected @@ -start,count +start,count @@ headers.".into(),
        );
    }
    hunks.sort_by_key(|(start, _)| *start);

    let file_lines: Vec<&str> = content.split_inclusive('\n').collect();
    let mut result: Vec<&str> = Vec::with_capacity(file_lines.len());
    let mut final_newline = has_final_newline(content);
    // The next line of the file that has not been copied or removed.
    let mut at = 0;
    for (start, body) in &hunks {
        if *start > file_lines.len() {
            return Err(format!(
                "A hunk starts at line {start}, but the file has {} lines. Read the file again and rebuild the diff.",
                file_lines.len()
            ));
        }
        if *start < at {
            return Err(format!(
                "Two hunks overlap at line {}. Read the file again and rebuild the diff.",
                start + 1
            ));
        }
        result.extend(&file_lines[at..*start]);
        at = *start;
        let mut newline_after = None;
        let mut previous = ' ';
        for (line, raw) in body {
            let mark = line.chars().next().unwrap_or(' ');
            // `lines` leaves the CR of a last line that has no newline.
            let text = line.get(1..).unwrap_or("").trim_end_matches('\r');
            match mark {
                '+' if shows_endings => result.push(&raw[1..]),
                '+' => result.push(text),
                '\\' => newline_after = Some(previous == '-'),
                _ => {
                    let found = file_lines.get(at).copied();
                    if found.map(|found| found.trim_end_matches(['\r', '\n'])) != Some(text) {
                        return Err(format!(
                            "Diff does not match at line {}: expected `{text}`, found `{}`. Read the file again and rebuild the diff.",
                            at + 1,
                            found.map_or("<end of file>", |found| found.trim_end())
                        ));
                    }
                    if mark != '-' {
                        result.push(file_lines[at]);
                    }
                    at += 1;
                }
            }
            previous = mark;
        }
        // "\ No newline at end of file" says which side ends without one.
        if at == file_lines.len()
            && let Some(newline) = newline_after
        {
            final_newline = newline;
        }
    }
    result.extend(&file_lines[at..]);
    Ok((join_lines(eol, &result, final_newline), hunks.len()))
}

pub struct EditTool;

impl Tool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn description(&self) -> &str {
        "Edit files with exact replacements or patches. Use fs for numbered file reads."
    }

    fn execute(&self, args: &str) -> Result<String> {
        if args.trim_start().starts_with('{') {
            // Arguments the text form cannot carry (a path with a space, text
            // containing the ` ||| ` separator) arrive as the original JSON.
            if let Ok(serde_json::Value::Object(fields)) =
                serde_json::from_str::<serde_json::Value>(args.trim())
                && let Some(result) = self.execute_fields(&fields)
            {
                return result;
            }
            return Ok("Invalid edit arguments: provide operation and file; write requires new_string, while replace/patch require old_string and new_string. Use fs for reads.".to_string());
        }
        let parts: Vec<&str> = args.splitn(2, ' ').collect();
        if parts.len() < 2 {
            return Ok(self.usage());
        }

        let cmd = parts[0];
        let rest = parts[1];

        match cmd {
            "read" => self.read_file(rest),
            "write" => self.write_file(rest),
            "replace" => self.replace_in_file(rest),
            "patch" => self.apply_patch(rest),
            "diff" => self.apply_unified_diff(rest),
            "rewrite" => self.rewrite_file(rest),
            "lines" => self.replace_lines(rest),
            _ => Ok(format!("Unknown edit command: {}\n{}", cmd, self.usage())),
        }
    }
}

impl EditTool {
    /// Run from the named fields of a tool call, with no text splitting.
    fn execute_fields(
        &self,
        fields: &serde_json::Map<String, serde_json::Value>,
    ) -> Option<Result<String>> {
        let text = |key: &str| fields.get(key).and_then(|v| v.as_str());
        let file = text("file").or_else(|| text("path"))?;
        let old = text("old_string").or_else(|| text("old_lines"));
        let new = text("new_string")
            .or_else(|| text("content"))
            .or_else(|| text("new_lines"));
        let operation = text("operation").unwrap_or(match (old, new) {
            (Some(_), _) => "replace",
            (None, Some(_)) => "write",
            (None, None) => "read",
        });
        match operation {
            "read" => Some(super::fs::read_file_window(
                file,
                0,
                super::fs::DEFAULT_READ_LIMIT,
            )),
            "write" => Some(self.write_to(file, new?)),
            "replace" => Some(self.replace_exact(file, old?, new?, "String", "Replaced in")),
            "patch" => Some(self.replace_exact(file, old?, new?, "Patch context", "Patched")),
            _ => None,
        }
    }

    fn read_file(&self, args: &str) -> Result<String> {
        let tokens: Vec<&str> = args.split_whitespace().collect();
        let Some(path) = tokens.first() else {
            return Ok("Usage: edit read <path> [offset] [limit]".to_string());
        };
        let offset = tokens
            .get(1)
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let limit = tokens
            .get(2)
            .and_then(|value| value.parse().ok())
            .unwrap_or(super::fs::DEFAULT_READ_LIMIT);
        super::fs::read_file_window(path, offset, limit)
    }

    fn write_file(&self, args: &str) -> Result<String> {
        let parts: Vec<&str> = args.splitn(2, ' ').collect();
        if parts.len() < 2 {
            return Ok("Usage: edit write <path> <content>".to_string());
        }

        self.write_to(parts[0], parts[1])
    }

    fn write_to(&self, path: &str, content: &str) -> Result<String> {
        let path = &expand_user_path(path);

        // Create parent dirs if needed
        if let Some(parent) = Path::new(path).parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create directory for {}", path))?;
        }

        // Backup existing file before overwriting
        if Path::new(path).exists() {
            backup_before_edit(Path::new(path))?;
        }

        crate::utils::write_atomic(Path::new(path), content)
            .with_context(|| format!("Failed to write {}", path))?;

        Ok(format!("Written {} bytes to {}", content.len(), path))
    }

    fn replace_in_file(&self, args: &str) -> Result<String> {
        // Format: edit replace <path> <old_string> <new_string>
        // We use a delimiter approach: path, then old|||new
        let delimiter = " ||| ";
        let parts: Vec<&str> = args.splitn(2, delimiter).collect();
        if parts.len() < 2 {
            return Ok(format!(
                "Usage: edit replace <path>{}<old_string>{}<new_string>",
                delimiter, delimiter
            ));
        }

        let path_part = parts[0];
        let path_parts: Vec<&str> = path_part.splitn(2, ' ').collect();
        if path_parts.len() < 2 {
            return Ok("Usage: edit replace <path> <old_string> ||| <new_string>".to_string());
        }

        self.replace_exact(
            path_parts[0],
            path_parts[1],
            parts[1],
            "String",
            "Replaced in",
        )
    }

    /// Replace the single occurrence of `old` in `path` with `new`.
    fn replace_exact(
        &self,
        path: &str,
        old: &str,
        new: &str,
        kind: &str,
        done: &str,
    ) -> Result<String> {
        let path = &expand_user_path(path);
        let content =
            fs::read_to_string(path).with_context(|| format!("Failed to read {}", path))?;

        let (old, new) = with_line_endings_of(&content, old, new);
        let (old, new) = (old.as_str(), new.as_str());
        if let Some(error) = replacement_match_error(path, &content, old, kind) {
            return Ok(error);
        }

        backup_before_edit(Path::new(path))?;

        let new_content = content.replacen(old, new, 1);
        crate::utils::write_atomic(Path::new(path), new_content)
            .with_context(|| format!("Failed to write {}", path))?;

        Ok(format!("{} {}", done, path))
    }

    fn apply_patch(&self, args: &str) -> Result<String> {
        // Format: edit patch <path> <old_lines> ||| <new_lines>
        let delimiter = " ||| ";
        let parts: Vec<&str> = args.splitn(2, delimiter).collect();
        if parts.len() < 2 {
            return Ok(format!(
                "Usage: edit patch <path>{}<old_lines>{}<new_lines>",
                delimiter, delimiter
            ));
        }

        let path_part = parts[0];
        let path_parts: Vec<&str> = path_part.splitn(2, ' ').collect();
        if path_parts.len() < 2 {
            return Ok("Usage: edit patch <path> <old_lines> ||| <new_lines>".to_string());
        }

        self.replace_exact(
            path_parts[0],
            path_parts[1],
            parts[1],
            "Patch context",
            "Patched",
        )
    }

    /// Apply a unified diff (git diff format) to a file.
    ///
    /// Format: edit diff `<path>`
    /// --- `<content with unified diff markers>`
    ///
    /// The diff must be a unified diff with @@ -start,count +start,count @@ headers.
    fn apply_unified_diff(&self, args: &str) -> Result<String> {
        // First line is path, rest is the diff content
        let (path, diff_content) = args.split_once('\n').unwrap_or((args, ""));
        let path = &expand_user_path(path.trim());
        if path.is_empty() {
            return Ok("Usage: edit diff <path>\n<unified diff content>".to_string());
        }

        if diff_content.trim().is_empty() {
            return Ok("No diff content provided.".to_string());
        }

        let file_content =
            fs::read_to_string(path).with_context(|| format!("Failed to read {}", path))?;

        let (new_content, hunk_count) = match apply_hunks(&file_content, diff_content) {
            Ok(applied) => applied,
            Err(problem) => {
                return Ok(format!("{problem} No edit was made to {path}."));
            }
        };

        backup_before_edit(Path::new(path))?;

        crate::utils::write_atomic(Path::new(path), new_content)
            .with_context(|| format!("Failed to write {}", path))?;

        Ok(format!("Applied diff to {} ({} hunks)", path, hunk_count))
    }

    /// Rewrite an entire file with new content.
    ///
    /// Format: edit rewrite <path>
    /// ---
    /// <new content>
    fn rewrite_file(&self, args: &str) -> Result<String> {
        // First line is path, rest is content
        let path = &expand_user_path(args.lines().next().unwrap_or("").trim());
        if path.is_empty() {
            return Ok("Usage: edit rewrite <path>\n<new content>".to_string());
        }

        // Everything after the path line, as given. A text file ends with a
        // newline unless the one being replaced did not.
        let mut content = args
            .split_once('\n')
            .map(|(_, rest)| rest)
            .unwrap_or("")
            .to_string();
        let keep_bare_end =
            fs::read_to_string(path).is_ok_and(|old| !old.is_empty() && !old.ends_with('\n'));
        if !content.is_empty() && !content.ends_with('\n') && !keep_bare_end {
            content.push('\n');
        }

        // Create parent dirs if needed
        if let Some(parent) = Path::new(path).parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create directory for {}", path))?;
        }

        // Backup existing file
        if Path::new(path).exists() {
            backup_before_edit(Path::new(path))?;
        }

        crate::utils::write_atomic(Path::new(path), &content)
            .with_context(|| format!("Failed to write {}", path))?;

        Ok(format!(
            "Rewrote {} ({} bytes, {} lines)",
            path,
            content.len(),
            content.lines().count()
        ))
    }

    /// Replace a range of lines by line numbers.
    ///
    /// Format: edit lines `<path>` `<start>-<end>` ||| `<new_lines>`
    /// Replaces lines start through end (1-based, inclusive) with new_lines.
    fn replace_lines(&self, args: &str) -> Result<String> {
        let delimiter = " ||| ";
        let parts: Vec<&str> = args.splitn(2, delimiter).collect();
        if parts.len() < 2 {
            return Ok(format!(
                "Usage: edit lines <path> <start>-<end>{}<new_lines>",
                delimiter
            ));
        }

        let path_range = parts[0].trim();
        let new_lines = parts[1];

        // Parse path and range
        let space_idx = path_range.rfind(' ').unwrap_or(0);
        let path = &expand_user_path(path_range[..space_idx].trim());
        let range_str = &path_range[space_idx..].trim();

        if path.is_empty() || range_str.is_empty() {
            return Ok("Usage: edit lines <path> <start>-<end> ||| <new_lines>".to_string());
        }

        let range_parts: Vec<&str> = range_str.split('-').collect();
        if range_parts.len() != 2 {
            return Ok("Range must be <start>-<end> (e.g., 5-10)".to_string());
        }

        let start: usize = range_parts[0].parse().unwrap_or(0);
        let end: usize = range_parts[1].parse().unwrap_or(0);

        if start == 0 || end == 0 || start > end {
            return Ok("Invalid line range. Must be 1-based and start <= end.".to_string());
        }

        let content =
            fs::read_to_string(path).with_context(|| format!("Failed to read {}", path))?;
        let mut file_lines: Vec<&str> = content.split_inclusive('\n').collect();

        let start_idx = start.saturating_sub(1);
        let end_idx = end.saturating_sub(1);

        if start_idx >= file_lines.len() {
            return Ok(format!(
                "Start line {} is beyond file length ({} lines)",
                start,
                file_lines.len()
            ));
        }

        backup_before_edit(Path::new(path))?;

        // Replace the range
        let new_lines_vec: Vec<&str> = new_lines.lines().collect();
        file_lines.splice(start_idx..=end_idx.min(file_lines.len() - 1), new_lines_vec);

        let new_content = join_lines(
            line_ending(&content),
            &file_lines,
            has_final_newline(&content),
        );
        crate::utils::write_atomic(Path::new(path), new_content)
            .with_context(|| format!("Failed to write {}", path))?;

        Ok(format!(
            "Replaced lines {}-{} in {} (now {} lines)",
            start,
            end,
            path,
            file_lines.len()
        ))
    }

    fn usage(&self) -> String {
        "Edit tool usage:\n\
         edit read <path> [offset] [limit]             - Legacy numbered read; prefer fs\n\
         edit write <path> <content>                   - Write file (creates dirs)\n\
         edit replace <path> <old> ||| <new>           - Replace first occurrence\n\
         edit patch <path> <old> ||| <new>             - Multi-line patch\n\
         edit diff <path>\n<unified diff>             - Apply unified diff\n\
         edit rewrite <path>\n<new content>            - Rewrite entire file\n\
         edit lines <path> <start>-<end> ||| <new>     - Replace line range"
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir() -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let count = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "openshield_edit_test_{}_{}",
            std::process::id(),
            count
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TEST_BACKUP_ROOT.with(|root| {
            *root.borrow_mut() = Some(dir.join("state"));
        });
        dir.to_string_lossy().into_owned()
    }

    fn cleanup(dir: &str) {
        let _ = fs::remove_dir_all(dir);
    }

    fn snapshot_files(root: &Path) -> Vec<PathBuf> {
        if !root.exists() {
            return Vec::new();
        }
        walkdir::WalkDir::new(root)
            .into_iter()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_type().is_file())
            .map(|entry| entry.into_path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "snapshot"))
            .collect()
    }

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(seconds, 0).expect("valid test timestamp")
    }

    fn pruning_config(days: u64, count: usize, bytes: u64) -> EditConfig {
        EditConfig {
            undo_retention_days: days,
            undo_max_snapshots_per_file: count,
            undo_max_total_bytes: bytes,
        }
    }

    fn write_snapshot(root: &Path, key: &str, created: DateTime<Utc>, size: usize) -> PathBuf {
        let path = root.join(key).join(format!(
            "{}-00000000-0000-4000-8000-000000000000.snapshot",
            created.format("%Y%m%dT%H%M%S%.9fZ")
        ));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, vec![b'x'; size]).unwrap();
        path
    }

    #[test]
    fn json_calls_keep_paths_with_spaces_and_separator_text_whole() {
        let dir = temp_dir();
        let file = format!("{}/My Notes.md", dir);
        let call = |value: serde_json::Value| {
            let raw = value.to_string();
            EditTool
                .execute(&crate::tools::normalize_tool_args("edit", &raw))
                .expect("edit runs")
        };

        call(serde_json::json!({"operation": "write", "file": file, "new_string": "a ||| b\n"}));
        assert_eq!(fs::read_to_string(&file).expect("written"), "a ||| b\n");
        assert!(!Path::new(&format!("{}/My", dir)).exists());

        // The separator inside old_string must not split the call.
        call(serde_json::json!({
            "operation": "replace", "file": file,
            "old_string": "a ||| b", "new_string": "c"
        }));
        assert_eq!(fs::read_to_string(&file).expect("replaced"), "c\n");

        let read = crate::tools::fs::FsTool
            .execute(&crate::tools::normalize_tool_args(
                "fs",
                &serde_json::json!({"operation": "read", "path": file, "offset": 0, "limit": 5})
                    .to_string(),
            ))
            .expect("fs reads");
        assert!(read.contains("| c"), "{read}");
        cleanup(&dir);
    }

    #[test]
    fn line_edits_keep_line_endings_and_final_newline() {
        let dir = temp_dir();
        let unix = format!("{}/unix.txt", dir);
        fs::write(&unix, "a\nb\nc\n").unwrap();
        EditTool
            .execute(&format!("lines {} 2-2 ||| B", unix))
            .unwrap();
        assert_eq!(fs::read_to_string(&unix).unwrap(), "a\nB\nc\n");

        let dos = format!("{}/dos.txt", dir);
        fs::write(&dos, "a\r\nb\r\nc\r\n").unwrap();
        EditTool
            .execute(&format!("lines {} 2-2 ||| B", dos))
            .unwrap();
        assert_eq!(fs::read_to_string(&dos).unwrap(), "a\r\nB\r\nc\r\n");

        let fresh = format!("{}/fresh.txt", dir);
        EditTool
            .execute(&format!("rewrite {}\nline one\nline two", fresh))
            .unwrap();
        assert_eq!(fs::read_to_string(&fresh).unwrap(), "line one\nline two\n");
        cleanup(&dir);
    }

    #[test]
    fn stale_diff_is_refused_without_editing() {
        let dir = temp_dir();
        let file = format!("{}/f.txt", dir);
        let original = "one\ntwo\nthree\nfour\n";
        fs::write(&file, original).unwrap();
        // The hunk claims line 2 is "three": made against another version.
        let out = EditTool
            .execute(&format!("diff {}\n@@ -2,1 +2,1 @@\n-three\n+THREE", file))
            .unwrap();
        assert!(out.contains("does not match"), "{out}");
        assert_eq!(fs::read_to_string(&file).unwrap(), original);

        let out = EditTool
            .execute(&format!("diff {}\n@@ -3,1 +3,1 @@\n-three\n+THREE", file))
            .unwrap();
        assert!(out.contains("Applied diff"), "{out}");
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "one\ntwo\nTHREE\nfour\n"
        );
        cleanup(&dir);
    }

    /// Diffs with no context lines say "after line N"; ones with a mistake in
    /// them must not land somewhere else.
    #[test]
    fn a_diff_lands_where_it_says_or_not_at_all() {
        let file = "one\ntwo\nthree\nfour\nfive\n";
        let applied = |diff: &str| apply_hunks(file, diff).map(|(text, _)| text);
        assert_eq!(
            applied("@@ -3,0 +4 @@\n+NEW").unwrap(),
            "one\ntwo\nthree\nNEW\nfour\nfive\n"
        );
        assert_eq!(
            applied("@@ -0,0 +1 @@\n+TOP\n@@ -5,0 +7 @@\n+END").unwrap(),
            "TOP\none\ntwo\nthree\nfour\nfive\nEND\n"
        );
        for (diff, why) in [
            ("@@ -100,0 +101,1 @@\n+NEW", "has 5 lines"),
            ("@@ -99999999999999999999999,0 +1 @@\n+NEW", "has 5 lines"),
            // The context line lost its space.
            ("@@ -3,2 +3,3 @@\nthree\n+NEW\n four", "starts with none of"),
            (
                "@@ -1 +1 @@\n-one\n+ONE\n@@ -1 +1 @@\n-one\n+uno",
                "overlap",
            ),
            (
                "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-one\n+ONE\n\
                 diff --git a/g b/g\n--- a/g\n+++ b/g\n@@ -5 +5 @@\n-five\n+G",
                "more than one file",
            ),
            (
                "--- a/f\n+++ b/f\n@@ -1 +1 @@\n-one\n+ONE\n--- a/g\n+++ b/g\n@@ -3,0 +4 @@\n+G",
                "more than one file",
            ),
        ] {
            let error = applied(diff).expect_err(diff);
            assert!(error.contains(why), "{diff:?}: {error}");
        }
    }

    #[test]
    fn a_diff_can_add_and_remove_the_final_newline() {
        let remove = "@@ -1,2 +1,2 @@\n a\n-b\n+b\n\\ No newline at end of file";
        assert_eq!(apply_hunks("a\nb\n", remove).unwrap().0, "a\nb");
        let add = "@@ -1,2 +1,2 @@\n a\n-b\n\\ No newline at end of file\n+b";
        assert_eq!(apply_hunks("a\nb", add).unwrap().0, "a\nb\n");
        // Not said: as it was.
        assert_eq!(
            apply_hunks("a\nb", "@@ -2 +2 @@\n-b\n+c").unwrap().0,
            "a\nc"
        );
    }

    #[test]
    fn a_diff_that_shows_line_endings_sets_them() {
        let applied = |file: &str, diff: &str| apply_hunks(file, diff).unwrap().0;
        assert_eq!(applied("a\nb\n", "@@ -1 +1 @@\n-a\n+a\r\n"), "a\r\nb\n");
        assert_eq!(applied("a\r\nb\r\n", "@@ -1 +1 @@\n-a\r\n+a\n"), "a\nb\r\n");
        // One that came through something that made all its lines CRLF.
        assert_eq!(applied("a\nb\n", "@@ -1 +1 @@\r\n-a\r\n+c\r\n"), "c\nb\n");
        // And one that shows none.
        assert_eq!(applied("a\r\nb\r\n", "@@ -1 +1 @@\n-a\n+c\n"), "c\r\nb\r\n");
    }

    /// What git writes for a change must give exactly that change.
    #[test]
    fn diffs_made_by_git_apply_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let (old_file, new_file) = (dir.path().join("old"), dir.path().join("new"));
        let mut seed = 7u32;
        let mut random = move |below: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) % below
        };
        for round in 0..45 {
            let mut old = String::new();
            let mut new = String::new();
            for _ in 0..1 + random(12) {
                // Some files with CRLF, some with both.
                let eol = match round % 5 {
                    0 => "\r\n",
                    1 if random(2) == 0 => "\r\n",
                    _ => "\n",
                };
                let line = format!("line {}{eol}", random(4));
                match random(5) {
                    0 => old.push_str(&line),
                    1 => new.push_str(&line),
                    2 => {
                        old.push_str(&line);
                        new.push_str(&format!("changed {}{eol}", random(3)));
                    }
                    _ => {
                        old.push_str(&line);
                        new.push_str(&line);
                    }
                }
            }
            if round % 3 == 0 {
                old = old.trim_end().to_string();
            }
            if round % 4 == 0 {
                new = new.trim_end().to_string();
            }
            if old == new || old.is_empty() {
                continue;
            }
            fs::write(&old_file, &old).unwrap();
            fs::write(&new_file, &new).unwrap();
            for context in ["-U0", "-U1", "-U3"] {
                let output = std::process::Command::new("git")
                    .args([
                        "-c",
                        "core.autocrlf=false",
                        "diff",
                        "--no-index",
                        "--no-color",
                    ])
                    .args(["--no-ext-diff", context, "old", "new"])
                    .current_dir(dir.path())
                    .output()
                    .unwrap();
                let diff = String::from_utf8(output.stdout).unwrap();
                let (applied, _) = apply_hunks(&old, &diff)
                    .unwrap_or_else(|error| panic!("{error}\n{old:?}\n{diff}"));
                if diff.contains('\r') || !old.contains('\r') || round % 5 == 0 {
                    assert_eq!(applied, new, "{context}\n{old:?}\n{diff}");
                } else {
                    // Only new LF lines, in a file with both endings.
                    assert_eq!(applied.replace('\r', ""), new.replace('\r', ""));
                }
            }
        }
    }

    #[test]
    fn edits_of_a_crlf_file_match_and_stay_crlf() {
        let dir = temp_dir();
        let file = format!("{dir}/dos.txt");
        fs::write(&file, "a\r\nb\r\nc\r\n").unwrap();
        let call = serde_json::json!({
            "operation": "replace", "file": file, "old_string": "a\nb", "new_string": "x\ny\nz"
        });
        let args = crate::tools::normalize_tool_args("edit", &call.to_string());
        let out = EditTool.execute(&args).unwrap();
        assert!(out.starts_with("Replaced in"), "{out}");
        assert_eq!(fs::read_to_string(&file).unwrap(), "x\r\ny\r\nz\r\nc\r\n");

        // Text that starts with a line break takes the whole of it.
        fs::write(&file, "a\r\nb\r\nc\r\n").unwrap();
        let call = serde_json::json!({
            "operation": "replace", "file": file, "old_string": "\nb", "new_string": ""
        });
        EditTool.execute(&call.to_string()).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "a\r\nc\r\n");

        // One stray CRLF does not turn the rest of the file into CRLF.
        fs::write(&file, "a\r\nb\nc\nd\n").unwrap();
        EditTool
            .execute(&format!("lines {file} 2-2 ||| B"))
            .unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "a\r\nB\nc\nd\n");
        cleanup(&dir);
    }

    #[test]
    fn old_text_that_ends_like_the_separator_is_replaced_whole() {
        let dir = temp_dir();
        let file = format!("{dir}/f.txt");
        fs::write(&file, "x |||\n").unwrap();
        let call = serde_json::json!({
            "operation": "replace", "file": file, "old_string": "x |||", "new_string": "NEW"
        });
        EditTool
            .execute(&crate::tools::normalize_tool_args(
                "edit",
                &call.to_string(),
            ))
            .unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "NEW\n");
        cleanup(&dir);
    }

    #[test]
    fn every_edit_command_reads_the_home_shorthand() {
        for call in [
            "diff ~/openshield-no-such-file\n@@ -1 +1 @@\n-a\n+b",
            "lines ~/openshield-no-such-file 1-1 ||| x",
        ] {
            let error = format!("{:#}", EditTool.execute(call).unwrap_err());
            assert!(!error.contains('~'), "{call}: {error}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn backups_are_closed_to_other_users() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir();
        let file = format!("{dir}/f.txt");
        fs::write(&file, "one").unwrap();
        EditTool.execute(&format!("write {file} two")).unwrap();
        let mode = fs::metadata(format!("{dir}/state"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
        cleanup(&dir);
    }

    #[test]
    fn test_read_file() {
        let dir = temp_dir();
        let path = format!("{}/test_read.txt", dir);
        fs::write(&path, "line1\nline2\nline3").unwrap();

        let tool = EditTool;
        let result = tool.execute(&format!("read {}", path)).unwrap();

        assert!(result.contains("line1"));
        assert!(result.contains("line2"));
        assert!(result.contains("line3"));
        cleanup(&dir);
    }

    #[test]
    fn replace_miss_returns_numbered_whitespace_context_without_editing() {
        let dir = temp_dir();
        let path = format!("{}/test_replace_context.txt", dir);
        let original = "fn main() {\n    println!(\"x\");\n}";
        fs::write(&path, original).unwrap();
        let old = "fn main() {\n  println!(\"x\");\n}";

        let result = EditTool
            .execute(&format!("replace {path} {old} ||| fn main() {{}}\n"))
            .unwrap();
        assert!(result.contains("differ only in whitespace"), "{result}");
        assert!(result.contains("2 |     println!"), "{result}");
        assert!(result.contains("fs cat"), "{result}");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert!(snapshot_files(&Path::new(&dir).join("state")).is_empty());
        cleanup(&dir);
    }

    #[test]
    fn ambiguous_replace_requires_unique_context_without_editing() {
        let dir = temp_dir();
        let path = format!("{}/test_ambiguous_replace.txt", dir);
        let original = "let value = 1;\nlet value = 1;";
        fs::write(&path, original).unwrap();

        let result = EditTool
            .execute(&format!("replace {path} let value = 1; ||| let value = 2;"))
            .unwrap();
        assert!(result.contains("matched 2 locations"), "{result}");
        assert!(result.contains("unique"), "{result}");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert!(snapshot_files(&Path::new(&dir).join("state")).is_empty());
        cleanup(&dir);
    }

    #[test]
    fn test_write_file() {
        let dir = temp_dir();
        let path = format!("{}/test_write.txt", dir);

        let tool = EditTool;
        let result = tool
            .execute(&format!("write {} Hello World", path))
            .unwrap();

        assert!(result.contains("Written"));
        let content = fs::read_to_string(&path).unwrap();
        assert_eq!(content, "Hello World");
        assert!(snapshot_files(&PathBuf::from(&dir).join("state")).is_empty());
        cleanup(&dir);
    }

    #[test]
    fn test_write_existing_file_backs_up_outside_worktree() {
        let dir = temp_dir();
        let work = PathBuf::from(&dir).join("work");
        let state = PathBuf::from(&dir).join("state");
        fs::create_dir_all(&work).unwrap();
        let path = work.join("main.rs");
        fs::write(&path, "before").unwrap();

        let tool = EditTool;
        tool.execute(&format!("write {} after", path.display()))
            .unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "after");
        assert!(!path.with_extension("openshield_backup").exists());
        let snapshots = snapshot_files(&state);
        assert_eq!(snapshots.len(), 1);
        assert!(snapshots[0].starts_with(&state));
        assert!(!snapshots[0].starts_with(&work));
        assert_eq!(fs::read_to_string(&snapshots[0]).unwrap(), "before");
        cleanup(&dir);
    }

    #[test]
    fn test_write_file_creates_dirs() {
        let dir = temp_dir();
        let path = format!("{}/subdir/nested/test.txt", dir);

        let tool = EditTool;
        let result = tool.execute(&format!("write {} content", path)).unwrap();

        assert!(result.contains("Written"));
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("content"));
        cleanup(&dir);
    }

    #[test]
    fn test_replace_in_file() {
        let dir = temp_dir();
        let path = format!("{}/test_replace.txt", dir);
        fs::write(&path, "Hello old world").unwrap();

        let tool = EditTool;
        let result = tool
            .execute(&format!("replace {} old ||| new", path))
            .unwrap();

        assert!(result.contains("Replaced"));
        let content = fs::read_to_string(&path).unwrap();
        assert_eq!(content, "Hello new world");
        cleanup(&dir);
    }

    #[test]
    fn test_replace_string_not_found() {
        let dir = temp_dir();
        let path = format!("{}/test_replace_notfound.txt", dir);
        fs::write(&path, "Hello world").unwrap();

        let tool = EditTool;
        let result = tool
            .execute(&format!("replace {} nonexistent ||| new", path))
            .unwrap();

        assert!(result.contains("not found"));
        cleanup(&dir);
    }

    #[test]
    fn test_patch_file() {
        let dir = temp_dir();
        let path = format!("{}/test_patch.txt", dir);
        fs::write(&path, "line1\nline2\nline3").unwrap();

        let tool = EditTool;
        let result = tool
            .execute(&format!(
                "patch {} line2\nline3 ||| line2_new\nline3_new",
                path
            ))
            .unwrap();

        assert!(result.contains("Patched"));
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("line2_new"));
        cleanup(&dir);
    }

    #[test]
    fn test_patch_context_not_found() {
        let dir = temp_dir();
        let path = format!("{}/test_patch_notfound.txt", dir);
        fs::write(&path, "Hello world").unwrap();

        let tool = EditTool;
        let result = tool
            .execute(&format!("patch {} nonexistent ||| new", path))
            .unwrap();

        assert!(result.contains("not found"));
        cleanup(&dir);
    }

    #[test]
    fn test_unknown_command() {
        let tool = EditTool;
        let result = tool.execute("unknown something").unwrap();
        assert!(result.contains("Unknown edit command"));
    }

    #[test]
    fn test_empty_args() {
        let tool = EditTool;
        let result = tool.execute("").unwrap();
        assert!(result.contains("Edit tool usage"));
    }

    #[test]
    fn test_rewrite_file() {
        let dir = temp_dir();
        let path = format!("{}/test_rewrite.txt", dir);
        fs::write(&path, "old content").unwrap();

        let tool = EditTool;
        let result = tool
            .execute(&format!("rewrite {}\nnew line 1\nnew line 2", path))
            .unwrap();

        assert!(result.contains("Rewrote"));
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("new line 1"));
        assert!(content.contains("new line 2"));
        assert!(!content.contains("old content"));
        cleanup(&dir);
    }

    #[test]
    fn test_rewrite_file_creates_new() {
        let dir = temp_dir();
        let path = format!("{}/new_file.txt", dir);

        let tool = EditTool;
        let result = tool
            .execute(&format!("rewrite {}\nbrand new content", path))
            .unwrap();

        assert!(result.contains("Rewrote"));
        let content = fs::read_to_string(&path).unwrap();
        assert_eq!(content, "brand new content\n");
        cleanup(&dir);
    }

    #[test]
    fn test_replace_lines() {
        let dir = temp_dir();
        let path = format!("{}/test_lines.txt", dir);
        fs::write(&path, "line1\nline2\nline3\nline4\nline5").unwrap();

        let tool = EditTool;
        let result = tool
            .execute(&format!("lines {} 2-4 ||| new2\nnew3\nnew4", path))
            .unwrap();

        assert!(result.contains("Replaced lines 2-4"));
        let content = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines[0], "line1");
        assert_eq!(lines[1], "new2");
        assert_eq!(lines[2], "new3");
        assert_eq!(lines[3], "new4");
        assert_eq!(lines[4], "line5");
        cleanup(&dir);
    }

    #[test]
    fn test_replace_lines_invalid_range() {
        let dir = temp_dir();
        let path = format!("{}/test_lines_invalid.txt", dir);
        fs::write(&path, "line1\nline2").unwrap();

        let tool = EditTool;
        let result = tool
            .execute(&format!("lines {} 5-10 ||| new", path))
            .unwrap();

        assert!(result.contains("beyond file length"));
        cleanup(&dir);
    }

    #[test]
    fn test_apply_unified_diff() {
        let dir = temp_dir();
        let path = format!("{}/test_diff.txt", dir);
        fs::write(&path, "line1\nline2\nline3\nline4\nline5").unwrap();

        let diff = format!(
            "{}\n@@ -2,3 +2,3 @@\n-line2\n+line2_modified\n line3\n-line4\n+line4_modified",
            path
        );

        let tool = EditTool;
        let result = tool.execute(&format!("diff {}", diff)).unwrap();

        assert!(result.contains("Applied diff"));
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("line2_modified"));
        assert!(content.contains("line4_modified"));
        assert!(content.contains("line1"));
        assert!(content.contains("line3"));
        assert!(content.contains("line5"));
        cleanup(&dir);
    }

    #[test]
    fn test_apply_unified_diff_no_hunks() {
        let dir = temp_dir();
        let path = format!("{}/test_diff_nohunks.txt", dir);
        fs::write(&path, "some content").unwrap();

        let tool = EditTool;
        let result = tool
            .execute(&format!("diff {}\nnot a valid diff", path))
            .unwrap();

        assert!(result.contains("No valid diff hunks"));
        cleanup(&dir);
    }

    #[test]
    fn test_external_backup_undo_round_trip() {
        let dir = temp_dir();
        let work = PathBuf::from(&dir).join("work");
        let state = PathBuf::from(&dir).join("state");
        fs::create_dir_all(&work).unwrap();
        let path = work.join("main.rs");
        fs::write(&path, "original").unwrap();
        let store = Arc::new(Mutex::new(None));

        let backup = backup_before_edit_in(&path, &state, &store).unwrap();
        fs::write(&path, "modified").unwrap();
        assert_eq!(fs::read_to_string(&backup).unwrap(), "original");
        let resolved = fs::canonicalize(&path).unwrap();
        assert_eq!(
            undo_last_edit_from(&store).unwrap(),
            format!("Undo successful: restored {}", resolved.display())
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        assert!(!backup.exists());
        assert_eq!(undo_last_edit_from(&store).unwrap(), "Nothing to undo");
        cleanup(&dir);
    }

    #[test]
    fn test_backup_keys_are_unique_across_projects_and_edits() {
        let dir = temp_dir();
        let state = PathBuf::from(&dir).join("state");
        let first_project = PathBuf::from(&dir).join("first");
        let second_project = PathBuf::from(&dir).join("second");
        fs::create_dir_all(&first_project).unwrap();
        fs::create_dir_all(&second_project).unwrap();
        let first_path = first_project.join("main.rs");
        let second_path = second_project.join("main.rs");
        fs::write(&first_path, "first-0").unwrap();
        fs::write(&second_path, "second-0").unwrap();
        let store = Arc::new(Mutex::new(None));

        let first = backup_before_edit_in(&first_path, &state, &store).unwrap();
        fs::write(&first_path, "first-1").unwrap();
        let latest = backup_before_edit_in(&first_path, &state, &store).unwrap();
        let other = backup_before_edit_in(&second_path, &state, &store).unwrap();

        assert_ne!(first, latest);
        assert_ne!(first.parent(), other.parent());
        assert_eq!(snapshot_files(&state).len(), 3);
        cleanup(&dir);
    }

    #[test]
    fn test_legacy_in_tree_backup_is_ignored() {
        let dir = temp_dir();
        let work = PathBuf::from(&dir).join("work");
        let state = PathBuf::from(&dir).join("state");
        fs::create_dir_all(&work).unwrap();
        let path = work.join("main.rs");
        let legacy = path.with_extension("openshield_backup");
        fs::write(&path, "immediate-before").unwrap();
        fs::write(&legacy, "legacy-wrong").unwrap();
        let store = Arc::new(Mutex::new(None));

        backup_before_edit_in(&path, &state, &store).unwrap();
        fs::write(&path, "modified").unwrap();
        undo_last_edit_from(&store).unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "immediate-before");
        assert_eq!(fs::read_to_string(&legacy).unwrap(), "legacy-wrong");
        cleanup(&dir);
    }

    #[test]
    fn test_restore_failure_keeps_undo_available() {
        let dir = temp_dir();
        let path = PathBuf::from(&dir).join("work.rs");
        let state = PathBuf::from(&dir).join("state");
        fs::write(&path, "original").unwrap();
        let store = Arc::new(Mutex::new(None));
        let backup = backup_before_edit_in(&path, &state, &store).unwrap();
        fs::write(&path, "modified").unwrap();
        fs::remove_file(&backup).unwrap();

        assert!(undo_last_edit_from(&store).is_err());
        assert!(store.lock().unwrap().is_some());
        fs::write(&backup, "original").unwrap();
        undo_last_edit_from(&store).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        cleanup(&dir);
    }

    #[test]
    fn test_backup_failure_does_not_modify_source() {
        let dir = temp_dir();
        let path = PathBuf::from(&dir).join("main.rs");
        let invalid_root = PathBuf::from(&dir).join("not-a-directory");
        fs::write(&path, "original").unwrap();
        fs::write(&invalid_root, "file").unwrap();
        TEST_BACKUP_ROOT.with(|root| {
            *root.borrow_mut() = Some(invalid_root);
        });

        let result = EditTool.execute(&format!("write {} modified", path.display()));

        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        cleanup(&dir);
    }

    #[test]
    fn pruning_removes_expired_snapshots_and_empty_key_directories() {
        let dir = temp_dir();
        let root = PathBuf::from(&dir).join("state");
        let old_key = "a".repeat(64);
        let recent_key = "b".repeat(64);
        let now = at(2_000_000);
        let old = write_snapshot(&root, &old_key, now - chrono::Duration::seconds(86_401), 1);
        let boundary = write_snapshot(
            &root,
            &recent_key,
            now - chrono::Duration::seconds(86_400),
            1,
        );
        let recent = write_snapshot(&root, &recent_key, now - chrono::Duration::seconds(10), 1);

        prune_snapshots(&root, &pruning_config(1, 0, 0), &now, None).unwrap();

        assert!(!old.exists());
        assert!(!root.join(&old_key).exists());
        assert!(boundary.exists());
        assert!(recent.exists());
        cleanup(&dir);
    }

    #[test]
    fn pruning_enforces_count_independently_for_each_file() {
        let dir = temp_dir();
        let root = PathBuf::from(&dir).join("state");
        let first_key = "a".repeat(64);
        let second_key = "b".repeat(64);
        let first: Vec<_> = (1..=4)
            .map(|seconds| write_snapshot(&root, &first_key, at(seconds), 1))
            .collect();
        let second: Vec<_> = (10..=12)
            .map(|seconds| write_snapshot(&root, &second_key, at(seconds), 1))
            .collect();

        prune_snapshots(&root, &pruning_config(0, 2, 0), &at(100), None).unwrap();

        assert!(!first[0].exists());
        assert!(!first[1].exists());
        assert!(first[2].exists());
        assert!(first[3].exists());
        assert!(!second[0].exists());
        assert!(second[1].exists());
        assert!(second[2].exists());
        cleanup(&dir);
    }

    #[test]
    fn pruning_enforces_total_size_globally_oldest_first() {
        let dir = temp_dir();
        let root = PathBuf::from(&dir).join("state");
        let first_key = "a".repeat(64);
        let second_key = "b".repeat(64);
        let oldest = write_snapshot(&root, &first_key, at(1), 10);
        let middle = write_snapshot(&root, &second_key, at(2), 10);
        let newest = write_snapshot(&root, &first_key, at(3), 10);

        prune_snapshots(&root, &pruning_config(0, 0, 20), &at(100), None).unwrap();

        assert!(!oldest.exists());
        assert!(middle.exists());
        assert!(newest.exists());
        cleanup(&dir);
    }

    #[test]
    fn size_cap_protects_recent_newest_but_age_disabled_does_not() {
        let dir = temp_dir();
        let root = PathBuf::from(&dir).join("state");
        let first_key = "a".repeat(64);
        let second_key = "b".repeat(64);
        let now = at(100_000);
        let recent = write_snapshot(&root, &first_key, now - chrono::Duration::seconds(10), 30);
        let expired = write_snapshot(
            &root,
            &second_key,
            now - chrono::Duration::seconds(90_000),
            10,
        );

        prune_snapshots(&root, &pruning_config(1, 0, 5), &now, None).unwrap();
        assert!(recent.exists());
        assert!(!expired.exists());

        let unprotected = write_snapshot(&root, &second_key, now, 10);
        prune_snapshots(&root, &pruning_config(0, 0, 5), &now, None).unwrap();
        assert!(!unprotected.exists());
        cleanup(&dir);
    }

    #[test]
    fn pending_undo_is_protected_from_every_pruning_pass() {
        let dir = temp_dir();
        let root = PathBuf::from(&dir).join("state");
        let key = "a".repeat(64);
        let now = at(1_000_000);
        let pending_path = write_snapshot(&root, &key, now - chrono::Duration::days(10), 20);
        let older_recent = write_snapshot(&root, &key, now - chrono::Duration::seconds(20), 20);
        let newest = write_snapshot(&root, &key, now - chrono::Duration::seconds(10), 20);
        let pending = (PathBuf::from("source"), pending_path.clone());

        prune_snapshots(&root, &pruning_config(1, 1, 1), &now, Some(&pending)).unwrap();

        assert!(pending_path.exists());
        assert!(newest.exists());
        assert!(!older_recent.exists());
        cleanup(&dir);
    }

    #[test]
    fn zero_disables_each_pruning_limit() {
        let dir = temp_dir();
        let root = PathBuf::from(&dir).join("state");
        let key = "a".repeat(64);
        let snapshots: Vec<_> = (1..=3)
            .map(|seconds| write_snapshot(&root, &key, at(seconds), 100))
            .collect();

        prune_snapshots(&root, &pruning_config(0, 0, 0), &at(100_000), None).unwrap();

        assert!(snapshots.iter().all(|path| path.exists()));
        cleanup(&dir);
    }

    #[test]
    fn pruning_ignores_unknown_files_and_directories() {
        let dir = temp_dir();
        let root = PathBuf::from(&dir).join("state");
        let key = "a".repeat(64);
        fs::create_dir_all(root.join(&key)).unwrap();
        let root_file = root.join("notes.txt");
        let unknown_dir_file = write_snapshot(&root, "not-a-key", at(1), 100);
        let malformed = root.join(&key).join("garbage.snapshot");
        let temporary = root.join(&key).join(".in-progress.tmp");
        let nested = write_snapshot(&root.join(&key), "nested", at(2), 100);
        let managed = write_snapshot(&root, &key, at(3), 100);
        fs::write(&root_file, "keep").unwrap();
        fs::write(&malformed, "keep").unwrap();
        fs::write(&temporary, "keep").unwrap();

        prune_snapshots(&root, &pruning_config(0, 0, 1), &at(100), None).unwrap();

        assert!(!managed.exists());
        assert_eq!(fs::read_to_string(&root_file).unwrap(), "keep");
        assert_eq!(fs::read_to_string(&malformed).unwrap(), "keep");
        assert_eq!(fs::read_to_string(&temporary).unwrap(), "keep");
        assert!(unknown_dir_file.exists());
        assert!(nested.exists());
        cleanup(&dir);
    }

    #[test]
    fn pruning_errors_never_fail_backup_or_undo() {
        let dir = temp_dir();
        let root = PathBuf::from(&dir).join("state");
        let path = PathBuf::from(&dir).join("main.rs");
        fs::write(&path, "original").unwrap();
        let store = Arc::new(Mutex::new(None));

        let backup = backup_before_edit_with_pruner(
            &path,
            &root,
            &store,
            &EditConfig::default(),
            &Once::new(),
            &at(100),
            |_, _, _, _| Err(anyhow::anyhow!("injected pruning failure")),
        )
        .unwrap();
        assert!(backup.exists());
        fs::write(&path, "modified").unwrap();
        undo_last_edit_from(&store).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        cleanup(&dir);
    }

    #[test]
    fn post_backup_pruning_keeps_new_pending_snapshot() {
        let dir = temp_dir();
        let root = PathBuf::from(&dir).join("state");
        let path = PathBuf::from(&dir).join("main.rs");
        fs::write(&path, "first").unwrap();
        let store = Arc::new(Mutex::new(None));
        let config = pruning_config(0, 1, 0);
        let first_prune = Once::new();

        let first = backup_before_edit_with_pruner(
            &path,
            &root,
            &store,
            &config,
            &first_prune,
            &at(100),
            prune_snapshots,
        )
        .unwrap();
        fs::write(&path, "second").unwrap();
        let second = backup_before_edit_with_pruner(
            &path,
            &root,
            &store,
            &config,
            &first_prune,
            &at(100),
            prune_snapshots,
        )
        .unwrap();

        assert!(!first.exists());
        assert!(second.exists());
        assert_eq!(snapshot_files(&root), vec![second]);
        cleanup(&dir);
    }

    #[test]
    fn pruning_runs_once_before_first_and_after_each_backup() {
        let dir = temp_dir();
        let root = PathBuf::from(&dir).join("state");
        let path = PathBuf::from(&dir).join("main.rs");
        fs::write(&path, "first").unwrap();
        let store = Arc::new(Mutex::new(None));
        let first_prune = Once::new();
        let calls = std::cell::Cell::new(0);
        let pruner = |_: &Path, _: &EditConfig, _: &DateTime<Utc>, _: Option<&BackupPair>| {
            calls.set(calls.get() + 1);
            Ok(())
        };

        backup_before_edit_with_pruner(
            &path,
            &root,
            &store,
            &EditConfig::default(),
            &first_prune,
            &at(100),
            pruner,
        )
        .unwrap();
        fs::write(&path, "second").unwrap();
        backup_before_edit_with_pruner(
            &path,
            &root,
            &store,
            &EditConfig::default(),
            &first_prune,
            &at(100),
            pruner,
        )
        .unwrap();

        assert_eq!(calls.get(), 3);
        cleanup(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn pruning_does_not_follow_symlinks_outside_backup_root() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir();
        let root = PathBuf::from(&dir).join("state");
        let outside = PathBuf::from(&dir).join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let outside_file = outside.join("keep.snapshot");
        fs::write(&outside_file, "keep").unwrap();
        let linked_key = "b".repeat(64);
        symlink(&outside, root.join(&linked_key)).unwrap();
        let linked_snapshot = write_snapshot(&root, &"a".repeat(64), at(1), 10);
        fs::remove_file(&linked_snapshot).unwrap();
        symlink(&outside_file, &linked_snapshot).unwrap();

        prune_snapshots(&root, &pruning_config(0, 0, 1), &at(100), None).unwrap();

        assert_eq!(fs::read_to_string(&outside_file).unwrap(), "keep");
        assert!(fs::symlink_metadata(&linked_snapshot).is_ok());
        cleanup(&dir);
    }
}
