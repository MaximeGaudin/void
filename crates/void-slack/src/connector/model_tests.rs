//! Random sequences against a small Slack: whatever the order of messages,
//! edits, deletions, socket losses, restarts and refused requests, a pass that
//! reads everything leaves the store equal to Slack.
//!
//! Paging of the simulated server. Documented (docs.slack.dev, methods
//! `conversations.history` and `conversations.replies`):
//! - `oldest` and `latest` are excluded unless `inclusive`;
//! - the history returns the most recent messages first, the replies the
//!   earliest first;
//! - `has_more` and `response_metadata.next_cursor` say that there is more; a
//!   page may be shorter than `limit` before the end;
//! - `ts` of `conversations.replies` may be a reply, and an unknown one gives
//!   `thread_not_found`.
//!
//! Not documented, simulated as clients report it: with `oldest` alone the
//! history pages go forward from `oldest`; the parent comes with every page of
//! replies, whatever `oldest`; a deleted parent leaves a `tombstone`.
//!
//! Not demanded, because nothing in Slack's answers tells it without asking
//! for every thread and every old message again: what changed offline to a
//! message further back than the overlap, the edit of a reply before the
//! cursor, and replies to an old message in a thread void does not follow.
//! Nor the deletion of a message older than a week and than all that Slack
//! shows: Slack hides old messages too.
//!
//! `VOID_MODEL_SEEDS=5000 cargo test -p void-slack model` tries more;
//! `VOID_MODEL_FIRST_SEED=42 VOID_MODEL_SEEDS=1` replays one.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::sync::mpsc;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use void_core::db::{Database, SearchFilter};
use void_core::hooks::{Clock, Hook, HookExecResult, HookExecutor, HookRunner, RunStatus, Trigger};

use super::sync::{history_cursor_key, ts_sort_key};
use super::sync_tests::{channel_json, test_connector};
use super::SlackConnector;

const DAY: i64 = 86_400;
const ME: &str = "UME";
const HOOK_MAX_AGE: i64 = 6 * 3_600;
/// Before the cursor, a pass reads again at most this far.
const OVERLAP: i64 = 2 * DAY;

/// Small deterministic generator (SplitMix64).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// A number below `n`.
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum State {
    There,
    /// Deleted, but its replies remain.
    Tombstone,
    Gone,
}

#[derive(Clone, Debug)]
struct Msg {
    channel: usize,
    ts: String,
    user: &'static str,
    text: String,
    edited: Option<i64>,
    /// `ts` of the parent, for a reply.
    parent: Option<String>,
    broadcast: bool,
    state: State,
    /// An edit or a deletion that no event told since the last whole pass.
    changed_offline: bool,
    /// It happened offline during the current pass, too late for it perhaps.
    missed_in_pass: bool,
    /// Deleted during the current pass, which perhaps still read it.
    deleted_in_pass: bool,
    /// Seen in the store as it is in Slack.
    verified: bool,
    /// Nothing is demanded of its text or presence any more.
    out_of_reach: bool,
}

impl Msg {
    fn key(&self) -> (i64, i64) {
        ts_sort_key(&self.ts)
    }
    /// A reply that was not sent to the channel too.
    fn is_plain_reply(&self) -> bool {
        self.parent.is_some() && !self.broadcast
    }
    fn in_history(&self) -> bool {
        self.state != State::Gone && !self.is_plain_reply()
    }
}

/// Slack: the truth, the Web API and the events.
struct Slack {
    rng: Rng,
    now: Arc<AtomicI64>,
    seq: u32,
    msgs: Vec<Msg>,
    channels: usize,
    /// Most messages of one page.
    page: usize,
    /// Channels whose history is refused.
    refused: HashSet<usize>,
    /// Requests still to be answered with 429.
    rate_limited: usize,
    /// Chance that something happens while a request is answered.
    busy: usize,
    /// Chance that the socket is lost while a request is answered.
    drops: usize,
    /// Where events go; none while the socket is down.
    connected: bool,
    events: mpsc::UnboundedSender<Value>,
    /// Requests of the current pass that were answered.
    requests: Vec<String>,
    log: Vec<String>,
}

