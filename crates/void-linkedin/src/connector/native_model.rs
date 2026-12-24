//! The sync, against a simulated LinkedIn on simulated time.
//!
//! Each seed plays another random story: people write, the user reads, writes,
//! archives and brings back on both sides, at any moment, also between two
//! requests of a poll; requests fail or run out, some messages cannot be read,
//! the daemon stops in the middle of a request, and the window grows. What must
//! always hold is checked after each poll, and the rest once all has settled.
//!
//! To look for more: `MODEL_SEEDS=0..5000 cargo test -p void-linkedin --release
//! native_model`. To see one story: `MODEL_SEEDS=42..43 MODEL_TRACE=1`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{Notify, OnceCell};
use void_core::db::{ChangeKind, Database, NewChange, Requested};
use void_core::models::Message;
use void_core::test_fixtures::hooks::{counting_hook_runner, CountingExecutor};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::native::{Memory, NativeLinkedInConnector, DAY_MS, HOUR_MS};
use crate::clock::simulated;
use crate::error::LinkedInError;
use crate::voyager::{Limits, Me, Session, VoyagerClient};

/// Played each time: between them, they fail without any of the fixes that
/// this test led to.
const SEEDS: [u64; 6] = [0, 4, 10, 42, 49, 332];

const MINUTE_MS: i64 = 60 * 1000;
const START: i64 = 1_760_000_000_000;
/// How long all has to settle once nothing happens any more.
const SETTLE_DAYS: i64 = 12;

/// SplitMix64: the same story for the same seed, on every machine.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: i64) -> i64 {
        i64::try_from(self.next() % n.unsigned_abs()).unwrap()
    }

    fn percent(&mut self, chance: i64) -> bool {
        self.below(100) < chance
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[usize::try_from(self.below(from.len() as i64)).unwrap()]
    }
}

struct Sent {
    id: String,
    at: i64,
    own: bool,
    /// People who reacted to it.
    reactions: usize,
    readable: bool,
    /// It left the window before void could read it: only a larger one brings
    /// it, as history.
    too_late: bool,
    /// It came with more messages than there can be hooks waiting.
    crowded: bool,
}

impl Sent {
    fn json(&self) -> Value {
        let sender = if self.own { "ME" } else { "BOB" };
        // Void does not know it under another name.
        let time = if self.readable {
            "deliveredAt"
        } else {
            "sentAt"
        };
        let reactions: &[usize] = match self.reactions {
            0 => &[],
            _ => &[self.reactions],
        };
        let reactions: Vec<_> = reactions
            .iter()
            .map(|count| json!({"emoji": "👍", "count": count, "viewerReacted": false}))
            .collect();
        json!({"entityUrn": format!("urn:li:msg_message:(urn:li:fsd_profile:ME,{})", self.id),
               "body": {"text": "hello"}, time: self.at, "reactionSummaries": reactions,
               "sender": {"entityUrn":
                   format!("urn:li:msg_messagingParticipant:urn:li:fsd_profile:{sender}")}})
    }
}

/// A conversation, as LinkedIn has it.
struct Conv {
    id: String,
    /// In the "Other" list.
    other: bool,
    archived: bool,
    /// Whether the user opened it since the last message.
    opened: bool,
    messages: Vec<Sent>,
    /// Its messages cannot be read until then.
    fails_until: i64,
    /// The user has dealt with the messages up to then, on either side.
    handled_up_to: i64,
    /// The user brought it back in void, and did not archive it since.
    wanted: bool,
}

impl Conv {
    fn last(&self) -> i64 {
        self.messages.last().map_or(0, |m| m.at)
    }
}

/// What a story may hold.
#[derive(Debug)]
struct Setup {
    limits: (usize, usize),
    interval_ms: i64,
    /// Conversations and messages in a page.
    list: usize,
    page: usize,
    backfill_days: i64,
    /// Chances in a thousand, at each request.
    failure: i64,
    stop: i64,
    event: i64,
    unreadable: bool,
}

struct World {
    rng: Rng,
    clock: Arc<AtomicI64>,
    db: Arc<Database>,
    setup: Setup,
    convs: Vec<Conv>,
    /// Whether things still happen.
    lively: bool,
    reads: VecDeque<i64>,
    changes: VecDeque<i64>,
    /// Requests for messages, by conversation.
    asked: BTreeMap<String, usize>,
    requests: usize,
    /// Messages of others that void showed in the inbox.
    shown: BTreeSet<String>,
    /// Conversations the user moved in void since the last poll began.
    moved: BTreeSet<String>,
    problems: Vec<String>,
    trace: Vec<String>,
}

