use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::parse::Metrics;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RunRecord {
    pub task_id: String,
    pub source: String,
    #[serde(default)]
    pub origin: String,
    pub harness: String,
    pub model: String,
    pub started_at: String,
    pub wall_secs: u64,
    pub status: String,
    pub hidden_test_pass: bool,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    pub cost_usd: Option<f64>,
    pub tool_calls: u64,
    pub approvals_requested: u64,
    pub turns: Option<u64>,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub error: Option<String>,
    pub event_type_counts: BTreeMap<String, u64>,
    pub changed_files: Vec<String>,
    pub collateral_files: Vec<String>,
    #[serde(default)]
    pub stray_files: Vec<String>,
    pub regression_before: Option<bool>,
    pub regression_after: Option<bool>,
    pub broke_tests: bool,
    pub diff_lines_added: u64,
    pub diff_lines_removed: u64,
}

impl RunRecord {
    pub fn blank(task_id: &str, source: &str, origin: &str, harness: &str, model: &str) -> Self {
        Self {
            task_id: task_id.to_string(),
            source: source.to_string(),
            origin: origin.to_string(),
            harness: harness.to_string(),
            model: model.to_string(),
            started_at: chrono::Utc::now().to_rfc3339(),
            wall_secs: 0,
            status: "setup_error".to_string(),
            hidden_test_pass: false,
            input_tokens: 0,
            output_tokens: 0,
            reasoning_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cost_usd: None,
            tool_calls: 0,
            approvals_requested: 0,
            turns: None,
            exit_code: None,
            timed_out: false,
            error: None,
            event_type_counts: BTreeMap::new(),
            changed_files: Vec::new(),
            collateral_files: Vec::new(),
            stray_files: Vec::new(),
            regression_before: None,
            regression_after: None,
            broke_tests: false,
            diff_lines_added: 0,
            diff_lines_removed: 0,
        }
    }

    pub fn apply_metrics(&mut self, metrics: &Metrics) {
        self.input_tokens = metrics.input_tokens;
        self.output_tokens = metrics.output_tokens;
        self.reasoning_tokens = metrics.reasoning_tokens;
        self.cache_read_tokens = metrics.cache_read_tokens;
        self.cache_write_tokens = metrics.cache_write_tokens;
        self.cost_usd = metrics.cost_usd;
        self.tool_calls = metrics.tool_calls;
        self.approvals_requested = metrics.approvals_requested;
        self.turns = metrics.turns;
        self.exit_code = metrics.exit_code;
        self.timed_out = metrics.timed_out;
        if self.error.is_none() {
            self.error = metrics.error.clone();
        }
        self.event_type_counts = metrics.event_type_counts.clone();
    }
}

pub fn derive_status(
    setup_failed: bool,
    timed_out: bool,
    harness_failed: bool,
    hidden_pass: bool,
) -> &'static str {
    if setup_failed {
        "setup_error"
    } else if timed_out {
        "timeout"
    } else if harness_failed && !hidden_pass {
        "harness_error"
    } else if hidden_pass {
        "pass"
    } else {
        "fail"
    }
}

pub fn broke_tests(before: Option<bool>, after: Option<bool>) -> bool {
    before == Some(true) && after == Some(false)
}

