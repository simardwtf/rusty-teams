//! Fictional data for `--demo`: no network, no keyring. Numbers are in +1 438 555 0100–0199.

use chrono::{Duration, Utc};
use phone_core::{CountryCode, Direction, PhoneNumber, ProviderSms, SmsPeer};
use phone_store::{CallDirection, CallResult, DEFAULT_ACCOUNT, PhoneStore, Result};

fn num(s: &str) -> PhoneNumber {
    PhoneNumber::parse(s, CountryCode::NANP).expect("demo number")
}

pub fn own_number() -> PhoneNumber {
    num("+1 438 555 0100")
}

/// A ringing incoming call for the demo overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DemoCall {
    pub name: String,
    pub number: PhoneNumber,
}

pub fn ringing_call() -> DemoCall {
    DemoCall {
        name: "Ada Demo".into(),
        number: num("+1 438 555 0101"),
    }
}

/// Seeds conversations (incl. an alphanumeric sender), mixed message states and call history.
pub fn seed(store: &PhoneStore) -> Result<()> {
    let own = own_number();
    let now = Utc::now();
    let ada = SmsPeer::Number(num("+1 438 555 0101"));
    let bob = SmsPeer::Number(num("+1 438 555 0102"));
    let carrier = SmsPeer::other("BELLALERTS").expect("sender");
    let incoming = |id: &str, peer: &SmsPeer, body: &str, ago: i64| ProviderSms {
        provider_id: id.into(),
        direction: Direction::Incoming,
        own: own.clone(),
        peer: peer.clone(),
        body: body.into(),
        at: now - Duration::minutes(ago),
    };
    store.upsert_provider(&incoming("demo-1", &ada, "Lunch tomorrow?", 300))?;
    store.upsert_provider(&ProviderSms {
        direction: Direction::Outgoing,
        ..incoming("demo-2", &ada, "Sure, noon works.", 290)
    })?;
    store.upsert_provider(&incoming(
        "demo-3",
        &bob,
        "Are you around this evening?",
        120,
    ))?;
    store.upsert_provider(&incoming(
        "demo-4",
        &carrier,
        "Your usage reached 80% of the monthly plan.",
        60,
    ))?;
    store.upsert_provider(&incoming("demo-5", &ada, "Great, see you there!", 10))?;
    store.set_alias(&ada, "Ada Demo")?;

    // Local outgoing messages in the three non-sent states, in Bob's conversation.
    let conv = store.ensure_conversation(DEFAULT_ACCOUNT, &own, &num("+1 438 555 0102"))?;
    let unsure = store.insert_outgoing(conv, "I can call you in a bit")?;
    store.claim_for_send(unsure)?;
    store.mark_unknown(unsure)?;
    let failed = store.insert_outgoing(conv, "Bring the charger please")?;
    store.claim_for_send(failed)?;
    store.mark_rejected(failed, "The provider rejected this number")?;

    let t = now - Duration::hours(26);
    for (peer, dir, ago, secs, result) in [
        (
            "+1 438 555 0101",
            CallDirection::Incoming,
            26,
            184,
            CallResult::Answered,
        ),
        (
            "+1 438 555 0102",
            CallDirection::Outgoing,
            5,
            0,
            CallResult::Missed,
        ),
    ] {
        let id = store.insert_call(
            DEFAULT_ACCOUNT,
            &own,
            &SmsPeer::Number(num(peer)),
            dir,
            t + Duration::hours(26 - ago),
        )?;
        store.finish_call(id, secs, result)?;
    }
    Ok(())
}
