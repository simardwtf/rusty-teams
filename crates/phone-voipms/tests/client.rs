#[path = "support/stub.rs"]
mod stub;

use std::collections::BTreeSet;
use std::time::Duration;

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use phone_core::{
    CountryCode, Direction, FetchQuery, OutgoingSms, PhoneNumber, ProviderError, ProviderNumber,
    Secret, SendOutcome, SipProvider, SmsPeer, SmsProvider, Transport,
};
use phone_voipms::{GET_SMS_LIMIT, HttpMethod, MAX_WINDOW_DAYS, Timeouts, VoipMsClient};
use stub::{Recorded, Reply, Stub};
use url::Url;

const PW: &str = "pw-SECRET-4321";
const BOTH: [HttpMethod; 2] = [HttpMethod::Get, HttpMethod::Post];

const GET_IP: &str = include_str!("fixtures/get_ip.json");
const DIDS: &str = include_str!("fixtures/get_dids_info.json");
const SMS: &str = include_str!("fixtures/get_sms.json");
const NO_SMS: &str = include_str!("fixtures/no_sms.json");
const IP_NOT_ENABLED: &str = include_str!("fixtures/ip_not_enabled.json");
const SEND_OK: &str = include_str!("fixtures/send_sms_ok.json");
const SEND_TOOLONG: &str = include_str!("fixtures/send_sms_toolong.json");
const SERVERS: &str = include_str!("fixtures/get_servers_info.json");

fn client_with(url: Url, m: HttpMethod, total_ms: u64) -> VoipMsClient {
    VoipMsClient::new(
        url,
        "owner@example.com".into(),
        Secret::new(PW.into()),
        Timeouts {
            connect: Duration::from_millis(500),
            total: Duration::from_millis(total_ms),
        },
    )
    .with_http_method(m)
}

fn client(url: Url, m: HttpMethod) -> VoipMsClient {
    client_with(url, m, 5000)
}

fn num(s: &str) -> PhoneNumber {
    PhoneNumber::parse(s, CountryCode::NANP).unwrap()
}

fn day(s: &str) -> DateTime<Utc> {
    Utc.from_utc_datetime(
        &NaiveDate::parse_from_str(s, "%Y-%m-%d")
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap(),
    )
}

fn query(from: &str, to: &str) -> FetchQuery {
    FetchQuery {
        from: day(from),
        to: day(to),
        did: None,
    }
}

fn sms(body: &str) -> OutgoingSms {
    OutgoingSms {
        own: num("+14385550100"),
        peer: num("+14385550101"),
        body: body.into(),
    }
}

fn date_param(r: &Recorded, k: &str) -> NaiveDate {
    NaiveDate::parse_from_str(r.param(k).unwrap(), "%Y-%m-%d").unwrap()
}

fn no_secret(text: &str) {
    assert!(!text.contains(PW), "password leaked: {text}");
    assert!(!text.contains("api_password"), "param leaked: {text}");
    assert!(!text.contains("owner@example.com"), "user leaked: {text}");
}

