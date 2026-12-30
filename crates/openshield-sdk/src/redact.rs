//! Secret masking shared by the host (tool output, logs, chat gateways) and
//! the replay exporter, so a secret hidden in one is hidden in the other.
//!
//! Each function returns the masked text and how many values it replaced.
//! Running it again on its own output replaces nothing.

use std::sync::LazyLock;

use regex::{Captures, Regex};

const MASK: &str = "***";

/// A variable or field name that holds a secret: `AWS_SECRET_ACCESS_KEY`,
/// `SECRET_KEY_BASE`, `github-token`, `DB_PASS`. Group 1 is the whole name,
/// group 2 what follows the telling word.
const SECRET_NAME: &str = concat!(
    r"((?i:[A-Z0-9_.\-]*)",
    r"(?:(?i:SECRET|TOKEN|PASSWORD|PASSWD|PASSPHRASE|PWD",
    r"|(?:API|ACCESS|SECRET|PRIVATE|SIGNING|ENCRYPTION|MASTER|AUTH|SESSION|ACCOUNT)[_\-]?KEY)",
    r"|_PASS)",
    r"((?i:(?:[_\-]?KEY)?(?:[_\-][A-Z0-9]+)*)))",
);

/// `NAME=value`, the value optionally quoted.
static ASSIGNED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"{SECRET_NAME}=((?:"[^"\n]*"|'[^'\n]*')?[^\s]*)"#
    ))
    .expect("valid pattern")
});

/// A word that is itself such a name: the `access_token` in
/// `token=access_token`.
static NAMES_A_SECRET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("^{SECRET_NAME}$")).expect("valid pattern"));

/// `name = value`, `name: value`, `"name": "value"`. This is also how source
/// code looks, so only values that look like a key are masked.
static SPACED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"{SECRET_NAME}(["']?[ \t]*[:=][ \t]*)(["']?)([A-Za-z0-9+/_=\-]{{16,}})(["',;}}\s]|$)"#
    ))
    .expect("valid pattern")
});

/// `scheme://user:password@`, where the password has no slash.
static URL_PASSWORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)([a-z][a-z0-9+.\-]*://[^\s/@:"'<>`]*):([^\s/"'<>`]+)@"#)
        .expect("valid pattern")
});

/// The same with an unescaped slash in the password.
static URL_PASSWORD_SLASH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)([a-z][a-z0-9+.\-]*://[^\s/@:"'<>`]*):([^\s/"'<>`]*)(/[^\s"'<>`]*)@"#)
        .expect("valid pattern")
});

/// `scheme://token@`: a long user name with no password is a token.
static URL_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)([a-z][a-z0-9+.\-]*://)([a-z0-9_.~%+\-]{20,})@"#).expect("valid pattern")
});

/// `TOKEN_COUNT`, `SECRET_NAME`, `PASSWORD_FILE`: about a secret, not one.
fn is_about_a_secret(suffix: &str) -> bool {
    let last = suffix.rsplit(['_', '-']).next().unwrap_or("");
    matches!(
        last.to_ascii_uppercase().as_str(),
        "COUNT"
            | "LIMIT"
            | "LENGTH"
            | "LEN"
            | "SIZE"
            | "BUDGET"
            | "USAGE"
            | "TTL"
            | "EXPIRY"
            | "EXPIRES"
            | "TIMEOUT"
            | "TYPE"
            | "NAME"
            | "FILE"
            | "PATH"
            | "URL"
            | "ENDPOINT"
            | "ENABLED"
            | "REQUIRED"
    )
}

/// Where a key may begin: not in the middle of a word (`task-...` holds
/// `sk-`), but right after an escape such as the `\n` in a JSON string.
const KEY_START: &str = r"(^|[^A-Za-z0-9]|\\[nrt])";

