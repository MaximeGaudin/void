use reqwest::Client;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;
use void_core::http::{self, RetryPolicy};

const RSS_BASE: &str = "https://news.google.com/rss/search";
/// Google News' RSS endpoint returns an empty body for non-browser clients,
/// so we present a desktop browser User-Agent (same trick as the skill script).
const USER_AGENT: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) \
     Chrome/120.0.0.0 Safari/537.36";

#[derive(Debug, Clone, Deserialize)]
pub struct RssFeed {
    pub channel: Channel,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Channel {
    #[serde(default, rename = "item")]
    pub items: Vec<RssItem>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RssItem {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub link: Option<String>,
    #[serde(default)]
    pub guid: Option<Guid>,
    #[serde(default, rename = "pubDate")]
    pub pub_date: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub source: Option<Source>,
}

/// `<guid isPermaLink="false">CBMi...</guid>` — text content carries the stable ID.
#[derive(Debug, Clone, Deserialize)]
pub struct Guid {
    #[serde(rename = "$text", default)]
    pub value: String,
}

/// `<source url="https://...">Le Monde</source>` — attribute + text.
#[derive(Debug, Clone, Deserialize)]
pub struct Source {
    #[serde(rename = "@url", default)]
    pub url: Option<String>,
    #[serde(rename = "$text", default)]
    pub name: String,
}

impl RssItem {
    /// Stable identifier for an article: the RSS `guid`, falling back to the link.
    pub fn stable_id(&self) -> Option<&str> {
        self.guid
            .as_ref()
            .map(|g| g.value.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| self.link.as_deref().filter(|s| !s.is_empty()))
    }

    pub fn source_name(&self) -> Option<&str> {
        self.source
            .as_ref()
            .map(|s| s.name.as_str())
            .filter(|s| !s.is_empty())
    }
}

/// Sanitize an article's stable id into a key safe for use in DB ids
/// (`{connection_id}-{gid}` / `googlenews_{connection_id}_{gid}`).
pub fn sanitize_id(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

/// Key of an article in DB ids: [`sanitize_id`] of its stable id, plus a
/// hash of the original when sanitizing changed it. Two guids differing only
/// in `-` versus `_` (both in Google's base64url alphabet) used to share one
/// key, and the second article was dropped as "already stored".
pub fn article_key(raw: &str) -> String {
    let clean = sanitize_id(raw);
    if clean == raw {
        return clean;
    }
    // FNV-1a: stable across Rust releases, unlike `DefaultHasher`.
    let hash = raw.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    format!("{clean}_{hash:016x}")
}

/// Strip HTML tags from an RSS description snippet and decode the common
/// entities. A `<` not followed by a letter, `/` or `!` is text ("a < b"),
/// not a tag: it used to swallow the rest of the snippet.
pub fn strip_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_tag = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '<' if !in_tag
                && chars
                    .peek()
                    .is_some_and(|n| n.is_ascii_alphabetic() || *n == '/' || *n == '!') =>
            {
                in_tag = true
            }
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    decode_entities(&out)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Decode the HTML entities RSS snippets carry (`&nbsp;`, `&amp;`, numeric).
fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        let decoded = after.find(';').filter(|&end| end <= 10).and_then(|end| {
            let name = &after[1..end];
            let ch = match name {
                "nbsp" => Some(' '),
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ => name
                    .strip_prefix("#x")
                    .or_else(|| name.strip_prefix("#X"))
                    .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                    .or_else(|| name.strip_prefix('#').and_then(|d| d.parse().ok()))
                    .and_then(char::from_u32),
            };
            ch.map(|c| (c, end))
        });
        match decoded {
            Some((c, end)) => {
                out.push(c);
                rest = &after[end + 1..];
            }
            None => {
                out.push('&');
                rest = &after[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

pub struct GoogleNewsClient {
    http: Client,
    base_url: String,
    retry: RetryPolicy,
    cancel: CancellationToken,
}

impl Default for GoogleNewsClient {
    fn default() -> Self {
        Self::new()
    }
}

impl GoogleNewsClient {
    pub fn new() -> Self {
        Self::with_base_url(RSS_BASE)
    }

    /// Override the RSS base URL (used by tests to point at a mock server).
    ///
    /// The client has a connect and a request timeout and retries transient
    /// failures (`void_core::http`).
    pub fn with_base_url(base_url: impl Into<String>) -> Self {
        Self {
            http: http::client_builder()
                .user_agent(USER_AGENT)
                .build()
                .expect("HTTP client (TLS backend) initialises"),
            base_url: base_url.into(),
            retry: RetryPolicy::default(),
            cancel: CancellationToken::new(),
        }
    }

    /// Replace the retry policy (tests use a fast one).
    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// Build a Google News RSS search URL for a single keyword.
    pub fn build_url(&self, keyword: &str, when: &str, language: &str, country: &str) -> String {
        let query = if when.is_empty() {
            keyword.to_string()
        } else {
            format!("{keyword} when:{when}")
        };
        let ceid_raw = format!("{country}:{language}");
        let q = urlencoding::encode(&query);
        let hl = urlencoding::encode(language);
        let gl = urlencoding::encode(country);
        let ceid = urlencoding::encode(&ceid_raw);
        format!("{}?q={q}&hl={hl}&gl={gl}&ceid={ceid}", self.base_url)
    }

    /// Fetch and parse the RSS feed for a single keyword search.
    pub async fn search(
        &self,
        keyword: &str,
        when: &str,
        language: &str,
        country: &str,
    ) -> anyhow::Result<Vec<RssItem>> {
        let url = self.build_url(keyword, when, language, country);
        let resp = http::send_with_retry(self.http.get(&url), &self.retry, &self.cancel).await?;
        let body = http::ensure_success(resp).await?.text().await?;
        let feed: RssFeed = quick_xml::de::from_str(&body)?;
        Ok(feed.channel.items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_url_without_when() {
        let client = GoogleNewsClient::new();
        let url = client.build_url("rust lang", "", "fr", "FR");
        assert!(url.contains("q=rust%20lang"));
        assert!(url.contains("hl=fr"));
        assert!(url.contains("gl=FR"));
        assert!(url.contains("ceid=FR%3Afr"));
        assert!(!url.contains("when%3A"));
    }

    #[test]
    fn build_url_with_when_appends_operator() {
        let client = GoogleNewsClient::new();
        let url = client.build_url("ai", "7d", "en", "US");
        assert!(url.contains("q=ai%20when%3A7d"));
    }

    #[test]
    fn strip_html_removes_tags_and_collapses_whitespace() {
        let s = strip_html("<a href=\"x\">Hello</a>   <b>world</b>");
        assert_eq!(s, "Hello world");
    }

    #[test]
    fn strip_html_decodes_entities_and_keeps_a_lone_less_than() {
        assert_eq!(
            strip_html(
                "<a href=\"x\">Title</a>&nbsp;&nbsp;<font color=\"#6f6f6f\">Le Monde</font>"
            ),
            "Title Le Monde"
        );
        assert_eq!(
            strip_html("a < b and c &amp; d &#233;"),
            "a < b and c & d é"
        );
        assert_eq!(strip_html("AT&T rocks"), "AT&T rocks");
    }

    #[test]
    fn article_keys_do_not_collide() {
        assert_eq!(article_key("CBMiabc"), "CBMiabc");
        let dash = article_key("CBMi-ab");
        let under = article_key("CBMi_ab");
        assert_ne!(dash, under);
        assert!(dash.starts_with("CBMi_ab_"));
    }

    #[test]
    fn sanitize_id_replaces_non_alnum() {
        assert_eq!(sanitize_id("CBMi-aB/c=="), "CBMi_aB_c__");
    }

    #[test]
    fn deserialize_realistic_rss() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0">
          <channel>
            <title>"ai" - Google News</title>
            <item>
              <title>Big AI breakthrough - Le Monde</title>
              <link>https://news.google.com/rss/articles/ABC123</link>
              <guid isPermaLink="false">CBMiQWh0dHBz</guid>
              <pubDate>Mon, 09 Jun 2025 12:00:00 GMT</pubDate>
              <description>&lt;a href="x"&gt;Big AI breakthrough&lt;/a&gt;</description>
              <source url="https://www.lemonde.fr">Le Monde</source>
            </item>
          </channel>
        </rss>"#;
        let feed: RssFeed = quick_xml::de::from_str(xml).unwrap();
        assert_eq!(feed.channel.items.len(), 1);
        let item = &feed.channel.items[0];
        assert_eq!(
            item.title.as_deref(),
            Some("Big AI breakthrough - Le Monde")
        );
        assert_eq!(item.stable_id(), Some("CBMiQWh0dHBz"));
        assert_eq!(item.source_name(), Some("Le Monde"));
        assert_eq!(
            item.source.as_ref().unwrap().url.as_deref(),
            Some("https://www.lemonde.fr")
        );
    }

    #[test]
    fn deserialize_empty_channel() {
        let xml = r#"<rss version="2.0"><channel><title>x</title></channel></rss>"#;
        let feed: RssFeed = quick_xml::de::from_str(xml).unwrap();
        assert!(feed.channel.items.is_empty());
    }

    #[test]
    fn stable_id_falls_back_to_link() {
        let item = RssItem {
            link: Some("https://example.com/a".to_string()),
            ..Default::default()
        };
        assert_eq!(item.stable_id(), Some("https://example.com/a"));
    }
}
