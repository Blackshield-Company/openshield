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
            if value.is_empty() || value == MASK {
                return caps[0].to_string();
            }
            if is_about_a_secret(&caps[2]) {
                // The value may itself hold an assignment.
                return format!("{}={}", &caps[1], mask_assigned(value, count));
            }
            *count += 1;
            format!("{}={MASK}", &caps[1])
        })
        .into_owned()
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
