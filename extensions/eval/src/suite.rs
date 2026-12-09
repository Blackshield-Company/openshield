use std::path::{Path, PathBuf};

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct Task {
    pub id: String,
    pub source: String,
    pub origin: String,
    pub repo: String,
    pub base_commit: String,
    pub prompt: String,
    #[serde(default)]
    pub scope: Vec<String>,
    #[serde(default)]
    pub setup: Option<String>,
    pub test_cmd: String,
    #[serde(default)]
    pub regression_cmd: Option<String>,
    #[serde(default)]
    pub agent_env_note: Option<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(skip)]
    pub dir: PathBuf,
    #[serde(skip)]
    pub hidden_dir: PathBuf,
}

impl Task {
    pub fn agent_prompt(&self) -> String {
        match self
            .agent_env_note
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(note) => format!("{}\n\n{note}", self.prompt),
            None => self.prompt.clone(),
        }
    }

    pub fn hidden_paths(&self) -> Vec<String> {
        crate::scope::walk_files(&self.hidden_dir)
            .unwrap_or_default()
            .into_iter()
            .map(|p| crate::scope::normalize_rel(&p.to_string_lossy()))
            .collect()
    }
}

pub fn load_suite(dir: &Path) -> anyhow::Result<Vec<Task>> {
    let tasks_dir = dir.join("tasks");
    if !tasks_dir.is_dir() {
        anyhow::bail!("suite tasks dir not found: {}", tasks_dir.display());
    }
    let mut tasks = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for entry in std::fs::read_dir(&tasks_dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let toml_path = entry.path().join("task.toml");
        if !toml_path.is_file() {
            continue;
        }
        let text = std::fs::read_to_string(&toml_path)?;
        let mut task: Task = toml::from_str(&text)
            .map_err(|e| anyhow::anyhow!("parse {}: {e}", toml_path.display()))?;
        if task.id.is_empty() {
            anyhow::bail!("{} has an empty id", toml_path.display());
        }
        if !seen.insert(task.id.clone()) {
            anyhow::bail!("duplicate task id {}", task.id);
        }
        task.hidden_dir = entry.path().join("hidden");
        task.dir = entry.path();
        tasks.push(task);
    }
    tasks.sort_by(|a, b| a.id.cmp(&b.id));
    if tasks.is_empty() {
        anyhow::bail!("no tasks in {}", tasks_dir.display());
    }
    Ok(tasks)
}

pub fn format_task_list(tasks: &[Task]) -> String {
    let mut out = String::new();
    for task in tasks {
        out.push_str(&format!("{}\t{}\t{}\n", task.id, task.source, task.origin));
    }
    out.push_str(&format!("{} tasks\n", tasks.len()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_task_toml_optional_fields() {
        let raw = r#"
id = "demo"
source = "swebench-lite"
origin = "https://example.test/commit/abc"
repo = "/tmp/repo.git"
base_commit = "deadbeef"
prompt = "fix the bug"
scope = ["src/**/*.py", "README.md"]
test_cmd = "pytest -q"
"#;
        let task: Task = toml::from_str(raw).unwrap();
        assert_eq!(task.id, "demo");
        assert_eq!(task.source, "swebench-lite");
        assert!(task.setup.is_none());
        assert!(task.regression_cmd.is_none());
        assert!(task.agent_env_note.is_none());
        assert!(task.timeout_secs.is_none());
        assert_eq!(task.scope.len(), 2);
        assert_eq!(task.agent_prompt(), "fix the bug");
    }

    #[test]
    fn appends_agent_env_note() {
        let raw = r#"
id = "demo"
source = "repo-history"
origin = "origin"
repo = "/tmp/repo"
base_commit = "abc"
prompt = "do the thing"
test_cmd = "true"
agent_env_note = "use $HEATRUN_ENV"
timeout_secs = 30
"#;
        let task: Task = toml::from_str(raw).unwrap();
        assert_eq!(task.timeout_secs, Some(30));
        let prompt = task.agent_prompt();
        assert!(prompt.starts_with("do the thing"));
        assert!(prompt.contains("use $HEATRUN_ENV"));
    }

    #[test]
    fn loads_suite_directory() {
        let root = std::env::temp_dir().join(format!(
            "heatrun-suite-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let task_dir = root.join("tasks").join("alpha");
        std::fs::create_dir_all(task_dir.join("hidden")).unwrap();
        std::fs::write(
            task_dir.join("task.toml"),
            r#"
id = "alpha"
source = "repo-history"
origin = "o"
repo = "/tmp/r"
base_commit = "c"
prompt = "p"
test_cmd = "true"
"#,
        )
        .unwrap();
        let tasks = load_suite(&root).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].id, "alpha");
        assert!(tasks[0].hidden_dir.ends_with("hidden"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
