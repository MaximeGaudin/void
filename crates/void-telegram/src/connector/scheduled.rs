//! Messages Telegram holds until their time, and what is needed for those void
//! holds. See `void_core::scheduled`.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use grammers_client::client::Client;
use grammers_mtsender::InvocationError;
use grammers_session::types::PeerRef;
use grammers_tl_types as tl;
use tokio::time::Instant;

use void_core::db::Database;
use void_core::models::MessageContent;
use void_core::scheduled::{
    common_failure, unmarked, RefusedError, ScheduleOp, ScheduleReply, SendFailure, ServiceMessage,
};

use super::update_loop::UpdateSource;
use super::{send, within, TelegramConnector, OP_TIMEOUT};

/// What an error proves. Telegram knows a request it receives twice by its
/// random id, so what grammers does again by itself is not sent again.
pub(super) fn failure(error: &anyhow::Error) -> SendFailure {
    let (inner, before) = unmarked(error);
    let rpc = inner.chain().find_map(|e| match e.downcast_ref() {
        Some(InvocationError::Rpc(rpc)) => Some(rpc),
        _ => None,
    });
    let later = SendFailure::NotSent { retry_in: None };
    match rpc {
        // FLOOD_WAIT, SLOWMODE_WAIT.
        Some(rpc) if rpc.code == 420 => SendFailure::NotSent {
            retry_in: rpc.value.map(|secs| Duration::from_secs(secs.into())),
        },
        Some(rpc) if rpc.code == 401 => later,
        Some(rpc) if (400..500).contains(&rpc.code) && rpc.name != "RANDOM_ID_DUPLICATE" => {
            SendFailure::Refused
        }
        _ if before => later,
        _ => common_failure(inner),
    }
}

const GONE: &str = "Telegram no longer has this scheduled message: it was sent, or deleted there";

impl TelegramConnector {
    /// The chat of the target of a scheduled message.
    async fn scheduled_peer(&self, client: &Client, target: &str) -> anyhow::Result<PeerRef> {
        let chat = target.split_once(':').map_or(target, |(chat, _)| chat);
        let chat = send::strip_telegram_prefix(chat, &self.config_id);
        send::peer_ref(&send::resolve_peer(client, chat).await?).await
    }

