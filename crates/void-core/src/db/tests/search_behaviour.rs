//! What people expect of the search, one behaviour per test: each one builds
//! the few messages it needs, so a failure names what is broken.
//!
//! `search.rs` and `search_filters.rs` test the filters, the paging and that no
//! input can break a query; this file tests what is found and in which order.

use serde_json::{json, Value};

use super::fixtures::*;
use super::*;

const DAY: i64 = 86_400;

/// A message to store. Defaults: written by Zed in the channel "misc".
#[derive(Clone)]
struct Msg {
    id: &'static str,
    connector: &'static str,
    conversation: &'static str,
    sender: &'static str,
    name: &'static str,
    body: &'static str,
    metadata: Value,
    days_ago: i64,
}

fn msg(id: &'static str, body: &'static str) -> Msg {
    Msg {
        id,
        connector: "slack",
        conversation: "misc",
        sender: "U0ZED",
        name: "Zed",
        body,
        metadata: Value::Null,
        days_ago: 1,
    }
}

impl Msg {
    fn on(mut self, connector: &'static str) -> Self {
        self.connector = connector;
        self
    }
    fn within(mut self, conversation: &'static str) -> Self {
        self.conversation = conversation;
        self
    }
    fn by(mut self, sender: &'static str, name: &'static str) -> Self {
        (self.sender, self.name) = (sender, name);
        self
    }
    fn with(mut self, metadata: Value) -> Self {
        self.metadata = metadata;
        self
    }
    fn days_ago(mut self, days: i64) -> Self {
        self.days_ago = days;
        self
    }
}

fn save(db: &Database, m: &Msg) {
    let mut conv = make_conversation(m.conversation, "work", m.conversation);
    conv.name = Some(m.conversation.into());
    conv.connector = m.connector.into();
    db.upsert_conversation(&conv).unwrap();
    let at = chrono::Utc::now().timestamp() - m.days_ago * DAY;
    let mut row = make_message(m.id, m.conversation, "work", m.body, at);
    row.connector = m.connector.into();
    row.sender = m.sender.into();
    row.sender_name = Some(m.name.into());
    row.metadata = Some(m.metadata.clone()).filter(|v| !v.is_null());
    db.upsert_message(&row).unwrap();
}

fn store(messages: &[Msg]) -> Database {
    let db = test_db();
    for m in messages {
        save(&db, m);
    }
    db
}

fn hits(db: &Database, query: &str) -> Vec<SearchHit> {
    let filter = SearchFilter {
        query,
        ..Default::default()
    };
    let found = db.search(&filter, 50, 0).unwrap();
    assert_eq!(found.hits.len() as i64, found.total, "{query}");
    // What has only some of the words has tests of its own.
    if found.partial {
        return Vec::new();
    }
    found.hits
}

/// The ids found, best first.
fn ranked(db: &Database, query: &str) -> String {
    let ids: Vec<String> = hits(db, query).into_iter().map(|h| h.message.id).collect();
    ids.join(" ")
}

/// The ids found, sorted.
fn found(db: &Database, query: &str) -> String {
    let mut ids: Vec<String> = hits(db, query).into_iter().map(|h| h.message.id).collect();
    ids.sort();
    ids.join(" ")
}

