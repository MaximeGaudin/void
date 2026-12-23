//! `void gmail unsubscribe`: Gmail and the web server of the list are local
//! wiremock servers. Only the DNS answer is made up.

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use serde_json::{json, Value};
use void_core::db::Database;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::unsubscribe::{FakeNetwork, Offer};
use super::*;

const ME: &str = "me@example.com";
const ONE_CLICK: (&str, &str) = ("List-Unsubscribe-Post", "List-Unsubscribe=One-Click");
const BOTH: &str =
    "<mailto:leave@news.example?subject=Leave%20me+1&body=id%3A42&cc=spy@evil.example>,\
                    \r\n <https://news.example/u?id=\r\n 42>";

/// Headers of a message of a list, delivered by Gmail, whose signature covers
/// `signed`.
fn delivered(signed: &str, extra: &[(&str, &str)]) -> Vec<Value> {
    let signature =
        format!("v=1; d=news.example; s=s1; h=From:Subject:{signed}; bh=x; b=Abcdefgh12345");
    let mut headers = vec![
        ("Received", "by 2002:a05:6402::1 with SMTP id x"),
        ("Received", "from mta.news.example (mta. [192.0.2.7]) by mx.google.com with ESMTPS id a"),
        (
            "Authentication-Results",
            "mx.google.com; dkim=pass header.i=@news.example header.s=s1 header.b=Abcdefgh; spf=pass",
        ),
        ("DKIM-Signature", signature.as_str()),
        ("From", "The News <News@news.example>"),
        ("To", "Me <me@example.com>"),
    ];
    headers.extend(extra);
    headers
        .into_iter()
        .map(|(name, value)| json!({"name": name, "value": value}))
        .collect()
}

const SIGNED: &str = "List-Unsubscribe:List-Unsubscribe-Post";

fn message(headers: Vec<Value>, labels: Value) -> Value {
    json!({
        "id": "a1", "threadId": "t1", "labelIds": labels, "internalDate": "1700000000000",
        "payload": {"mimeType": "text/plain", "headers": headers, "body": {"size": 0}}
    })
}

struct Bench {
    gmail: MockServer,
    list: MockServer,
    connector: GmailConnector,
    _dir: tempfile::TempDir,
}

impl Bench {
    /// `dns`: what the host of the list resolves to.
    async fn new(headers: Vec<Value>, dns: &[&str]) -> Self {
        Self::with(message(headers, json!(["INBOX"])), dns).await
    }

    async fn with(message: Value, dns: &[&str]) -> Self {
        let gmail = MockServer::start().await;
        let list = MockServer::start().await;
        for (at, body) in [
            ("/gmail/v1/users/me/messages/a1", message),
            (
                "/gmail/v1/users/me/profile",
                json!({"emailAddress": ME, "historyId": "1"}),
            ),
            (
                "/gmail/v1/users/me/settings/sendAs",
                json!({"sendAs": [
                    {"sendAsEmail": ME, "isPrimary": true, "isDefault": true},
                    {"sendAsEmail": "alias@example.org", "verificationStatus": "accepted"},
                    {"sendAsEmail": "pending@example.org", "verificationStatus": "pending"},
                ]}),
            ),
        ] {
            Mock::given(method("GET"))
                .and(path(at))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(&gmail)
                .await;
        }
        Mock::given(method("POST"))
            .and(path("/gmail/v1/users/me/messages/send"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "s1"})))
            .mount(&gmail)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let connector = GmailConnector::new("me", None, dir.path(), 60)
            .with_api_base_url(&gmail.uri())
            .with_fake_network(FakeNetwork {
                dns: dns.iter().map(|ip| ip.parse().unwrap()).collect(),
                server: *list.address(),
            });
        Self {
            gmail,
            list,
            connector,
            _dir: dir,
        }
    }

    async fn answer(&self, answer: ResponseTemplate) {
        Mock::given(method("POST"))
            .respond_with(answer)
            .mount(&self.list)
            .await;
    }

    async fn plan(&self) -> UnsubscribePlan {
        self.connector.unsubscribe_plan("a1").await.unwrap()
    }

    async fn method(&self) -> UnsubscribeMethod {
        self.plan().await.method
    }

    async fn one_click(&self) -> anyhow::Result<OneClickOutcome> {
        let UnsubscribeMethod::OneClick(url) = self.method().await else {
            panic!("not one-click");
        };
        self.connector.unsubscribe_one_click(&url).await
    }

    async fn requests_to_list(&self) -> Vec<wiremock::Request> {
        self.list.received_requests().await.unwrap()
    }
}