#[tokio::test]
async fn status_map() {
    let cases: Vec<(&str, Reply, Result<usize, ProviderError>)> = vec![
        ("success", Reply::json(SMS), Ok(2)),
        ("no_sms", Reply::json(NO_SMS), Ok(0)),
        (
            "ip_not_enabled",
            Reply::json(IP_NOT_ENABLED),
            Err(ProviderError::NotAllowedIp {
                seen_ip: Some("192.0.2.10".into()),
            }),
        ),
        (
            "invalid_credentials",
            Reply::status("invalid_credentials"),
            Err(ProviderError::BadCredentials),
        ),
        (
            "missing_credentials",
            Reply::status("missing_credentials"),
            Err(ProviderError::BadCredentials),
        ),
        (
            "api_not_enabled",
            Reply::status("api_not_enabled"),
            Err(ProviderError::BadCredentials),
        ),
        (
            "limit_reached",
            Reply::status("limit_reached"),
            Err(ProviderError::RateLimited),
        ),
        (
            "http 429",
            Reply::Http(429, "slow down".into()),
            Err(ProviderError::RateLimited),
        ),
        (
            "method_maintenance",
            Reply::status("method_maintenance"),
            Err(ProviderError::Unavailable),
        ),
        (
            "provider_outofservice",
            Reply::status("provider_outofservice"),
            Err(ProviderError::Unavailable),
        ),
        (
            "unavailable_info",
            Reply::status("unavailable_info"),
            Err(ProviderError::Unavailable),
        ),
        (
            "tls_error",
            Reply::status("tls_error"),
            Err(ProviderError::Unavailable),
        ),
        (
            "http 503",
            Reply::Http(503, "{}".into()),
            Err(ProviderError::Unavailable),
        ),
        (
            "http 403 challenge",
            Reply::Http(403, "<html>Just a moment".into()),
            Err(ProviderError::Unavailable),
        ),
        (
            "unknown",
            Reply::status("x"),
            Err(ProviderError::Rejected("x".into())),
        ),
        (
            "non-json",
            Reply::Json("<html>oops</html>".into()),
            Err(ProviderError::Malformed),
        ),
        (
            "no status",
            Reply::Json("{}".into()),
            Err(ProviderError::Malformed),
        ),
        (
            "sms not a list",
            Reply::Json(r#"{"status":"success","sms":5}"#.into()),
            Err(ProviderError::Malformed),
        ),
    ];
    for m in BOTH {
        for (name, reply, want) in &cases {
            let stub = Stub::scripted(vec![
                ("getSMS", stub_clone(reply)),
                ("getIP", Reply::json(GET_IP)),
            ])
            .await;
            let got = client(stub.url.clone(), m)
                .fetch_sms(query("2026-12-17", "2026-12-17"))
                .await
                .map(|v| v.len());
            assert_eq!(&got, want, "{name} via {m:?}");
        }
    }
}

fn stub_clone(r: &Reply) -> Reply {
    match r {
        Reply::Json(b) => Reply::Json(b.clone()),
        Reply::Http(s, b) => Reply::Http(*s, b.clone()),
        Reply::Stall => Reply::Stall,
        Reply::Hangup => Reply::Hangup,
    }
}

#[tokio::test]
async fn ip_not_enabled_without_followup_ip_has_no_seen_ip() {
    let stub = Stub::scripted(vec![("getSMS", Reply::json(IP_NOT_ENABLED))]).await;
    let got = client(stub.url.clone(), HttpMethod::Get)
        .fetch_sms(query("2026-12-17", "2026-12-17"))
        .await;
    assert_eq!(got, Err(ProviderError::NotAllowedIp { seen_ip: None }));
    assert!(stub.recorded().iter().any(|r| r.voipms_method() == "getIP"));
}

#[tokio::test]
async fn connect_refused_is_unavailable() {
    for m in BOTH {
        let c = client(stub::dead_url().await, m);
        assert_eq!(
            c.fetch_sms(query("2026-12-17", "2026-12-17")).await,
            Err(ProviderError::Unavailable)
        );
        assert_eq!(c.get_ip().await, Err(ProviderError::Unavailable));
    }
}

#[tokio::test]
async fn get_ip_and_servers() {
    for m in BOTH {
        let stub = Stub::scripted(vec![
            ("getIP", Reply::json(GET_IP)),
            ("getServersInfo", Reply::json(SERVERS)),
        ])
        .await;
        let c = client(stub.url.clone(), m);
        assert_eq!(c.get_ip().await.unwrap(), "192.0.2.10");
        let servers = c.servers().await.unwrap();
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].hostname, "montreal1.voip.ms");
        assert_eq!(servers[1].pop, "2");
    }
}

#[tokio::test]
async fn transports_put_credentials_where_expected() {
    let stub = Stub::scripted(vec![("getIP", Reply::json(GET_IP))]).await;
    client(stub.url.clone(), HttpMethod::Get)
        .get_ip()
        .await
        .unwrap();
    client(stub.url.clone(), HttpMethod::Post)
        .get_ip()
        .await
        .unwrap();
    let r = stub.recorded();
    assert_eq!(r[0].verb, "GET");
    assert!(r[0].query.contains("api_password="));
    assert!(r[0].body.is_empty());
    assert_eq!(r[1].verb, "POST");
    assert!(r[1].query.is_empty());
    assert!(r[1].body.contains("api_password="));
    for rec in &r {
        assert_eq!(rec.param("api_username"), Some("owner@example.com"));
        assert_eq!(rec.param("api_password"), Some(PW));
        assert_eq!(rec.param("method"), Some("getIP"));
    }
}

