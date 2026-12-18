use chrono::{Duration, TimeZone, Utc};
use phone_core::{CountryCode, Direction, PhoneNumber, ProviderSms, SmsPeer};
use phone_store::migrations::{self, Migration};
use phone_store::{CallDirection, CallResult, DEFAULT_ACCOUNT, MessageStatus, PhoneStore, Upsert};
use rusqlite::Connection;

fn num(s: &str) -> PhoneNumber {
    PhoneNumber::parse(s, CountryCode::NANP).unwrap()
}

fn own() -> PhoneNumber {
    num("+1 438 555 0101")
}

fn peer() -> PhoneNumber {
    num("+1 438 555 0102")
}

fn sms(id: &str, direction: Direction, body: &str, minute: i64) -> ProviderSms {
    ProviderSms {
        provider_id: id.into(),
        direction,
        own: own(),
        peer: SmsPeer::Number(peer()),
        body: body.into(),
        at: Utc.with_ymd_and_hms(2026, 12, 1, 10, 0, 0).unwrap() + Duration::minutes(minute),
    }
}

fn conv(store: &PhoneStore) -> phone_store::ConversationId {
    store
        .ensure_conversation(DEFAULT_ACCOUNT, &own(), &peer())
        .unwrap()
}

#[test]
fn fresh_db_reaches_latest_version_and_reopen_is_noop() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("phone").join("phone.db");
    let latest = migrations::latest_version();
    let store = PhoneStore::open(&path).unwrap();
    assert_eq!(store.schema_version().unwrap(), latest);
    let c = conv(&store);
    store.insert_outgoing(c, "hello").unwrap();
    drop(store);
    let store = PhoneStore::open(&path).unwrap();
    assert_eq!(store.schema_version().unwrap(), latest);
    assert_eq!(store.list_messages(c).unwrap().len(), 1);
}

#[cfg(unix)]
#[test]
fn file_and_dir_modes_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("phone");
    let path = parent.join("phone.db");
    let store = PhoneStore::open(&path).unwrap();
    let c = conv(&store);
    store.insert_outgoing(c, "x").unwrap();
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&parent), 0o700);
    assert_eq!(mode(&path), 0o600);
    for suffix in ["-wal", "-shm"] {
        let side = parent.join(format!("phone.db{suffix}"));
        if side.exists() {
            assert_eq!(mode(&side), 0o600, "{suffix}");
        }
    }
}

#[test]
fn failed_migration_rolls_back_and_keeps_version() {
    let mut conn = Connection::open_in_memory().unwrap();
    let list = [
        Migration {
            script: "CREATE TABLE one (a INTEGER);",
            after: None,
        },
        Migration {
            script: "CREATE TABLE two (a INTEGER); INSERT INTO missing_table VALUES (1);",
            after: None,
        },
    ];
    assert!(migrations::apply(&mut conn, &list).is_err());
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(version, 1);
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(tables, ["one"]);
}

#[test]
fn newer_schema_is_refused() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.pragma_update(None, "user_version", 99).unwrap();
    assert!(migrations::migrate(&mut conn).is_err());
}

#[test]
fn claim_for_send_succeeds_once_under_two_threads() {
    for _ in 0..20 {
        let store = PhoneStore::open_in_memory().unwrap();
        let c = conv(&store);
        let id = store.insert_outgoing(c, "hi").unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let (s, b) = (store.clone(), barrier.clone());
                std::thread::spawn(move || {
                    b.wait();
                    s.claim_for_send(id).unwrap()
                })
            })
            .collect();
        let wins = handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .filter(|w| *w)
            .count();
        assert_eq!(wins, 1);
        assert_eq!(
            store.message(id).unwrap().unwrap().status,
            MessageStatus::Sending
        );
        assert!(!store.claim_for_send(id).unwrap());
    }
}

#[test]
fn duplicate_provider_id_is_reported_not_inserted() {
    let store = PhoneStore::open_in_memory().unwrap();
    let m = sms("p1", Direction::Incoming, "hello", 0);
    assert_eq!(store.upsert_provider(&m).unwrap(), Upsert::Inserted);
    assert_eq!(store.upsert_provider(&m).unwrap(), Upsert::Duplicate);
    let c = conv(&store);
    assert_eq!(store.list_messages(c).unwrap().len(), 1);
    assert_eq!(store.conversation(c).unwrap().unwrap().unread, 1);
}

