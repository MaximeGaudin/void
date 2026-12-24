//! The browser session requests are made with: cookies and browser headers.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::LinkedInError;

const CHROME_VERSION: &str = "141";
const SERVICE_VERSION: &str = "1.13.40953";
const DEFAULT_PAGE_INSTANCE: &str =
    "urn:li:page:messaging_thread;5accf988-7540-4d0a-8a28-a0732bf6de20";

/// Headers copied from the browser's request, so that the cookies are used
/// with the same browser identity they were issued to.
const BROWSER_HEADERS: &[&str] = &[
    "user-agent",
    "accept-language",
    "sec-ch-ua",
    "sec-ch-ua-mobile",
    "sec-ch-ua-platform",
    "sec-ch-prefers-color-scheme",
    "x-li-track",
    "x-li-page-instance",
];

/// Cookies without which there is no session.
const SESSION_COOKIES: &[&str] = &["li_at", "JSESSIONID"];

/// Secrets: `Debug` is deliberately not derived.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    cookies: BTreeMap<String, String>,
    headers: BTreeMap<String, String>,
    /// Own member id, needed to send; known once LinkedIn accepted the session.
    #[serde(default)]
    pub(super) member_id: Option<String>,
}

impl Session {
    /// Read `path`: a request copied from the browser with "Copy as cURL
    /// (bash)", or a bare `Cookie` header.
    ///
    /// Cookies LinkedIn renewed since are kept next to it (see
    /// [`Session::save_renewed`]) and win until `path` is edited again.
    pub fn load(path: &Path) -> Result<Self, LinkedInError> {
        let renewed = renewed_path(path);
        if let (Ok(source), Ok(saved)) = (modified(path), modified(&renewed)) {
            if saved >= source {
                let parsed = std::fs::read_to_string(&renewed)
                    .ok()
                    .and_then(|text| serde_json::from_str::<Self>(&text).ok());
                if let Some(session) = parsed {
                    return session.checked();
                }
            }
        }
        let text = std::fs::read_to_string(path).map_err(|e| {
            LinkedInError::Auth(format!("cannot read cookies file {}: {e}", path.display()))
        })?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Self, LinkedInError> {
        let text = text.trim();
        // As written by `save`.
        if text.starts_with('{') {
            return serde_json::from_str::<Self>(text)
                .map_err(|_| LinkedInError::Auth("unreadable cookies file".into()))?
                .checked();
        }
        let mut cookie_header = None;
        let mut headers = default_headers();
        if text.starts_with("curl") {
            let args = shell_words(text);
            let mut args = args.iter();
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "-b" | "--cookie" => cookie_header = args.next().cloned(),
                    "-H" | "--header" => {
                        let Some((name, value)) = args.next().and_then(|h| h.split_once(':'))
                        else {
                            continue;
                        };
                        let name = name.trim().to_ascii_lowercase();
                        let value = value.trim().to_string();
                        if name == "cookie" {
                            cookie_header = Some(value);
                        } else if BROWSER_HEADERS.contains(&name.as_str()) {
                            headers.insert(name, value);
                        }
                    }
                    _ => {}
                }
            }
            // Some accounts are served another front-end, whose identity the
            // messaging API does not accept.
            let is_voyager = headers
                .get("x-li-track")
                .and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok())
                .is_some_and(|t| t["mpName"] == "voyager-web");
            if !is_voyager {
                headers.insert("x-li-track".into(), default_track());
                headers.insert("x-li-page-instance".into(), DEFAULT_PAGE_INSTANCE.into());
            }
        } else {
            let bare = match text.split_once(':') {
                Some((name, value)) if name.eq_ignore_ascii_case("cookie") => value,
                _ => text,
            };
            cookie_header = Some(bare.to_string());
        }
        let cookies = cookie_header
            .unwrap_or_default()
            .split(';')
            .filter_map(|pair| pair.trim().split_once('='))
            .map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
            .collect();
        Self {
            cookies,
            headers,
            member_id: None,
        }
        .checked()
    }

    /// The member whose session is, or was, kept at `path`, if void knows.
    pub(super) fn known_member(path: &Path) -> Option<String> {
        [path.to_path_buf(), renewed_path(path)]
            .iter()
            .filter_map(|file| std::fs::read_to_string(file).ok())
            .filter_map(|text| Self::parse(&text).ok())
            .find_map(|session| session.member_id)
    }

    fn checked(self) -> Result<Self, LinkedInError> {
        for name in SESSION_COOKIES {
            if self.cookies.get(*name).is_none_or(|v| v.is_empty()) {
                return Err(LinkedInError::Auth(format!(
                    "no {name} cookie: copy a linkedin.com request with \"Copy as cURL\" \
                     while logged in"
                )));
            }
        }
        Ok(self)
    }

    pub(super) fn cookie_header(&self) -> String {
        self.cookies
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// The CSRF token is the `JSESSIONID` cookie without its quotes.
    pub(super) fn csrf_token(&self) -> &str {
        self.cookies
            .get("JSESSIONID")
            .map(|v| v.trim_matches('"'))
            .unwrap_or_default()
    }

    pub(super) fn headers(&self) -> impl Iterator<Item = (&str, &str)> {
        self.headers.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// Apply the `Set-Cookie` headers of a response. Returns whether a cookie
    /// changed, or an error when LinkedIn ended the session; the cookies are
    /// then left as they were.
    pub(super) fn apply_set_cookies<'a>(
        &mut self,
        set_cookies: impl Iterator<Item = &'a str>,
    ) -> Result<bool, LinkedInError> {
        let mut next = self.cookies.clone();
        for line in set_cookies {
            let mut parts = line.split(';');
            let Some((name, value)) = parts.next().and_then(|p| p.split_once('=')) else {
                continue;
            };
            let (name, value) = (name.trim(), value.trim());
            let expired = parts.any(|attribute| {
                let (key, val) = attribute.split_once('=').unwrap_or((attribute, ""));
                let (key, val) = (key.trim(), val.trim());
                (key.eq_ignore_ascii_case("max-age") && val.parse::<i64>().is_ok_and(|s| s <= 0))
                    || (key.eq_ignore_ascii_case("expires") && val.contains("1970"))
            });
            if expired || value.is_empty() || value.trim_matches('"') == "delete me" {
                if SESSION_COOKIES.contains(&name) {
                    return Err(LinkedInError::Auth(
                        "LinkedIn ended the session: copy fresh cookies from the browser".into(),
                    ));
                }
                next.remove(name);
            } else {
                next.insert(name.to_string(), value.to_string());
            }
        }
        let changed = next != self.cookies;
        self.cookies = next;
        Ok(changed)
    }

    /// Write the cookies file, readable by the owner only. Only the cookies
    /// and the browser's identity are kept of the copied request.
    pub(super) fn save(&self, path: &Path) -> std::io::Result<()> {
        self.write(path)?;
        match std::fs::remove_file(renewed_path(path)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Keep renewed cookies next to the cookies file.
    pub(super) fn save_renewed(&self, path: &Path) -> std::io::Result<()> {
        self.write(&renewed_path(path))
    }

    fn write(&self, target: &Path) -> std::io::Result<()> {
        use std::io::Write;
        let tmp = target.with_extension("tmp");
        let _ = std::fs::remove_file(&tmp);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(&serde_json::to_vec(self)?)?;
        drop(file);
        std::fs::rename(tmp, target)
    }
}

/// Whether `text` is a whole copied request, to stop reading a paste.
pub fn is_complete_request(text: &str) -> bool {
    !text.trim_end().ends_with('\\') && Session::parse(text).is_ok()
}

fn renewed_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".renewed.json");
    PathBuf::from(name)
}

