use std::time::Duration;

use chrono::{TimeZone, Utc};
use phone_core::{
    CountryCode, DailyUsage, Direction, PhoneNumber, ProviderError, ProviderSms, SmsPeer, SmsRules,
};
use phone_store::{DEFAULT_ACCOUNT, PhoneStore};
use state::phone::model::{Banner, BannerAction, PhoneModel, RowStatus, conversation_title};
use state::phone::setup::{BaresipStatus, RegState, SetupStep, setup_step, sms_ready};
use state::phone::sync::{Attention, SyncEvent, SyncState};
use tokio::time::Instant;

fn num(s: &str) -> PhoneNumber {
    PhoneNumber::parse(s, CountryCode::NANP).unwrap()
}

fn incoming(id: &str, peer: SmsPeer, body: &str, minute: u32) -> ProviderSms {
    ProviderSms {
        provider_id: id.into(),
        direction: Direction::Incoming,
        own: num("+1 438 555 0100"),
        peer,
        body: body.into(),
        at: Utc.with_ymd_and_hms(2026, 12, 1, 10, minute, 0).unwrap(),
    }
}

fn model(store: &PhoneStore) -> PhoneModel {
    let mut m = PhoneModel::new(DEFAULT_ACCOUNT, SmsRules::default());
    m.reload(store).unwrap();
    m
}

#[test]
fn conversations_sorted_newest_first_with_unread() {
    let store = PhoneStore::open_in_memory().unwrap();
    let a = SmsPeer::Number(num("+1 438 555 0101"));
    let b = SmsPeer::Number(num("+1 438 555 0102"));
    store
        .upsert_provider(&incoming("1", a.clone(), "old", 0))
        .unwrap();
    store
        .upsert_provider(&incoming("2", b.clone(), "new", 5))
        .unwrap();
    store
        .upsert_provider(&incoming("3", b.clone(), "newer", 6))
        .unwrap();
    let mut m = model(&store);
    assert_eq!(m.conversations()[0].peer, b);
    assert_eq!(m.conversations()[0].unread, 2);
    assert_eq!(m.conversations()[1].unread, 1);
    assert_eq!(m.total_unread(), 3);
    let id = m.conversations()[0].id;
    m.open_conversation(&store, id).unwrap();
    assert_eq!(m.conversations()[0].unread, 0);
    assert_eq!(m.thread(id).len(), 2);
    assert_eq!(m.thread(id)[1].status, RowStatus::Received);
}

#[test]
fn alias_replaces_number_in_title() {
    let store = PhoneStore::open_in_memory().unwrap();
    let a = SmsPeer::Number(num("+1 438 555 0101"));
    let code = SmsPeer::other("BELLALERTS").unwrap();
    store
        .upsert_provider(&incoming("1", a.clone(), "x", 0))
        .unwrap();
    store
        .upsert_provider(&incoming("2", code.clone(), "y", 1))
        .unwrap();
    let title = |m: &PhoneModel, p: &SmsPeer| {
        conversation_title(m.conversations().iter().find(|c| &c.peer == p).unwrap())
    };
    let m = model(&store);
    assert_eq!(title(&m, &a), "+14385550101");
    assert_eq!(title(&m, &code), "BELLALERTS");
    store.set_alias(&a, "Ada").unwrap();
    store.set_alias(&code, "Carrier").unwrap();
    let m = model(&store);
    assert_eq!(title(&m, &a), "Ada");
    assert_eq!(title(&m, &code), "Carrier");
}

#[test]
fn composer_counter_and_over_limit_disable_send() {
    let mut m = PhoneModel::new(DEFAULT_ACCOUNT, SmsRules::default());
    let c = m.composer("");
    assert!(!c.can_send && !c.over_limit && c.count == 0 && c.max == 160);
    let c = m.composer("héllo 😀");
    assert_eq!(c.count, 7);
    assert!(c.can_send);
    let c = m.composer(&"a".repeat(160));
    assert!(c.can_send && !c.over_limit);
    let c = m.composer(&"a".repeat(161));
    assert!(!c.can_send && c.over_limit && c.count == 161);
    m.apply_event(
        &PhoneStore::open_in_memory().unwrap(),
        &SyncEvent::DailyUsage(DailyUsage::Exhausted),
    )
    .unwrap();
    assert!(!m.composer("hi").can_send);
}

