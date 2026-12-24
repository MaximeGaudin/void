//! Format-preserving, locked writes of `config.toml`.
//!
//! `config.toml` is hand-edited (comments, commented-out connections, key
//! order) and written by several processes (the CLI, `void setup`, the sync
//! daemon when Slack rotates its refresh token). Writing it by serialising
//! the typed struct dropped every comment and unknown section, and two
//! writers could overwrite each other's change.
//!
//! Here a write is a *diff*: the change between the configuration the caller
//! started from (`base`) and the one it wants (`new`) is applied, key by key,
//! to the file as it is on disk *now*, with `toml_edit`. Everything the
//! caller did not change keeps its text, comments and position, including
//! changes another process made in the meantime. The read-modify-write runs
//! under an advisory lock on `config.toml.lock`.

use std::fs::File;
use std::path::{Path, PathBuf};

use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, TableLike, Value};

use crate::error::ConfigError;

/// Hold an exclusive advisory lock on `<config>.lock` until dropped.
pub(crate) struct ConfigLock {
    _file: File,
}

impl ConfigLock {
    /// Block until the lock next to `config_path` is acquired.
    pub(crate) fn acquire(config_path: &Path) -> Result<Self, ConfigError> {
        let lock_path = lock_path(config_path);
        if let Some(parent) = lock_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(&lock_path)?;
        file.lock()?;
        Ok(Self { _file: file })
    }
}

fn lock_path(config_path: &Path) -> PathBuf {
    let mut name = config_path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| "config.toml".into());
    name.push(".lock");
    config_path.with_file_name(name)
}

/// Rename the legacy `[[accounts]]` array to `[[connections]]`.
pub(crate) fn normalize_legacy(content: &str) -> std::borrow::Cow<'_, str> {
    if content.contains("[[accounts]]") {
        content.replace("[[accounts]]", "[[connections]]").into()
    } else {
        content.into()
    }
}

/// Apply the difference between `base` and `new` to the document text
/// `current`, and return the new text.
pub(crate) fn apply_diff(
    current: &str,
    base: &toml::Table,
    new: &toml::Table,
) -> Result<String, ConfigError> {
    let mut doc: DocumentMut = current.parse().map_err(|e: toml_edit::TomlError| {
        let reason = crate::error::describe_toml_error(&e.to_string(), e.message());
        ConfigError::Other(format!("config.toml: {reason}"))
    })?;
    apply_table(doc.as_table_mut(), base, new, false);
    Ok(doc.to_string())
}

fn apply_table(dst: &mut dyn TableLike, base: &toml::Table, new: &toml::Table, inline: bool) {
    for (key, new_value) in new {
        let base_value = base.get(key);
        if base_value == Some(new_value) {
            continue; // unchanged by the caller: keep whatever is on disk
        }
        let empty = toml::Table::new();
        match (dst.get_mut(key), new_value) {
            (Some(item), toml::Value::Table(new_t)) if item.is_table_like() => {
                let base_t = base_value.and_then(|v| v.as_table()).unwrap_or(&empty);
                let child_inline = inline || item.is_inline_table();
                if let Some(t) = item.as_table_like_mut() {
                    apply_table(t, base_t, new_t, child_inline);
                }
            }
            (Some(item), toml::Value::Array(new_a))
                if item.is_array_of_tables() && is_array_of_tables(new_a) =>
            {
                let base_a = base_value
                    .and_then(|v| v.as_array())
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                if let Some(aot) = item.as_array_of_tables_mut() {
                    apply_array_of_tables(aot, base_a, new_a);
                }
            }
            (Some(item), value) => replace_item(item, value, inline),
            (None, value) => {
                dst.insert(key, to_item(value, inline));
            }
        }
    }
    for key in base.keys() {
        if !new.contains_key(key) {
            dst.remove(key);
        }
    }
}

/// Elements are matched by their `id` (connections), else by position.
fn apply_array_of_tables(dst: &mut ArrayOfTables, base: &[toml::Value], new: &[toml::Value]) {
    let identity = |v: &toml::Value, index: usize| match v.get("id").and_then(|id| id.as_str()) {
        Some(id) => format!("id:{id}"),
        None => format!("#{index}"),
    };
    let dst_identity = |t: &Table, index: usize| match t.get("id").and_then(|id| id.as_str()) {
        Some(id) => format!("id:{id}"),
        None => format!("#{index}"),
    };
    let new_ids: Vec<String> = new
        .iter()
        .enumerate()
        .map(|(i, v)| identity(v, i))
        .collect();

    // Remove elements the caller removed.
    for (i, b) in base.iter().enumerate() {
        let id = identity(b, i);
        if !new_ids.contains(&id) {
            if let Some(pos) =
                (0..dst.len()).find(|&p| dst.get(p).is_some_and(|t| dst_identity(t, p) == id))
            {
                dst.remove(pos);
            }
        }
    }

    for (i, n) in new.iter().enumerate() {
        let Some(new_t) = n.as_table() else { continue };
        let id = &new_ids[i];
        let base_t = base
            .iter()
            .enumerate()
            .find(|(j, b)| identity(b, *j) == *id)
            .and_then(|(_, b)| b.as_table());
        if base_t == Some(new_t) {
            continue;
        }
        let pos = (0..dst.len()).find(|&p| dst.get(p).is_some_and(|t| dst_identity(t, p) == *id));
        match pos.and_then(|p| dst.get_mut(p)) {
            Some(t) => apply_table(t, base_t.unwrap_or(&toml::Table::new()), new_t, false),
            None => dst.push(to_table(new_t)),
        }
    }
}

