//! Names and pictures from the macOS Contacts app.
//!
//! `chat.db` only knows a person by handle (a phone number or an email
//! address). The names live in the Contacts databases, one per account under
//! `~/Library/Application Support/AddressBook`, which Full Disk Access, already
//! needed for `chat.db`, also covers. They are opened read-only. Contacts that
//! cannot be read are not an error: messages then show the handle, as before.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

const DB_FILE: &str = "AddressBook-v22.abcddb";
/// A number shorter than this (short codes) only matches when it is identical.
const MIN_NATIONAL_LEN: usize = 8;

/// Where macOS keeps the Contacts databases.
pub(super) fn default_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join("Library/Application Support/AddressBook"))
}

/// A contact's thumbnail (JPEG or PNG).
pub(super) type Picture = Arc<[u8]>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Card {
    name: String,
    picture: Option<Picture>,
}

/// Contact names and pictures by phone number and email address.
#[derive(Debug, Default)]
pub(super) struct Contacts {
    /// All digits of the number, country code included when it is known.
    by_number: HashMap<String, Card>,
    /// Digits without the leading 0, for numbers saved without a country
    /// code (`06 12 34 56 78`).
    by_national: HashMap<String, Card>,
    by_email: HashMap<String, Card>,
}

impl Contacts {
    /// The contact name for a Messages handle.
    pub(super) fn name(&self, handle: &str) -> Option<&str> {
        self.card(handle).map(|c| c.name.as_str())
    }

    /// The contact's picture for a Messages handle.
    pub(super) fn picture(&self, handle: &str) -> Option<&Picture> {
        self.card(handle)?.picture.as_ref()
    }

    fn card(&self, handle: &str) -> Option<&Card> {
        let handle = handle.trim();
        if handle.contains('@') {
            return self.by_email.get(&handle.to_lowercase());
        }
        let number = Number::parse(handle)?;
        if let Some(card) = self.by_number.get(&number.digits) {
            return Some(card);
        }
        // Only a handle with its country code can be compared to a number
        // saved without one.
        if !number.international {
            return None;
        }
        let national = number.digits.get(country_code_len(&number.digits)..)?;
        self.by_national.get(national)
    }

    /// Replace each handle of a comma-separated list by its contact name.
    pub(super) fn name_list(&self, handles: &str) -> String {
        handles
            .split(',')
            .map(str::trim)
            .map(|h| self.name(h).unwrap_or(h))
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub(super) fn add_phone(&mut self, phone: &str, name: &str, picture: Option<Picture>) {
        let Some(number) = Number::parse(phone) else {
            return;
        };
        if !number.international {
            let national = number.digits.trim_start_matches('0');
            if national.len() >= MIN_NATIONAL_LEN {
                insert(
                    &mut self.by_national,
                    national.to_string(),
                    name,
                    picture.clone(),
                );
            }
        }
        insert(&mut self.by_number, number.digits, name, picture);
    }

    pub(super) fn add_email(&mut self, email: &str, name: &str, picture: Option<Picture>) {
        insert(
            &mut self.by_email,
            email.trim().to_lowercase(),
            name,
            picture,
        );
    }

    fn len(&self) -> usize {
        self.by_number.len() + self.by_email.len()
    }

    fn load(&mut self, path: &Path) -> rusqlite::Result<()> {
        let conn = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        // A picture that cannot be read must not cost the names.
        let pictures = pictures(&conn, path).unwrap_or_else(|e| {
            tracing::debug!(error = %e, "cannot read Contacts pictures");
            HashMap::new()
        });
        for (table, column, add) in [
            (
                "ZABCDPHONENUMBER",
                "ZFULLNUMBER",
                Self::add_phone as fn(&mut Self, &str, &str, Option<Picture>),
            ),
            ("ZABCDEMAILADDRESS", "ZADDRESS", Self::add_email),
        ] {
            let mut stmt = conn.prepare(&format!(
                "SELECT v.{column}, r.ZFIRSTNAME, r.ZLASTNAME, r.ZNICKNAME, r.ZORGANIZATION, r.Z_PK
                 FROM {table} v JOIN ZABCDRECORD r ON r.Z_PK = v.ZOWNER
                 WHERE v.{column} IS NOT NULL ORDER BY v.Z_PK"
            ))?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let value: String = row.get(0)?;
                let part = |i| -> rusqlite::Result<Option<String>> {
                    let text: Option<String> = row.get(i)?;
                    Ok(text.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()))
                };
                let full = [part(1)?, part(2)?]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" ");
                let name = Some(full)
                    .filter(|n| !n.is_empty())
                    .or(part(3)?)
                    .or(part(4)?);
                if let Some(name) = name {
                    let picture = pictures.get(&row.get::<_, i64>(5)?).cloned();
                    add(self, &value, &name, picture);
                }
            }
        }
        Ok(())
    }
}

