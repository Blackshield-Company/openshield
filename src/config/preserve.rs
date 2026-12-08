//! Comment-preserving config.toml writes.
//!
//! The API and CLI rewrite config.toml from the typed [Config]. Serializing
//! from scratch loses every comment and the user's layout, so the fresh
//! TOML is merged into the existing document with toml_edit instead:
//! untouched values keep their text and comments, changed values keep
//! theirs around the new value, and only real differences are written.
//! The merged result is checked against the fresh serialization; if they
//! ever disagree the fresh text is written, so data is never wrong.

use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, Value};

/// Merge `fresh` (a full serialization of the config) into `existing` (the
/// file on disk). Returns None when `existing` can't be parsed or the merge
/// would not reproduce `fresh`; callers then write `fresh` as is.
pub fn merge_preserving(existing: &str, fresh: &str) -> Option<String> {
    let mut old: DocumentMut = existing.parse().ok()?;
    let new: DocumentMut = fresh.parse().ok()?;
    merge_table(old.as_table_mut(), new.as_table());
    let merged = old.to_string();

    let want: toml::Value = toml::from_str(fresh).ok()?;
    let got: toml::Value = toml::from_str(&merged).ok()?;
    toml_eq(&want, &got).then_some(merged)
}

fn merge_table(old: &mut Table, new: &Table) {
    let stale: Vec<String> = old
        .iter()
        .map(|(k, _)| k.to_string())
        .filter(|k| !new.contains_key(k))
        .collect();
    for key in stale {
        old.remove(&key);
    }
    for (key, new_item) in new.iter() {
        match old.get_mut(key) {
            Some(old_item) => merge_item(old_item, new_item),
            None => {
                old.insert(key, new_item.clone());
            }
        }
    }
}

enum Kind {
    Table,
    Array,
    Value,
    Other,
}

fn kinds(old: &Item, new: &Item) -> Kind {
    match (old, new) {
        (Item::Table(_), Item::Table(_)) => Kind::Table,
        (Item::ArrayOfTables(_), Item::ArrayOfTables(_)) => Kind::Array,
        (Item::Value(_), Item::Value(_)) => Kind::Value,
        _ => Kind::Other,
    }
}

fn merge_item(old: &mut Item, new: &Item) {
    match kinds(old, new) {
        Kind::Table => {
            if let (Item::Table(o), Item::Table(n)) = (old, new) {
                merge_table(o, n);
            }
        }
        Kind::Array => {
            if let (Item::ArrayOfTables(o), Item::ArrayOfTables(n)) = (old, new) {
                merge_array_of_tables(o, n);
            }
        }
        Kind::Value => {
            if let (Item::Value(o), Item::Value(n)) = (old, new)
                && !values_equal(o, n)
            {
                let mut replacement = n.clone();
                *replacement.decor_mut() = o.decor().clone();
                *o = replacement;
            }
        }
        Kind::Other => *old = new.clone(),
    }
}

/// Elements are matched by their `name` key when they have one, so removing
/// or reordering an entry doesn't shift comments onto its neighbours.
fn merge_array_of_tables(old: &mut ArrayOfTables, new: &ArrayOfTables) {
    let mut pool: Vec<Option<Table>> = old.iter().cloned().map(Some).collect();
    old.clear();
    for (i, new_table) in new.iter().enumerate() {
        let wanted = name_of(new_table);
        let pick = match &wanted {
            Some(name) => pool.iter().position(|t| {
                t.as_ref()
                    .is_some_and(|t| name_of(t).as_ref() == Some(name))
            }),
            None => (pool.get(i).is_some_and(|t| t.is_some())
                && pool[i].as_ref().is_some_and(|t| name_of(t).is_none()))
            .then_some(i),
        };
        let mut table = match pick.and_then(|p| pool[p].take()) {
            Some(mut existing) => {
                merge_table(&mut existing, new_table);
                existing
            }
            None => new_table.clone(),
        };
        // Cloned tables carry positions from another document; let the
        // encoder place them after their neighbours.
        table.set_implicit(false);
        old.push(table);
    }
}

fn name_of(table: &Table) -> Option<String> {
    table.get("name").and_then(Item::as_str).map(str::to_string)
}

fn values_equal(a: &Value, b: &Value) -> bool {
    let (sa, sb) = (a.to_string(), b.to_string());
    match (as_toml(sa.trim()), as_toml(sb.trim())) {
        (Some(x), Some(y)) => toml_eq(&x, &y),
        _ => sa.trim() == sb.trim(),
    }
}

/// Parse one bare TOML value (toml::Value only parses whole documents).
fn as_toml(text: &str) -> Option<toml::Value> {
    let doc: toml::Table = toml::from_str(&format!("v = {text}")).ok()?;
    doc.get("v").cloned()
}

