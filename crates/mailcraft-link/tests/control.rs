#[path = "support/fake_mailcraft.rs"]
mod fake_mailcraft;

use std::path::PathBuf;
use std::time::Duration;

use fake_mailcraft::{Behavior, Fake, OnUnauthorized, Reply, fixture, key_text};
use mailcraft_link::{AppStatus, ControlClient, ControlError};
use serde_json::{Value, json};
use tokio::time::Instant;

/// The allowlist, written out again so a change to the real one fails here.
const ALLOWED: &[&str] = &[
    "auth.challenge",
    "auth",
    "app.status",
    "engine.commands",
    "folder.list",
    "mail.new",
    "compose.attach",
    "compose.popOut",
    "ui.focus",
    "app.quit",
];

fn client(fake: &Fake) -> ControlClient {
    ControlClient::new(fake.port, fake.settings())
}

/// The key is in no recorded line and in no `Debug` text of `err`.
fn assert_key_never_leaked(fake: &Fake, key: &str, err: &ControlError) {
    for line in fake.lines() {
        assert!(
            !line.contains(key),
            "a line sent to the listener held the key"
        );
    }
    assert!(!format!("{err:?}").contains(key));
    assert!(!err.to_string().contains(key));
}

fn files() -> Vec<PathBuf> {
    vec![PathBuf::from("/staging/probe.txt")]
}

#[tokio::test]
async fn challenge_match_then_auth_then_request() {
    let fake = Fake::start().await;
    assert_eq!(client(&fake).status().await.unwrap(), AppStatus::Open);
    assert_eq!(fake.methods(), ["auth.challenge", "auth", "app.status"]);
    let auth = &fake.requests("auth")[0];
    assert_eq!(auth["key"], fake.key());
}

async fn impostor(behavior: Behavior) {
    let fake = Fake::start_with(behavior).await;
    let key = fake.key();
    let err = client(&fake).status().await.unwrap_err();
    assert!(matches!(err, ControlError::Impostor), "{err:?}");
    assert_eq!(fake.methods(), ["auth.challenge"]);
    assert_eq!(fake.lines().len(), 1);
    assert_key_never_leaked(&fake, &key, &err);
}

#[tokio::test]
async fn wrong_proof_never_sends_key() {
    impostor(Behavior::WrongProof).await;
}

#[tokio::test]
async fn no_proof_never_sends_key() {
    impostor(Behavior::NoProof).await;
}

#[tokio::test]
async fn http_listener_never_sends_key() {
    impostor(Behavior::Http).await;
}

