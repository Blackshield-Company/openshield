//! Redaction for shareable session packs.
//!
//! Scrubs API keys, PEM private keys, `~/.ssh` paths, and an optional
//! caller-supplied denylist of literal strings. The report counts
//! replacements by category and never echoes the secret values.

use std::collections::BTreeMap;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// Summary of what a redaction pass changed. Safe to include in a share pack.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RedactionReport {
    pub redacted: bool,
    pub replacements: usize,
    pub categories: BTreeMap<String, usize>,
}

impl RedactionReport {
    fn new() -> Self {
        Self {
            redacted: false,
            replacements: 0,
            categories: BTreeMap::new(),
        }
    }

    fn bump(&mut self, category: &str, n: usize) {
        if n == 0 {
            return;
        }
        self.replacements += n;
        self.redacted = true;
        *self.categories.entry(category.to_string()).or_insert(0) += n;
    }
}

/// Redact one string. `denylist` entries are replaced as literal substrings.
pub fn redact_text(input: &str, denylist: &[String], report: &mut RedactionReport) -> String {
    let mut out = input.to_string();

    // PEM / OpenSSH private keys (dot-all so the body may span lines).
    if let Ok(re) = Regex::new(
        r"-----BEGIN (?:[A-Z0-9]+ )?PRIVATE KEY-----[\s\S]*?-----END (?:[A-Z0-9]+ )?PRIVATE KEY-----",
    ) {
        let n = re.find_iter(&out).count();
        if n > 0 {
            out = re
                .replace_all(&out, "-----REDACTED-PRIVATE-KEY-----")
                .into_owned();
            report.bump("pem", n);
        }
    }
    if let Ok(re) =
        Regex::new(r"-----BEGIN OPENSSH PRIVATE KEY-----[\s\S]*?-----END OPENSSH PRIVATE KEY-----")
    {
        let n = re.find_iter(&out).count();
        if n > 0 {
            out = re
                .replace_all(&out, "-----REDACTED-PRIVATE-KEY-----")
                .into_owned();
            report.bump("pem", n);
        }
    }

    // The key formats the host hides in tool output.
    let (masked, n) = openshield_sdk::redact::mask_key_formats(&out);
    report.bump("api_key", n);
    out = masked;

    // ~/.ssh and absolute .ssh paths (home dirs on Unix and Windows).
    if let Ok(re) = Regex::new(
        r#"(?i)(?:~|\$HOME|\$\{HOME\}|/home/[^/\s]+|/Users/[^/\s]+|/root|\b[A-Za-z]:\\+Users\\+[^\\\s]+)[\\/]+\.ssh\b(?:[\\/][^\s"']*)?"#,
    ) {
        let n = re.find_iter(&out).count();
        if n > 0 {
            out = re.replace_all(&out, "[REDACTED_SSH_PATH]").into_owned();
            report.bump("ssh_path", n);
        }
    }

    // Same rules as the host's tool output. Values already masked are not
    // counted, so `verify` accepts a redacted pack.
    let (masked, n) = openshield_sdk::redact::mask_url_passwords(&out);
    report.bump("url_password", n);
    let (masked, m) = openshield_sdk::redact::mask_named_secrets(&masked);
    report.bump("env", m);
    out = masked;

    for literal in denylist {
        if literal.is_empty() {
            continue;
        }
        let n = out.matches(literal.as_str()).count();
        if n > 0 {
            out = out.replace(literal, "***");
            report.bump("denylist", n);
        }
    }

    out
}

/// True if `text` still looks like it contains an unredacted secret
/// (used by `openshield replay verify`).
pub fn contains_unredacted_secret(text: &str) -> bool {
    let mut report = RedactionReport::new();
    let _ = redact_text(text, &[], &mut report);
    report.replacements > 0
}

/// Walk a JSON value and redact every string, returning the new value
/// and a combined report.
pub fn redact_json(
    value: &serde_json::Value,
    denylist: &[String],
) -> (serde_json::Value, RedactionReport) {
    let mut report = RedactionReport::new();
    let redacted = redact_value(value, denylist, &mut report);
    (redacted, report)
}