/// Check every `(query, ids found)` and report all the failures at once.
fn expect(db: &Database, cases: &[(&str, &str)]) {
    let wrong: Vec<String> = cases
        .iter()
        .filter_map(|(query, expected)| {
            let got = found(db, query);
            (got != *expected).then(|| format!("{query:?}: found {got:?}, expected {expected:?}"))
        })
        .collect();
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// The parts of the snippet of the only result that are marked as matches.
fn marked(db: &Database, query: &str) -> Vec<String> {
    let mut hits = hits(db, query);
    assert_eq!(hits.len(), 1, "{query}");
    let snippet = hits.remove(0).snippet.unwrap();
    let chars: Vec<char> = snippet.text.chars().collect();
    (snippet.matches.iter())
        .map(|s| chars[s.start..s.end].iter().collect())
        .collect()
}

// ---- Every word counts, wherever it is ----

#[test]
fn words_may_be_in_different_places() {
    let db = store(&[
        msg("m1", "the budget is ready").within("Aubin Martin"),
        msg("m2", "see you soon").within("Aubin Martin"),
        msg("m3", "the budget is late")
            .within("finance")
            .by("U1", "Aubin Martin"),
        msg("m4", "the budget is lost").within("finance"),
    ]);
    expect(
        &db,
        &[
            ("aubin budget", "m1 m3"),
            ("budget aubin", "m1 m3"),
            ("finance budget", "m3 m4"),
            ("finance budget aubin", "m3"),
            ("finance soon", ""),
        ],
    );
}

#[test]
fn subject_of_an_email_is_searched() {
    // A thread is named after its first message; a reply may change the subject.
    let db = store(&[msg("m1", "please find it attached")
        .on("gmail")
        .within("Hello")
        .with(json!({"subject": "Quotation for the garden"}))]);
    expect(
        &db,
        &[
            ("quotation", "m1"),
            ("garden attached", "m1"),
            ("subject", ""),
        ],
    );
}

#[test]
fn names_of_attached_files_are_searched() {
    let db = store(&[
        msg("m1", "here it is").with(json!({"files": [{"name": "Bilan_2026-final.pdf"}]})),
        msg("m2", "")
            .on("gmail")
            .with(json!({"attachments": [{"filename": "contrat signé.docx", "mime_type": "x/y"}]})),
    ]);
    expect(
        &db,
        &[
            ("bilan", "m1"),
            ("bilan 2026", "m1"),
            ("Bilan_2026-final.pdf", "m1"),
            ("pdf", "m1"),
            ("contrat signe", "m2"),
            ("filename", ""),
        ],
    );
}

#[test]
fn address_and_id_of_the_sender_are_searched() {
    let db = store(&[
        msg("m1", "hello").by("alice@example.com", "Alice Martin"),
        msg("m2", "hello").by("33612345678@s.whatsapp.net", "Bob"),
        msg("m3", "bye"),
    ]);
    expect(
        &db,
        &[
            ("alice@example.com", "m1"),
            ("33612345678", "m2"),
            ("@example.com hello", "m1"),
            ("U0ZED", "m3"),
            // Not an address: it would find everyone who has one there.
            ("example", ""),
        ],
    );
}

#[test]
fn name_of_a_conversation_matches_by_word_not_in_the_middle_of_one() {
    let db = store(&[
        msg("m1", "hi").within("Marta"),
        msg("m2", "hi").within("Party planning"),
        msg("m3", "hi").within("Art club"),
        msg("m4", "hi").within("artists"),
    ]);
    expect(&db, &[("art", "m3 m4"), ("plan", "m2"), ("rta", "")]);
}

#[test]
fn a_renamed_conversation_is_found_by_its_new_name() {
    let db = store(&[msg("m1", "hi").within("c")]);
    let mut conv = make_conversation("c", "work", "c");
    for name in ["Before", "After"] {
        conv.name = Some(name.into());
        db.upsert_conversation(&conv).unwrap();
    }
    expect(&db, &[("after", "m1"), ("before", "")]);
}

#[test]
fn an_edited_message_is_found_by_its_new_text() {
    let db = store(&[msg("m1", "lunch at noon").with(json!({"subject": "old subject"}))]);
    save(
        &db,
        &msg("m1", "dinner at eight").with(json!({"subject": "new subject"})),
    );
    expect(
        &db,
        &[("dinner", "m1"), ("lunch", ""), ("new", "m1"), ("old", "")],
    );
}

#[test]
fn emails_sent_are_found_by_their_recipients() {
    let mail = |id, to: &'static str| {
        msg(id, "here is the offer")
            .on("gmail")
            .within("Offer")
            .with(json!({"to": to, "cc": "Bob <bob@example.com>"}))
    };
    let db = store(&[
        mail(
            "sent",
            "\"Martin, Alice\" <alice@example.com>, carl@example.org",
        ),
        mail("received", "Me <me@example.com>"),
        msg("x", "nothing"),
    ]);
    // void learns later who wrote it.
    db.conn()
        .unwrap()
        .execute("UPDATE messages SET is_from_me = 1 WHERE id = 'sent'", [])
        .unwrap();
    expect(
        &db,
        &[
            ("alice offer", "sent"),
            ("alice martin", "sent"),
            ("alice@example.com", "sent"),
            ("carl", "sent"),
            ("bob", "sent"),
            // The user's own name would find every email received.
            ("me", ""),
            ("example", ""),
        ],
    );
    assert_eq!(hits(&db, "alice")[0].matched, Some(Matched::Recipient));
}

#[test]
fn a_filter_keeps_what_was_sent_to_someone() {
    let db = store(&[
        msg("mail", "one")
            .on("gmail")
            .within("Subject")
            .with(json!({"to": "Alice Martin <alice@example.com>", "cc": "bob@example.com"})),
        msg("mine", "two").within("Alice Martin"),
        msg("hers", "three").within("Alice Martin"),
    ]);
    db.conn()
        .unwrap()
        .execute("UPDATE messages SET is_from_me = (id = 'mine')", [])
        .unwrap();
    for (to, expected) in [
        ("alice", "mail mine"),
        ("ALICE martin", "mail mine"),
        ("alice@example.com", "mail"),
        ("bob", "mail"),
        ("@example.com", "mail"),
        ("lice@example.com", ""),
        ("zoe", ""),
        (" ", ""),
    ] {
        let filter = SearchFilter {
            to: Some(to),
            ..Default::default()
        };
        let hits = db.search(&filter, 50, 0).unwrap().hits;
        let mut ids: Vec<String> = hits.into_iter().map(|h| h.message.id).collect();
        ids.sort();
        assert_eq!(ids.join(" "), expected, "{to:?}");
    }
}

// ---- Text as people read it ----

#[test]
fn html_entities_are_read_as_characters() {
    let db = store(&[
        msg("m1", "the R&amp;D team says a &lt;b&gt; &#233;t&eacute;"),
        msg("m2", "AT&T"),
    ]);
    expect(
        &db,
        &[
            ("R&D", "m1"),
            ("R&D team", "m1"),
            ("amp", ""),
            ("lt", ""),
            ("été", "m1"),
            ("at&t", "m2"),
        ],
    );
    assert_eq!(marked(&db, "r&d"), ["R&amp;D"]);
}

#[test]
fn letters_match_their_plain_form() {
    let db = store(&[
        msg("m1", "Crème BRÛLÉE à l'œuf"),
        msg("m2", "Die Straße nach Ærø"),
        msg("m3", "Tiếng Việt"),
        msg("m4", "Łódź"),
        msg("m5", "e\u{301}te\u{301}"),
        msg("m6", "ＦＵＬＬ width ﬁle"),
    ]);
    expect(
        &db,
        &[
            ("creme brulee", "m1"),
            ("oeuf", "m1"),
            ("œuf", "m1"),
            ("strasse", "m2"),
            ("STRASSE", "m2"),
            ("straße", "m2"),
            ("aero", "m2"),
            ("tieng viet", "m3"),
            ("Tiếng Việt", "m3"),
            ("lodz", "m4"),
            ("été", "m5"),
            ("ete", "m5"),
            ("full file", "m6"),
        ],
    );
}

