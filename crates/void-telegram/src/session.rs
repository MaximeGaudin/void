use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use grammers_session::types::{
    ChannelKind, ChannelState, DcOption, PeerAuth, PeerId, PeerInfo, UpdateState, UpdatesState,
};
use grammers_session::Session;
use serde::{Deserialize, Serialize};
use tracing::warn;

type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// Session storage backed by a JSON file on disk.
///
/// Avoids the `libsql` dependency that `SqliteSession` requires,
/// which conflicts with `rusqlite` (bundled) used elsewhere in the workspace.
pub struct JsonFileSession {
    path: PathBuf,
    data: RwLock<Data>,
    /// Serialises asynchronous writes so an older snapshot never lands
    /// after a newer one.
    write_lock: tokio::sync::Mutex<()>,
}

/// Every field falls back to its default, so a file written by another
/// version (a field added or removed) still loads instead of being treated
/// as corrupt.
#[derive(Serialize, Deserialize)]
#[serde(default)]
struct Data {
    home_dc: i32,
    dc_options: HashMap<i32, DcData>,
    peers: HashMap<i64, PeerData>,
    updates: UpdatesData,
}

/// Telegram production DC addresses (port 443).
const PRODUCTION_DCS: &[(i32, [u8; 4])] = &[
    (1, [149, 154, 175, 53]),
    (2, [149, 154, 167, 51]),
    (3, [149, 154, 175, 100]),
    (4, [149, 154, 167, 91]),
    (5, [91, 108, 56, 130]),
];

