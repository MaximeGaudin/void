use tracing::{debug, info, warn};

use void_core::db::Database;
use void_core::models::CalendarEvent;

use super::attendees::{build_attendee_list, build_response_attendees, find_self_attendee};
use super::mapping::{external_event_id, map_event};
use super::types::{CalendarConnector, CreateEventParams, UpdateEventParams};
use crate::api::{
    AttendeeRequest, CalendarApiClient, ConferenceDataRequest, ConferenceSolutionKey,
    CreateConferenceRequest, EventDateTimeRequest, GoogleCalendarEvent, InsertEventRequest,
    UpdateEventRequest,
};

impl CalendarConnector {
    pub async fn create_event(
        &self,
        params: &CreateEventParams<'_>,
        db: &Database,
    ) -> anyhow::Result<CalendarEvent> {
        let api = self.get_client().await?;

        let cal_id = self.default_calendar();
        info!(connection_id = %self.connection_id, title = %params.title, calendar_id = %cal_id, "creating Calendar event");

        let attendee_list = build_attendee_list(&self.connection_id, params.attendees);
        let request = insert_request(params, attendee_list);

        let conference_version = if params.meet { Some(1) } else { None };
        let send_notif = if request.attendees.is_some() {
            Some("all")
        } else {
            None
        };
        let resp = api
            .insert_event(cal_id, &request, conference_version, send_notif)
            .await?;

        debug!(connection_id = %self.connection_id, event_id = ?resp.id, "Calendar event created");

        let cal_event = stored_event(&resp, &self.connection_id, cal_id)?;

        db.upsert_event(&cal_event)?;
        Ok(cal_event)
    }

    pub async fn update_event(
        &self,
        params: &UpdateEventParams<'_>,
        db: &Database,
    ) -> anyhow::Result<CalendarEvent> {
        let api = self.get_client().await?;
        let event_id = external_event_id(&self.connection_id, params.event_id);
        let cal_id = self.calendar_of(db, event_id);
        let cal_id = cal_id.as_str();
        info!(connection_id = %self.connection_id, event_id, "updating Calendar event");

        let update = update_request(params);

        let resp = api
            .update_event(cal_id, event_id, &update, params.send_updates)
            .await?;
        let cal_event = stored_event(&resp, &self.connection_id, cal_id)?;
        db.upsert_event(&cal_event)?;
        Ok(cal_event)
    }

    pub async fn delete_event(
        &self,
        event_id: &str,
        send_updates: Option<&str>,
    ) -> anyhow::Result<()> {
        let api = self.get_client().await?;
        let event_id = external_event_id(&self.connection_id, event_id);
        let store = self.open_store();
        let cal_id = match &store {
            Some(db) => self.calendar_of(db, event_id),
            None => self.default_calendar().to_string(),
        };
        info!(connection_id = %self.connection_id, event_id, calendar_id = %cal_id, "deleting Calendar event");
        api.delete_event(&cal_id, event_id, send_updates).await?;
        // Drop the local row now instead of waiting for the next poll.
        if let Some(db) = store {
            // The event is deleted: a failure here leaves the row to that poll.
            if let Err(e) = self.remove_event(&api, &db, &cal_id, event_id).await {
                warn!(connection_id = %self.connection_id, event_id, "deleted event still in the store: {e}");
            }
        }
        Ok(())
    }

    /// The first configured calendar: where new events go.
    fn default_calendar(&self) -> &str {
        self.calendar_ids
            .first()
            .map(|s| s.as_str())
            .unwrap_or("primary")
    }

    /// The calendar a stored event was synced from (its `calendar_name`),
    /// else the default calendar. Updating or deleting an event of a second
    /// calendar through the first one answers 404.
    pub(crate) fn calendar_of(&self, db: &Database, event_id: &str) -> String {
        db.list_events(
            None,
            None,
            Some(&self.connection_id),
            Some(crate::CONNECTOR_ID),
            i64::MAX,
        )
        .ok()
        .and_then(|events| {
            events
                .into_iter()
                .find(|e| e.connection_id == self.connection_id && e.external_id == event_id)
        })
        .and_then(|e| e.calendar_name)
        .filter(|c| self.calendar_ids.iter().any(|id| id == c))
        .unwrap_or_else(|| self.default_calendar().to_string())
    }

    fn open_store(&self) -> Option<Database> {
        let path = self.store_path.join("void.db");
        path.exists().then(|| Database::open(&path).ok()).flatten()
    }

    /// RSVP to an event as the calendar owner.
    ///
    /// `event_id` may be the void id or the Google id. The owner is found on
    /// the guest list (`email` override, else `self: true`, else the primary
    /// calendar id); the call fails rather than adding a new attendee.
    pub async fn respond_to_event(
        &self,
        event_id: &str,
        email: Option<&str>,
        status: &str,
        comment: Option<&str>,
        db: &Database,
    ) -> anyhow::Result<CalendarEvent> {
        let api = self.get_client().await?;
        let event_id = external_event_id(&self.connection_id, event_id);
        let cal_id = self.calendar_of(db, event_id);
        let cal_id = cal_id.as_str();
        info!(connection_id = %self.connection_id, event_id, status, "responding to Calendar event");

        let (_event, resp) =
            respond_with_client(&api, cal_id, event_id, email, status, comment).await?;
        let cal_event = stored_event(&resp, &self.connection_id, cal_id)?;
        db.upsert_event(&cal_event)?;
        Ok(cal_event)
    }

