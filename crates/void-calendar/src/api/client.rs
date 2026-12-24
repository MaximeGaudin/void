use crate::api::types::{
    CalendarListResponse, EventListResponse, FreeBusyResponse, GoogleCalendarEvent,
    InsertEventRequest, UpdateEventRequest, WatchChannel, WatchRequest,
};
use crate::error::CalendarError;
use tracing::debug;
use void_gmail::api::{RetryPolicy, SendRetrying, SendRetryingNonIdempotent};

const DEFAULT_BASE_URL: &str = "https://www.googleapis.com";

/// Google Calendar API client.
pub struct CalendarApiClient {
    http: reqwest::Client,
    access_token: String,
    base_url: String,
    /// The Gmail retry policy: 429, 5xx, quota 403 and timeouts are retried
    /// with backoff (one 503 used to abort a whole calendar sync).
    retry: RetryPolicy,
}

impl CalendarApiClient {
    /// Warns about the permissions the user did not grant.
    pub(crate) async fn permission_warning(&self) -> Option<String> {
        let base = cfg!(test).then_some(self.base_url.as_str());
        void_gmail::auth::permission_warning(
            &self.http,
            base,
            &self.access_token,
            &crate::connector::PERMISSIONS,
            crate::connector::includes,
        )
        .await
    }

    pub fn new(access_token: &str) -> Self {
        Self::with_http(void_gmail::api::build_http_client(), access_token)
    }

    /// A client reusing an existing HTTP client (and its connection pool).
    pub fn with_http(http: reqwest::Client, access_token: &str) -> Self {
        Self {
            http,
            access_token: access_token.to_string(),
            base_url: DEFAULT_BASE_URL.to_string(),
            retry: RetryPolicy::default(),
        }
    }

    #[cfg(test)]
    pub fn with_base_url(access_token: &str, base_url: &str) -> Self {
        Self {
            http: void_gmail::api::build_http_client(),
            access_token: access_token.to_string(),
            base_url: base_url.to_string(),
            retry: RetryPolicy::fast(),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}/calendar/v3/{path}", self.base_url)
    }

    fn events_url(&self, calendar_id: &str) -> String {
        self.url(&format!("calendars/{}/events", urlencoded(calendar_id)))
    }

    fn event_url(&self, calendar_id: &str, event_id: &str) -> String {
        self.url(&format!(
            "calendars/{}/events/{}",
            urlencoded(calendar_id),
            urlencoded(event_id)
        ))
    }

