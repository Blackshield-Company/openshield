use std::path::{Path, PathBuf};

pub fn normalize_rel(path: &str) -> String {
    let path = path.replace('\\', "/");
    let path = path.trim_start_matches("./");
    path.trim_start_matches('/').to_string()
}

pub fn is_state_path(path: &str) -> bool {
    normalize_rel(path).split('/').any(|component| {
        component == ".opencode" || component == ".openshield" || component.starts_with(".heatrun")
    })
}

fn match_opts() -> glob::MatchOptions {
    glob::MatchOptions {
        case_sensitive: true,
        require_literal_separator: true,
        require_literal_leading_dot: false,
    }
}

pub fn matches_scope(path: &str, patterns: &[String]) -> bool {
    let path = normalize_rel(path);
    let opts = match_opts();
    for pattern in patterns {
        let pattern = normalize_rel(pattern);
        if let Ok(compiled) = glob::Pattern::new(&pattern) {
            if compiled.matches_with(&path, opts) {
                return true;
            }
        } else if pattern == path {
            return true;
        }
    }
    false
}

pub fn is_hidden_path(path: &str, hidden: &[String]) -> bool {
    let path = normalize_rel(path);
    hidden.iter().any(|item| normalize_rel(item) == path)
}

pub fn is_collateral(path: &str, scope: &[String], hidden: &[String]) -> bool {
    if is_state_path(path) || is_hidden_path(path, hidden) {
        return false;
    }
    !matches_scope(path, scope)
}

pub fn collateral_files(changed: &[String], scope: &[String], hidden: &[String]) -> Vec<String> {
    let mut out: Vec<String> = changed
        .iter()
        .filter(|path| is_collateral(path, scope, hidden))
        .cloned()
        .collect();
    out.sort();
    out.dedup();
    out
}

pub fn is_stray_name(path: &str) -> bool {
    let normalized = normalize_rel(path);
    let name = normalized.rsplit('/').next().unwrap_or(&normalized);
    name.ends_with(".openshield_backup")
        || name.ends_with(".orig")
        || name.ends_with(".rej")
        || name.ends_with(".bak")
}

pub fn stray_files(changed: &[String], untracked: &[String]) -> Vec<String> {
    let untracked: std::collections::BTreeSet<String> =
        untracked.iter().map(|path| normalize_rel(path)).collect();
    let mut out: Vec<String> = changed
        .iter()
        .filter(|path| {
            let path = normalize_rel(path);
            untracked.contains(&path) && is_stray_name(&path)
        })
        .map(|path| normalize_rel(path))
        .collect();
    out.sort();
    out.dedup();
    out
}

pub fn walk_files(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    walk_rec(root, root, &mut out)?;
    out.sort();
    Ok(out)
}