const PUBLIC: &[&str] = &["93.184.216.34", "2606:4700::1"];

#[tokio::test]
async fn one_click_is_a_bare_post_to_the_address_that_was_checked() {
    let headers = delivered(SIGNED, &[("List-Unsubscribe", BOTH), ONE_CLICK]);
    let bench = Bench::new(headers, PUBLIC).await;
    bench.answer(ResponseTemplate::new(202)).await;

    let plan = bench.plan().await;
    assert_eq!(plan.url.as_deref(), Some("https://news.example/u?id=42"));
    assert_eq!(plan.signed_by.as_deref(), Some("news.example"));
    assert_eq!(plan.sender, "News@news.example");
    // Deciding contacts nobody.
    assert!(bench.requests_to_list().await.is_empty());

    assert_eq!(bench.one_click().await.unwrap(), OneClickOutcome::Accepted);
    let requests = bench.requests_to_list().await;
    let [request] = requests.as_slice() else {
        panic!("{requests:?}");
    };
    assert_eq!(request.url.path(), "/u");
    assert_eq!(request.url.query(), Some("id=42"));
    assert_eq!(request.body, b"List-Unsubscribe=One-Click");
    let mut names: Vec<_> = request.headers.keys().map(|n| n.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["accept", "content-length", "content-type", "host"]);
    assert!(request.headers["host"]
        .to_str()
        .unwrap()
        .starts_with("news.example"));
}

#[tokio::test]
async fn a_url_that_leads_to_a_private_address_is_refused() {
    for dns in [
        &["127.0.0.1"][..],
        &["10.0.0.1"],
        &["169.254.169.254"],
        &["::1"],
        &["::ffff:192.168.1.1"],
        // One public address does not make up for the other.
        &["93.184.216.34", "192.168.1.1"],
    ] {
        let headers = delivered(SIGNED, &[("List-Unsubscribe", BOTH), ONE_CLICK]);
        let bench = Bench::new(headers, dns).await;
        let err = bench.one_click().await.unwrap_err().to_string();
        assert!(err.contains("not a public one"), "{dns:?}: {err}");
        assert!(bench.requests_to_list().await.is_empty(), "{dns:?}");
    }
    for url in [
        "<https://127.0.0.1/u>",
        "<https://[::1]/u>",
        "<https://me:pw@news.example/u>",
        "<https://news.example:8080/u>",
    ] {
        let headers = delivered(SIGNED, &[("List-Unsubscribe", url), ONE_CLICK]);
        let bench = Bench::new(headers, PUBLIC).await;
        assert!(bench.connector.unsubscribe_plan("a1").await.is_err());
    }
}

#[tokio::test]
async fn a_redirect_or_an_error_is_a_failure_and_is_not_followed() {
    for (answer, why) in [
        (
            ResponseTemplate::new(302).insert_header("Location", "/done"),
            "redirect",
        ),
        (
            ResponseTemplate::new(307).insert_header("Location", "http://127.0.0.1/"),
            "redirect",
        ),
        (ResponseTemplate::new(404), "404"),
        (ResponseTemplate::new(500), "500"),
    ] {
        let headers = delivered(SIGNED, &[("List-Unsubscribe", BOTH), ONE_CLICK]);
        let bench = Bench::new(headers, PUBLIC).await;
        bench.answer(answer).await;
        let OneClickOutcome::Failed(reason) = bench.one_click().await.unwrap() else {
            panic!("{why}");
        };
        assert!(reason.contains(why), "{reason}");
        assert!(!reason.contains("id=42"), "{reason}");
        assert_eq!(bench.requests_to_list().await.len(), 1, "{why}");
    }
}