#[tokio::test]
async fn missing_key_file_is_not_running() {
    let fake = Fake::start().await;
    std::fs::remove_file(fake.key_file()).unwrap();
    let err = client(&fake).status().await.unwrap_err();
    assert!(matches!(err, ControlError::NotRunning), "{err:?}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(fake.connections(), 0);
    assert!(!client(&fake).key_present());
}

#[tokio::test]
async fn connection_refused_is_not_running() {
    let dir = tempfile::tempdir().unwrap();
    let port = {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.local_addr().unwrap().port()
    };
    std::fs::write(mailcraft_link::key_path(dir.path(), port), key_text(1)).unwrap();
    let client = ControlClient::new(port, dir.path());
    assert!(client.key_present());
    let err = client.status().await.unwrap_err();
    assert!(matches!(err, ControlError::NotRunning), "{err:?}");
}

#[tokio::test]
async fn unusable_key_files_are_unauthorized_without_connecting() {
    let fake = Fake::start().await;
    for content in [
        "".to_owned(),
        "abc".to_owned(),
        "z".repeat(64),
        format!("{}0", key_text(1)),
        "a".repeat(5000),
    ] {
        std::fs::write(fake.key_file(), &content).unwrap();
        let err = client(&fake).status().await.unwrap_err();
        assert!(matches!(err, ControlError::Unauthorized), "{err:?}");
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(fake.connections(), 0);
    // a trailing newline is tolerated
    std::fs::write(fake.key_file(), format!("{}\n", fake.key())).unwrap();
    assert_eq!(client(&fake).status().await.unwrap(), AppStatus::Open);
}

#[tokio::test]
async fn unauthorized_rereads_key_once_then_fails() {
    let fake = Fake::start().await;
    fake.set_accepted_key(&key_text(2), OnUnauthorized::HealFile);
    assert_eq!(client(&fake).status().await.unwrap(), AppStatus::Open);
    assert_eq!(fake.requests("auth").len(), 2);

    let fake = Fake::start().await;
    fake.set_accepted_key(&key_text(2), OnUnauthorized::Churn);
    let err = client(&fake).status().await.unwrap_err();
    assert!(matches!(err, ControlError::Unauthorized), "{err:?}");
    assert_eq!(fake.requests("auth").len(), 2, "one retry, no more");
    assert!(!fake.methods().contains(&"app.status".to_owned()));
}

#[tokio::test]
async fn still_opening_maps_to_still_opening() {
    let fake = Fake::start().await;
    fake.reply(
        "folder.list",
        vec![Reply::Error(
            fixture("still-opening.json")["other"]["error"]
                .as_str()
                .unwrap()
                .to_owned(),
        )],
    );
    let err = client(&fake).inbox_unread().await.unwrap_err();
    assert!(matches!(err, ControlError::StillOpening), "{err:?}");
    fake.reply(
        "app.status",
        vec![Reply::Result(
            fixture("still-opening.json")["status"]["result"].clone(),
        )],
    );
    assert_eq!(client(&fake).status().await.unwrap(), AppStatus::Opening);
}

#[tokio::test]
async fn wait_open_returns_after_opening_then_open() {
    let fake = Fake::start().await;
    let opening = fixture("still-opening.json")["status"]["result"].clone();
    fake.reply(
        "app.status",
        vec![
            Reply::Result(opening.clone()),
            Reply::Result(opening),
            Reply::Result(json!({"mailbox": "open", "opening": null})),
        ],
    );
    client(&fake)
        .wait_open(Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(fake.requests("app.status").len(), 3);
}

#[tokio::test]
async fn wait_open_times_out() {
    let fake = Fake::start().await;
    fake.reply(
        "app.status",
        vec![Reply::Result(
            fixture("still-opening.json")["status"]["result"].clone(),
        )],
    );
    let started = Instant::now();
    let err = client(&fake)
        .wait_open(Duration::from_millis(1200))
        .await
        .unwrap_err();
    assert!(matches!(err, ControlError::Timeout), "{err:?}");
    assert!(started.elapsed() >= Duration::from_millis(1200));
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(fake.requests("app.status").len() >= 2);
}

#[tokio::test]
async fn wait_open_waits_for_a_listener_that_is_not_up_yet() {
    let dir = tempfile::tempdir().unwrap();
    let port = {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.local_addr().unwrap().port()
    };
    let err = ControlClient::new(port, dir.path())
        .wait_open(Duration::from_millis(1200))
        .await
        .unwrap_err();
    assert!(matches!(err, ControlError::Timeout), "{err:?}");
}

#[tokio::test]
async fn wait_key_waits_for_64_hex_digits() {
    let fake = Fake::start().await;
    std::fs::write(fake.key_file(), "").unwrap();
    let c = client(&fake);
    let before = c.key_mark();
    assert!(!c.wait_key(&before, Duration::from_millis(300)).await);
    let path = fake.key_file();
    let key = fake.key();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        std::fs::write(path, key).unwrap();
    });
    assert!(c.wait_key(&before, Duration::from_secs(5)).await);
    assert_eq!(fake.connections(), 0, "wait_key never connects");
}

/// A key file left from before the start (MailCraft quit without removing it, or one that runs
/// without the channel took the start over) is not a new key: only a rewritten one counts.
#[tokio::test]
async fn wait_key_wants_a_key_written_after_the_mark() {
    let fake = Fake::start().await;
    let c = client(&fake);
    let before = c.key_mark();
    assert!(c.key_present());
    assert!(!c.wait_key(&before, Duration::from_millis(600)).await);
    // Written again with the same key: still the old key.
    std::fs::write(fake.key_file(), fake.key()).unwrap();
    assert!(!c.wait_key(&before, Duration::from_millis(300)).await);
    let path = fake.key_file();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        std::fs::write(path, key_text(42)).unwrap();
    });
    assert!(c.wait_key(&before, Duration::from_secs(5)).await);
    // A mark taken now knows the new key.
    assert!(!c.wait_key(&c.key_mark(), Duration::from_millis(300)).await);
    assert_eq!(fake.connections(), 0, "wait_key never connects");
}

#[tokio::test]
async fn capabilities_come_from_command_ids_and_params() {
    let fake = Fake::start().await;
    let caps = client(&fake).capabilities().await.unwrap();
    assert!(caps.compose && caps.attach_path && caps.pop_out && caps.unread);

    let mut list = fixture("engine-commands.json")["result"].clone();
    for command in list.as_array_mut().unwrap() {
        if command["id"] == "compose.attach" {
            command["params"] = json!("{\"name\": string, \"data\": base64}");
        }
        command["enabled"] = json!(false);
    }
    fake.reply("engine.commands", vec![Reply::Result(list)]);
    let caps = client(&fake).capabilities().await.unwrap();
    assert!(caps.compose && caps.pop_out && caps.unread);
    assert!(!caps.attach_path);

    fake.reply("engine.commands", vec![Reply::Result(json!([]))]);
    let caps = client(&fake).capabilities().await.unwrap();
    assert!(!(caps.compose || caps.attach_path || caps.pop_out || caps.unread));
}