/// Thumbnails by contact record. Core Data prefixes the image with 1 when it
/// is stored in the row, or stores 2 and the name of a file kept next to the
/// database.
fn pictures(conn: &rusqlite::Connection, path: &Path) -> rusqlite::Result<HashMap<i64, Picture>> {
    let external = path.with_file_name(".AddressBook-v22_SUPPORT/_EXTERNAL_DATA");
    let mut stmt = conn.prepare(
        "SELECT Z_PK, ZTHUMBNAILIMAGEDATA FROM ZABCDRECORD WHERE ZTHUMBNAILIMAGEDATA IS NOT NULL",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))?;
    let mut found = HashMap::new();
    for row in rows {
        let (id, data) = row?;
        let picture = match data.split_first() {
            Some((1, image)) => Some(image.to_vec()),
            Some((2, name)) => {
                external_file_name(name).and_then(|name| std::fs::read(external.join(name)).ok())
            }
            _ => None,
        };
        if let Some(picture) = picture.filter(|p| !p.is_empty()) {
            found.insert(id, picture.into());
        }
    }
    Ok(found)
}

/// The UUID naming an external image, checked to be nothing but a file name.
fn external_file_name(raw: &[u8]) -> Option<&str> {
    let name = std::str::from_utf8(raw).ok()?.trim_end_matches('\0');
    let valid = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    valid.then_some(name)
}

/// Two contacts can share a number (a landline, the same person in two
/// accounts). Keep the longer form of one name, and show both people, without
/// a picture, rather than pick one.
fn insert(map: &mut HashMap<String, Card>, key: String, name: &str, picture: Option<Picture>) {
    let Some(known) = map.get_mut(&key) else {
        let name = name.to_string();
        map.insert(key, Card { name, picture });
        return;
    };
    if name.contains(known.name.as_str()) {
        known.name = name.to_string();
    } else if !known.name.contains(name) {
        known.name = format!("{} / {name}", known.name);
        known.picture = None;
        return;
    }
    if known.picture.is_none() {
        known.picture = picture;
    }
}

struct Number {
    digits: String,
    /// Written with its country code (`+33…` or `0033…`).
    international: bool,
}

impl Number {
    /// `None` when `raw` is not a phone number (an email, a sender name).
    fn parse(raw: &str) -> Option<Self> {
        let raw = raw.replace("(0)", "");
        if raw.chars().any(char::is_alphabetic) {
            return None;
        }
        let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
        if digits.is_empty() {
            return None;
        }
        let (digits, international) = match digits.strip_prefix("00") {
            _ if raw.trim_start().starts_with('+') => (digits, true),
            Some(rest) => (rest.to_string(), true),
            None => (digits, false),
        };
        Some(Self {
            digits,
            international,
        })
    }
}

/// Length of the country code that starts an international number (ITU E.164).
fn country_code_len(digits: &str) -> usize {
    let two = digits.get(..2).and_then(|d| d.parse::<u32>().ok());
    match (digits.as_bytes().first(), two) {
        (Some(b'1' | b'7'), _) => 1,
        (
            _,
            Some(
                20
                | 27
                | 30..=34
                | 36
                | 39..=41
                | 43..=49
                | 51..=58
                | 60..=66
                | 81
                | 82
                | 84
                | 86
                | 90..=95
                | 98,
            ),
        ) => 2,
        _ => 3,
    }
}

type Signature = Vec<(PathBuf, u64, Option<SystemTime>)>;

/// The contacts, read again when a Contacts database changes.
#[derive(Debug, Default)]
pub(super) struct ContactBook {
    dir: Option<PathBuf>,
    signature: Signature,
    pub(super) contacts: std::sync::Arc<Contacts>,
}

