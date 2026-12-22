pub fn run() {
    eprintln!("void v{}\n", env!("CARGO_PKG_VERSION"));

    let config_path = crate::context::client_config_path();
    if !config_path.exists() {
        eprintln!("No config found. Run `void setup` to get started.");
        eprintln!("Then add connections and run `void sync` to start syncing.\n");
        eprintln!("Usage: void <command> [options]");
        eprintln!("       void --help for all commands");
        return;
    }

    let cfg = crate::context::config();
    let connections = cfg.connections.len();
    let store_path = crate::context::store_path();
    let mode = crate::context::mode_label();

    let sync_label = if crate::context::is_remote() {
        match crate::context::get().remote_status() {
            Ok(status)
                if status
                    .get("remote_daemon_running")
                    .and_then(|v| v.as_bool())
                    == Some(true) =>
            {
                "running (remote)"
            }
            _ => "stopped (remote)",
        }
    } else if store_path.join("LOCK").exists() {
        "running"
    } else {
        "stopped"
    };

    if connections == 0 && !crate::context::is_remote() {
        eprintln!(
            "No connections configured. Edit {} to add connections.",
            config_path.display()
        );
        return;
    }

    eprintln!("store: {mode} | {connections} connection(s) | sync {sync_label}");

    if let Ok(db) = crate::context::open_db() {
        let convs = db
            .list_conversations(None, None, 10000, true)
            .map(|c| c.len())
            .unwrap_or(0);
        let recent = db
            .recent_messages(None, None, 5, true, true)
            .unwrap_or_default();

        if convs > 0 {
            eprintln!("{convs} conversations\n");
        }

        if !recent.is_empty() {
            eprintln!("Recent messages:");
            for msg in &recent {
                let sender = msg.sender_name.as_deref().unwrap_or(&msg.sender);
                let body = msg.body.as_deref().unwrap_or("(no text)");
                eprintln!("  {sender}: {}", preview(body));
            }
        }
    }

    if !crate::context::is_remote() && !store_path.join("LOCK").exists() {
        eprintln!("\nRun `void sync` to start syncing messages.");
    } else if crate::context::is_remote() {
        eprintln!("\nUse `void remote status` for cache and SSH details.");
    }
}

/// One-line preview of a message body: newlines collapsed, cut at 50
/// characters (not bytes: slicing a `&str` inside a multi-byte character
/// panics).
fn preview(body: &str) -> String {
    let flat: String = body
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if flat.chars().count() > 50 {
        flat.chars().take(47).chain("...".chars()).collect()
    } else {
        flat
    }
}

#[cfg(test)]
mod tests {
    use super::preview;

    #[test]
    fn preview_cuts_on_char_boundaries() {
        let body = "Bonjour je voulais vous dire que le problème été réglé hier soir";
        let p = preview(body);
        assert!(p.ends_with("..."));
        assert_eq!(p.chars().count(), 50);

        let accents = "é".repeat(60);
        let p = preview(&accents);
        assert_eq!(p, format!("{}...", "é".repeat(47)));
    }

    #[test]
    fn preview_keeps_short_bodies_and_flattens_newlines() {
        assert_eq!(preview("hi"), "hi");
        assert_eq!(preview("line one\nline two"), "line one line two");
    }
}