    pub(super) async fn scheduled(&self, op: &ScheduleOp) -> anyhow::Result<ScheduleReply> {
        if let ScheduleOp::Schedule {
            target,
            reply,
            text,
            send_at,
        } = op
        {
            let (chat, reply_to) = match reply {
                Some(_) => {
                    let (chat, message) = self.reply_target(target)?;
                    (chat, Some(message))
                }
                None => (target.clone(), None),
            };
            let content = MessageContent::from_text(text);
            let held = self
                .deliver(&chat, reply_to, &content, &[], Some(*send_at))
                .await?;
            anyhow::ensure!(held.id() != 0, "Telegram did not say what it did");
            let chat = held.peer_id().bot_api_dialog_id();
            return Ok(ScheduleReply::Scheduled {
                service_id: held.id().to_string(),
                conversation: chat.map(|chat| format!("telegram_{}_{chat}", self.config_id)),
            });
        }
        let conn = self.op_client()?;
        let client = &conn.client;
        within(OP_TIMEOUT, "the scheduled messages", async {
            match op {
                ScheduleOp::Schedule { .. } => unreachable!("handled above"),
                ScheduleOp::Edit {
                    target,
                    service_id,
                    text,
                    send_at,
                } => {
                    let peer = self.scheduled_peer(client, target).await?;
                    let request = tl::functions::messages::EditMessage {
                        no_webpage: false,
                        invert_media: false,
                        peer: peer.into(),
                        id: service_id.parse()?,
                        message: Some(text.clone()),
                        media: None,
                        reply_markup: None,
                        entities: None,
                        schedule_date: Some(i32::try_from(*send_at)?),
                        schedule_repeat_period: None,
                        quick_reply_shortcut_id: None,
                        rich_message: None,
                    };
                    match client.invoke(&request).await {
                        Ok(_) => Ok(ScheduleReply::Done),
                        Err(InvocationError::Rpc(e)) if e.name == "MESSAGE_NOT_MODIFIED" => {
                            Ok(ScheduleReply::Done)
                        }
                        Err(InvocationError::Rpc(e)) if e.name == "MESSAGE_ID_INVALID" => {
                            Err(RefusedError(GONE.into()).into())
                        }
                        Err(e) => Err(e.into()),
                    }
                }
                ScheduleOp::Delete { target, service_id } => {
                    let peer = self.scheduled_peer(client, target).await?;
                    let id: i32 = service_id.parse()?;
                    if held(client, peer, vec![id]).await?.is_empty() {
                        return Err(RefusedError(GONE.into()).into());
                    }
                    let request = tl::functions::messages::DeleteScheduledMessages {
                        peer: peer.into(),
                        id: vec![id],
                    };
                    check_deleted(&client.invoke(&request).await?, id)?;
                    Ok(ScheduleReply::Done)
                }
                ScheduleOp::List { known } => {
                    let mut chats: Vec<(&str, Vec<i32>)> = Vec::new();
                    for (target, id) in known {
                        let id = id.parse()?;
                        match chats.iter_mut().find(|(chat, _)| chat == target) {
                            Some((_, ids)) => ids.push(id),
                            None => chats.push((target, vec![id])),
                        }
                    }
                    let mut messages = Vec::new();
                    for (target, ids) in chats {
                        let peer = self.scheduled_peer(client, target).await?;
                        let found = held(client, peer, ids).await?;
                        messages.extend(found.into_iter().map(|m| ServiceMessage {
                            service_id: m.id.to_string(),
                            conversation: target.to_string(),
                            text: m.message,
                            send_at: m.date.into(),
                        }));
                    }
                    Ok(ScheduleReply::Held { messages })
                }
            }
        })
        .await
    }
}

/// Those of `ids` that Telegram still holds.
async fn held(
    client: &Client,
    peer: PeerRef,
    id: Vec<i32>,
) -> anyhow::Result<Vec<tl::types::Message>> {
    let request = tl::functions::messages::GetScheduledMessages {
        peer: peer.into(),
        id,
    };
    use tl::enums::messages::Messages;
    let messages = match client.invoke(&request).await? {
        Messages::Messages(m) => m.messages,
        Messages::Slice(m) => m.messages,
        Messages::ChannelMessages(m) => m.messages,
        Messages::NotModified(_) => Vec::new(),
    };
    let messages = messages.into_iter().filter_map(|m| match m {
        tl::enums::Message::Message(m) => Some(m),
        _ => None,
    });
    Ok(messages.collect())
}

/// Telegram names the messages it dropped, and those it had already sent.
fn check_deleted(answer: &tl::enums::Updates, id: i32) -> anyhow::Result<()> {
    let updates = match answer {
        tl::enums::Updates::Updates(u) => u.updates.as_slice(),
        tl::enums::Updates::Combined(u) => u.updates.as_slice(),
        tl::enums::Updates::UpdateShort(u) => std::slice::from_ref(&u.update),
        _ => &[],
    };
    let deleted = updates.iter().find_map(|update| match update {
        tl::enums::Update::DeleteScheduledMessages(d) if d.messages.contains(&id) => Some(d),
        _ => None,
    });
    match deleted {
        Some(d) if d.sent_messages.is_none() => Ok(()),
        Some(_) => Err(RefusedError("Telegram has already sent this message".into()).into()),
        None => anyhow::bail!("Telegram did not confirm that it dropped the message"),
    }
}

/// Without a late message for this long, those missed while offline have
/// arrived. The other updates say nothing: on a busy account they never stop.
const QUIET: Duration = Duration::from_secs(10);

/// Whether the store has every message up to now: Telegram answers, and sends
/// nothing more. It never says that it has sent the last missed update.
#[derive(Default)]
pub(crate) struct CatchUp {
    done: AtomicBool,
    last_late: Mutex<Option<Instant>>,
    /// The stream is not being read, after an error or while a late message is
    /// stored: more of them may wait in it.
    behind: AtomicBool,
}