type Shared = Arc<Mutex<World>>;

fn lock(world: &Shared) -> MutexGuard<'_, World> {
    world.lock().unwrap_or_else(|e| e.into_inner())
}

impl World {
    fn now(&self) -> i64 {
        self.clock.load(Ordering::SeqCst)
    }

    fn pass(&self, ms: i64) {
        self.clock.fetch_add(ms, Ordering::SeqCst);
    }

    fn log(&mut self, what: impl std::fmt::Display) {
        let at = self.now() - START;
        let (day, minutes) = (at.div_euclid(DAY_MS), at.rem_euclid(DAY_MS) / MINUTE_MS);
        let (hour, minute) = (minutes / 60, minutes % 60);
        self.trace
            .push(format!("day {day} {hour:02}:{minute:02} {what}"));
    }

    fn problem(&mut self, what: String) {
        self.log(format!("PROBLEM: {what}"));
        self.problems.push(what);
    }

    fn write(&mut self, i: usize, at: i64, own: bool) {
        let readable = !self.setup.unreadable || !self.rng.percent(3);
        let conv = &mut self.convs[i];
        let id = format!("{}-{}", conv.id, conv.messages.len());
        // Two never have the same time: void could not tell which is last.
        let at = at.max(conv.last() + 1000);
        conv.messages.push(Sent {
            id: id.clone(),
            at,
            own,
            reactions: 0,
            readable,
            too_late: false,
            crowded: false,
        });
        if own {
            conv.opened = true;
            conv.handled_up_to = at;
        } else {
            conv.opened = false;
            conv.archived = false;
        }
        let who = if own { "the user" } else { "someone" };
        let odd = if readable { "" } else { ", unreadable" };
        if at >= START {
            self.log(format!("{who} writes {id}{odd}"));
        }
    }

    fn new_conv(&mut self) -> usize {
        let id = format!("2-{}", self.convs.len());
        let other = self.rng.percent(25);
        self.convs.push(Conv {
            id,
            other,
            archived: false,
            opened: false,
            messages: Vec::new(),
            fails_until: 0,
            handled_up_to: 0,
            wanted: false,
        });
        self.convs.len() - 1
    }

    /// What was there before void.
    fn populate(&mut self) {
        for _ in 0..self.rng.pick(&[0, 1, 5, 12, 30]) {
            let i = self.new_conv();
            let count = self.rng.pick(&[1, 1, 2, 5, 40]);
            let mut at = START - self.rng.below(45 * DAY_MS) - HOUR_MS;
            let mut times = Vec::new();
            for _ in 0..count {
                times.push(at);
                at -= self.rng.below(DAY_MS / 2) + 1000;
            }
            for at in times.into_iter().rev() {
                let own = self.rng.percent(40);
                self.write(i, at, own);
            }
            let archived = self.rng.percent(30);
            let opened = archived || self.rng.percent(60);
            let conv = &mut self.convs[i];
            conv.archived = archived;
            conv.opened |= opened;
        }
    }

    fn stored(&self, id: &str) -> Vec<Message> {
        let conversation = format!("li-{id}");
        let all = self.db.list_messages(&conversation, i64::MAX, None, None);
        all.unwrap()
    }

    /// The user looks at a conversation in void, then moves it.
    fn move_in_void(&mut self, i: usize, archive: bool) {
        let id = self.convs[i].id.clone();
        let stored = self.stored(&id);
        let shown: Vec<_> = stored.iter().filter(|m| !m.is_archived).collect();
        if stored.is_empty() || shown.is_empty() == archive {
            return;
        }
        let last = shown.iter().map(|m| m.timestamp).max();
        for message in &shown {
            self.shown.insert(message.external_id.clone());
        }
        let conversation = format!("li-{id}");
        self.db
            .set_conversation_archived(&conversation, archive)
            .unwrap();
        let (kind, name) = match archive {
            true => (ChangeKind::Archive, "archives"),
            false => (ChangeKind::Unarchive, "brings back"),
        };
        let change = NewChange {
            conversation_id: conversation,
            connection_id: "li".into(),
            external_id: format!("linkedin_li_{id}"),
            kind,
            data: None,
            reaction: None,
            archived_up_to: last.unwrap_or(0),
            from_inbox: archive,
        };
        // Made at once, or left to the daemon.
        let now = self.now() / 1000;
        let wait = self.rng.percent(50);
        let hold = wait.then_some(now + self.rng.below(7200));
        let requested = self.db.request_change(&change, hold, now).unwrap();
        let how = match &requested {
            Requested::Claimed(_) => "at once",
            Requested::Waiting(_) => "later on LinkedIn",
            Requested::NothingToDo => "not sent yet",
            Requested::Overtaken => "overtaken",
        };
        self.log(format!("the user {name} {id} in void, {how}"));
        let conv = &mut self.convs[i];
        // Void takes back an archive it did not send: it does not know of the
        // one the user made on LinkedIn.
        let unaware = matches!(requested, Requested::NothingToDo) && conv.archived;
        conv.wanted = !archive && !unaware;
        if let Some(last) = last {
            conv.handled_up_to = conv.handled_up_to.max(last * 1000 + 999);
        }
        if let Requested::Claimed(change) = requested {
            conv.archived = archive;
            self.db.change_done(&change).unwrap();
        }
        self.moved.insert(id);
    }