fn channel_id(index: usize) -> String {
    format!("C{index}")
}

impl Slack {
    fn say(&mut self, line: String) {
        let now = self.now.load(Ordering::SeqCst);
        self.log.push(format!("{now} {line}"));
    }

    fn find(&self, channel: usize, ts: &str) -> Option<usize> {
        self.msgs
            .iter()
            .position(|m| m.channel == channel && m.ts == ts)
    }

    /// Replies that are still there, earliest first.
    fn replies(&self, channel: usize, parent: &str) -> Vec<&Msg> {
        self.msgs
            .iter()
            .filter(|m| {
                m.channel == channel
                    && m.parent.as_deref() == Some(parent)
                    && m.state == State::There
            })
            .collect()
    }

    fn json(&self, m: &Msg) -> Value {
        let mut out = json!({"type": "message", "ts": m.ts, "user": m.user, "text": m.text});
        if let Some(at) = m.edited {
            out["edited"] = json!({"user": m.user, "ts": format!("{at}.000000")});
        }
        if let Some(parent) = &m.parent {
            out["thread_ts"] = json!(parent);
            if m.broadcast {
                out["subtype"] = json!("thread_broadcast");
            }
        } else {
            let replies = self.replies(m.channel, &m.ts);
            if let Some(last) = replies.last() {
                out["thread_ts"] = json!(m.ts);
                out["reply_count"] = json!(replies.len());
                out["latest_reply"] = json!(last.ts);
            }
        }
        if m.state == State::Tombstone {
            out["subtype"] = json!("tombstone");
            out["user"] = json!("USLACKBOT");
            out["text"] = json!("This message was deleted.");
        }
        out
    }

    fn send(&mut self, channel: usize, mut event: Value) {
        event["type"] = json!("message");
        event["channel"] = json!(channel_id(channel));
        if self.connected {
            let _ = self.events.send(json!({"event": event}));
        }
    }

    fn post(&mut self, channel: usize, at: i64, parent: Option<String>) {
        self.seq += 1;
        let msg = Msg {
            channel,
            ts: format!("{at}.{:06}", self.seq),
            user: ["U1", "U2", ME][self.rng.below(3)],
            text: format!("text {}", self.seq),
            edited: None,
            broadcast: parent.is_some() && self.rng.chance(15),
            parent,
            state: State::There,
            changed_offline: false,
            missed_in_pass: !self.connected,
            deleted_in_pass: false,
            verified: false,
            out_of_reach: false,
        };
        self.say(format!(
            "post C{channel} {} by {} in {:?} live={}",
            msg.ts, msg.user, msg.parent, self.connected
        ));
        let event = self.json(&msg);
        self.msgs.push(msg);
        self.send(channel, event);
    }

    fn edit(&mut self, index: usize) {
        self.seq += 1;
        self.msgs[index].text = format!("edited {}", self.seq);
        self.msgs[index].edited = Some(self.now.load(Ordering::SeqCst));
        self.msgs[index].changed_offline |= !self.connected;
        self.msgs[index].missed_in_pass |= !self.connected;
        let msg = self.msgs[index].clone();
        self.say(format!(
            "edit C{} {} live={}",
            msg.channel, msg.ts, self.connected
        ));
        let mut message = self.json(&msg);
        if let Some(fields) = message.as_object_mut() {
            // An event does not say how many replies there are.
            fields.retain(|key, _| key != "reply_count" && key != "latest_reply");
        }
        let event = json!({"subtype": "message_changed", "message": message});
        self.send(msg.channel, event);
    }