#[tokio::test]
async fn send_outcomes() {
    for m in BOTH {
        let stub = Stub::scripted(vec![("sendSMS", Reply::json(SEND_OK))]).await;
        let out = client(stub.url.clone(), m)
            .send_sms(&sms("héllo & more=1"))
            .await;
        assert_eq!(
            out,
            Ok(SendOutcome::Sent {
                provider_id: "1003".into()
            })
        );
        let r = &stub.recorded()[0];
        assert_eq!(r.param("did"), Some("4385550100"));
        assert_eq!(r.param("dst"), Some("4385550101"));
        assert_eq!(r.param("message"), Some("héllo & more=1"));
    }
}

#[tokio::test]
async fn send_rejections_carry_a_reason() {
    for m in BOTH {
        for status in [
            "sms_toolong",
            "sms_failed",
            "invalid_did",
            "invalid_dst",
            "non_sufficient_funds",
            "something_new",
        ] {
            let stub = Stub::scripted(vec![("sendSMS", Reply::status(status))]).await;
            let out = client(stub.url.clone(), m).send_sms(&sms("hi")).await;
            match out {
                Ok(SendOutcome::Rejected { reason }) => assert!(!reason.is_empty(), "{status}"),
                other => panic!("{status}: {other:?}"),
            }
        }
        let stub = Stub::scripted(vec![("sendSMS", Reply::json(SEND_TOOLONG))]).await;
        let out = client(stub.url.clone(), m).send_sms(&sms("hi")).await;
        let Ok(SendOutcome::Rejected { reason }) = out else {
            panic!()
        };
        assert!(reason.contains("160"), "{reason}");
    }
}

#[tokio::test]
async fn send_non_success_classes_are_errors() {
    for m in BOTH {
        for (reply, want) in [
            (Reply::status("limit_reached"), ProviderError::RateLimited),
            (Reply::Http(429, String::new()), ProviderError::RateLimited),
            (
                Reply::status("invalid_credentials"),
                ProviderError::BadCredentials,
            ),
            (
                Reply::status("method_maintenance"),
                ProviderError::Unavailable,
            ),
        ] {
            let stub = Stub::scripted(vec![("sendSMS", reply)]).await;
            assert_eq!(
                client(stub.url.clone(), m).send_sms(&sms("hi")).await,
                Err(want)
            );
        }
    }
}

#[tokio::test]
async fn send_international_destination_goes_out_as_digits() {
    let stub = Stub::scripted(vec![("sendSMS", Reply::json(SEND_OK))]).await;
    let mut s = sms("hi");
    s.peer = num("+442071234567");
    client(stub.url.clone(), HttpMethod::Get)
        .send_sms(&s)
        .await
        .unwrap();
    assert_eq!(stub.recorded()[0].param("dst"), Some("442071234567"));
}

#[tokio::test]
async fn send_timeout_after_body_written_is_unknown() {
    for m in BOTH {
        let stub = Stub::scripted(vec![("sendSMS", Reply::Stall)]).await;
        let out = client_with(stub.url.clone(), m, 300)
            .send_sms(&sms("hi"))
            .await;
        assert_eq!(out, Ok(SendOutcome::Unknown), "{m:?}");
        assert_eq!(
            stub.recorded().len(),
            1,
            "request must have reached the stub"
        );
    }
}

#[tokio::test]
async fn send_broken_connection_after_request_is_unknown() {
    for m in BOTH {
        let stub = Stub::scripted(vec![("sendSMS", Reply::Hangup)]).await;
        let out = client(stub.url.clone(), m).send_sms(&sms("hi")).await;
        assert_eq!(out, Ok(SendOutcome::Unknown), "{m:?}");
    }
}