    /// Something happens on LinkedIn or in void.
    fn event(&mut self) {
        let now = self.now();
        if self.convs.is_empty() || self.rng.percent(12) {
            let i = self.new_conv();
            self.write(i, now, false);
            return;
        }
        // Mostly in the conversations of the moment.
        let some = self.convs.len().min(4) as i64;
        let all = self.convs.len() as i64;
        let i = match self.rng.percent(70) {
            true => all - 1 - self.rng.below(some),
            false => self.rng.below(all),
        };
        let i = usize::try_from(i).unwrap();
        let id = self.convs[i].id.clone();
        match self.rng.below(100) {
            0..32 => self.write(i, now, false),
            32..36 => {
                // Many at once.
                for _ in 0..self.rng.pick(&[5, 30, 70]) {
                    let own = self.rng.percent(20);
                    self.pass(1000);
                    let now = self.now();
                    self.write(i, now, own);
                }
            }
            36..48 => self.write(i, now, true),
            48..56 => {
                self.log(format!("the user opens {id}"));
                self.convs[i].opened = true;
                self.convs[i].handled_up_to = now;
            }
            56..66 => {
                // Often without opening it.
                let conv = &mut self.convs[i];
                conv.archived = true;
                conv.wanted = false;
                let opened = conv.opened;
                self.log(format!("the user archives {id}, opened: {opened}"));
            }
            66..70 => {
                self.log(format!("the user brings {id} back"));
                self.convs[i].archived = false;
            }
            70..82 => self.move_in_void(i, true),
            82..92 => self.move_in_void(i, false),
            92..95 => {
                let message = self.convs[i].messages.last_mut().unwrap();
                message.reactions += 1;
                let id = message.id.clone();
                self.log(format!("someone reacts to {id}"));
            }
            _ => {
                let until = now + self.rng.below(DAY_MS);
                self.log(format!("{id} fails for {} h", (until - now) / HOUR_MS));
                self.convs[i].fails_until = until;
            }
        }
    }

    /// No more than void promises, whatever the restarts.
    fn count(&mut self, is_read: bool) {
        let now = self.now();
        let (hour, day) = match is_read {
            true => self.setup.limits,
            false => (10, 40),
        };
        let made = if is_read {
            &mut self.reads
        } else {
            &mut self.changes
        };
        made.push_back(now);
        while made.front().is_some_and(|at| *at <= now - DAY_MS) {
            made.pop_front();
        }
        let last_hour = made.iter().filter(|at| **at > now - HOUR_MS).count();
        let last_day = made.len();
        if last_hour > hour || last_day > day {
            self.problem(format!(
                "{last_hour} requests in an hour, {last_day} in a day"
            ));
        }
    }

