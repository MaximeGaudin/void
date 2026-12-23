//! `[runner]` of a hook: where its agent runs.

use serde::{Deserialize, Serialize};

/// A `[runner]` section must name its `type`: a container setting never ends
/// up on the host because that line was forgotten.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Runner {
    /// On this machine, as the user void runs as.
    #[default]
    Host,
    /// In a container that reaches nothing of this machine but void.
    Container(ContainerRunner),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerRunner {
    /// Image holding the agent and, as `void`, the `void-hook-client`.
    pub image: String,
    /// `docker` or `podman`, by name or absolute path. Absent: the first one
    /// found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    /// Hosts the agent may reach over HTTPS: `host`, or `host:port` for
    /// another port than 443. Nothing else is reachable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network: Vec<String>,
    /// Names of the variables of void's environment that the agent gets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
    /// Memory limit, files in `/tmp` included: `512m`, `1g`.
    #[serde(default = "default_memory")]
    pub memory: String,
}

fn default_memory() -> String {
    "1g".to_string()
}

impl ContainerRunner {
    pub fn new(image: impl Into<String>) -> Self {
        Self {
            image: image.into(),
            runtime: None,
            network: Vec::new(),
            env: Vec::new(),
            memory: default_memory(),
        }
    }

    /// `network` as `host:port`.
    pub(crate) fn hosts(&self) -> Vec<String> {
        let with_port = |host: &String| match host.contains(':') {
            true => host.to_ascii_lowercase(),
            false => format!("{}:443", host.to_ascii_lowercase()),
        };
        self.network.iter().map(with_port).collect()
    }

    pub(crate) fn validate(&self, agent: &str) -> Result<(), String> {
        let invalid = |key: &str, value: &str, expected: &str| {
            Err(format!("[runner] {key}: '{value}' is not {expected}"))
        };
        let blank = |c: char| c.is_whitespace() || c.is_control();
        if self.image.is_empty() || self.image.starts_with('-') || self.image.contains(blank) {
            return invalid("image", &self.image, "an image name");
        }
        if let Some(runtime) = &self.runtime {
            let path = std::path::Path::new(runtime);
            let name = path.file_stem().and_then(|n| n.to_str());
            let named = path.is_absolute() || path.components().count() == 1;
            if !named || !matches!(name, Some("docker" | "podman")) {
                return invalid(
                    "runtime",
                    runtime,
                    "docker, podman or an absolute path to one",
                );
            }
        }
        for host in &self.network {
            let (name, port) = host.split_once(':').unwrap_or((host, "443"));
            let label = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-');
            let is_name = !name.is_empty() && !name.starts_with('-') && name.chars().all(label);
            if !is_name || !port.parse::<u16>().is_ok_and(|p| p > 0) {
                return invalid("network", host, "a host name, or host:port");
            }
        }
        for name in &self.env {
            let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
            if name.is_empty() || !name.chars().all(word) || name.starts_with(char::is_numeric) {
                // The value given by mistake is not repeated.
                return Err(
                    "[runner] env: give names of variables, without their value".to_string()
                );
            }
            let upper = name.to_ascii_uppercase();
            if upper.starts_with("VOID_") || upper.ends_with("_PROXY") {
                return invalid("env", name, "allowed: void sets this variable itself");
            }
        }
        let amount = self.memory.strip_suffix(['m', 'g']);
        if !amount.is_some_and(|n| n.parse::<u32>().is_ok_and(|n| n > 0)) {
            return invalid("memory", &self.memory, "a size such as 512m or 1g");
        }
        // Looked up in the image, so nothing to check on this machine.
        if !agent.starts_with('/') && !super::SUPPORTED_AGENTS.contains(&agent) {
            return Err(format!(
                "unsupported hook agent '{agent}' in a container: use one of {} or an absolute \
                 path in the image",
                super::SUPPORTED_AGENTS.join(", ")
            ));
        }
        Ok(())
    }
}

impl Runner {
    pub fn is_host(&self) -> bool {
        *self == Self::Host
    }

    pub fn container(&self) -> Option<&ContainerRunner> {
        match self {
            Self::Container(container) => Some(container),
            Self::Host => None,
        }
    }

    /// Check the settings and that `agent` can run there.
    pub(crate) fn validate(&self, agent: &str) -> Result<(), String> {
        match self {
            Self::Host => super::validate_agent(agent),
            Self::Container(container) => container.validate(agent),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(toml: &str) -> Result<Runner, String> {
        let runner: Runner = toml::from_str(toml).map_err(|e| e.to_string())?;
        runner.validate("claude").map(|()| runner)
    }

    #[test]
    fn a_container_is_never_silently_the_host() {
        for bad in [
            "image = \"x\"",
            "type = \"containr\"\nimage = \"x\"",
            "type = \"container\"",
            "type = \"container\"\nimage = \"x\"\nnetworks = [\"a.com\"]",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        let runner = parse("type = \"container\"\nimage = \"x\"").unwrap();
        assert_eq!(runner, Runner::Container(ContainerRunner::new("x")));
        let toml = toml::to_string(&runner).unwrap();
        assert_eq!(parse(&toml).unwrap(), runner);
        assert!(parse("type = \"host\"").unwrap().is_host());
    }

    #[test]
    fn values_that_would_be_options_or_urls_are_refused() {
        for bad in [
            "image = \"--privileged\"",
            "image = \"a b\"",
            "image = \"x\"\nruntime = \"sh\"",
            "image = \"x\"\nruntime = \"./docker\"",
            "image = \"x\"\nnetwork = [\"https://a.com\"]",
            "image = \"x\"\nnetwork = [\"*.a.com\"]",
            "image = \"x\"\nnetwork = [\"a.com:0\"]",
            "image = \"x\"\nenv = [\"VOID_HOOK_TOKEN\"]",
            "image = \"x\"\nenv = [\"https_proxy\"]",
            "image = \"x\"\nmemory = \"lots\"",
        ] {
            assert!(
                parse(&format!("type = \"container\"\n{bad}")).is_err(),
                "{bad}"
            );
        }
        let error = parse("type = \"container\"\nimage = \"x\"\nenv = [\"KEY=s3cret\"]");
        assert!(!error.unwrap_err().contains("s3cret"));
    }

    #[test]
    fn hosts_get_the_https_port() {
        let mut runner = ContainerRunner::new("x");
        runner.network = vec!["OpenRouter.ai".into(), "a.com:8443".into()];
        assert_eq!(runner.hosts(), ["openrouter.ai:443", "a.com:8443"]);
    }

    #[test]
    fn the_agent_is_a_path_in_the_image() {
        let runner = Runner::Container(ContainerRunner::new("x"));
        assert!(runner.validate("/not/on/this/machine").is_ok());
        assert!(runner.validate("opencode").is_err());
        assert!(runner.validate("./agent").is_err());
    }
}
