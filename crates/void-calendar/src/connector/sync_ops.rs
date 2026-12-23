use tracing::{debug, info, warn};

use void_core::db::Database;
use void_core::models::Identity;

use super::mapping::map_event;
use super::types::CalendarConnector;
use crate::api::CalendarApiClient;
use crate::error::CalendarError;

/// Days of history materialised by a backfill.
const BACKFILL_PAST_DAYS: i64 = 30;
/// Days ahead materialised by a backfill.
const BACKFILL_FUTURE_DAYS: i64 = 90;
/// Extend the materialised window once less than this many days are left.
///
/// Recurring events are only expanded into instances by windowed listings
/// (`singleEvents=true`); the sync-token feed returns changes only. Without a
/// rolling window, an unchanged weekly meeting disappears once the first
/// backfill's horizon has passed.
const WINDOW_MIN_AHEAD_DAYS: i64 = 60;

impl CalendarConnector {
    pub(crate) async fn get_client(&self) -> anyhow::Result<CalendarApiClient> {
        #[cfg(test)]
        if let Some(base_url) = &self.api_base_url {
            return Ok(CalendarApiClient::with_base_url("test-token", base_url));
        }
        let cached = self
            .token
            .lock()
            .expect("token mutex")
            .clone()
            .filter(|t| !t.expires_within(60));
        let token = match cached {
            Some(token) => token,
            None => {
                super::migrate_legacy_token(&self.store_path, &self.connection_id);
                let token = void_gmail::auth::fresh_token_at(
                    &self.http,
                    &super::calendar_token_path(&self.store_path, &self.connection_id),
                    &self.connection_id,
                    self.credentials_file.as_deref(),
                )
                .await?;
                *self.token.lock().expect("token mutex") = Some(token.clone());
                token
            }
        };
        Ok(CalendarApiClient::with_http(
            self.http.clone(),
            &token.access_token,
        ))
    }

    /// Remember the account's address, which is the primary calendar's id, for
    /// `void me`. Asked once.
    pub(crate) async fn learn_own_id(&self, db: &Database) -> anyhow::Result<()> {
        if db.identity(&self.connection_id)?.is_some() {
            return Ok(());
        }
        let calendars = self.get_client().await?.list_calendars().await?;
        let primary = calendars
            .items
            .into_iter()
            .flatten()
            .find(|c| c.primary == Some(true));
        if let Some(primary) = primary {
            let me = Identity::new([primary.id]);
            db.record_identity(&self.connection_id, crate::CONNECTOR_ID, &me)?;
        }
        Ok(())
    }

    fn sync_token_key(cal_id: &str) -> String {
        format!("sync_token:{cal_id}")
    }

    /// The stored sync token of `cal_id`. An empty value is a token cleared by
    /// an earlier version.
    fn sync_token(&self, db: &Database, cal_id: &str) -> anyhow::Result<Option<String>> {
        Ok(db
            .get_sync_state(&self.connection_id, &Self::sync_token_key(cal_id))?
            .filter(|t| !t.is_empty()))
    }

    fn window_end_key(cal_id: &str) -> String {
        format!("window_end:{cal_id}")
    }

    /// End (Unix seconds) of the window already materialised for `cal_id`.
    fn window_end(&self, db: &Database, cal_id: &str) -> anyhow::Result<Option<i64>> {
        Ok(db
            .get_sync_state(&self.connection_id, &Self::window_end_key(cal_id))?
            .and_then(|v| v.parse().ok()))
    }

    fn set_window_end(&self, db: &Database, cal_id: &str, end: i64) -> anyhow::Result<()> {
        db.set_sync_state(
            &self.connection_id,
            &Self::window_end_key(cal_id),
            &end.to_string(),
        )?;
        Ok(())
    }