    fn respond(&mut self, request: &Request) -> Answer {
        self.requests += 1;
        self.count(request.method.as_str() == "GET");
        // The gap between two requests.
        let gap = 5000 + self.rng.below(7000);
        self.pass(gap);
        if self.lively {
            let (event, stop, failure) = (self.setup.event, self.setup.stop, self.setup.failure);
            if self.rng.below(1000) < event {
                self.event();
            }
            if self.rng.below(1000) < stop {
                return Answer::Stop;
            }
            if self.rng.below(1000) < failure {
                self.log("a request fails");
                return Answer::Json(500, Value::Null);
            }
        }
        let path = request.url.path().to_string();
        let query: BTreeMap<_, _> = request.url.query_pairs().into_owned().collect();
        let empty = BTreeMap::new();
        let (kind, variables) = match query.get("variables") {
            Some(v) => (query["queryId"].split('.').next().unwrap(), variables(v)),
            None => ("", empty),
        };
        let body = match (path.as_str(), kind) {
            ("/voyager/api/me", _) => json!({"miniProfile": {
                "entityUrn": "urn:li:fs_miniProfile:ME", "objectUrn": "urn:li:member:1",
                "firstName": "Me", "lastName": "X"}}),
            ("/voyager/api/voyagerMessagingDashMessengerConversations", _) => {
                let body: Value = request.body_json().unwrap();
                let id = tail(body["conversationUrns"][0].as_str().unwrap());
                let archived = query["action"] == "addCategory";
                self.log(format!("void moves {id} on LinkedIn, archived: {archived}"));
                let conv = self.convs.iter_mut().find(|c| c.id == id).unwrap();
                conv.archived = archived;
                Value::Null
            }
            (_, "messengerConversations") => self.list(&variables),
            (_, "messengerMessages") => match self.messages(&variables) {
                Some(page) => page,
                None => return Answer::Json(500, Value::Null),
            },
            _ => json!({"elements": []}),
        };
        Answer::Json(200, body)
    }

    fn list(&mut self, variables: &BTreeMap<String, String>) -> Value {
        let category = variables["category"].as_str();
        self.log(format!(
            "void lists {category} from {:?}",
            variables.get("nextCursor")
        ));
        let mut all: Vec<_> = self
            .convs
            .iter()
            .filter(|c| !c.messages.is_empty())
            .filter(|c| match category {
                "PRIMARY_INBOX" => !c.archived && !c.other,
                "SECONDARY_INBOX" => !c.archived && c.other,
                _ => c.archived,
            })
            .collect();
        all.sort_by_key(|c| std::cmp::Reverse((c.last(), &c.id)));
        if let Some(cursor) = variables.get("nextCursor") {
            let (at, id) = cursor.split_once('_').unwrap();
            let after = (at.parse::<i64>().unwrap(), id);
            all.retain(|c| (c.last(), c.id.as_str()) < after);
        }
        let more = all.len() > self.setup.list;
        all.truncate(self.setup.list);
        let next = all.last().filter(|_| more);
        let next = next.map(|c| format!("{}_{}", c.last(), c.id));
        let elements: Vec<_> = all
            .iter()
            .map(|c| {
                json!({"entityUrn": format!("urn:li:msg_conversation:(urn:li:fsd_profile:ME,{})", c.id),
                       "lastActivityAt": c.last(), "read": c.opened,
                       "unreadCount": i64::from(!c.opened), "groupChat": false,
                       "messages": {"elements": [c.messages.last().unwrap().json()]}})
            })
            .collect();
        json!({"data": {"messengerConversationsByCategoryQuery": {
            "metadata": {"nextCursor": next}, "elements": elements}}})
    }

    fn messages(&mut self, variables: &BTreeMap<String, String>) -> Option<Value> {
        let id = tail(&variables["conversationUrn"]).to_string();
        *self.asked.entry(id.clone()).or_default() += 1;
        self.log(format!(
            "void reads {id} from {:?}",
            variables.get("prevCursor")
        ));
        let conv = self.convs.iter().find(|c| c.id == id).unwrap();
        if conv.fails_until > self.now() {
            return None;
        }
        let (name, end) = match variables.get("prevCursor") {
            Some(cursor) => ("messengerMessagesByConversation", cursor.parse().unwrap()),
            None => {
                let before: i64 = variables["deliveredAt"].parse().unwrap();
                let end = conv.messages.partition_point(|m| m.at < before);
                ("messengerMessagesByAnchorTimestamp", end)
            }
        };
        let start = end.saturating_sub(self.setup.page);
        let elements: Vec<_> = conv.messages[start..end].iter().map(Sent::json).collect();
        let cursor = (start > 0).then(|| start.to_string());
        Some(json!({"data": {name: {"metadata": {"prevCursor": cursor}, "elements": elements}}}))
    }