    fn delete(&mut self, index: usize) {
        let (channel, ts) = (self.msgs[index].channel, self.msgs[index].ts.clone());
        let has_replies = !self.replies(channel, &ts).is_empty();
        self.msgs[index].deleted_in_pass = true;
        self.msgs[index].state = if has_replies {
            State::Tombstone
        } else {
            State::Gone
        };
        self.msgs[index].changed_offline |= !self.connected;
        self.msgs[index].missed_in_pass |= !self.connected;
        self.say(format!(
            "delete C{channel} {ts} tombstone={has_replies} live={}",
            self.connected
        ));
        let event = if has_replies {
            json!({"subtype": "message_changed", "message": self.json(&self.msgs[index])})
        } else {
            json!({"subtype": "message_deleted", "deleted_ts": ts})
        };
        self.send(channel, event);
        // The last reply takes the tombstone of its parent along.
        if let Some(parent) = self.msgs[index].parent.clone() {
            if self.replies(channel, &parent).is_empty() {
                let parent = self.find(channel, &parent).unwrap();
                if self.msgs[parent].state == State::Tombstone {
                    self.msgs[parent].state = State::Gone;
                }
            }
        }
    }

    /// Something that people do in Slack.
    fn act(&mut self) {
        let channel = self.rng.below(self.channels);
        let now = self.now.load(Ordering::SeqCst);
        // Mostly about recent messages.
        let there: Vec<usize> = (0..self.msgs.len())
            .filter(|i| self.msgs[*i].channel == channel && self.msgs[*i].state == State::There)
            .collect();
        let recent = if self.rng.chance(85) { 8 } else { there.len() };
        let pick = |rng: &mut Rng| {
            let from = there.len().saturating_sub(recent);
            (!there.is_empty()).then(|| there[from + rng.below(there.len() - from)])
        };
        match self.rng.below(10) {
            0..=3 => self.post(channel, now, None),
            4..=6 => {
                let parent = pick(&mut self.rng).map(|i| {
                    let m = &self.msgs[i];
                    m.parent.clone().unwrap_or_else(|| m.ts.clone())
                });
                self.post(channel, now, parent);
            }
            7 => {
                if let Some(i) = pick(&mut self.rng) {
                    self.edit(i);
                }
            }
            _ => {
                if let Some(i) = pick(&mut self.rng) {
                    self.delete(i);
                }
            }
        }
    }

    /// `messages` from the newest (or the earliest) on, one page of them.
    fn page(&self, mut listed: Vec<&Msg>, args: &HashMap<String, String>, back: bool) -> Value {
        let bound = |name: &str| args.get(name).map(|ts| ts_sort_key(ts));
        let inclusive = args.get("inclusive").is_some_and(|v| v == "true");
        let (oldest, latest) = (bound("oldest"), bound("latest"));
        listed.retain(|m| {
            let key = m.key();
            let edge = inclusive && (Some(key) == oldest || Some(key) == latest);
            edge || (oldest.is_none_or(|o| key > o) && latest.is_none_or(|l| key < l))
        });
        listed.sort_by_key(|m| m.key());
        if back {
            listed.reverse();
        }
        let from = args.get("cursor").map_or(0, |after| {
            let after = ts_sort_key(after);
            listed
                .iter()
                .position(|m| {
                    if back {
                        m.key() < after
                    } else {
                        m.key() > after
                    }
                })
                .unwrap_or(listed.len())
        });
        let limit: usize = args["limit"].parse().unwrap();
        let end = listed.len().min(from + limit.min(self.page));
        let page = &listed[from..end];
        let more = end < listed.len();
        let mut messages: Vec<Value> = page.iter().map(|m| self.json(m)).collect();
        // Not documented: without `latest` the pages go forward, each one
        // still newest first.
        if args["path"] == "/conversations.history" && !back {
            messages.reverse();
        }
        json!({"ok": true, "messages": messages, "has_more": more,
               "response_metadata": {"next_cursor": if more { page[page.len() - 1].ts.as_str() } else { "" }}})
    }

    fn history(&self, channel: usize, args: &HashMap<String, String>) -> Value {
        let listed: Vec<&Msg> = self
            .msgs
            .iter()
            .filter(|m| m.channel == channel && m.in_history())
            .collect();
        let back = args.contains_key("latest") || !args.contains_key("oldest");
        self.page(listed, args, back)
    }