    /// Materialise `[window_end, now + 90 days]` when the stored window ends
    /// within 60 days. Stores from before the window was tracked have no end:
    /// they get `[now, now + 90 days]` once.
    async fn extend_window(
        &self,
        api: &CalendarApiClient,
        db: &Database,
        cal_id: &str,
    ) -> anyhow::Result<()> {
        let now = chrono::Utc::now();
        let stored_end = self.window_end(db, cal_id)?;
        let threshold = (now + chrono::Duration::days(WINDOW_MIN_AHEAD_DAYS)).timestamp();
        if stored_end.is_some_and(|end| end >= threshold) {
            return Ok(());
        }
        let from = stored_end
            .and_then(|end| chrono::DateTime::from_timestamp(end, 0))
            .unwrap_or(now);
        let to = now + chrono::Duration::days(BACKFILL_FUTURE_DAYS);
        let stored = self.backfill_range(api, db, cal_id, from, to).await?;
        self.set_window_end(db, cal_id, to.timestamp())?;
        info!(connection_id = %self.connection_id, calendar = %cal_id, stored, "Calendar window extended");
        Ok(())
    }

    fn set_sync_token(&self, db: &Database, cal_id: &str, token: &str) -> anyhow::Result<()> {
        db.set_sync_state(&self.connection_id, &Self::sync_token_key(cal_id), token)?;
        debug!(connection_id = %self.connection_id, calendar = %cal_id, "Calendar sync token stored");
        Ok(())
    }

    /// Backfill every calendar that has no sync token yet.
    ///
    /// Decided per calendar: a calendar added to `calendar_ids` later, or one
    /// whose first sync failed after another calendar succeeded, is still
    /// backfilled. No network call is made when every calendar has a token.
    pub(crate) async fn initial_sync(&self, db: &Database) -> anyhow::Result<()> {
        let mut pending = Vec::new();
        for cal_id in &self.calendar_ids {
            if self.sync_token(db, cal_id)?.is_none() {
                pending.push(cal_id.as_str());
            }
        }
        if pending.is_empty() {
            debug!(connection_id = %self.connection_id, "skipping initial sync — every calendar has a sync token");
            return Ok(());
        }

        let api = self.get_client().await?;
        info!(connection_id = %self.connection_id, calendars = pending.len(), "starting Calendar initial sync");

        let mut progress = void_core::progress::BackfillProgress::new(
            &format!("calendar:{}", self.connection_id),
            "events",
        );
        progress.set_pages(pending.len() as u64);

        let mut errors = Vec::new();
        for cal_id in pending {
            match self.bootstrap_calendar(&api, db, cal_id).await {
                Ok(stored) => progress.inc(stored),
                Err(e) => errors.push(format!("{cal_id}: {e:#}")),
            }
            progress.inc_page();
        }

        progress.finish();
        calendars_result(errors)?;
        info!(connection_id = %self.connection_id, events = progress.items, "Calendar initial sync complete");
        Ok(())
    }

    /// First sync of one calendar: get a sync token, then store its window.
    ///
    /// In this order, a change made meanwhile is in the window, in the changes
    /// since the token, or in both (applying it twice is harmless); the other
    /// way round it could be in neither. The token is stored last: until then
    /// the calendar still needs its first sync.
    async fn bootstrap_calendar(
        &self,
        api: &CalendarApiClient,
        db: &Database,
        cal_id: &str,
    ) -> anyhow::Result<u64> {
        // timeMin/timeMax/singleEvents backfill does not yield a sync token; paginate
        // without filters to obtain one for incremental sync (Google Calendar API guide).
        let token = self.fetch_sync_token(api, cal_id).await?;
        let stored = self.backfill_calendar(api, db, cal_id).await?;
        self.set_sync_token(db, cal_id, &token)?;
        Ok(stored)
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
        let from = now - chrono::Duration::days(BACKFILL_PAST_DAYS);
        let to = now + chrono::Duration::days(BACKFILL_FUTURE_DAYS);
        let stored = self.backfill_range(api, db, cal_id, from, to).await?;
        self.set_window_end(db, cal_id, to.timestamp())?;
        Ok(stored)
    }