#[tokio::test]
async fn compose_sends_new_attach_popout_focus_in_order_with_compose_id() {
    let fake = Fake::start().await;
    fake.reply(
        "mail.new",
        vec![Reply::Result(json!({"compose": 4, "composing": true}))],
    );
    let paths = vec![
        PathBuf::from("/staging/probe.txt"),
        PathBuf::from("/staging/second.txt"),
    ];
    let out = client(&fake)
        .compose_with_files("probe.txt", &paths)
        .await
        .unwrap();
    assert_eq!(out.compose_id, 4);
    assert_eq!(out.attached, ["probe.txt", "probe.txt"]);
    assert!(out.popped_out);
    assert_eq!(
        fake.methods(),
        [
            "auth.challenge",
            "auth",
            "mail.new",
            "compose.attach",
            "compose.attach",
            "compose.popOut",
            "ui.focus"
        ]
    );
    assert_eq!(
        fake.requests("mail.new")[0]["params"],
        json!({"subject": "probe.txt"})
    );
    let attach = fake.requests("compose.attach");
    assert_eq!(
        attach[0]["params"],
        json!({"compose": 4, "path": "/staging/probe.txt"})
    );
    assert_eq!(
        attach[1]["params"],
        json!({"compose": 4, "path": "/staging/second.txt"})
    );
    assert_eq!(
        fake.requests("compose.popOut")[0]["params"],
        json!({"compose": 4})
    );
    assert_eq!(fake.connections(), 1, "one connection for the whole flow");
}

#[tokio::test]
async fn attach_error_returns_attach_failed_with_compose_id() {
    let fake = Fake::start().await;
    fake.reply(
        "compose.attach",
        vec![Reply::Error(
            fixture("compose-attach.json")["tooLarge"]["error"]
                .as_str()
                .unwrap()
                .to_owned(),
        )],
    );
    let err = client(&fake)
        .compose_with_files("probe.txt", &files())
        .await
        .unwrap_err();
    match err {
        ControlError::AttachFailed {
            compose_id,
            message,
        } => {
            assert_eq!(compose_id, 1);
            assert!(message.contains("larger than 64 MB"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    assert!(!fake.methods().contains(&"compose.popOut".to_owned()));
}

#[tokio::test]
async fn dropped_connection_during_attach_carries_the_compose_id() {
    let fake = Fake::start().await;
    fake.reply(
        "mail.new",
        vec![Reply::Result(json!({"compose": 6, "composing": true}))],
    );
    fake.reply("compose.attach", vec![Reply::Close]);
    let key = fake.key();
    let err = client(&fake)
        .compose_with_files("probe.txt", &files())
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ControlError::AttachFailed { compose_id: 6, .. }),
        "{err:?}"
    );
    assert!(!format!("{err:?}").contains(&key) && !err.to_string().contains(&key));
}

#[tokio::test]
async fn popout_connection_error_still_succeeds_with_popped_out_false() {
    let fake = Fake::start().await;
    fake.reply("compose.popOut", vec![Reply::Close]);
    let out = client(&fake)
        .compose_with_files("probe.txt", &files())
        .await
        .unwrap();
    assert!(!out.popped_out);
    assert_eq!(out.attached, ["probe.txt"]);
}

#[tokio::test]
async fn popout_refused_still_succeeds_with_popped_out_false() {
    let fake = Fake::start().await;
    fake.reply("compose.popOut", vec![Reply::Error("no window".into())]);
    let out = client(&fake)
        .compose_with_files("probe.txt", &files())
        .await
        .unwrap();
    assert!(!out.popped_out);
    assert_eq!(out.compose_id, 1);
    assert_eq!(fake.methods().last().unwrap(), "ui.focus");
}

#[tokio::test]
async fn mail_new_refusal_carries_mailcrafts_text() {
    let fake = Fake::start().await;
    fake.reply(
        "mail.new",
        vec![Reply::Error("13 messages are open".into())],
    );
    let err = client(&fake)
        .compose_with_files("probe.txt", &files())
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ControlError::Refused(m) if m == "13 messages are open"),
        "{err:?}"
    );
    assert!(!fake.methods().contains(&"compose.attach".to_owned()));
}