fn redact_value(
    value: &serde_json::Value,
    denylist: &[String],
    report: &mut RedactionReport,
) -> serde_json::Value {
    match value {
        serde_json::Value::String(s) => serde_json::Value::String(redact_text(s, denylist, report)),
        serde_json::Value::Array(items) => serde_json::Value::Array(
            items
                .iter()
                .map(|v| redact_value(v, denylist, report))
                .collect(),
        ),
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                // Don't re-redact an existing report block.
                if k == "redaction" {
                    out.insert(k.clone(), v.clone());
                } else {
                    out.insert(k.clone(), redact_value(v, denylist, report));
                }
            }
            serde_json::Value::Object(out)
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_keys_pem_ssh_and_denylist() {
        let mut report = RedactionReport::new();
        let input = concat!(
            "key sk-abcdefghijklmnopqrstuvwxyz0123456789SECRET\n",
            "ssh ~/.ssh/id_ed25519\n",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIKqw==\n-----END RSA PRIVATE KEY-----\n",
            "TOKEN=super-secret\n",
            "project acme-internal-codename\n",
        );
        let out = redact_text(input, &["acme-internal-codename".into()], &mut report);
        assert!(!out.contains("sk-abcdefghijklmnopqrstuvwxyz0123456789SECRET"));
        assert!(out.contains("sk-***"));
        assert!(out.contains("[REDACTED_SSH_PATH]"));
        assert!(!out.contains("MIIKqw=="));
        assert!(out.contains("-----REDACTED-PRIVATE-KEY-----"));
        assert!(out.contains("TOKEN=***"));
        assert!(out.contains("***"));
        assert!(!out.contains("acme-internal-codename"));
        assert!(report.redacted);
        assert!(report.replacements >= 5);
        assert!(report.categories.contains_key("api_key"));
        assert!(report.categories.contains_key("pem"));
        assert!(report.categories.contains_key("ssh_path"));
        assert!(report.categories.contains_key("env"));
        assert!(report.categories.contains_key("denylist"));
        // Placeholders must not look like fresh secrets to verify.
        assert!(!contains_unredacted_secret(&out));
    }

    #[test]
    fn redacts_secret_names_and_url_passwords() {
        let mut report = RedactionReport::new();
        let out = redact_text(
            "AWS_SECRET_ACCESS_KEY=abc postgres://u:hunter2@db/x",
            &[],
            &mut report,
        );
        assert_eq!(out, "AWS_SECRET_ACCESS_KEY=*** postgres://u:***@db/x");
        assert_eq!(report.categories.get("env"), Some(&1));
        assert_eq!(report.categories.get("url_password"), Some(&1));
        assert!(!contains_unredacted_secret(&out));
        assert!(contains_unredacted_secret("SECRET_KEY=abc"));
    }

    #[test]
    fn redacts_the_keys_the_host_hides_and_absolute_ssh_paths() {
        let tail = "Ab1".repeat(14);
        for secret in [
            format!("sk-ant-api03-{tail}"),
            format!("sk-proj-{tail}"),
            format!("sk-or-v1-{tail}"),
            "xoxb-1234567890-abcdef".to_string(),
            format!("ghs_{tail}"),
            format!("ghu_{tail}"),
            format!("ghr_{tail}"),
            format!("Authorization: Bearer {tail}"),
            "/home/alice/.ssh/id_ed25519".to_string(),
            "/Users/alice/.ssh/id_ed25519".to_string(),
            "/root/.ssh/id_ed25519".to_string(),
            r"C:\Users\alice\.ssh\id_ed25519".to_string(),
        ] {
            let text = format!("cat {secret} done");
            assert!(contains_unredacted_secret(&text), "{text}");
            let mut report = RedactionReport::new();
            let out = redact_text(&text, &[], &mut report);
            assert!(!out.contains(&tail) && !out.contains("id_ed25519"), "{out}");
            assert!(out.ends_with(" done"), "{out}");
            assert!(!contains_unredacted_secret(&out), "{out}");
        }
    }

    #[test]
    fn leaves_clean_text_alone() {
        let mut report = RedactionReport::new();
        let out = redact_text("hello world", &[], &mut report);
        assert_eq!(out, "hello world");
        assert!(!report.redacted);
        assert_eq!(report.replacements, 0);
    }
}