impl ContactBook {
    pub(super) fn new(dir: Option<PathBuf>) -> Self {
        Self {
            dir,
            ..Self::default()
        }
    }

    /// Reload if a database changed since the last call. Returns whether the
    /// contacts were reloaded.
    pub(super) fn refresh(&mut self) -> bool {
        let Some(dir) = &self.dir else {
            return false;
        };
        let databases = databases(dir);
        let signature = signature(&databases);
        if signature == self.signature {
            return false;
        }
        let mut contacts = Contacts::default();
        for path in &databases {
            if let Err(e) = contacts.load(path) {
                tracing::warn!(path = %path.display(), error = %e, "cannot read Contacts, some iMessage senders keep their phone number");
            }
        }
        tracing::info!(entries = contacts.len(), "loaded Contacts names");
        self.signature = signature;
        self.contacts = std::sync::Arc::new(contacts);
        true
    }
}

/// The local database and one per synced account, in a stable order.
fn databases(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir.join("Sources"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path().join(DB_FILE))
        .collect();
    found.push(dir.join(DB_FILE));
    found.retain(|p| p.is_file());
    found.sort();
    found
}

fn signature(databases: &[PathBuf]) -> Signature {
    databases
        .iter()
        .flat_map(|db| {
            let mut wal = db.clone().into_os_string();
            wal.push("-wal");
            [db.clone(), PathBuf::from(wal)]
        })
        .filter_map(|p| {
            let meta = std::fs::metadata(&p).ok()?;
            Some((p, meta.len(), meta.modified().ok()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contacts(phones: &[(&str, &str)]) -> Contacts {
        let mut c = Contacts::default();
        for (phone, name) in phones {
            c.add_phone(phone, name, None);
        }
        c
    }

    #[test]
    fn numbers_match_however_they_are_written() {
        for saved in [
            "+33612345678",
            "+33 6 12 34 56 78",
            "0033 6 12 34 56 78",
            "+33 (0)6 12 34 56 78",
            "06 12 34 56 78",
            "0612345678",
            "33612345678",
        ] {
            assert_eq!(
                contacts(&[(saved, "Alice")]).name("+33612345678"),
                Some("Alice"),
                "{saved}"
            );
        }
        let us = contacts(&[("(555) 123-4567", "Bob")]);
        assert_eq!(us.name("+15551234567"), Some("Bob"));
    }

    #[test]
    fn a_different_number_does_not_match() {
        let c = contacts(&[("06 12 34 56 78", "Alice"), ("36665", "Short")]);
        // Same last nine digits, but a US number.
        assert_eq!(c.name("+12612345678"), None);
        assert_eq!(c.name("+33612345679"), None);
        assert_eq!(c.name("36665"), Some("Short"));
        assert_eq!(c.name("+3336665"), None);
        assert_eq!(c.name("AMAZON"), None);
        assert_eq!(c.name(""), None);
    }

    #[test]
    fn emails_ignore_case_and_lists_are_resolved() {
        let mut c = contacts(&[("+33612345678", "Alice")]);
        c.add_email("Bob@Example.com", "Bob", None);
        assert_eq!(c.name("bob@example.com"), Some("Bob"));
        assert_eq!(
            c.name_list("+33612345678, bob@example.com, +33700000000"),
            "Alice, Bob, +33700000000"
        );
    }

    #[test]
    fn a_shared_number_names_everyone() {
        let same = contacts(&[("+33612345678", "Bob"), ("+33612345678", "Bob Smith")]);
        assert_eq!(same.name("+33612345678"), Some("Bob Smith"));
        let two = contacts(&[("+33388000000", "Alice"), ("+33388000000", "Bob")]);
        assert_eq!(two.name("+33388000000"), Some("Alice / Bob"));
    }

    #[test]
    fn external_pictures_are_plain_file_names() {
        assert_eq!(external_file_name(b"A0F6-12\0"), Some("A0F6-12"));
        assert_eq!(external_file_name(b"../secret\0"), None);
        assert_eq!(external_file_name(b"\0"), None);
    }

    #[test]
    fn missing_contacts_are_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut book = ContactBook::new(Some(dir.path().join("nope")));
        assert!(!book.refresh());
        assert_eq!(book.contacts.name("+33612345678"), None);
    }
}