/// Well-known key formats and what is left of each. The prefixed `sk-` forms
/// come first, so the general rule does not name them less precisely. No
/// replacement matches a pattern again.
static KEY_FORMATS: LazyLock<Vec<(Regex, String)>> = LazyLock::new(|| {
    let words = [
        (r"sk-ant-[A-Za-z0-9_\-]{20,}", "sk-ant-***"),
        (r"sk-proj-[A-Za-z0-9_\-]{20,}", "sk-proj-***"),
        (r"sk-[A-Za-z0-9_\-]{32,}", "sk-***"),
        (r"sk-[A-Za-z0-9]{16,}", "sk-***"),
        (r"xai-[A-Za-z0-9]{16,}", "xai-***"),
        (r"gh[pousr]_[A-Za-z0-9]{20,}", "gh*_***"),
        (r"xox[abeposr]-[A-Za-z0-9\-]{10,}", "xox*-***"),
    ]
    .map(|(key, masked)| (format!("{KEY_START}{key}"), format!("${{1}}{masked}")));
    // No word contains these, so they are found glued to anything.
    let anywhere = [
        (r"github_pat_[A-Za-z0-9_]{20,}", "github_pat_***"),
        (r"AIza[0-9A-Za-z_\-]{20,}", "AIza***"),
        (r"AKIA[0-9A-Z]{16}", "AKIA***"),
        (
            r#"(?i)(authorization[\\"']*\s*[:=][\s\\"']*bearer\s+)[A-Za-z0-9._~+/=\-]{16,}"#,
            "${1}***",
        ),
    ]
    .map(|(key, masked)| (key.to_string(), masked.to_string()));
    words
        .into_iter()
        .chain(anywhere)
        .map(|(key, masked)| (Regex::new(&key).expect("valid pattern"), masked))
        .collect()
});

/// Mask API keys and access tokens that can be told by their format.
pub fn mask_key_formats(text: &str) -> (String, usize) {
    let mut out = text.to_string();
    let mut count = 0;
    for (pattern, masked) in KEY_FORMATS.iter() {
        let found = pattern.find_iter(&out).count();
        if found > 0 {
            out = pattern.replace_all(&out, masked.as_str()).into_owned();
            count += found;
        }
    }
    (out, count)
}

/// Mask the values of variables and fields whose name says they are secret.
pub fn mask_named_secrets(text: &str) -> (String, usize) {
    let mut count = 0;
    let out = mask_assigned(text, &mut count);
    let out = SPACED
        .replace_all(&out, |caps: &Captures| {
            let value = &caps[5];
            let looks_like_a_key = value.chars().any(|c| c.is_ascii_digit())
                && value.chars().any(|c| c.is_ascii_alphabetic());
            if !looks_like_a_key || is_about_a_secret(&caps[2]) {
                return caps[0].to_string();
            }
            count += 1;
            format!("{}{}{}{MASK}{}", &caps[1], &caps[3], &caps[4], &caps[6])
        })
        .into_owned();
    (out, count)
}

fn mask_assigned(text: &str, count: &mut usize) -> String {
    ASSIGNED
        .replace_all(text, |caps: &Captures| {
            let value = &caps[3];
            let closed = value.trim_end_matches([',', ')', ';']);
            if value.is_empty() || closed == MASK {
                return caps[0].to_string();
            }
            if is_about_a_secret(&caps[2]) {
                // The value may itself hold an assignment.
                return format!("{}={}", &caps[1], mask_assigned(value, count));
            }
            let capitals = !caps[1].contains(|c: char| c.is_ascii_lowercase());
            if is_code(value, capitals) {
                return caps[0].to_string();
            }
            // `connect(password="x", user=u)`: the comma and the bracket are
            // not part of the value.
            let end = if capitals && !value.starts_with(['"', '\'']) {
                value.len()
            } else {
                closed.len()
            };
            *count += 1;
            format!("{}={MASK}{}", &caps[1], &value[end..])
        })
        .into_owned()
}