/// When the files of a session were last written.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Stamp {
    source: Option<std::time::SystemTime>,
    renewed: Option<std::time::SystemTime>,
}

impl Stamp {
    pub(super) fn of(path: &Path) -> Self {
        Self {
            source: modified(path).ok(),
            renewed: modified(&renewed_path(path)).ok(),
        }
    }

    /// Whether only renewed cookies changed, if anything did.
    pub(super) fn is_same_login(&self, other: &Self) -> bool {
        self.source == other.source
    }
}

fn modified(path: &Path) -> std::io::Result<std::time::SystemTime> {
    std::fs::metadata(path)?.modified()
}

fn default_track() -> String {
    serde_json::json!({
        "clientVersion": SERVICE_VERSION,
        "mpVersion": SERVICE_VERSION,
        "osName": "web",
        "deviceFormFactor": "DESKTOP",
        "mpName": "voyager-web",
        "displayDensity": 2,
        "displayWidth": 2880,
        "displayHeight": 1800,
    })
    .to_string()
}

fn default_headers() -> BTreeMap<String, String> {
    let v = CHROME_VERSION;
    [
        (
            "user-agent",
            format!(
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) \
                 Chrome/{v}.0.0.0 Safari/537.36"
            ),
        ),
        (
            "sec-ch-ua",
            format!(
                "\"Chromium\";v=\"{v}\", \"Google Chrome\";v=\"{v}\", \"Not-A.Brand\";v=\"99\""
            ),
        ),
        ("sec-ch-ua-platform", "\"Linux\"".into()),
        ("sec-ch-ua-mobile", "?0".into()),
        ("sec-ch-prefers-color-scheme", "light".into()),
        ("accept-language", "en-US,en;q=0.9".into()),
        ("x-li-track", default_track()),
        ("x-li-page-instance", DEFAULT_PAGE_INSTANCE.into()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

/// Split a bash command into words: the subset "Copy as cURL (bash)" emits
/// (`'…'`, `"…"`, `$'…'`, backslash escapes and line continuations).
fn shell_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            '\\' => match chars.next() {
                Some('\n') | None => {}
                Some('\r') => {
                    chars.next_if_eq(&'\n');
                }
                Some(c) => {
                    word.push(c);
                    in_word = true;
                }
            },
            '\'' => {
                in_word = true;
                word.extend(chars.by_ref().take_while(|c| *c != '\''));
            }
            '"' => {
                in_word = true;
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => match chars.next() {
                            Some(c @ ('"' | '\\' | '$' | '`')) => word.push(c),
                            Some(c) => word.extend(['\\', c]),
                            None => {}
                        },
                        c => word.push(c),
                    }
                }
            }
            '$' if chars.peek() == Some(&'\'') => {
                chars.next();
                in_word = true;
                while let Some(c) = chars.next() {
                    match c {
                        '\'' => break,
                        '\\' => match chars.next() {
                            Some('n') => word.push('\n'),
                            Some('r') => word.push('\r'),
                            Some('t') => word.push('\t'),
                            Some('u') => {
                                let hex: String = chars.by_ref().take(4).collect();
                                word.extend(
                                    u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32),
                                );
                            }
                            Some(c) => word.push(c),
                            None => {}
                        },
                        c => word.push(c),
                    }
                }
            }
            c => {
                word.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(word);
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    const CURL: &str = r#"curl 'https://www.linkedin.com/voyager/api/graphql?x=1' \
  -H 'accept: application/graphql' \
  -b 'li_at=AQED=x; JSESSIONID="ajax:123"; lang=v=2&lang=fr' \
  -H 'user-agent: Test Browser' \
  -H $'x-li-track: {"mpName":"voyager-web","mpVersion":"9.9\u0021"}'"#;

    #[test]
    fn reads_a_request_copied_as_curl() {
        let s = Session::parse(CURL).ok().unwrap();
        assert_eq!(s.csrf_token(), "ajax:123");
        assert_eq!(s.cookies["li_at"], "AQED=x");
        assert_eq!(s.cookies["lang"], "v=2&lang=fr");
        // Sent back with its quotes, as the browser does.
        assert!(s.cookie_header().contains("JSESSIONID=\"ajax:123\""));
        assert_eq!(s.headers["user-agent"], "Test Browser");
        assert!(s.headers["x-li-track"].contains("9.9!"));
        assert!(!s.headers.contains_key("accept"));
    }

    #[test]
    fn another_front_end_gets_the_default_identity() {
        let s = Session::parse(&CURL.replace("voyager-web", "flagship-web"))
            .ok()
            .unwrap();
        assert!(s.headers["x-li-track"].contains("voyager-web"));
    }

    #[test]
    fn reads_a_bare_cookie_header() {
        for text in ["li_at=a; JSESSIONID=b", "Cookie: li_at=a; JSESSIONID=b\n"] {
            let s = Session::parse(text).ok().unwrap();
            assert_eq!(s.cookies["li_at"], "a");
        }
    }

    #[test]
    fn a_paste_is_complete_at_its_last_line_only() {
        let lines: Vec<_> = CURL.lines().collect();
        for end in 1..lines.len() {
            assert!(!is_complete_request(&lines[..end].join("\n")), "{end}");
        }
        assert!(is_complete_request(&format!("{CURL}\n")));
    }

    #[test]
    fn a_saved_session_reads_back_and_drops_older_renewed_cookies() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cookies");
        let s = Session::parse(CURL).ok().unwrap();
        s.save_renewed(&path).unwrap();
        s.save(&path).unwrap();
        assert!(!renewed_path(&path).exists());
        assert!(Session::load(&path).ok().unwrap() == s);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("voyager/api"), "the request is not kept");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn a_missing_session_cookie_is_an_auth_error() {
        for text in ["", "li_at=a", "curl 'https://www.linkedin.com'"] {
            assert!(matches!(Session::parse(text), Err(LinkedInError::Auth(_))));
        }
    }

    #[test]
    fn set_cookies_update_or_end_the_session() {
        let mut s = Session::parse("li_at=a; JSESSIONID=b; lidc=old")
            .ok()
            .unwrap();
        assert!(!s
            .apply_set_cookies(["lidc=old; Path=/"].into_iter())
            .unwrap());
        assert!(s
            .apply_set_cookies(["lidc=new; Path=/"].into_iter())
            .unwrap());
        assert_eq!(s.cookies["lidc"], "new");
        let ended = "li_at=\"delete me\"; Expires=Thu, 01 Jan 1970 00:00:00 GMT";
        assert!(s.apply_set_cookies([ended].into_iter()).is_err());
        assert_eq!(s.cookies["li_at"], "a");
    }

    #[test]
    fn renewed_cookies_win_until_the_file_is_edited() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cookies.txt");
        std::fs::write(&path, "li_at=a; JSESSIONID=b").unwrap();
        let mut s = Session::load(&path).ok().unwrap();
        s.apply_set_cookies(["li_at=renewed"].into_iter()).unwrap();
        s.save_renewed(&path).unwrap();
        assert_eq!(
            Session::load(&path).ok().unwrap().cookies["li_at"],
            "renewed"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(renewed_path(&path))
                .unwrap()
                .permissions();
            assert_eq!(mode.mode() & 0o777, 0o600);
        }

        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))
            .unwrap();
        assert_eq!(Session::load(&path).ok().unwrap().cookies["li_at"], "a");
    }
}