#[tokio::test]
async fn connect_failure_before_send_is_unavailable_not_unknown() {
    for m in BOTH {
        let out = client(stub::dead_url().await, m).send_sms(&sms("hi")).await;
        assert_eq!(out, Err(ProviderError::Unavailable), "{m:?}");
    }
}

#[tokio::test]
async fn fetch_timeout_is_unavailable() {
    let stub = Stub::scripted(vec![("getSMS", Reply::Stall)]).await;
    let got = client_with(stub.url.clone(), HttpMethod::Get, 300)
        .fetch_sms(query("2026-12-17", "2026-12-17"))
        .await;
    assert_eq!(got, Err(ProviderError::Unavailable));
}

#[tokio::test]
async fn fetch_splits_ranges_over_92_days() {
    for m in BOTH {
        let stub = Stub::scripted(vec![("getSMS", Reply::json(NO_SMS))]).await;
        let got = client(stub.url.clone(), m)
            .fetch_sms(query("2026-01-01", "2026-07-19")) // 200 days
            .await
            .unwrap();
        assert!(got.is_empty());
        let r = stub.recorded();
        assert_eq!(r.len(), 3);
        let mut next = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        for rec in &r {
            let (f, t) = (date_param(rec, "from"), date_param(rec, "to"));
            assert_eq!(f, next, "windows are contiguous");
            assert!((t - f).num_days() < MAX_WINDOW_DAYS, "{f}..{t}");
            next = t.succ_opt().unwrap();
        }
        assert_eq!(next, NaiveDate::from_ymd_opt(2026, 7, 20).unwrap());
    }
}

#[tokio::test]
async fn fetch_always_sends_explicit_timezone_limit_and_did() {
    let stub = Stub::scripted(vec![("getSMS", Reply::json(NO_SMS))]).await;
    let mut q = query("2026-12-16", "2026-12-17");
    q.did = Some(num("+14385550100"));
    client(stub.url.clone(), HttpMethod::Get)
        .fetch_sms(q)
        .await
        .unwrap();
    let r = &stub.recorded()[0];
    assert_eq!(r.param("timezone"), Some("0"));
    assert_eq!(r.param("limit"), Some("1000"));
    assert_eq!(r.param("did"), Some("4385550100"));
    assert_eq!(r.param("from"), Some("2026-12-16"));
    assert_eq!(r.param("to"), Some("2026-12-17"));
}

#[tokio::test]
async fn fetch_inverted_range_is_empty_without_a_request() {
    let stub = Stub::scripted(vec![("getSMS", Reply::json(NO_SMS))]).await;
    let got = client(stub.url.clone(), HttpMethod::Get)
        .fetch_sms(query("2026-12-18", "2026-12-17"))
        .await
        .unwrap();
    assert!(got.is_empty());
    assert!(stub.recorded().is_empty());
}

