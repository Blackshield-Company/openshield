//! Plugin / Hook System — Register custom tools at runtime.
//!
//! Loads `.openshield/hooks/` directory for user-defined tool scripts.
//! Scripts are executable files named `<tool_name>.sh` or `<tool_name>.py`.
//! Plugin / Hook System — Load custom tools from `.openshield/hooks/`

#![allow(dead_code)]

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// A user-defined plugin tool.
#[derive(Debug, Clone)]
pub struct PluginTool {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub interpreter: Option<String>,
}

impl crate::tools::Tool for PluginTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn execute(&self, args: &str) -> Result<String> {
        let interpreter = self.interpreter.as_deref().ok_or_else(|| {
            anyhow::anyhow!("Plugin '{}' has no recognized interpreter", self.name)
        })?;
        let mut cmd = std::process::Command::new(interpreter);
        cmd.arg(&self.path);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to spawn plugin '{}'", self.name))?;

        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write;
            stdin
                .write_all(args.as_bytes())
                .with_context(|| format!("Failed to write to plugin '{}'", self.name))?;
        }

        let output = child
            .wait_with_output()
            .with_context(|| format!("Plugin '{}' failed", self.name))?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();

        if !output.status.success() {
            anyhow::bail!(
                "Plugin '{}' exited with {}: {}",
                self.name,
                output.status,
                if stderr.is_empty() { stdout } else { stderr }
            );
        }

        Ok(stdout)
    }
}

/// Registry of loaded plugins.
#[derive(Debug, Default)]
pub struct PluginRegistry {
    plugins: HashMap<String, PluginTool>,
}

impl PluginRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Scan `~/.config/openshield/hooks/` and `.openshield/hooks/` for plugin scripts.
    pub fn load_from_disk(&mut self) -> Result<usize> {
        let mut count = 0;

        let dirs = [
            dirs::config_dir().map(|d| d.join("openshield").join("hooks")),
            Some(PathBuf::from(".openshield/hooks")),
        ];

        for dir in dirs.iter().flatten() {
            if !dir.exists() {
                continue;
            }
            for entry in std::fs::read_dir(dir)?.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let ext = path.extension().and_then(|e| e.to_str());
                let name = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();

                if name.is_empty() || name.starts_with('.') {
                    continue;
                }

                let interpreter = match ext {
                    Some("sh") => Some("bash".to_string()),
                    Some("py") => Some("python3".to_string()),
                    Some("js") => Some("node".to_string()),
                    Some("rb") => Some("ruby".to_string()),
                    _ => {
                        // Skip files with unrecognized extensions — don't execute arbitrary files
                        continue;
                    }
                };

                let description = Self::extract_description(&path)
                    .unwrap_or_else(|| format!("User-defined plugin: {}", name));

                self.plugins.insert(
                    name.clone(),
                    PluginTool {
                        name,
                        description,
                        path,
                        interpreter,
                    },
                );
                count += 1;
            }
        }

        Ok(count)
    }

    fn extract_description(path: &Path) -> Option<String> {
        let content = std::fs::read_to_string(path).ok()?;
        for line in content.lines().take(5) {
            if let Some(desc) = line.strip_prefix("# desc:") {
                return Some(desc.trim().to_string());
            }
            if let Some(desc) = line.strip_prefix("// desc:") {
                return Some(desc.trim().to_string());
            }
        }
        None
    }

    pub fn get(&self, name: &str) -> Option<&PluginTool> {
        self.plugins.get(name)
    }

    pub fn list(&self) -> Vec<&PluginTool> {
        self.plugins.values().collect()
    }

    pub fn create_scaffold(&self, name: &str) -> Result<PathBuf> {
        let hook_dir = PathBuf::from(".openshield/hooks");
        std::fs::create_dir_all(&hook_dir)?;
        let path = hook_dir.join(format!("{}.sh", name));
        let template = "#!/bin/bash\n# desc: User-defined plugin: {name}\n# Args are passed via stdin\n\nread -r args\necho \"Running {name} with args: $args\"\n".to_string();
        std::fs::write(&path, template)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        }
        Ok(path)
    }

    /// Turn a plugin back on (removes it from `plugins_disabled` in config.toml).
    pub fn enable(&mut self, name: &str) -> Result<()> {
        set_plugin_enabled_on_disk(name, true)
    }

    /// Switch a plugin off (adds it to `plugins_disabled` in config.toml).
    pub fn disable(&mut self, name: &str) -> Result<()> {
        set_plugin_enabled_on_disk(name, false)
    }

    /// Register all loaded plugins as native tools.
    pub fn register_as_tools(&self) {
        let tools: Vec<std::sync::Arc<dyn crate::tools::Tool>> = self
            .plugins
            .values()
            .map(|p| {
                std::sync::Arc::new(PluginTool {
                    name: p.name.clone(),
                    description: p.description.clone(),
                    path: p.path.clone(),
                    interpreter: p.interpreter.clone(),
                }) as std::sync::Arc<dyn crate::tools::Tool>
            })
            .collect();
        crate::tools::register_plugin_tools(tools);
    }

    /// Execute a plugin with the given arguments.
    pub async fn execute(&self, name: &str, args: &str) -> Result<String> {
        let plugin = self
            .plugins
            .get(name)
            .with_context(|| format!("Plugin '{}' not found", name))?;

        let interpreter = plugin
            .interpreter
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("Plugin '{}' has no recognized interpreter", name))?;
        let mut cmd = tokio::process::Command::new(interpreter);
        cmd.arg(&plugin.path);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn()?;

        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            stdin.write_all(args.as_bytes()).await?;
        }

        let output = child.wait_with_output().await?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();

        if !output.status.success() {
            anyhow::bail!(
                "Plugin '{}' exited with {}: {}",
                name,
                output.status,
                if stderr.is_empty() { stdout } else { stderr }
            );
        }

        Ok(stdout)
    }
}

fn set_plugin_enabled_on_disk(name: &str, enabled: bool) -> Result<()> {
    let name = name.trim();
    if name.is_empty() {
        anyhow::bail!("Plugin name is required");
    }
    let mut config = crate::config::Config::load_or_default()?;
    if crate::tools::set_name_enabled(&mut config.plugins_disabled, name, enabled) {
        config.save()?;
    }
    Ok(())
}

pub fn list_plugins_cli() {
    let mut registry = PluginRegistry::new();
    let disabled = crate::config::Config::load_or_default()
        .map(|c| c.plugins_disabled)
        .unwrap_or_default();
    match registry.load_from_disk() {
        Ok(count) => {
            if count == 0 {
                println!("📭 No plugins found.");
                println!("Create one: openshield plugins create <name>");
            } else {
                println!("🔌 {} plugin(s) loaded:", count);
                for p in registry.list() {
                    let off = if disabled.iter().any(|d| d == &p.name) {
                        " (disabled)"
                    } else {
                        ""
                    };
                    println!("  - {}{}: {}", p.name, off, p.description);
                }
            }
        }
        Err(e) => eprintln!("❌ Failed to load plugins: {}", e),
    }
}