impl Default for Data {
    fn default() -> Self {
        let dc_options = PRODUCTION_DCS
            .iter()
            .map(|&(id, ipv4)| {
                let v4 = Ipv4Addr::from(ipv4);
                (
                    id,
                    DcData {
                        id,
                        ipv4_addr: ipv4,
                        ipv4_port: 443,
                        ipv6_addr: v4.to_ipv6_mapped().octets(),
                        ipv6_port: 443,
                        auth_key: None,
                    },
                )
            })
            .collect();

        Self {
            home_dc: 2,
            dc_options,
            peers: HashMap::new(),
            updates: UpdatesData::default(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct DcData {
    id: i32,
    ipv4_addr: [u8; 4],
    ipv4_port: u16,
    ipv6_addr: [u8; 16],
    ipv6_port: u16,
    auth_key: Option<Vec<u8>>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(tag = "type")]
enum PeerData {
    User {
        id: i64,
        auth: Option<Vec<u8>>,
        bot: Option<bool>,
        is_self: Option<bool>,
    },
    Chat {
        id: i64,
    },
    Channel {
        id: i64,
        auth: Option<Vec<u8>>,
        kind: Option<String>,
    },
}

#[derive(Serialize, Deserialize, Clone, Default)]
struct UpdatesData {
    pts: i32,
    qts: i32,
    date: i32,
    seq: i32,
    channels: Vec<ChannelData>,
}

#[derive(Serialize, Deserialize, Clone)]
struct ChannelData {
    id: i64,
    pts: i32,
}

// PeerAuth wraps an i64 access hash. Round-trip via its public accessors and a
// fixed little-endian encoding: no `unsafe`, no dependency on the type's memory
// layout, and stable across architectures. (Little-endian matches the previous
// raw-bytes format on LE hosts, so existing session files keep working.)

fn auth_to_bytes(auth: &PeerAuth) -> Vec<u8> {
    auth.hash().to_le_bytes().to_vec()
}

fn auth_from_bytes(bytes: &[u8]) -> Option<PeerAuth> {
    <[u8; 8]>::try_from(bytes)
        .ok()
        .map(|b| PeerAuth::from_hash(i64::from_le_bytes(b)))
}

fn opt_auth_to_bytes(auth: Option<PeerAuth>) -> Option<Vec<u8>> {
    auth.as_ref().map(auth_to_bytes)
}

fn opt_auth_from_bytes(bytes: &Option<Vec<u8>>) -> Option<PeerAuth> {
    bytes.as_deref().and_then(auth_from_bytes)
}

impl From<&DcOption> for DcData {
    fn from(dc: &DcOption) -> Self {
        Self {
            id: dc.id,
            ipv4_addr: dc.ipv4.ip().octets(),
            ipv4_port: dc.ipv4.port(),
            ipv6_addr: dc.ipv6.ip().octets(),
            ipv6_port: dc.ipv6.port(),
            auth_key: dc.auth_key.map(|k| k.to_vec()),
        }
    }
}

impl From<&DcData> for DcOption {
    fn from(d: &DcData) -> Self {
        Self {
            id: d.id,
            ipv4: SocketAddrV4::new(Ipv4Addr::from(d.ipv4_addr), d.ipv4_port),
            ipv6: SocketAddrV6::new(Ipv6Addr::from(d.ipv6_addr), d.ipv6_port, 0, 0),
            auth_key: d
                .auth_key
                .as_ref()
                .and_then(|k| <[u8; 256]>::try_from(k.as_slice()).ok()),
        }
    }
}

impl From<&PeerInfo> for PeerData {
    fn from(p: &PeerInfo) -> Self {
        match p {
            PeerInfo::User {
                id,
                auth,
                bot,
                is_self,
            } => PeerData::User {
                id: *id,
                auth: opt_auth_to_bytes(*auth),
                bot: *bot,
                is_self: *is_self,
            },
            PeerInfo::Chat { id } => PeerData::Chat { id: *id },
            PeerInfo::Channel { id, auth, kind } => PeerData::Channel {
                id: *id,
                auth: opt_auth_to_bytes(*auth),
                kind: kind.map(|k| match k {
                    ChannelKind::Broadcast => "broadcast".into(),
                    ChannelKind::Megagroup => "megagroup".into(),
                    ChannelKind::Gigagroup => "gigagroup".into(),
                    ChannelKind::Community => "community".into(),
                }),
            },
        }
    }
}

impl From<&PeerData> for PeerInfo {
    fn from(p: &PeerData) -> Self {
        match p {
            PeerData::User {
                id,
                auth,
                bot,
                is_self,
            } => PeerInfo::User {
                id: *id,
                auth: opt_auth_from_bytes(auth),
                bot: *bot,
                is_self: *is_self,
            },
            PeerData::Chat { id } => PeerInfo::Chat { id: *id },
            PeerData::Channel { id, auth, kind } => PeerInfo::Channel {
                id: *id,
                auth: opt_auth_from_bytes(auth),
                kind: kind.as_deref().map(|k| match k {
                    "broadcast" => ChannelKind::Broadcast,
                    "megagroup" => ChannelKind::Megagroup,
                    "gigagroup" => ChannelKind::Gigagroup,
                    "community" => ChannelKind::Community,
                    _ => ChannelKind::Broadcast,
                }),
            },
        }
    }
}

impl JsonFileSession {
    /// Load the session file, or start an empty session when there is none.
    ///
    /// A file that exists but cannot be read is an error: it may hold the
    /// only copy of the auth key, so it must not be replaced by a blank
    /// session. A file that cannot be parsed is moved aside
    /// (`<file>.corrupt-<unix time>`) before starting fresh, so the login
    /// can still be recovered from it.
    pub fn load_or_create(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let mut data: Data = match std::fs::read_to_string(&path) {
            Ok(json) => match serde_json::from_str(&json) {
                Ok(d) => d,
                Err(e) => {
                    let aside = corrupt_backup_path(&path);
                    std::fs::rename(&path, &aside).map_err(|re| {
                        anyhow::anyhow!(
                            "Telegram session file {} is corrupt ({e}) and could not be moved aside: {re}",
                            path.display()
                        )
                    })?;
                    warn!(path = %path.display(), backup = %aside.display(), error = %e, "corrupt session file moved aside, starting fresh");
                    void_core::status!(
                        "[telegram] session file {} could not be parsed ({e}); kept as {} — run `void setup` to log in again",
                        path.display(),
                        aside.display()
                    );
                    Data::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Data::default(),
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "could not read Telegram session file {}: {e}",
                    path.display()
                ));
            }
        };

        if data.home_dc == 0 || data.dc_options.is_empty() {
            let defaults = Data::default();
            if data.home_dc == 0 {
                data.home_dc = defaults.home_dc;
            }
            for (id, dc) in defaults.dc_options {
                data.dc_options.entry(id).or_insert(dc);
            }
        }

        Ok(Self {
            path,
            data: RwLock::new(data),
            write_lock: tokio::sync::Mutex::new(()),
        })
    }

    fn serialize(&self) -> Option<String> {
        let data = self.data.read().expect("session lock poisoned");
        match serde_json::to_string(&*data) {
            Ok(json) => Some(json),
            Err(e) => {
                warn!(error = %e, "failed to serialize session");
                None
            }
        }
    }

    fn save(&self) {
        if let Some(json) = self.serialize() {
            // Holds Telegram auth keys — keep it owner-only.
            if let Err(e) = void_core::config::write_secure(&self.path, json) {
                warn!(error = %e, "failed to persist session");
            }
        }
    }

    /// Like [`Self::save`], but the file write (with its fsync) runs on the
    /// blocking pool instead of the async task reading updates.
    async fn save_off_runtime(&self) {
        let Some(json) = self.serialize() else {
            return;
        };
        let _guard = self.write_lock.lock().await;
        let path = self.path.clone();
        match tokio::task::spawn_blocking(move || void_core::config::write_secure(&path, json))
            .await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!(error = %e, "failed to persist session"),
            Err(e) => warn!(error = %e, "session write task failed"),
        }
    }
}

fn corrupt_backup_path(path: &Path) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".corrupt-{stamp}"));
    path.with_file_name(name)
}

