use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use void_core::db::Database;
use void_core::models::{Conversation, ConversationKind, Message};
use void_core::poll::{fatal, run_polling, PollContext, PollHealth, PollOutcome, PollSpec};
use void_core::progress::BackfillProgress;

use crate::api::{CirclebackClient, Meeting, RejectedKey, TranscriptTurn};
use crate::CONNECTOR_ID;

/// Meetings created before this many days ago are not re-checked on regular
/// polls: Circleback publishes notes within minutes, and action-item edits on
/// old meetings are not worth a full history walk every poll.
const RECHECK_WINDOW_DAYS: i64 = 14;

const STATE_LAST_POLL: &str = "last_poll_at";

/// `<created>:<deadline>`: the oldest meeting that failed to import. Later
/// polls look back to it, until the deadline.
const STATE_RETRY: &str = "retry_from";
/// How long a failed meeting is retried: one that always fails must not make
/// every poll read the whole history.
const RETRY_SECS: i64 = 2 * 86_400;

/// What one Circleback connection imports.
pub(super) struct Import<'a> {
    pub connection_id: &'a str,
    pub backfill_days: u32,
    pub include_transcript: bool,
}

/// Poll Circleback every `poll_interval_secs` on the shared loop
/// (`void_core::poll`). A rejected API key ends the loop with an error.
pub(super) async fn run_sync(
    db: &Arc<Database>,
    client: &CirclebackClient,
    import: &Import<'_>,
    poll_interval_secs: u64,
    health: PollHealth,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    let connection_id = import.connection_id;
    info!(
        connection_id,
        backfill_days = import.backfill_days,
        "starting Circleback sync"
    );
    let spec = PollSpec::new(
        format!("circleback:{connection_id}"),
        Duration::from_secs(poll_interval_secs),
    )
    .persist_in(Arc::clone(db), connection_id);
    run_polling(spec, cancel, health, |ctx: PollContext| async move {
        sync_once(client, db, import, &ctx.cancel, ctx.catching_up)
            .await
            .map_err(|e| if e.is::<RejectedKey>() { fatal(e) } else { e })?;
        Ok(PollOutcome::Continue)
    })
    .await
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct SyncStats {
    pub seen: u64,
    pub imported: u64,
    pub transcript_turns: u64,
}

/// Walk `/meetings` newest-first until the backfill / re-check horizon and
/// import every meeting whose `updatedAt` differs from what we stored.
/// One Circleback poll (the first one walks `backfill_days` of meetings).
///
/// The first poll of a connection stores what is already there (history,
/// not news): it runs inside `without_hooks` so no `new_message` hook fires
/// for it (CORE-04).
pub(super) async fn sync_once(
    client: &CirclebackClient,
    db: &Arc<Database>,
    import: &Import<'_>,
    cancel: &CancellationToken,
    show_progress: bool,
) -> anyhow::Result<SyncStats> {
    let first_run = db
        .get_sync_state(import.connection_id, STATE_LAST_POLL)?
        .is_none();
    let poll = sync_once_stored(client, db, import, cancel, show_progress);
    if first_run {
        void_core::hooks::without_hooks(poll).await
    } else {
        poll.await
    }
}

async fn sync_once_stored(
    client: &CirclebackClient,
    db: &Arc<Database>,
    import: &Import<'_>,
    cancel: &CancellationToken,
    show_progress: bool,
) -> anyhow::Result<SyncStats> {
    let Import {
        connection_id,
        backfill_days,
        include_transcript,
    } = *import;
    let now = chrono::Utc::now().timestamp();
    let backfill_cutoff = (backfill_days > 0).then(|| now - i64::from(backfill_days) * 86_400);
    let last_poll: Option<i64> = db
        .get_sync_state(connection_id, STATE_LAST_POLL)?
        .and_then(|v| v.parse().ok());
    // After the first run only look back a bounded window for late notes.
    let horizon = match (backfill_cutoff, last_poll) {
        (Some(cut), Some(last)) => Some(cut.max(last - RECHECK_WINDOW_DAYS * 86_400)),
        (Some(cut), None) => Some(cut),
        (None, Some(last)) => Some(last - RECHECK_WINDOW_DAYS * 86_400),
        (None, None) => None,
    };
    let retry: Option<(i64, i64)> = db
        .get_sync_state(connection_id, STATE_RETRY)?
        .and_then(|v| {
            let (from, deadline) = v.split_once(':')?;
            Some((from.parse().ok()?, deadline.parse().ok()?))
        });
    let horizon = match retry {
        Some((from, deadline)) if now < deadline => horizon
            .map(|h| h.min(from))
            .map(|h| backfill_cutoff.map_or(h, |cut| h.max(cut))),
        _ => horizon,
    };
    let mut oldest_failed: Option<i64> = None;

    let mut progress = show_progress.then(|| {
        BackfillProgress::new(&format!("circleback:{connection_id}"), "meetings")
            .with_secondary("imported")
    });

    let mut stats = SyncStats::default();
    let mut cursor: Option<String> = None;
    // Set when the walk reached the horizon or the last page. A cancelled
    // walk must not record `last_poll_at`: the next one would only look back
    // 14 days and never import the rest of the history.
    let mut complete = false;
    let mut listed: std::collections::HashSet<String> = Default::default();
    'pages: loop {
        if cancel.is_cancelled() {
            break;
        }
        let page = client.list_meetings(cursor.as_deref()).await?;
        if let Some(ref mut p) = progress {
            p.inc_page();
        }
        for meeting in &page.meetings {
            if cancel.is_cancelled() {
                break 'pages;
            }
            let created = parse_ts(&meeting.created_at).unwrap_or(now);
            if horizon.is_some_and(|h| created < h) {
                complete = true;
                break 'pages;
            }
            stats.seen += 1;
            listed.insert(meeting.id.to_string());
            if let Some(ref mut p) = progress {
                p.inc(1);
            }
            match import_meeting(client, db, connection_id, meeting, include_transcript).await {
                Ok(Some(turns)) => {
                    stats.imported += 1;
                    stats.transcript_turns += turns;
                    if let Some(ref mut p) = progress {
                        p.inc_secondary(1);
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    warn!(connection_id, meeting = %meeting.id, error = %e, "failed to import meeting");
                    oldest_failed = Some(oldest_failed.map_or(created, |t| t.min(created)));
                }
            }
        }
        match page.next_cursor {
            Some(next) if !page.meetings.is_empty() => cursor = Some(next),
            _ => {
                complete = !cancel.is_cancelled();
                break;
            }
        }
    }

    if let Some(p) = progress {
        p.finish();
    }
    if complete {
        // The horizon only moves forward: older meetings are not read again.
        db.retain_sync_state(connection_id, |key| {
            ["meeting:", "transcript:"]
                .iter()
                .find_map(|prefix| key.strip_prefix(prefix))
                .is_none_or(|id| listed.contains(id))
        })?;
        match oldest_failed {
            Some(from) => {
                let deadline = retry.map_or(now + RETRY_SECS, |(_, deadline)| deadline);
                db.set_sync_state(connection_id, STATE_RETRY, &format!("{from}:{deadline}"))?;
            }
            None => {
                db.retain_sync_state(connection_id, |key| key != STATE_RETRY)?;
            }
        }
        db.set_sync_state(connection_id, STATE_LAST_POLL, &now.to_string())?;
    }
    info!(
        connection_id,
        seen = stats.seen,
        imported = stats.imported,
        turns = stats.transcript_turns,
        "Circleback sync done"
    );
    Ok(stats)
}

/// Import one meeting. Returns `Some(transcript turns written)` when the
/// meeting was (re)written, `None` when it was up to date or not processed yet.
async fn import_meeting(
    client: &CirclebackClient,
    db: &Arc<Database>,
    connection_id: &str,
    meeting: &Meeting,
    include_transcript: bool,
) -> anyhow::Result<Option<u64>> {
    if !meeting.is_processed() {
        // Recording still being processed: come back on a later poll.
        return Ok(None);
    }
    let version_key = format!("meeting:{}", meeting.id);
    if db.get_sync_state(connection_id, &version_key)?.as_deref() == Some(meeting.version()) {
        return Ok(None);
    }

    let conv = build_conversation(meeting, connection_id);
    db.upsert_conversation(&conv)?;
    // The notes message is the meeting's one event for `new_message` hooks;
    // the action items and transcript belong to it and are stored quietly.
    db.upsert_message(&build_notes_message(meeting, connection_id, &conv.id))?;
    if let Some(actions) = build_action_items_message(meeting, connection_id, &conv.id) {
        void_core::hooks::without_hooks_sync(|| db.upsert_message(&actions))?;
    }

    let mut turns_written = 0u64;
    let transcript_key = format!("transcript:{}", meeting.id);
    if include_transcript && db.get_sync_state(connection_id, &transcript_key)?.is_none() {
        let turns = client.transcript(&meeting.id).await?;
        // The notes message above is the meeting's event; transcript chunks
        // are part of it and must not wake a hook each.
        let chunks = build_transcript_messages(meeting, &turns, connection_id, &conv.id);
        void_core::hooks::without_hooks_sync(|| db.upsert_messages(&chunks))?;
        turns_written += chunks.len() as u64;
        db.set_sync_state(connection_id, &transcript_key, &turns.len().to_string())?;
    }

    db.set_sync_state(connection_id, &version_key, meeting.version())?;
    Ok(Some(turns_written))
}

fn parse_ts(iso: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(iso)
        .ok()
        .map(|d| d.timestamp())
}

fn meeting_start(meeting: &Meeting) -> i64 {
    parse_ts(&meeting.created_at).unwrap_or_else(|| chrono::Utc::now().timestamp())
}

fn meeting_end(meeting: &Meeting) -> i64 {
    meeting_start(meeting) + meeting.duration.unwrap_or(0.0).round() as i64
}

fn meeting_title(meeting: &Meeting) -> String {
    meeting
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or("Untitled meeting")
        .to_string()
}

fn attendee_names(meeting: &Meeting) -> Vec<String> {
    meeting
        .attendees
        .iter()
        .filter_map(|a| {
            a.name
                .as_deref()
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .map(String::from)
                .or_else(|| a.email.clone())
        })
        .collect()
}

fn attendees_json(meeting: &Meeting) -> serde_json::Value {
    serde_json::Value::Array(
        meeting
            .attendees
            .iter()
            .map(|a| {
                serde_json::json!({
                    "name": a.name,
                    "email": a.email,
                    "title": a.title,
                    "company": a.company_name,
                    "organizer": a.is_calendar_event_organizer.unwrap_or(false),
                })
            })
            .collect(),
    )
}

fn base_message(meeting: &Meeting, connection_id: &str, conv_id: &str, suffix: &str) -> Message {
    Message {
        sender: "circleback".to_string(),
        sender_name: Some("Circleback".to_string()),
        timestamp: meeting_end(meeting),
        // Every message of a meeting shares one context: the inbox shows one
        // row per meeting, `void messages` shows notes + transcript together.
        context_id: Some(meeting.id.clone()),
        ..Message::new(
            CONNECTOR_ID,
            connection_id,
            conv_id,
            format!("{connection_id}-{}-{suffix}", meeting.id),
            format!("{CONNECTOR_ID}_{connection_id}_{}_{suffix}", meeting.id),
        )
    }
}

pub fn build_conversation(meeting: &Meeting, connection_id: &str) -> Conversation {
    Conversation {
        id: format!("{connection_id}-{}", meeting.id),
        connection_id: connection_id.to_string(),
        connector: CONNECTOR_ID.to_string(),
        external_id: meeting.id.clone(),
        name: Some(meeting_title(meeting)),
        kind: ConversationKind::Group,
        last_message_at: Some(meeting_end(meeting)),
        unread_count: None,
        is_muted: false,
        metadata: Some(serde_json::json!({
            "meeting_id": meeting.id,
            "url": meeting.url,
            "started_at": meeting.created_at,
            "duration_secs": meeting.duration,
            "attendees": attendees_json(meeting),
            "ical_uid": meeting.ical_uid,
            "recording_url": meeting.recording_url,
            "tags": meeting.tags,
            "calendar_event": meeting.calendar_event,
        })),
    }
}

/// The AI notes: one message per meeting, timestamped at the end of the
/// meeting so it is the newest item of the context (the inbox representative).
pub fn build_notes_message(meeting: &Meeting, connection_id: &str, conv_id: &str) -> Message {
    let title = meeting_title(meeting);
    let minutes = meeting.duration.map(|d| (d / 60.0).round() as i64);
    let mut header = vec![title.clone()];
    let mut facts = Vec::new();
    if let Some(m) = minutes {
        facts.push(format!("{m} min"));
    }
    let names = attendee_names(meeting);
    if !names.is_empty() {
        facts.push(names.join(", "));
    }
    if !facts.is_empty() {
        header.push(facts.join(" · "));
    }
    if let Some(url) = meeting.url.as_deref().filter(|u| !u.is_empty()) {
        header.push(url.to_string());
    }
    let notes = meeting
        .notes
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or("(no notes)");
    let body = format!("{}\n\n{notes}", header.join("\n"));

    let mut msg = base_message(meeting, connection_id, conv_id, "notes");
    msg.timestamp = meeting_end(meeting) + 2;
    msg.body = Some(body);
    msg.metadata = Some(serde_json::json!({
        "kind": "notes",
        "meeting_id": meeting.id,
        "title": title,
        "url": meeting.url,
        "started_at": meeting.created_at,
        "duration_secs": meeting.duration,
        "attendees": attendees_json(meeting),
        "action_items": meeting.action_items.len(),
        "recording_url": meeting.recording_url,
    }));
    msg
}

/// Action items as a checklist; `None` when the meeting has none.
pub fn build_action_items_message(
    meeting: &Meeting,
    connection_id: &str,
    conv_id: &str,
) -> Option<Message> {
    if meeting.action_items.is_empty() {
        return None;
    }
    let mut lines = vec![format!("Action items ({})", meeting.action_items.len())];
    let mut items = Vec::new();
    for item in &meeting.action_items {
        let title = item
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or("(untitled)");
        let who = item
            .assignee
            .as_ref()
            .and_then(|a| a.name.clone().or_else(|| a.email.clone()));
        let mut line = format!("- [{}] {title}", if item.is_done() { "x" } else { " " });
        if let Some(who) = &who {
            line.push_str(&format!(" — {who}"));
        }
        lines.push(line);
        items.push(serde_json::json!({
            "id": item.id,
            "title": title,
            "description": item.description,
            "status": item.status,
            "done": item.is_done(),
            "assignee": who,
            "assignee_email": item.assignee.as_ref().and_then(|a| a.email.clone()),
        }));
    }
    let mut msg = base_message(meeting, connection_id, conv_id, "actions");
    msg.timestamp = meeting_end(meeting) + 1;
    msg.body = Some(lines.join("\n"));
    msg.metadata = Some(serde_json::json!({
        "kind": "action_items",
        "meeting_id": meeting.id,
        "items": items,
    }));
    Some(msg)
}

/// A transcript chunk closes once it spans this much of the recording...
const CHUNK_SPAN_SECS: f64 = 5.0 * 60.0;
/// ...or holds this many characters of speech.
const CHUNK_MAX_CHARS: usize = 4_000;

/// The transcript as a few messages of consecutive turns (about five minutes
/// of recording each), one `[mm:ss] Speaker: text` line per turn.
///
/// One message per spoken turn made a one-hour meeting hundreds of rows (and,
/// before hooks learnt about backfills, hundreds of hook runs). One message
/// for the whole transcript would keep search matching, but every hit would
/// be the entire meeting and the result would not say where in it the words
/// were said. Five-minute chunks keep a search hit local, dated at the moment
/// it was said and attributed to the speakers of that stretch, with ~20x
/// fewer rows.
pub fn build_transcript_messages(
    meeting: &Meeting,
    turns: &[TranscriptTurn],
    connection_id: &str,
    conv_id: &str,
) -> Vec<Message> {
    let start = meeting_start(meeting);
    let mut chunks: Vec<Vec<(usize, f64, &str, &str)>> = Vec::new();
    let mut chars = 0usize;
    for (i, turn) in turns.iter().enumerate() {
        let text = turn.text.trim();
        if text.is_empty() {
            continue;
        }
        let offset = turn.timestamp.unwrap_or(0.0).max(0.0);
        let speaker = turn
            .speaker
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Unknown speaker");
        let full = chunks.last().is_some_and(|chunk| {
            let first = chunk[0].1;
            offset - first >= CHUNK_SPAN_SECS || chars + text.len() > CHUNK_MAX_CHARS
        });
        if full || chunks.is_empty() {
            chunks.push(Vec::new());
            chars = 0;
        }
        chars += text.len();
        chunks
            .last_mut()
            .expect("a chunk was just pushed")
            .push((i, offset, speaker, text));
    }

    chunks
        .iter()
        .enumerate()
        .map(|(n, chunk)| {
            let first_offset = chunk[0].1;
            let mut speakers: Vec<&str> = Vec::new();
            for (_, _, speaker, _) in chunk {
                if !speakers.contains(speaker) {
                    speakers.push(speaker);
                }
            }
            let body = chunk
                .iter()
                .map(|(_, offset, speaker, text)| {
                    let secs = offset.floor() as i64;
                    format!("[{:02}:{:02}] {speaker}: {text}", secs / 60, secs % 60)
                })
                .collect::<Vec<_>>()
                .join("\n");
            let mut msg = base_message(meeting, connection_id, conv_id, &format!("tc{n}"));
            if let [only] = speakers.as_slice() {
                msg.sender = only.to_string();
                msg.sender_name = Some(only.to_string());
            } else {
                msg.sender_name = Some(speakers.join(", "));
            }
            msg.body = Some(body);
            msg.timestamp = start + first_offset.floor() as i64;
            msg.metadata = Some(serde_json::json!({
                "kind": "transcript",
                "meeting_id": meeting.id,
                "chunk": n,
                "first_turn": chunk[0].0,
                "last_turn": chunk[chunk.len() - 1].0,
                "offset_secs": first_offset,
                "speakers": speakers,
            }));
            msg
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod poll_tests {
    use super::*;
    use void_core::test_fixtures::hooks::counting_hook_runner;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    pub(crate) fn meeting_json(id: &str, created: &str, updated: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id, "name": "Weekly", "createdAt": created, "updatedAt": updated,
            "duration": 1800.0, "notes": "Summary",
            "actionItems": [{"id": 1, "title": "Ship"}]
        })
    }

    pub(crate) async fn mount_meetings(server: &MockServer, meetings: Vec<serde_json::Value>) {
        Mock::given(method("GET"))
            .and(path("/meetings"))
            .respond_with(ResponseTemplate::new(200).set_body_json(meetings))
            .mount(server)
            .await;
    }

    pub(crate) fn client(server: &MockServer) -> CirclebackClient {
        CirclebackClient::with_base_url("k", server.uri())
    }

    pub(crate) const IMPORT: Import<'static> = Import {
        connection_id: "cb",
        backfill_days: 30,
        include_transcript: true,
    };

    /// CORE-04: the first sync walks `backfill_days` of meetings without
    /// firing any hook.
    #[tokio::test]
    async fn the_backfill_is_stored_without_hooks() {
        let server = MockServer::start().await;
        let created = chrono::Utc::now().to_rfc3339();
        mount_meetings(&server, vec![meeting_json("m1", &created, "v1")]).await;
        let db = Arc::new(Database::open_in_memory().unwrap());
        let (runner, runs) = counting_hook_runner();
        db.set_hook_runner(runner);

        sync_once(
            &client(&server),
            &db,
            &IMPORT,
            &CancellationToken::new(),
            false,
        )
        .await
        .unwrap();
        assert!(db.message_exists("cb", "circleback_cb_m1_notes").unwrap());
        assert!(runs.settled_runs().await.is_empty());
    }

    /// POLL-13: a first sync cancelled after the first page does not record
    /// `last_poll_at`; the next sync walks the rest of the history.
    #[tokio::test]
    async fn a_cancelled_first_sync_resumes_the_history() {
        let server = MockServer::start().await;
        let recent = chrono::Utc::now().to_rfc3339();
        let older = (chrono::Utc::now() - chrono::Duration::days(20)).to_rfc3339();
        Mock::given(method("GET"))
            .and(path("/meetings"))
            .and(wiremock::matchers::query_param_is_missing("cursor"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(vec![meeting_json("m1", &recent, "v1")])
                    .insert_header("link", "</api/meetings?cursor=p2>; rel=\"next\""),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/meetings"))
            .and(wiremock::matchers::query_param("cursor", "p2"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(vec![meeting_json("m2", &older, "v1")]),
            )
            .mount(&server)
            .await;
        let db = Arc::new(Database::open_in_memory().unwrap());
        let import = Import {
            include_transcript: false,
            ..IMPORT
        };

        let cancel = CancellationToken::new();
        let stop = async {
            while !db.message_exists("cb", "circleback_cb_m1_notes").unwrap() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            cancel.cancel();
        };
        let c = client(&server);
        let (first, ()) = tokio::join!(sync_once(&c, &db, &import, &cancel, false), stop);
        first.unwrap();
        assert!(!db.message_exists("cb", "circleback_cb_m2_notes").unwrap());
        assert!(db.get_sync_state("cb", STATE_LAST_POLL).unwrap().is_none());

        sync_once(
            &client(&server),
            &db,
            &import,
            &CancellationToken::new(),
            false,
        )
        .await
        .unwrap();
        assert!(db.message_exists("cb", "circleback_cb_m2_notes").unwrap());
    }

    /// GP-13: a meeting older than the re-check window, whose transcript
    /// failed during the first sync, is imported by a later one, but not
    /// retried for ever.
    #[tokio::test]
    async fn a_failed_import_of_an_old_meeting_is_retried_for_a_while() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let older = (chrono::Utc::now() - chrono::Duration::days(20)).to_rfc3339();
        let transcripts = |answer: ResponseTemplate| {
            let (db, older) = (db.clone(), older.clone());
            async move {
                let server = MockServer::start().await;
                mount_meetings(&server, vec![meeting_json("m1", &older, "v1")]).await;
                Mock::given(path("/meeting/m1/transcript"))
                    .respond_with(answer)
                    .mount(&server)
                    .await;
                let cancel = CancellationToken::new();
                sync_once(&client(&server), &db, &IMPORT, &cancel, false)
                    .await
                    .unwrap();
                let requests = server.received_requests().await.unwrap();
                requests
                    .iter()
                    .any(|r| r.url.path().ends_with("/transcript"))
            }
        };
        let turns = serde_json::json!([{"speaker": "Ada", "text": "One", "timestamp": 1.0}]);
        let ok = ResponseTemplate::new(200).set_body_json(turns);

        assert!(transcripts(ResponseTemplate::new(400)).await);
        assert!(!db.message_exists("cb", "circleback_cb_m1_tc0").unwrap());
        let retry = db.get_sync_state("cb", STATE_RETRY).unwrap().unwrap();

        // Past the deadline, the old meeting is left alone.
        let (from, _) = retry.split_once(':').unwrap();
        db.set_sync_state("cb", STATE_RETRY, &format!("{from}:1"))
            .unwrap();
        assert!(!transcripts(ok.clone()).await);
        assert_eq!(db.get_sync_state("cb", STATE_RETRY).unwrap(), None);

        db.set_sync_state("cb", STATE_RETRY, &retry).unwrap();
        assert!(transcripts(ok).await);
        assert!(db.message_exists("cb", "circleback_cb_m1_tc0").unwrap());
        assert_eq!(db.get_sync_state("cb", STATE_RETRY).unwrap(), None);
    }

    /// POLL-05: a meeting with a three-turn transcript fires one hook (the
    /// notes), a re-import after an `updatedAt` change fires none, and the
    /// transcript is fetched once.
    #[tokio::test]
    async fn a_meeting_fires_one_hook_and_its_transcript_none() {
        let server = MockServer::start().await;
        let created = chrono::Utc::now().to_rfc3339();
        mount_meetings(&server, vec![meeting_json("m1", &created, "v1")]).await;
        Mock::given(method("GET"))
            .and(path("/meeting/m1/transcript"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"speaker": "Ada", "text": "One", "timestamp": 1.0},
                {"speaker": "Bob", "text": "Two", "timestamp": 2.0},
                {"speaker": "Ada", "text": "Three", "timestamp": 3.0}
            ])))
            .expect(1)
            .mount(&server)
            .await;
        let db = Arc::new(Database::open_in_memory().unwrap());
        // A regular poll, not the first-run backfill.
        db.set_sync_state(
            "cb",
            STATE_LAST_POLL,
            &chrono::Utc::now().timestamp().to_string(),
        )
        .unwrap();
        let (runner, runs) = counting_hook_runner();
        db.set_hook_runner(runner);
        let cancel = CancellationToken::new();

        sync_once(&client(&server), &db, &IMPORT, &cancel, false)
            .await
            .unwrap();
        assert!(db.message_exists("cb", "circleback_cb_m1_tc0").unwrap());
        assert_eq!(runs.settled_runs().await, vec!["cb-m1-notes".to_string()]);

        server.reset().await;
        mount_meetings(&server, vec![meeting_json("m1", &created, "v2")]).await;
        sync_once(&client(&server), &db, &IMPORT, &cancel, false)
            .await
            .unwrap();
        assert_eq!(
            runs.settled_runs().await.len(),
            1,
            "re-import does not notify"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{ActionItem, Assignee, Attendee};

    fn meeting(notes: Option<&str>, duration: Option<f64>) -> Meeting {
        Meeting {
            id: "m1".into(),
            name: Some("Daily Model".into()),
            url: Some("https://meet.google.com/abc".into()),
            created_at: "2026-09-10T14:00:00Z".into(),
            updated_at: Some("2026-09-10T15:00:00Z".into()),
            duration,
            notes: notes.map(String::from),
            private_notes: None,
            ical_uid: None,
            recording_url: None,
            tags: vec![],
            attendees: vec![
                Attendee {
                    profile_id: Some(1),
                    name: Some("Ada".into()),
                    email: Some("ada@example.com".into()),
                    title: None,
                    company_name: None,
                    is_calendar_invitee: Some(true),
                    is_calendar_event_organizer: Some(true),
                },
                Attendee {
                    profile_id: None,
                    name: None,
                    email: Some("bob@example.com".into()),
                    title: None,
                    company_name: None,
                    is_calendar_invitee: None,
                    is_calendar_event_organizer: None,
                },
            ],
            action_items: vec![ActionItem {
                id: Some(7),
                title: Some("Ship it".into()),
                description: None,
                status: Some("PENDING".into()),
                completed_at: None,
                assignee: Some(Assignee {
                    profile_id: None,
                    name: Some("Bob".into()),
                    email: None,
                }),
            }],
            calendar_event: None,
        }
    }

    #[test]
    fn conversation_is_one_group_per_meeting() {
        let conv = build_conversation(&meeting(Some("n"), Some(600.0)), "cb");
        assert_eq!(conv.id, "cb-m1");
        assert_eq!(conv.external_id, "m1");
        assert_eq!(conv.name.as_deref(), Some("Daily Model"));
        assert_eq!(conv.kind, ConversationKind::Group);
        // ends 10 minutes after createdAt
        assert_eq!(conv.last_message_at, Some(1_789_048_800 + 600));
    }

    #[test]
    fn notes_message_carries_header_and_notes() {
        let msg = build_notes_message(
            &meeting(Some("#### Overview\n* thing"), Some(600.0)),
            "cb",
            "cb-m1",
        );
        let body = msg.body.unwrap();
        assert!(body.starts_with("Daily Model\n10 min · Ada, bob@example.com\nhttps://meet.google.com/abc\n\n#### Overview"));
        assert_eq!(msg.external_id, "circleback_cb_m1_notes");
        assert_eq!(msg.context_id.as_deref(), Some("m1"));
        assert_eq!(msg.timestamp, 1_789_048_800 + 600 + 2);
        assert_eq!(msg.metadata.unwrap()["action_items"], 1);
    }

    #[test]
    fn action_items_render_as_checklist() {
        let msg =
            build_action_items_message(&meeting(Some("n"), Some(60.0)), "cb", "cb-m1").unwrap();
        assert_eq!(
            msg.body.as_deref(),
            Some("Action items (1)\n- [ ] Ship it — Bob")
        );
        assert_eq!(msg.timestamp, 1_789_048_800 + 60 + 1);
        let mut m = meeting(Some("n"), Some(60.0));
        m.action_items.clear();
        assert!(build_action_items_message(&m, "cb", "cb-m1").is_none());
    }

    fn turn(speaker: Option<&str>, text: &str, at: Option<f64>) -> TranscriptTurn {
        TranscriptTurn {
            speaker: speaker.map(String::from),
            text: text.into(),
            timestamp: at,
        }
    }

    #[test]
    fn transcript_turns_are_grouped_into_chunks() {
        let turns = vec![
            turn(Some("Ada"), "Hello", Some(2.4)),
            turn(None, "   ", Some(3.0)),
            turn(None, "Hi", None),
            turn(Some("Ada"), "Next topic", Some(400.0)),
        ];
        let msgs =
            build_transcript_messages(&meeting(Some("n"), Some(600.0)), &turns, "cb", "cb-m1");
        assert_eq!(msgs.len(), 2, "a new chunk every five minutes");
        assert_eq!(
            msgs[0].body.as_deref(),
            Some("[00:02] Ada: Hello\n[00:00] Unknown speaker: Hi"),
            "blank turns are dropped"
        );
        assert_eq!(msgs[0].sender_name.as_deref(), Some("Ada, Unknown speaker"));
        assert_eq!(msgs[0].timestamp, 1_789_048_800 + 2);
        assert_eq!(msgs[0].external_id, "circleback_cb_m1_tc0");
        assert_eq!(msgs[1].sender, "Ada", "a single speaker is the sender");
        assert_eq!(msgs[1].body.as_deref(), Some("[06:40] Ada: Next topic"));
        assert_eq!(msgs[1].external_id, "circleback_cb_m1_tc1");
        assert!(msgs.iter().all(|m| m.context_id.as_deref() == Some("m1")));
    }

    #[test]
    fn a_long_stretch_of_speech_is_split_by_size() {
        let long = "word ".repeat(500);
        let turns: Vec<_> = (0..5)
            .map(|i| turn(Some("Bob"), &long, Some(f64::from(i))))
            .collect();
        let msgs = build_transcript_messages(&meeting(Some("n"), Some(60.0)), &turns, "cb", "m");
        assert!(msgs.len() >= 2);
        assert!(msgs
            .iter()
            .all(|m| m.body.as_ref().unwrap().len() <= CHUNK_MAX_CHARS + 200));
    }

    #[test]
    fn unprocessed_meeting_is_detected() {
        assert!(!meeting(None, None).is_processed());
        assert!(meeting(None, Some(1.0)).is_processed());
    }
}