#[tokio::test]
async fn a_mailto_sends_one_plain_email_from_the_address_that_received() {
    for (to, from) in [
        ("Me <me@example.com>", ME),
        ("\"Doe, J\" <Alias@example.org>", "alias@example.org"),
        ("pending@example.org", ME),
        ("someone@else.example", ME),
    ] {
        let mut headers = delivered(SIGNED, &[("List-Unsubscribe", BOTH)]);
        headers.retain(|h| h["name"] != "To");
        headers.push(json!({"name": "To", "value": to}));
        let bench = Bench::new(headers, PUBLIC).await;
        let UnsubscribeMethod::Mailto(mail) = bench.method().await else {
            panic!("not mailto");
        };
        let expected = UnsubscribeMail {
            from: from.into(),
            to: "leave@news.example".into(),
            subject: "Leave me+1".into(),
            body: "id:42".into(),
        };
        assert_eq!(mail, expected, "{to}");

        let id = bench.connector.send_unsubscribe_mail(&mail).await.unwrap();
        assert_eq!(id, "s1");
        let requests = bench.gmail.received_requests().await.unwrap();
        let sent = requests.iter().find(|r| r.url.path().ends_with("/send"));
        let body: Value = serde_json::from_slice(&sent.unwrap().body).unwrap();
        let raw = URL_SAFE_NO_PAD
            .decode(body["raw"].as_str().unwrap())
            .unwrap();
        let raw = String::from_utf8(raw).unwrap();
        let start = format!("From: {from}\r\nTo: leave@news.example\r\nSubject: Leave me+1\r\n");
        assert!(raw.starts_with(&start), "{raw}");
        assert!(raw.contains(&STANDARD.encode("id:42")), "{raw}");
        assert!(!raw.contains("spy@evil.example"), "{raw}");
        assert!(bench.requests_to_list().await.is_empty());
    }
}

#[tokio::test]
async fn a_mailto_that_asks_for_more_is_left_to_the_user() {
    let long = format!("<mailto:a@x.example?body={}>", "a".repeat(1001));
    for uri in [
        "<mailto:a@x.example,b@x.example>",
        "<mailto:a@x.example%2Cb@x.example>",
        "<mailto:?to=a@x.example>",
        "<mailto:a@x.example%0D%0ABcc:b@x.example>",
        "<mailto:a@x.example?subject=x%0D%0ABcc:b@x.example>",
        "<mailto:a@x.example?subject=x&subject=y>",
        "<mailto:a@x.example?body=%00>",
        "<mailto:a@x.example?body=%FF>",
        "<mailto:Bob%20%3Ca@x.example%3E>",
        long.as_str(),
    ] {
        let headers = delivered(SIGNED, &[("List-Unsubscribe", uri)]);
        let bench = Bench::new(headers, PUBLIC).await;
        let method = bench.method().await;
        assert!(matches!(method, UnsubscribeMethod::Manual(_)), "{uri}");
    }
    let headers = delivered(SIGNED, &[("List-Unsubscribe", "<mailto:a@x.example>")]);
    let bench = Bench::new(headers, PUBLIC).await;
    let UnsubscribeMethod::Mailto(mail) = bench.method().await else {
        panic!("not mailto");
    };
    assert_eq!(
        (mail.subject.as_str(), mail.body.as_str()),
        ("unsubscribe", "")
    );
}