impl Session for JsonFileSession {
    type Error = std::convert::Infallible;

    fn home_dc_id(&self) -> Result<i32, Self::Error> {
        Ok(self.data.read().expect("session lock poisoned").home_dc)
    }

    fn set_home_dc_id(&self, dc_id: i32) -> BoxFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move {
            self.data.write().expect("session lock poisoned").home_dc = dc_id;
            self.save();
            Ok(())
        })
    }

    fn dc_option(&self, dc_id: i32) -> Result<Option<DcOption>, Self::Error> {
        Ok(self
            .data
            .read()
            .expect("session lock poisoned")
            .dc_options
            .get(&dc_id)
            .map(DcOption::from))
    }

    fn set_dc_option(&self, dc_option: &DcOption) -> BoxFuture<'_, Result<(), Self::Error>> {
        let dc_data = DcData::from(dc_option);
        Box::pin(async move {
            self.data
                .write()
                .expect("session lock poisoned")
                .dc_options
                .insert(dc_data.id, dc_data);
            self.save();
            Ok(())
        })
    }

    fn peer(&self, peer: PeerId) -> BoxFuture<'_, Result<Option<PeerInfo>, Self::Error>> {
        let key = peer.bot_api_dialog_id();
        Box::pin(async move {
            let Some(key) = key else {
                return Ok(None);
            };
            Ok(self
                .data
                .read()
                .expect("session lock poisoned")
                .peers
                .get(&key)
                .map(PeerInfo::from))
        })
    }

    fn cache_peer(&self, peer: PeerInfo) -> BoxFuture<'_, Result<(), Self::Error>> {
        let key = peer.id().bot_api_dialog_id();
        let peer_data = PeerData::from(&peer);
        Box::pin(async move {
            let Some(key) = key else {
                return Ok(());
            };
            self.data
                .write()
                .expect("session lock poisoned")
                .peers
                .insert(key, peer_data);
            Ok(())
        })
    }

    fn updates_state(&self) -> BoxFuture<'_, Result<UpdatesState, Self::Error>> {
        Box::pin(async move {
            let data = self.data.read().expect("session lock poisoned");
            Ok(UpdatesState {
                pts: data.updates.pts,
                qts: data.updates.qts,
                date: data.updates.date,
                seq: data.updates.seq,
                channels: data
                    .updates
                    .channels
                    .iter()
                    .map(|c| ChannelState {
                        id: c.id,
                        pts: c.pts,
                    })
                    .collect(),
            })
        })
    }

    fn set_update_state(&self, update: UpdateState) -> BoxFuture<'_, Result<(), Self::Error>> {
        Box::pin(async move {
            {
                let mut data = self.data.write().expect("session lock poisoned");
                match update {
                    UpdateState::All(state) => {
                        data.updates = UpdatesData {
                            pts: state.pts,
                            qts: state.qts,
                            date: state.date,
                            seq: state.seq,
                            channels: state
                                .channels
                                .iter()
                                .map(|c| ChannelData {
                                    id: c.id,
                                    pts: c.pts,
                                })
                                .collect(),
                        };
                    }
                    UpdateState::Primary { pts, date, seq } => {
                        data.updates.pts = pts;
                        data.updates.date = date;
                        data.updates.seq = seq;
                    }
                    UpdateState::Secondary { qts } => {
                        data.updates.qts = qts;
                    }
                    UpdateState::Channel { id, pts } => {
                        if let Some(ch) = data.updates.channels.iter_mut().find(|c| c.id == id) {
                            ch.pts = pts;
                        } else {
                            data.updates.channels.push(ChannelData { id, pts });
                        }
                    }
                }
            }
            self.save_off_runtime().await;
            Ok(())
        })
    }
}