    fn thread(&self, channel: usize, args: &HashMap<String, String>) -> Value {
        let not_found = json!({"ok": false, "error": "thread_not_found"});
        let Some(asked) = self.find(channel, &args["ts"]).map(|i| &self.msgs[i]) else {
            return not_found;
        };
        if asked.state == State::Gone {
            return not_found;
        }
        let root_ts = asked.parent.clone().unwrap_or_else(|| asked.ts.clone());
        let mut out = self.page(self.replies(channel, &root_ts), args, false);
        if let Some(root) = self.find(channel, &root_ts) {
            let root = self.json(&self.msgs[root]);
            out["messages"].as_array_mut().unwrap().insert(0, root);
        }
        out
    }

    fn answer(&mut self, request: &Request) -> ResponseTemplate {
        let mut args: HashMap<String, String> = request.url.query_pairs().into_owned().collect();
        let path = request.url.path().to_string();
        args.insert("path".into(), path.clone());
        if self.rate_limited > 0 {
            self.rate_limited -= 1;
            return ResponseTemplate::new(429).insert_header("Retry-After", "0");
        }
        let asked = format!("{path}?{}", request.url.query().unwrap_or_default());
        self.say(format!("  {asked}"));
        self.requests.push(asked);
        let channel = args
            .get("channel")
            .and_then(|c| c.strip_prefix('C')?.parse::<usize>().ok());
        let body = match (path.as_str(), channel) {
            ("/users.list", _) => {
                let members = ["U1", "U2", ME].map(
                    |id| json!({"id": id, "name": id, "profile": {"image_72": "https://x/a.png"}}),
                );
                json!({"ok": true, "members": members})
            }
            ("/conversations.list", _) => {
                let channels: Vec<Value> = (0..self.channels)
                    .map(|i| channel_json(&channel_id(i), &channel_id(i)))
                    .collect();
                json!({"ok": true, "channels": channels})
            }
            ("/conversations.info", Some(c)) => {
                json!({"ok": true, "channel": channel_json(&channel_id(c), &channel_id(c))})
            }
            ("/search.messages", _) => json!({"ok": true, "messages": {"matches": []}}),
            (_, Some(c)) if self.refused.contains(&c) => {
                json!({"ok": false, "error": "not_in_channel"})
            }
            ("/conversations.history", Some(c)) => self.history(c, &args),
            ("/conversations.replies", Some(c)) => self.thread(c, &args),
            _ => json!({"ok": false, "error": "unknown_method"}),
        };
        // Life goes on: this happens after the answer was made, and its event
        // arrives before the answer.
        if self.busy > 0 && self.connected && self.rng.chance(self.drops) {
            self.say("socket lost during the pass".into());
            self.connected = false;
        }
        while self.busy > 0 && self.rng.chance(self.busy) {
            self.now.fetch_add(1, Ordering::SeqCst);
            self.act();
        }
        ResponseTemplate::new(200).set_body_json(body)
    }
}

struct Server(Arc<Mutex<Slack>>);

impl Respond for Server {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        self.0.lock().unwrap().answer(request)
    }
}

struct SimulatedClock(Arc<AtomicI64>);

impl Clock for SimulatedClock {
    fn now(&self) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::from_timestamp(self.0.load(Ordering::SeqCst), 0).unwrap()
    }
}

/// Counts the runs of the hook per message id.
#[derive(Default)]
struct Runs(Mutex<HashMap<String, usize>>);