#[test]
fn sending_rows_become_unknown_on_start() {
    let store = PhoneStore::open_in_memory().unwrap();
    let c = conv(&store);
    let a = store.insert_outgoing(c, "a").unwrap();
    let b = store.insert_outgoing(c, "b").unwrap();
    let q = store.insert_outgoing(c, "c").unwrap();
    assert!(store.claim_for_send(a).unwrap());
    assert!(store.claim_for_send(b).unwrap());
    assert!(store.mark_sent(b, "p-b").unwrap());
    assert_eq!(store.sending_to_unknown_on_start().unwrap(), 1);
    assert_eq!(
        store.message(a).unwrap().unwrap().status,
        MessageStatus::Unknown
    );
    assert_eq!(
        store.message(b).unwrap().unwrap().status,
        MessageStatus::Sent
    );
    assert_eq!(
        store.message(q).unwrap().unwrap().status,
        MessageStatus::Queued
    );
    let cands = store.unknown_candidates().unwrap();
    assert_eq!(cands.len(), 1);
    assert_eq!(cands[0].id, a);
    assert_eq!(cands[0].peer, SmsPeer::Number(peer()));
    // never claimed again automatically
    assert!(!store.claim_for_send(a).unwrap());
}

#[test]
fn received_message_bumps_unread_and_mark_read_clears() {
    let store = PhoneStore::open_in_memory().unwrap();
    store
        .upsert_provider(&sms("p1", Direction::Incoming, "one", 0))
        .unwrap();
    store
        .upsert_provider(&sms("p2", Direction::Incoming, "two", 1))
        .unwrap();
    let list = store.list_conversations(DEFAULT_ACCOUNT).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].unread, 2);
    assert_eq!(list[0].last_body.as_deref(), Some("two"));
    store.mark_read(list[0].id).unwrap();
    assert_eq!(
        store.list_conversations(DEFAULT_ACCOUNT).unwrap()[0].unread,
        0
    );
    let m = &store.list_messages(list[0].id).unwrap()[0];
    assert_eq!(m.status, MessageStatus::Received);
    assert_eq!(m.direction, Direction::Incoming);
}

#[test]
fn status_check_rejects_unknown_values() {
    let store = PhoneStore::open_in_memory().unwrap();
    let c = conv(&store);
    let bad = store.with_connection(|conn| {
        conn.execute(
            "INSERT INTO phone_messages (conversation_id, direction, body, status, created_at)
             VALUES (?1, 'outgoing', 'x', 'delivered', '2026-12-01T00:00:00.000Z')",
            [c.0],
        )
    });
    assert!(bad.is_err());
}

#[test]
fn no_column_named_password_exists() {
    let store = PhoneStore::open_in_memory().unwrap();
    let cols: Vec<String> = store.with_connection(|conn| {
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let mut cols = Vec::new();
        for t in tables {
            let mut stmt = conn
                .prepare(&format!("PRAGMA table_info(\"{t}\")"))
                .unwrap();
            let names = stmt
                .query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            cols.extend(names);
        }
        cols
    });
    assert!(!cols.is_empty());
    for c in cols {
        let c = c.to_lowercase();
        assert!(
            !c.contains("password") && !c.contains("passwd") && !c.contains("secret"),
            "{c}"
        );
    }
}

#[test]
fn portal_sent_message_is_inserted_as_sent() {
    let store = PhoneStore::open_in_memory().unwrap();
    let m = sms("p9", Direction::Outgoing, "from portal", 5);
    assert_eq!(store.upsert_provider(&m).unwrap(), Upsert::Inserted);
    let c = conv(&store);
    let rows = store.list_messages(c).unwrap();
    assert_eq!(rows[0].status, MessageStatus::Sent);
    assert_eq!(rows[0].direction, Direction::Outgoing);
    assert_eq!(rows[0].provider_id.as_deref(), Some("p9"));
    assert_eq!(store.conversation(c).unwrap().unwrap().unread, 0);
}

#[test]
fn outgoing_provider_sms_never_touches_an_unknown_row() {
    let store = PhoneStore::open_in_memory().unwrap();
    let c = conv(&store);
    let id = store.insert_outgoing(c, "ok").unwrap();
    store.claim_for_send(id).unwrap();
    store.mark_unknown(id).unwrap();
    let m = sms("p7", Direction::Outgoing, "ok", 0);
    assert_eq!(store.upsert_provider(&m).unwrap(), Upsert::Inserted);
    assert_eq!(
        store.message(id).unwrap().unwrap().status,
        MessageStatus::Unknown
    );
    assert_eq!(store.message(id).unwrap().unwrap().provider_id, None);
    assert_eq!(store.list_messages(c).unwrap().len(), 2);
}

#[test]
fn unknown_candidates_carry_fields_for_windowed_matching() {
    let store = PhoneStore::open_in_memory().unwrap();
    let c = conv(&store);
    let id = store.insert_outgoing(c, "ok").unwrap();
    store.claim_for_send(id).unwrap();
    store.mark_unknown(id).unwrap();
    let row = &store.unknown_candidates().unwrap()[0];
    assert_eq!((row.id, row.conversation_id), (id, c));
    assert_eq!(
        (&row.own, &row.peer, row.body.as_str()),
        (&own(), &SmsPeer::Number(peer()), "ok")
    );
    assert_eq!(
        row.created_at,
        store.message(id).unwrap().unwrap().created_at
    );
}