#[tokio::test]
async fn what_cannot_be_trusted_or_done_is_manual_with_the_link() {
    let link = ("List-Unsubscribe", "<https://news.example/u>");
    let both = ("List-Unsubscribe", BOTH);
    let unsigned = delivered("List-Id", &[both, ONE_CLICK]);
    let mut no_results = delivered(SIGNED, &[both, ONE_CLICK]);
    no_results.retain(|h| h["name"] != "Authentication-Results");
    for (headers, why) in [
        (delivered(SIGNED, &[link]), "does not support one-click"),
        (
            delivered(
                SIGNED,
                &[("List-Unsubscribe", "<http://news.example/u>"), ONE_CLICK],
            ),
            "does not support one-click",
        ),
        (
            delivered("List-Unsubscribe", &[link, ONE_CLICK]),
            "does not cover List-Unsubscribe-Post",
        ),
        (unsigned, "no valid signature covers"),
        (no_results, "Gmail did not say"),
        // Which one the signature covers cannot be known.
        (delivered(SIGNED, &[link, both, ONE_CLICK]), "repeated"),
        (delivered(SIGNED, &[link, ONE_CLICK, ONE_CLICK]), "repeated"),
    ] {
        let bench = Bench::new(headers, PUBLIC).await;
        let plan = bench.plan().await;
        let UnsubscribeMethod::Manual(reason) = &plan.method else {
            panic!("{why}: {:?}", plan.method);
        };
        assert!(reason.contains(why), "{reason}");
        assert!(plan.url.is_some(), "{why}");
        assert!(bench.requests_to_list().await.is_empty());
    }
    // One-click is not signed for, the email is.
    let headers = delivered("List-Unsubscribe", &[both, ONE_CLICK]);
    let bench = Bench::new(headers, PUBLIC).await;
    assert!(matches!(bench.method().await, UnsubscribeMethod::Mailto(_)));
}

#[tokio::test]
async fn spam_and_mail_without_the_header_are_errors() {
    let headers = delivered(SIGNED, &[("List-Unsubscribe", BOTH), ONE_CLICK]);
    let spam = Bench::with(message(headers, json!(["SPAM"])), PUBLIC).await;
    let none = Bench::new(
        delivered(SIGNED, &[("List-Unsubscribe", "https://news.example/u")]),
        PUBLIC,
    )
    .await;
    for (bench, why) in [(spam, "as spam"), (none, "no usable List-Unsubscribe")] {
        let err = bench.connector.unsubscribe_plan("a1").await.unwrap_err();
        assert!(err.to_string().contains(why), "{err}");
    }
    let bench = Bench::new(Vec::new(), PUBLIC).await;
    let err = bench.connector.unsubscribe_plan("b2").await.unwrap_err();
    assert!(err.to_string().contains("no message b2"), "{err}");
}

#[test]
fn sync_stores_what_the_header_offers() {
    let db = Database::open_in_memory().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let connector = GmailConnector::new("me", None, dir.path(), 60);
    let store = |id: &str, headers: &[(&str, &str)]| {
        let mut msg = message(delivered(SIGNED, headers), json!(["INBOX"]));
        msg["id"] = json!(id);
        let msg = serde_json::from_value(msg).unwrap();
        connector.store_message(&db, &msg).unwrap();
        let stored = db.get_message_exact(&format!("me-{id}")).unwrap().unwrap();
        stored.metadata.unwrap()
    };
    let metadata = store(
        "1",
        &[
            ("List-Unsubscribe", BOTH),
            ("List-Unsubscribe-Post", "list-unsubscribe=one-click"),
            ("List-Id", "\"The News\" <News.news.example>"),
        ],
    );
    assert_eq!(metadata["list_id"], "news.news.example");
    let unsubscribe = &metadata["unsubscribe"];
    assert_eq!(unsubscribe["one_click"], true);
    assert_eq!(unsubscribe["url"], "https://news.example/u?id=42");
    let mailto = unsubscribe["mailto"].as_str().unwrap();
    assert!(mailto.starts_with("mailto:leave@news.example?"), "{mailto}");

    let metadata = store(
        "2",
        &[("List-Unsubscribe", "<http://news.example/u>"), ONE_CLICK],
    );
    let expected = json!({"one_click": false, "url": "http://news.example/u", "mailto": null});
    assert_eq!(metadata["unsubscribe"], expected);

    for headers in [
        &[][..],
        &[(
            "List-Unsubscribe",
            "<javascript:alert(1)>, <file:///etc/passwd>",
        )],
        &[("List-Unsubscribe", "")],
    ] {
        let metadata = store("3", headers);
        assert_eq!(metadata.get("unsubscribe"), None, "{headers:?}");
        assert_eq!(metadata.get("list_id"), None);
    }
}

