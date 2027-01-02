//! Built-in eval arena (Heatrun).
//!
//! Runs the same tasks, model, and limits against harnesses on a fresh
//! checkout. Hidden tests are copied in only after the agent finishes.

use std::path::PathBuf;

use clap::Subcommand;
use openshield_sdk::{BuiltinModule, ModuleHooks, ModuleHost};
use serde::Serialize;

mod harness;
mod parse;
mod record;
mod run;
mod scope;
mod suite;

pub use harness::{Harness, Limits, OpencodeHarness, OpenshieldHarness};
pub use parse::{Metrics, parse_opencode_transcript, parse_openshield_transcript};
pub use record::{RunRecord, records_to_csv, render_summary};
pub use run::{RunOptions, run_arena};
pub use scope::{is_collateral, is_state_path, matches_scope};
pub use suite::{Task, load_suite};

#[derive(Debug, Clone, Subcommand)]
#[allow(clippy::large_enum_variant)]
pub enum HeatrunCli {
    /// Show whether the eval module is compiled and enabled.
    Status,
    /// List tasks in a suite directory.
    List {
        /// Suite directory (`tasks/<id>/task.toml`).
        #[arg(long)]
        suite: PathBuf,
    },
    /// Run tasks against one or more harnesses.
    Run {
        /// Suite directory (`tasks/<id>/task.toml`).
        #[arg(long)]
        suite: PathBuf,
        /// Comma-separated task ids (default: all).
        #[arg(long, value_delimiter = ',')]
        tasks: Vec<String>,
        /// Comma-separated harnesses.
        #[arg(long, value_delimiter = ',', default_value = "openshield,opencode")]
        harness: Vec<String>,
        /// Parallel runs.
        #[arg(long, default_value_t = 4)]
        jobs: usize,
        /// Per-run wall-clock limit in seconds.
        #[arg(long, default_value_t = 900)]
        timeout: u64,
        /// Max model requests for openshield. Opencode gets no such limit.
        #[arg(long, default_value_t = 60)]
        max_turns: u64,
        /// Output directory (default: ./heatrun-out).
        #[arg(long)]
        out: Option<PathBuf>,
        /// Keep `<out>/work` checkouts after each run.
        #[arg(long)]
        keep_workdirs: bool,
        /// OpenShield binary (default: this executable).
        #[arg(long)]
        openshield_bin: Option<PathBuf>,
        /// OpenCode binary (default: `opencode` on PATH).
        #[arg(long)]
        opencode_bin: Option<PathBuf>,
        /// Isolated config root; each harness gets `$XDG_CONFIG_HOME=<dir>/<harness>`.
        #[arg(long)]
        config_home: Option<PathBuf>,
        /// Skip (task, harness) pairs already in `<out>/results.json`.
        #[arg(long)]
        resume: bool,
        /// Bare-mirror cache (default: `<out>/../.heatrun-cache`).
        #[arg(long)]
        cache: Option<PathBuf>,
        /// Model passed to the openshield adapter.
        #[arg(long, default_value = "grok-4.7")]
        openshield_model: String,
        /// Model passed to the opencode adapter.
        #[arg(long, default_value = "xai/grok-4.7")]
        opencode_model: String,
    },
    /// Print a markdown summary and write `summary.md` + `results.csv`.
    Report {
        /// Path to a `results.json` array of RunRecord.
        #[arg(long)]
        results: PathBuf,
    },
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct EvalStatus {
    pub id: &'static str,
    pub compiled: bool,
    pub enabled: bool,
}

impl EvalStatus {
    pub fn current(enabled: bool) -> Self {
        Self {
            id: "eval",
            compiled: true,
            enabled,
        }
    }
}

pub struct EvalModule;

impl BuiltinModule for EvalModule {
    fn id(&self) -> &'static str {
        "eval"
    }

    fn hooks(&self) -> ModuleHooks {
        ModuleHooks::default()
    }
}

#[derive(Debug, Clone)]
pub enum CliOutput {
    Status(EvalStatus),
    Text(String),
    Disabled,
}