    /// List `[from, to]` of `cal_id` with recurring events expanded into
    /// instances and store every event. Returns how many were stored.
    async fn backfill_range(
        &self,
        api: &CalendarApiClient,
        db: &Database,
        cal_id: &str,
        from: chrono::DateTime<chrono::Utc>,
        to: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<u64> {
        let time_min = from.to_rfc3339();
        let time_max = to.to_rfc3339();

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
        Ok(db.delete_calendar_events(&self.connection_id, cal_id, "")?)
    }

    /// Rebuild `cal_id` from scratch after Google invalidated its sync token.
    ///
    /// A full listing cannot tell which events were deleted remotely while the
    /// token was dead, so the local copy of that calendar is dropped first.
    /// The dead token stays until the end: should this fail, the next poll
    /// starts again from here.
    async fn resync_calendar(
        &self,
        api: &CalendarApiClient,
        db: &Database,
        cal_id: &str,
    ) -> anyhow::Result<()> {
        warn!(connection_id = %self.connection_id, calendar = %cal_id, "Calendar sync token expired, re-syncing calendar");
        // First, as in `bootstrap_calendar`.
        let token = self.fetch_sync_token(api, cal_id).await?;
        // A meeting shared with another calendar becomes that one's, so that it
        // stays if it is no longer in this one.
        for other in self.calendar_ids.iter().filter(|c| *c != cal_id) {
            if let Err(e) = self.backfill_calendar(api, db, other).await {
                warn!(connection_id = %self.connection_id, calendar = %other, "cannot list the calendar: {e}");
            }
        }
        let dropped = self.delete_calendar_events(db, cal_id)?;
        let stored = self.backfill_calendar(api, db, cal_id).await?;
        self.set_sync_token(db, cal_id, &token)?;
        info!(connection_id = %self.connection_id, calendar = %cal_id, dropped, stored, "Calendar re-sync complete");
        Ok(())
    }

    /// Paginate an unfiltered events.list until Google returns nextSyncToken.
    async fn fetch_sync_token(
        &self,
        api: &CalendarApiClient,
        cal_id: &str,
    ) -> anyhow::Result<String> {
        info!(connection_id = %self.connection_id, calendar = %cal_id, "acquiring Calendar sync token");
        let mut page_token: Option<String> = None;
        loop {
            let resp = api
                .list_events_sync_bootstrap(cal_id, page_token.as_deref())
                .await?;

            if let Some(token) = resp.next_sync_token {
                return Ok(token);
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

    /// Apply one item of the sync-token feed to the store.
    ///
    /// The store holds occurrences (instances), as listed with
    /// `singleEvents=true`. The feed may instead carry the master of a
    /// recurring series (`recurrence` set, id `abc` while its occurrences are
    /// `abc_20261221T090000Z`): a master is never stored as one event; its
    /// stored occurrences are replaced by a fresh `events.instances` listing,
    /// or dropped when the series is cancelled.
    async fn apply_change(
        &self,
        api: &CalendarApiClient,
        db: &Database,
        cal_id: &str,
        event: &crate::api::GoogleCalendarEvent,
    ) -> anyhow::Result<()> {
        let Some(event_id) = event.id.as_deref().filter(|id| !id.is_empty()) else {
            return Ok(());
        };
        if event.status.as_deref() == Some("cancelled") {
            let deleted = self.remove_event(api, db, cal_id, event_id).await?;
            if deleted > 0 {
                eprintln!("[calendar:{}] deleted: {}", self.connection_id, event_id);
            }
            return Ok(());
        }
        if event.is_recurring_master() {
            // A row stored under the master id by older versions is stale.
            db.delete_event(&self.connection_id, cal_id, event_id)?;
            self.delete_instances(db, cal_id, event_id)?;
            let stored = self.store_instances(api, db, cal_id, event_id).await?;
            eprintln!(
                "[calendar:{}] series updated: {} ({stored} occurrence(s))",
                self.connection_id,
                event.summary.as_deref().unwrap_or(event_id)
            );
            return Ok(());
        }
        if let Some(cal_event) = map_event(event, &self.connection_id, cal_id) {
            eprintln!("[calendar:{}] new: {}", self.connection_id, cal_event.title);
            db.upsert_event(&cal_event)?;
        }
        Ok(())
    }

    /// Remove from the store an event that left `cal_id`, with its occurrences
    /// when it is a series. Returns how many rows were deleted.
    ///
    /// The copies of a meeting in several calendars share one row, and the
    /// other calendars report no change: the row is given to one that still
    /// has the meeting. When that cannot be told, this fails and deletes
    /// nothing, so that the change is applied again.
    pub(super) async fn remove_event(
        &self,
        api: &CalendarApiClient,
        db: &Database,
        cal_id: &str,
        event_id: &str,
    ) -> anyhow::Result<usize> {
        if self.calendar_ids.len() > 1 && self.has_event(db, cal_id, event_id)? {
            self.hand_over(api, db, cal_id, event_id).await?;
        }
        // Only what is still a row of `cal_id`.
        let deleted = db.delete_event(&self.connection_id, cal_id, event_id)? as usize;
        Ok(deleted + self.delete_instances(db, cal_id, event_id)?)
    }

    /// Whether `event_id`, or an occurrence of it, is stored for `cal_id`.
    fn has_event(&self, db: &Database, cal_id: &str, event_id: &str) -> anyhow::Result<bool> {
        let connection = Some(self.connection_id.as_str());
        let events = db.list_events(None, None, connection, Some(crate::CONNECTOR_ID), i64::MAX)?;
        Ok(events.iter().any(|e| {
            let rest = e.external_id.strip_prefix(event_id);
            e.calendar_name.as_deref().is_none_or(|name| name == cal_id)
                && rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('_'))
        }))
    }

    /// Store `event_id` as another calendar than `cal_id` has it, if one does.
    async fn hand_over(
        &self,
        api: &CalendarApiClient,
        db: &Database,
        cal_id: &str,
        event_id: &str,
    ) -> anyhow::Result<()> {
        for other in self.calendar_ids.iter().filter(|c| *c != cal_id) {
            let event = match api.get_event(other, event_id).await {
                Ok(event) => event,
                // Not there, or a calendar that cannot be read any more.
                Err(e) if e.is_final() => continue,
                Err(e) => return Err(e.into()),
            };
            if event.status.as_deref() == Some("cancelled") {
                continue;
            }
            if event.is_recurring_master() {
                self.store_instances(api, db, other, event_id).await?;
            } else if let Some(event) = map_event(&event, &self.connection_id, other) {
                db.upsert_event(&event)?;
            }
            return Ok(());
        }
        Ok(())
    }

    /// Delete the stored occurrences (`<master>_<start>`) of `master_id`.
    fn delete_instances(
        &self,
        db: &Database,
        cal_id: &str,
        master_id: &str,
    ) -> anyhow::Result<usize> {
        Ok(db.delete_calendar_events(&self.connection_id, cal_id, &format!("{master_id}_"))?)
    }

    /// Store the occurrences of `master_id` inside the materialised window.
    async fn store_instances(
        &self,
        api: &CalendarApiClient,
        db: &Database,
        cal_id: &str,
        master_id: &str,
    ) -> anyhow::Result<u64> {
        let now = chrono::Utc::now();
        let from = (now - chrono::Duration::days(BACKFILL_PAST_DAYS)).to_rfc3339();
        let to = self
            .window_end(db, cal_id)?
            .and_then(|end| chrono::DateTime::from_timestamp(end, 0))
            .unwrap_or(now + chrono::Duration::days(BACKFILL_FUTURE_DAYS))
            .to_rfc3339();
        let mut stored = 0;
        let mut page_token: Option<String> = None;
        loop {
            let resp = api
                .list_instances(cal_id, master_id, &from, &to, page_token.as_deref())
                .await?;
            for instance in resp.items.iter().flatten() {
                if instance.status.as_deref() == Some("cancelled") {
                    continue;
                }
                if let Some(cal_event) = map_event(instance, &self.connection_id, cal_id) {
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

    /// Apply every page of the changes since `sync_token`, then store the
    /// new token. The token is written only after the last page: Google puts
    /// `nextSyncToken` on the last page only, and a failure mid-way must
    /// replay the whole delta (applying a change twice is harmless).
    async fn apply_delta(
        &self,
        api: &CalendarApiClient,
        db: &Database,
        cal_id: &str,
        sync_token: &str,
    ) -> Result<(), CalendarError> {
        let mut page_token: Option<String> = None;
        loop {
            let resp = api
                .list_events(cal_id, None, None, Some(sync_token), page_token.as_deref())
                .await?;
            for event in resp.items.iter().flatten() {
                self.apply_change(api, db, cal_id, event)
                    .await
                    .map_err(|e| CalendarError::Other(e.to_string()))?;
            }
            if let Some(token) = &resp.next_sync_token {
                db.set_sync_state(&self.connection_id, &Self::sync_token_key(cal_id), token)
                    .map_err(|e| CalendarError::Other(e.to_string()))?;
                return Ok(());
            }
            page_token = resp.next_page_token;
            if page_token.is_none() {
                // Neither a next page nor a new token: keep the old token.
                warn!(connection_id = %self.connection_id, calendar = %cal_id, "Calendar delta ended without a sync token");
                return Ok(());
            }
        }
    }

    pub(crate) async fn incremental_sync(&self, db: &Database) -> anyhow::Result<()> {
        let all: Vec<&str> = self.calendar_ids.iter().map(String::as_str).collect();
        self.sync_calendars(db, &all).await
    }

    /// [`Self::incremental_sync`] restricted to `cal_ids` (a push
    /// notification names one calendar). Ids not configured are skipped.
    pub(crate) async fn sync_calendars(
        &self,
        db: &Database,
        cal_ids: &[&str],
    ) -> anyhow::Result<()> {
        let api = self.get_client().await?;

        let mut errors = Vec::new();
        for cal_id in self
            .calendar_ids
            .iter()
            .filter(|c| cal_ids.contains(&c.as_str()))
        {
            if let Err(e) = self.sync_calendar(&api, db, cal_id).await {
                errors.push(format!("{cal_id}: {e:#}"));
            }
        }
        calendars_result(errors)
    }

    async fn sync_calendar(
        &self,
        api: &CalendarApiClient,
        db: &Database,
        cal_id: &str,
    ) -> anyhow::Result<()> {
        if self.sync_token(db, cal_id)?.is_none() {
            debug!(calendar = %cal_id, "no sync_token, bootstrapping");
            self.bootstrap_calendar(api, db, cal_id).await?;
        }
        let Some(sync_token) = self.sync_token(db, cal_id)? else {
            return Ok(());
        };

        match self.apply_delta(api, db, cal_id, &sync_token).await {
            Ok(()) => {}
            Err(CalendarError::SyncTokenExpired) => {
                self.resync_calendar(api, db, cal_id).await?;
            }
            Err(e) => return Err(e.into()),
        }
        self.extend_window(api, db, cal_id).await
    }
}

/// One calendar that fails (deleted, no longer shared) does not stop the
/// others: every one is tried, then the failures are reported together.
fn calendars_result(errors: Vec<String>) -> anyhow::Result<()> {
    if errors.is_empty() {
        return Ok(());
    }
    anyhow::bail!("{}", errors.join("; "))
}
