use files::{
    Capability, DriveBody, Limit, Outcome, ProbeError, ProbeReport, StopReason, StubGraph,
    TokenClaims, Verdict, claims_from_jwt, render_json, render_markdown, run_read, run_scratch,
    verdict,
};
use session::Method;

fn jwt(payload: &str) -> String {
    use base64::Engine;
    let encode = |text: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text);
    format!(
        "{}.{}.sig-marker-xyz",
        encode(r#"{"alg":"none"}"#),
        encode(payload)
    )
}

fn claims(scopes: &[&str]) -> TokenClaims {
    TokenClaims {
        scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
        audience: "https://graph.microsoft.com".into(),
        app_id: None,
    }
}

fn writer() -> TokenClaims {
    claims(&["Files.ReadWrite.All", "Sites.Read.All"])
}

fn find(results: &[(Capability, Outcome)], capability: Capability) -> &Outcome {
    &results
        .iter()
        .rev()
        .find(|(c, _)| *c == capability)
        .unwrap_or_else(|| panic!("no row for {capability:?}"))
        .1
}

fn populated() -> StubGraph {
    let stub = StubGraph::new();
    stub.add_drive("lib-MARK", "Library MARK");
    stub.add_site("site-MARK", "Site MARK", true, &["lib-MARK"]);
    stub.add_item("drive-me", "item-MARK", "Name MARK.txt", b"hello");
    stub
}

const ALL: [Capability; 20] = [
    Capability::OneDrive,
    Capability::OneDriveList,
    Capability::FollowedSites,
    Capability::SiteSearch,
    Capability::SiteDrives,
    Capability::LibraryList,
    Capability::DriveSearch,
    Capability::SearchQuery,
    Capability::Recent,
    Capability::SharedWithMe,
    Capability::Versions,
    Capability::Delta,
    Capability::UploadSession,
    Capability::ReplaceIfMatch,
    Capability::StaleIfMatchRefused,
    Capability::RenameIfMatch,
    Capability::Checkout,
    Capability::DiscardCheckout,
    Capability::Checkin,
    Capability::CreateLink,
];

fn all_ok() -> Vec<(Capability, Outcome)> {
    ALL.iter().map(|c| (*c, Outcome::Ok)).collect()
}

fn with(
    mut results: Vec<(Capability, Outcome)>,
    capability: Capability,
    outcome: Outcome,
) -> Vec<(Capability, Outcome)> {
    for row in &mut results {
        if row.0 == capability {
            row.1 = outcome.clone();
        }
    }
    results
}

fn denied() -> Outcome {
    Outcome::Denied {
        status: 403,
        code: Some("accessDenied".into()),
    }
}