fn rows(n: usize, id_prefix: &str) -> String {
    let items: Vec<String> = (0..n)
        .map(|i| {
            format!(
                r#"{{"id":"{id_prefix}{i}","date":"2026-03-01 00:00:00","type":"1","did":"4385550100","contact":"4385550101","message":"m"}}"#
            )
        })
        .collect();
    format!(r#"{{"status":"success","sms":[{}]}}"#, items.join(","))
}

#[tokio::test]
async fn full_window_is_bisected_so_nothing_is_dropped() {
    let stub = Stub::start(|r| {
        let (f, t) = (date_param(r, "from"), date_param(r, "to"));
        if (t - f).num_days() + 1 > 2 {
            Reply::Json(rows(GET_SMS_LIMIT, "full"))
        } else {
            Reply::Json(rows(1, &format!("leaf-{f}-{t}-")))
        }
    })
    .await;
    let got = client(stub.url.clone(), HttpMethod::Get)
        .fetch_sms(query("2026-03-01", "2026-03-10"))
        .await
        .unwrap();
    let r = stub.recorded();
    let mut covered = BTreeSet::new();
    let mut leaves = 0;
    for rec in &r {
        let (f, t) = (date_param(rec, "from"), date_param(rec, "to"));
        if (t - f).num_days() < 2 {
            leaves += 1;
            let mut d = f;
            while d <= t {
                assert!(covered.insert(d), "{d} fetched twice");
                d = d.succ_opt().unwrap();
            }
        }
    }
    assert_eq!(covered.len(), 10);
    assert_eq!(got.len(), leaves);
    assert!(got.iter().all(|s| s.provider_id.starts_with("leaf-")));
}

#[tokio::test]
async fn full_single_day_is_split_by_direction() {
    let stub = Stub::start(|r| match r.param("type") {
        Some("1") => Reply::Json(rows(3, "in")),
        Some("0") => Reply::Json(rows(2, "out")),
        _ => Reply::Json(rows(GET_SMS_LIMIT, "full")),
    })
    .await;
    let got = client(stub.url.clone(), HttpMethod::Get)
        .fetch_sms(query("2026-03-01", "2026-03-01"))
        .await
        .unwrap();
    assert_eq!(got.len(), 5);
}

#[tokio::test]
async fn full_single_day_per_direction_fails_instead_of_truncating() {
    let stub = Stub::start(|_| Reply::Json(rows(GET_SMS_LIMIT, "full"))).await;
    let got = client(stub.url.clone(), HttpMethod::Get)
        .fetch_sms(query("2026-03-01", "2026-03-01"))
        .await;
    assert!(matches!(got, Err(ProviderError::Rejected(_))), "{got:?}");
}

#[tokio::test]
async fn dates_use_the_recorded_time_zone() {
    for m in BOTH {
        let stub = Stub::scripted(vec![("getSMS", Reply::json(SMS))]).await;
        let got = client(stub.url.clone(), m)
            .fetch_sms(query("2026-12-17", "2026-12-17"))
            .await
            .unwrap();
        assert_eq!(stub.recorded()[0].param("timezone"), Some("0"));
        assert_eq!(
            got[0].at,
            Utc.with_ymd_and_hms(2026, 12, 17, 9, 30, 0).unwrap()
        );
        assert_eq!(
            got[1].at,
            Utc.with_ymd_and_hms(2026, 12, 17, 9, 31, 10).unwrap()
        );
        assert_eq!(got[0].direction, Direction::Incoming);
        assert_eq!(got[1].direction, Direction::Outgoing);
        assert_eq!(got[0].provider_id, "1001");
        assert_eq!(got[1].provider_id, "1002"); // numeric id
        assert_eq!(got[1].body, "on my way");
    }
}

#[tokio::test]
async fn numbers_round_trip_between_e164_and_wire_format() {
    let intl = r#"{"status":"success","sms":[
        {"id":"7","date":"2026-12-17 10:00:00","type":"1","did":"4385550100","contact":"442071234567","message":"x"}]}"#;
    let stub = Stub::scripted(vec![
        ("getSMS", Reply::json(intl)),
        ("getDIDsInfo", Reply::json(DIDS)),
        ("sendSMS", Reply::json(SEND_OK)),
    ])
    .await;
    let c = client(stub.url.clone(), HttpMethod::Get);
    let got = c
        .fetch_sms(query("2026-12-17", "2026-12-17"))
        .await
        .unwrap();
    assert_eq!(got[0].own, num("+14385550100"));
    assert_eq!(got[0].peer.key(), "+442071234567");
    let numbers = c.list_numbers().await.unwrap();
    assert_eq!(numbers[0].e164, num("+14385550100"));
    assert_eq!(numbers[0].provider_ref, "4385550100");
    // And back out: the peer parsed from the wire is sent as the same digits.
    let mut s = sms("hi");
    let SmsPeer::Number(p) = got[0].peer.clone() else {
        panic!()
    };
    s.peer = p;
    c.send_sms(&s).await.unwrap();
    let sent = stub
        .recorded()
        .into_iter()
        .find(|r| r.voipms_method() == "sendSMS")
        .unwrap();
    assert_eq!(sent.param("dst"), Some("442071234567"));
}

#[tokio::test]
async fn list_numbers_reads_sms_flag_and_sip_username() {
    let stub = Stub::scripted(vec![("getDIDsInfo", Reply::json(DIDS))]).await;
    let n = client(stub.url.clone(), HttpMethod::Get)
        .list_numbers()
        .await
        .unwrap();
    assert_eq!(n.len(), 2);
    assert!(n[0].sms_enabled);
    assert_eq!(n[0].sip_username.as_deref(), Some("100000_example"));
    assert!(!n[1].sms_enabled);
    assert_eq!(n[1].sip_username, None);
}

