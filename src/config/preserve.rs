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
    renumber_positions(old.as_table_mut());
    let merged = old.to_string();

    let want: toml::Value = toml::from_str(fresh).ok()?;
    let got: toml::Value = toml::from_str(&merged).ok()?;
    toml_eq(&want, &got).then_some(merged)
}

/// toml_edit prints tables sorted by position. Inserted tables have none, so
/// give every table a unique position: existing tables keep their relative
/// order, and a table without one lands right after the table before it in
/// the tree (its parent or previous sibling), never between unrelated ones.
fn renumber_positions(root: &mut Table) {
    fn collect(table: &Table, out: &mut Vec<Option<usize>>) {
        for (_, item) in table.iter() {
            match item {
                Item::Table(t) => {
                    out.push(t.position());
                    collect(t, out);
                }
                Item::ArrayOfTables(a) => {
                    for t in a.iter() {
                        out.push(t.position());
                        collect(t, out);
                    }
                }
                _ => {}
            }
        }
    }
    fn assign(table: &mut Table, ranks: &mut std::vec::IntoIter<usize>) {
        for (_, item) in table.iter_mut() {
            match item {
                Item::Table(t) => {
                    if let Some(r) = ranks.next() {
                        t.set_position(r);
                    }
                    assign(t, ranks);
                }
                Item::ArrayOfTables(a) => {
                    for t in a.iter_mut() {
                        if let Some(r) = ranks.next() {
                            t.set_position(r);
                        }
                        assign(t, ranks);
                    }
                }
                _ => {}
            }
        }
    }
    let mut found = Vec::new();
    collect(root, &mut found);
    let mut inherited = 0usize;
    let mut keys: Vec<(usize, usize)> = Vec::with_capacity(found.len());
    for (i, pos) in found.iter().enumerate() {
        if let Some(p) = pos {
            inherited = *p;
        }
        keys.push((inherited, i));
    }
    let mut order: Vec<usize> = (0..keys.len()).collect();
    order.sort_by_key(|&i| keys[i]);
    let mut rank = vec![0usize; keys.len()];
    for (r, i) in order.into_iter().enumerate() {
        rank[i] = r;
    }
    assign(root, &mut rank.into_iter());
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
        // A value that became a table (e.g. `servers = []` gaining an
        // entry) is replaced whole, with a clean header key.
        let retyped = old
            .get(key)
            .is_some_and(|o| matches!(kinds(o, new_item), Kind::Other));
        if retyped {
            old.remove(key);
        }
        match old.get_mut(key) {
            Some(old_item) => merge_item(old_item, new_item),
            None => {
                insert_clean(old, key, without_positions(new_item));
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
        let table = match pick.and_then(|p| pool[p].take()) {
            Some(mut existing) => {
                merge_table(&mut existing, new_table);
                existing
            }
            None => table_without_positions(new_table),
        };
        old.push(table);
    }
}

/// Copy of an item from the fresh document with every table position
/// cleared. toml_edit prints tables sorted by position, and positions from
/// another document would slot an inserted entry's nested tables between a
/// neighbour's; a table without one is printed right after the table
/// before it in the tree, i.e. next to its own parent.
fn without_positions(item: &Item) -> Item {
    match item {
        Item::Table(t) => Item::Table(table_without_positions(t)),
        Item::ArrayOfTables(a) => {
            let mut out = ArrayOfTables::new();
            for t in a.iter() {
                out.push(table_without_positions(t));
            }
            Item::ArrayOfTables(out)
        }
        other => other.clone(),
    }
}

fn table_without_positions(table: &Table) -> Table {
    let mut out = Table::new();
    *out.decor_mut() = table.decor().clone();
    out.set_implicit(table.is_implicit());
    out.set_dotted(table.is_dotted());
    for (key, value) in table.iter() {
        insert_clean(&mut out, key, without_positions(value));
    }
    out
}

/// Insert an item; keys of table headers must not carry the trailing space
/// toml_edit gives a default key (it would print as `[[a.b ]]`).
fn insert_clean(table: &mut Table, key: &str, item: Item) {
    if matches!(item, Item::Table(_) | Item::ArrayOfTables(_)) {
        let key = toml_edit::Key::new(key).with_leaf_decor(toml_edit::Decor::new("", ""));
        table.insert_formatted(&key, item);
    } else {
        table.insert(key, item);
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

    /// The real thing: a full default config written by the app, annotated
    /// by a user, then rewritten after a change.
    #[test]
    fn full_default_config_keeps_comments_after_a_change() {
        let mut config = crate::config::Config {
            user_name: "synth".into(),
            ..Default::default()
        };
        let fresh = config.to_toml_for_disk().unwrap();
        let annotated = format!("# my header\n{fresh}").replace(
            "user_name = \"synth\"\n",
            "user_name = \"synth\"   # trailing\n",
        );
        assert!(annotated.contains("# trailing"));

        config.tools_disabled = vec!["terminal".into()];
        config.gateway.mcp.enabled = true;
        let next = config.to_toml_for_disk().unwrap();
        let merged =
            merge_preserving(&annotated, &next).expect("merge must succeed on a real config");
        assert!(merged.contains("# my header"), "{merged}");
        assert!(
            merged.contains("user_name = \"synth\"   # trailing"),
            "{merged}"
        );
        let back: crate::config::Config = toml::from_str(&merged).unwrap();
        assert_eq!(back.tools_disabled, vec!["terminal".to_string()]);
        assert!(back.gateway.mcp.enabled);
    }

    /// Servers carry nested tables (transport.stdio, .env); inserted ones
    /// must land after their own header, not between a neighbour's tables.
    #[test]
    fn nested_tables_of_inserted_array_entries_stay_with_their_entry() {
        use crate::gateway::{McpServerConfig, McpTransport};
        use std::collections::HashMap;
        let server = |name: &str, env: &[(&str, &str)]| McpServerConfig {
            name: name.into(),
            enabled: true,
            transport: McpTransport::Stdio {
                command: format!("run-{name}"),
                args: vec![],
                env: env
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect::<HashMap<_, _>>(),
            },
        };
        let mut config = crate::config::Config::default();
        config.gateway.mcp.enabled = true;
        config.gateway.mcp.servers =
            vec![server("one", &[("A", "1")]), server("two", &[("B", "2")])];
        let mut disk = format!("# header\n{}", config.to_toml_for_disk().unwrap()).replace(
            "[[gateway.mcp.servers]]\nname = \"two\"",
            "# the second one\n[[gateway.mcp.servers]]\nname = \"two\"",
        );
        assert!(disk.contains("# the second one"));

        // Add two, remove one, edit one — each step rewritten from the last.
        let steps: Vec<Vec<McpServerConfig>> = vec![
            vec![
                server("one", &[("A", "1")]),
                server("two", &[("B", "2")]),
                server("three", &[]),
            ],
            vec![
                server("one", &[("A", "1")]),
                server("two", &[("B", "2")]),
                server("three", &[]),
                server("four", &[("C", "3"), ("D", "4")]),
            ],
            vec![
                server("one", &[("A", "1")]),
                server("three", &[]),
                server("four", &[("C", "3"), ("D", "4")]),
            ],
            vec![
                server("one", &[("A", "changed")]),
                server("three", &[]),
                server("four", &[("C", "3")]),
            ],
        ];
        for servers in steps {
            config.gateway.mcp.servers = servers;
            let fresh = config.to_toml_for_disk().unwrap();
            disk = merge_preserving(&disk, &fresh).expect("merge must stay semantically identical");
            assert!(disk.starts_with("# header"), "{disk}");
            let back: crate::config::Config = toml::from_str(&disk).unwrap();
            assert_eq!(
                back.gateway.mcp.servers.len(),
                config.gateway.mcp.servers.len()
            );
        }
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

    #[test]
    fn first_server_added_to_a_config_without_any() {
        use crate::gateway::{McpServerConfig, McpTransport};
        use std::collections::HashMap;
        let mut config = crate::config::Config::default();
        config.gateway.mcp.enabled = true;
        let disk = format!("# header\n{}", config.to_toml_for_disk().unwrap());
        config.gateway.mcp.servers = vec![McpServerConfig {
            name: "fake".into(),
            enabled: true,
            transport: McpTransport::Stdio {
                command: "python3".into(),
                args: vec!["x.py".into()],
                env: HashMap::from([("A".to_string(), "1".to_string())]),
            },
        }];
        let fresh = config.to_toml_for_disk().unwrap();
        let out = merge_preserving(&disk, &fresh).expect("merges");
        assert!(out.starts_with("# header"));
        assert!(out.contains("[[gateway.mcp.servers]]"), "{out}");
        let at = |s: &str| out.find(s).unwrap_or_else(|| panic!("missing {s}"));
        let server = at("[[gateway.mcp.servers]]");
        let stdio = at("[gateway.mcp.servers.transport.stdio]");
        let env = at("[gateway.mcp.servers.transport.stdio.env]");
        let next = out[server..]
            .match_indices("\n[")
            .map(|(i, _)| server + i + 1)
            .find(|i| !out[*i..].starts_with("[gateway.mcp.servers"))
            .unwrap_or(out.len());
        assert!(server < stdio && stdio < env && env < next, "{out}");
    }
}
