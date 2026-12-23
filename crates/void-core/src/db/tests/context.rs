use super::fixtures::*;

fn seed_thread(db: &crate::db::Database, ctx: &str, n: i64) {
    for i in 0..n {
        db.upsert_message(&make_message_with_context(
            &format!("{ctx}-{i:03}"),
            "c",
            "test-slack",
            &format!("{ctx} #{i}"),
            1_000 + i,
            Some(ctx),
        ))
        .unwrap();
    }
}

#[test]
fn enrich_with_context_keeps_the_newest_messages_oldest_first() {
    let db = test_db();
    db.upsert_conversation(&make_conversation("c", "test-slack", "C"))
        .unwrap();
    seed_thread(&db, "long", 60);
    seed_thread(&db, "short", 3);
    seed_thread(&db, "single", 1);

    let mut rows = vec![
        db.get_message("long-059").unwrap().unwrap(),
        db.get_message("short-002").unwrap().unwrap(),
        db.get_message("single-000").unwrap().unwrap(),
    ];
    db.enrich_with_context(&mut rows).unwrap();

    let long = rows[0].context.as_ref().expect("long context");
    assert_eq!(long.len(), 50);
    assert_eq!(long.first().unwrap().id, "long-010");
    assert_eq!(
        long.last().unwrap().id,
        "long-059",
        "includes the shown message"
    );
    assert!(long.windows(2).all(|w| w[0].timestamp <= w[1].timestamp));

    let short = rows[1].context.as_ref().expect("short context");
    assert_eq!(
        short.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["short-000", "short-001", "short-002"]
    );

    assert!(
        rows[2].context.is_none(),
        "a one-message group has no context"
    );
}

#[test]
fn enrich_with_context_without_context_ids_is_a_no_op() {
    let db = test_db();
    let mut rows = vec![make_message("m", "c", "test-slack", "x", 1)];
    db.enrich_with_context(&mut rows).unwrap();
    assert!(rows[0].context.is_none());
}