    /// What must hold after each poll. `before`: whether each conversation was
    /// in the inbox, and its messages.
    fn check_poll(&mut self, before: &Inbox, imported: i64) {
        let after = self.inbox();
        for i in 0..self.convs.len() {
            let id = self.convs[i].id.clone();
            let stored = after.get(&id).cloned().unwrap_or_default();
            let known = before.get(&id).cloned().unwrap_or_default();
            let now = self.now();
            for m in &mut self.convs[i].messages {
                // Missed for so long that it is no news any more.
                let late = m.at < now - 15 * DAY_MS;
                m.too_late |= late && stored.contains_key(&m.id) && !known.contains_key(&m.id);
            }
            if stored.len() > known.len() + 90 {
                let new = |m: &&mut Sent| !known.contains_key(&m.id);
                for m in self.convs[i].messages.iter_mut().filter(new) {
                    m.crowded = true;
                }
            }
            let mut back_for = false;
            for (message, archived) in &stored {
                let Some(sent) = self.convs[i].messages.iter().find(|m| m.id == *message) else {
                    self.problem(format!("{message} does not exist"));
                    continue;
                };
                if !archived {
                    back_for |= !sent.own && !known.contains_key(message);
                    self.shown.insert(message.clone());
                } else if !sent.own
                    && !self.shown.contains(message)
                    && sent.at > self.convs[i].handled_up_to
                    && sent.at > imported
                    && !sent.too_late
                {
                    self.shown.insert(message.clone());
                    self.problem(format!("{message} was archived before anyone saw it"));
                }
            }
            let in_inbox = |m: &BTreeMap<String, bool>| m.values().any(|archived| !archived);
            let moved = self.moved.contains(&id);
            if !known.is_empty() && !in_inbox(&known) && in_inbox(&stored) && !back_for && !moved {
                self.problem(format!("{id} came back without a message of someone else"));
            }
            if self.convs[i].wanted && !in_inbox(&stored) {
                self.convs[i].wanted = false;
                self.problem(format!("{id} was archived though the user brought it back"));
            }
        }
    }

    /// Of each conversation, its stored messages, and whether they are archived.
    fn inbox(&self) -> Inbox {
        let mut inbox = Inbox::new();
        for conv in &self.convs {
            let stored = self.stored(&conv.id);
            if !stored.is_empty() {
                let messages = stored.iter().map(|m| {
                    let id = m.external_id.trim_start_matches("linkedin_li_");
                    (id.to_string(), m.is_archived)
                });
                inbox.insert(conv.id.clone(), messages.collect());
            }
        }
        inbox
    }

    /// Readable messages of the window that void does not have.
    fn missing(&self, backfill_days: i64) -> Vec<String> {
        let oldest = self.now() - backfill_days * DAY_MS + HOUR_MS;
        let mut missing = Vec::new();
        for conv in &self.convs {
            let stored: BTreeSet<_> = self
                .stored(&conv.id)
                .into_iter()
                .map(|m| m.external_id)
                .collect();
            let wanted = conv
                .messages
                .iter()
                .filter(|m| m.readable && !m.too_late && m.at >= oldest);
            missing.extend(
                wanted
                    .filter(|m| !stored.contains(&format!("linkedin_li_{}", m.id)))
                    .map(|m| m.id.clone()),
            );
        }
        missing
    }
}

type Inbox = BTreeMap<String, BTreeMap<String, bool>>;

enum Answer {
    Json(u16, Value),
    /// The daemon is stopped while it waits for the response.
    Stop,
}

struct Linkedin {
    world: Shared,
    stop: Arc<Notify>,
}

impl Respond for Linkedin {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        match lock(&self.world).respond(request) {
            Answer::Json(status, body) => ResponseTemplate::new(status).set_body_json(body),
            Answer::Stop => {
                self.stop.notify_one();
                ResponseTemplate::new(200).set_delay(Duration::from_secs(3600))
            }
        }
    }
}

/// `a:1,b:(c:2)` as names and values; an encoded value holds no delimiter.
fn variables(text: &str) -> BTreeMap<String, String> {
    // Decoded by the parser of the address: an URN has them again.
    let mut found = BTreeMap::new();
    for name in [
        "category",
        "nextCursor",
        "prevCursor",
        "deliveredAt",
        "conversationUrn",
    ] {
        let Some((_, rest)) = text.split_once(&format!("{name}:")) else {
            continue;
        };
        let value = match name {
            "conversationUrn" => rest.split_once(')').map_or(rest, |(urn, _)| urn),
            _ => rest.split([',', ')']).next().unwrap(),
        };
        found.insert(name.to_string(), value.to_string());
    }
    found
}

/// The id at the end of an URN.
fn tail(urn: &str) -> &str {
    let urn = urn.trim_end_matches(')');
    urn.rsplit_once(',').map_or(urn, |(_, id)| id)
}

/// How a story went.
struct Told {
    problems: Vec<String>,
    trace: Vec<String>,
}