    /// Bring the local `events` table up to date before a read: one
    /// `events.list?syncToken=` per configured calendar (bootstrapping any
    /// calendar that has none). `void calendar` reads only the store, so a
    /// caller that wants fresh data without waiting for the next background
    /// poll calls this first. Errors leave the store as it was; the caller
    /// can still read the (possibly stale) local data.
    pub async fn refresh(&self, db: &Database) -> anyhow::Result<()> {
        self.incremental_sync(db).await
    }

    /// Events matching `query` in every calendar, and a message for each
    /// calendar that could not be searched. An error when none could.
    pub async fn search_events(
        &self,
        query: &str,
        time_min: Option<&str>,
        time_max: Option<&str>,
        db: &Database,
    ) -> anyhow::Result<(Vec<CalendarEvent>, Vec<String>)> {
        let api = self.get_client().await?;
        let mut results = Vec::new();
        let mut errors = Vec::new();

        for cal_id in &self.calendar_ids {
            let resp = match api.search_events(cal_id, query, time_min, time_max).await {
                Ok(resp) => resp,
                Err(e) => {
                    errors.push(format!("{cal_id}: {e}"));
                    continue;
                }
            };
            if let Some(events) = &resp.items {
                for event in events {
                    if let Some(cal_event) = map_event(event, &self.connection_id, cal_id) {
                        db.upsert_event(&cal_event)?;
                        results.push(cal_event);
                    }
                }
            }
        }

        if errors.len() == self.calendar_ids.len() {
            anyhow::bail!("{}", errors.join("; "));
        }
        Ok((results, errors))
    }

    pub async fn list_calendars(&self) -> anyhow::Result<Vec<crate::api::CalendarListEntry>> {
        let api = self.get_client().await?;
        let resp = api.list_calendars().await?;
        Ok(resp.items.unwrap_or_default())
    }

    pub async fn check_availability(
        &self,
        time_min: &str,
        time_max: &str,
        emails: &[String],
    ) -> anyhow::Result<crate::api::FreeBusyResponse> {
        let api = self.get_client().await?;
        api.freebusy(time_min, time_max, emails)
            .await
            .map_err(Into::into)
    }
}

/// Map Google's answer to a stored event. A 2xx answer without an event id
/// is not a confirmation: report it instead of inventing a placeholder row.
fn stored_event(
    resp: &GoogleCalendarEvent,
    connection_id: &str,
    cal_id: &str,
) -> anyhow::Result<CalendarEvent> {
    map_event(resp, connection_id, cal_id)
        .ok_or_else(|| anyhow::anyhow!("Google Calendar answered without an event id"))
}

/// Build the events.insert body. Optional fields left `None` are not sent.
pub(crate) fn insert_request(
    params: &CreateEventParams<'_>,
    attendees: Option<Vec<AttendeeRequest>>,
) -> InsertEventRequest {
    let conference_data = params.meet.then(|| ConferenceDataRequest {
        create_request: CreateConferenceRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            conference_solution_key: ConferenceSolutionKey {
                key_type: "hangoutsMeet".to_string(),
            },
        },
    });

    InsertEventRequest {
        summary: params.title.to_string(),
        description: params.description.map(str::to_string),
        start: EventDateTimeRequest {
            date_time: params.start.to_string(),
            time_zone: "UTC".to_string(),
        },
        end: EventDateTimeRequest {
            date_time: params.end.to_string(),
            time_zone: "UTC".to_string(),
        },
        attendees,
        conference_data,
        visibility: params.visibility.map(str::to_string),
        transparency: params.transparency.map(str::to_string),
    }
}

/// Build the events.patch body. Only the fields set in `params` are sent.
pub(crate) fn update_request(params: &UpdateEventParams<'_>) -> UpdateEventRequest {
    let date_time = |s: &str| EventDateTimeRequest {
        date_time: s.to_string(),
        time_zone: "UTC".to_string(),
    };
    UpdateEventRequest {
        summary: params.title.map(str::to_string),
        description: params.description.map(str::to_string),
        location: None,
        start: params.start.map(date_time),
        end: params.end.map(date_time),
        attendees: None,
        visibility: params.visibility.map(str::to_string),
        transparency: params.transparency.map(str::to_string),
    }
}

/// Fetch `event_id`, set the owner's response and PATCH the attendee list.
/// Returns the event as fetched and the updated event.
pub(crate) async fn respond_with_client(
    api: &CalendarApiClient,
    cal_id: &str,
    event_id: &str,
    email: Option<&str>,
    status: &str,
    comment: Option<&str>,
) -> anyhow::Result<(GoogleCalendarEvent, GoogleCalendarEvent)> {
    let event = api.get_event(cal_id, event_id).await?;
    let attendees = event.attendees.as_deref().unwrap_or_default();

    let mut me = find_self_attendee(attendees, email, None);
    if me.is_none() && email.is_none() {
        // No `self` flag on the guest list: fall back to the account email,
        // which is the primary calendar's id.
        let account = api
            .list_calendars()
            .await?
            .items
            .unwrap_or_default()
            .into_iter()
            .find(|c| c.primary == Some(true))
            .map(|c| c.id);
        me = find_self_attendee(attendees, None, account.as_deref());
    }
    let Some(me) = me else {
        anyhow::bail!(
            "not an attendee of event \"{}\"{}: nothing to respond to",
            event.summary.as_deref().unwrap_or(event_id),
            email.map(|e| format!(" as {e}")).unwrap_or_default(),
        );
    };
    debug!(event_id, attendee = %me, status, "calendar: responding as attendee");

    let update = UpdateEventRequest {
        attendees: Some(build_response_attendees(attendees, &me, status, comment)),
        ..Default::default()
    };
    let resp = api
        .update_event(cal_id, event_id, &update, Some("all"))
        .await?;
    Ok((event, resp))
}