pub fn run_cli(cmd: HeatrunCli, host: &ModuleHost) -> anyhow::Result<CliOutput> {
    if !matches!(cmd, HeatrunCli::Status) && !host.eval_enabled() {
        return Ok(CliOutput::Disabled);
    }
    match cmd {
        HeatrunCli::Status => Ok(CliOutput::Status(EvalStatus::current(host.eval_enabled()))),
        HeatrunCli::List { suite } => {
            let tasks = load_suite(&suite)?;
            Ok(CliOutput::Text(suite::format_task_list(&tasks)))
        }
        HeatrunCli::Run {
            suite,
            tasks,
            harness,
            jobs,
            timeout,
            max_turns,
            out,
            keep_workdirs,
            openshield_bin,
            opencode_bin,
            config_home,
            resume,
            cache,
            openshield_model,
            opencode_model,
        } => {
            let out = out.unwrap_or_else(|| PathBuf::from("heatrun-out"));
            let opts = RunOptions {
                suite,
                tasks,
                harnesses: harness,
                jobs,
                timeout_secs: timeout,
                max_turns,
                out: out.clone(),
                keep_workdirs,
                openshield_bin: openshield_bin.unwrap_or_else(default_openshield_bin),
                opencode_bin: opencode_bin.unwrap_or_else(|| PathBuf::from("opencode")),
                config_home,
                resume,
                cache,
                openshield_model,
                opencode_model,
            };
            let records = run_arena(&opts)?;
            let summary = render_summary(&records);
            Ok(CliOutput::Text(format!(
                "results: {}\n\n{summary}",
                out.join("results.json").display()
            )))
        }
        HeatrunCli::Report { results } => {
            let records = record::load_results(&results)?;
            let summary = render_summary(&records);
            let parent = results
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."));
            std::fs::create_dir_all(parent)?;
            std::fs::write(parent.join("summary.md"), &summary)?;
            std::fs::write(parent.join("results.csv"), records_to_csv(&records))?;
            Ok(CliOutput::Text(summary))
        }
    }
}

fn default_openshield_bin() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("openshield"))
}

pub fn format_status(status: &EvalStatus) -> String {
    format!(
        "module: {}\ncompiled: {}\nenabled: {}",
        status.id, status.compiled, status.enabled
    )
}

pub fn format_output(output: &CliOutput) -> anyhow::Result<String> {
    match output {
        CliOutput::Status(status) => Ok(format_status(status)),
        CliOutput::Text(text) => Ok(text.clone()),
        CliOutput::Disabled => {
            Ok("eval module is disabled ([modules.eval] enabled = false)".to_string())
        }
    }
}

pub const DISABLED_EXIT: u8 = 2;

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use openshield_sdk::{ModuleToggle, ModulesConfig};

    #[derive(Parser)]
    struct Wrap {
        #[command(subcommand)]
        cmd: HeatrunCli,
    }

    fn host(enabled: bool) -> ModuleHost {
        ModuleHost::new(
            PathBuf::from("/tmp/memory.db"),
            ModulesConfig {
                eval: ModuleToggle { enabled },
                ..Default::default()
            },
            None,
        )
    }

    #[test]
    fn disabled_commands_return_disabled() {
        let out = run_cli(
            HeatrunCli::List {
                suite: PathBuf::from("."),
            },
            &host(false),
        )
        .unwrap();
        assert!(matches!(out, CliOutput::Disabled));
        let status = run_cli(HeatrunCli::Status, &host(false)).unwrap();
        assert!(matches!(status, CliOutput::Status(s) if !s.enabled));
    }

    #[test]
    fn module_id_is_eval() {
        assert_eq!(EvalModule.id(), "eval");
        assert_eq!(DISABLED_EXIT, 2);
    }

    #[test]
    fn cli_defaults() {
        let cli = Wrap::try_parse_from(["heatrun", "run", "--suite", "suite"])
            .unwrap()
            .cmd;
        match cli {
            HeatrunCli::Run {
                jobs,
                timeout,
                max_turns,
                harness,
                openshield_model,
                opencode_model,
                resume,
                keep_workdirs,
                ..
            } => {
                assert_eq!(jobs, 4);
                assert_eq!(timeout, 900);
                assert_eq!(max_turns, 60);
                assert_eq!(
                    harness,
                    vec!["openshield".to_string(), "opencode".to_string()]
                );
                assert_eq!(openshield_model, "grok-4.7");
                assert_eq!(opencode_model, "xai/grok-4.7");
                assert!(!resume);
                assert!(!keep_workdirs);
            }
            _ => panic!("expected run"),
        }
    }
}