#[async_trait::async_trait]
impl HookExecutor for Runs {
    async fn execute(
        &self,
        _hook: &Hook,
        prompt: &str,
        _run_id: &str,
        _cancel: &tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<HookExecResult> {
        *self.0.lock().unwrap().entry(prompt.into()).or_default() += 1;
        Ok(HookExecResult {
            input_prompt: String::new(),
            raw_output: String::new(),
            result_summary: String::new(),
            status: RunStatus::Success,
            error: None,
        })
    }
}

/// What void knew of a channel before a pass.
struct Before {
    cursor: Option<(i64, i64)>,
    /// Threads with a message stored in the last week.
    followed: HashSet<String>,
}

struct Model {
    slack: Arc<Mutex<Slack>>,
    now: Arc<AtomicI64>,
    uri: String,
    connector: SlackConnector,
    events: mpsc::UnboundedReceiver<Value>,
    db: Arc<Database>,
    runs: Arc<Runs>,
    first_start: i64,
    /// When each message was first seen in the store, with its text.
    stored_at: HashMap<(usize, String), i64>,
}

fn connector(uri: &str, now: &Arc<AtomicI64>) -> SlackConnector {
    let mut connector = test_connector(uri);
    connector.simulated_now = Some(now.clone());
    connector.self_user_id.set(ME.into()).unwrap();
    connector
}

impl Model {
    async fn new(seed: u64, server: &MockServer) -> Self {
        let mut rng = Rng(seed);
        let now = Arc::new(AtomicI64::new(1_700_000_000));
        let (tx, events) = mpsc::unbounded_channel();
        let (channels, page) = (1 + rng.below(3), 2 + rng.below(6));
        let slack = Arc::new(Mutex::new(Slack {
            rng,
            now: now.clone(),
            seq: 0,
            msgs: Vec::new(),
            channels,
            page,
            refused: HashSet::new(),
            rate_limited: 0,
            busy: 0,
            drops: 0,
            connected: false,
            events: tx,
            requests: Vec::new(),
            log: Vec::new(),
        }));
        Mock::given(wiremock::matchers::any())
            .respond_with(Server(slack.clone()))
            .mount(server)
            .await;
        let db = Arc::new(Database::open_in_memory().unwrap());
        let mut hook = Hook::new("model", Trigger::new_message(None), "{message_id}");
        hook.max_message_age_secs = HOOK_MAX_AGE as u64;
        let runs = Arc::new(Runs::default());
        let runner = HookRunner::new(vec![hook])
            .with_executor(runs.clone())
            .with_clock(Arc::new(SimulatedClock(now.clone())));
        db.set_hook_runner(Arc::new(runner));
        Self {
            connector: connector(&server.uri(), &now),
            uri: server.uri(),
            slack,
            now,
            events,
            db,
            runs,
            first_start: 0,
            stored_at: HashMap::new(),
        }
    }

    fn slack(&self) -> std::sync::MutexGuard<'_, Slack> {
        self.slack.lock().unwrap()
    }

    /// Messages in the store: timestamp to text, `None` for a tombstone.
    fn stored(&self, channel: usize) -> BTreeMap<String, Option<String>> {
        let conversation = format!("test-slack-{}", channel_id(channel));
        let rows = self
            .db
            .list_messages(&conversation, 100_000, None, None)
            .unwrap();
        let count = rows.len();
        let stored: BTreeMap<String, Option<String>> = rows
            .into_iter()
            .map(|m| {
                let ts = super::ids::message_ts(&m.external_id).to_string();
                assert_eq!(m.is_deleted(), m.body.is_none(), "{ts}");
                assert!(!m.is_deleted() || m.is_archived, "{ts} is in the inbox");
                (ts, m.body)
            })
            .collect();
        assert_eq!(count, stored.len(), "a message is stored twice");
        stored
    }

    /// Let the hooks run and note what is new in the store.
    async fn observe(&mut self) {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        let now = self.now.load(Ordering::SeqCst);
        let channels = self.slack().channels;
        for channel in 0..channels {
            let stored = self.stored(channel);
            for ts in stored
                .iter()
                .filter(|(_, text)| text.is_some())
                .map(|s| s.0)
            {
                self.stored_at.entry((channel, ts.clone())).or_insert(now);
            }
            for m in self.slack().msgs.iter_mut() {
                if m.channel == channel && m.state == State::There {
                    m.verified |= stored.get(&m.ts) == Some(&Some(m.text.clone()));
                }
            }
        }
    }

    async fn wait(&mut self, secs: i64) {
        self.observe().await;
        self.now.fetch_add(secs, Ordering::SeqCst);
    }