#[tokio::test]
async fn list_numbers_none_is_empty() {
    let stub = Stub::scripted(vec![("getDIDsInfo", Reply::status("no_did"))]).await;
    let n = client(stub.url.clone(), HttpMethod::Get)
        .list_numbers()
        .await
        .unwrap();
    assert!(n.is_empty());
}

#[tokio::test]
async fn check_access_reports_seen_ip_and_allowlist_failure() {
    let stub = Stub::scripted(vec![
        ("getDIDsInfo", Reply::json(DIDS)),
        ("getIP", Reply::json(GET_IP)),
    ])
    .await;
    let rep = client(stub.url.clone(), HttpMethod::Get)
        .check_access()
        .await
        .unwrap();
    assert_eq!(rep.seen_ip.as_deref(), Some("192.0.2.10"));

    let stub = Stub::scripted(vec![
        ("getDIDsInfo", Reply::json(IP_NOT_ENABLED)),
        ("getIP", Reply::json(GET_IP)),
    ])
    .await;
    let err = client(stub.url.clone(), HttpMethod::Get)
        .check_access()
        .await
        .unwrap_err();
    assert_eq!(
        err,
        ProviderError::NotAllowedIp {
            seen_ip: Some("192.0.2.10".into())
        }
    );
}

fn provider_number(sip: Option<&str>) -> ProviderNumber {
    ProviderNumber {
        e164: num("+14385550100"),
        provider_ref: "4385550100".into(),
        sms_enabled: true,
        sip_username: sip.map(str::to_owned),
    }
}

#[tokio::test]
async fn sip_settings_use_tls_srtp_and_the_configured_server() {
    let c =
        client(stub::dead_url().await, HttpMethod::Get).with_sip_server("montreal1.voip.ms".into());
    let reg = c
        .sip_settings(&provider_number(Some("100000_example")))
        .await
        .unwrap();
    assert_eq!(reg.host, "montreal1.voip.ms");
    assert_eq!(reg.port, 5061);
    assert_eq!(reg.transport, Transport::Tls);
    assert!(reg.srtp_mandatory);
    assert_eq!(reg.username, "100000_example");

    assert!(matches!(
        c.sip_settings(&provider_number(None)).await,
        Err(ProviderError::Rejected(_))
    ));
    let no_server = client(stub::dead_url().await, HttpMethod::Get);
    assert!(matches!(
        no_server.sip_settings(&provider_number(Some("x"))).await,
        Err(ProviderError::Rejected(_))
    ));
}