#[test]
fn reconcile_and_mark_sent_refuse_a_taken_provider_id() {
    let store = PhoneStore::open_in_memory().unwrap();
    let c = conv(&store);
    let a = store.insert_outgoing(c, "a").unwrap();
    store.claim_for_send(a).unwrap();
    store.mark_unknown(a).unwrap();
    assert!(store.reconcile(a, "pa").unwrap());
    assert!(!store.reconcile(a, "pa").unwrap());

    let b = store.insert_outgoing(c, "b").unwrap();
    store.claim_for_send(b).unwrap();
    store.mark_unknown(b).unwrap();
    assert!(!store.reconcile(b, "pa").unwrap());
    assert_eq!(
        store.message(b).unwrap().unwrap().status,
        MessageStatus::Unknown
    );

    let d = store.insert_outgoing(c, "d").unwrap();
    store.claim_for_send(d).unwrap();
    assert!(!store.mark_sent(d, "pa").unwrap());
    assert_eq!(
        store.message(d).unwrap().unwrap().status,
        MessageStatus::Sending
    );
}

#[test]
fn sent_since_counts_sending_sent_unknown_only() {
    let store = PhoneStore::open_in_memory().unwrap();
    let c = conv(&store);
    let since = Utc::now() - Duration::hours(24);
    let ids: Vec<_> = (0..5)
        .map(|i| store.insert_outgoing(c, &format!("m{i}")).unwrap())
        .collect();
    assert_eq!(store.sent_since(since).unwrap(), 0); // queued does not count
    for id in &ids[..4] {
        store.claim_for_send(*id).unwrap();
    }
    store.mark_sent(ids[0], "p0").unwrap();
    store.mark_unknown(ids[1]).unwrap();
    store.mark_rejected(ids[2], "invalid_dst").unwrap();
    let claimed = store.message(ids[2]).unwrap().unwrap().sent_at;
    // ids[3] sending, ids[0] sent, ids[1] unknown; rejected and queued excluded
    assert_eq!(store.sent_since(since).unwrap(), 3);
    assert_eq!(
        store.sent_since(Utc::now() + Duration::hours(1)).unwrap(),
        0
    );
    let r = store.message(ids[2]).unwrap().unwrap();
    assert_eq!(r.reject_reason.as_deref(), Some("invalid_dst"));
    assert!(store.requeue(ids[2]).unwrap());
    assert_eq!(store.message(ids[2]).unwrap().unwrap().sent_at, claimed);
    assert_eq!(
        store.message(ids[2]).unwrap().unwrap().status,
        MessageStatus::Queued
    );
}

#[test]
fn unclaim_returns_only_sending_rows_to_queued() {
    let store = PhoneStore::open_in_memory().unwrap();
    let c = conv(&store);
    let id = store.insert_outgoing(c, "hi").unwrap();
    assert!(!store.unclaim(id).unwrap(), "a queued row is left alone");
    assert!(store.claim_for_send(id).unwrap());
    assert!(store.unclaim(id).unwrap());
    let row = store.message(id).unwrap().unwrap();
    assert_eq!((row.status, row.sent_at), (MessageStatus::Queued, None));
    assert_eq!(
        store.sent_since(Utc::now() - Duration::hours(24)).unwrap(),
        0
    );
    // The request never left, so the row can be claimed again.
    assert!(store.claim_for_send(id).unwrap());

    assert!(store.mark_sent(id, "p1").unwrap());
    let rejected = store.insert_outgoing(c, "r").unwrap();
    store.claim_for_send(rejected).unwrap();
    store.mark_rejected(rejected, "invalid_dst").unwrap();
    let unknown = store.insert_outgoing(c, "u").unwrap();
    store.claim_for_send(unknown).unwrap();
    store.mark_unknown(unknown).unwrap();
    for (id, status) in [
        (id, MessageStatus::Sent),
        (rejected, MessageStatus::Rejected),
        (unknown, MessageStatus::Unknown),
    ] {
        assert!(!store.unclaim(id).unwrap(), "{status:?}");
        assert_eq!(store.message(id).unwrap().unwrap().status, status);
    }
}