    /// Send, check the status and return the response.
    ///
    /// Every request goes through here: Google error bodies are JSON objects
    /// and every response type is all-`Option`, so decoding without a status
    /// check turns `{"error":…}` into an empty, "successful" value.
    async fn send_ok(
        &self,
        req: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, CalendarError> {
        let resp = req
            .bearer_auth(&self.access_token)
            .send_retrying(&self.retry, None)
            .await?;
        Self::check(resp).await
    }

    /// [`Self::send_ok`] for `events.insert`, which Google cannot de-duplicate
    /// (it sends invitations): retried only when the failure proves the
    /// request was not processed (refused connection, 429, quota 403).
    async fn send_ok_once(
        &self,
        req: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, CalendarError> {
        let resp = req
            .bearer_auth(&self.access_token)
            .send_retrying_non_idempotent(&self.retry, None)
            .await?;
        Self::check(resp).await
    }

    async fn check(resp: reqwest::Response) -> Result<reqwest::Response, CalendarError> {
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let body = resp.text().await.unwrap_or_default();
        Err(CalendarError::Status {
            status,
            message: void_gmail::error::google_status_message(status, &body),
        })
    }

    /// [`Self::send_ok`] and decode the JSON body.
    async fn send_json<T: serde::de::DeserializeOwned>(
        &self,
        req: reqwest::RequestBuilder,
    ) -> Result<T, CalendarError> {
        Ok(self.send_ok(req).await?.json().await?)
    }

    pub async fn list_calendars(&self) -> Result<CalendarListResponse, CalendarError> {
        debug!("calendar: list_calendars");
        let resp: CalendarListResponse = self
            .send_json(self.http.get(self.url("users/me/calendarList")))
            .await?;
        let count = resp.items.as_ref().map(|i| i.len()).unwrap_or(0);
        debug!(count, "calendar: list_calendars ok");
        Ok(resp)
    }

    pub async fn list_events(
        &self,
        calendar_id: &str,
        time_min: Option<&str>,
        time_max: Option<&str>,
        sync_token: Option<&str>,
        page_token: Option<&str>,
    ) -> Result<EventListResponse, CalendarError> {
        debug!(
            calendar_id,
            time_min = ?time_min,
            time_max = ?time_max,
            "calendar: list_events"
        );
        let mut params: Vec<(&str, String)> = vec![("maxResults", "2500".into())];

        if let Some(st) = sync_token {
            // syncToken is incompatible with singleEvents, orderBy, timeMin, timeMax.
            // showDeleted must be true (default) to receive cancelled events.
            params.push(("syncToken", st.into()));
        } else {
            // singleEvents expands recurring instances for display; orderBy must not be
            // set — Google Calendar API does not return nextSyncToken when orderBy is used.
            params.push(("singleEvents", "true".into()));
            if let Some(t) = time_min {
                params.push(("timeMin", t.into()));
            }
            if let Some(t) = time_max {
                params.push(("timeMax", t.into()));
            }
        }
        if let Some(pt) = page_token {
            params.push(("pageToken", pt.into()));
        }

        let result = self
            .send_json::<EventListResponse>(
                self.http.get(self.events_url(calendar_id)).query(&params),
            )
            .await;
        let resp = match result {
            // 410 Gone on a token request: the token is dead, a full sync is
            // needed. Typed, so callers never match on display strings.
            Err(e) if sync_token.is_some() && e.status() == Some(reqwest::StatusCode::GONE) => {
                return Err(CalendarError::SyncTokenExpired)
            }
            other => other?,
        };
        let count = resp.items.as_ref().map(|i| i.len()).unwrap_or(0);
        let has_sync_token = resp.next_sync_token.is_some();
        let has_page_token = resp.next_page_token.is_some();
        debug!(
            count,
            has_sync_token, has_page_token, "calendar: list_events ok"
        );
        Ok(resp)
    }

    /// Unfiltered events.list for sync-token bootstrap (no timeMin/timeMax/singleEvents/orderBy).
    pub async fn list_events_sync_bootstrap(
        &self,
        calendar_id: &str,
        page_token: Option<&str>,
    ) -> Result<EventListResponse, CalendarError> {
        debug!(calendar_id, "calendar: list_events_sync_bootstrap");
        let mut params: Vec<(&str, String)> = vec![("maxResults", "2500".into())];
        if let Some(pt) = page_token {
            params.push(("pageToken", pt.into()));
        }
        let resp: EventListResponse = self
            .send_json(self.http.get(self.events_url(calendar_id)).query(&params))
            .await?;
        debug!(
            count = resp.items.as_ref().map(|i| i.len()).unwrap_or(0),
            has_sync_token = resp.next_sync_token.is_some(),
            has_page_token = resp.next_page_token.is_some(),
            "calendar: list_events_sync_bootstrap ok"
        );
        Ok(resp)
    }

    /// One page of `events.instances`: the occurrences of the recurring
    /// series `event_id` between `time_min` and `time_max`.
    pub async fn list_instances(
        &self,
        calendar_id: &str,
        event_id: &str,
        time_min: &str,
        time_max: &str,
        page_token: Option<&str>,
    ) -> Result<EventListResponse, CalendarError> {
        debug!(calendar_id, event_id, "calendar: list_instances");
        let mut params: Vec<(&str, String)> = vec![
            ("maxResults", "2500".into()),
            ("timeMin", time_min.into()),
            ("timeMax", time_max.into()),
        ];
        if let Some(pt) = page_token {
            params.push(("pageToken", pt.into()));
        }
        let url = format!("{}/instances", self.event_url(calendar_id, event_id));
        self.send_json(self.http.get(url).query(&params)).await
    }

    pub async fn insert_event(
        &self,
        calendar_id: &str,
        event: &InsertEventRequest,
        conference_data_version: Option<u32>,
        send_updates: Option<&str>,
    ) -> Result<GoogleCalendarEvent, CalendarError> {
        debug!(
            calendar_id,
            summary = event.summary.as_str(),
            "calendar: insert_event"
        );
        let mut req = self.http.post(self.events_url(calendar_id)).json(event);
        if let Some(v) = conference_data_version {
            req = req.query(&[("conferenceDataVersion", v.to_string())]);
        }
        if let Some(su) = send_updates {
            req = req.query(&[("sendUpdates", su)]);
        }
        let resp: GoogleCalendarEvent = self.send_ok_once(req).await?.json().await?;
        let event_id = resp.id.as_deref().unwrap_or("(none)");
        debug!(event_id, "calendar: insert_event ok");
        Ok(resp)
    }

    pub async fn get_event(
        &self,
        calendar_id: &str,
        event_id: &str,
    ) -> Result<GoogleCalendarEvent, CalendarError> {
        debug!(calendar_id, event_id, "calendar: get_event");
        let resp: GoogleCalendarEvent = self
            .send_json(self.http.get(self.event_url(calendar_id, event_id)))
            .await?;
        debug!(event_id, "calendar: get_event ok");
        Ok(resp)
    }

    pub async fn search_events(
        &self,
        calendar_id: &str,
        query: &str,
        time_min: Option<&str>,
        time_max: Option<&str>,
    ) -> Result<EventListResponse, CalendarError> {
        debug!(calendar_id, query, "calendar: search_events");
        let mut params: Vec<(&str, String)> = vec![
            ("singleEvents", "true".into()),
            ("orderBy", "startTime".into()),
            ("maxResults", "2500".into()),
            ("q", query.into()),
        ];
        if let Some(t) = time_min {
            params.push(("timeMin", t.into()));
        }
        if let Some(t) = time_max {
            params.push(("timeMax", t.into()));
        }
        let resp: EventListResponse = self
            .send_json(self.http.get(self.events_url(calendar_id)).query(&params))
            .await?;
        let count = resp.items.as_ref().map(|i| i.len()).unwrap_or(0);
        debug!(count, "calendar: search_events ok");
        Ok(resp)
    }

    pub async fn update_event(
        &self,
        calendar_id: &str,
        event_id: &str,
        update: &UpdateEventRequest,
        send_updates: Option<&str>,
    ) -> Result<GoogleCalendarEvent, CalendarError> {
        debug!(calendar_id, event_id, "calendar: update_event");
        let mut req = self
            .http
            .patch(self.event_url(calendar_id, event_id))
            .json(update);
        if let Some(su) = send_updates {
            req = req.query(&[("sendUpdates", su)]);
        }
        let resp: GoogleCalendarEvent = self.send_json(req).await?;
        debug!(event_id, "calendar: update_event ok");
        Ok(resp)
    }

    pub async fn freebusy(
        &self,
        time_min: &str,
        time_max: &str,
        emails: &[String],
    ) -> Result<FreeBusyResponse, CalendarError> {
        debug!(
            time_min,
            time_max,
            attendees = emails.len(),
            "calendar: freebusy"
        );
        let items: Vec<serde_json::Value> = emails
            .iter()
            .map(|e| serde_json::json!({ "id": e }))
            .collect();
        let body = serde_json::json!({
            "timeMin": time_min,
            "timeMax": time_max,
            "items": items,
        });
        let resp: FreeBusyResponse = self
            .send_json(self.http.post(self.url("freeBusy")).json(&body))
            .await?;
        debug!(calendars = resp.calendars.len(), "calendar: freebusy ok");
        Ok(resp)
    }

    pub async fn delete_event(
        &self,
        calendar_id: &str,
        event_id: &str,
        send_updates: Option<&str>,
    ) -> Result<(), CalendarError> {
        debug!(calendar_id, event_id, "calendar: delete_event");
        let mut req = self.http.delete(self.event_url(calendar_id, event_id));
        if let Some(su) = send_updates {
            req = req.query(&[("sendUpdates", su)]);
        }
        self.send_ok(req).await?;
        debug!(event_id, "calendar: delete_event ok");
        Ok(())
    }
}

impl CalendarApiClient {
    /// `events.watch`: ask Google to POST to `address` whenever an event of
    /// `calendar_id` changes. `channel_id` and `token` are ours (random); Google
    /// echoes them in the `X-Goog-Channel-ID` / `X-Goog-Channel-Token` headers
    /// of every notification.
    ///
    /// Sent at most once (a repeat would open a second channel, or be
    /// refused as a duplicate id): retried only when Google did not process it.
    pub async fn watch_events(
        &self,
        calendar_id: &str,
        channel_id: &str,
        token: &str,
        address: &str,
    ) -> Result<WatchChannel, CalendarError> {
        debug!(calendar_id, channel_id, "calendar: watch_events");
        let body = WatchRequest {
            id: channel_id,
            kind: "web_hook",
            address,
            token,
        };
        let url = format!("{}/watch", self.events_url(calendar_id));
        let resp: WatchChannel = self
            .send_ok_once(self.http.post(url).json(&body))
            .await?
            .json()
            .await?;
        debug!(calendar_id, expiration = ?resp.expiration, "calendar: watch_events ok");
        Ok(resp)
    }

    /// `channels.stop`: end a notification channel. Google answers 404 for
    /// a channel that already expired; that counts as stopped.
    pub async fn stop_channel(
        &self,
        channel_id: &str,
        resource_id: &str,
    ) -> Result<(), CalendarError> {
        debug!(channel_id, "calendar: stop_channel");
        let body = serde_json::json!({ "id": channel_id, "resourceId": resource_id });
        match self
            .send_ok(self.http.post(self.url("channels/stop")).json(&body))
            .await
        {
            Ok(_) => Ok(()),
            Err(e) if e.status() == Some(reqwest::StatusCode::NOT_FOUND) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// Percent-encode one path segment. Ids come from CLI / MCP arguments: an id
/// containing `/`, `?` or `%` must not change the endpoint that is called.
fn urlencoded(s: &str) -> String {
    urlencoding::encode(s).into_owned()
}
