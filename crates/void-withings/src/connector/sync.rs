use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use void_core::db::Database;
use void_core::models::{Conversation, ConversationKind, Message};
use void_core::poll::{fatal, run_polling, PollContext, PollHealth, PollOutcome, PollSpec};
use void_core::progress::BackfillProgress;

use crate::api::{
    afib_label, meas_label, workout_label, Activity, Device, HeartMeasure, MeasureGroup,
    SleepSummary, WithingsClient, Workout,
};
use crate::error::WithingsError;
use crate::{Stream, CONNECTOR_ID};

/// After the first sync, activity and sleep are re-read over this window: a day
/// keeps changing until it ends, and a night lands hours after it started.
const RECHECK_WINDOW_DAYS: i64 = 7;

const STATE_LAST_POLL: &str = "withings_last_poll";
const STATE_MEAS_LASTUPDATE: &str = "withings_meas_lastupdate";
/// Prefix of the per-stream "backfill done" marker.
const STATE_BACKFILLED_PREFIX: &str = "withings_backfilled_";
/// Device ids stored at least once.
const STATE_DEVICES_SEEN: &str = "withings_devices_seen";

/// Poll Withings every `poll_interval_secs` on the shared loop
/// (`void_core::poll`). A dead grant (re-authorization needed) ends the loop
/// with an error so the supervisor reports it.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_sync(
    db: &Arc<Database>,
    connection_id: &str,
    client: &WithingsClient,
    streams: &[Stream],
    backfill_days: u32,
    poll_interval_secs: u64,
    health: PollHealth,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    info!(connection_id, backfill_days, "starting Withings sync");
    let spec = PollSpec::new(
        format!("withings:{connection_id}"),
        Duration::from_secs(poll_interval_secs),
    )
    .persist_in(Arc::clone(db), connection_id);
    run_polling(spec, cancel, health, |ctx: PollContext| async move {
        sync_once(
            client,
            db,
            connection_id,
            streams,
            backfill_days,
            &ctx.cancel,
            ctx.catching_up,
        )
        .await?;
        Ok(PollOutcome::Continue)
    })
    .await
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct SyncStats {
    pub seen: u64,
    pub imported: u64,
}

/// One Withings poll (the first one walks `backfill_days` of every stream).
///
/// The first poll of a connection stores what is already there (history,
/// not news): it runs inside `without_hooks` so no `new_message` hook fires
/// for it (CORE-04).
pub(super) async fn sync_once(
    client: &WithingsClient,
    db: &Arc<Database>,
    connection_id: &str,
    streams: &[Stream],
    backfill_days: u32,
    cancel: &CancellationToken,
    show_progress: bool,
) -> anyhow::Result<SyncStats> {
    let first_run = db.get_sync_state(connection_id, STATE_LAST_POLL)?.is_none();
    let poll = sync_once_stored(
        client,
        db,
        connection_id,
        streams,
        backfill_days,
        cancel,
        show_progress,
    );
    if first_run {
        void_core::hooks::without_hooks(poll).await
    } else {
        poll.await
    }
}

async fn sync_once_stored(
    client: &WithingsClient,
    db: &Arc<Database>,
    connection_id: &str,
    streams: &[Stream],
    backfill_days: u32,
    cancel: &CancellationToken,
    show_progress: bool,
) -> anyhow::Result<SyncStats> {
    let now = chrono::Utc::now().timestamp();
    let backfill_start = now - i64::from(backfill_days.max(1)) * 86_400;

    let mut progress = show_progress
        .then(|| BackfillProgress::new(&format!("withings:{connection_id}"), "records"));
    let mut stats = SyncStats::default();
    let mut failed = 0usize;
    let mut last_error: Option<anyhow::Error> = None;

    for stream in streams {
        if cancel.is_cancelled() {
            break;
        }
        // Re-asserted on every poll: the daily retention prune deletes a
        // stream's conversation once its last row aged out (someone weighing
        // in every three weeks), and inserts would then hit the foreign key.
        ensure_conversation(db, connection_id, *stream)?;
        // Each windowed stream walks the whole backfill until that stream's
        // own walk once succeeded. One shared "last poll" marker used to end
        // the backfill of every stream, including one whose walk had failed.
        let backfilled_key = format!("{STATE_BACKFILLED_PREFIX}{}", stream.id());
        let windowed = !matches!(stream, Stream::Measures | Stream::Devices);
        let first_run = windowed && db.get_sync_state(connection_id, &backfilled_key)?.is_none();
        let walk = async {
            match stream {
                Stream::Measures => {
                    sync_measures(
                        client,
                        db,
                        connection_id,
                        backfill_start,
                        now,
                        &mut progress,
                    )
                    .await
                }
                Stream::Activity => {
                    sync_activity(
                        client,
                        db,
                        connection_id,
                        window_start(first_run, backfill_start, now),
                        now,
                        &mut progress,
                    )
                    .await
                }
                Stream::Sleep => {
                    sync_sleep(
                        client,
                        db,
                        connection_id,
                        window_start(first_run, backfill_start, now),
                        now,
                        &mut progress,
                    )
                    .await
                }
                Stream::Workouts => {
                    sync_workouts(
                        client,
                        db,
                        connection_id,
                        window_start(first_run, backfill_start, now),
                        now,
                        &mut progress,
                    )
                    .await
                }
                Stream::Heart => {
                    sync_heart(
                        client,
                        db,
                        connection_id,
                        window_start(first_run, backfill_start, now),
                        now,
                        &mut progress,
                    )
                    .await
                }
                // Devices are current state, not history: there is no window to walk.
                Stream::Devices => sync_devices(client, db, connection_id, &mut progress).await,
            }
        };
        // A backfill is history, not news (CORE-04). Measures walk it until
        // they have a cursor, which the first poll may have failed to get.
        let history = first_run
            || (matches!(stream, Stream::Measures)
                && db
                    .get_sync_state(connection_id, STATE_MEAS_LASTUPDATE)?
                    .is_none());
        let result = if history {
            void_core::hooks::without_hooks(walk).await
        } else {
            walk.await
        };
        if result.is_ok() && first_run && !cancel.is_cancelled() {
            db.set_sync_state(connection_id, &backfilled_key, &now.to_string())?;
        }

        match result {
            Ok(stream_stats) => {
                stats.seen += stream_stats.seen;
                stats.imported += stream_stats.imported;
            }
            Err(e) => {
                warn!(connection_id, stream = stream.id(), error = %e, "Withings stream sync failed");
                // Re-authorization needed: no later poll can succeed.
                if matches!(
                    e.downcast_ref::<WithingsError>(),
                    Some(WithingsError::Auth(_))
                ) {
                    return Err(fatal(e));
                }
                failed += 1;
                last_error = Some(e);
            }
        }
    }

    if let Some(p) = progress {
        p.finish();
    }

    if !cancel.is_cancelled() {
        db.set_sync_state(connection_id, STATE_LAST_POLL, &now.to_string())?;
    }

    // Every stream failing is a failed poll (reported to the loop and
    // `health_check`); one failing stream is only logged.
    if let Some(e) = last_error {
        if failed == streams.len() {
            return Err(e.context("every Withings stream failed"));
        }
    }

    Ok(stats)
}