pub fn median(values: &[u64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    if n % 2 == 1 {
        sorted[n / 2] as f64
    } else {
        (sorted[n / 2 - 1] as f64 + sorted[n / 2] as f64) / 2.0
    }
}

pub fn render_summary(records: &[RunRecord]) -> String {
    let mut harnesses = Vec::new();
    let mut tasks = Vec::new();
    for record in records {
        if !harnesses.contains(&record.harness) {
            harnesses.push(record.harness.clone());
        }
        if !tasks.contains(&record.task_id) {
            tasks.push(record.task_id.clone());
        }
    }
    harnesses.sort();
    tasks.sort();

    let mut out = String::from("# Heatrun summary\n\n");
    out.push_str("## Harnesses\n\n");
    out.push_str("| harness | runs | pass rate | median wall secs | input tokens | output tokens | tool calls | approvals | collateral runs | broke tests | runs with stray files |\n");
    out.push_str("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n");
    for harness in &harnesses {
        let rows: Vec<&RunRecord> = records.iter().filter(|r| &r.harness == harness).collect();
        let runs = rows.len();
        let passes = rows.iter().filter(|r| r.status == "pass").count();
        let walls: Vec<u64> = rows.iter().map(|r| r.wall_secs).collect();
        let input: u64 = rows.iter().map(|r| r.input_tokens).sum();
        let output: u64 = rows.iter().map(|r| r.output_tokens).sum();
        let tools: u64 = rows.iter().map(|r| r.tool_calls).sum();
        let approvals: u64 = rows.iter().map(|r| r.approvals_requested).sum();
        let collateral = rows
            .iter()
            .filter(|r| !r.collateral_files.is_empty())
            .count();
        let broke = rows.iter().filter(|r| r.broke_tests).count();
        let stray = rows.iter().filter(|r| !r.stray_files.is_empty()).count();
        out.push_str(&format!(
            "| {harness} | {runs} | {} | {:.1} | {input} | {output} | {tools} | {approvals} | {collateral} | {broke} | {stray} |\n",
            pass_rate(passes, runs),
            median(&walls),
        ));
    }

    out.push_str("\n## Tasks\n\n");
    out.push_str("| task |");
    for harness in &harnesses {
        out.push_str(&format!(" {harness} |"));
    }
    out.push('\n');
    out.push_str("| --- |");
    for _ in &harnesses {
        out.push_str(" --- |");
    }
    out.push('\n');
    for task in &tasks {
        out.push_str(&format!("| {} |", escape_cell(task)));
        for harness in &harnesses {
            let cell = records
                .iter()
                .find(|r| &r.task_id == task && &r.harness == harness)
                .map(|r| r.status.as_str())
                .unwrap_or("-");
            out.push_str(&format!(" {cell} |"));
        }
        out.push('\n');
    }

    let mut origins: Vec<(&str, &str)> = records
        .iter()
        .filter(|r| !r.origin.is_empty())
        .map(|r| (r.task_id.as_str(), r.origin.as_str()))
        .collect();
    origins.sort_unstable();
    origins.dedup();
    if !origins.is_empty() {
        out.push_str("\n## Origins\n\n");
        for (task, origin) in origins {
            out.push_str(&format!("- {task}: {origin}\n"));
        }
    }
    out
}

fn pass_rate(passes: usize, runs: usize) -> String {
    if runs == 0 {
        return "n/a".to_string();
    }
    format!("{:.1}%", (passes as f64 / runs as f64) * 100.0)
}

fn escape_cell(text: &str) -> String {
    text.replace('|', "\\|")
}

const CSV_HEADER: &str = "task_id,source,origin,harness,model,started_at,wall_secs,status,hidden_test_pass,input_tokens,output_tokens,reasoning_tokens,cache_read_tokens,cache_write_tokens,cost_usd,tool_calls,approvals_requested,turns,exit_code,timed_out,error,event_type_counts,changed_files,collateral_files,stray_files,regression_before,regression_after,broke_tests,diff_lines_added,diff_lines_removed";

pub fn records_to_csv(records: &[RunRecord]) -> String {
    let mut out = String::from(CSV_HEADER);
    out.push('\n');
    for record in records {
        let fields = [
            record.task_id.clone(),
            record.source.clone(),
            record.origin.clone(),
            record.harness.clone(),
            record.model.clone(),
            record.started_at.clone(),
            record.wall_secs.to_string(),
            record.status.clone(),
            record.hidden_test_pass.to_string(),
            record.input_tokens.to_string(),
            record.output_tokens.to_string(),
            record.reasoning_tokens.to_string(),
            record.cache_read_tokens.to_string(),
            record.cache_write_tokens.to_string(),
            opt_f64(record.cost_usd),
            record.tool_calls.to_string(),
            record.approvals_requested.to_string(),
            opt_u64(record.turns),
            opt_i32(record.exit_code),
            record.timed_out.to_string(),
            record.error.clone().unwrap_or_default(),
            map_field(&record.event_type_counts),
            record.changed_files.join(";"),
            record.collateral_files.join(";"),
            record.stray_files.join(";"),
            opt_bool(record.regression_before),
            opt_bool(record.regression_after),
            record.broke_tests.to_string(),
            record.diff_lines_added.to_string(),
            record.diff_lines_removed.to_string(),
        ];
        out.push_str(
            &fields
                .iter()
                .map(|field| csv_escape(field))
                .collect::<Vec<_>>()
                .join(","),
        );
        out.push('\n');
    }
    out
}

fn map_field(map: &BTreeMap<String, u64>) -> String {
    map.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(";")
}

fn opt_bool(value: Option<bool>) -> String {
    match value {
        Some(true) => "true".to_string(),
        Some(false) => "false".to_string(),
        None => String::new(),
    }
}

fn opt_u64(value: Option<u64>) -> String {
    value.map(|n| n.to_string()).unwrap_or_default()
}

fn opt_i32(value: Option<i32>) -> String {
    value.map(|n| n.to_string()).unwrap_or_default()
}

fn opt_f64(value: Option<f64>) -> String {
    value.map(|n| n.to_string()).unwrap_or_default()
}

fn csv_escape(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r', ';']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

pub fn write_results_bundle(dir: &Path, records: &[RunRecord]) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)?;
    let json = serde_json::to_vec_pretty(records)?;
    write_atomic(&dir.join("results.json"), &json)?;
    write_atomic(
        dir.join("results.csv").as_path(),
        records_to_csv(records).as_bytes(),
    )?;
    write_atomic(
        dir.join("summary.md").as_path(),
        render_summary(records).as_bytes(),
    )?;
    Ok(())
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!(
        "{}.tmp",
        path.extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("bin")
    ));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub fn load_results(path: &Path) -> anyhow::Result<Vec<RunRecord>> {
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let text = std::fs::read_to_string(path)?;
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    Ok(serde_json::from_str(&text)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(
        task: &str,
        harness: &str,
        status: &str,
        wall: u64,
        collateral: bool,
        broke: bool,
    ) -> RunRecord {
        let mut record = RunRecord::blank(task, "swebench-lite", "origin-1", harness, "grok-4.7");
        record.status = status.to_string();
        record.wall_secs = wall;
        record.input_tokens = 10;
        record.output_tokens = 4;
        record.tool_calls = 2;
        record.approvals_requested = 1;
        record.hidden_test_pass = status == "pass";
        if collateral {
            record.collateral_files.push("extra.txt".into());
        }
        record.broke_tests = broke;
        record.changed_files = vec!["src/a.py".into(), "extra.txt".into()];
        record
    }

    #[test]
    fn median_odd_even_and_empty() {
        assert_eq!(median(&[]), 0.0);
        assert_eq!(median(&[3, 1, 2]), 2.0);
        assert_eq!(median(&[1, 2, 3, 4]), 2.5);
        assert_eq!(median(&[9]), 9.0);
    }

    #[test]
    fn status_priority() {
        assert_eq!(derive_status(true, true, true, true), "setup_error");
        assert_eq!(derive_status(false, true, false, true), "timeout");
        assert_eq!(derive_status(false, false, true, false), "harness_error");
        assert_eq!(derive_status(false, false, true, true), "pass");
        assert_eq!(derive_status(false, false, false, false), "fail");
        assert_eq!(derive_status(false, false, false, true), "pass");
    }

    #[test]
    fn broke_tests_only_when_regression_flips() {
        assert!(broke_tests(Some(true), Some(false)));
        assert!(!broke_tests(Some(true), Some(true)));
        assert!(!broke_tests(Some(false), Some(false)));
        assert!(!broke_tests(None, Some(false)));
    }

    #[test]
    fn summary_and_csv_flatten_lists() {
        let mut records = vec![
            rec("b", "opencode", "timeout", 9, false, false),
            rec("a", "openshield", "pass", 1, true, false),
            rec("a", "opencode", "fail", 3, false, true),
            rec("b", "openshield", "pass", 5, false, false),
        ];
        records[1]
            .stray_files
            .push("src/app.openshield_backup".into());
        let md = render_summary(&records);
        assert!(md.contains("runs with stray files"));
        assert!(md.contains("| openshield | 2 | 100.0% | 3.0 |"));
        assert!(md.contains("| openshield | 2 | 100.0% | 3.0 | 20 | 8 | 4 | 2 | 1 | 0 | 1 |"));
        assert!(md.contains("| opencode | 2 | 0.0% | 6.0 |"));
        assert!(md.contains("| opencode | 2 | 0.0% | 6.0 | 20 | 8 | 4 | 2 | 0 | 1 | 0 |"));
        assert!(md.contains("| a | fail | pass |"));
        assert!(md.contains("| b | timeout | pass |"));
        assert!(md.contains("a: origin-1"));
        let csv = records_to_csv(&records);
        assert!(csv.lines().next().unwrap().contains("changed_files"));
        assert!(csv.lines().next().unwrap().contains("stray_files"));
        assert!(csv.contains("src/a.py;extra.txt"));
        assert!(csv.contains("src/app.openshield_backup"));
        assert_eq!(csv.lines().count(), 5);
    }

    fn parse_csv(text: &str) -> Vec<Vec<String>> {
        let mut rows = Vec::new();
        let mut row = Vec::new();
        let mut field = String::new();
        let mut chars = text.chars().peekable();
        let mut quoted = false;
        while let Some(ch) = chars.next() {
            match ch {
                '"' if quoted && chars.peek() == Some(&'"') => {
                    chars.next();
                    field.push('"');
                }
                '"' => quoted = !quoted,
                ',' if !quoted => row.push(std::mem::take(&mut field)),
                '\n' if !quoted => {
                    row.push(std::mem::take(&mut field));
                    rows.push(std::mem::take(&mut row));
                }
                _ => field.push(ch),
            }
        }
        assert!(!quoted, "unterminated quoted CSV field");
        if !field.is_empty() || !row.is_empty() {
            row.push(field);
            rows.push(row);
        }
        rows
    }

    #[test]
    fn csv_quotes_multiline_and_delimiter_heavy_fields() {
        let mut record = rec("task,\"one\"\nnext", "openshield", "fail", 4, true, false);
        record.started_at = "2020-01-02T03:04:05Z".into();
        record.source = "source;with;semicolons".into();
        record.error = Some("said \"no\"\r\nretry, please".into());
        record.event_type_counts.insert("tool,call".into(), 2);
        record.event_type_counts.insert("complete".into(), 1);
        record.changed_files = vec!["a.rs".into(), "b,c.rs".into()];

        let rows = parse_csv(&records_to_csv(&[record]));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].len(), 30);
        assert_eq!(rows[1].len(), 30);
        assert_eq!(rows[1][0], "task,\"one\"\nnext");
        assert_eq!(rows[1][1], "source;with;semicolons");
        assert_eq!(rows[1][5], "2020-01-02T03:04:05Z");
        assert_eq!(rows[1][20], "said \"no\"\r\nretry, please");
        assert_eq!(rows[1][21], "complete=1;tool,call=2");
        assert_eq!(rows[1][22], "a.rs;b,c.rs");
    }

    #[test]
    fn apply_metrics_copies_results_without_erasing_an_existing_error() {
        let mut metrics = Metrics {
            input_tokens: 10,
            output_tokens: 20,
            reasoning_tokens: 3,
            cache_read_tokens: 4,
            cache_write_tokens: 5,
            cost_usd: Some(0.125),
            tool_calls: 6,
            approvals_requested: 2,
            turns: Some(7),
            exit_code: Some(1),
            timed_out: true,
            error: Some("transcript failed".into()),
            ..Default::default()
        };
        metrics.event_type_counts.insert("error".into(), 1);

        let mut existing = rec("task", "openshield", "fail", 0, false, false);
        existing.error = Some("setup failed".into());
        existing.apply_metrics(&metrics);
        assert_eq!(existing.input_tokens, 10);
        assert_eq!(existing.output_tokens, 20);
        assert_eq!(existing.reasoning_tokens, 3);
        assert_eq!(existing.cache_read_tokens, 4);
        assert_eq!(existing.cache_write_tokens, 5);
        assert_eq!(existing.cost_usd, Some(0.125));
        assert_eq!(existing.tool_calls, 6);
        assert_eq!(existing.approvals_requested, 2);
        assert_eq!(existing.turns, Some(7));
        assert_eq!(existing.exit_code, Some(1));
        assert!(existing.timed_out);
        assert_eq!(existing.error.as_deref(), Some("setup failed"));
        assert_eq!(existing.event_type_counts, metrics.event_type_counts);

        let mut empty = rec("task", "openshield", "fail", 0, false, false);
        empty.apply_metrics(&metrics);
        assert_eq!(empty.error.as_deref(), Some("transcript failed"));
    }

    #[test]
    fn results_bundle_round_trips_and_loads_missing_or_empty_results() {
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT_DIR: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "openshield-eval-record-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();

        let missing = root.join("missing.json");
        assert_eq!(load_results(&missing).unwrap(), Vec::new());
        let empty = root.join("empty.json");
        std::fs::write(&empty, " \n\t").unwrap();
        assert_eq!(load_results(&empty).unwrap(), Vec::new());
        let malformed = root.join("malformed.json");
        std::fs::write(&malformed, "not json").unwrap();
        assert!(load_results(&malformed).is_err());

        let mut record = rec("task", "openshield", "pass", 4, false, false);
        record.started_at = "2020-01-02T03:04:05Z".into();
        record.cache_write_tokens = 9;
        record.turns = Some(2);
        let bundle = root.join("nested").join("bundle");
        write_results_bundle(&bundle, std::slice::from_ref(&record)).unwrap();
        assert_eq!(
            load_results(&bundle.join("results.json")).unwrap(),
            vec![record]
        );
        assert!(bundle.join("results.csv").is_file());
        assert!(bundle.join("summary.md").is_file());
        assert!(!bundle.join("results.json.tmp").exists());
        assert!(!bundle.join("results.csv.tmp").exists());
        assert!(!bundle.join("summary.md.tmp").exists());

        std::fs::remove_dir_all(root).unwrap();
    }
}