#[test]
fn claims_read_scp_aud_and_app_id() {
    let token = jwt(
        r#"{"scp":"Files.ReadWrite.All Sites.Read.All","aud":"https://graph.microsoft.com","appid":"app-1"}"#,
    );
    let parsed = claims_from_jwt(&token).unwrap();
    assert_eq!(parsed.scopes, ["Files.ReadWrite.All", "Sites.Read.All"]);
    assert_eq!(parsed.audience, "https://graph.microsoft.com");
    assert_eq!(parsed.app_id.as_deref(), Some("app-1"));
    let without_scp = claims_from_jwt(&jwt(r#"{"aud":"x"}"#)).unwrap();
    assert!(without_scp.scopes.is_empty() && without_scp.app_id.is_none());
}

#[test]
fn malformed_or_unsigned_token_is_an_error_without_the_token_text() {
    let good = jwt(r#"{"scp":"A"}"#);
    let segments: Vec<&str> = good.split('.').collect();
    let cases = [
        "secret-token-text".to_owned(),
        format!("{}.!!!notbase64!!!.{}", segments[0], segments[2]),
        format!("{}.{}.{}", segments[0], "bm90IGpzb24", segments[2]),
        String::new(),
    ];
    for token in cases {
        let error = claims_from_jwt(&token).unwrap_err();
        assert!(matches!(error, ProbeError::MalformedToken));
        let shown = format!("{error} {error:?}");
        for part in token.split('.').filter(|p| p.len() > 3) {
            assert!(!shown.contains(part), "error leaks {part}");
        }
    }
    // Unsigned (empty signature) is fine: only the payload is read.
    let unsigned = format!("{}.{}.", segments[0], segments[1]);
    assert_eq!(claims_from_jwt(&unsigned).unwrap().scopes, ["A"]);
}

#[tokio::test]
async fn read_probe_marks_denied_sites_as_denied() {
    let stub = populated();
    stub.fail_next("/sites?search=*", 403, Some("accessDenied"));
    let results = run_read(&stub).await;
    assert_eq!(*find(&results, Capability::SiteSearch), denied());
    assert_eq!(*find(&results, Capability::OneDriveList), Outcome::Ok);
    assert_eq!(*find(&results, Capability::FollowedSites), Outcome::Ok);
    assert_eq!(*find(&results, Capability::Versions), Outcome::Ok);
}

#[tokio::test]
async fn read_probe_sends_only_gets_and_the_search_query_post() {
    let stub = populated();
    run_read(&stub).await;
    let requests = stub.requests();
    assert!(requests.len() >= 10);
    for request in &requests {
        match request.method {
            Method::Get => {}
            Method::Post => assert!(request.url.ends_with("/search/query"), "{}", request.url),
            other => panic!("unexpected {other:?} {}", request.url),
        }
        assert!(matches!(request.body, DriveBody::None | DriveBody::Json(_)));
    }
    assert_eq!(
        requests.iter().filter(|r| r.method == Method::Post).count(),
        1
    );
}

#[tokio::test]
async fn scratch_probe_deletes_its_file_even_when_a_step_fails() {
    let stub = populated();
    stub.fail_next("/checkout", 403, Some("accessDenied"));
    let results = run_scratch(&stub).await;
    assert_eq!(*find(&results, Capability::UploadSession), Outcome::Ok);
    assert_eq!(*find(&results, Capability::ReplaceIfMatch), Outcome::Ok);
    assert_eq!(
        *find(&results, Capability::StaleIfMatchRefused),
        Outcome::Ok
    );
    assert_eq!(*find(&results, Capability::Checkout), denied());
    assert_eq!(
        *find(&results, Capability::DiscardCheckout),
        Outcome::NotRun
    );
    assert_eq!(stub.file_names("drive-me"), ["Name MARK.txt"]);
    let requests = stub.requests();
    assert_eq!(requests.last().unwrap().method, Method::Delete);
    assert!(
        requests
            .iter()
            .any(|r| r.url.contains("rusty-teams-probe-"))
    );
}

#[tokio::test]
async fn scratch_probe_cleans_up_when_the_replace_fails() {
    let stub = populated();
    stub.fail_next("/items/", 500, None);
    // The first item-scoped call is the replace's createUploadSession.
    let results = run_scratch(&stub).await;
    assert!(matches!(
        find(&results, Capability::ReplaceIfMatch),
        Outcome::Failed { status: 500, .. }
    ));
    assert_eq!(stub.file_names("drive-me"), ["Name MARK.txt"]);
}

#[tokio::test]
async fn scratch_probe_against_a_stub_that_honours_if_match_is_all_ok() {
    let stub = populated();
    let results = run_scratch(&stub).await;
    for capability in [
        Capability::UploadSession,
        Capability::ReplaceIfMatch,
        Capability::StaleIfMatchRefused,
        Capability::CommitRechecksIfMatch,
        Capability::RenameIfMatch,
        Capability::Checkout,
        Capability::DiscardCheckout,
        Capability::Checkin,
        Capability::Versions,
    ] {
        assert_eq!(*find(&results, capability), Outcome::Ok, "{capability:?}");
    }
}

#[test]
fn stale_if_match_accepted_means_stop() {
    let results = with(
        all_ok(),
        Capability::StaleIfMatchRefused,
        Outcome::Failed {
            status: 200,
            code: None,
        },
    );
    assert_eq!(
        verdict(&writer(), &results, true),
        Verdict::Stop(vec![StopReason::StaleIfMatchAccepted])
    );
}

#[test]
fn onedrive_list_denied_means_stop() {
    let results = with(all_ok(), Capability::OneDriveList, denied());
    assert_eq!(
        verdict(&writer(), &results, true),
        Verdict::Stop(vec![StopReason::OneDriveListFailed])
    );
}

#[test]
fn sites_denied_both_ways_means_stop() {
    let one = with(all_ok(), Capability::SiteSearch, denied());
    assert_eq!(verdict(&writer(), &one, true), Verdict::Go);
    let both = with(one, Capability::FollowedSites, denied());
    assert_eq!(
        verdict(&writer(), &both, true),
        Verdict::Stop(vec![StopReason::NoSharePointBrowsing])
    );
}

#[test]
fn replace_denied_means_stop() {
    let results = with(all_ok(), Capability::ReplaceIfMatch, denied());
    assert_eq!(
        verdict(&writer(), &results, true),
        Verdict::Stop(vec![StopReason::ReplaceDenied])
    );
    // Without a scratch run, a token that cannot write says the same.
    assert_eq!(
        verdict(&claims(&["Files.Read.All"]), &all_ok(), false),
        Verdict::Stop(vec![StopReason::ReplaceDenied])
    );
}

#[test]
fn versions_denied_is_a_limit_not_a_stop() {
    let results = with(all_ok(), Capability::Versions, denied());
    assert_eq!(
        verdict(&writer(), &results, true),
        Verdict::GoWithLimits(vec![Limit::VersionsUnreadable])
    );
    let more = with(results, Capability::Checkout, denied());
    let more = with(more, Capability::SearchQuery, denied());
    assert_eq!(
        verdict(&writer(), &more, true),
        Verdict::GoWithLimits(vec![
            Limit::VersionsUnreadable,
            Limit::CheckoutDenied,
            Limit::SearchQueryUnavailable
        ])
    );
}

#[test]
fn without_scratch_the_verdict_is_provisional() {
    assert_eq!(
        verdict(&writer(), &all_ok(), false),
        Verdict::Provisional(vec![])
    );
    let results = with(all_ok(), Capability::Delta, denied());
    assert_eq!(
        verdict(&writer(), &results, false),
        Verdict::Provisional(vec![Limit::DeltaUnavailable])
    );
}

#[tokio::test]
async fn report_contains_no_ids_names_urls_or_tenant() {
    let stub = populated();
    let mut results = run_read(&stub).await;
    results.extend(run_scratch(&stub).await);
    let token_claims = TokenClaims {
        scopes: vec!["Files.ReadWrite.All".into()],
        audience: "https://tenant-MARK.example/audience-MARK".into(),
        app_id: Some("app-MARK".into()),
    };
    let report = ProbeReport::new(
        &token_claims,
        vec![("Files.ReadWrite.All".into(), true)],
        results,
        true,
    );
    for text in [render_json(&report), render_markdown(&report)] {
        for marker in [
            "MARK",
            "drive-me",
            "rusty-teams-probe",
            "http://",
            "https://",
        ] {
            assert!(!text.contains(marker), "report contains {marker}:\n{text}");
        }
        assert!(text.contains("Files.ReadWrite.All"));
    }
    let json: serde_json::Value = serde_json::from_str(&render_json(&report)).unwrap();
    assert_eq!(json["rows"].as_array().unwrap().len(), 23);
}

#[test]
fn unrun_write_rows_are_inferred_from_the_scopes() {
    let report = ProbeReport::new(
        &writer(),
        vec![],
        vec![(Capability::OneDrive, Outcome::Ok)],
        false,
    );
    let rows = report.rows();
    let replace = rows
        .iter()
        .find(|(c, _)| *c == Capability::ReplaceIfMatch)
        .unwrap();
    assert_eq!(
        replace.1,
        Outcome::Inferred {
            scope: "Files.ReadWrite.All".into()
        }
    );
}

#[test]
fn an_unclear_stale_if_match_answer_after_a_scratch_run_is_never_go() {
    for outcome in [
        Outcome::Failed {
            status: 500,
            code: None,
        },
        denied(),
        Outcome::NotRun,
    ] {
        let results = with(all_ok(), Capability::StaleIfMatchRefused, outcome);
        assert_eq!(
            verdict(&writer(), &results, true),
            Verdict::GoWithLimits(vec![Limit::StaleIfMatchUnverified])
        );
    }
}

#[tokio::test]
async fn the_commit_recheck_is_settled_by_changing_the_item_between_create_and_commit() {
    let stub = populated();
    let results = run_scratch(&stub).await;
    assert_eq!(
        *find(&results, Capability::CommitRechecksIfMatch),
        Outcome::Ok
    );
    // The stub refuses a stale tag when the session is created, not at the commit.
    assert_eq!(
        *find(&results, Capability::StaleRefusedAtCommit),
        Outcome::NotRun
    );
}

#[tokio::test]
async fn a_refused_create_does_not_delete_anything_by_path() {
    let stub = populated();
    stub.fail_next("root:", 409, Some("nameAlreadyExists"));
    let results = run_scratch(&stub).await;
    assert_eq!(results.len(), 1);
    assert!(stub.requests().iter().all(|r| r.method != Method::Delete));
    assert_eq!(stub.file_names("drive-me"), ["Name MARK.txt"]);
}

#[tokio::test]
async fn a_leftover_scratch_file_is_reported_whatever_the_verdict() {
    let stub = populated();
    stub.fail_next("DELETE", 500, None);
    let mut results = run_scratch(&stub).await;
    results.push((Capability::OneDriveList, denied()));
    let report = ProbeReport::new(&writer(), vec![], results, true);
    assert!(matches!(report.verdict, Verdict::Stop(_)));
    assert!(report.scratch_file_remains());
    assert!(render_markdown(&report).contains("Warning"));
    assert!(render_json(&report).contains("\"scratch_file_remains\": true"));
}