/// Structural equality where 5 and 5.0 are the same number.
fn toml_eq(a: &toml::Value, b: &toml::Value) -> bool {
    use toml::Value as V;
    match (a, b) {
        (V::Integer(x), V::Float(y)) | (V::Float(y), V::Integer(x)) => (*x as f64) == *y,
        (V::Array(x), V::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| toml_eq(p, q))
        }
        (V::Table(x), V::Table(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).is_some_and(|w| toml_eq(v, w)))
        }
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = r##"# OpenShield config — hand edited
default_model = "gpt"   # my favourite
cost_limit_usd = 5

# who I am
[agent]
name = 'Ada'   # single quotes on purpose

[gateway.mcp]
# master switch
enabled = true

# first server
[[gateway.mcp.servers]]
name = "alpha"
command = "echo"   # keep this note
enabled = true

# second server
[[gateway.mcp.servers]]
name = "beta"
command = "cat"
enabled = true
"##;

    fn merged(fresh: &str) -> String {
        merge_preserving(OLD, fresh).expect("merge")
    }

    #[test]
    fn identical_content_is_byte_for_byte_unchanged() {
        let fresh = r##"
default_model = "gpt"
cost_limit_usd = 5.0

[agent]
name = "Ada"

[gateway.mcp]
enabled = true

[[gateway.mcp.servers]]
name = "alpha"
command = "echo"
enabled = true

[[gateway.mcp.servers]]
name = "beta"
command = "cat"
enabled = true
"##;
        assert_eq!(merged(fresh), OLD);
    }

    #[test]
    fn changed_value_keeps_its_comments() {
        let fresh = r##"
default_model = "claude"
cost_limit_usd = 5

[agent]
name = "Ada"

[gateway.mcp]
enabled = false

[[gateway.mcp.servers]]
name = "alpha"
command = "echo"
enabled = true

[[gateway.mcp.servers]]
name = "beta"
command = "cat"
enabled = true
"##;
        let out = merged(fresh);
        assert!(out.contains("# OpenShield config — hand edited"));
        assert!(
            out.contains(r#"default_model = "claude"   # my favourite"#),
            "{out}"
        );
        assert!(out.contains("# master switch\nenabled = false"), "{out}");
        assert!(out.contains("name = 'Ada'   # single quotes on purpose"));
        assert!(out.contains("# first server"));
        assert!(out.contains("# second server"));
    }

    #[test]
    fn removing_an_array_entry_keeps_neighbour_comments_with_their_entry() {
        let fresh = r##"
default_model = "gpt"
cost_limit_usd = 5

[agent]
name = "Ada"

[gateway.mcp]
enabled = true

[[gateway.mcp.servers]]
name = "beta"
command = "cat"
enabled = true
"##;
        let out = merged(fresh);
        assert!(!out.contains("alpha"), "{out}");
        assert!(!out.contains("# first server"), "{out}");
        assert!(
            out.contains("# second server\n[[gateway.mcp.servers]]\nname = \"beta\""),
            "{out}"
        );
    }

    #[test]
    fn added_entries_and_keys_are_written() {
        let fresh = r##"
default_model = "gpt"
cost_limit_usd = 5
tools_disabled = ["mcp:alpha:write_file"]

[agent]
name = "Ada"

[gateway.mcp]
enabled = true

[[gateway.mcp.servers]]
name = "alpha"
command = "echo"
enabled = true

[[gateway.mcp.servers]]
name = "beta"
command = "cat"
enabled = true

[[gateway.mcp.servers]]
name = "gamma"
command = "ls"
enabled = false
"##;
        let out = merged(fresh);
        assert!(out.contains("# my favourite"));
        assert!(out.contains("# keep this note"));
        let parsed: toml::Value = toml::from_str(&out).unwrap();
        assert_eq!(
            parsed["tools_disabled"][0].as_str(),
            Some("mcp:alpha:write_file")
        );
        assert_eq!(
            parsed["gateway"]["mcp"]["servers"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
    }

    #[test]
    fn removed_keys_disappear_with_their_comment() {
        let fresh = r##"
default_model = "gpt"

[agent]
name = "Ada"

[gateway.mcp]
enabled = true
"##;
        let out = merged(fresh);
        assert!(!out.contains("cost_limit_usd"));
        assert!(!out.contains("servers"));
        assert!(out.contains("# my favourite"));
    }

    #[test]
    fn unparseable_existing_file_returns_none() {
        assert!(merge_preserving("this is = = not toml", "a = 1").is_none());
    }

    #[test]
    fn integer_and_float_compare_equal() {
        assert!(toml_eq(&toml::Value::Integer(5), &toml::Value::Float(5.0)));
        assert!(!toml_eq(&toml::Value::Integer(5), &toml::Value::Float(5.5)));
    }
}
