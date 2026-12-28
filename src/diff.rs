/// Simple inline diff generator for file edits.
/// Produces a unified-diff-style output without external dependencies.
///
/// Generate a diff between old and new content.
pub fn generate_diff(old: &str, new: &str, path: &str) -> String {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let mut result = format!("--- {}\n+++ {}\n", path, path);

    let mut prefix = 0;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    if prefix == old_lines.len() && prefix == new_lines.len() {
        result.pop();
        return result;
    }

    let mut suffix = 0;
    while suffix < old_lines.len() - prefix
        && suffix < new_lines.len() - prefix
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let old_changed_end = old_lines.len() - suffix;
    let new_changed_end = new_lines.len() - suffix;
    let before = prefix.min(2);
    let after = suffix.min(2);
    let hunk_start = prefix - before;
    let old_count = before + (old_changed_end - prefix) + after;
    let new_count = before + (new_changed_end - prefix) + after;
    let old_start = if old_count == 0 {
        hunk_start
    } else {
        hunk_start + 1
    };
    let new_start = if new_count == 0 {
        hunk_start
    } else {
        hunk_start + 1
    };
    result.push_str(&format!(
        "@@ -{old_start},{old_count} +{new_start},{new_count} @@\n"
    ));

    for line in &old_lines[hunk_start..prefix] {
        result.push_str(&format!(" {line}\n"));
    }
    for line in &old_lines[prefix..old_changed_end] {
        result.push_str(&format!("-{line}\n"));
    }
    for line in &new_lines[prefix..new_changed_end] {
        result.push_str(&format!("+{line}\n"));
    }
    for line in &old_lines[old_changed_end..old_changed_end + after] {
        result.push_str(&format!(" {line}\n"));
    }

    result.pop();
    result
}

/// Generate a diff preview for a replace operation.
pub fn preview_replace(path: &str, old_str: &str, new_str: &str) -> Result<String, String> {
    let content =
        std::fs::read_to_string(path).map_err(|e| format!("Cannot read {}: {}", path, e))?;

    if !content.contains(old_str) {
        return Err(format!("String not found in {}", path));
    }

    let new_content = content.replacen(old_str, new_str, 1);
    Ok(generate_diff(&content, &new_content, path))
}

/// Generate a diff preview for a patch operation.
pub fn preview_patch(path: &str, old_lines: &str, new_lines: &str) -> Result<String, String> {
    let content =
        std::fs::read_to_string(path).map_err(|e| format!("Cannot read {}: {}", path, e))?;

    if !content.contains(old_lines) {
        return Err(format!("Patch context not found in {}", path));
    }

    let new_content = content.replacen(old_lines, new_lines, 1);
    Ok(generate_diff(&content, &new_content, path))
}

/// Generate a diff preview for a write operation.
pub fn preview_write(path: &str, new_content: &str) -> Result<String, String> {
    let old_content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(format!("Cannot read {}: {}", path, err)),
    };
    Ok(generate_diff(&old_content, new_content, path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_diff_basic() {
        let old = "line1\nline2\nline3";
        let new = "line1\nline2_modified\nline3";
        let diff = generate_diff(old, new, "test.txt");
        assert!(diff.contains("--- test.txt"));
        assert!(diff.contains("+++ test.txt"));
        assert!(diff.contains("-line2"));
        assert!(diff.contains("+line2_modified"));
    }

    #[test]
    fn test_diff_addition() {
        let old = "line1\nline2";
        let new = "line1\nline2\nline3";
        let diff = generate_diff(old, new, "test.txt");
        assert!(diff.contains("+line3"));
    }

    #[test]
    fn test_diff_deletion() {
        let old = "line1\nline2\nline3";
        let new = "line1\nline3";
        let diff = generate_diff(old, new, "test.txt");
        assert!(diff.contains("-line2"));
    }

    #[test]
    fn exact_hunks_preserve_duplicate_and_inserted_lines() {
        let cases = [
            ("a", "a\na", "--- x\n+++ x\n@@ -1,1 +1,2 @@\n a\n+a"),
            ("a\na", "a", "--- x\n+++ x\n@@ -1,2 +1,1 @@\n a\n-a"),
            (
                "a\nc",
                "a\nb\nc",
                "--- x\n+++ x\n@@ -1,2 +1,3 @@\n a\n+b\n c",
            ),
            ("", "a\nb", "--- x\n+++ x\n@@ -0,0 +1,2 @@\n+a\n+b"),
            ("a", "", "--- x\n+++ x\n@@ -1,1 +0,0 @@\n-a"),
        ];
        for (old, new, expected) in cases {
            assert_eq!(generate_diff(old, new, "x"), expected);
        }
        assert!(!generate_diff("same", "same", "x").contains("@@"));
    }

    #[test]
    fn write_preview_surfaces_read_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        assert!(preview_write(path, "content").is_err());
    }
}