#[test]
fn unknown_shows_not_confirmed() {
    let store = PhoneStore::open_in_memory().unwrap();
    let conv = store
        .ensure_conversation(
            DEFAULT_ACCOUNT,
            &num("+1 438 555 0100"),
            &num("+1 438 555 0101"),
        )
        .unwrap();
    let unsure = store.insert_outgoing(conv, "a").unwrap();
    store.claim_for_send(unsure).unwrap();
    store.mark_unknown(unsure).unwrap();
    let failed = store.insert_outgoing(conv, "b").unwrap();
    store.claim_for_send(failed).unwrap();
    store.mark_rejected(failed, "bad number").unwrap();
    let sent = store.insert_outgoing(conv, "c").unwrap();
    store.claim_for_send(sent).unwrap();
    store.mark_sent(sent, "p1").unwrap();
    let sending = store.insert_outgoing(conv, "d").unwrap();
    store.claim_for_send(sending).unwrap();
    let queued = store.insert_outgoing(conv, "e").unwrap();

    let mut m = model(&store);
    m.load_thread(&store, conv).unwrap();
    let status = |m: &PhoneModel, id| {
        m.thread(conv)
            .iter()
            .find(|r| r.id == id)
            .unwrap()
            .status
            .clone()
    };
    assert_eq!(status(&m, unsure), RowStatus::NotConfirmed);
    assert_eq!(status(&m, failed), RowStatus::Failed("bad number".into()));
    assert_eq!(status(&m, sent), RowStatus::Sent);
    assert_eq!(status(&m, sending), RowStatus::Sending);
    assert_eq!(status(&m, queued), RowStatus::Sending);
    m.set_sync_state(SyncState::Backoff {
        until: Instant::now() + Duration::from_secs(5),
    });
    assert_eq!(status(&m, queued), RowStatus::WillSendOnline);
    assert_eq!(status(&m, sending), RowStatus::Sending);
    m.set_sync_state(SyncState::Idle);
    assert_eq!(status(&m, queued), RowStatus::Sending);
    m.send_returned(queued);
    assert_eq!(status(&m, queued), RowStatus::WillSendOnline);
}

#[test]
fn setup_step_priority_order() {
    let ip = ProviderError::NotAllowedIp {
        seen_ip: Some("192.0.2.7".into()),
    };
    let found = BaresipStatus::Found;
    let reg = RegState::Registered;
    assert_eq!(
        setup_step(
            false,
            Some(&ip),
            BaresipStatus::Missing,
            RegState::NotConfigured
        ),
        SetupStep::Credentials
    );
    assert_eq!(
        setup_step(
            true,
            Some(&ip),
            BaresipStatus::Missing,
            RegState::NotConfigured
        ),
        SetupStep::AllowlistIp("192.0.2.7".into())
    );
    assert_eq!(
        setup_step(
            true,
            Some(&ProviderError::NotAllowedIp { seen_ip: None }),
            found.clone(),
            reg.clone()
        ),
        SetupStep::AllowlistIp(String::new())
    );
    assert_eq!(
        setup_step(
            true,
            Some(&ProviderError::BadCredentials),
            found.clone(),
            reg.clone()
        ),
        SetupStep::Credentials
    );
    let SetupStep::InstallBaresip(h) = setup_step(
        true,
        None,
        BaresipStatus::TooOld {
            found: "0.6.0".into(),
            need: "1.1.0".into(),
        },
        RegState::NotConfigured,
    ) else {
        panic!("expected install step")
    };
    assert_eq!(h.found.as_deref(), Some("0.6.0"));
    assert_eq!(h.min_version, "1.1.0");
    assert!(matches!(
        setup_step(
            true,
            Some(&ProviderError::Unavailable),
            BaresipStatus::Missing,
            reg.clone()
        ),
        SetupStep::InstallBaresip(_)
    ));
    assert_eq!(
        setup_step(true, None, found.clone(), RegState::Failed("403".into())),
        SetupStep::NotRegistered("403".into())
    );
    assert_eq!(
        setup_step(true, None, found.clone(), RegState::Registering),
        SetupStep::NotRegistered(String::new())
    );
    assert_eq!(setup_step(true, None, found, reg), SetupStep::Ready);
}

#[test]
fn sms_ready_needs_no_baresip() {
    assert!(sms_ready(true, None));
    assert!(sms_ready(true, Some(&ProviderError::Unavailable)));
    assert!(!sms_ready(false, None));
    assert!(!sms_ready(true, Some(&ProviderError::BadCredentials)));
    assert!(!sms_ready(
        true,
        Some(&ProviderError::NotAllowedIp { seen_ip: None })
    ));
}