impl CatchUp {
    fn late(&self) {
        *self.last_late.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    }

    fn is_quiet(&self) -> bool {
        if self.behind.load(Ordering::SeqCst) {
            return false;
        }
        let last = *self.last_late.lock().unwrap_or_else(|e| e.into_inner());
        last.is_none_or(|at| at.elapsed() >= QUIET)
    }

    /// Never ends.
    pub(crate) async fn run(&self, service: &impl Service) {
        loop {
            if self.done.load(Ordering::SeqCst) && service.has_gap() {
                self.done.store(false, Ordering::SeqCst);
            }
            let mut slept = false;
            if !self.done.load(Ordering::SeqCst) && service.answers().await {
                self.done.store(true, Ordering::SeqCst);
                slept |= pause(service, QUIET).await;
                while self.done.load(Ordering::SeqCst) && !self.is_quiet() {
                    slept |= pause(service, Duration::from_secs(1)).await;
                }
                // Still true: the stream did not fail meanwhile. And no gap was
                // found.
                if slept || !service.answers().await {
                    self.done.store(false, Ordering::SeqCst);
                } else if self.done.load(Ordering::SeqCst) {
                    service.tell(true);
                }
            }
            slept |= pause(service, Duration::from_secs(15)).await;
            if slept {
                // grammers connects again without an error.
                self.done.store(false, Ordering::SeqCst);
                service.tell(false);
            }
        }
    }
}

/// Wait. Returns whether the machine slept meanwhile.
async fn pause(service: &impl Service, wait: Duration) -> bool {
    let start = service.now();
    tokio::time::sleep(wait).await;
    service.now() - start > wait.as_secs() as i64 + 30
}

/// What [`CatchUp`] watches.
pub(crate) trait Service: Sync {
    /// Whether Telegram answers and there is no gap to fill.
    fn answers(&self) -> impl Future<Output = bool> + Send;
    fn has_gap(&self) -> bool;
    /// Say whether the store has every message.
    fn tell(&self, caught_up: bool);
    /// Unix seconds.
    fn now(&self) -> i64;
}

pub(crate) struct Telegram<'a> {
    pub client: &'a Client,
    pub db: &'a Database,
    pub connection_id: &'a str,
    pub gaps: &'a super::gaps::GapWatch<'a>,
}

impl Service for Telegram<'_> {
    async fn answers(&self) -> bool {
        if self.has_gap() {
            return false;
        }
        let state = self.client.invoke(&tl::functions::updates::GetState {});
        let state = tokio::time::timeout(Duration::from_secs(30), state).await;
        if !matches!(state, Ok(Ok(_))) {
            return false;
        }
        // After a long time offline the updates may never come: do not wait
        // for one to notice.
        self.gaps.seen(self.now());
        !self.has_gap()
    }

    fn has_gap(&self) -> bool {
        self.gaps.is_open()
    }

    fn tell(&self, caught_up: bool) {
        if caught_up {
            void_core::sync::caught_up(self.db, self.connection_id, self.now());
        } else {
            void_core::sync::missed_something(self.db, self.connection_id);
        }
    }

    fn now(&self) -> i64 {
        chrono::Utc::now().timestamp()
    }
}

/// The update stream, watched for [`CatchUp`].
pub(crate) struct Watched<'a, S> {
    pub source: S,
    pub state: &'a CatchUp,
    pub db: &'a Arc<Database>,
    pub connection_id: &'a str,
}