#[tokio::test]
async fn password_never_in_error_text_or_debug() {
    let echo = format!("echo_{PW}");
    let replies = vec![
        Reply::Json(format!(r#"{{"status":"{echo}"}}"#)),
        Reply::Json(format!("not json {PW}")),
        Reply::Http(500, PW.to_string()),
        Reply::Http(429, PW.to_string()),
        Reply::status("invalid_credentials"),
        Reply::status("ip_not_enabled"),
        Reply::Stall,
        Reply::Hangup,
    ];
    for m in BOTH {
        no_secret(&format!("{:?}", client(stub::dead_url().await, m)));
        for reply in &replies {
            let stub = Stub::scripted(vec![
                ("getSMS", stub_clone(reply)),
                ("sendSMS", stub_clone(reply)),
                ("getIP", stub_clone(reply)),
            ])
            .await;
            let c = client_with(stub.url.clone(), m, 300);
            let f = c.fetch_sms(query("2026-12-17", "2026-12-17")).await;
            let s = c.send_sms(&sms("hi")).await;
            let i = c.get_ip().await;
            no_secret(&format!("{f:?} {s:?} {i:?}"));
            if let Err(e) = f {
                no_secret(&e.to_string());
            }
            if let Err(e) = i {
                no_secret(&e.to_string());
            }
        }
        // Connection-level errors (reqwest errors embed the URL).
        let c = client(stub::dead_url().await, m);
        let e = c
            .fetch_sms(query("2026-12-17", "2026-12-17"))
            .await
            .unwrap_err();
        no_secret(&format!("{e:?} {e}"));
        let e = c.send_sms(&sms("hi")).await.unwrap_err();
        no_secret(&format!("{e:?} {e}"));
    }
}

#[tokio::test]
async fn send_unclear_answers_are_unknown_after_exactly_one_request() {
    for m in BOTH {
        for reply in [
            Reply::Http(500, String::new()),
            Reply::Http(502, "<html>bad gateway</html>".into()),
            Reply::Http(504, String::new()),
            Reply::Http(302, String::new()),
            Reply::Http(403, "<html>Just a moment</html>".into()),
            Reply::Json("<html>oops</html>".into()),
            Reply::Json("{}".into()),
            Reply::Json("x".repeat(5 * 1024 * 1024)),
        ] {
            let stub = Stub::scripted(vec![("sendSMS", reply)]).await;
            let out = client(stub.url.clone(), m).send_sms(&sms("hi")).await;
            assert_eq!(out, Ok(SendOutcome::Unknown), "{m:?}");
            assert_eq!(stub.recorded().len(), 1);
        }
    }
}

#[tokio::test]
async fn oversized_read_answer_is_malformed() {
    let stub = Stub::scripted(vec![("getSMS", Reply::Json("x".repeat(5 * 1024 * 1024)))]).await;
    let got = client(stub.url.clone(), HttpMethod::Get)
        .fetch_sms(query("2026-12-17", "2026-12-17"))
        .await;
    assert_eq!(got, Err(ProviderError::Malformed));
}

#[tokio::test]
async fn short_code_and_alphanumeric_contacts_are_returned() {
    let body = r#"{"status":"success","sms":[
        {"id":"1","date":"2026-12-17 10:00:00","type":"1","did":"4385550100","contact":"12345","message":"code"},
        {"id":"2","date":"2026-12-17 10:01:00","type":"1","did":"4385550100","contact":"BELLALERTS","message":"alert"},
        {"id":"3","date":"2026-12-17 10:02:00","type":"1","did":"4385550100","contact":"AB-CD +!ef","message":"odd"}]}"#;
    let stub = Stub::scripted(vec![("getSMS", Reply::json(body))]).await;
    let got = client(stub.url.clone(), HttpMethod::Get)
        .fetch_sms(query("2026-12-17", "2026-12-17"))
        .await
        .unwrap();
    let keys: Vec<&str> = got.iter().map(|s| s.peer.key()).collect();
    assert_eq!(keys, ["12345", "BELLALERTS", "ABCDef"]);
}

#[tokio::test]
async fn unusable_contact_fails_the_response() {
    for contact in ["", "  ", "+-!"] {
        let body = format!(
            r#"{{"status":"success","sms":[{{"id":"1","date":"2026-12-17 10:00:00","type":"1","did":"4385550100","contact":"{contact}","message":"x"}}]}}"#
        );
        let stub = Stub::scripted(vec![("getSMS", Reply::Json(body))]).await;
        let got = client(stub.url.clone(), HttpMethod::Get)
            .fetch_sms(query("2026-12-17", "2026-12-17"))
            .await;
        assert_eq!(got, Err(ProviderError::Malformed), "{contact:?}");
    }
}

#[tokio::test]
async fn long_status_ending_in_the_password_is_scrubbed_before_truncation() {
    let status = format!("{}{PW}", "a".repeat(70));
    let stub = Stub::scripted(vec![("getSMS", Reply::status(&status))]).await;
    let got = client(stub.url.clone(), HttpMethod::Get)
        .fetch_sms(query("2026-12-17", "2026-12-17"))
        .await
        .unwrap_err();
    let text = format!("{got:?}");
    assert!(!text.contains("SECRET") && !text.contains("pw-"), "{text}");
}

#[tokio::test]
async fn toolong_reason_uses_the_shared_limit() {
    let stub = Stub::scripted(vec![("sendSMS", Reply::json(SEND_TOOLONG))]).await;
    let out = client(stub.url.clone(), HttpMethod::Get)
        .send_sms(&sms("hi"))
        .await;
    let Ok(SendOutcome::Rejected { reason }) = out else {
        panic!()
    };
    assert!(reason.contains(&phone_core::SMS_MAX_CHARS.to_string()));
}