/// What a secret-looking name was given in `name=value`, when that is not a
/// secret itself: a comparison, a variable, a call, a slot. Tool output is
/// mostly source code, and the model edits files by the text it was shown, so
/// masking `token=token` or `password=None` makes it write `***` into them.
///
/// `sure` is for names in capitals (`API_TOKEN=...`), which are how secrets
/// are set: there only what cannot be a secret is left alone.
fn is_code(value: &str, sure: bool) -> bool {
    // `token==other:` and `token=>value`.
    let compared = value.trim_start_matches(['=', '>']);
    let operator = compared.len() < value.len();
    let bare = compared.trim_end_matches([',', ')', ';', ']', '}', ':']);
    let unquoted = ['"', '\'']
        .iter()
        .find_map(|quote| bare.strip_prefix(*quote)?.strip_suffix(*quote));
    if let Some(inner) = unquoted {
        return inner.is_empty() || is_placeholder(inner);
    }
    if is_placeholder(compared) || is_placeholder(bare) || compared.starts_with("$(") {
        return true;
    }
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let named = bare.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_');
    let name_len = bare
        .find(|c: char| !word(c) && c != '.' && c != ':')
        .unwrap_or(bare.len());
    // `os.environ["X"]`, `get_token()`.
    let called = named && compared[name_len..].starts_with(['(', '[']);
    if sure && !operator {
        // `os.environ["X"]`; a password may well hold a single bracket.
        let lookup = called
            && bare[..name_len].contains('.')
            && compared.trim_end_matches([',', ';']).ends_with([')', ']']);
        return lookup || matches!(bare, "None" | "null" | "nil" | "undefined");
    }
    if called || compared.starts_with(['{', '[', '(']) {
        return true;
    }
    if !named || name_len < bare.len() || bare.contains(|c: char| c.is_ascii_digit()) {
        return false;
    }
    // A plain word can be a password too. It is code when the line goes on
    // the way code does, when it is a usual attribute, or when it names a secret.
    operator
        || bare.len() < compared.len()
        || matches!(
            bare.split_once('.').map_or("", |(object, _)| object),
            "self" | "this" | "cls" | "args" | "opts" | "config" | "settings" | "request" | "req"
        )
        || matches!(
            bare,
            "None" | "null" | "nil" | "undefined" | "true" | "false" | "True" | "False" | "lambda"
        )
        || NAMES_A_SECRET.is_match(bare)
}

/// A template slot where a password goes, not a password: `{password}`,
/// `${DB_PASS}`, `#{pass}`, `$DB_PASS`, `%s`. Source code and scripts are
/// full of these, and masking them changes what the file says.
fn is_placeholder(password: &str) -> bool {
    let braced = |text: &str| {
        text.strip_prefix('{')
            .and_then(|rest| rest.strip_suffix('}'))
            .is_some_and(|name| !name.is_empty() && !name.contains(['{', '}']))
    };
    let variable = |name: &str| {
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
            && !name.starts_with(|c: char| c.is_ascii_digit())
    };
    braced(password)
        || password.strip_prefix(['$', '#']).is_some_and(braced)
        || password.strip_prefix('$').is_some_and(variable)
        || matches!(password, "%s" | "%v" | "%@")
}