#[tokio::test]
async fn unread_sums_own_inboxes_and_skips_shared() {
    let fake = Fake::start().await;
    assert_eq!(client(&fake).inbox_unread().await.unwrap(), 4);

    let mut list = fixture("folder-list.json")["result"].clone();
    let own = list["accounts"][0].clone();
    let mut second = own.clone();
    second["id"] = json!(2);
    second["sharedOf"] = Value::Null;
    second["folders"] = json!([
        {"id": 20, "name": "Inbox", "kind": "inbox", "favorite": false, "messages": 5,
         "unread": 3, "folders": [
            {"id": 21, "name": "Nested", "kind": "inbox", "favorite": false, "messages": 1,
             "unread": 2, "folders": []}
         ]},
        {"id": 22, "name": "Junk", "kind": "junk", "favorite": false, "messages": 9,
         "unread": 9, "folders": []}
    ]);
    let mut shared = own;
    shared["id"] = json!(3);
    shared["sharedOf"] = json!({"owner": "someone"});
    shared["folders"][0]["unread"] = json!(50);
    list["accounts"]
        .as_array_mut()
        .unwrap()
        .extend([second, shared]);
    fake.reply("folder.list", vec![Reply::Result(list)]);
    assert_eq!(client(&fake).inbox_unread().await.unwrap(), 4 + 3 + 2);
}

#[tokio::test]
async fn over_1mib_request_is_refused_before_writing() {
    let fake = Fake::start().await;
    let subject = "a".repeat(1_100_000);
    let err = client(&fake)
        .compose_with_files(&subject, &files())
        .await
        .unwrap_err();
    assert!(matches!(err, ControlError::LineTooLong), "{err:?}");
    assert!(!fake.methods().contains(&"mail.new".to_owned()));
    assert!(fake.lines().iter().all(|line| line.len() < 1024));
}

#[tokio::test]
async fn a_reply_of_a_few_mib_is_accepted_and_one_over_8_mib_is_not() {
    let fake = Fake::start().await;
    let mut commands = fixture("engine-commands.json")["result"].clone();
    for n in 0..20_000 {
        commands
            .as_array_mut()
            .unwrap()
            .push(json!({"id": format!("ui.pad{n}"), "params": "x".repeat(150), "enabled": false}));
    }
    assert!(serde_json::to_vec(&commands).unwrap().len() > 3_000_000);
    fake.reply("engine.commands", vec![Reply::Result(commands)]);
    assert!(client(&fake).capabilities().await.unwrap().compose);

    fake.reply("folder.list", vec![Reply::Raw(vec![b'x'; 9 * 1024 * 1024])]);
    let err = client(&fake).inbox_unread().await.unwrap_err();
    assert!(matches!(err, ControlError::LineTooLong), "{err:?}");
}

#[tokio::test]
async fn a_reply_that_is_not_json_is_a_protocol_error() {
    let fake = Fake::start().await;
    fake.reply("app.status", vec![Reply::Raw(b"nonsense".to_vec())]);
    let err = client(&fake).status().await.unwrap_err();
    assert!(matches!(err, ControlError::Protocol(_)), "{err:?}");
}

#[tokio::test]
async fn every_public_call_stays_inside_allowlist() {
    let fake = Fake::start().await;
    let c = client(&fake);
    c.status().await.unwrap();
    c.capabilities().await.unwrap();
    c.inbox_unread().await.unwrap();
    c.compose_with_files("probe.txt", &files()).await.unwrap();
    c.wait_open(Duration::from_secs(5)).await.unwrap();
    let methods = fake.methods();
    assert!(methods.len() > 12);
    for method in methods {
        assert!(ALLOWED.contains(&method.as_str()), "{method}");
    }
}

#[tokio::test]
async fn quit_asks_once_and_sends_nothing_else() {
    let fake = Fake::start().await;
    client(&fake).quit().await.unwrap();
    assert_eq!(fake.methods(), ["auth.challenge", "auth", "app.quit"]);
}

/// After a save that failed, MailCraft leaves without saving on the next request to quit. So a
/// request it may have taken counts as taken, and the caller has no reason to send another.
#[tokio::test]
async fn a_quit_that_mailcraft_does_not_answer_counts_as_taken() {
    let fake = Fake::start().await;
    fake.reply("app.quit", vec![Reply::Close]);
    client(&fake).quit().await.unwrap();
    assert_eq!(fake.requests("app.quit").len(), 1);
}

#[tokio::test]
async fn a_quit_that_mailcraft_refuses_or_never_gets_is_an_error() {
    let fake = Fake::start().await;
    fake.reply(
        "app.quit",
        vec![Reply::Error("the mailbox is still opening".into())],
    );
    let err = client(&fake).quit().await.unwrap_err();
    assert!(matches!(err, ControlError::StillOpening), "{err:?}");
    std::fs::remove_file(fake.key_file()).unwrap();
    let err = client(&fake).quit().await.unwrap_err();
    assert!(matches!(err, ControlError::NotRunning), "{err:?}");
}