struct Story {
    world: Shared,
    server: MockServer,
    stop: Arc<Notify>,
    dir: tempfile::TempDir,
    db: Arc<Database>,
    runs: Arc<CountingExecutor>,
    connector: NativeLinkedInConnector,
    client: VoyagerClient,
    /// What the daemon knows until it stops.
    me: OnceCell<Me>,
    memory: Memory,
    backfill_days: i64,
    failures: u32,
    /// The end of the first sync: what came before is history.
    imported: Option<i64>,
}

impl Story {
    async fn new(seed: u64) -> Self {
        let clock = Arc::new(AtomicI64::new(START));
        simulated::follow(clock.clone());
        let db = Arc::new(Database::open_in_memory().unwrap());
        let (runner, runs) = counting_hook_runner();
        db.set_hook_runner(runner);
        let mut rng = Rng(seed);
        let setup = Setup {
            limits: rng.pick(&[(40, 250), (40, 250), (20, 250)]),
            interval_ms: rng.pick(&[30, 60, 60, 120]) * MINUTE_MS,
            list: rng.pick(&[10, 20]),
            page: rng.pick(&[3, 20]),
            backfill_days: rng.pick(&[2, 15, 15, 40]),
            failure: rng.pick(&[0, 0, 20, 100]),
            stop: rng.pick(&[0, 0, 10, 50]),
            event: rng.pick(&[0, 50, 200]),
            unreadable: rng.percent(25),
        };
        let backfill_days = setup.backfill_days;
        let mut world = World {
            rng,
            clock,
            db: db.clone(),
            convs: Vec::new(),
            lively: true,
            reads: VecDeque::new(),
            changes: VecDeque::new(),
            asked: BTreeMap::new(),
            requests: 0,
            shown: BTreeSet::new(),
            moved: BTreeSet::new(),
            problems: Vec::new(),
            trace: vec![format!("{setup:?}")],
            setup,
        };
        world.populate();
        let limits = world.setup.limits;
        let world = Arc::new(Mutex::new(world));
        let stop = Arc::new(Notify::new());
        let server = MockServer::builder()
            .disable_request_recording()
            .start()
            .await;
        Mock::given(wiremock::matchers::any())
            .respond_with(Linkedin {
                world: world.clone(),
                stop: stop.clone(),
            })
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let cookies = dir.path().join("cookies");
        std::fs::write(&cookies, "li_at=a; JSESSIONID=b").unwrap();
        let story = Self {
            client: client(&server, &cookies, limits),
            connector: connector(&cookies, backfill_days),
            world,
            server,
            stop,
            dir,
            db,
            runs,
            me: OnceCell::new(),
            memory: Memory::default(),
            backfill_days,
            failures: 0,
            imported: None,
        };
        story.connector.start(&story.db).unwrap();
        story
    }

    /// The daemon starts again, maybe with a larger window.
    fn restart(&mut self, backfill_days: i64) {
        let cookies = self.dir.path().join("cookies");
        let limits = lock(&self.world).setup.limits;
        self.backfill_days = backfill_days;
        self.client = client(&self.server, &cookies, limits);
        self.connector = connector(&cookies, backfill_days);
        self.me = OnceCell::new();
        self.memory = Memory::default();
        self.failures = 0;
        lock(&self.world).log(format!("void starts, for {backfill_days} days"));
        self.connector.start(&self.db).unwrap();
    }