impl<S: UpdateSource + Send> UpdateSource for Watched<'_, S>
where
    S::Update: Send,
{
    type Update = S::Update;

    async fn next_update(&mut self) -> Result<Self::Update, InvocationError> {
        if self.state.behind.load(Ordering::SeqCst) {
            // What it missed starts to come now.
            self.state.late();
            self.state.behind.store(false, Ordering::SeqCst);
        }
        let next = self.source.next_update().await;
        match &next {
            Ok(update) if S::is_late(update) => {
                self.state.behind.store(true, Ordering::SeqCst);
            }
            Ok(_) => {}
            Err(_) => {
                self.state.behind.store(true, Ordering::SeqCst);
                self.state.done.store(false, Ordering::SeqCst);
                void_core::sync::missed_something(self.db, self.connection_id);
            }
        }
        next
    }

    async fn persist_state(&mut self) {
        self.source.persist_state().await;
    }

    fn is_late(update: &Self::Update) -> bool {
        S::is_late(update)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use grammers_mtsender::RpcError;
    use std::sync::atomic::AtomicI64;
    use void_core::scheduled::not_sent;

    fn rpc(code: i32, name: &str, value: Option<u32>) -> anyhow::Error {
        InvocationError::Rpc(RpcError {
            code,
            name: name.into(),
            value,
            caused_by: None,
        })
        .into()
    }

    #[test]
    fn only_what_proves_that_nothing_left_is_tried_again() {
        let later = SendFailure::NotSent { retry_in: None };
        let io = || anyhow::Error::from(InvocationError::Dropped("gone"));
        let cases = [
            (rpc(400, "CHAT_WRITE_FORBIDDEN", None), SendFailure::Refused),
            (
                rpc(420, "FLOOD_WAIT", Some(30)),
                SendFailure::NotSent {
                    retry_in: Some(Duration::from_secs(30)),
                },
            ),
            (rpc(500, "INTERNAL", None), SendFailure::Unknown),
            (rpc(400, "RANDOM_ID_DUPLICATE", None), SendFailure::Unknown),
            (io(), SendFailure::Unknown),
            (anyhow::anyhow!("no answer in time"), SendFailure::Unknown),
            (not_sent(io()), later),
            (not_sent(anyhow::anyhow!("no answer in time")), later),
            (
                not_sent(rpc(400, "USERNAME_INVALID", None)),
                SendFailure::Refused,
            ),
            (RefusedError("gone".into()).into(), SendFailure::Refused),
        ];
        for (error, expected) in cases {
            assert_eq!(failure(&error), expected, "{error:#}");
        }
    }

    fn answer(messages: Vec<i32>, sent: Option<Vec<i32>>) -> tl::enums::Updates {
        let update =
            tl::enums::Update::DeleteScheduledMessages(tl::types::UpdateDeleteScheduledMessages {
                peer: tl::types::PeerUser { user_id: 1 }.into(),
                messages,
                sent_messages: sent,
            });
        tl::enums::Updates::UpdateShort(tl::types::UpdateShort { update, date: 0 })
    }

    #[test]
    fn a_deletion_counts_only_when_telegram_confirms_it() {
        assert!(check_deleted(&answer(vec![7], None), 7).is_ok());
        let sent = check_deleted(&answer(vec![7], Some(vec![99])), 7).unwrap_err();
        assert_eq!(failure(&sent), SendFailure::Refused);
        let other = check_deleted(&answer(vec![8], None), 7).unwrap_err();
        assert_eq!(failure(&other), SendFailure::Unknown);
    }

    #[tokio::test]
    async fn the_daemon_does_not_send_before_its_connection_is_up() {
        use void_core::connector::Connector;
        let dir = std::env::temp_dir().join("void-telegram-no-session.json");
        let connector = TelegramConnector::new("t", &dir.to_string_lossy(), None, None);
        assert!(!connector.ready_to_send());
    }

    /// Telegram as a test wants it. Its clock follows the one of the test.
    struct Fake {
        start: Instant,
        slept: AtomicI64,
        up: AtomicBool,
        gap: AtomicBool,
        told: AtomicBool,
    }

    impl Fake {
        fn new(up: bool) -> Self {
            Self {
                start: Instant::now(),
                slept: AtomicI64::new(0),
                up: up.into(),
                gap: false.into(),
                told: false.into(),
            }
        }

        fn told(&self) -> bool {
            self.told.load(Ordering::SeqCst)
        }
    }

    impl Service for Fake {
        async fn answers(&self) -> bool {
            self.up.load(Ordering::SeqCst) && !self.has_gap()
        }

        fn has_gap(&self) -> bool {
            self.gap.load(Ordering::SeqCst)
        }

        fn tell(&self, caught_up: bool) {
            self.told.store(caught_up, Ordering::SeqCst);
        }

        fn now(&self) -> i64 {
            self.start.elapsed().as_secs() as i64 + self.slept.load(Ordering::SeqCst)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn caught_up_once_telegram_answers_and_is_quiet() {
        let state = CatchUp::default();
        let telegram = Fake::new(false);
        let story = async {
            tokio::time::sleep(Duration::from_secs(100)).await;
            assert!(!telegram.told(), "Telegram does not answer");
            telegram.up.store(true, Ordering::SeqCst);
            for _ in 0..40 {
                *state.last_late.lock().unwrap() = Some(Instant::now());
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            assert!(!telegram.told(), "updates still arrive");
            // A gap found meanwhile has to be filled first.
            telegram.gap.store(true, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_secs(100)).await;
            assert!(!telegram.told(), "a gap is open");
            telegram.gap.store(false, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_secs(30)).await;
            assert!(telegram.told());
        };
        tokio::select! {
            () = state.run(&telegram) => unreachable!(),
            () = story => {}
        }
    }

    /// R4-CH-4: what was said before does not hold after a sleep of the
    /// machine, nor once a gap is found, and is said again.
    #[tokio::test(start_paused = true)]
    async fn catches_up_again_after_a_sleep_and_a_gap() {
        let state = CatchUp::default();
        let telegram = Fake::new(true);
        let story = async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            assert!(telegram.told());

            telegram.up.store(false, Ordering::SeqCst);
            telegram.slept.store(600, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_secs(60)).await;
            assert!(!telegram.told(), "slept, and still offline");
            telegram.up.store(true, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_secs(60)).await;
            assert!(telegram.told());

            // The watch of the gaps says so itself.
            telegram.gap.store(true, Ordering::SeqCst);
            telegram.tell(false);
            tokio::time::sleep(Duration::from_secs(60)).await;
            assert!(!telegram.told());
            telegram.gap.store(false, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_secs(60)).await;
            assert!(telegram.told(), "the gap was filled");
        };
        tokio::select! {
            () = state.run(&telegram) => unreachable!(),
            () = story => {}
        }
    }

    /// R4-CH-5: updates follow one another without end on a busy account.
    #[tokio::test]
    async fn only_late_messages_say_that_some_are_still_to_come() {
        use super::super::update_loop::tests::FakeSource;
        let state = CatchUp::default();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let mut watched = Watched {
            source: FakeSource::new(vec![Ok(2), Ok(1)]),
            state: &state,
            db: &db,
            connection_id: "tg",
        };
        watched.next_update().await.unwrap();
        assert!(state.is_quiet());
        watched.next_update().await.unwrap();
        assert!(!state.is_quiet());
    }

    /// R5-2: after some errors the stream is read again up to a minute later,
    /// while Telegram already answers. Nor is it read while a late message is
    /// stored, which can take a request.
    #[tokio::test(start_paused = true)]
    async fn not_caught_up_while_the_stream_is_not_read() {
        use super::super::update_loop::tests::FakeSource;
        let state = CatchUp::default();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let telegram = Fake::new(true);
        let lost = Err(InvocationError::Dropped("network"));
        let mut watched = Watched {
            source: FakeSource::new(vec![lost, Ok(1)]),
            state: &state,
            db: &db,
            connection_id: "tg",
        };
        let story = async {
            for _ in 0..2 {
                let _ = watched.next_update().await;
                tokio::time::sleep(Duration::from_secs(60)).await;
                assert!(!telegram.told());
            }
            let rest = tokio::time::timeout(Duration::from_secs(60), watched.next_update());
            assert!(rest.await.is_err(), "nothing more comes");
            assert!(telegram.told());
        };
        tokio::select! {
            () = state.run(&telegram) => unreachable!(),
            () = story => {}
        }
    }
}