/// Backfill on the first run, then only re-read the recent window.
fn window_start(first_run: bool, backfill_start: i64, now: i64) -> i64 {
    if first_run {
        backfill_start
    } else {
        backfill_start.max(now - RECHECK_WINDOW_DAYS * 86_400)
    }
}

async fn sync_measures(
    client: &WithingsClient,
    db: &Arc<Database>,
    connection_id: &str,
    backfill_start: i64,
    now: i64,
    progress: &mut Option<BackfillProgress>,
) -> anyhow::Result<SyncStats> {
    // `lastupdate` is Withings' own incremental cursor: it returns every group
    // created *or edited* since that server timestamp.
    let lastupdate: Option<i64> = db
        .get_sync_state(connection_id, STATE_MEAS_LASTUPDATE)?
        .and_then(|v| v.parse().ok());

    let groups = match lastupdate {
        Some(since) => client.measures_since(since).await?,
        None => client.measures_between(backfill_start, now).await?,
    };

    let conv_id = conversation_id(connection_id, Stream::Measures);
    let mut stats = SyncStats::default();

    for group in &groups.measuregrps {
        stats.seen += 1;
        if let Some(p) = progress.as_mut() {
            p.inc(1);
        }
        // A group the scale could not attribute to a user may belong to someone
        // else in the household.
        if group.is_ambiguous() || group.measures.is_empty() {
            continue;
        }
        db.upsert_message(&measure_message(group, connection_id, &conv_id))?;
        stats.imported += 1;
        if let Some(p) = progress.as_mut() {
            p.inc_secondary(1);
        }
    }

    let cursor = if groups.updatetime > 0 {
        groups.updatetime
    } else {
        now
    };
    db.set_sync_state(connection_id, STATE_MEAS_LASTUPDATE, &cursor.to_string())?;

    Ok(stats)
}

/// Store the messages of one stream in one transaction and count them.
/// `to_message` returns `None` for an item that is not worth a row.
fn write_stream<T>(
    db: &Database,
    connection_id: &str,
    stream: Stream,
    items: &[T],
    progress: &mut Option<BackfillProgress>,
    to_message: impl Fn(&T, &str, &str) -> Option<Message>,
) -> anyhow::Result<SyncStats> {
    let conv_id = conversation_id(connection_id, stream);
    let messages: Vec<Message> = items
        .iter()
        .filter_map(|item| to_message(item, connection_id, &conv_id))
        .collect();
    db.upsert_messages(&messages)?;
    let stats = SyncStats {
        seen: items.len() as u64,
        imported: messages.len() as u64,
    };
    if let Some(p) = progress.as_mut() {
        p.inc(stats.seen);
        p.inc_secondary(stats.imported);
    }
    Ok(stats)
}

async fn sync_activity(
    client: &WithingsClient,
    db: &Arc<Database>,
    connection_id: &str,
    start: i64,
    now: i64,
    progress: &mut Option<BackfillProgress>,
) -> anyhow::Result<SyncStats> {
    let activities = client
        .activities(&to_ymd(start), &window_end_ymd(now))
        .await?;
    write_stream(
        db,
        connection_id,
        Stream::Activity,
        &activities,
        progress,
        |activity, connection_id, conv_id| {
            // A day with no steps at all is a day the watch was not worn.
            let worn = activity.steps.unwrap_or(0) != 0 || activity.totalcalories.is_some();
            worn.then(|| activity_message(activity, connection_id, conv_id))
        },
    )
}

async fn sync_sleep(
    client: &WithingsClient,
    db: &Arc<Database>,
    connection_id: &str,
    start: i64,
    now: i64,
    progress: &mut Option<BackfillProgress>,
) -> anyhow::Result<SyncStats> {
    let series = client
        .sleep_summaries(&to_ymd(start), &window_end_ymd(now))
        .await?;
    write_stream(
        db,
        connection_id,
        Stream::Sleep,
        &series,
        progress,
        |n, c, v| Some(sleep_message(n, c, v)),
    )
}

async fn sync_workouts(
    client: &WithingsClient,
    db: &Arc<Database>,
    connection_id: &str,
    start: i64,
    now: i64,
    progress: &mut Option<BackfillProgress>,
) -> anyhow::Result<SyncStats> {
    let workouts = client
        .workouts(&to_ymd(start), &window_end_ymd(now))
        .await?;
    write_stream(
        db,
        connection_id,
        Stream::Workouts,
        &workouts,
        progress,
        |w, c, v| Some(workout_message(w, c, v)),
    )
}

async fn sync_heart(
    client: &WithingsClient,
    db: &Arc<Database>,
    connection_id: &str,
    start: i64,
    now: i64,
    progress: &mut Option<BackfillProgress>,
) -> anyhow::Result<SyncStats> {
    let measures = client.heart_measures(start, now).await?;
    write_stream(
        db,
        connection_id,
        Stream::Heart,
        &measures,
        progress,
        |m, c, v| Some(heart_message(m, c, v)),
    )
}

