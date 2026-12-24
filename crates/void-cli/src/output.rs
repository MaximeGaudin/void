use void_core::models::ConnectorType;

use crate::connectors;

#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct PaginationMeta {
    pub current_page: i64,
    pub page_size: i64,
    pub total_elements: i64,
    pub total_pages: i64,
    /// `true` when pages after `current_page` still hold results, so callers
    /// looping "fetch → process → fetch" know to ask for `--page N+1`.
    pub has_more: bool,
}

pub(crate) fn json_wrap<T: serde::Serialize>(data: T) -> serde_json::Value {
    serde_json::json!({ "data": data, "error": null })
}

pub(crate) fn json_wrap_paginated<T: serde::Serialize>(
    data: T,
    pagination: PaginationMeta,
) -> serde_json::Value {
    serde_json::json!({ "data": data, "pagination": pagination, "error": null })
}

/// Print `data` on stdout in the standard envelope `{"data": …, "error": null}`
/// (pretty-printed, like every command). Errors go to stderr with a
/// non-zero exit code, so `error` is always `null` on stdout.
pub fn emit<T: serde::Serialize>(data: T) -> anyhow::Result<()> {
    emit_envelope(&json_wrap(data))
}

/// Print an envelope already built by the service layer. A non-null
/// top-level `error` (a batch where items failed) makes the command fail
/// after printing (see [`crate::service::emit`]).
pub fn emit_envelope(envelope: &serde_json::Value) -> anyhow::Result<()> {
    crate::service::emit(envelope)
}

/// serde default of what an MCP tool does unless told not to.
pub(crate) fn default_true() -> bool {
    true
}

/// serde `deserialize_with` for a list flag (`--cc`, `--bcc`) taken by an
/// MCP tool: the tools have always accepted one comma-separated string
/// (their schema says `string`), and an array of strings is accepted too.
/// `null` or absent is empty.
pub(crate) fn de_list<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(
        match <Option<OneOrMany> as serde::Deserialize>::deserialize(deserializer)? {
            None => Vec::new(),
            Some(OneOrMany::One(s)) => vec![s],
            Some(OneOrMany::Many(v)) => v,
        },
    )
}

/// schemars `transform` for a field whose serde default is not a value of
/// its published schema type (a list published as a `string`).
pub(crate) fn no_schema_default(schema: &mut schemars::Schema) {
    if let Some(obj) = schema.as_object_mut() {
        obj.remove("default");
    }
}

/// A list flag (repeatable and comma-separated) as the comma-separated
/// string the service layer takes; `None` when empty.
pub fn join_list(values: &[String]) -> Option<String> {
    let items: Vec<&str> = values
        .iter()
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .collect();
    (!items.is_empty()).then(|| items.join(","))
}

/// `data` of a message that was sent, scheduled or forwarded:
/// `{"id", "status": "sent"|"scheduled", "scheduled_at": RFC 3339 | null}`.
pub fn outbound_data(id: &str, scheduled_at: Option<i64>) -> serde_json::Value {
    let at = scheduled_at
        .and_then(|ts| chrono::DateTime::<chrono::Utc>::from_timestamp(ts, 0))
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    serde_json::json!({
        "id": id,
        "status": if scheduled_at.is_some() { "scheduled" } else { "sent" },
        "scheduled_at": at,
    })
}

/// Report a download: `{"path", "bytes"}` on stdout, unless the bytes
/// themselves went to stdout (`--out -`).
pub fn emit_download(path: &str, bytes: usize) -> anyhow::Result<()> {
    if void_core::store::is_stdout_path(path) {
        return Ok(());
    }
    eprintln!("Saved to {path} ({bytes} bytes).");
    emit(serde_json::json!({ "path": path, "bytes": bytes }))
}

pub fn parse_connector_type(s: &str) -> Option<ConnectorType> {
    connectors::connector_type_from_alias(s)
}

pub fn known_connectors_csv() -> String {
    connectors::known_ids_csv()
}

