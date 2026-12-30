// The library offers these to embedders; the program itself does not use them.
#![allow(dead_code)]

/// Simple inline diff generator for file edits.
/// Produces a unified-diff-style output without external dependencies.
///
/// Generate a diff between old and new content.
pub fn generate_diff(old: &str, new: &str, path: &str) -> String {
    // With their endings, so that a change of only those is one as well.
    let old_lines: Vec<&str> = old.split_inclusive('\n').collect();
    let new_lines: Vec<&str> = new.split_inclusive('\n').collect();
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
        push_line(&mut result, ' ', line);
    }
    for line in &old_lines[prefix..old_changed_end] {
        push_line(&mut result, '-', line);
    }
    for line in &new_lines[prefix..new_changed_end] {
        push_line(&mut result, '+', line);
    }
    for line in &old_lines[old_changed_end..old_changed_end + after] {
        push_line(&mut result, ' ', line);
    }

    result.pop();
    result
}

fn push_line(out: &mut String, mark: char, line: &str) {
    out.push(mark);
    out.push_str(line);
    if !line.ends_with('\n') {
        out.push_str("\n\\ No newline at end of file\n");
    }
}

/// The file a preview is for, found the way the edit tool finds it.
fn read_file(path: &str) -> std::io::Result<String> {
    std::fs::read_to_string(shellexpand::tilde(path).as_ref())
}

/// Generate a diff preview for a replace operation.
pub fn preview_replace(path: &str, old_str: &str, new_str: &str) -> Result<String, String> {
    let content = read_file(path).map_err(|e| format!("Cannot read {}: {}", path, e))?;

    let (old_str, new_str) = &crate::tools::edit::with_line_endings_of(&content, old_str, new_str);
    if !content.contains(old_str) {
        return Err(format!("String not found in {}", path));
    }

    let new_content = content.replacen(old_str, new_str, 1);
    Ok(generate_diff(&content, &new_content, path))
}

/// Generate a diff preview for a patch operation.
pub fn preview_patch(path: &str, old_lines: &str, new_lines: &str) -> Result<String, String> {
    let content = read_file(path).map_err(|e| format!("Cannot read {}: {}", path, e))?;

    let (old_lines, new_lines) =
        &crate::tools::edit::with_line_endings_of(&content, old_lines, new_lines);
    if !content.contains(old_lines) {
        return Err(format!("Patch context not found in {}", path));
    }

    let new_content = content.replacen(old_lines, new_lines, 1);
    Ok(generate_diff(&content, &new_content, path))
}

/// Generate a diff preview for a write operation.
pub fn preview_write(path: &str, new_content: &str) -> Result<String, String> {
    let old_content = match read_file(path) {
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
            ("a\n", "a\na\n", "--- x\n+++ x\n@@ -1,1 +1,2 @@\n a\n+a"),
            ("a\na\n", "a\n", "--- x\n+++ x\n@@ -1,2 +1,1 @@\n a\n-a"),
            (
                "a\nc\n",
                "a\nb\nc\n",
                "--- x\n+++ x\n@@ -1,2 +1,3 @@\n a\n+b\n c",
            ),
            ("", "a\nb\n", "--- x\n+++ x\n@@ -0,0 +1,2 @@\n+a\n+b"),
            ("a\n", "", "--- x\n+++ x\n@@ -1,1 +0,0 @@\n-a"),
            // Without a final newline git needs the note to apply it.
            (
                "a\nb",
                "a\nb\n",
                "--- x\n+++ x\n@@ -1,2 +1,2 @@\n a\n-b\n\\ No newline at end of file\n+b",
            ),
            (
                "a\nb",
                "A\nb",
                "--- x\n+++ x\n@@ -1,2 +1,2 @@\n-a\n+A\n b\n\\ No newline at end of file",
            ),
            ("a\r\n", "a\n", "--- x\n+++ x\n@@ -1,1 +1,1 @@\n-a\r\n+a"),
        ];
        for (old, new, expected) in cases {
            assert_eq!(generate_diff(old, new, "x"), expected);
        }
        assert!(!generate_diff("same", "same", "x").contains("@@"));
    }

    #[test]
    fn preview_of_a_crlf_file_shows_what_the_edit_will_do() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dos.txt");
        std::fs::write(&path, "a\r\nb\r\n").unwrap();
        let diff = preview_replace(path.to_str().unwrap(), "a\nb", "a\nc").unwrap();
        assert!(diff.ends_with(" a\r\n-b\r\n+c\r"), "{diff:?}");
    }

    #[test]
    fn write_preview_surfaces_read_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        assert!(preview_write(path, "content").is_err());
    }
}
