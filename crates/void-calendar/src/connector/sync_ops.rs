use tracing::{debug, info, warn};

use void_core::db::Database;

use super::mapping::map_event;
use super::types::CalendarConnector;
use crate::api::CalendarApiClient;
use crate::error::CalendarError;

/// Days of history materialised by a backfill.
const BACKFILL_PAST_DAYS: i64 = 30;
/// Days ahead materialised by a backfill.
const BACKFILL_FUTURE_DAYS: i64 = 90;

impl CalendarConnector {
    pub(crate) async fn get_client(&self) -> anyhow::Result<CalendarApiClient> {
        #[cfg(test)]
        if let Some(base_url) = &self.api_base_url {
            return Ok(CalendarApiClient::with_base_url("test-token", base_url));
        }
        let token_path = void_gmail::auth::token_cache_path(&self.store_path, &self.connection_id);
        let mut cache = void_gmail::auth::TokenCache::load(&token_path)?;

        let is_expired = cache
            .expires_at
            .map(|exp| chrono::Utc::now().timestamp() >= exp - 60)
            .unwrap_or(true);

        if is_expired {
            debug!(connection_id = %self.connection_id, "refreshing Calendar access token");
            if let Some(ref refresh_token) = cache.refresh_token {
                let creds =
                    void_gmail::auth::load_client_credentials(self.credentials_file.as_deref())?;
                let http = void_gmail::api::build_http_client();
                cache =
                    void_gmail::auth::refresh_access_token(&http, &creds, refresh_token).await?;
                cache.save(&token_path)?;
            } else {
                anyhow::bail!("token expired and no refresh token. Run `void setup`");
            }
        }

        Ok(CalendarApiClient::new(&cache.access_token))
    }

    fn sync_token_key(cal_id: &str) -> String {
        format!("sync_token:{cal_id}")
    }

    /// The stored sync token of `cal_id`. An empty value is a cleared token
    /// (the store has no delete for sync state).
    fn sync_token(&self, db: &Database, cal_id: &str) -> anyhow::Result<Option<String>> {
        Ok(db
            .get_sync_state(&self.connection_id, &Self::sync_token_key(cal_id))?
            .filter(|t| !t.is_empty()))
    }

    fn clear_sync_token(&self, db: &Database, cal_id: &str) -> anyhow::Result<()> {
        db.set_sync_state(&self.connection_id, &Self::sync_token_key(cal_id), "")?;
        Ok(())
    }

    pub(crate) async fn initial_sync(&self, db: &Database) -> anyhow::Result<()> {
        let has_sync_tokens = self
            .calendar_ids
            .iter()
            .any(|cal_id| self.sync_token(db, cal_id).ok().flatten().is_some());

        if has_sync_tokens {
            debug!(connection_id = %self.connection_id, "skipping initial sync — sync tokens exist, incremental will catch up");
            return Ok(());
        }

        let api = self.get_client().await?;
        info!(connection_id = %self.connection_id, "starting Calendar initial sync");

        let mut progress = void_core::progress::BackfillProgress::new(
            &format!("calendar:{}", self.connection_id),
            "events",
        );
        progress.set_pages(self.calendar_ids.len() as u64);

        for cal_id in &self.calendar_ids {
            let stored = self.backfill_calendar(&api, db, cal_id).await?;
            progress.inc(stored);
            // timeMin/timeMax/singleEvents backfill does not yield a sync token; paginate
            // without filters to obtain one for incremental sync (Google Calendar API guide).
            self.acquire_sync_token(&api, db, cal_id).await?;
            progress.inc_page();
        }

        progress.finish();
        info!(connection_id = %self.connection_id, events = progress.items, "Calendar initial sync complete");
        Ok(())
    }

    /// List the backfill window of `cal_id` with recurring events expanded
    /// into instances, and store every event. Returns how many were stored.
    async fn backfill_calendar(
        &self,
        api: &CalendarApiClient,
        db: &Database,
        cal_id: &str,
    ) -> anyhow::Result<u64> {
        let now = chrono::Utc::now();
        let time_min = (now - chrono::Duration::days(BACKFILL_PAST_DAYS)).to_rfc3339();
        let time_max = (now + chrono::Duration::days(BACKFILL_FUTURE_DAYS)).to_rfc3339();

        let mut stored = 0u64;
        let mut page_token: Option<String> = None;
        loop {
            let resp = api
                .list_events(
                    cal_id,
                    Some(&time_min),
                    Some(&time_max),
                    None,
                    page_token.as_deref(),
                )
                .await?;

            for event in resp.items.iter().flatten() {
                if let Some(cal_event) = map_event(event, &self.connection_id, cal_id) {
                    db.upsert_event(&cal_event)?;
                    stored += 1;
                }
            }

            page_token = resp.next_page_token;
            if page_token.is_none() {
                break;
            }
        }
        Ok(stored)
    }