async fn sync_devices(
    client: &WithingsClient,
    db: &Arc<Database>,
    connection_id: &str,
    progress: &mut Option<BackfillProgress>,
) -> anyhow::Result<SyncStats> {
    let devices = client.devices().await?;
    let conv_id = conversation_id(connection_id, Stream::Devices);
    let mut stats = SyncStats::default();
    let known: std::collections::HashSet<String> = db
        .get_sync_state(connection_id, STATE_DEVICES_SEEN)?
        .map(|raw| serde_json::from_str(&raw).unwrap_or_default())
        .unwrap_or_default();

    for device in &devices {
        stats.seen += 1;
        if let Some(p) = progress.as_mut() {
            p.inc(1);
        }
        // One row per device, rewritten on each poll: the battery level and the
        // last session are state, not events. The row is dated when it is
        // created (an upsert keeps that date), not by the device's last
        // session, which was often already past the retention window.
        //
        // Retention still deletes the row after `retention_days`; a device
        // seen before is then re-created quietly (no hook) and archived, so
        // it does not come back to the inbox as news.
        let mut msg = device_message(device, connection_id, &conv_id);
        msg.timestamp = chrono::Utc::now().timestamp();
        let recreated = known.contains(&device.deviceid)
            && !db.message_exists(connection_id, &msg.external_id)?;
        if recreated {
            msg.is_archived = true;
            void_core::hooks::without_hooks_sync(|| db.upsert_message(&msg))?;
        } else {
            db.upsert_message(&msg)?;
        }
        stats.imported += 1;
        if let Some(p) = progress.as_mut() {
            p.inc_secondary(1);
        }
    }
    let mut ids: Vec<&str> = devices.iter().map(|d| d.deviceid.as_str()).collect();
    ids.extend(known.iter().map(String::as_str));
    ids.sort_unstable();
    ids.dedup();
    db.set_sync_state(
        connection_id,
        STATE_DEVICES_SEEN,
        &serde_json::to_string(&ids)?,
    )?;

    Ok(stats)
}

fn conversation_id(connection_id: &str, stream: Stream) -> String {
    format!("{connection_id}-{}", stream.id())
}

fn conversation_external_id(connection_id: &str, stream: Stream) -> String {
    format!("withings_{connection_id}_{}", stream.id())
}

fn ensure_conversation(
    db: &Arc<Database>,
    connection_id: &str,
    stream: Stream,
) -> anyhow::Result<()> {
    let conv = Conversation {
        id: conversation_id(connection_id, stream),
        connection_id: connection_id.to_string(),
        connector: CONNECTOR_ID.to_string(),
        external_id: conversation_external_id(connection_id, stream),
        name: Some(stream.label().to_string()),
        kind: ConversationKind::Channel,
        last_message_at: None,
        unread_count: None,
        is_muted: false,
        metadata: None,
    };
    db.upsert_conversation(&conv)?;
    Ok(())
}

fn base_message(
    id: String,
    external_id: String,
    connection_id: &str,
    conv_id: &str,
    timestamp: i64,
    body: String,
    metadata: serde_json::Value,
) -> Message {
    Message {
        sender: "withings".to_string(),
        sender_name: Some("Withings".to_string()),
        body: Some(body),
        timestamp,
        metadata: Some(metadata),
        ..Message::new(CONNECTOR_ID, connection_id, conv_id, id, external_id)
    }
}

pub(super) fn measure_message(group: &MeasureGroup, connection_id: &str, conv_id: &str) -> Message {
    let grpid = group.grpid;
    let mut values = serde_json::Map::new();
    let mut parts = Vec::with_capacity(group.measures.len());

    for measure in &group.measures {
        let value = measure.real_value();
        match meas_label(measure.meas_type) {
            Some((label, unit)) => {
                parts.push(if unit.is_empty() {
                    format!("{label} {}", format_number(value))
                } else {
                    format!("{label} {} {unit}", format_number(value))
                });
                values.insert(
                    label.to_lowercase().replace(' ', "_"),
                    serde_json::json!(value),
                );
            }
            None => {
                values.insert(
                    format!("type_{}", measure.meas_type),
                    serde_json::json!(value),
                );
            }
        }
    }

    let body = format!(
        "{}\n{}",
        format_timestamp(group.date),
        if parts.is_empty() {
            "(no readable measurement)".to_string()
        } else {
            parts.join(" · ")
        }
    );

    let metadata = serde_json::json!({
        "stream": Stream::Measures.id(),
        "grpid": grpid,
        "attrib": group.attrib,
        "category": group.category,
        "deviceid": group.deviceid,
        "measures": values,
    });

    base_message(
        format!("{connection_id}-meas-{grpid}"),
        format!("withings_{connection_id}_meas_{grpid}"),
        connection_id,
        conv_id,
        group.date,
        body,
        metadata,
    )
}

pub(super) fn activity_message(activity: &Activity, connection_id: &str, conv_id: &str) -> Message {
    let date = activity.date.as_str();
    let mut parts = Vec::new();
    if let Some(steps) = activity.steps {
        parts.push(format!("{steps} steps"));
    }
    if let Some(distance) = activity.distance {
        parts.push(format!("{} km", format_number(distance / 1000.0)));
    }
    if let Some(calories) = activity.totalcalories.or(activity.calories) {
        parts.push(format!("{} kcal", format_number(calories)));
    }
    let active =
        activity.soft.unwrap_or(0) + activity.moderate.unwrap_or(0) + activity.intense.unwrap_or(0);
    if active > 0 {
        parts.push(format!("{} active", format_duration(active)));
    }
    if let Some(hr) = activity.hr_average {
        parts.push(format!("{hr} bpm avg"));
    }

    let body = format!(
        "{date}\n{}",
        if parts.is_empty() {
            "(no activity recorded)".to_string()
        } else {
            parts.join(" · ")
        }
    );

    let metadata = serde_json::json!({
        "stream": Stream::Activity.id(),
        "date": date,
        "steps": activity.steps,
        "distance_m": activity.distance,
        "elevation_m": activity.elevation,
        "calories": activity.calories,
        "total_calories": activity.totalcalories,
        "soft_secs": activity.soft,
        "moderate_secs": activity.moderate,
        "intense_secs": activity.intense,
        "hr_average": activity.hr_average,
        "hr_min": activity.hr_min,
        "hr_max": activity.hr_max,
    });

    base_message(
        format!("{connection_id}-activity-{date}"),
        format!("withings_{connection_id}_activity_{date}"),
        connection_id,
        conv_id,
        day_start_timestamp(date),
        body,
        metadata,
    )
}