#[tokio::test]
async fn sub_accounts_are_read_and_the_password_is_dropped() {
    let body = r#"{"status":"success","accounts":[
        {"account":"100000_demo","description":"Desk","sip_traffic":"1","password":"do-not-keep"},
        {"account":"100000_old","description":"Old","sip_traffic":0},
        {"account":"100000_none","description":"No flag"}]}"#;
    let stub = Stub::scripted(vec![("getSubAccounts", Reply::json(body))]).await;
    let accounts = client(stub.url.clone(), HttpMethod::Get)
        .sip_accounts()
        .await
        .unwrap();
    assert_eq!(accounts.len(), 3);
    assert_eq!(accounts[0].username, "100000_demo");
    assert_eq!(accounts[0].description, "Desk");
    assert_eq!(accounts[0].encrypted, Some(true));
    assert_eq!(accounts[1].encrypted, Some(false));
    assert_eq!(accounts[2].encrypted, None);
    assert!(!format!("{accounts:?}").contains("do-not-keep"));
}

#[tokio::test]
async fn no_subaccount_is_an_empty_list() {
    let stub = Stub::scripted(vec![("getSubAccounts", Reply::status("no_subaccount"))]).await;
    let accounts = client(stub.url.clone(), HttpMethod::Get)
        .sip_accounts()
        .await
        .unwrap();
    assert!(accounts.is_empty());
}

#[tokio::test]
async fn number_routes_carry_the_point_of_presence() {
    let body = r#"{"status":"success","dids":[
        {"did":"4385550100","pop":"5","routing":"account:100000_demo"},
        {"did":"4385550101","pop":6,"routing":"grp:12345"}]}"#;
    let stub = Stub::scripted(vec![("getDIDsInfo", Reply::json(body))]).await;
    let routes = client(stub.url.clone(), HttpMethod::Get)
        .number_routes()
        .await
        .unwrap();
    assert_eq!(routes.len(), 2);
    assert_eq!(routes[0].e164, num("+14385550100"));
    assert_eq!(routes[0].pop, "5");
    assert_eq!(routes[0].sip_username.as_deref(), Some("100000_demo"));
    assert_eq!(routes[1].pop, "6");
    assert_eq!(routes[1].sip_username, None);
}

#[tokio::test]
async fn unreadable_sub_account_rows_are_skipped_and_names_are_trimmed() {
    let body = r#"{"status":"success","accounts":[
        "junk",
        {"account":"   ","description":"blank"},
        {"description":"missing"},
        {"account":" 100000_demo ","description":"Desk"}]}"#;
    let stub = Stub::scripted(vec![("getSubAccounts", Reply::json(body))]).await;
    let accounts = client(stub.url.clone(), HttpMethod::Get)
        .sip_accounts()
        .await
        .unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].username, "100000_demo");
}

#[tokio::test]
async fn all_rows_unreadable_is_malformed() {
    let stub = Stub::scripted(vec![
        (
            "getSubAccounts",
            Reply::json(r#"{"status":"success","accounts":[1,{"account":""}]}"#),
        ),
        (
            "getDIDsInfo",
            Reply::json(r#"{"status":"success","dids":[{"did":"x"},"junk"]}"#),
        ),
    ])
    .await;
    let c = client(stub.url.clone(), HttpMethod::Get);
    assert_eq!(c.sip_accounts().await, Err(ProviderError::Malformed));
    assert_eq!(c.number_routes().await, Err(ProviderError::Malformed));
}

#[tokio::test]
async fn unreadable_route_rows_are_skipped() {
    let body = r#"{"status":"success","dids":[
        {"did":"not a number","pop":"1"}, 7,
        {"did":"4385550100","pop":"5","routing":"account:100000_demo"}]}"#;
    let stub = Stub::scripted(vec![("getDIDsInfo", Reply::json(body))]).await;
    let routes = client(stub.url.clone(), HttpMethod::Get)
        .number_routes()
        .await
        .unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].pop, "5");
}
