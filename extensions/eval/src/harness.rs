use std::path::{Path, PathBuf};
use std::process::Command;

use crate::parse::{Metrics, parse_opencode_transcript, parse_openshield_transcript};

pub struct Limits {
    pub timeout_secs: u64,
    pub max_turns: u64,
    pub model: String,
    pub env_dir: PathBuf,
    pub config_home: Option<PathBuf>,
}

pub trait Harness: Send {
    fn name(&self) -> &str;
    fn command(&self, prompt: &str, repo_dir: &Path, limits: &Limits) -> Command;
    fn parse(&self, transcript_path: &Path) -> Metrics;
}

pub struct OpenshieldHarness {
    pub bin: PathBuf,
}

pub struct OpencodeHarness {
    pub bin: PathBuf,
}

impl Harness for OpenshieldHarness {
    fn name(&self) -> &str {
        "openshield"
    }

    fn command(&self, prompt: &str, repo_dir: &Path, limits: &Limits) -> Command {
        let mut cmd = Command::new(&self.bin);
        cmd.arg("headless")
            .arg("--yolo")
            .arg("--json")
            .arg("-t")
            .arg(limits.timeout_secs.to_string())
            .arg("-n")
            .arg(limits.max_turns.to_string())
            .arg("-m")
            .arg(&limits.model)
            .arg(prompt);
        cmd.current_dir(repo_dir);
        apply_env(&mut cmd, "openshield", limits);
        cmd
    }

    fn parse(&self, transcript_path: &Path) -> Metrics {
        parse_openshield_transcript(transcript_path)
    }
}

impl Harness for OpencodeHarness {
    fn name(&self) -> &str {
        "opencode"
    }

    fn command(&self, prompt: &str, repo_dir: &Path, limits: &Limits) -> Command {
        let mut cmd = Command::new(&self.bin);
        cmd.arg("run")
            .arg("--auto")
            .arg("--format")
            .arg("json")
            .arg("-m")
            .arg(&limits.model)
            .arg("--dir")
            .arg(repo_dir)
            .arg(prompt);
        cmd.current_dir(repo_dir);
        apply_env(&mut cmd, "opencode", limits);
        cmd
    }

    fn parse(&self, transcript_path: &Path) -> Metrics {
        parse_opencode_transcript(transcript_path)
    }
}

fn apply_env(cmd: &mut Command, harness: &str, limits: &Limits) {
    cmd.env("HEATRUN_ENV", &limits.env_dir);
    cmd.env("OPENSHIELD_NO_UPDATE", "1");
    if harness == "opencode" {
        cmd.env("OPENCODE_DISABLE_AUTOUPDATE", "1");
    }
    if let Some(home) = &limits.config_home {
        let xdg = home.join(harness);
        let _ = std::fs::create_dir_all(&xdg);
        cmd.env("XDG_CONFIG_HOME", &xdg);
    }
}

pub fn build_harness(
    name: &str,
    openshield_bin: &Path,
    opencode_bin: &Path,
) -> anyhow::Result<Box<dyn Harness>> {
    match name {
        "openshield" => Ok(Box::new(OpenshieldHarness {
            bin: openshield_bin.to_path_buf(),
        })),
        "opencode" => Ok(Box::new(OpencodeHarness {
            bin: opencode_bin.to_path_buf(),
        })),
        other => anyhow::bail!("unknown harness {other} (expected openshield or opencode)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openshield_command_shape() {
        let harness = OpenshieldHarness {
            bin: PathBuf::from("openshield"),
        };
        let limits = Limits {
            timeout_secs: 900,
            max_turns: 60,
            model: "grok-4.7".into(),
            env_dir: PathBuf::from("/tmp/env"),
            config_home: Some(PathBuf::from("/tmp/cfg")),
        };
        let cmd = harness.command("fix it", Path::new("/repo"), &limits);
        let args: Vec<String> = cmd
            .get_args()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "headless", "--yolo", "--json", "-t", "900", "-n", "60", "-m", "grok-4.7",
                "fix it",
            ]
        );
    }

    #[test]
    fn opencode_command_shape() {
        let harness = OpencodeHarness {
            bin: PathBuf::from("opencode"),
        };
        let limits = Limits {
            timeout_secs: 10,
            max_turns: 3,
            model: "xai/grok-4.7".into(),
            env_dir: PathBuf::from("/tmp/env"),
            config_home: None,
        };
        let cmd = harness.command("fix it", Path::new("/repo"), &limits);
        let args: Vec<String> = cmd
            .get_args()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "run",
                "--auto",
                "--format",
                "json",
                "-m",
                "xai/grok-4.7",
                "--dir",
                "/repo",
                "fix it",
            ]
        );
    }
}