/// Mask passwords (and bare tokens) in the user part of URLs.
pub fn mask_url_passwords(text: &str) -> (String, usize) {
    let mut count = 0;
    let out = URL_PASSWORD
        .replace_all(text, |caps: &Captures| {
            if &caps[2] == MASK || is_placeholder(&caps[2]) {
                return caps[0].to_string();
            }
            count += 1;
            format!("{}:{MASK}@", &caps[1])
        })
        .into_owned();
    let out = URL_PASSWORD_SLASH
        .replace_all(&out, |caps: &Captures| {
            // `http://localhost:3000/@vite/client` has a port, not a password.
            if caps[2].chars().all(|c| c.is_ascii_digit()) || caps[2].starts_with(MASK) {
                return caps[0].to_string();
            }
            count += 1;
            format!("{}:{MASK}@", &caps[1])
        })
        .into_owned();
    let out = URL_TOKEN
        .replace_all(&out, |caps: &Captures| {
            count += 1;
            format!("{}{MASK}@", &caps[1])
        })
        .into_owned();
    (out, count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_key_formats_are_masked_and_file_names_are_not() {
        let tail = "Ab1".repeat(14);
        for (key, left) in [
            (format!("sk-ant-api03-{tail}"), "sk-ant-***"),
            (format!("sk-proj-{tail}"), "sk-proj-***"),
            (format!("sk-or-v1-{tail}"), "sk-***"),
            (format!("sk-{tail}"), "sk-***"),
            (format!("xai-{tail}"), "xai-***"),
            (format!("ghs_{tail}"), "gh*_***"),
            (format!("github_pat_{tail}"), "github_pat_***"),
            ("xoxb-1234567890-abcdef".to_string(), "xox*-***"),
            (format!("AIza{tail}"), "AIza***"),
            ("AKIAABCDEFGHIJKLMNOP".to_string(), "AKIA***"),
            (
                format!("Authorization: Bearer {tail}"),
                "Authorization: Bearer ***",
            ),
            (
                format!(r#"{{\"Authorization\": \"Bearer {tail}\"}}"#),
                r#"{\"Authorization\": \"Bearer ***\"}"#,
            ),
        ] {
            // At the start, in quotes, after a word, after an escaped newline.
            for (before, after) in [("", ""), ("\"", "\""), ("KEY_", " x"), (r"a\n", r"\n")] {
                let text = format!("{before}{key}{after}");
                let (out, count) = mask_key_formats(&text);
                assert_eq!(out, format!("{before}{left}{after}"));
                assert_eq!(count, 1, "{text}");
                assert_eq!(mask_key_formats(&out), (out.clone(), 0), "stable");
            }
        }
        for text in [
            "docs/task-implement-user-authentication-flow-v2.md",
            "disk-usage-report-for-the-last-quarter-2026",
            "docs/task-ant-colony-optimisation-notes-v2.md",
        ] {
            assert_eq!(mask_key_formats(text), (text.to_string(), 0));
        }
    }

    #[test]
    fn source_code_is_not_rewritten() {
        for text in [
            "Client(token=token, url=url)",
            "password=None, otp=None",
            "if token==other: pass",
            "if API_KEY==None: raise",
            "session_key=lambda r: r.id,",
            "connect(password=self.password)",
            "    token=access_token\n)",
            "token=os.environ[\"GH_TOKEN\"]",
            "API_TOKEN=os.environ[\"GH_TOKEN\"]",
            "password=get_password(),",
            "f(password=password)",
            "let token=read;",
            "{token=>token.id}",
            "<Login password={password} />",
            "password=\"\", user=u",
            "url=f\"{base}?token={token}\"",
            "export API_TOKEN=$OTHER_TOKEN",
            "API_TOKEN=$(gh auth token)",
        ] {
            assert_eq!(named(text), text);
        }
        // A value written out is still hidden, and the code around it stays.
        for (text, want) in [
            (
                "connect(password=\"hunter2\", user=u)",
                "connect(password=***, user=u)",
            ),
            ("login(token=abc123)", "login(token=***)"),
            ("password=swordfish\nok", "password=***\nok"),
            ("password=p,ss;w)rd\nok", "password=***\nok"),
            ("API_TOKEN=swordfish, x", "API_TOKEN=*** x"),
            ("API_TOKEN=Xy(z9]q", "API_TOKEN=***"),
            ("run(API_TOKEN=\"hunter2\", x)", "run(API_TOKEN=***, x)"),
            ("db.password=blue.sky", "db.password=***"),
            ("if token==\"hunter2\": pass", "if token=*** pass"),
        ] {
            assert_eq!(named(text), want);
        }
    }

    #[test]
    fn template_slots_in_urls_are_left_alone() {
        for text in [
            r#"url = f"postgres://{user}:{password}@{host}/db""#,
            "git clone https://$GH_USER:$GH_TOKEN@github.com/a/b",
            "redis://default:${REDIS_PASS}@cache:6379",
            "amqp://guest:#{pass}@mq",
            r#"fmt.Sprintf("mysql://%s:%s@%s", u, p, h)"#,
        ] {
            assert_eq!(mask_url_passwords(text), (text.to_string(), 0), "{text}");
        }
        // Real passwords that only look a little like one are still hidden.
        for (text, hidden) in [
            ("postgres://u:{not}closed@h", "{not}closed"),
            ("postgres://u:$ecret1@h", "$ecret1"),
            ("postgres://u:{}@h", "{}"),
        ] {
            let (out, count) = mask_url_passwords(text);
            assert!(!out.contains(hidden) && count == 1, "{text} -> {out}");
        }
    }

    fn named(text: &str) -> String {
        let (out, _) = mask_named_secrets(text);
        assert_eq!(mask_named_secrets(&out), (out.clone(), 0), "stable: {text}");
        out
    }

    fn url(text: &str) -> String {
        let (out, _) = mask_url_passwords(text);
        assert_eq!(mask_url_passwords(&out), (out.clone(), 0), "stable: {text}");
        out
    }

    #[test]
    fn secret_names_are_masked_wherever_the_word_sits() {
        for name in [
            "AWS_SECRET_ACCESS_KEY",
            "SECRET_KEY",
            "SECRET_KEY_BASE",
            "DJANGO_SECRET_KEY",
            "STRIPE_API_KEY",
            "GITHUB_TOKEN",
            "GITHUB_TOKEN_PROD",
            "PGPASSWORD",
            "MYSQL_PWD",
            "DB_PASS",
            "DB_PASSWORD_2",
            "JWT_SIGNING_KEY",
            "aws_secret_access_key",
            "secretKey",
            "--password",
        ] {
            assert_eq!(
                named(&format!("x {name}=hunter2 y")),
                format!("x {name}=*** y")
            );
        }
        assert_eq!(
            named("export SECRET_KEY=\"a b c\"\nok"),
            "export SECRET_KEY=***\nok"
        );
        assert_eq!(
            named("TOKEN_FILE=a,PASSWORD=b"),
            "TOKEN_FILE=a,PASSWORD=***"
        );
    }

    #[test]
    fn spaced_and_quoted_keys_are_masked_but_code_is_not() {
        let key = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
        for (text, want) in [
            (
                format!("aws_secret_access_key = {key}\n"),
                "aws_secret_access_key = ***\n",
            ),
            (format!("SECRET_KEY: '{key}'"), "SECRET_KEY: '***'"),
            (
                format!("{{\"secret_key\": \"{key}\"}}"),
                "{\"secret_key\": \"***\"}",
            ),
        ] {
            assert_eq!(named(&text), want);
        }
        for text in [
            "let token = parse_token(input);",
            "token: Option<String>,",
            "max_tokens=4096 token_count=12 tokenizer=bpe",
            "TOKEN_TYPE=bearer PASSWORD_MIN_LENGTH=8",
            "tests_pass=12",
            "let password = read_password_from_terminal();",
        ] {
            assert_eq!(named(text), text);
        }
    }

    #[test]
    fn url_passwords_are_masked() {
        for (text, want) in [
            (
                "postgres://admin:hunter2@db.example.com:5432/app",
                "postgres://admin:***@db.example.com:5432/app",
            ),
            ("redis://:p4ss@cache:6379", "redis://:***@cache:6379"),
            ("https://u:p@ss@host/x", "https://u:***@host/x"),
            ("mysql://u:pa/ss@host/x", "mysql://u:***@host/x"),
            (
                "https://x-access-token:abc@github.com/a/b.git",
                "https://x-access-token:***@github.com/a/b.git",
            ),
            (
                "https://abcdefghij0123456789xyz@github.com/a",
                "https://***@github.com/a",
            ),
        ] {
            assert_eq!(url(text), want);
        }
        for text in [
            "https://example.com:8080/path",
            "http://localhost:3000/@vite/client",
            "ssh://git@github.com/a/b.git",
            "git@github.com:a/b.git",
            "https://unpkg.com/@scope/pkg",
        ] {
            assert_eq!(url(text), text);
        }
    }
}