    /// One poll, and the wait until the next.
    async fn poll(&mut self) {
        let (before, requests) = {
            let mut world = lock(&self.world);
            world.log("poll");
            world.moved.clear();
            let inbox = world.inbox();
            let oldest = world.now() - self.backfill_days * DAY_MS;
            for conv in &mut world.convs {
                let stored = inbox.get(&conv.id);
                for m in conv
                    .messages
                    .iter_mut()
                    .filter(|m| m.at < oldest + HOUR_MS && m.at > START)
                {
                    m.too_late |= stored.is_none_or(|s| !s.contains_key(&m.id));
                }
            }
            (inbox, world.requests)
        };
        let poll = self
            .connector
            .poll_once(&self.client, &self.db, &self.me, &self.memory);
        let result = tokio::select! {
            result = poll => Some(result),
            () = self.stop.notified() => None,
        };
        // The hooks run.
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }
        let interval = lock(&self.world).setup.interval_ms;
        let wait = match &result {
            None => {
                self.restart(self.backfill_days);
                MINUTE_MS
            }
            Some(Ok(())) => interval,
            Some(Err(e)) => match e.downcast_ref() {
                Some(LinkedInError::Paused { wait, .. }) => {
                    let wait = i64::try_from(wait.as_millis()).unwrap();
                    interval.max(wait)
                }
                _ => interval << self.failures.min(3),
            },
        };
        let failed = matches!(&result, Some(Err(e)) if !matches!(
            e.downcast_ref(), Some(LinkedInError::Paused { .. })));
        self.failures = if failed { self.failures + 1 } else { 0 };
        let mut world = lock(&self.world);
        if let Some(Err(e)) = &result {
            world.log(format!("{e}"));
        }
        if self.imported.is_none() {
            let done = |list: &str| {
                let key = format!("linkedin_native{list}_backfill_done");
                self.db.get_sync_state("li", &key).unwrap().is_some()
            };
            if ["", "_other", "_archived"].iter().all(|list| done(list)) {
                self.imported = Some(world.now());
                world.log("the first sync is over");
            }
        }
        let imported = self.imported.unwrap_or(i64::MAX);
        // A single request only shows that nothing is new.
        if world.requests > requests + 1 || !world.moved.is_empty() {
            world.check_poll(&before, imported);
        }
        world.pass(wait);
    }

    async fn run(mut self) -> Told {
        let polls = lock(&self.world).rng.pick(&[10, 30, 60]);
        for _ in 0..polls {
            let (happens, restarts, larger, off) = {
                let mut world = lock(&self.world);
                let rng = &mut world.rng;
                (
                    rng.pick(&[0, 0, 1, 2, 4]),
                    rng.percent(5),
                    rng.percent(2),
                    rng.percent(2),
                )
            };
            for _ in 0..happens {
                lock(&self.world).event();
            }
            if off {
                let mut world = lock(&self.world);
                let days = world.rng.pick(&[1, 5, 20]);
                world.log(format!("void is off for {days} days"));
                world.pass(days * DAY_MS);
            }
            if larger {
                self.restart(self.backfill_days.max(30) + 15);
            } else if restarts || off {
                self.restart(self.backfill_days);
            }
            self.poll().await;
        }
        self.settle().await
    }

    async fn poll_for(&mut self, days: i64) {
        let end = lock(&self.world).now() + days * DAY_MS;
        while lock(&self.world).now() < end {
            let before = lock(&self.world).requests;
            self.poll().await;
            // Without anything to read, fewer polls: the test is over sooner.
            let mut world = lock(&self.world);
            let is_busy = world.requests > before + 6;
            world.setup.interval_ms = if is_busy { HOUR_MS } else { 6 * HOUR_MS };
        }
    }

    /// Nothing happens any more: void catches up, then only looks at the lists.
    async fn settle(mut self) -> Told {
        {
            let mut world = lock(&self.world);
            world.lively = false;
            for conv in &mut world.convs {
                conv.fails_until = 0;
            }
            world.log("nothing happens any more");
        }
        self.poll_for(SETTLE_DAYS).await;
        // A long history takes the requests of many days.
        for _ in 0..10 {
            if lock(&self.world).missing(self.backfill_days).is_empty() {
                break;
            }
            self.poll_for(2).await;
        }
        let missing = lock(&self.world).missing(self.backfill_days);
        if !missing.is_empty() {
            let what = format!("{} not stored: {missing:?}", missing.len());
            lock(&self.world).problem(what);
        }
        lock(&self.world).asked.clear();
        self.poll_for(2).await;
        let ran = self.runs.settled_runs().await;
        let mut world = lock(&self.world);
        world.check_stable();
        world.check_lists(self.backfill_days);
        world.check_hooks(&ran, self.imported);
        if !world.problems.is_empty() {
            for (_, key, value) in self.db.list_sync_states().unwrap() {
                world.log(format!("{key} = {value}"));
            }
        }
        Told {
            problems: std::mem::take(&mut world.problems),
            trace: std::mem::take(&mut world.trace),
        }
    }
}

impl World {
    /// What comes with the lists: the last message, its reactions, and whether
    /// it was read.
    fn check_lists(&mut self, backfill_days: i64) {
        let oldest = self.now() - backfill_days * DAY_MS + HOUR_MS;
        let mut problems = Vec::new();
        for other in [false, true] {
            let mut listed: Vec<_> = self
                .convs
                .iter()
                .filter(|c| c.other == other && !c.archived && c.last() >= oldest)
                .collect();
            listed.sort_by_key(|c| std::cmp::Reverse((c.last(), &c.id)));
            for conv in listed.into_iter().take(self.setup.list) {
                let sent = conv.messages.last().unwrap();
                let stored = self.stored(&conv.id);
                let last = stored.iter().find(|m| m.id == format!("li-{}", sent.id));
                let Some(last) = last else { continue };
                let metadata = last.metadata.as_ref().unwrap();
                let count = metadata["reactions"][0]["count"].as_u64().unwrap_or(0);
                if count != sent.reactions as u64 {
                    problems.push(format!("{} has {count} reactions", sent.id));
                }
                let conversation = self.db.get_conversation(&format!("li-{}", conv.id));
                let unread = conversation.unwrap().unwrap().unread_count;
                if !sent.own && unread != Some(i64::from(!conv.opened)) {
                    problems.push(format!("{} has {unread:?} unread", conv.id));
                }
            }
        }
        for problem in problems {
            self.problem(problem);
        }
    }