#[test]
fn scripts_without_spaces_are_found_inside_a_sentence() {
    let db = store(&[
        msg("m1", "来週の会議は東京で行います"),
        msg("m2", "京都と東北"),
        msg("m3", "안녕하세요 회의실입니다"),
        msg("m4", "ประชุมพรุ่งนี้"),
    ]);
    expect(
        &db,
        &[
            ("会議", "m1"),
            ("東京", "m1"),
            ("東京 会議", "m1"),
            ("회의실", "m3"),
            ("พรุ่งนี้", "m4"),
        ],
    );
    assert_eq!(marked(&db, "会議"), ["会議"]);
}

#[test]
fn emoji_are_found() {
    let db = store(&[
        msg("m1", "shipped🎉🎉"),
        msg("m2", "party 🎉 time"),
        msg("m3", "ok 👍🏽"),
        msg("m4", "nothing"),
    ]);
    expect(
        &db,
        &[
            ("🎉", "m1 m2"),
            ("shipped", "m1"),
            ("👍", "m3"),
            ("party 🎉", "m2"),
        ],
    );
}

#[test]
fn invisible_characters_do_not_cut_words() {
    let db = store(&[msg("m1", "the in\u{ad}voice and the pay\u{200b}ment")]);
    expect(&db, &[("invoice", "m1"), ("payment", "m1")]);
}

#[test]
fn french_elision_is_not_part_of_the_word() {
    let db = store(&[
        msg("m1", "toute l'équipe"),
        msg("m2", "une équipe"),
        msg("m3", "l’équipe d’Alice"),
    ]);
    expect(
        &db,
        &[
            ("équipe", "m1 m2 m3"),
            ("l'équipe", "m1 m2 m3"),
            ("l’équipe", "m1 m2 m3"),
            ("\"l'équipe\"", "m1 m3"),
            ("d'alice", "m3"),
        ],
    );
}

#[test]
fn punctuation_inside_a_word_keeps_its_parts_together() {
    let db = store(&[
        msg("m1", "deploy void-cli v1.7.0 on gladia.example"),
        msg("m2", "cli of the void, 0 17"),
        msg("m3", "https://github.com/acme/void/pull/259#issue"),
    ]);
    expect(
        &db,
        &[
            ("void-cli", "m1"),
            ("v1.7.0", "m1"),
            ("1.7.1", ""),
            ("gladia.example", "m1"),
            ("pull/259", "m3"),
            ("https://github.com/acme/void/pull/259", "m3"),
            ("cli void", "m1 m2"),
        ],
    );
}

#[test]
fn a_lone_punctuation_mark_is_ignored() {
    let db = store(&[msg("m1", "budget 2026").within("finance")]);
    expect(
        &db,
        &[
            ("budget - 2026", "m1"),
            ("budget & 2026", "m1"),
            ("finance / budget", "m1"),
            ("finance -", "m1"),
            ("?", ""),
            ("-", ""),
        ],
    );
}

#[test]
fn other_spellings_of_a_word_are_found() {
    let db = store(&[
        msg("m1", "send an email"),
        msg("m2", "send two e-mails"),
        msg("m3", "a followup"),
        msg("m4", "a follow-up"),
        msg("m5", "follow me up"),
    ]);
    expect(
        &db,
        &[
            ("e-mail", "m1 m2"),
            ("email", "m1 m2"),
            ("emails", "m1 m2"),
            ("followup", "m3 m4"),
            ("follow-up", "m3 m4"),
            ("\"follow-up\"", "m4"),
            ("\"followup\"", "m3"),
            ("follow -follow-up", "m5"),
        ],
    );
    let both = hits(&db, "followup");
    let shown: Vec<usize> = (both.iter())
        .map(|h| h.snippet.as_ref().unwrap().matches.len())
        .collect();
    assert_eq!(shown, [1, 1]);
}

#[test]
fn a_phone_number_is_found_however_it_is_written() {
    let db = store(&[
        msg("m1", "call 06 12 34 56 78 now"),
        msg("m2", "0612345678"),
        msg("m3", "+33.6.12.34.56.78"),
        msg("m4", "hello")
            .on("whatsapp")
            .by("33612345678@s.whatsapp.net", "Bob"),
        msg("m5", "call 06 12 34 56 79"),
        msg("m6", "12 34 56 78"),
    ]);
    for query in [
        "0612345678",
        "06 12 34 56 78",
        "06.12.34.56.78",
        "+33612345678",
        "+33 6 12 34 56 78",
    ] {
        assert_eq!(found(&db, query), "m1 m2 m3 m4", "{query}");
    }
    expect(
        &db,
        &[("call 06 12 34 56 78 now", "m1"), ("12 34", "m1 m3 m5 m6")],
    );
}