impl Drop for JsonFileSession {
    fn drop(&mut self) {
        self.save();
    }
}

#[cfg(test)]
mod tests {
    use super::JsonFileSession;
    use grammers_session::Session;
    use std::env::temp_dir;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Parallel tests can read the same clock value, so a per-process counter
    /// (plus the pid, for concurrent test binaries) keeps every path distinct.
    fn unique_session_path() -> std::path::PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pid = std::process::id();
        temp_dir().join(format!("void_telegram_session_test_{pid}_{nanos}_{n}.json"))
    }

    #[test]
    fn load_or_create_missing_file_has_default_home_dc() {
        let path = unique_session_path();
        let _ = std::fs::remove_file(&path);
        let s = JsonFileSession::load_or_create(&path).unwrap();
        assert_eq!(s.home_dc_id().unwrap(), 2);
        assert!(s.dc_option(1).unwrap().is_some());
        let _ = std::fs::remove_file(&path);
    }

    /// TG-07: a corrupt file is kept (moved aside) instead of being
    /// overwritten by the blank session saved on drop.
    #[test]
    fn load_or_create_corrupt_json_moves_file_aside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("telegram-x.json");
        std::fs::write(&path, "not valid json {{{").unwrap();
        {
            let s = JsonFileSession::load_or_create(&path).unwrap();
            assert_eq!(s.home_dc_id().unwrap(), 2);
        }
        let backups: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".corrupt-"))
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(
            std::fs::read_to_string(backups[0].path()).unwrap(),
            "not valid json {{{"
        );
    }

    /// TG-07: a file that exists but cannot be read is an error, not an
    /// empty session.
    #[test]
    fn load_or_create_unreadable_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        // A directory at the session path cannot be read as a file.
        let path = dir.path().join("telegram-x.json");
        std::fs::create_dir(&path).unwrap();
        assert!(JsonFileSession::load_or_create(&path).is_err());
        assert!(path.is_dir());
    }

    /// TG-07: the auth key and unknown extra fields survive a round trip.
    #[tokio::test]
    async fn auth_key_survives_save_and_load_with_extra_fields() {
        use grammers_session::types::DcOption;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("telegram-x.json");
        {
            let s = JsonFileSession::load_or_create(&path).unwrap();
            let mut dc: DcOption = s.dc_option(2).unwrap().unwrap();
            dc.auth_key = Some([7u8; 256]);
            s.set_dc_option(&dc).await.unwrap();
        }
        // A newer version added a field: still loads.
        let mut json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        json["future_field"] = serde_json::json!(true);
        std::fs::write(&path, json.to_string()).unwrap();

        let s2 = JsonFileSession::load_or_create(&path).unwrap();
        assert_eq!(s2.dc_option(2).unwrap().unwrap().auth_key, Some([7u8; 256]));
    }

    #[tokio::test]
    async fn update_state_round_trips_through_the_file() {
        use grammers_session::types::{ChannelState, UpdateState, UpdatesState};

        let path = unique_session_path();
        let _ = std::fs::remove_file(&path);
        {
            let s = JsonFileSession::load_or_create(&path).unwrap();
            s.set_update_state(UpdateState::All(UpdatesState {
                pts: 10,
                qts: 20,
                date: 30,
                seq: 40,
                channels: vec![ChannelState { id: 7, pts: 70 }],
            }))
            .await
            .unwrap();
            s.set_update_state(UpdateState::Channel { id: 8, pts: 80 })
                .await
                .unwrap();
            s.set_update_state(UpdateState::Primary {
                pts: 11,
                date: 31,
                seq: 41,
            })
            .await
            .unwrap();
            s.set_update_state(UpdateState::Secondary { qts: 21 })
                .await
                .unwrap();
        }
        let s2 = JsonFileSession::load_or_create(&path).unwrap();
        let st = s2.updates_state().await.unwrap();
        assert_eq!((st.pts, st.qts, st.date, st.seq), (11, 21, 31, 41));
        let mut channels: Vec<(i64, i32)> = st.channels.iter().map(|c| (c.id, c.pts)).collect();
        channels.sort();
        assert_eq!(channels, vec![(7, 70), (8, 80)]);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn set_home_dc_id_persists_across_reload() {
        let path = unique_session_path();
        let _ = std::fs::remove_file(&path);
        {
            let s = JsonFileSession::load_or_create(&path).unwrap();
            s.set_home_dc_id(4).await.unwrap();
        }
        let s2 = JsonFileSession::load_or_create(&path).unwrap();
        assert_eq!(s2.home_dc_id().unwrap(), 4);
        let _ = std::fs::remove_file(&path);
    }
    /// TG-11: a user peer keeps its access hash and flags across reloads,
    /// and a basic group round-trips too.
    #[tokio::test]
    async fn user_and_chat_peers_survive_cache_and_reload() {
        use grammers_session::types::{PeerAuth, PeerInfo};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("telegram-x.json");
        let user = PeerInfo::User {
            id: 4242,
            auth: Some(PeerAuth::from_hash(-987_654_321_012)),
            bot: Some(false),
            is_self: Some(true),
        };
        let chat = PeerInfo::Chat { id: 77 };
        {
            let s = JsonFileSession::load_or_create(&path).unwrap();
            s.cache_peer(user.clone()).await.unwrap();
            s.cache_peer(chat.clone()).await.unwrap();
        }
        let s2 = JsonFileSession::load_or_create(&path).unwrap();
        assert_eq!(s2.peer(user.id()).await.unwrap(), Some(user));
        assert_eq!(s2.peer(chat.id()).await.unwrap(), Some(chat));
    }

    #[tokio::test]
    async fn every_channel_kind_survives_cache_and_reload() {
        use grammers_session::types::{ChannelKind, PeerInfo};

        let kinds = [
            ChannelKind::Broadcast,
            ChannelKind::Megagroup,
            ChannelKind::Gigagroup,
            ChannelKind::Community,
        ];
        let path = unique_session_path();
        let _ = std::fs::remove_file(&path);
        let peers: Vec<PeerInfo> = kinds
            .iter()
            .enumerate()
            .map(|(i, kind)| PeerInfo::Channel {
                id: 1_000 + i as i64,
                auth: None,
                kind: Some(*kind),
            })
            .collect();
        {
            let s = JsonFileSession::load_or_create(&path).unwrap();
            for peer in &peers {
                s.cache_peer(peer.clone()).await.unwrap();
            }
        }
        let s2 = JsonFileSession::load_or_create(&path).unwrap();
        for peer in peers {
            let found = s2.peer(peer.id()).await.unwrap();
            assert_eq!(found, Some(peer));
        }
        let _ = std::fs::remove_file(&path);
    }
}