/// Placeholder for clap `#[arg(help)]`; runtime `--help` is patched in [`patch_connector_arg_help`].
pub const CONNECTOR_FILTER_HELP: &str = "Filter by connector";

#[cfg(test)]
fn connector_filter_help() -> String {
    format!("Filter by connector ({})", known_connectors_csv())
}

/// Flags that take connector names; their help is completed with the
/// registered connector ids at runtime.
const CONNECTOR_ARG_IDS: &[&str] = &["connector", "connectors", "clear_connector", "via"];

/// Complete the help of every connector-valued flag with the registered
/// connector ids, and the top-level description with their names, so no
/// hand-written list can go stale.
pub fn patch_connector_arg_help(cmd: &mut clap::Command) {
    let ids = known_connectors_csv();
    let mut labels: Vec<&str> = connectors::all()
        .iter()
        .map(|p| p.menu_label.split(" (").next().unwrap_or(p.menu_label))
        .collect();
    labels.sort_unstable();
    *cmd = cmd.clone().about(format!(
        "Void: unified communication CLI for {}",
        labels.join(", ")
    ));
    patch_connector_arg_help_recursive(cmd, &ids);
}

fn patch_connector_arg_help_recursive(cmd: &mut clap::Command, ids: &str) {
    for id in CONNECTOR_ARG_IDS {
        let base = cmd.get_arguments().find(|a| a.get_id() == *id).map(|arg| {
            arg.get_help()
                .map(|h| h.to_string())
                .unwrap_or_else(|| CONNECTOR_FILTER_HELP.to_string())
        });
        if let Some(base) = base {
            let help = format!("{base} ({ids})");
            *cmd = cmd.clone().mut_arg(*id, move |arg| arg.help(help));
        }
    }
    for sub in cmd.get_subcommands_mut() {
        patch_connector_arg_help_recursive(sub, ids);
    }
}

/// clap `value_parser` for `--connector`: the canonical connector id for any
/// registered id or alias, or an error listing the valid ones (exit code 2).
pub fn connector_arg(s: &str) -> Result<String, String> {
    parse_connector_type(s.trim())
        .map(|ct| ct.to_string())
        .ok_or_else(|| {
            format!(
                "Unknown connector \"{s}\". Valid connectors: {}",
                known_connectors_csv()
            )
        })
}

pub fn resolve_connector_filter(raw: Option<&str>) -> anyhow::Result<Option<String>> {
    match raw {
        None => Ok(None),
        Some(s) => {
            let ct = parse_connector_type(s).ok_or_else(|| {
                anyhow::anyhow!(
                    "Unknown connector \"{s}\". Valid connectors: {}",
                    known_connectors_csv()
                )
            })?;
            Ok(Some(ct.to_string()))
        }
    }
}