/// `(id, thread, from, List-Id)` stored as in the inbox of `me@example.com`.
fn store_inbox(connector: &GmailConnector, db: &Database, rows: &[(&str, &str, &str, &str)]) {
    connector.set_account_email(ME.into());
    for (id, thread, from, list) in rows {
        let msg = json!({
            "id": id, "threadId": thread, "labelIds": ["INBOX"],
            "internalDate": "1700000000000",
            "payload": {"mimeType": "text/plain", "headers": [
                {"name": "From", "value": from}, {"name": "List-Id", "value": list},
            ]}
        });
        let msg = serde_json::from_value(msg).unwrap();
        connector.store_message(db, &msg).unwrap();
    }
}

#[tokio::test]
async fn the_inbox_messages_of_a_list_are_found_by_list_id() {
    let list = ("List-Id", "News <a.news.example>");
    let headers = delivered(SIGNED, &[("List-Unsubscribe", BOTH), ONE_CLICK, list]);
    let bench = Bench::new(headers, PUBLIC).await;
    let db = Database::open_in_memory().unwrap();
    let news = "News <news@news.example>";
    store_inbox(
        &bench.connector,
        &db,
        &[
            ("1", "t1", news, "<a.news.example>"),
            ("2", "t1", news, "<A.news.example>"),
            ("3", "t3", "Bob <bob@x.example>", "<a.news.example>"),
            ("4", "t4", news, "<b.news.example>"),
            // Stored without their list: Gmail is asked, unless the sender
            // is another one.
            ("5", "t5", news, ""),
            ("6", "t6", news, ""),
            ("7", "t7", news, ""),
            ("8", "t8", "Bob <bob@x.example>", ""),
            ("9", "t9", news, "<a.news.example>"),
        ],
    );
    db.set_conversation_archived("me@example.com-t9", true)
        .unwrap();
    for (id, list) in [("5", "<a.news.example>"), ("6", "<b.news.example>")] {
        Mock::given(method("GET"))
            .and(path(format!("/gmail/v1/users/me/messages/{id}")))
            .and(query_param("format", "metadata"))
            .and(query_param("metadataHeaders", "List-Id"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": id, "payload": {"headers": [{"name": "List-Id", "value": list}]}
            })))
            .mount(&bench.gmail)
            .await;
    }

    let plan = bench.plan().await;
    assert_eq!(plan.list_id.as_deref(), Some("a.news.example"));
    let mut found = bench
        .connector
        .inbox_messages_of_list(&db, &plan)
        .await
        .unwrap();
    assert_eq!(found.matched_by, "list_id");
    // One message for the thread t1, whichever it is.
    for id in &mut found.message_ids {
        if id == "me@example.com-2" {
            *id = "me@example.com-1".into();
        }
    }
    found.message_ids.sort_unstable();
    let expected = ["1", "3", "5"].map(|id| format!("me@example.com-{id}"));
    assert_eq!(found.message_ids, expected);
}

#[tokio::test]
async fn without_a_list_id_the_messages_of_the_sender_are_found() {
    let headers = delivered(SIGNED, &[("List-Unsubscribe", BOTH), ONE_CLICK]);
    let bench = Bench::new(headers, PUBLIC).await;
    let db = Database::open_in_memory().unwrap();
    store_inbox(
        &bench.connector,
        &db,
        &[
            ("1", "t1", "News <NEWS@news.example>", ""),
            ("2", "t2", "News <other@news.example>", ""),
        ],
    );
    let plan = bench.plan().await;
    let found = bench
        .connector
        .inbox_messages_of_list(&db, &plan)
        .await
        .unwrap();
    let expected = ListMessages {
        matched_by: "sender",
        message_ids: vec!["me@example.com-1".into()],
    };
    assert_eq!(found, expected);
}

#[test]
fn a_very_long_uri_is_ignored() {
    let uri = format!("<https://news.example/{}>", "a".repeat(5000));
    let headers = delivered(SIGNED, &[("List-Unsubscribe", &uri)]);
    let msg = serde_json::from_value(message(headers, json!([]))).unwrap();
    assert_eq!(Offer::of(&msg), None);
}