pub(super) fn sleep_message(night: &SleepSummary, connection_id: &str, conv_id: &str) -> Message {
    let id = night.id;
    let data = &night.data;
    let mut parts = Vec::new();

    let asleep = data.total_sleep_secs();
    if asleep > 0 {
        parts.push(format!("{} asleep", format_duration(asleep)));
    }
    if let Some(score) = data.sleep_score {
        parts.push(format!("score {score}"));
    }
    if let Some(deep) = data.deepsleepduration {
        parts.push(format!("{} deep", format_duration(deep)));
    }
    if let Some(rem) = data.remsleepduration {
        parts.push(format!("{} REM", format_duration(rem)));
    }
    if let Some(awake) = data.wakeupduration {
        parts.push(format!("{} awake", format_duration(awake)));
    }
    if let Some(hr) = data.hr_average {
        parts.push(format!("{hr} bpm avg"));
    }

    let header = match night.date.as_deref() {
        Some(date) => format!("Night of {date}"),
        None => format_timestamp(night.startdate),
    };
    let body = format!(
        "{header}\n{}",
        if parts.is_empty() {
            "(no sleep data)".to_string()
        } else {
            parts.join(" · ")
        }
    );

    let metadata = serde_json::json!({
        "stream": Stream::Sleep.id(),
        "sleep_id": id,
        "date": night.date,
        "startdate": night.startdate,
        "enddate": night.enddate,
        "sleep_score": data.sleep_score,
        "light_secs": data.lightsleepduration,
        "deep_secs": data.deepsleepduration,
        "rem_secs": data.remsleepduration,
        "awake_secs": data.wakeupduration,
        "wakeup_count": data.wakeupcount,
        "hr_average": data.hr_average,
        "hr_min": data.hr_min,
        "hr_max": data.hr_max,
        "rr_average": data.rr_average,
        "snoring_secs": data.snoring,
        "breathing_disturbances": data.breathing_disturbances_intensity,
    });

    // Timestamped at wake-up: that is when the night is complete and known.
    let timestamp = if night.enddate > 0 {
        night.enddate
    } else {
        night.startdate
    };

    base_message(
        format!("{connection_id}-sleep-{id}"),
        format!("withings_{connection_id}_sleep_{id}"),
        connection_id,
        conv_id,
        timestamp,
        body,
        metadata,
    )
}

pub(super) fn workout_message(workout: &Workout, connection_id: &str, conv_id: &str) -> Message {
    let id = workout.id;
    let sport = workout_label(workout.category)
        .map(str::to_string)
        .unwrap_or_else(|| format!("Workout #{}", workout.category));
    let data = &workout.data;

    let mut parts = Vec::new();
    let duration = workout.duration_secs();
    if duration > 0 {
        parts.push(format_duration(duration));
    }
    if let Some(effective) = data.effduration.filter(|e| *e > 0 && *e != duration) {
        parts.push(format!("{} moving", format_duration(effective)));
    }
    if let Some(distance) = data.distance.or(data.manual_distance).filter(|d| *d > 0.0) {
        parts.push(format!("{} km", format_number(distance / 1000.0)));
    }
    if let Some(calories) = data.calories.or(data.manual_calories) {
        parts.push(format!("{} kcal", format_number(calories)));
    }
    if let Some(hr) = data.hr_average {
        parts.push(format!("{hr} bpm avg"));
    }
    if let Some(hr_max) = data.hr_max {
        parts.push(format!("{hr_max} bpm max"));
    }

    let body = format!(
        "{sport} — {}\n{}",
        format_timestamp(workout.startdate),
        if parts.is_empty() {
            "(no workout detail)".to_string()
        } else {
            parts.join(" · ")
        }
    );

    let metadata = serde_json::json!({
        "stream": Stream::Workouts.id(),
        "workout_id": id,
        "category": workout.category,
        "sport": sport,
        "startdate": workout.startdate,
        "enddate": workout.enddate,
        "duration_secs": duration,
        "effective_secs": data.effduration,
        "intensity": data.intensity,
        "distance_m": data.distance.or(data.manual_distance),
        "elevation_m": data.elevation,
        "steps": data.steps,
        "calories": data.calories.or(data.manual_calories),
        "hr_average": data.hr_average,
        "hr_min": data.hr_min,
        "hr_max": data.hr_max,
        "spo2_average": data.spo2_average,
        "pool_laps": data.pool_laps,
        "strokes": data.strokes,
        "deviceid": workout.deviceid,
    });

    base_message(
        format!("{connection_id}-workout-{id}"),
        format!("withings_{connection_id}_workout_{id}"),
        connection_id,
        conv_id,
        workout.startdate,
        body,
        metadata,
    )
}

pub(super) fn heart_message(measure: &HeartMeasure, connection_id: &str, conv_id: &str) -> Message {
    let key = measure.stable_id();
    let mut parts = Vec::new();

    let (header, afib) = match &measure.ecg {
        Some(ecg) => {
            let afib = ecg.afib.map(afib_label);
            if let Some(afib) = afib {
                parts.push(afib.to_string());
            }
            ("ECG recording", afib)
        }
        None => ("Heart measurement", None),
    };

    if let Some(hr) = measure.heart_rate {
        parts.push(format!("{hr} bpm"));
    }
    if let Some(bp) = &measure.bloodpressure {
        if let (Some(systole), Some(diastole)) = (bp.systole, bp.diastole) {
            parts.push(format!("{systole}/{diastole} mmHg"));
        }
    }

    let body = format!(
        "{header} — {}\n{}",
        format_timestamp(measure.timestamp),
        if parts.is_empty() {
            "(no heart detail)".to_string()
        } else {
            parts.join(" · ")
        }
    );

    let metadata = serde_json::json!({
        "stream": Stream::Heart.id(),
        "timestamp": measure.timestamp,
        "heart_rate": measure.heart_rate,
        "signalid": measure.ecg.as_ref().map(|e| e.signalid),
        "afib": measure.ecg.as_ref().and_then(|e| e.afib),
        "afib_label": afib,
        "systole": measure.bloodpressure.as_ref().and_then(|bp| bp.systole),
        "diastole": measure.bloodpressure.as_ref().and_then(|bp| bp.diastole),
        "deviceid": measure.deviceid,
        "model": measure.model,
    });

    base_message(
        format!("{connection_id}-heart-{key}"),
        format!("withings_{connection_id}_heart_{key}"),
        connection_id,
        conv_id,
        measure.timestamp,
        body,
        metadata,
    )
}

