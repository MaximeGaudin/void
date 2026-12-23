use url::{Host, Url};

pub const DEFAULT_SERVER: &str = "https://ntfy.sh";

/// ntfy priority, sent as a number (1 to 5) in the JSON API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    Min = 1,
    Low,
    Default,
    High,
    Urgent,
}

impl Priority {
    pub const NAMES: [&'static str; 5] = ["min", "low", "default", "high", "urgent"];

    pub fn parse(name: &str) -> anyhow::Result<Self> {
        Ok(match name {
            "min" => Self::Min,
            "low" => Self::Low,
            "default" => Self::Default,
            "high" => Self::High,
            "urgent" => Self::Urgent,
            _ => anyhow::bail!(
                "unknown ntfy priority \"{name}\": use one of {}",
                Self::NAMES.join(", ")
            ),
        })
    }
}

/// Check a topic name (`[-_A-Za-z0-9]{1,64}`, as the server does). The error
/// does not repeat the topic: it is a secret on a public server.
pub fn validate_topic(topic: &str) -> anyhow::Result<&str> {
    let valid = (1..=64).contains(&topic.len())
        && topic
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !valid {
        anyhow::bail!(
            "invalid ntfy topic: use a single topic of 1 to 64 letters, digits, `-` or `_`"
        );
    }
    Ok(topic)
}

/// Check the server address: HTTPS, or HTTP to this machine or when
/// `allow_http` is set. ntfy is always served at the root of its host.
pub fn validate_server(server: &str, allow_http: bool) -> anyhow::Result<Url> {
    let url = Url::parse(server.trim())
        .map_err(|e| anyhow::anyhow!("invalid ntfy server address: {e}"))?;
    // Not repeated in the errors: the address may hold a password or a topic.
    if !url.username().is_empty() || url.password().is_some() {
        anyhow::bail!("the ntfy server address must not hold credentials: use `token`");
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        anyhow::bail!("the ntfy server address must have no path: put the topic in `topic`");
    }
    let loopback = match url.host() {
        Some(Host::Domain(name)) => name == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    match url.scheme() {
        "https" => {}
        "http" if loopback || allow_http => {}
        "http" => anyhow::bail!(
            "the ntfy server must use https: the topic and the token would travel in clear text. \
             For a server on your own network, set `allow_http = true`"
        ),
        _ => anyhow::bail!("the ntfy server address must start with https://"),
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topics_are_checked_without_being_repeated() {
        assert!(validate_topic("My_alerts-1").is_ok());
        assert!(validate_topic(&"a".repeat(64)).is_ok());
        for bad in ["", "a,b", "a/b", "a b", "é", "#a", &"a".repeat(65)] {
            assert!(validate_topic(bad).is_err(), "{bad}");
        }
        let err = validate_topic("secret,other").unwrap_err().to_string();
        assert!(!err.contains("secret"), "{err}");
    }

    #[test]
    fn http_only_to_this_machine_or_when_allowed() {
        for ok in [
            "https://ntfy.sh",
            "https://ntfy.example.com:8443/",
            "http://localhost:2586",
            "http://127.0.0.1",
            "http://[::1]:80",
        ] {
            assert!(validate_server(ok, false).is_ok(), "{ok}");
        }
        for bad in [
            "http://ntfy.sh",
            "http://192.168.1.2",
            "http://localhost.example.com",
            "ftp://localhost",
            "ntfy.sh",
        ] {
            assert!(validate_server(bad, false).is_err(), "{bad}");
        }
        assert!(validate_server("http://192.168.1.2", true).is_ok());
        assert!(validate_server("ftp://192.168.1.2", true).is_err());
    }

    #[test]
    fn server_with_a_topic_or_a_password_is_refused_without_being_repeated() {
        for bad in ["https://ntfy.sh/s3cret", "https://me:s3cret@ntfy.sh"] {
            let err = validate_server(bad, true).unwrap_err().to_string();
            assert!(!err.contains("s3cret"), "{err}");
        }
    }
}