/// Accents and ligatures never matter, in the texts nor in the query, whatever
/// the way it is searched.
#[test]
fn accents_and_ligatures_never_matter() {
    let db = store(&[
        msg("m1", "Ma sœur a le cœur léger, l'été à la crèche")
            .within("Équipe Œuvres")
            .by("U0CHL", "Chloë Lebœuf")
            .with(json!({"files": [{"name": "Résumé_œuvre.pdf"}]})),
        msg("m2", "ma soeur a le coeur leger, l'ete a la creche")
            .within("Equipe Oeuvres")
            .by("U0CHL", "Chloe Leboeuf")
            .with(json!({"files": [{"name": "Resume_oeuvre.pdf"}]})),
        // The accents apart from their letters, as macOS writes file names.
        msg(
            "m3",
            "Ma s\u{153}ur a le cœur le\u{301}ger, l'e\u{301}te\u{301} a\u{300} la cre\u{300}che",
        )
        .within("E\u{301}quipe Œuvres")
        .by("U0CHL", "Chloe\u{308} Lebœuf")
        .with(json!({"files": [{"name": "Re\u{301}sume\u{301}_œuvre.pdf"}]})),
    ]);
    let all = "m1 m2 m3";
    for (with, without) in [
        ("sœur", "soeur"),
        ("SŒUR", "SOEUR"),
        ("cœurs", "coeurs"),
        ("crèches", "creches"),
        ("léger été", "leger ete"),
        ("\"le cœur léger\"", "\"le coeur leger\""),
        ("équipe œuvres", "equipe oeuvres"),
        ("Chloë Lebœuf", "chloe leboeuf"),
        ("résumé_œuvre.pdf", "resume_oeuvre.pdf"),
        ("l'été", "l'ete"),
        ("cœurr", "coeurr"),
        ("crêche", "crèche"),
        ("sœur OR zzz", "soeur OR zzz"),
    ] {
        assert_eq!(found(&db, with), all, "{with}");
        assert_eq!(found(&db, without), all, "{without}");
    }
    expect(&db, &[("ma -sœur", ""), ("ma -soeur", "")]);

    let d = SearchFilter::default;
    for text in ["Lebœuf", "leboeuf", "CHLOË", "chloe"] {
        let filter = SearchFilter {
            from: Some(text),
            ..d()
        };
        assert_eq!(db.search(&filter, 5, 0).unwrap().total, 3, "from {text}");
    }
    for text in ["résumé", "resume", "œuvre", "OEUVRE"] {
        let filter = SearchFilter {
            file_name: Some(text),
            ..d()
        };
        assert_eq!(db.search(&filter, 5, 0).unwrap().total, 3, "file {text}");
    }
    for query in ["cœ", "coe", "crè", "cre", "éq", "eq"] {
        let filter = SearchFilter {
            query,
            prefix: true,
            ..d()
        };
        assert_eq!(db.search(&filter, 5, 0).unwrap().total, 3, "prefix {query}");
    }

    let mut party = event("e", "Fête des Mères, cœur et sœurs", 0);
    party.location = Some("Théâtre".into());
    db.upsert_event(&party).unwrap();
    for query in ["fete meres", "FÊTE", "coeur", "sœur theatre"] {
        let filter = SearchFilter { query, ..d() };
        assert_eq!(events(&db, &filter), "e", "{query}");
    }
}

// ---- People mentioned ----

#[test]
fn a_mentioned_person_is_found_by_name() {
    let db = store(&[
        msg("m1", "ask <@U0ALICE> about it"),
        msg("m2", "ask <@U0BOB> about it"),
        msg("m3", "I am here").by("U0ALICE", "Alice Martin"),
    ]);
    db.set_sync_state("work", "name/user/U0BOB", r#"{"name":"Bob Durand"}"#)
        .unwrap();
    expect(
        &db,
        &[
            ("alice", "m1 m3"),
            ("alice martin ask", "m1"),
            ("bob", "m2"),
            ("bob ask", "m2"),
            ("@bob", "m2"),
            ("ask -bob", "m1"),
            ("about -alice", "m2"),
        ],
    );
}

/// What a client with a remote store opens.
#[test]
fn a_read_only_store_is_searched_the_same_way() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("void.db");
    let db = Database::open(&path).unwrap();
    save(&db, &msg("m1", "the invoices"));
    db.upsert_event(&event("e", "Invoice day", 0)).unwrap();
    drop(db);
    let db = Database::open_readonly(&path).unwrap();
    expect(
        &db,
        &[("invoice", "m1"), ("invioce", "m1"), ("invoice -day", "m1")],
    );
}

#[test]
fn a_very_long_query_is_answered() {
    let db = store(&[msg("m1", "alpha beta")]);
    expect(
        &db,
        &[
            (&"alpha ".repeat(500), "m1"),
            (&("alpha OR ".repeat(200) + "beta"), "m1"),
            (&"-alpha ".repeat(200), ""),
        ],
    );
}

