//! Capability probe (spec 7.2): which parts of the Graph files API the signed-in account may use.
//!
//! The read run sends GETs and one read-only search POST. The scratch run writes one file
//! `rusty-teams-probe-<8 hex>.txt` into the account's own OneDrive root and always deletes it.
//! Nothing here keeps or prints a token, an id, a name or a URL: reports carry capability names,
//! endpoint templates and outcomes only.

use std::fmt::Write as _;

use serde_json::{Value, json};
use session::Method;

use crate::send::{Auth, DriveBody, DriveRequest, DriveResponse, DriveSend, GRAPH_V1, segment};

#[derive(Debug, thiserror::Error)]
pub enum ProbeError {
    /// Deliberately carries nothing from the token.
    #[error("the token is not a readable JWT")]
    MalformedToken,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenClaims {
    pub scopes: Vec<String>,
    pub audience: String,
    pub app_id: Option<String>,
}

/// Reads `scp`, `aud` and the app id from the payload of a JWT. The signature is not checked and the
/// token is neither stored nor part of an error.
pub fn claims_from_jwt(token: &str) -> Result<TokenClaims, ProbeError> {
    use base64::Engine;
    let payload = token.split('.').nth(1).ok_or(ProbeError::MalformedToken)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .map_err(|_| ProbeError::MalformedToken)?;
    let claims: Value = serde_json::from_slice(&bytes).map_err(|_| ProbeError::MalformedToken)?;
    let object = claims.as_object().ok_or(ProbeError::MalformedToken)?;
    let text = |key: &str| object.get(key).and_then(Value::as_str);
    Ok(TokenClaims {
        scopes: text("scp")
            .map(|scp| scp.split_whitespace().map(str::to_owned).collect())
            .unwrap_or_default(),
        audience: text("aud").unwrap_or_default().to_owned(),
        app_id: text("appid").or_else(|| text("azp")).map(str::to_owned),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capability {
    OneDrive,
    OneDriveList,
    FollowedSites,
    SiteSearch,
    SiteDrives,
    LibraryList,
    DriveSearch,
    SearchQuery,
    Recent,
    SharedWithMe,
    Versions,
    Delta,
    UploadSession,
    ReplaceIfMatch,
    StaleIfMatchRefused,
    /// `Ok` when the stale `If-Match` was refused at the commit; `NotRun` when it was refused at session creation.
    StaleRefusedAtCommit,
    /// Whether the commit of a session re-checks `If-Match` after the item changed between create and commit.
    CommitRechecksIfMatch,
    RenameIfMatch,
    Checkout,
    DiscardCheckout,
    Checkin,
    CreateLink,
    /// Clean-up of the scratch file; not part of the spec's list, but a leftover file must be visible.
    DeleteScratch,
}

impl Capability {
    const REPORTED: [Capability; 23] = [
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
        Capability::StaleRefusedAtCommit,
        Capability::CommitRechecksIfMatch,
        Capability::RenameIfMatch,
        Capability::Checkout,
        Capability::DiscardCheckout,
        Capability::Checkin,
        Capability::CreateLink,
        Capability::DeleteScratch,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Capability::OneDrive => "one-drive",
            Capability::OneDriveList => "one-drive-list",
            Capability::FollowedSites => "followed-sites",
            Capability::SiteSearch => "site-search",
            Capability::SiteDrives => "site-drives",
            Capability::LibraryList => "library-list",
            Capability::DriveSearch => "drive-search",
            Capability::SearchQuery => "search-query",
            Capability::Recent => "recent",
            Capability::SharedWithMe => "shared-with-me",
            Capability::Versions => "versions",
            Capability::Delta => "delta",
            Capability::UploadSession => "upload-session",
            Capability::ReplaceIfMatch => "replace-if-match",
            Capability::StaleIfMatchRefused => "stale-if-match-refused",
            Capability::StaleRefusedAtCommit => "stale-refused-at-commit",
            Capability::CommitRechecksIfMatch => "commit-rechecks-if-match",
            Capability::RenameIfMatch => "rename-if-match",
            Capability::Checkout => "checkout",
            Capability::DiscardCheckout => "discard-checkout",
            Capability::Checkin => "checkin",
            Capability::CreateLink => "create-link",
            Capability::DeleteScratch => "delete-scratch",
        }
    }

    /// Endpoint template: no ids, no names.
    pub fn endpoint(self) -> &'static str {
        match self {
            Capability::OneDrive => "GET /me/drive",
            Capability::OneDriveList => "GET /me/drive/root/children",
            Capability::FollowedSites => "GET /me/followedSites",
            Capability::SiteSearch => "GET /sites?search=*",
            Capability::SiteDrives => "GET /sites/{site}/drives",
            Capability::LibraryList => "GET /drives/{drive}/root/children",
            Capability::DriveSearch => "GET /me/drive/root/search(q='a')",
            Capability::SearchQuery => "POST /search/query",
            Capability::Recent => "GET /me/drive/recent",
            Capability::SharedWithMe => "GET /me/drive/sharedWithMe",
            Capability::Versions => "GET /drives/{drive}/items/{item}/versions",
            Capability::Delta => "GET /me/drive/root/delta?token=latest",
            Capability::UploadSession => "POST /me/drive/root:/{name}:/createUploadSession",
            Capability::ReplaceIfMatch => {
                "POST /me/drive/items/{item}/createUploadSession + If-Match"
            }
            Capability::StaleIfMatchRefused => {
                "POST /me/drive/items/{item}/createUploadSession + stale If-Match"
            }
            Capability::RenameIfMatch => "PATCH /me/drive/items/{item} + stale If-Match",
            Capability::Checkout => "POST /me/drive/items/{item}/checkout",
            Capability::DiscardCheckout => "POST /me/drive/items/{item}/discardCheckout",
            Capability::Checkin => "POST /me/drive/items/{item}/checkin",
            Capability::CreateLink => "POST /me/drive/items/{item}/createLink",
            Capability::StaleRefusedAtCommit => {
                "PUT {upload session} after a stale If-Match session"
            }
            Capability::CommitRechecksIfMatch => "PUT {upload session} after the item changed",
            Capability::DeleteScratch => "DELETE /me/drive/items/{item}",
        }
    }

    /// True for rows that need a write scope and only run in scratch mode.
    fn needs_write(self) -> bool {
        matches!(
            self,
            Capability::UploadSession
                | Capability::ReplaceIfMatch
                | Capability::StaleIfMatchRefused
                | Capability::StaleRefusedAtCommit
                | Capability::CommitRechecksIfMatch
                | Capability::RenameIfMatch
                | Capability::Checkout
                | Capability::DiscardCheckout
                | Capability::Checkin
                | Capability::CreateLink
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    Denied { status: u16, code: Option<String> },
    Failed { status: u16, code: Option<String> },
    Inferred { scope: String },
    NotRun,
}

impl Outcome {
    fn unavailable(&self) -> bool {
        matches!(self, Outcome::Denied { .. } | Outcome::Failed { .. })
    }

    fn label(&self) -> String {
        match self {
            Outcome::Ok => "ok".into(),
            Outcome::Denied { status, code } => with_code("denied", *status, code),
            Outcome::Failed { status, code } => with_code("failed", *status, code),
            Outcome::Inferred { scope } => format!("inferred({scope})"),
            Outcome::NotRun => "not-run".into(),
        }
    }
}

fn with_code(kind: &str, status: u16, code: &Option<String>) -> String {
    match code {
        Some(code) => format!("{kind}({status}, {code})"),
        None => format!("{kind}({status})"),
    }
}

fn classify(response: &DriveResponse) -> Outcome {
    match response.status {
        200..=299 => Outcome::Ok,
        status @ (401 | 403) => Outcome::Denied {
            status,
            code: response.error_code(),
        },
        status => Outcome::Failed {
            status,
            code: response.error_code(),
        },
    }
}

fn no_answer() -> Outcome {
    Outcome::Failed {
        status: 0,
        code: None,
    }
}

async fn call(send: &dyn DriveSend, request: DriveRequest) -> (Outcome, Option<DriveResponse>) {
    match send.send(request).await {
        Ok(response) => (classify(&response), Some(response)),
        Err(_) => (no_answer(), None),
    }
}

fn first_id(response: &Option<DriveResponse>, pointer: &str, key: &str) -> Option<String> {
    let list = response.as_ref()?.body.pointer(pointer)?.as_array()?;
    list.iter()
        .find_map(|entry| entry.get(key).and_then(Value::as_str).map(str::to_owned))
}

/// The read-only run: GETs with `$top` of at most 5, plus the read-only `POST /search/query`.
pub async fn run_read(send: &dyn DriveSend) -> Vec<(Capability, Outcome)> {
    let mut rows = Vec::new();
    let url = |path: &str| format!("{GRAPH_V1}{path}");

    let (outcome, drive) = call(
        send,
        DriveRequest::get(url("/me/drive?$select=id,driveType")),
    )
    .await;
    rows.push((Capability::OneDrive, outcome));
    let drive_id = drive
        .as_ref()
        .and_then(|d| d.body.get("id"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    let (outcome, children) = call(
        send,
        DriveRequest::get(url("/me/drive/root/children?$top=5")),
    )
    .await;
    rows.push((Capability::OneDriveList, outcome));
    let file_id = children
        .as_ref()
        .and_then(|c| c.body.get("value")?.as_array())
        .and_then(|list| {
            list.iter()
                .find(|entry| entry.get("file").is_some())
                .and_then(|entry| entry.get("id")?.as_str().map(str::to_owned))
        });

    let (outcome, followed) = call(send, DriveRequest::get(url("/me/followedSites?$top=5"))).await;
    rows.push((Capability::FollowedSites, outcome));
    let (outcome, found) = call(send, DriveRequest::get(url("/sites?search=*&$top=5"))).await;
    rows.push((Capability::SiteSearch, outcome));
    let site_id = first_id(&followed, "/value", "id").or_else(|| first_id(&found, "/value", "id"));

    let (site_outcome, libraries) = match &site_id {
        Some(site) => {
            let path = format!("/sites/{}/drives?$top=5", segment(site));
            let (outcome, response) = call(send, DriveRequest::get(url(&path))).await;
            (outcome, response)
        }
        None => (Outcome::NotRun, None),
    };
    rows.push((Capability::SiteDrives, site_outcome));
    let library_outcome = match first_id(&libraries, "/value", "id") {
        Some(library) => {
            let path = format!("/drives/{}/root/children?$top=5", segment(&library));
            call(send, DriveRequest::get(url(&path))).await.0
        }
        None => Outcome::NotRun,
    };
    rows.push((Capability::LibraryList, library_outcome));

    rows.push((
        Capability::DriveSearch,
        call(
            send,
            DriveRequest::get(url("/me/drive/root/search(q='a')?$top=5")),
        )
        .await
        .0,
    ));
    let query = json!({"requests": [{
        "entityTypes": ["driveItem"],
        "query": {"queryString": "a"},
        "from": 0,
        "size": 5,
    }]});
    rows.push((
        Capability::SearchQuery,
        call(
            send,
            DriveRequest::json(Method::Post, url("/search/query"), query),
        )
        .await
        .0,
    ));
    rows.push((
        Capability::Recent,
        call(send, DriveRequest::get(url("/me/drive/recent?$top=5")))
            .await
            .0,
    ));
    rows.push((
        Capability::SharedWithMe,
        call(
            send,
            DriveRequest::get(url("/me/drive/sharedWithMe?$top=5")),
        )
        .await
        .0,
    ));
    let versions = match (&drive_id, &file_id) {
        (Some(drive), Some(file)) => {
            let path = format!(
                "/drives/{}/items/{}/versions",
                segment(drive),
                segment(file)
            );
            call(send, DriveRequest::get(url(&path))).await.0
        }
        _ => Outcome::NotRun,
    };
    rows.push((Capability::Versions, versions));
    rows.push((
        Capability::Delta,
        call(
            send,
            DriveRequest::get(url("/me/drive/root/delta?token=latest")),
        )
        .await
        .0,
    ));
    rows
}

struct Scratch {
    id: String,
    etag: String,
}

const CHUNK_V1: &[u8] = b"rusty-teams probe, version 1\n";
const CHUNK_V2: &[u8] = b"rusty-teams probe, version 2\n";

fn put_bytes(upload_url: String, bytes: &[u8]) -> DriveRequest {
    DriveRequest {
        method: Method::Put,
        url: upload_url,
        headers: vec![(
            "Content-Range".to_owned(),
            format!("bytes 0-{}/{}", bytes.len() - 1, bytes.len()),
        )],
        body: DriveBody::Bytes(bytes.to_vec()),
        auth: Auth::PreAuthenticated,
    }
}

fn cancel_session(upload_url: String) -> DriveRequest {
    DriveRequest {
        method: Method::Delete,
        url: upload_url,
        headers: Vec::new(),
        body: DriveBody::None,
        auth: Auth::PreAuthenticated,
    }
}

fn upload_url(response: &DriveResponse) -> Option<String> {
    response.body.get("uploadUrl")?.as_str().map(str::to_owned)
}

fn scratch_of(response: &DriveResponse) -> Option<Scratch> {
    Some(Scratch {
        id: response.body.get("id")?.as_str()?.to_owned(),
        etag: response.body.get("eTag")?.as_str()?.to_owned(),
    })
}

/// Create the scratch file with an upload session. `Err` is the outcome of the step that failed; a
/// session that was opened but not completed is cancelled.
/// The flag in `Err` says the file may exist anyway (no definitive refusal of the session).
async fn create_scratch(send: &dyn DriveSend, name: &str) -> Result<Scratch, (Outcome, bool)> {
    let path = format!(
        "{GRAPH_V1}/me/drive/root:/{}:/createUploadSession",
        segment(name)
    );
    let body = json!({"item": {"@microsoft.graph.conflictBehavior": "fail"}});
    let (outcome, session) = call(send, DriveRequest::json(Method::Post, path, body)).await;
    let Some(session) = session.filter(|_| outcome == Outcome::Ok) else {
        // An answer that refuses the session (e.g. 409: the name exists) created nothing.
        return Err((outcome, false));
    };
    let url = upload_url(&session).ok_or_else(|| (no_answer(), true))?;
    let (outcome, put) = call(send, put_bytes(url.clone(), CHUNK_V1)).await;
    match put
        .filter(|_| outcome == Outcome::Ok)
        .as_ref()
        .and_then(scratch_of)
    {
        Some(file) => Ok(file),
        None => {
            call(send, cancel_session(url)).await;
            Err((
                if outcome == Outcome::Ok {
                    no_answer()
                } else {
                    outcome
                },
                true,
            ))
        }
    }
}

fn item_url(id: &str, tail: &str) -> String {
    format!("{GRAPH_V1}/me/drive/items/{}{tail}", segment(id))
}

fn upload_session_request(id: &str, etag: &str) -> DriveRequest {
    DriveRequest::json(
        Method::Post,
        item_url(id, "/createUploadSession"),
        json!({"item": {"@microsoft.graph.conflictBehavior": "replace"}}),
    )
    .header("If-Match", etag)
}

/// Replace the content with the item's current eTag. `Ok` carries the new eTag.
async fn replace(send: &dyn DriveSend, file: &Scratch) -> Result<String, Outcome> {
    let (outcome, session) = call(send, upload_session_request(&file.id, &file.etag)).await;
    let Some(session) = session.filter(|_| outcome == Outcome::Ok) else {
        return Err(outcome);
    };
    let url = upload_url(&session).ok_or_else(no_answer)?;
    let (outcome, put) = call(send, put_bytes(url.clone(), CHUNK_V2)).await;
    let Some(put) = put.filter(|_| outcome == Outcome::Ok) else {
        call(send, cancel_session(url)).await;
        return Err(outcome);
    };
    match scratch_of(&put) {
        Some(updated) if updated.etag != file.etag => Ok(updated.etag),
        // Accepted, but the server shows no new version.
        _ => Err(Outcome::Failed {
            status: put.status,
            code: None,
        }),
    }
}

/// A write with a stale `If-Match` must be refused with 412, at session creation or at commit.
/// The flag is true when the refusal came at the commit.
async fn stale_replace(send: &dyn DriveSend, id: &str, stale: &str) -> (Outcome, bool) {
    let (outcome, session) = call(send, upload_session_request(id, stale)).await;
    let Some(session) = session else {
        return (outcome, false);
    };
    match session.status {
        412 => return (Outcome::Ok, false),
        200..=299 => {}
        _ => return (outcome, false),
    }
    let Some(url) = upload_url(&session) else {
        return (no_answer(), false);
    };
    let (outcome, put) = call(send, put_bytes(url.clone(), CHUNK_V1)).await;
    match put {
        Some(put) if put.status == 412 => (Outcome::Ok, true),
        Some(put) if put.is_success() => (
            Outcome::Failed {
                status: put.status,
                code: None,
            },
            false,
        ),
        _ => {
            call(send, cancel_session(url)).await;
            (outcome, false)
        }
    }
}

/// Does the commit re-check `If-Match`? Open a session with the current eTag, change the item through a
/// second write, then commit the first session: 412 means the commit re-checks.
async fn commit_rechecks(send: &dyn DriveSend, file: &Scratch) -> Outcome {
    let (outcome, session) = call(send, upload_session_request(&file.id, &file.etag)).await;
    let Some(session) = session.filter(|_| outcome == Outcome::Ok) else {
        return outcome;
    };
    let Some(url) = upload_url(&session) else {
        return no_answer();
    };
    if let Err(outcome) = replace(send, file).await {
        call(send, cancel_session(url)).await;
        return outcome;
    }
    let (outcome, put) = call(send, put_bytes(url.clone(), CHUNK_V1)).await;
    match put {
        Some(put) if put.status == 412 => Outcome::Ok,
        // Accepted: the commit does not re-check, save-back must use deferCommit.
        Some(put) if put.is_success() => Outcome::Failed {
            status: put.status,
            code: None,
        },
        _ => {
            call(send, cancel_session(url)).await;
            outcome
        }
    }
}

async fn stale_rename(send: &dyn DriveSend, id: &str, stale: &str, name: &str) -> Outcome {
    let renamed = name.replace(".txt", "-renamed.txt");
    let request = DriveRequest::json(Method::Patch, item_url(id, ""), json!({ "name": renamed }))
        .header("If-Match", stale);
    let (outcome, response) = call(send, request).await;
    match response {
        Some(response) if response.status == 412 => Outcome::Ok,
        Some(response) if response.is_success() => Outcome::Failed {
            status: response.status,
            code: None,
        },
        _ => outcome,
    }
}

async fn post_item(send: &dyn DriveSend, id: &str, action: &str, body: Option<Value>) -> Outcome {
    let url = item_url(id, &format!("/{action}"));
    let request = match body {
        Some(body) => DriveRequest::json(Method::Post, url, body),
        None => DriveRequest::graph(Method::Post, url),
    };
    call(send, request).await.0
}

/// checkout → discard → checkout → checkin. Returns the rows and whether the file is still checked out.
async fn checkout_dance(
    send: &dyn DriveSend,
    id: &str,
    rows: &mut Vec<(Capability, Outcome)>,
) -> bool {
    let checkout = post_item(send, id, "checkout", None).await;
    if checkout != Outcome::Ok {
        rows.push((Capability::Checkout, checkout));
        rows.push((Capability::DiscardCheckout, Outcome::NotRun));
        rows.push((Capability::Checkin, Outcome::NotRun));
        return false;
    }
    let discard = post_item(send, id, "discardCheckout", None).await;
    let mut held = discard != Outcome::Ok;
    let mut checkout = Outcome::Ok;
    if !held {
        checkout = post_item(send, id, "checkout", None).await;
        held = checkout == Outcome::Ok;
    }
    rows.push((Capability::Checkout, checkout));
    rows.push((Capability::DiscardCheckout, discard));
    if !held {
        rows.push((Capability::Checkin, Outcome::NotRun));
        return false;
    }
    let checkin = post_item(
        send,
        id,
        "checkin",
        Some(json!({"comment": "rusty-teams probe"})),
    )
    .await;
    held = checkin != Outcome::Ok;
    rows.push((Capability::Checkin, checkin));
    held
}

/// The scratch run, only with the owner's yes: writes one file in the account's own OneDrive root and
/// always deletes it, also when a step fails.
pub async fn run_scratch(send: &dyn DriveSend) -> Vec<(Capability, Outcome)> {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let name = format!("rusty-teams-probe-{}.txt", &suffix[..8]);
    let mut rows = Vec::new();
    let file = match create_scratch(send, &name).await {
        Ok(file) => file,
        Err((outcome, maybe_created)) => {
            rows.push((Capability::UploadSession, outcome));
            if !maybe_created {
                return rows;
            }
            // The file may exist without us having its id (answer lost): remove it by path.
            let path = format!("{GRAPH_V1}/me/drive/root:/{}", segment(&name));
            let (gone, response) = call(send, DriveRequest::graph(Method::Delete, path)).await;
            let removed = gone == Outcome::Ok || response.is_some_and(|r| r.status == 404);
            rows.push((
                Capability::DeleteScratch,
                if removed { Outcome::Ok } else { gone },
            ));
            return rows;
        }
    };
    rows.push((Capability::UploadSession, Outcome::Ok));

    match replace(send, &file).await {
        Ok(current) => {
            rows.push((Capability::ReplaceIfMatch, Outcome::Ok));
            let (stale, at_commit) = stale_replace(send, &file.id, &file.etag).await;
            rows.push((Capability::StaleIfMatchRefused, stale));
            rows.push((
                Capability::StaleRefusedAtCommit,
                if at_commit {
                    Outcome::Ok
                } else {
                    Outcome::NotRun
                },
            ));
            rows.push((
                Capability::RenameIfMatch,
                stale_rename(send, &file.id, &file.etag, &name).await,
            ));
            let latest = Scratch {
                id: file.id.clone(),
                etag: current,
            };
            rows.push((
                Capability::CommitRechecksIfMatch,
                commit_rechecks(send, &latest).await,
            ));
        }
        Err(outcome) => {
            rows.push((Capability::ReplaceIfMatch, outcome));
            rows.push((Capability::StaleIfMatchRefused, Outcome::NotRun));
            rows.push((Capability::RenameIfMatch, Outcome::NotRun));
            rows.push((Capability::CommitRechecksIfMatch, Outcome::NotRun));
        }
    }

    let held = checkout_dance(send, &file.id, &mut rows).await;
    let versions = call(send, DriveRequest::get(item_url(&file.id, "/versions")))
        .await
        .0;
    rows.push((Capability::Versions, versions));

    if held {
        post_item(send, &file.id, "discardCheckout", None).await;
    }
    let (deleted, response) = call(
        send,
        DriveRequest::graph(Method::Delete, item_url(&file.id, "")),
    )
    .await;
    let gone = deleted == Outcome::Ok || response.is_some_and(|r| r.status == 404);
    rows.push((
        Capability::DeleteScratch,
        if gone { Outcome::Ok } else { deleted },
    ));
    rows
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    VersionsUnreadable,
    CheckoutDenied,
    DiscardCheckoutUnavailable,
    SearchQueryUnavailable,
    DeltaUnavailable,
    CreateLinkUnavailable,
    RenameIgnoresIfMatch,
    StaleIfMatchUnverified,
    ScratchFileRemains,
}

impl Limit {
    pub fn as_str(self) -> &'static str {
        match self {
            Limit::VersionsUnreadable => {
                "versions unreadable: save-back writes a separate edited copy"
            }
            Limit::CheckoutDenied => {
                "checkout denied: libraries that require checkout open read-only"
            }
            Limit::DiscardCheckoutUnavailable => {
                "discardCheckout unavailable: a failed check-in falls back to the browser"
            }
            Limit::SearchQueryUnavailable => {
                "search/query unavailable: search only inside one drive"
            }
            Limit::DeltaUnavailable => "delta unavailable (informational)",
            Limit::CreateLinkUnavailable => "createLink unavailable (informational)",
            Limit::RenameIgnoresIfMatch => {
                "rename ignores a stale If-Match: renames are not conflict-safe"
            }
            Limit::StaleIfMatchUnverified => {
                "the stale If-Match check did not give a clear 412: save-back safety is unverified"
            }
            Limit::ScratchFileRemains => {
                "the scratch file could not be deleted: remove rusty-teams-probe-*.txt from the OneDrive root by hand"
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    OneDriveListFailed,
    NoSharePointBrowsing,
    StaleIfMatchAccepted,
    ReplaceDenied,
}

impl StopReason {
    pub fn as_str(self) -> &'static str {
        match self {
            StopReason::OneDriveListFailed => "OneDrive cannot be listed",
            StopReason::NoSharePointBrowsing => {
                "neither followed sites nor site search work: no SharePoint browsing"
            }
            StopReason::StaleIfMatchAccepted => {
                "a stale If-Match was accepted: safe save-back is impossible"
            }
            StopReason::ReplaceDenied => "replacing file content is denied",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Go,
    GoWithLimits(Vec<Limit>),
    /// Without a scratch run: the write rows are inferred from the scopes.
    Provisional(Vec<Limit>),
    Stop(Vec<StopReason>),
}

impl Verdict {
    fn kind(&self) -> &'static str {
        match self {
            Verdict::Go => "go",
            Verdict::GoWithLimits(_) => "go-with-limits",
            Verdict::Provisional(_) => "provisional",
            Verdict::Stop(_) => "stop",
        }
    }

    fn reasons(&self) -> Vec<&'static str> {
        match self {
            Verdict::Go => Vec::new(),
            Verdict::GoWithLimits(limits) | Verdict::Provisional(limits) => {
                limits.iter().map(|l| l.as_str()).collect()
            }
            Verdict::Stop(reasons) => reasons.iter().map(|r| r.as_str()).collect(),
        }
    }
}

const WRITE_SCOPES: [&str; 3] = [
    "Files.ReadWrite.All",
    "Files.ReadWrite",
    "Sites.ReadWrite.All",
];

fn write_scope(claims: &TokenClaims) -> Option<&'static str> {
    WRITE_SCOPES
        .into_iter()
        .find(|scope| claims.scopes.iter().any(|held| held == scope))
}

fn row(results: &[(Capability, Outcome)], capability: Capability) -> Option<&Outcome> {
    results
        .iter()
        .rev()
        .find(|(c, _)| *c == capability)
        .map(|(_, o)| o)
}

/// Verdict rules of spec 7.2. A row that did not run never counts against the account.
pub fn verdict(
    claims: &TokenClaims,
    results: &[(Capability, Outcome)],
    scratch_ran: bool,
) -> Verdict {
    let unavailable = |capability| row(results, capability).is_some_and(Outcome::unavailable);
    let mut stops = Vec::new();
    if unavailable(Capability::OneDrive) || unavailable(Capability::OneDriveList) {
        stops.push(StopReason::OneDriveListFailed);
    }
    if unavailable(Capability::FollowedSites) && unavailable(Capability::SiteSearch) {
        stops.push(StopReason::NoSharePointBrowsing);
    }
    if matches!(
        row(results, Capability::StaleIfMatchRefused),
        Some(Outcome::Failed {
            status: 200..=299,
            ..
        })
    ) {
        stops.push(StopReason::StaleIfMatchAccepted);
    }
    let replace_refused = if scratch_ran {
        unavailable(Capability::UploadSession) || unavailable(Capability::ReplaceIfMatch)
    } else {
        write_scope(claims).is_none()
    };
    if replace_refused {
        stops.push(StopReason::ReplaceDenied);
    }
    if !stops.is_empty() {
        return Verdict::Stop(stops);
    }

    let mut limits = Vec::new();
    let mut limit = |condition: bool, value: Limit| {
        if condition {
            limits.push(value);
        }
    };
    limit(unavailable(Capability::Versions), Limit::VersionsUnreadable);
    limit(unavailable(Capability::Checkout), Limit::CheckoutDenied);
    limit(
        unavailable(Capability::DiscardCheckout),
        Limit::DiscardCheckoutUnavailable,
    );
    limit(
        unavailable(Capability::SearchQuery),
        Limit::SearchQueryUnavailable,
    );
    limit(unavailable(Capability::Delta), Limit::DeltaUnavailable);
    limit(
        unavailable(Capability::CreateLink) || write_scope(claims).is_none(),
        Limit::CreateLinkUnavailable,
    );
    limit(
        matches!(
            row(results, Capability::RenameIfMatch),
            Some(Outcome::Failed {
                status: 200..=299,
                ..
            })
        ),
        Limit::RenameIgnoresIfMatch,
    );
    limit(
        scratch_ran && row(results, Capability::StaleIfMatchRefused) != Some(&Outcome::Ok),
        Limit::StaleIfMatchUnverified,
    );
    limit(
        unavailable(Capability::DeleteScratch),
        Limit::ScratchFileRemains,
    );
    match (scratch_ran, limits.is_empty()) {
        (false, _) => Verdict::Provisional(limits),
        (true, true) => Verdict::Go,
        (true, false) => Verdict::GoWithLimits(limits),
    }
}

#[derive(Debug, Clone)]
pub struct ProbeReport {
    pub scopes: Vec<String>,
    pub audience: String,
    /// Candidate scope names and whether the session gave a token for each.
    pub token_names: Vec<(String, bool)>,
    pub scratch_ran: bool,
    pub verdict: Verdict,
    rows: Vec<(Capability, Outcome)>,
}

impl ProbeReport {
    pub fn new(
        claims: &TokenClaims,
        token_names: Vec<(String, bool)>,
        results: Vec<(Capability, Outcome)>,
        scratch_ran: bool,
    ) -> Self {
        let verdict = verdict(claims, &results, scratch_ran);
        let rows = Capability::REPORTED
            .into_iter()
            .filter_map(|capability| {
                let found = row(&results, capability).cloned();
                match (found, capability) {
                    (Some(outcome), _) => Some((capability, outcome)),
                    (None, Capability::DeleteScratch) => None,
                    (None, c)
                        if c.needs_write() && (!scratch_ran || c == Capability::CreateLink) =>
                    {
                        Some((c, inferred(claims)))
                    }
                    (None, c) => Some((c, Outcome::NotRun)),
                }
            })
            .collect();
        ProbeReport {
            scopes: claims.scopes.clone(),
            audience: audience_label(&claims.audience),
            token_names,
            scratch_ran,
            verdict,
            rows,
        }
    }

    pub fn row_outcome(&self, capability: Capability) -> Option<&Outcome> {
        row(&self.rows, capability)
    }

    /// True when the scratch run could not delete its file; shown whatever the verdict is.
    pub fn scratch_file_remains(&self) -> bool {
        self.row_outcome(Capability::DeleteScratch)
            .is_some_and(Outcome::unavailable)
    }

    pub fn rows(&self) -> &[(Capability, Outcome)] {
        &self.rows
    }
}

fn inferred(claims: &TokenClaims) -> Outcome {
    match write_scope(claims) {
        Some(scope) => Outcome::Inferred {
            scope: scope.to_owned(),
        },
        None => Outcome::Denied {
            status: 0,
            code: Some("scope-missing".into()),
        },
    }
}

/// Only Graph's own audience is printed; anything else could name a tenant.
fn audience_label(audience: &str) -> String {
    const GRAPH_APP_ID: &str = "00000003-0000-0000-c000-000000000000";
    if audience == GRAPH_APP_ID || audience.trim_end_matches('/') == "https://graph.microsoft.com" {
        "graph".to_owned()
    } else {
        "other".to_owned()
    }
}

pub fn render_json(report: &ProbeReport) -> String {
    let rows: Vec<Value> = report
        .rows
        .iter()
        .map(|(capability, outcome)| {
            let (kind, status, code, scope) = match outcome {
                Outcome::Ok => ("ok", None, None, None),
                Outcome::Denied { status, code } => ("denied", Some(*status), code.clone(), None),
                Outcome::Failed { status, code } => ("failed", Some(*status), code.clone(), None),
                Outcome::Inferred { scope } => ("inferred", None, None, Some(scope.clone())),
                Outcome::NotRun => ("not-run", None, None, None),
            };
            json!({
                "capability": capability.name(),
                "endpoint": capability.endpoint(),
                "outcome": kind,
                "status": status,
                "code": code,
                "scope": scope,
            })
        })
        .collect();
    let token_names: Vec<Value> = report
        .token_names
        .iter()
        .map(|(name, got)| json!({"name": name, "token": got}))
        .collect();
    let document = json!({
        "verdict": {"kind": report.verdict.kind(), "reasons": report.verdict.reasons()},
        "scratch": report.scratch_ran,
        "scratch_file_remains": report.scratch_file_remains(),
        "token": {"audience": report.audience, "scopes": report.scopes, "candidates": token_names},
        "rows": rows,
    });
    serde_json::to_string_pretty(&document).expect("report is plain JSON")
}

pub fn render_markdown(report: &ProbeReport) -> String {
    let mut text = String::from("# Files capability probe\n\n");
    let _ = writeln!(text, "Verdict: **{}**\n", report.verdict.kind());
    if report.scratch_file_remains() {
        let _ = writeln!(
            text,
            "**Warning: {}**\n",
            Limit::ScratchFileRemains.as_str()
        );
    }
    let _ = writeln!(
        text,
        "COMMIT_RECHECKS_IF_MATCH: {}\n",
        match report.row_outcome(Capability::CommitRechecksIfMatch) {
            Some(Outcome::Ok) => "true (the commit refused the changed item)",
            Some(Outcome::Failed {
                status: 200..=299, ..
            }) => "false (the commit accepted it; use deferCommit)",
            _ => "unknown",
        }
    );
    for reason in report.verdict.reasons() {
        let _ = writeln!(text, "- {reason}");
    }
    let _ = writeln!(
        text,
        "\nScratch run: {}\n",
        if report.scratch_ran {
            "yes"
        } else {
            "no (write rows are inferred from the token scopes)"
        }
    );
    let _ = writeln!(text, "Token audience: {}\n", report.audience);
    let _ = writeln!(text, "Scopes held: {}\n", report.scopes.join(" "));
    text.push_str("Scope names tried:\n\n");
    for (name, got) in &report.token_names {
        let _ = writeln!(
            text,
            "- {name}: {}",
            if *got { "token" } else { "no token" }
        );
    }
    text.push_str("\n| Capability | Endpoint | Outcome |\n|---|---|---|\n");
    for (capability, outcome) in &report.rows {
        let _ = writeln!(
            text,
            "| {} | `{}` | {} |",
            capability.name(),
            capability.endpoint(),
            outcome.label()
        );
    }
    text
}