#[test]
fn banner_for_needs_attention_is_single() {
    let mut m = PhoneModel::new(DEFAULT_ACCOUNT, SmsRules::default());
    assert_eq!(m.banner(), None);
    m.set_sync_state(SyncState::NeedsAttention(Attention::NotAllowedIp {
        seen_ip: Some("192.0.2.7".into()),
    }));
    let b = m.banner().unwrap();
    assert_eq!(
        b,
        Banner::NotAllowedIp {
            seen_ip: Some("192.0.2.7".into())
        }
    );
    assert_eq!(b.action(), Some(BannerAction::Retry));
    m.set_sync_state(SyncState::NeedsAttention(Attention::BadCredentials));
    assert_eq!(m.banner(), Some(Banner::BadCredentials));
    // Daily usage never adds a second banner next to attention.
    let store = PhoneStore::open_in_memory().unwrap();
    m.apply_event(&store, &SyncEvent::DailyUsage(DailyUsage::Exhausted))
        .unwrap();
    assert_eq!(m.banner(), Some(Banner::BadCredentials));
    m.set_sync_state(SyncState::Idle);
    assert_eq!(m.banner(), Some(Banner::DailyExhausted));
    m.apply_event(&store, &SyncEvent::DailyUsage(DailyUsage::Warn))
        .unwrap();
    assert_eq!(m.banner(), Some(Banner::DailyWarn));
    m.apply_event(&store, &SyncEvent::DailyUsage(DailyUsage::Ok))
        .unwrap();
    assert_eq!(m.banner(), None);
}

#[test]
fn demo_seed_has_mixed_states() {
    use state::phone::demo;
    let store = PhoneStore::open_in_memory().unwrap();
    demo::seed(&store).unwrap();
    let mut m = model(&store);
    assert!(m.conversations().len() >= 3);
    assert!(
        m.conversations()
            .iter()
            .any(|c| matches!(c.peer, SmsPeer::Other(_)))
    );
    assert!(m.conversations().iter().any(|c| c.unread > 0));
    assert_eq!(store.recent_calls(10).unwrap().len(), 2);
    let all: Vec<_> = m.conversations().iter().map(|c| c.id).collect();
    for c in all {
        m.load_thread(&store, c).unwrap();
    }
    let statuses: Vec<_> = m
        .conversations()
        .iter()
        .flat_map(|c| m.thread(c.id).iter().map(|r| r.status.clone()))
        .collect();
    assert!(statuses.contains(&RowStatus::NotConfirmed));
    assert!(statuses.iter().any(|s| matches!(s, RowStatus::Failed(_))));
    assert!(statuses.contains(&RowStatus::Sent));
    assert!(
        demo::ringing_call()
            .number
            .as_e164()
            .starts_with("+1438555")
    );
}

#[test]
fn returned_send_is_not_pinned_offline_after_a_claim_or_successful_poll() {
    let store = PhoneStore::open_in_memory().unwrap();
    let conv = store
        .ensure_conversation(
            DEFAULT_ACCOUNT,
            &num("+1 438 555 0100"),
            &num("+1 438 555 0101"),
        )
        .unwrap();
    let id = store.insert_outgoing(conv, "test").unwrap();
    let mut m = model(&store);
    m.load_thread(&store, conv).unwrap();
    m.send_returned(id);
    assert_eq!(m.thread(conv)[0].status, RowStatus::WillSendOnline);
    store.claim_for_send(id).unwrap();
    m.apply_event(&store, &SyncEvent::MessageChanged(id))
        .unwrap();
    store.unclaim(id).unwrap();
    m.reload(&store).unwrap();
    assert_eq!(m.thread(conv)[0].status, RowStatus::Sending);
    m.send_returned(id);
    m.set_sync_state(SyncState::Idle);
    assert_eq!(m.thread(conv)[0].status, RowStatus::Sending);
}

#[test]
fn debug_omits_private_message_text() {
    let store = PhoneStore::open_in_memory().unwrap();
    store
        .upsert_provider(&incoming(
            "1",
            num("+1 438 555 0101").into(),
            "private content",
            0,
        ))
        .unwrap();
    let mut m = model(&store);
    let conv = m.conversations()[0].id;
    m.load_thread(&store, conv).unwrap();
    assert!(!format!("{:?}", m.thread(conv)[0]).contains("private content"));
}