    /// Delete every stored event of `cal_id` for this connection.
    fn delete_calendar_events(&self, db: &Database, cal_id: &str) -> anyhow::Result<usize> {
        let mut deleted = 0;
        for event in db.list_events(
            None,
            None,
            Some(&self.connection_id),
            Some(crate::CONNECTOR_ID),
            i64::MAX,
        )? {
            // The connection filter is a substring match: compare exactly.
            if event.connection_id == self.connection_id
                && event.calendar_name.as_deref() == Some(cal_id)
                && db.delete_event(&self.connection_id, &event.external_id)?
            {
                deleted += 1;
            }
        }
        Ok(deleted)
    }

    /// Rebuild `cal_id` from scratch after Google invalidated its sync token.
    ///
    /// A full listing cannot tell which events were deleted remotely while the
    /// token was dead, so the local copy of that calendar is dropped first.
    async fn resync_calendar(
        &self,
        api: &CalendarApiClient,
        db: &Database,
        cal_id: &str,
    ) -> anyhow::Result<()> {
        warn!(connection_id = %self.connection_id, calendar = %cal_id, "Calendar sync token expired, re-syncing calendar");
        self.clear_sync_token(db, cal_id)?;
        let dropped = self.delete_calendar_events(db, cal_id)?;
        let stored = self.backfill_calendar(api, db, cal_id).await?;
        self.acquire_sync_token(api, db, cal_id).await?;
        info!(connection_id = %self.connection_id, calendar = %cal_id, dropped, stored, "Calendar re-sync complete");
        Ok(())
    }

    /// Paginate an unfiltered events.list until Google returns nextSyncToken.
    async fn acquire_sync_token(
        &self,
        api: &CalendarApiClient,
        db: &Database,
        cal_id: &str,
    ) -> anyhow::Result<()> {
        if self.sync_token(db, cal_id)?.is_some() {
            return Ok(());
        }

        info!(connection_id = %self.connection_id, calendar = %cal_id, "acquiring Calendar sync token");
        let key = Self::sync_token_key(cal_id);
        let mut page_token: Option<String> = None;
        loop {
            let resp = api
                .list_events_sync_bootstrap(cal_id, page_token.as_deref())
                .await?;

            if let Some(token) = &resp.next_sync_token {
                db.set_sync_state(&self.connection_id, &key, token)?;
                debug!(connection_id = %self.connection_id, calendar = %cal_id, "Calendar sync token stored");
                return Ok(());
            }

            page_token = resp.next_page_token;
            if page_token.is_none() {
                anyhow::bail!(
                    "Calendar API did not return a sync token for {cal_id} \
                     (connection {})",
                    self.connection_id
                );
            }
        }
    }

    pub(crate) async fn incremental_sync(&self, db: &Database) -> anyhow::Result<()> {
        let api = self.get_client().await?;

        for cal_id in &self.calendar_ids {
            if self.sync_token(db, cal_id)?.is_none() {
                debug!(calendar = %cal_id, "no sync_token, bootstrapping");
                self.acquire_sync_token(&api, db, cal_id).await?;
            }
            let Some(sync_token) = self.sync_token(db, cal_id)? else {
                continue;
            };

            match api
                .list_events(cal_id, None, None, Some(&sync_token), None)
                .await
            {
                Ok(resp) => {
                    if let Some(events) = &resp.items {
                        for event in events {
                            let event_id = event.id.as_deref().unwrap_or("");
                            if event.status.as_deref() == Some("cancelled") {
                                if db.delete_event(&self.connection_id, event_id)? {
                                    eprintln!(
                                        "[calendar:{}] deleted: {}",
                                        self.connection_id, event_id
                                    );
                                }
                                continue;
                            }
                            if let Some(cal_event) = map_event(event, &self.connection_id, cal_id) {
                                eprintln!(
                                    "[calendar:{}] new: {}",
                                    self.connection_id, cal_event.title
                                );
                                db.upsert_event(&cal_event)?;
                            }
                        }
                    }
                    if let Some(token) = &resp.next_sync_token {
                        db.set_sync_state(&self.connection_id, &Self::sync_token_key(cal_id), token)?;
                    }
                }
                Err(CalendarError::SyncTokenExpired) => {
                    self.resync_calendar(&api, db, cal_id).await?;
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
}