    async fn deliver(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            self.connector.handle_socket_event(&event, &self.db).await;
        }
        self.observe().await;
    }

    fn before(&self, channel: usize) -> Before {
        let key = history_cursor_key(&channel_id(channel));
        let cursor = self.db.get_sync_state("test-slack", &key).unwrap();
        let conversation = format!("test-slack-{}", channel_id(channel));
        let since = self.now.load(Ordering::SeqCst) - 7 * DAY;
        let followed = self
            .db
            .list_messages(&conversation, 100_000, Some(since), None)
            .unwrap()
            .into_iter()
            .filter_map(|m| Some(m.context_id?.strip_prefix("test-slack-thread-")?.into()))
            .collect();
        Before {
            cursor: cursor.as_deref().map(ts_sort_key),
            followed,
        }
    }

    /// One pass over the history, with the events that arrive meanwhile.
    /// Returns whether it read everything.
    async fn pass(&mut self, starting: bool) -> bool {
        let channels = self.slack().channels;
        let before: Vec<Before> = (0..channels).map(|c| self.before(c)).collect();
        {
            let mut slack = self.slack();
            slack.requests.clear();
            for m in &mut slack.msgs {
                (m.missed_in_pass, m.deleted_in_pass) = (false, false);
            }
            slack.say(format!("pass starting={starting}"));
        }
        let result = {
            let pass = self.connector.history_pass(&self.db, starting);
            tokio::pin!(pass);
            loop {
                tokio::select! {
                    biased;
                    Some(event) = self.events.recv() => {
                        self.connector.handle_socket_event(&event, &self.db).await;
                    }
                    result = &mut pass => break result,
                }
            }
        };
        self.deliver().await;
        self.slack().say(format!("pass gave {result:?}"));
        self.check_requests(&before);
        let clean = matches!(result, Ok(0));
        let asked = |channel| {
            let history = format!("/conversations.history?channel={}&", channel_id(channel));
            let slack = self.slack();
            let mut requests = slack.requests.iter();
            requests.any(|r| r.starts_with(&history))
        };
        for (channel, before) in before.iter().enumerate() {
            // A pass that ends early has read the channels whose cursor moved.
            if (clean && asked(channel)) || self.before(channel).cursor != before.cursor {
                self.check(channel, before);
            }
        }
        clean
    }

    /// Whether the pass had to bring `m` up to date.
    fn in_reach(&self, slack: &Slack, m: &Msg, before: &Before) -> bool {
        let Some(cursor) = before.cursor else {
            // The first import: a week.
            let from = self.now.load(Ordering::SeqCst) - 7 * DAY;
            let root = m.parent.as_ref().filter(|_| !m.broadcast);
            let shown = root.map_or(m.key().0, |root| ts_sort_key(root).0);
            return shown > from;
        };
        let near = |key: (i64, i64)| {
            let between = slack.msgs.iter().filter(|o| {
                let listed = o.in_history() || (o.deleted_in_pass && !o.is_plain_reply());
                o.channel == m.channel && listed && o.key() > key && o.key() <= cursor
            });
            key > cursor || (key.0 > cursor.0 - OVERLAP && between.count() < slack.page)
        };
        // Slack hides old messages: only between others that it shows, or in
        // the last week, a missing one is a deleted one.
        let week = self.now.load(Ordering::SeqCst) - 7 * DAY;
        let visible = |key: (i64, i64)| {
            key.0 > week
                || slack.msgs.iter().any(|o| {
                    o.channel == m.channel
                        && o.in_history()
                        && o.key() < key
                        && o.key().0 > cursor.0 - OVERLAP
                })
        };
        let gone = m.state == State::Gone;
        let Some(parent) = &m.parent else {
            return near(m.key()) && (!gone || visible(m.key()));
        };
        let thread_gone = slack
            .find(m.channel, parent)
            .is_some_and(|i| slack.msgs[i].state == State::Gone);
        if thread_gone && ts_sort_key(parent).0 <= week {
            return false;
        }
        if m.broadcast && m.state == State::There && near(m.key()) {
            return true;
        }
        // The parent only tells how many replies there are: one that void never
        // stored hides that another is gone.
        let hidden = slack
            .replies(m.channel, parent)
            .iter()
            .any(|r| !self.stored_at.contains_key(&(r.channel, r.ts.clone())));
        if m.state != State::There && m.key() <= cursor && hidden {
            return false;
        }
        let read = near(ts_sort_key(parent)) || before.followed.contains(parent);
        read && (m.key() > cursor || (m.state != State::There && m.key().0 > cursor.0 - OVERLAP))
    }

    fn check(&self, channel: usize, before: &Before) {
        let stored = self.stored(channel);
        let mut slack = self.slack();
        let out: Vec<usize> = (0..slack.msgs.len())
            .filter(|i| {
                let m = &slack.msgs[*i];
                m.channel == channel
                    && !m.missed_in_pass
                    && (m.changed_offline || !m.verified)
                    && !self.in_reach(&slack, m, before)
            })
            .collect();
        for i in out {
            slack.msgs[i].out_of_reach = true;
        }
        for m in slack.msgs.iter_mut().filter(|m| m.channel == channel) {
            if m.missed_in_pass || m.out_of_reach {
                continue;
            }
            let found = stored.get(&m.ts).cloned();
            if m.state == State::There {
                assert_eq!(found, Some(Some(m.text.clone())), "C{channel} {}", m.ts);
            } else if self.stored_at.contains_key(&(channel, m.ts.clone())) {
                assert_eq!(found, Some(None), "no tombstone: C{channel} {}", m.ts);
            } else {
                assert_eq!(found.flatten(), None, "C{channel} {}", m.ts);
            }
            m.changed_offline = false;
            m.verified = true;
        }
        for ts in stored.keys() {
            assert!(slack.find(channel, ts).is_some(), "unknown message {ts}");
        }
    }

    /// No request twice in a pass, and no more pages than there are.
    fn check_requests(&self, before: &[Before]) {
        let slack = self.slack();
        let mut seen = HashSet::new();
        let reads = slack.requests.iter();
        for request in reads.filter(|r| r.starts_with("/conversations")) {
            assert!(seen.insert(request), "asked twice in a pass: {request}");
        }
        for (channel, before) in before.iter().enumerate() {
            let from = format!(
                "/conversations.history?channel={}&limit=200",
                channel_id(channel)
            );
            let pages = slack.requests.iter().filter(|r| r.starts_with(&from));
            let unread = slack.msgs.iter().filter(|m| {
                m.channel == channel && before.cursor.is_none_or(|cursor| m.key() > cursor)
            });
            let most = unread.count() / slack.page + 3;
            assert!(pages.count() <= most, "C{channel}: more than {most} pages");
        }
    }

    fn check_hooks(&self) {
        let slack = self.slack();
        let runs = self.runs.0.lock().unwrap();
        for m in &slack.msgs {
            let id = format!("test-slack-{}-{}", channel_id(m.channel), m.ts);
            let ran = runs.get(&id).copied().unwrap_or(0);
            let news = m.user != ME && m.key().0 > self.first_start;
            let stored_at = self.stored_at.get(&(m.channel, m.ts.clone()));
            let age = stored_at.map_or(0, |at| at - m.key().0);
            if (age - HOOK_MAX_AGE).abs() < 60 {
                // The clock moved between the hook and `observe`.
                assert!(ran <= 1, "{ran} runs for {id}");
                continue;
            }
            match stored_at {
                Some(at) if news && age <= HOOK_MAX_AGE => {
                    assert_eq!(ran, 1, "hook runs for {id}, stored at {at}");
                }
                // A reply sent just before the first start can come later, when
                // void starts to follow its thread.
                Some(_) if m.user != ME && age <= HOOK_MAX_AGE => {
                    assert!(
                        ran <= usize::from(m.parent.is_some()),
                        "{ran} runs for {id}"
                    )
                }
                // Perhaps stored and deleted within a pass.
                None if news && m.state != State::There => assert!(ran <= 1, "{ran} runs for {id}"),
                _ => assert_eq!(ran, 0, "hook ran for {id}"),
            }
        }
    }

    /// The daemon's reaction to a new connection of the socket: a pass, tried
    /// again as `read_history` does.
    async fn connect(&mut self, starting: bool) {
        self.connector.scope_next_pass(false);
        for _ in 0..4 {
            {
                let mut slack = self.slack();
                slack.connected = true;
                slack.busy = [0, 0, 15, 35][slack.rng.below(4)];
                slack.drops = [0, 0, 5][slack.rng.below(3)];
            }
            let clean = self.pass(starting).await;
            {
                let mut slack = self.slack();
                slack.busy = 0;
                // Without the socket there is one more pass, as after a failure.
                let connected = slack.connected;
                self.connector.scope_next_pass(connected);
                if clean && connected {
                    return;
                }
                if slack.rng.chance(50) {
                    slack.refused.clear();
                    slack.rate_limited = 0;
                }
            }
            self.wait(10).await;
        }
    }

    async fn run(&mut self) {
        // What was there before void: ten days.
        let earlier = self.slack().rng.below(40);
        for _ in 0..earlier {
            self.now.fetch_add(10 * DAY / 40, Ordering::SeqCst);
            self.slack().act();
        }
        self.wait(1).await;
        self.first_start = self.now.load(Ordering::SeqCst);
        self.faults();
        self.connect(true).await;
        let steps = 5 + self.slack().rng.below(15);
        for _ in 0..steps {
            let gap = [2, 60, 1_800, 4 * 3_600, 3 * DAY];
            let gap = gap[[0, 1, 1, 2, 2, 2, 3, 3, 3, 4][self.slack().rng.below(10)]];
            self.wait(gap).await;
            if self.slack().rng.chance(60) {
                self.slack().act();
                self.deliver().await;
                continue;
            }
            // The socket is lost, or void is stopped.
            self.slack().connected = false;
            let missed = {
                let mut slack = self.slack();
                let most = [3, 8, 40][slack.rng.below(3)];
                slack.rng.below(most)
            };
            for _ in 0..missed {
                let secs = [1, 60, 3_600][self.slack().rng.below(3)];
                self.now.fetch_add(secs, Ordering::SeqCst);
                self.slack().act();
            }
            let restart = self.slack().rng.chance(50);
            if restart {
                self.slack().say("restart".into());
                self.connector = connector(&self.uri, &self.now);
            }
            self.faults();
            self.connect(restart).await;
        }
        // Slack answers everything again.
        {
            let mut slack = self.slack();
            slack.refused.clear();
            slack.rate_limited = 0;
            slack.connected = true;
        }
        self.wait(60).await;
        self.connector.scope_next_pass(false);
        assert!(self.pass(false).await, "nothing fails any more");
        self.check_hooks();
        self.check_listings();
    }

    /// What was deleted is neither in the inbox nor in the search.
    fn check_listings(&self) {
        let inbox = self.db.recent_messages(None, None, 100_000, false, true);
        for query in ["text", "edited"] {
            let filter = SearchFilter {
                query,
                include_muted: true,
                ..Default::default()
            };
            let (hits, _) = self.db.search(&filter, 100_000, 0).unwrap();
            assert!(hits.iter().all(|h| !h.message.is_deleted()));
        }
        assert!(inbox.unwrap().iter().all(|m| !m.is_deleted()));
    }

    fn faults(&mut self) {
        let mut slack = self.slack();
        slack.refused.clear();
        slack.rate_limited = 0;
        let channels = slack.channels;
        let channel = slack.rng.below(channels);
        match slack.rng.below(6) {
            0 => {
                slack.refused.insert(channel);
            }
            1 => slack.rate_limited = slack.rng.below(40),
            _ => {}
        }
        let line = format!("refused {:?}, 429 x{}", slack.refused, slack.rate_limited);
        slack.say(line);
    }
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

#[tokio::test]
async fn the_store_follows_slack() {
    use futures_util::FutureExt;

    let first = setting("VOID_MODEL_FIRST_SEED", 0);
    let mut failures = Vec::new();
    let count = setting("VOID_MODEL_SEEDS", 25);
    for seed in first..first + count {
        let server = MockServer::builder()
            .disable_request_recording()
            .start()
            .await;
        let mut model = Model::new(seed, &server).await;
        let run = std::panic::AssertUnwindSafe(model.run());
        if run.catch_unwind().await.is_err() {
            if count == 1 {
                // A panic poisons the lock at most.
                let slack = model.slack.lock().unwrap_or_else(|e| e.into_inner());
                eprintln!("page size {}\n{}", slack.page, slack.log.join("\n"));
            }
            failures.push(seed);
        }
    }
    assert!(failures.is_empty(), "failing seeds: {failures:?}");
}