pub(super) fn device_message(device: &Device, connection_id: &str, conv_id: &str) -> Message {
    let deviceid = device.deviceid.as_str();
    let name = device
        .model
        .clone()
        .or_else(|| device.device_type.clone())
        .unwrap_or_else(|| "Withings device".to_string());

    let mut parts = Vec::new();
    if let Some(kind) = &device.device_type {
        parts.push(kind.clone());
    }
    if let Some(battery) = &device.battery {
        parts.push(format!("battery {battery}"));
    }
    if let Some(last) = device.last_session_date {
        parts.push(format!("last session {}", format_timestamp(last)));
    }

    let body = format!(
        "{name}\n{}",
        if parts.is_empty() {
            "(no device detail)".to_string()
        } else {
            parts.join(" · ")
        }
    );

    let metadata = serde_json::json!({
        "stream": Stream::Devices.id(),
        "deviceid": deviceid,
        "type": device.device_type,
        "model": device.model,
        "model_id": device.model_id,
        "battery": device.battery,
        "first_session_date": device.first_session_date,
        "last_session_date": device.last_session_date,
        "timezone": device.timezone,
    });

    base_message(
        format!("{connection_id}-device-{deviceid}"),
        format!("withings_{connection_id}_device_{deviceid}"),
        connection_id,
        conv_id,
        device
            .last_session_date
            .unwrap_or_else(|| chrono::Utc::now().timestamp()),
        body,
        metadata,
    )
}

/// Unix seconds as `YYYY-MM-DD`, the only date form the v2 endpoints take.
fn to_ymd(timestamp: i64) -> String {
    chrono::DateTime::from_timestamp(timestamp, 0)
        .unwrap_or_else(chrono::Utc::now)
        .format("%Y-%m-%d")
        .to_string()
}

/// Midnight UTC of a `YYYY-MM-DD` date, so days sort in order.
fn day_start_timestamp(date: &str) -> i64 {
    chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|dt| dt.and_utc().timestamp())
        .unwrap_or_else(|| chrono::Utc::now().timestamp())
}

/// A moment as local wall-clock time with its UTC offset
/// (`2026-09-10 08:13 +02:00`). It was UTC without saying so: an 08:13
/// weigh-in in Paris read `06:13`, to the user and to hook agents.
fn format_timestamp(timestamp: i64) -> String {
    chrono::DateTime::from_timestamp(timestamp, 0)
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M %:z")
                .to_string()
        })
        .unwrap_or_else(|| timestamp.to_string())
}

/// Last day (`YYYY-MM-DD`, inclusive) of a day-based window ending `now`:
/// tomorrow in UTC, so the user's local "today" is always included even
/// east of UTC, where it starts before the UTC date changes.
fn window_end_ymd(now: i64) -> String {
    to_ymd(now + 86_400)
}