    fn check_stable(&mut self) {
        let asked = std::mem::take(&mut self.asked);
        for (id, times) in asked {
            let conv = self.convs.iter().find(|c| c.id == id).unwrap();
            let odd = conv.messages.iter().any(|m| !m.readable);
            // Every 6 hours, for void may be able to by then.
            if !odd || times > 2 * 4 * 25 {
                self.problem(format!("{id} is still read, {times} times in 2 days"));
            }
        }
    }

    fn check_hooks(&mut self, ran: &[String], imported: Option<i64>) {
        let Some(imported) = imported else {
            self.problem("the first sync never ended".into());
            return;
        };
        let mut times = BTreeMap::new();
        for id in ran {
            *times.entry(id.trim_start_matches("li-")).or_insert(0) += 1;
        }
        let mut problems = Vec::new();
        for conv in &self.convs {
            for (i, m) in conv.messages.iter().enumerate() {
                let ran = times.get(m.id.as_str()).copied().unwrap_or(0);
                let stored = self
                    .db
                    .message_exists("li", &format!("linkedin_li_{}", m.id));
                let expected = match (m.own, m.at) {
                    (true, _) => 0..=0,
                    (_, at) if at < START => 0..=0,
                    (_, at) if at > imported && !m.too_late && !m.crowded && stored.unwrap() => {
                        1..=1
                    }
                    _ => 0..=1,
                };
                if !expected.contains(&ran) {
                    let own = m.own;
                    problems.push(format!(
                        "{ran} hook runs for {} (own: {own}, {i} of {}), not {expected:?}",
                        m.id,
                        conv.messages.len()
                    ));
                }
            }
        }
        for problem in problems {
            self.problem(problem);
        }
    }
}

fn connector(cookies: &Path, backfill_days: i64) -> NativeLinkedInConnector {
    NativeLinkedInConnector::new("li", cookies, 0, backfill_days.unsigned_abs())
}

fn client(server: &MockServer, cookies: &Path, (hour, day): (usize, usize)) -> VoyagerClient {
    let limits = Limits {
        min_gap: Duration::ZERO,
        jitter: Duration::ZERO,
        per_hour: hour,
        per_day: day,
        ..Limits::default()
    };
    let session = Session::load(cookies).ok().unwrap();
    VoyagerClient::new(&server.uri(), session, limits, Some(cookies)).unwrap()
}

/// Play the stories of `seeds`, several at a time: each has its own thread, as
/// the simulated time is the one of a thread.
fn play(seeds: Vec<u64>) -> Vec<(u64, Told)> {
    let seeds = Mutex::new(seeds.into_iter());
    let stories = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| loop {
                let Some(seed) = seeds.lock().unwrap().next() else {
                    return;
                };
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let told = runtime.block_on(async { Story::new(seed).await.run().await });
                stories.lock().unwrap().push((seed, told));
            });
        }
    });
    let mut stories = stories.into_inner().unwrap();
    stories.sort_by_key(|(seed, _)| *seed);
    stories
}

#[test]
fn the_sync_keeps_its_promises() {
    let range = std::env::var("MODEL_SEEDS").ok();
    let seeds = range.map_or(SEEDS.to_vec(), |range| {
        let (from, to) = range.split_once("..").expect("MODEL_SEEDS=0..100");
        (from.parse().unwrap()..to.parse().unwrap()).collect()
    });
    let show = std::env::var_os("MODEL_TRACE").is_some();
    let mut wrong = Vec::new();
    for (seed, told) in play(seeds) {
        if show {
            println!("{}", told.trace.join("\n"));
        }
        if let Some(first) = told.problems.first() {
            let more = told.problems.len() - 1;
            wrong.push(format!("seed {seed}: {first} (+{more})"));
        }
    }
    assert!(wrong.is_empty(), "{}\n{}", wrong.len(), wrong.join("\n"));
}