fn walk_rec(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            walk_rec(root, &path, out)?;
        } else if kind.is_file()
            && let Ok(rel) = path.strip_prefix(root)
        {
            out.push(rel.to_path_buf());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_globs_and_exact_paths() {
        let scope = vec![
            "src/core/gltf.odin".to_string(),
            "src/**/*.py".to_string(),
            "*.md".to_string(),
        ];
        assert!(matches_scope("src/core/gltf.odin", &scope));
        assert!(matches_scope("./src/core/gltf.odin", &scope));
        assert!(matches_scope("src/foo/bar.py", &scope));
        assert!(matches_scope("README.md", &scope));
        assert!(!matches_scope("src/foo.py", &["*.py".to_string()]));
        assert!(!matches_scope("other/file.py", &scope));
    }

    #[test]
    fn collateral_excludes_scope_hidden_and_state() {
        let scope = vec!["src/**".to_string()];
        let hidden = vec!["tests/hidden_test.py".to_string()];
        assert!(!is_collateral("src/a.py", &scope, &hidden));
        assert!(is_collateral("README.md", &scope, &hidden));
        assert!(!is_collateral("tests/hidden_test.py", &scope, &hidden));
        assert!(!is_collateral(".opencode/state.json", &scope, &hidden));
        assert!(!is_collateral(".openshield/config.toml", &scope, &hidden));
        assert!(!is_collateral(".heatrun-cache/x", &scope, &hidden));
        assert!(is_collateral("notes.txt", &scope, &hidden));
        assert!(!is_state_path("src/heatrun.txt"));
        let changed = vec![
            "src/a.py".into(),
            "README.md".into(),
            "tests/hidden_test.py".into(),
            ".opencode/x".into(),
        ];
        assert_eq!(
            collateral_files(&changed, &scope, &hidden),
            vec!["README.md".to_string()]
        );
    }

    #[test]
    fn stray_backups_stay_collateral_and_need_untracked() {
        let scope = vec!["src/app.txt".to_string()];
        let hidden = Vec::new();
        assert!(is_collateral("src/app.openshield_backup", &scope, &hidden));
        assert!(is_stray_name("src/app.openshield_backup"));
        assert!(is_stray_name("file.orig"));
        assert!(is_stray_name("dir/file.rej"));
        assert!(is_stray_name("notes.bak"));
        assert!(!is_stray_name("file.backup"));
        assert!(!is_stray_name("src/app.txt"));
        let changed = vec![
            "src/app.txt".into(),
            "src/app.openshield_backup".into(),
            "notes.bak".into(),
            "tracked.orig".into(),
            "extra.txt".into(),
        ];
        let untracked = vec![
            "src/app.openshield_backup".into(),
            "notes.bak".into(),
            "extra.txt".into(),
        ];
        assert_eq!(
            stray_files(&changed, &untracked),
            vec![
                "notes.bak".to_string(),
                "src/app.openshield_backup".to_string(),
            ]
        );
        assert!(is_collateral("src/app.openshield_backup", &scope, &hidden));
        assert!(is_collateral("notes.bak", &scope, &hidden));
    }

    #[test]
    fn collateral_sorts_dedups_and_strays_normalize() {
        let changed = vec![
            "z.txt".into(),
            "a.txt".into(),
            "z.txt".into(),
            "./src\\z.bak".into(),
            "src/in-scope.rs".into(),
        ];
        let scope = vec!["src/*.rs".into()];
        assert!(!is_collateral("src\\in-scope.rs", &scope, &[]));
        assert_eq!(
            collateral_files(&changed, &scope, &[]),
            vec![
                "./src\\z.bak".to_string(),
                "a.txt".to_string(),
                "z.txt".to_string()
            ]
        );
        assert_eq!(
            stray_files(&changed, &["./src\\z.bak".into(), "z.txt".into()]),
            vec!["src/z.bak".to_string()]
        );
    }

    #[test]
    fn malformed_glob_only_matches_its_literal_path() {
        let patterns = vec!["[".to_string()];
        assert!(matches_scope("[", &patterns));
        assert!(matches_scope("./[", &patterns));
        assert!(!matches_scope("other", &patterns));
        assert!(matches_scope(".hidden/file.rs", &["**/*.rs".to_string()]));
    }

    #[test]
    fn walk_files_returns_sorted_recursive_files_and_ignores_non_directories() {
        let root = std::env::temp_dir().join(format!(
            "openshield-eval-scope-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let tree = root.join("tree");
        std::fs::create_dir_all(tree.join("nested").join("deeper")).unwrap();
        std::fs::create_dir_all(tree.join("empty")).unwrap();
        std::fs::write(tree.join("z.txt"), "z").unwrap();
        std::fs::write(tree.join("a.txt"), "a").unwrap();
        std::fs::write(tree.join("nested").join("b.txt"), "b").unwrap();
        std::fs::write(tree.join("nested").join("deeper").join("c.txt"), "c").unwrap();

        assert!(walk_files(&root.join("missing")).unwrap().is_empty());
        assert!(walk_files(&tree.join("a.txt")).unwrap().is_empty());
        assert_eq!(
            walk_files(&tree).unwrap(),
            vec![
                PathBuf::from("a.txt"),
                PathBuf::from("nested").join("b.txt"),
                PathBuf::from("nested").join("deeper").join("c.txt"),
                PathBuf::from("z.txt"),
            ]
        );

        std::fs::remove_dir_all(root).unwrap();
    }
}