/// Two decimals at most, and no trailing zeros: `78.4`, not `78.40`.
fn format_number(value: f64) -> String {
    let rounded = format!("{value:.2}");
    let trimmed = rounded.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "-" {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Seconds as `7h 42m`, `42m`, or `30s`.
fn format_duration(secs: i64) -> String {
    let hours = secs / 3_600;
    let minutes = (secs % 3_600) / 60;
    match (hours, minutes) {
        (0, 0) => format!("{secs}s"),
        (0, m) => format!("{m}m"),
        (h, 0) => format!("{h}h"),
        (h, m) => format!("{h}h {m}m"),
    }
}

#[cfg(test)]
mod poll_tests {
    use super::*;
    use crate::auth::TokenCache;
    use std::path::{Path, PathBuf};
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    pub(super) fn token_file(dir: &Path) -> PathBuf {
        let path = dir.join("w-withings-token.json");
        TokenCache {
            access_token: "acc".into(),
            refresh_token: "ref".into(),
            expires_at: chrono::Utc::now().timestamp() + 3_600,
            userid: Some("1".into()),
            scope: None,
        }
        .save(&path)
        .unwrap();
        path
    }

    pub(super) fn client(server: &MockServer, token: &Path) -> WithingsClient {
        WithingsClient::with_api_base("cid", "secret", token, &server.uri())
    }

    pub(super) fn measures_body(grpid: i64, updatetime: i64) -> String {
        format!(
            r#"{{"status":0,"body":{{"updatetime":{updatetime},"measuregrps":[
            {{"grpid":{grpid},"attrib":0,"date":{},"measures":[{{"value":705,"type":1,"unit":-1}}]}}]}}}}"#,
            chrono::Utc::now().timestamp()
        )
    }

    /// POLL-12: the sleep walk fails on the first sync; the next sync still
    /// asks for the whole backfill window, not the last seven days.
    #[tokio::test]
    async fn a_stream_that_failed_its_backfill_is_backfilled_later() {
        let dir = tempfile::tempdir().unwrap();
        let token = token_file(dir.path());
        let db = Arc::new(Database::open_in_memory().unwrap());
        let cancel = CancellationToken::new();
        let server = MockServer::start().await;
        let start = to_ymd(chrono::Utc::now().timestamp() - 30 * 86_400);
        Mock::given(method("POST"))
            .and(path("/v2/sleep"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(r#"{"status":2554,"body":{}}"#),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v2/sleep"))
            .and(body_string_contains(format!("startdateymd={start}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(r#"{"status":0,"body":{"series":[]}}"#),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v2/measure"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"status":0,"body":{"activities":[]}}"#),
            )
            .mount(&server)
            .await;
        let c = client(&server, &token);
        let streams = [Stream::Activity, Stream::Sleep];

        sync_once(&c, &db, "w", &streams, 30, &cancel, false)
            .await
            .unwrap();
        sync_once(&c, &db, "w", &streams, 30, &cancel, false)
            .await
            .unwrap();
        // The `expect(1)` above checks the second sleep request.
    }

    /// POLL-27: the shared stream writer stores worn days only, in one go.
    #[tokio::test]
    async fn activity_days_without_wear_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let token = token_file(dir.path());
        let db = Arc::new(Database::open_in_memory().unwrap());
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v2/measure"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"status":0,"body":{"activities":[
                    {"date":"2026-09-01","steps":5000},
                    {"date":"2026-09-02","steps":0}]}}"#,
            ))
            .mount(&server)
            .await;
        let stats = sync_once(
            &client(&server, &token),
            &db,
            "w",
            &[Stream::Activity],
            30,
            &CancellationToken::new(),
            false,
        )
        .await
        .unwrap();
        assert_eq!((stats.seen, stats.imported), (2, 1));
        assert!(db
            .message_exists("w", "withings_w_activity_2026-09-01")
            .unwrap());
        assert!(!db
            .message_exists("w", "withings_w_activity_2026-09-02")
            .unwrap());
    }

    /// POLL-03: an idle device (last session 100 days ago) is stored dated
    /// now; once retention deleted its row it comes back archived and without
    /// firing a hook.
    #[tokio::test]
    async fn a_pruned_device_row_comes_back_archived_and_quiet() {
        let dir = tempfile::tempdir().unwrap();
        let token = token_file(dir.path());
        let db = Arc::new(Database::open_in_memory().unwrap());
        // Not the first run: hooks are live.
        db.set_sync_state("w", STATE_LAST_POLL, "1").unwrap();
        let (runner, runs) = void_core::test_fixtures::hooks::counting_hook_runner();
        db.set_hook_runner(runner);
        let server = MockServer::start().await;
        let old = chrono::Utc::now().timestamp() - 100 * 86_400;
        Mock::given(method("POST"))
            .and(path("/v2/user"))
            .respond_with(ResponseTemplate::new(200).set_body_string(format!(
                r#"{{"status":0,"body":{{"devices":[{{"deviceid":"d1","type":"Scale","last_session_date":{old}}}]}}}}"#
            )))
            .mount(&server)
            .await;
        let c = client(&server, &token);
        let cancel = CancellationToken::new();
        let id = "withings_w_device_d1";

        sync_once(&c, &db, "w", &[Stream::Devices], 30, &cancel, false)
            .await
            .unwrap();
        let row = db.find_message_by_external_id("w", id).unwrap().unwrap();
        assert!(row.timestamp > chrono::Utc::now().timestamp() - 60);
        assert_eq!(
            runs.settled_runs().await.len(),
            1,
            "a new device is news once"
        );

        db.prune_messages_before(i64::MAX).unwrap();
        sync_once(&c, &db, "w", &[Stream::Devices], 30, &cancel, false)
            .await
            .unwrap();
        let row = db.find_message_by_external_id("w", id).unwrap().unwrap();
        assert!(row.is_archived);
        assert_eq!(
            runs.settled_runs().await.len(),
            1,
            "no hook for a re-created row"
        );
    }

    /// GP-12: the first poll failed (offline): the measures the next one
    /// imports are still history.
    #[tokio::test]
    async fn measures_are_stored_without_hooks_after_a_failed_first_poll() {
        let dir = tempfile::tempdir().unwrap();
        let token = token_file(dir.path());
        let db = Arc::new(Database::open_in_memory().unwrap());
        let (runner, runs) = void_core::test_fixtures::hooks::counting_hook_runner();
        db.set_hook_runner(runner);
        let cancel = CancellationToken::new();
        let server = MockServer::start().await;
        Mock::given(path("/measure"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(path("/measure"))
            .respond_with(ResponseTemplate::new(200).set_body_string(measures_body(1, 100)))
            .mount(&server)
            .await;
        let c = client(&server, &token);
        sync_once(&c, &db, "w", &[Stream::Measures], 30, &cancel, false)
            .await
            .unwrap_err();
        sync_once(&c, &db, "w", &[Stream::Measures], 30, &cancel, false)
            .await
            .unwrap();
        assert!(db.message_exists("w", "withings_w_meas_1").unwrap());
        assert!(runs.settled_runs().await.is_empty());
    }

    /// CORE-04: the first sync (the backfill) is stored without firing
    /// hooks; a weigh-in seen by a later poll fires one.
    #[tokio::test]
    async fn the_backfill_is_stored_without_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let token = token_file(dir.path());
        let db = Arc::new(Database::open_in_memory().unwrap());
        let (runner, runs) = void_core::test_fixtures::hooks::counting_hook_runner();
        db.set_hook_runner(runner);
        let cancel = CancellationToken::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/measure"))
            .and(body_string_contains("startdate"))
            .respond_with(ResponseTemplate::new(200).set_body_string(measures_body(1, 100)))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/measure"))
            .and(body_string_contains("lastupdate=100"))
            .respond_with(ResponseTemplate::new(200).set_body_string(measures_body(2, 200)))
            .mount(&server)
            .await;

        let c = client(&server, &token);
        sync_once(&c, &db, "w", &[Stream::Measures], 30, &cancel, false)
            .await
            .unwrap();
        assert!(runs.settled_runs().await.is_empty());
        sync_once(&c, &db, "w", &[Stream::Measures], 30, &cancel, false)
            .await
            .unwrap();
        assert_eq!(runs.settled_runs().await, vec!["w-meas-2".to_string()]);
    }

    /// POLL-01: the retention prune deletes the "Body measurements"
    /// conversation after the last weigh-in aged out; the next weigh-in must
    /// still be stored.
    #[tokio::test]
    async fn a_measure_after_the_retention_prune_is_still_stored() {
        let dir = tempfile::tempdir().unwrap();
        let token = token_file(dir.path());
        let db = Arc::new(Database::open_in_memory().unwrap());
        let cancel = CancellationToken::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/measure"))
            .and(body_string_contains("startdate"))
            .respond_with(ResponseTemplate::new(200).set_body_string(measures_body(1, 100)))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/measure"))
            .and(body_string_contains("lastupdate=100"))
            .respond_with(ResponseTemplate::new(200).set_body_string(measures_body(2, 200)))
            .mount(&server)
            .await;

        let c = client(&server, &token);
        sync_once(&c, &db, "w", &[Stream::Measures], 30, &cancel, false)
            .await
            .unwrap();
        assert!(db.message_exists("w", "withings_w_meas_1").unwrap());
        db.prune_messages_before(i64::MAX).unwrap();

        sync_once(&c, &db, "w", &[Stream::Measures], 30, &cancel, false)
            .await
            .unwrap();
        assert!(db.message_exists("w", "withings_w_meas_2").unwrap());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{BloodPressure, Ecg, Measure, SleepData, WorkoutData};

    fn group(attrib: i64, measures: Vec<Measure>) -> MeasureGroup {
        MeasureGroup {
            grpid: 77,
            attrib,
            date: 1_757_900_000,
            created: Some(1_757_900_001),
            category: Some(1),
            deviceid: Some("dev".into()),
            measures,
        }
    }

    #[test]
    fn times_are_local_with_their_offset() {
        let ts = 1_757_900_000;
        let local = chrono::DateTime::from_timestamp(ts, 0)
            .unwrap()
            .with_timezone(&chrono::Local);
        let shown = format_timestamp(ts);
        assert_eq!(shown, local.format("%Y-%m-%d %H:%M %:z").to_string());
        assert!(shown.ends_with(&local.format("%:z").to_string()));
    }

    #[test]
    fn day_windows_end_tomorrow_utc() {
        // 2026-09-10 23:30 UTC is already the 11th in UTC+2.
        let now = 1_789_083_000;
        assert_eq!(to_ymd(now), "2026-09-10");
        assert_eq!(window_end_ymd(now), "2026-09-11");
    }

    #[test]
    fn formats_numbers_without_trailing_zeros() {
        assert_eq!(format_number(78.40), "78.4");
        assert_eq!(format_number(70.0), "70");
        assert_eq!(format_number(6.126), "6.13");
        assert_eq!(format_number(0.0), "0");
    }

    #[test]
    fn formats_durations_by_magnitude() {
        assert_eq!(format_duration(45), "45s");
        assert_eq!(format_duration(2_520), "42m");
        assert_eq!(format_duration(7_200), "2h");
        assert_eq!(format_duration(27_720), "7h 42m");
    }

    #[test]
    fn measure_message_renders_every_known_type() {
        let msg = measure_message(
            &group(
                0,
                vec![
                    Measure {
                        value: 78_400,
                        meas_type: 1,
                        unit: -3,
                    },
                    Measure {
                        value: 142,
                        meas_type: 6,
                        unit: -1,
                    },
                    Measure {
                        value: 62,
                        meas_type: 11,
                        unit: 0,
                    },
                ],
            ),
            "health",
            "health-measures",
        );

        assert_eq!(msg.id, "health-meas-77");
        assert_eq!(msg.external_id, "withings_health_meas_77");
        assert_eq!(msg.timestamp, 1_757_900_000);
        let body = msg.body.unwrap();
        assert!(body.contains("Weight 78.4 kg"));
        assert!(body.contains("Fat ratio 14.2 %"));
        assert!(body.contains("Heart rate 62 bpm"));
        let meta = msg.metadata.unwrap();
        assert_eq!(meta["grpid"], 77);
        assert_eq!(meta["measures"]["weight"], 78.4);
    }

    #[test]
    fn body_scan_water_and_visceral_fat_are_labelled() {
        let msg = measure_message(
            &group(
                0,
                vec![
                    Measure {
                        value: 184,
                        meas_type: 168,
                        unit: -1,
                    },
                    Measure {
                        value: 221,
                        meas_type: 169,
                        unit: -1,
                    },
                    Measure {
                        value: 7,
                        meas_type: 170,
                        unit: 0,
                    },
                ],
            ),
            "health",
            "health-measures",
        );
        let body = msg.body.unwrap();
        assert!(body.contains("Extracellular water 18.4 kg"), "{body}");
        assert!(body.contains("Intracellular water 22.1 kg"), "{body}");
        assert!(body.contains("Visceral fat 7"), "{body}");
        let meta = msg.metadata.unwrap();
        let ecw = meta["measures"]["extracellular_water"].as_f64().unwrap();
        assert!((ecw - 18.4).abs() < 1e-9, "{ecw}");
        assert_eq!(meta["measures"]["visceral_fat"], 7.0);
    }

    #[test]
    fn measure_message_keeps_unknown_types_in_metadata() {
        let msg = measure_message(
            &group(
                0,
                vec![Measure {
                    value: 5,
                    meas_type: 9_999,
                    unit: 0,
                }],
            ),
            "health",
            "health-measures",
        );
        assert!(msg.body.unwrap().contains("(no readable measurement)"));
        assert_eq!(msg.metadata.unwrap()["measures"]["type_9999"], 5.0);
    }

    #[test]
    fn activity_message_is_stable_across_reimports() {
        let activity = Activity {
            date: "2026-09-17".into(),
            timezone: Some("Europe/Paris".into()),
            steps: Some(8_123),
            distance: Some(6_100.0),
            elevation: Some(12.0),
            soft: Some(3_600),
            moderate: Some(900),
            intense: Some(300),
            active: Some(1_200),
            calories: Some(420.5),
            totalcalories: Some(2_450.0),
            hr_average: Some(68),
            hr_min: Some(48),
            hr_max: Some(151),
        };
        let first = activity_message(&activity, "health", "health-activity");
        let second = activity_message(&activity, "health", "health-activity");

        // The same day always yields the same row, so a re-read updates it.
        assert_eq!(first.id, "health-activity-2026-09-17");
        assert_eq!(first.id, second.id);
        assert_eq!(first.external_id, second.external_id);
        assert_eq!(first.timestamp, day_start_timestamp("2026-09-17"));

        let body = first.body.unwrap();
        assert!(body.contains("8123 steps"));
        assert!(body.contains("6.1 km"));
        assert!(body.contains("2450 kcal"));
        assert!(body.contains("1h 20m active"));
    }

    #[test]
    fn sleep_message_reports_the_night_at_wake_up() {
        let night = SleepSummary {
            id: 909,
            date: Some("2026-09-17".into()),
            startdate: 1_757_800_000,
            enddate: 1_757_827_720,
            timezone: None,
            data: SleepData {
                lightsleepduration: Some(14_400),
                deepsleepduration: Some(7_200),
                remsleepduration: Some(6_120),
                wakeupduration: Some(1_800),
                hr_average: Some(54),
                sleep_score: Some(88),
                ..SleepData::default()
            },
        };
        let msg = sleep_message(&night, "health", "health-sleep");

        assert_eq!(msg.id, "health-sleep-909");
        assert_eq!(msg.timestamp, 1_757_827_720);
        let body = msg.body.unwrap();
        assert!(body.contains("Night of 2026-09-17"));
        assert!(body.contains("7h 42m asleep"));
        assert!(body.contains("score 88"));
        assert_eq!(msg.metadata.unwrap()["sleep_score"], 88);
    }

    #[test]
    fn workout_message_names_the_sport_and_sums_the_session() {
        let workout = Workout {
            id: 4242,
            category: 2,
            startdate: 1_757_900_000,
            enddate: 1_757_903_600,
            date: Some("2026-09-15".into()),
            timezone: None,
            deviceid: Some("watch".into()),
            data: WorkoutData {
                calories: Some(612.0),
                effduration: Some(3_300),
                distance: Some(10_500.0),
                hr_average: Some(148),
                hr_max: Some(176),
                ..WorkoutData::default()
            },
        };
        let msg = workout_message(&workout, "health", "health-workouts");

        assert_eq!(msg.id, "health-workout-4242");
        assert_eq!(msg.timestamp, 1_757_900_000);
        let body = msg.body.unwrap();
        assert!(body.starts_with("Run — "));
        assert!(body.contains("1h"));
        assert!(body.contains("10.5 km"));
        assert!(body.contains("612 kcal"));
        assert!(body.contains("148 bpm avg"));
        assert_eq!(msg.metadata.unwrap()["sport"], "Run");
    }

    #[test]
    fn workout_message_falls_back_on_an_unknown_sport() {
        let workout = Workout {
            id: 1,
            category: 9_999,
            startdate: 10,
            enddate: 20,
            date: None,
            timezone: None,
            deviceid: None,
            data: WorkoutData::default(),
        };
        let body = workout_message(&workout, "health", "c").body.unwrap();
        assert!(body.starts_with("Workout #9999 — "));
    }

    #[test]
    fn heart_message_reports_an_ecg_with_its_afib_verdict() {
        let measure = HeartMeasure {
            deviceid: Some("scanwatch".into()),
            model: Some(91),
            heart_rate: Some(61),
            timestamp: 1_757_900_000,
            timezone: None,
            ecg: Some(Ecg {
                signalid: 777,
                afib: Some(1),
            }),
            bloodpressure: None,
        };
        let msg = heart_message(&measure, "health", "health-heart");

        assert_eq!(msg.id, "health-heart-ecg777");
        let body = msg.body.unwrap();
        assert!(body.starts_with("ECG recording — "));
        assert!(body.contains("AFib detected"));
        assert!(body.contains("61 bpm"));
        assert_eq!(msg.metadata.unwrap()["signalid"], 777);
    }

    #[test]
    fn heart_message_without_an_ecg_keys_on_the_instant() {
        let measure = HeartMeasure {
            deviceid: None,
            model: None,
            heart_rate: Some(58),
            timestamp: 1_757_900_123,
            timezone: None,
            ecg: None,
            bloodpressure: Some(BloodPressure {
                systole: Some(118),
                diastole: Some(74),
            }),
        };
        let msg = heart_message(&measure, "health", "health-heart");

        assert_eq!(msg.id, "health-heart-hr1757900123");
        let body = msg.body.unwrap();
        assert!(body.starts_with("Heart measurement — "));
        assert!(body.contains("118/74 mmHg"));
    }

    #[test]
    fn device_message_is_one_stable_row_per_device() {
        let device = Device {
            deviceid: "abc123".into(),
            device_type: Some("Scale".into()),
            model: Some("Body+".into()),
            model_id: Some(5),
            battery: Some("high".into()),
            timezone: None,
            first_session_date: Some(1_700_000_000),
            last_session_date: Some(1_757_900_000),
        };
        let first = device_message(&device, "health", "health-devices");
        let second = device_message(&device, "health", "health-devices");

        assert_eq!(first.id, "health-device-abc123");
        assert_eq!(first.id, second.id);
        assert_eq!(first.timestamp, 1_757_900_000);
        let body = first.body.unwrap();
        assert!(body.starts_with("Body+"));
        assert!(body.contains("battery high"));
        assert_eq!(second.metadata.unwrap()["battery"], "high");
    }

    #[test]
    fn window_start_backfills_once_then_narrows() {
        let now = 1_000_000_000;
        let backfill = now - 365 * 86_400;
        assert_eq!(window_start(true, backfill, now), backfill);
        assert_eq!(
            window_start(false, backfill, now),
            now - RECHECK_WINDOW_DAYS * 86_400
        );
        // A backfill shorter than the re-check window is never widened.
        let short = now - 2 * 86_400;
        assert_eq!(window_start(false, short, now), short);
    }

    #[test]
    fn ymd_round_trips_through_day_start() {
        let ts = day_start_timestamp("2026-09-17");
        assert_eq!(to_ymd(ts), "2026-09-17");
    }

    #[test]
    fn conversation_ids_are_namespaced_per_stream() {
        assert_eq!(conversation_id("health", Stream::Sleep), "health-sleep");
        assert_eq!(
            conversation_external_id("health", Stream::Measures),
            "withings_health_measures"
        );
    }
}