#[test]
fn conversations_sort_newest_first_with_alias() {
    let store = PhoneStore::open_in_memory().unwrap();
    store
        .upsert_provider(&sms("p1", Direction::Incoming, "old", 0))
        .unwrap();
    let other = ProviderSms {
        peer: SmsPeer::Number(num("+1 438 555 0103")),
        ..sms("p2", Direction::Incoming, "new", 10)
    };
    store.upsert_provider(&other).unwrap();
    store.set_alias(&SmsPeer::Number(peer()), "Ada").unwrap();
    let list = store.list_conversations(DEFAULT_ACCOUNT).unwrap();
    assert_eq!(list[0].peer, SmsPeer::Number(num("+1 438 555 0103")));
    assert_eq!(list[1].alias.as_deref(), Some("Ada"));
    store.set_alias(&SmsPeer::Number(peer()), " ").unwrap();
    assert_eq!(
        store.list_conversations(DEFAULT_ACCOUNT).unwrap()[1].alias,
        None
    );
}

#[test]
fn alias_works_for_short_code_peer() {
    let store = PhoneStore::open_in_memory().unwrap();
    let code = SmsPeer::other("BELLALERTS").unwrap();
    let mut m = sms("p1", Direction::Incoming, "hi", 0);
    m.peer = code.clone();
    store.upsert_provider(&m).unwrap();
    store.set_alias(&code, "Carrier").unwrap();
    let list = store.list_conversations(DEFAULT_ACCOUNT).unwrap();
    assert_eq!(list[0].alias.as_deref(), Some("Carrier"));
    store.set_alias(&code, "").unwrap();
    assert_eq!(
        store.list_conversations(DEFAULT_ACCOUNT).unwrap()[0].alias,
        None
    );
}

#[test]
fn calls_settings_and_last_seen_round_trip() {
    let store = PhoneStore::open_in_memory().unwrap();
    let t = Utc.with_ymd_and_hms(2026, 12, 2, 8, 30, 0).unwrap();
    let a = store
        .insert_call(
            DEFAULT_ACCOUNT,
            &own(),
            &SmsPeer::Number(peer()),
            CallDirection::Outgoing,
            t,
        )
        .unwrap();
    let b = store
        .insert_call(
            DEFAULT_ACCOUNT,
            &own(),
            &SmsPeer::other("anonymous").unwrap(),
            CallDirection::Incoming,
            t + Duration::hours(1),
        )
        .unwrap();
    assert!(store.finish_call(a, 42, CallResult::Answered).unwrap());
    let calls = store.recent_calls(10).unwrap();
    assert_eq!(calls[0].id, b);
    assert_eq!(calls[0].peer, SmsPeer::other("anonymous").unwrap());
    assert_eq!(calls[1].peer, SmsPeer::Number(peer()));
    assert_eq!(calls[0].result, None);
    assert_eq!(calls[1].duration_s, Some(42));
    assert_eq!(calls[1].result, Some(CallResult::Answered));
    assert_eq!(store.recent_calls(1).unwrap().len(), 1);

    assert_eq!(store.get_setting("k").unwrap(), None);
    store.set_setting("k", "v1").unwrap();
    store.set_setting("k", "v2").unwrap();
    assert_eq!(store.get_setting("k").unwrap().as_deref(), Some("v2"));
    assert_eq!(store.last_seen("acc").unwrap(), None);
    store.set_last_seen("acc", t).unwrap();
    assert_eq!(store.last_seen("acc").unwrap(), Some(t));
    assert_eq!(store.last_seen("other").unwrap(), None);
}

#[test]
fn short_code_and_alphanumeric_senders_are_stored_and_listed() {
    let store = PhoneStore::open_in_memory().unwrap();
    for (id, raw, minute) in [("s1", "12345", 0), ("s2", "BELLALERTS", 5)] {
        let m = ProviderSms {
            peer: SmsPeer::other(raw).unwrap(),
            ..sms(id, Direction::Incoming, "your code", minute)
        };
        assert_eq!(store.upsert_provider(&m).unwrap(), Upsert::Inserted);
        assert_eq!(store.upsert_provider(&m).unwrap(), Upsert::Duplicate);
    }
    let list = store.list_conversations(DEFAULT_ACCOUNT).unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].peer, SmsPeer::Other("BELLALERTS".into()));
    assert_eq!(list[1].peer, SmsPeer::Other("12345".into()));
    assert_eq!(list[1].unread, 1);
    let msgs = store.list_messages(list[1].id).unwrap();
    assert_eq!(msgs[0].body, "your code");
}

#[test]
fn phone_api_user_survives_restart_only_for_its_account() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("phone.db");
    let store = PhoneStore::open(&path).unwrap();
    store
        .upsert_account(
            DEFAULT_ACCOUNT,
            "voipms",
            "VoIP.ms",
            "owner@example.com",
            Utc::now(),
        )
        .unwrap();
    drop(store);
    let reopened = PhoneStore::open(&path).unwrap();
    assert_eq!(
        reopened.api_user(DEFAULT_ACCOUNT).unwrap().as_deref(),
        Some("owner@example.com")
    );
    assert_eq!(reopened.api_user("other").unwrap(), None);
}