/// Replace a value in place, keeping the key's comments and the value's
/// trailing comment.
fn replace_item(item: &mut Item, value: &toml::Value, inline: bool) {
    let mut next = to_item(value, inline || item.is_value());
    if let (Some(old), Some(new)) = (item.as_value(), next.as_value_mut()) {
        *new.decor_mut() = old.decor().clone();
    }
    *item = next;
}

fn is_array_of_tables(values: &[toml::Value]) -> bool {
    !values.is_empty() && values.iter().all(toml::Value::is_table)
}

fn to_item(value: &toml::Value, inline: bool) -> Item {
    match value {
        toml::Value::Table(t) if !inline => Item::Table(to_table(t)),
        toml::Value::Array(a) if !inline && is_array_of_tables(a) => {
            let mut aot = ArrayOfTables::new();
            for t in a.iter().filter_map(toml::Value::as_table) {
                aot.push(to_table(t));
            }
            Item::ArrayOfTables(aot)
        }
        other => Item::Value(to_value(other)),
    }
}

fn to_table(table: &toml::Table) -> Table {
    let mut out = Table::new();
    for (k, v) in table {
        out.insert(k, to_item(v, false));
    }
    out
}

fn to_value(value: &toml::Value) -> Value {
    match value {
        toml::Value::String(s) => s.as_str().into(),
        toml::Value::Integer(i) => (*i).into(),
        toml::Value::Float(f) => (*f).into(),
        toml::Value::Boolean(b) => (*b).into(),
        toml::Value::Datetime(d) => d
            .to_string()
            .parse::<Value>()
            .unwrap_or_else(|_| d.to_string().into()),
        toml::Value::Array(a) => {
            let mut arr = toml_edit::Array::new();
            for v in a {
                arr.push(to_value(v));
            }
            Value::Array(arr)
        }
        toml::Value::Table(t) => {
            let mut inline = toml_edit::InlineTable::new();
            for (k, v) in t {
                inline.insert(k, to_value(v));
            }
            Value::InlineTable(inline)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(s: &str) -> toml::Table {
        toml::from_str(s).unwrap()
    }

    #[test]
    fn unchanged_text_and_comments_survive_an_edit() {
        let current = r#"# My notes: work slack token rotated 2026-12-01
[store]
path = "/tmp/store"   # where it lives

[future_section]
some_key = "kept?"

[[connections]]
id = "hn"
type = "hackernews"
keywords = ["rust"]   # languages
min_score = 100
"#;
        let base = table(current);
        let mut new = base.clone();
        new.remove("future_section");
        new["connections"].as_array_mut().unwrap()[0]
            .as_table_mut()
            .unwrap()
            .insert(
                "keywords".into(),
                toml::Value::Array(vec!["rust".into(), "zig".into()]),
            );
        // The typed struct never knew `future_section`: it is absent from both.
        let mut base_known = base.clone();
        base_known.remove("future_section");

        let out = apply_diff(current, &base_known, &new).unwrap();
        assert_eq!(
            out,
            current.replace(r#"keywords = ["rust"]"#, r#"keywords = ["rust", "zig"]"#)
        );
    }

    #[test]
    fn concurrent_change_to_another_key_is_kept() {
        // On disk, another process rotated the token after we loaded.
        let on_disk = "[[connections]]\nid = \"s\"\ntype = \"slack\"\ntoken = \"new\"\n";
        let base = table("[[connections]]\nid = \"s\"\ntype = \"slack\"\ntoken = \"old\"\n");
        let mut ours = base.clone();
        ours["connections"].as_array_mut().unwrap()[0]
            .as_table_mut()
            .unwrap()
            .insert(
                "ignore_conversations".into(),
                vec![toml::Value::from("c1")].into(),
            );
        let out = apply_diff(on_disk, &base, &ours).unwrap();
        let got = table(&out);
        let conn = got["connections"][0].as_table().unwrap();
        assert_eq!(conn["token"].as_str(), Some("new"), "{out}");
        assert_eq!(conn["ignore_conversations"][0].as_str(), Some("c1"));
    }

    #[test]
    fn connections_are_added_and_removed_by_id() {
        let current = "# keep me\n[[connections]]\nid = \"a\"\ntype = \"x\"\n\n# about b\n[[connections]]\nid = \"b\"\ntype = \"x\"\n";
        let base = table(current);
        let new = table("[[connections]]\nid = \"b\"\ntype = \"x\"\n\n[[connections]]\nid = \"c\"\ntype = \"y\"\n");
        let out = apply_diff(current, &base, &new).unwrap();
        let got = table(&out);
        let ids: Vec<&str> = got["connections"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["b", "c"]);
        assert!(out.contains("# about b"), "{out}");
    }

    #[test]
    fn new_tables_and_nested_tables_are_written() {
        let current = "# header\n[store]\npath = \"/x\"\n";
        let base = table(current);
        let new = table(
            "[store]\npath = \"/x\"\nmode = \"remote\"\n[store.remote]\nhost = \"h\"\n[hooks]\nallow_send = true\n",
        );
        let out = apply_diff(current, &base, &new).unwrap();
        assert!(out.starts_with("# header\n"), "{out}");
        assert_eq!(table(&out), new);
    }

    #[test]
    fn inline_tables_stay_inline() {
        let current = "[store]\nremote = { host = \"a\", user = \"me\" } # inline\n";
        let base = table(current);
        let new = table("[store]\nremote = { host = \"b\", user = \"me\" }\n");
        let out = apply_diff(current, &base, &new).unwrap();
        assert_eq!(
            out,
            "[store]\nremote = { host = \"b\", user = \"me\" } # inline\n"
        );
    }

    #[test]
    fn lock_path_is_next_to_the_config() {
        assert_eq!(
            lock_path(Path::new("/a/b/config.toml")),
            PathBuf::from("/a/b/config.toml.lock")
        );
    }
}