pub fn resolve_connector_list(raw: Option<&str>) -> anyhow::Result<Option<Vec<String>>> {
    match raw {
        None => Ok(None),
        Some(s) => {
            let mut resolved = Vec::new();
            for part in s.split(',') {
                let trimmed = part.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let ct = parse_connector_type(trimmed).ok_or_else(|| {
                    anyhow::anyhow!(
                        "Unknown connector \"{trimmed}\". Valid connectors: {}",
                        known_connectors_csv()
                    )
                })?;
                resolved.push(ct.to_string());
            }
            if resolved.is_empty() {
                Ok(None)
            } else {
                Ok(Some(resolved))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_connector_type_whatsapp() {
        assert_eq!(
            parse_connector_type("whatsapp"),
            Some(ConnectorType::from_static("whatsapp"))
        );
        assert_eq!(
            parse_connector_type("wa"),
            Some(ConnectorType::from_static("whatsapp"))
        );
        assert_eq!(
            parse_connector_type("WA"),
            Some(ConnectorType::from_static("whatsapp"))
        );
    }

    #[test]
    fn parse_connector_type_slack() {
        assert_eq!(
            parse_connector_type("slack"),
            Some(ConnectorType::from_static("slack"))
        );
        assert_eq!(
            parse_connector_type("sl"),
            Some(ConnectorType::from_static("slack"))
        );
    }

    #[test]
    fn parse_connector_type_gmail() {
        assert_eq!(
            parse_connector_type("gmail"),
            Some(ConnectorType::from_static("gmail"))
        );
        assert_eq!(
            parse_connector_type("gm"),
            Some(ConnectorType::from_static("gmail"))
        );
        assert_eq!(
            parse_connector_type("email"),
            Some(ConnectorType::from_static("gmail"))
        );
    }

    #[test]
    fn parse_connector_type_calendar() {
        assert_eq!(
            parse_connector_type("calendar"),
            Some(ConnectorType::from_static("calendar"))
        );
        assert_eq!(
            parse_connector_type("cal"),
            Some(ConnectorType::from_static("calendar"))
        );
        assert_eq!(
            parse_connector_type("ca"),
            Some(ConnectorType::from_static("calendar"))
        );
    }

    #[test]
    fn parse_connector_type_linkedin() {
        assert_eq!(
            parse_connector_type("linkedin"),
            Some(ConnectorType::from_static("linkedin"))
        );
        assert_eq!(
            parse_connector_type("li"),
            Some(ConnectorType::from_static("linkedin"))
        );
        assert_eq!(
            parse_connector_type("LI"),
            Some(ConnectorType::from_static("linkedin"))
        );
    }

    #[test]
    fn parse_connector_type_github() {
        assert_eq!(
            parse_connector_type("github"),
            Some(ConnectorType::from_static("github"))
        );
        assert_eq!(
            parse_connector_type("gh"),
            Some(ConnectorType::from_static("github"))
        );
        assert_eq!(
            parse_connector_type("GH"),
            Some(ConnectorType::from_static("github"))
        );
    }

    #[test]
    fn parse_connector_type_googlenews() {
        assert_eq!(
            parse_connector_type("googlenews"),
            Some(ConnectorType::from_static("googlenews"))
        );
        assert_eq!(
            parse_connector_type("gn"),
            Some(ConnectorType::from_static("googlenews"))
        );
    }

    /// The list of `--connector` values in the documentation is written by hand.
    #[test]
    fn the_command_reference_lists_every_connector() {
        let doc = include_str!("../../../docs/commands.md");
        let row = doc
            .lines()
            .find(|l| l.starts_with("| `--connector <type>`"))
            .expect("the row of --connector");
        for p in crate::connectors::all() {
            assert!(row.contains(&format!("`{}`", p.id)), "{} missing", p.id);
        }
    }

    #[test]
    fn connector_filter_help_lists_all_plugins() {
        let help = connector_filter_help();
        for p in crate::connectors::all() {
            assert!(help.contains(p.id), "help missing plugin id {}", p.id);
        }
    }

    #[test]
    fn parse_connector_type_unknown_returns_none() {
        assert_eq!(parse_connector_type("unknown"), None);
        assert_eq!(parse_connector_type(""), None);
    }

    #[test]
    fn parse_connector_type_telegram() {
        assert_eq!(
            parse_connector_type("telegram"),
            Some(ConnectorType::from_static("telegram"))
        );
        assert_eq!(
            parse_connector_type("tg"),
            Some(ConnectorType::from_static("telegram"))
        );
    }

    #[test]
    fn parse_connector_type_hackernews() {
        assert_eq!(
            parse_connector_type("hackernews"),
            Some(ConnectorType::from_static("hackernews"))
        );
        assert_eq!(
            parse_connector_type("hn"),
            Some(ConnectorType::from_static("hackernews"))
        );
    }

    #[test]
    fn connector_flag_help_is_generated_from_the_registry() {
        use clap::CommandFactory;
        let mut cmd = crate::cli::Cli::command();
        patch_connector_arg_help(&mut cmd);
        let about = cmd.get_about().unwrap().to_string();
        for p in crate::connectors::all() {
            let label = p.menu_label.split(" (").next().unwrap();
            assert!(about.contains(label), "about misses {label}: {about}");
        }
        let help_of = |path: &[&str], id: &str| -> String {
            let mut c = &cmd;
            for name in path {
                c = c.find_subcommand(name).unwrap();
            }
            c.get_arguments()
                .find(|a| a.get_id() == id)
                .and_then(|a| a.get_help())
                .unwrap()
                .to_string()
        };
        for (path, id) in [
            (&["send"][..], "via"),
            (&["inbox"][..], "connector"),
            (&["sync", "start"][..], "connectors"),
            (&["sync", "clear"][..], "connector"),
            (&["archive"][..], "connector"),
        ] {
            let help = help_of(path, id);
            for p in crate::connectors::all() {
                assert!(
                    help.contains(p.id),
                    "{path:?} --{id} misses {}: {help}",
                    p.id
                );
            }
        }
        assert!(help_of(&["archive"], "connector").starts_with("Restrict --before"));
    }

    #[test]
    fn envelope_is_data_plus_null_error() {
        let v = json_wrap(serde_json::json!({"id": "x"}));
        assert_eq!(v, serde_json::json!({"data": {"id": "x"}, "error": null}));
    }

    #[test]
    fn outbound_data_reports_status_and_rfc3339_time() {
        assert_eq!(
            outbound_data("m1", None),
            serde_json::json!({"id": "m1", "status": "sent", "scheduled_at": null})
        );
        assert_eq!(
            outbound_data("q1", Some(1_798_000_000)),
            serde_json::json!({"id": "q1", "status": "scheduled", "scheduled_at": "2026-12-23T04:26:40Z"})
        );
    }

    #[test]
    fn connector_arg_canonicalises_aliases_and_rejects_unknown() {
        assert_eq!(connector_arg("GM").unwrap(), "gmail");
        assert_eq!(connector_arg("hn").unwrap(), "hackernews");
        let err = connector_arg("bogus").unwrap_err();
        assert!(err.contains("Valid connectors"), "{err}");
    }

    #[test]
    fn resolve_connector_filter_none_returns_ok_none() {
        assert_eq!(resolve_connector_filter(None).unwrap(), None);
    }

    #[test]
    fn resolve_connector_filter_valid_connector() {
        assert_eq!(
            resolve_connector_filter(Some("slack")).unwrap(),
            Some("slack".to_string())
        );
        assert_eq!(
            resolve_connector_filter(Some("GM")).unwrap(),
            Some("gmail".to_string())
        );
    }

    #[test]
    fn resolve_connector_filter_unknown_returns_err() {
        let err = resolve_connector_filter(Some("twitter")).unwrap_err();
        assert!(err.to_string().contains("Unknown connector"));
    }

    #[test]
    fn resolve_connector_list_none_returns_ok_none() {
        assert_eq!(resolve_connector_list(None).unwrap(), None);
    }

    #[test]
    fn resolve_connector_list_comma_separated() {
        assert_eq!(
            resolve_connector_list(Some("slack, gmail, wa")).unwrap(),
            Some(vec![
                "slack".to_string(),
                "gmail".to_string(),
                "whatsapp".to_string(),
            ])
        );
    }

    #[test]
    fn resolve_connector_list_empty_parts_skipped() {
        assert_eq!(
            resolve_connector_list(Some("slack,,gmail")).unwrap(),
            Some(vec!["slack".to_string(), "gmail".to_string()])
        );
    }

    #[test]
    fn resolve_connector_list_all_empty_returns_none() {
        assert_eq!(resolve_connector_list(Some(" , ")).unwrap(), None);
    }

    #[test]
    fn resolve_connector_list_unknown_connector_err() {
        let err = resolve_connector_list(Some("slack,unknown")).unwrap_err();
        assert!(err.to_string().contains("Unknown connector"));
    }
}