#[test]
fn mentions_of_every_connector_are_found_by_name() {
    let db = store(&[
        msg("wa", "ask @94004066 please")
            .on("whatsapp")
            .within("33611111111@s.whatsapp.net"),
        msg("w2", "it was me")
            .on("whatsapp")
            .within("33622222222@s.whatsapp.net")
            .by("33622222222@s.whatsapp.net", "Chloé Petit"),
        msg("tg", "ask @dave_x please").on("telegram"),
        msg("grp", "<!subteam^S0BACK> please"),
        msg("cha", "see <#C0ROAD>"),
        msg("me", "ask me please"),
    ]);
    // WhatsApp mentions a LID, and knows the person by the phone number.
    for (connection, key, value) in [
        (
            "work/jid-alias",
            "94004066@lid",
            "33622222222@s.whatsapp.net",
        ),
        ("work", "name/user/@dave_x", r#"{"name":"David Roux"}"#),
        (
            "work",
            "name/group/S0BACK",
            r#"{"name":"Backend team","handle":"backend"}"#,
        ),
        ("work", "name/user/me", r#"{"name":"Zoé Myself"}"#),
        ("work", "name/user/U0BAD", "not json"),
    ] {
        db.set_sync_state(connection, key, value).unwrap();
    }
    let mut channel = make_conversation("c", "work", "C0ROAD");
    channel.name = Some("roadmap".into());
    db.upsert_conversation(&channel).unwrap();
    expect(
        &db,
        &[
            ("chloe", "w2 wa"),
            ("\"chloe petit\" ask", "wa"),
            ("david", "tg"),
            ("backend", "grp"),
            ("roadmap", "cha"),
            ("myself", ""),
        ],
    );
    assert_eq!(marked(&db, "david"), ["dave_x"]);
}

// ---- Forms of a word ----

#[test]
fn other_forms_of_a_word_are_found() {
    let db = store(&[
        msg("m1", "la facture"),
        msg("m2", "les factures"),
        msg("m3", "we deployed it"),
        msg("m4", "deploying now"),
        msg("m5", "two suitcases"),
        msg("m6", "une réunion"),
        msg("m7", "des réunions"),
        msg("m8", "les journaux"),
        msg("m9", "le journal"),
    ]);
    expect(
        &db,
        &[
            ("facture", "m1 m2"),
            ("factures", "m1 m2"),
            ("deploy", "m3 m4"),
            ("deploys", "m3 m4"),
            ("suitcase", "m5"),
            ("reunion", "m6 m7"),
            ("journaux", "m8 m9"),
            // Quotes ask for these words exactly.
            ("\"facture\"", "m1"),
            ("\"deploy\"", ""),
        ],
    );
    assert_eq!(marked(&db, "suitcase"), ["suitcases"]);
}

#[test]
fn the_word_as_typed_comes_before_its_other_forms() {
    let mut messages = vec![msg("other", "the deploys").days_ago(0)];
    let ids = ["a", "b", "c", "d", "e"];
    messages.extend(ids.map(|id| msg(id, "the deploy")));
    let ranked = ranked(&store(&messages), "deploy");
    assert!(ranked.ends_with("other") && ranked.len() > 5, "{ranked}");
}

#[test]
fn short_words_and_numbers_have_no_other_form() {
    let db = store(&[
        msg("m1", "2026"),
        msg("m2", "2027"),
        msg("m3", "it is"),
        msg("m4", "its"),
        msg("m5", "bus"),
        msg("m6", "bu"),
    ]);
    expect(&db, &[("2026", "m1"), ("its", "m4"), ("bus", "m5")]);
}

// ---- Synonyms and acronyms ----

#[test]
fn an_acronym_and_what_it_stands_for_find_each_other() {
    let db = store(&[
        msg("m1", "voici ma CNI"),
        msg("m2", "ma carte d'identité est périmée"),
        msg("m3", "nos cartes d’identite"),
        msg("m4", "la carte nationale d'identité"),
        msg("m5", "la carte du resto, mon identité"),
        msg("m6", "une carte bleue"),
        msg("m7", "les ressources humaines"),
        msg("m8", "voir avec les RH"),
        msg("m9", "ressources en eau"),
    ]);
    expect(
        &db,
        &[
            ("cni", "m1 m2 m3 m4"),
            ("CNI", "m1 m2 m3 m4"),
            // Both words anywhere, as always, or the acronym.
            ("carte d'identité", "m1 m2 m3 m4 m5"),
            ("cartes d’identités", "m1 m2 m3 m4 m5"),
            ("carte identite", "m1 m2 m3 m4 m5"),
            ("cni périmée", "m2"),
            ("rh", "m7 m8"),
            ("ressources humaines", "m7 m8"),
            ("ressources", "m7 m9"),
            ("carte", "m2 m3 m4 m5 m6"),
            // Quotes ask for the words themselves, and so does a dash.
            ("\"cni\"", "m1"),
            ("\"carte d'identité\"", "m2"),
            ("carte -cni", "m2 m3 m4 m5 m6"),
        ],
    );
    assert!(ranked(&db, "cni").starts_with("m1 "));
    assert_eq!(marked(&db, "cni périmée"), ["carte d'identité", "périmée"]);
}

#[test]
fn synonyms_go_from_one_language_to_the_other() {
    let db = store(&[
        msg("m1", "the invoices of march"),
        msg("m2", "la facture de mars"),
        msg("m3", "on décale le rendez-vous"),
        msg("m4", "rdv demain"),
        msg("m5", "the pull requests are ready"),
        msg("m6", "my PR is ready"),
    ]);
    expect(
        &db,
        &[
            ("facture", "m1 m2"),
            ("factures", "m1 m2"),
            ("invoice mars", "m2"),
            ("rdv", "m3 m4"),
            ("rendez-vous", "m3 m4"),
            ("PR ready", "m5 m6"),
            ("pull request", "m5 m6"),
            // A wrong letter first, then its synonyms.
            ("factrue", "m1 m2"),
            ("invoice OR rdv", "m1 m2 m3 m4"),
        ],
    );
    db.upsert_event(&event("e", "Rendez-vous dentiste", 0))
        .unwrap();
    let rdv = SearchFilter {
        query: "rdv",
        ..Default::default()
    };
    assert_eq!(events(&db, &rdv), "e");
    // No message has the word, but some have its synonym: it is no mistake.
    let found = store(&[msg("m1", "the invoice")]);
    let facture = SearchFilter {
        query: "facture",
        ..Default::default()
    };
    let found = found.search(&facture, 5, 0).unwrap();
    assert_eq!((found.total, found.corrections), (1, vec![]));
}

// ---- Typing mistakes ----

#[test]
fn a_typing_mistake_still_finds() {
    let db = store(&[
        msg("m1", "the inference cluster"),
        msg("m2", "in production"),
        msg("m3", "un dîner").by("U1", "Éloïse Rioufol"),
        msg("m4", "le calendrier"),
    ]);
    expect(
        &db,
        &[
            ("inferance", "m1"),
            ("inferance cluster", "m1"),
            ("productoin", "m2"),
            ("prodution", "m2"),
            ("riouffol", "m3"),
            ("calandrier", "m4"),
            // Not close enough, too short, or asked for exactly.
            ("interference", ""),
            ("dinar", "m3"),
            ("dun", ""),
            ("\"inferance\"", ""),
        ],
    );
}

#[test]
fn a_word_that_exists_is_not_corrected() {
    let db = store(&[
        msg("m1", "the contract"),
        msg("m2", "the contrast"),
        msg("m3", "ticket 1234567"),
    ]);
    expect(&db, &[("contrast", "m2"), ("1234568", "")]);
}

/// A handle limited to some connections must not learn the words of the others.
#[test]
fn a_correction_tells_nothing_of_a_hidden_connection() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(&dir.path().join("void.db")).unwrap();
    for (connection, body) in [("mine", "the invoice"), ("other", "the acquisition")] {
        db.upsert_conversation(&make_conversation(connection, connection, connection))
            .unwrap();
        db.upsert_message(&make_message(connection, connection, connection, body, 1))
            .unwrap();
    }
    let search = |query| {
        let filter = SearchFilter {
            query,
            ..Default::default()
        };
        db.search(&filter, 5, 0).unwrap()
    };
    assert_eq!(search("acquisitoin").total, 1);
    db.restrict_to_connections(&["mine".into()]).unwrap();
    let hidden = search("acquisitoin");
    assert_eq!((hidden.total, hidden.corrections), (0, vec![]));
    assert_eq!(search("invioce").corrections[0].used, ["invoice"]);
}

// ---- Asking for more ----

#[test]
fn curly_and_french_quotes_make_a_phrase() {
    let db = store(&[
        msg("m1", "the weekly report"),
        msg("m2", "report of the weekly invoice"),
    ]);
    expect(
        &db,
        &[
            ("\"weekly report\"", "m1"),
            ("“weekly report”", "m1"),
            ("«weekly report»", "m1"),
            ("« weekly report »", "m1"),
            ("„weekly report“", "m1"),
            ("weekly report", "m1 m2"),
        ],
    );
}

#[test]
fn a_minus_sign_excludes() {
    let db = store(&[
        msg("m1", "release of the api"),
        msg("m2", "release of the website"),
        msg("m3", "release notes").within("website"),
        msg("m4", "pre-release"),
    ]);
    expect(
        &db,
        &[
            ("release -website", "m1 m4"),
            ("release -\"the api\"", "m2 m3 m4"),
            ("-website release", "m1 m4"),
            ("pre-release", "m4"),
            ("release -nothing", "m1 m2 m3 m4"),
            ("-website", "m1 m4"),
        ],
    );
}

#[test]
fn or_accepts_either_word() {
    let db = store(&[
        msg("m1", "the invoice of march"),
        msg("m2", "the receipt of march"),
        msg("m3", "the receipt of april"),
        msg("m4", "march or april"),
    ]);
    expect(
        &db,
        &[
            ("invoice OR receipt", "m1 m2 m3"),
            ("invoice OR receipt march", "m1 m2"),
            ("march invoice OR receipt", "m1 m2"),
            ("invoice OR \"receipt of april\"", "m1 m3"),
            // In lower case, or with nothing on one side, it is a word.
            ("march or april", "m4"),
            ("OR april", "m4"),
        ],
    );
}

// ---- Words that say nothing ----

#[test]
fn common_words_are_not_required() {
    let db = store(&[
        msg("m1", "kitchen budget"),
        msg("m2", "the budget of the kitchen"),
        msg("m3", "réunion Zoé lundi"),
        msg("m4", "to be or not to be"),
        msg("m5", "IT support"),
        msg("m6", "support it"),
        msg("m7", "un thé vert"),
        msg("m8", "the sapin vert"),
    ]);
    expect(
        &db,
        &[
            ("the budget of the kitchen", "m1 m2"),
            ("quand est la réunion avec Zoé", "m3"),
            ("\"the budget\"", "m2"),
            ("\"to be or not to be\"", "m4"),
            ("to be", "m4"),
            ("IT support", "m5 m6"),
            // The accent is typed: it is tea. But accents never matter to find.
            ("thé vert", "m7 m8"),
            ("the vert", "m7 m8"),
            ("budget -the", "m1"),
        ],
    );
    // They still say which message is closer.
    assert_eq!(ranked(&db, "the budget of the kitchen"), "m2 m1");
    let snippet = hits(&db, "the budget of").remove(0).snippet.unwrap();
    assert_eq!(snippet.matches.len(), 1);
}

// ---- One word too many ----

/// The ids found, best first, when nothing has every word.
fn partial(db: &Database, query: &str) -> Option<String> {
    let filter = SearchFilter {
        query,
        ..Default::default()
    };
    let found = db.search(&filter, 50, 0).unwrap();
    assert_eq!(found.hits.len() as i64, found.total);
    let ids: Vec<String> = found.hits.into_iter().map(|h| h.message.id).collect();
    found.partial.then(|| ids.join(" "))
}

#[test]
fn a_question_finds_what_has_most_of_its_words() {
    let db = store(&[
        msg("m1", "the budget meeting is on friday"),
        msg("m2", "the budget of the kitchen").days_ago(0),
        msg("m3", "when is it with the"),
        msg("m4", "budget meeting friday with Zoé"),
    ]);
    for (query, expected) in [
        ("when is the budget meeting with aubin", Some("m1 m4")),
        ("budget meeting friday kitchen", Some("m1 m2 m4")),
        ("budget holidays", Some("m1 m2 m4")),
        ("budget \"meeting on\" kitchen", Some("m2")),
        ("budget meeting aubin -friday", None),
        // Something has every word, or nothing can.
        ("budget friday", None),
        ("holidays", None),
        ("holidays aubin", None),
        ("when the where", None),
    ] {
        // Those with as many words are in the order of the score.
        let got = partial(&db, query).map(|ids| {
            let mut ids: Vec<&str> = ids.split(' ').collect();
            ids.sort_unstable();
            ids.join(" ")
        });
        assert_eq!(got.as_deref(), expected, "{query:?}");
    }
}

#[test]
fn what_has_more_of_the_words_comes_first() {
    let db = store(&[
        msg("two", "alpha beta").days_ago(0),
        msg(
            "three",
            "alpha beta gamma, said long ago among other things",
        )
        .days_ago(900),
        msg("x", "nothing"),
    ]);
    assert_eq!(
        partial(&db, "alpha beta gamma delta").as_deref(),
        Some("three two")
    );
    // Filters always apply.
    let recent = SearchFilter {
        query: "alpha beta gamma",
        since: Some(chrono::Utc::now().timestamp() - 9 * DAY),
        ..Default::default()
    };
    let found = db.search(&recent, 50, 0).unwrap();
    assert_eq!((found.partial, found.total), (true, 1));
    assert_eq!(found.hits[0].message.id, "two");
}

#[test]
fn an_event_that_has_every_word_is_a_full_answer() {
    let db = store(&[msg("m1", "the budget")]);
    db.upsert_event(&event("e", "Budget review", 0)).unwrap();
    let find = |query| {
        let filter = SearchFilter {
            query,
            ..Default::default()
        };
        let found = db.search(&filter, 50, 0).unwrap();
        (found.partial, found.total, found.total_events)
    };
    assert_eq!(find("budget review"), (false, 0, 1));
    assert_eq!(find("budget review kitchen"), (true, 0, 1));
    assert_eq!(find("budget kitchen"), (true, 1, 1));
}

// ---- Order ----

#[test]
fn of_two_equal_matches_the_recent_one_comes_first() {
    let db = store(&[
        msg("old", "the quarterly numbers").days_ago(700),
        msg("new", "the quarterly numbers that you asked for").days_ago(2),
        msg("mid", "the quarterly numbers").days_ago(90),
        msg("x", "nothing"),
    ]);
    assert_eq!(ranked(&db, "quarterly"), "new mid old");
}

#[test]
fn a_much_better_match_wins_over_a_recent_one() {
    let long = "a long message about many other things, holidays, lunch, the weather, a train \
                that was late, the garden, a film, the neighbours, and somewhere a migration, \
                then more about lunch, holidays, the garden, trains and films and neighbours";
    let db = store(&[
        msg("old", "postgres migration: how the migration works").days_ago(120),
        msg("new", long).days_ago(0),
        msg("x", "nothing"),
        msg("y", "nothing"),
    ]);
    assert_eq!(ranked(&db, "migration"), "old new");
}

#[test]
fn words_side_by_side_come_first() {
    let db = store(&[
        msg("apart", "cluster down, not the production one").days_ago(0),
        msg("phrase", "alert on the production cluster today").days_ago(3),
        msg("x", "nothing"),
        msg("y", "nothing"),
    ]);
    assert_eq!(ranked(&db, "production cluster"), "phrase apart");
}

#[test]
fn the_subject_counts_more_than_the_text() {
    let subject = |s: &str| json!({ "subject": s });
    let db = store(&[
        msg("body", "about the audit")
            .on("gmail")
            .with(subject("Hello you")),
        msg("subject", "about the thing")
            .on("gmail")
            .with(subject("Audit 2026"))
            .days_ago(3),
        msg("x", "nothing"),
        msg("y", "nothing"),
    ]);
    assert_eq!(ranked(&db, "audit"), "subject body");
}

#[test]
fn relevance_pages_follow_each_other() {
    let ids = ["a", "b", "c", "d", "e", "f"];
    let db = store(&ids.map(|id| msg(id, "the budget report").days_ago(id.len() as i64)));
    let page = |limit, offset| -> Vec<String> {
        let filter = SearchFilter {
            query: "budget report",
            ..Default::default()
        };
        let hits = db.search(&filter, limit, offset).unwrap().hits;
        hits.into_iter().map(|h| h.message.id).collect()
    };
    let paged: Vec<String> = (0..3).flat_map(|n| page(2, n * 2)).collect();
    assert_eq!(paged, page(50, 0));
    assert_eq!(paged.len(), 6);
}

#[test]
fn dates_order_both_ways() {
    let db = store(&[
        msg("old", "budget").days_ago(9),
        msg("mid", "the budget, the budget").days_ago(5),
        msg("new", "budgets").days_ago(1),
    ]);
    for (query, sort, expected) in [
        ("budget", SearchSort::Date, "new mid old"),
        ("budget", SearchSort::Oldest, "old mid new"),
        ("", SearchSort::Oldest, "old mid new"),
        ("", SearchSort::Relevance, "new mid old"),
    ] {
        let filter = SearchFilter {
            query,
            sort: Some(sort),
            ..Default::default()
        };
        let hits = db.search(&filter, 50, 0).unwrap().hits;
        let ids: Vec<String> = hits.into_iter().map(|h| h.message.id).collect();
        assert_eq!(ids.join(" "), expected, "{query:?} {sort:?}");
    }
}

#[test]
fn what_is_said_comes_before_where_it_is_said() {
    let db = store(&[
        msg("where", "hi").within("roadmap").days_ago(0),
        msg("said", "a long sentence that ends with the roadmap").days_ago(60),
    ]);
    assert_eq!(ranked(&db, "roadmap"), "said where");
}

// ---- Snippets ----

#[test]
fn the_snippet_shows_the_part_with_the_most_words() {
    let filler = "lorem ipsum dolor sit amet ".repeat(20);
    let body: &'static str =
        Box::leak(format!("cluster news. {filler} the production cluster is down").into());
    let db = store(&[msg("m1", body)]);
    let snippet = hits(&db, "production cluster").remove(0).snippet.unwrap();
    assert!(
        snippet.text.contains("production cluster"),
        "{}",
        snippet.text
    );
    let body: Vec<char> = body.chars().collect();
    let len = snippet.text.chars().count();
    let copied: String = body[snippet.offset..snippet.offset + len].iter().collect();
    assert_eq!(copied, snippet.text);
}

#[test]
fn a_single_character_query_stays_usable() {
    let db = store(&[msg("m1", "plan b"), msg("m2", "plan c")]);
    expect(&db, &[("b", "m1"), ("plan b", "m1")]);
}

// ---- Calendar ----

fn event(id: &str, title: &str, days_ago: i64) -> crate::models::CalendarEvent {
    let start_at = chrono::Utc::now().timestamp() - days_ago * DAY;
    crate::models::CalendarEvent {
        id: id.into(),
        connection_id: "cal".into(),
        connector: "calendar".into(),
        external_id: id.into(),
        title: title.into(),
        description: None,
        location: None,
        start_at,
        end_at: start_at + 3600,
        all_day: false,
        attendees: None,
        status: None,
        calendar_name: None,
        meet_link: None,
        metadata: None,
    }
}

fn events(db: &Database, filter: &SearchFilter) -> String {
    let results = db.search(filter, 50, 0).unwrap();
    assert_eq!(results.events.len() as i64, results.total_events);
    let ids: Vec<String> = results.events.into_iter().map(|e| e.id).collect();
    ids.join(" ")
}

#[test]
fn calendar_events_are_found_like_messages() {
    let db = store(&[msg("m1", "the budget")]);
    let mut review = event("review", "Budget reviews", -3);
    review.description = Some("Bring the R&amp;D numbers".into());
    review.location = Some("Café de la Gare".into());
    review.attendees = Some(json!(["aubin.martin@example.com", "zoe@example.com"]));
    review.calendar_name = Some("Finance".into());
    db.upsert_event(&review).unwrap();
    db.upsert_event(&event("sync", "Budget sync", 40)).unwrap();
    for (query, expected) in [
        ("budget", "review sync"),
        ("budget aubin", "review"),
        ("cafe finance r&d", "review"),
        ("review", "review"),
        ("\"budget review\"", ""),
        ("budget -sync", "review"),
        ("gare OR sync", "review sync"),
        ("zoe@example.com", "review"),
        ("example", ""),
        ("fin", ""),
        ("finanec", "review"),
        ("", ""),
    ] {
        let filter = SearchFilter {
            query,
            ..Default::default()
        };
        let found = events(&db, &filter);
        let mut found: Vec<&str> = found.split_whitespace().collect();
        found.sort_unstable();
        assert_eq!(found.join(" "), expected, "{query:?}");
    }
    // The word is in an event only: it exists, and is not corrected.
    db.upsert_message(&make_message("m2", "misc", "work", "reviewed syne", 1))
        .unwrap();
    let sync = SearchFilter {
        query: "sync",
        ..Default::default()
    };
    assert!(db.search(&sync, 5, 0).unwrap().corrections.is_empty());
}

#[test]
fn an_event_that_changes_is_found_by_its_new_words() {
    let db = test_db();
    db.upsert_event(&event("e", "Breakfast", 0)).unwrap();
    db.upsert_event(&event("e", "Dinner", 0)).unwrap();
    let find = |query| {
        let filter = SearchFilter {
            query,
            ..Default::default()
        };
        events(&db, &filter)
    };
    assert_eq!(
        (find("dinner").as_str(), find("breakfast").as_str()),
        ("e", "")
    );
    db.clear_connector_data("calendar", &[]).unwrap();
    assert_eq!(find("dinner"), "");
}

#[test]
fn filters_and_order_of_events() {
    let db = test_db();
    for (id, days_ago) in [("past", 300), ("soon", -1), ("later", -200)] {
        db.upsert_event(&event(id, "standup", days_ago)).unwrap();
    }
    let now = chrono::Utc::now().timestamp();
    let d = || SearchFilter {
        query: "standup",
        ..Default::default()
    };
    for (filter, expected) in [
        (d(), "soon later past"),
        (
            SearchFilter {
                sort: Some(SearchSort::Date),
                ..d()
            },
            "later soon past",
        ),
        (
            SearchFilter {
                sort: Some(SearchSort::Oldest),
                ..d()
            },
            "past soon later",
        ),
        (
            SearchFilter {
                since: Some(now),
                ..d()
            },
            "soon later",
        ),
        (
            SearchFilter {
                until: Some(now),
                ..d()
            },
            "past",
        ),
        (
            SearchFilter {
                connector: Some("calendar"),
                ..d()
            },
            "soon later past",
        ),
        (
            SearchFilter {
                connector: Some("slack"),
                ..d()
            },
            "",
        ),
        (
            SearchFilter {
                connection: Some("other"),
                ..d()
            },
            "",
        ),
        // About messages only.
        (
            SearchFilter {
                from: Some("alice"),
                ..d()
            },
            "",
        ),
        (
            SearchFilter {
                has: vec![Attached::File],
                ..d()
            },
            "",
        ),
        (
            SearchFilter {
                archived: Some(false),
                ..d()
            },
            "",
        ),
    ] {
        assert_eq!(events(&db, &filter), expected, "{filter:?}");
    }
    db.restrict_to_connections(&["work".into()]).unwrap();
    assert_eq!(events(&db, &d()), "", "a hidden connection");
}
