//! Time of `Database::search` on a made-up store, or on a copy of a real one.
//!
//! ```bash
//! cargo run --release -p void-core --features test-fixtures --example search_bench            # 100,000 messages
//! cargo run --release -p void-core --features test-fixtures --example search_bench -- void.db [query]...
//! ```
//!
//! Give a copy: the store is upgraded when it is opened. Only times and counts
//! are printed, never a text.

use std::time::Instant;

use void_core::db::{Database, SearchFilter};
use void_core::models::ConversationKind;
use void_core::test_fixtures::{make_conversation_named, make_message_with_sender};

const MESSAGES: u64 = 100_000;
const RUNS: usize = 9;

/// A small generator, so that every run searches the same store.
struct Random(u64);

impl Random {
    fn below(&mut self, max: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % max
    }

    /// The nth most common word is used about n times less than the first.
    fn word(&mut self) -> String {
        const COMMON: &[&str] = &[
            "the",
            "deploy",
            "budget",
            "production",
            "cluster",
            "facture",
        ];
        let rank = (20_000f64.powf(self.below(1_000_000) as f64 / 1e6)) as usize - 1;
        COMMON.get(rank).map_or_else(
            || {
                let letters = |mut n: usize| {
                    let mut word = String::new();
                    while n > 0 {
                        word.push((b'a' + (n % 26) as u8) as char);
                        n /= 26;
                    }
                    word
                };
                format!(
                    "{}{}",
                    letters(rank * 7919),
                    ["s", "ed", "", "ing"][rank % 4]
                )
            },
            |word| word.to_string(),
        )
    }
}

fn fill(db: &Database) {
    let mut random = Random(42);
    for c in 0..500 {
        let id = format!("c{c}");
        let name = format!("{} {}", random.word(), random.word());
        db.upsert_conversation(&make_conversation_named(
            &id,
            &id,
            &name,
            ConversationKind::Channel,
        ))
        .unwrap();
    }
    for n in 0..MESSAGES {
        let length = 5 + random.below(80);
        let body: Vec<String> = (0..length).map(|_| random.word()).collect();
        let conversation = format!("c{}", random.below(500));
        let sender = format!("U{:05}", random.below(300));
        let at = 1_700_000_000 + n as i64 * 600;
        let id = format!("m{n}");
        db.upsert_message(&make_message_with_sender(
            &id,
            &conversation,
            &sender,
            &body.join(" "),
            at,
        ))
        .unwrap();
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut dir = None;
    let path = args.next().map_or_else(
        || {
            let path = std::env::temp_dir().join(format!("void-bench-{}", std::process::id()));
            std::fs::create_dir_all(&path).unwrap();
            dir = Some(path.clone());
            path.join("void.db")
        },
        Into::into,
    );
    let started = Instant::now();
    let db = Database::open(&path).unwrap();
    if dir.is_some() {
        fill(&db);
    }
    println!("ready in {:.1} s\n", started.elapsed().as_secs_f64());

    let given: Vec<String> = args.collect();
    let queries: Vec<&str> = if given.is_empty() {
        vec![
            "the",
            "deploy",
            "production cluster",
            "facture budget deploy",
            "deploy -budget",
            "deploy OR facture",
            "\"production cluster\"",
            "prodcution",
            "xqzvkwpt",
            "when is the budget of xqzvkwpt",
            "alice",
        ]
    } else {
        given.iter().map(String::as_str).collect()
    };
    println!(
        "{:<34} {:>9} {:>9} {:>9}",
        "query", "first ms", "median ms", "found"
    );
    for query in queries {
        let filter = SearchFilter {
            query,
            ..Default::default()
        };
        let mut total = 0;
        let mut times: Vec<f64> = (0..RUNS)
            .map(|_| {
                let started = Instant::now();
                total = db.search(&filter, 50, 0).unwrap().total;
                started.elapsed().as_secs_f64() * 1e3
            })
            .collect();
        let first = times[0];
        times.sort_by(f64::total_cmp);
        println!(
            "{query:<34} {first:>9.1} {:>9.1} {total:>9}",
            times[RUNS / 2]
        );
    }
    if let Some(dir) = dir {
        std::fs::remove_dir_all(dir).unwrap();
    }
}
