//! In-memory Graph drive behind [`DriveSend`], with failure injection. Covers the routes the capability
//! probe touches; later tasks extend it. Data in it is whatever the test adds: nothing real.

use std::collections::HashMap;
use std::sync::Mutex;

use percent_encoding::percent_decode_str;
use serde_json::{Value, json};
use session::Method;

use crate::send::{
    BoxFuture, DriveBody, DriveRequest, DriveResponse, DriveSend, GRAPH_V1, SendError,
};

const UPLOAD_HOST: &str = "https://upload.contoso.example/session/";
const ME_DRIVE: &str = "drive-me";

struct Item {
    id: String,
    name: String,
    content: Vec<u8>,
    etag: u32,
    versions: u32,
    checked_out: bool,
}

struct Drive {
    id: String,
    name: String,
    items: Vec<Item>,
}

struct Site {
    id: String,
    name: String,
    followed: bool,
    drives: Vec<String>,
}

enum Target {
    New(String),
    Replace(String),
}

struct Upload {
    drive: String,
    target: Target,
    if_match: Option<String>,
}

struct Failure {
    matcher: String,
    status: u16,
    code: Option<String>,
}

struct State {
    drives: Vec<Drive>,
    sites: Vec<Site>,
    uploads: HashMap<String, Upload>,
    failures: Vec<Failure>,
    requests: Vec<DriveRequest>,
    counter: u32,
}

pub struct StubGraph {
    state: Mutex<State>,
}

impl Default for StubGraph {
    fn default() -> Self {
        Self::new()
    }
}

impl StubGraph {
    /// A signed-in account with an empty personal drive (`drive-me`).
    pub fn new() -> Self {
        let stub = StubGraph {
            state: Mutex::new(State {
                drives: Vec::new(),
                sites: Vec::new(),
                uploads: HashMap::new(),
                failures: Vec::new(),
                requests: Vec::new(),
                counter: 0,
            }),
        };
        stub.add_drive(ME_DRIVE, "OneDrive");
        stub
    }

    pub fn add_drive(&self, id: &str, name: &str) {
        self.lock().drives.push(Drive {
            id: id.to_owned(),
            name: name.to_owned(),
            items: Vec::new(),
        });
    }

    pub fn add_site(&self, id: &str, name: &str, followed: bool, drives: &[&str]) {
        self.lock().sites.push(Site {
            id: id.to_owned(),
            name: name.to_owned(),
            followed,
            drives: drives.iter().map(|d| (*d).to_owned()).collect(),
        });
    }

    /// A file in the root of a drive.
    pub fn add_item(&self, drive: &str, id: &str, name: &str, content: &[u8]) {
        let mut state = self.lock();
        let target = state
            .drives
            .iter_mut()
            .find(|d| d.id == drive)
            .expect("drive added first");
        target.items.push(Item {
            id: id.to_owned(),
            name: name.to_owned(),
            content: content.to_vec(),
            etag: 1,
            versions: 1,
            checked_out: false,
        });
    }

    /// The next request whose `"<METHOD> <url>"` contains `matcher` answers `status` with a Graph error body.
    pub fn fail_next(&self, matcher: &str, status: u16, code: Option<&str>) {
        self.lock().failures.push(Failure {
            matcher: matcher.to_owned(),
            status,
            code: code.map(str::to_owned),
        });
    }

    pub fn requests(&self) -> Vec<DriveRequest> {
        self.lock().requests.clone()
    }

    pub fn file_names(&self, drive: &str) -> Vec<String> {
        let state = self.lock();
        state
            .drives
            .iter()
            .find(|d| d.id == drive)
            .map(|d| d.items.iter().map(|i| i.name.clone()).collect())
            .unwrap_or_default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("stub state")
    }
}

impl DriveSend for StubGraph {
    fn send(&self, request: DriveRequest) -> BoxFuture<'_, Result<DriveResponse, SendError>> {
        Box::pin(async move { Ok(self.lock().handle(request)) })
    }
}

fn answer(status: u16, body: Value) -> DriveResponse {
    DriveResponse {
        status,
        body,
        bytes: None,
        retry_after: None,
    }
}

fn error(status: u16, code: Option<&str>) -> DriveResponse {
    answer(
        status,
        json!({"error": {"code": code.unwrap_or("generalException"), "message": "stub"}}),
    )
}

fn etag_text(item: &Item) -> String {
    format!("\"{{stub,{}}}\"", item.etag)
}

fn item_json(drive: &str, item: &Item) -> Value {
    json!({
        "id": item.id, "name": item.name, "eTag": etag_text(item), "size": item.content.len(),
        "file": {}, "parentReference": {"driveId": drive},
    })
}

fn header<'a>(request: &'a DriveRequest, name: &str) -> Option<&'a str> {
    request
        .headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn decode(segment: &str) -> String {
    percent_decode_str(segment).decode_utf8_lossy().into_owned()
}

impl State {
    fn handle(&mut self, request: DriveRequest) -> DriveResponse {
        self.requests.push(request.clone());
        let label = format!("{} {}", request.method.as_str(), request.url);
        if let Some(position) = self
            .failures
            .iter()
            .position(|f| label.contains(&f.matcher))
        {
            let failure = self.failures.remove(position);
            return error(failure.status, failure.code.as_deref());
        }
        if let Some(session) = request.url.strip_prefix(UPLOAD_HOST) {
            return self.upload(session, &request);
        }
        let Some(rest) = request.url.strip_prefix(GRAPH_V1) else {
            return error(404, Some("notFound"));
        };
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
        let segments: Vec<String> = path
            .trim_start_matches('/')
            .split('/')
            .map(decode)
            .collect();
        let parts: Vec<&str> = segments.iter().map(String::as_str).collect();
        match (request.method, parts.as_slice()) {
            (Method::Get, ["me", "followedSites"]) => self.sites(|site| site.followed),
            (Method::Get, ["sites"]) if query.starts_with("search=") => self.sites(|_| true),
            (Method::Get, ["sites", id, "drives"]) => self.site_drives(id),
            (Method::Post, ["search", "query"]) => answer(
                200,
                json!({"value": [{"hitsContainers": [{"total": 0, "hits": []}]}]}),
            ),
            (_, ["me", "drive", rest @ ..]) => self.drive(ME_DRIVE, rest, query, &request),
            (_, ["drives", id, rest @ ..]) => self.drive(id, rest, query, &request),
            _ => error(404, Some("notFound")),
        }
    }

    fn sites(&self, keep: impl Fn(&Site) -> bool) -> DriveResponse {
        let value: Vec<Value> = self
            .sites
            .iter()
            .filter(|s| keep(s))
            .map(|s| json!({"id": s.id, "displayName": s.name}))
            .collect();
        answer(200, json!({ "value": value }))
    }

    fn site_drives(&self, id: &str) -> DriveResponse {
        let Some(site) = self.sites.iter().find(|s| s.id == id) else {
            return error(404, Some("itemNotFound"));
        };
        let value: Vec<Value> = site
            .drives
            .iter()
            .filter_map(|d| self.drives.iter().find(|x| &x.id == d))
            .map(|d| json!({"id": d.id, "name": d.name, "driveType": "documentLibrary"}))
            .collect();
        answer(200, json!({ "value": value }))
    }

    fn drive(
        &mut self,
        id: &str,
        rest: &[&str],
        query: &str,
        request: &DriveRequest,
    ) -> DriveResponse {
        let Some(index) = self.drives.iter().position(|d| d.id == id) else {
            return error(404, Some("itemNotFound"));
        };
        let drive_id = self.drives[index].id.clone();
        match (request.method, rest) {
            (Method::Get, []) => answer(
                200,
                json!({"id": drive_id, "name": self.drives[index].name, "driveType": "business"}),
            ),
            (Method::Get, ["root", "children"]) | (Method::Get, ["root", "search(q='a')"]) => {
                let value: Vec<Value> = self.drives[index]
                    .items
                    .iter()
                    .map(|i| item_json(&drive_id, i))
                    .collect();
                answer(200, json!({ "value": value }))
            }
            (Method::Get, ["recent"]) | (Method::Get, ["sharedWithMe"]) => {
                answer(200, json!({"value": []}))
            }
            (Method::Get, ["root", "delta"]) if query.contains("token=latest") => {
                answer(200, json!({"value": [], "@odata.deltaLink": "delta-link"}))
            }
            (Method::Post, [first, name, "createUploadSession"]) if *first == "root:" => {
                let name = name.trim_end_matches(':').to_owned();
                self.create_session(index, Target::New(name), request)
            }
            (Method::Delete, ["root:", name]) => {
                let before = self.drives[index].items.len();
                self.drives[index].items.retain(|i| i.name != *name);
                if self.drives[index].items.len() == before {
                    error(404, Some("itemNotFound"))
                } else {
                    answer(204, Value::Null)
                }
            }
            (Method::Get, ["items", item, "versions"]) => match self.item(index, item) {
                Some(found) => {
                    let value: Vec<Value> = (1..=found.versions)
                        .rev()
                        .map(|n| json!({"id": format!("{n}.0")}))
                        .collect();
                    answer(200, json!({ "value": value }))
                }
                None => error(404, Some("itemNotFound")),
            },
            (method, ["items", item, tail @ ..]) => {
                self.item_call(index, item, method, tail, request)
            }
            _ => error(404, Some("notFound")),
        }
    }

    fn item(&self, drive: usize, id: &str) -> Option<&Item> {
        self.drives[drive].items.iter().find(|i| i.id == id)
    }

    fn item_mut(&mut self, drive: usize, id: &str) -> Option<&mut Item> {
        self.drives[drive].items.iter_mut().find(|i| i.id == id)
    }

    fn precondition(
        &self,
        drive: usize,
        id: &str,
        request: &DriveRequest,
    ) -> Option<DriveResponse> {
        let item = self.item(drive, id)?;
        match header(request, "If-Match") {
            Some(expected) if expected != etag_text(item) => {
                Some(error(412, Some("preconditionFailed")))
            }
            _ => None,
        }
    }

    fn item_call(
        &mut self,
        drive: usize,
        id: &str,
        method: Method,
        tail: &[&str],
        request: &DriveRequest,
    ) -> DriveResponse {
        if self.item(drive, id).is_none() {
            return error(404, Some("itemNotFound"));
        }
        let drive_id = self.drives[drive].id.clone();
        match (method, tail) {
            (Method::Get, []) => answer(
                200,
                item_json(&drive_id, self.item(drive, id).expect("checked")),
            ),
            (Method::Patch, []) | (Method::Delete, []) => {
                if let Some(refused) = self.precondition(drive, id, request) {
                    return refused;
                }
                let item = self.item_mut(drive, id).expect("checked");
                if method == Method::Delete {
                    if item.checked_out {
                        return error(423, Some("resourceLocked"));
                    }
                    self.drives[drive].items.retain(|i| i.id != id);
                    return answer(204, Value::Null);
                }
                if let DriveBody::Json(body) = &request.body
                    && let Some(name) = body.get("name").and_then(Value::as_str)
                {
                    item.name = name.to_owned();
                    item.etag += 1;
                }
                answer(
                    200,
                    item_json(&drive_id, self.item(drive, id).expect("checked")),
                )
            }
            (Method::Post, ["createUploadSession"]) => {
                if let Some(refused) = self.precondition(drive, id, request) {
                    return refused;
                }
                self.create_session(drive, Target::Replace(id.to_owned()), request)
            }
            (Method::Post, ["checkout"]) => {
                let item = self.item_mut(drive, id).expect("checked");
                if item.checked_out {
                    return error(423, Some("resourceLocked"));
                }
                item.checked_out = true;
                answer(204, Value::Null)
            }
            (Method::Post, ["discardCheckout"]) | (Method::Post, ["checkin"]) => {
                let item = self.item_mut(drive, id).expect("checked");
                if !item.checked_out {
                    return error(409, Some("notCheckedOut"));
                }
                item.checked_out = false;
                answer(204, Value::Null)
            }
            _ => error(404, Some("notFound")),
        }
    }

    fn create_session(
        &mut self,
        drive: usize,
        target: Target,
        request: &DriveRequest,
    ) -> DriveResponse {
        if let Target::New(name) = &target
            && self.drives[drive].items.iter().any(|i| &i.name == name)
        {
            return error(409, Some("nameAlreadyExists"));
        }
        self.counter += 1;
        let session = format!("s{}", self.counter);
        self.uploads.insert(
            session.clone(),
            Upload {
                drive: self.drives[drive].id.clone(),
                target,
                if_match: header(request, "If-Match").map(str::to_owned),
            },
        );
        answer(200, json!({"uploadUrl": format!("{UPLOAD_HOST}{session}")}))
    }

    fn upload(&mut self, session: &str, request: &DriveRequest) -> DriveResponse {
        match request.method {
            Method::Delete => {
                self.uploads.remove(session);
                answer(204, Value::Null)
            }
            Method::Put => {
                let DriveBody::Bytes(bytes) = &request.body else {
                    return error(400, Some("invalidRequest"));
                };
                let Some(upload) = self.uploads.remove(session) else {
                    return error(404, Some("itemNotFound"));
                };
                let drive = self
                    .drives
                    .iter()
                    .position(|d| d.id == upload.drive)
                    .expect("drive exists");
                match upload.target {
                    Target::New(name) => {
                        self.counter += 1;
                        let item = Item {
                            id: format!("stub-item-{}", self.counter),
                            name,
                            content: bytes.clone(),
                            etag: 1,
                            versions: 1,
                            checked_out: false,
                        };
                        let body = item_json(&upload.drive, &item);
                        self.drives[drive].items.push(item);
                        answer(201, body)
                    }
                    Target::Replace(id) => {
                        let Some(item) = self.item_mut(drive, &id) else {
                            return error(404, Some("itemNotFound"));
                        };
                        if let Some(expected) = &upload.if_match
                            && *expected != etag_text(item)
                        {
                            return error(412, Some("preconditionFailed"));
                        }
                        item.content = bytes.clone();
                        item.etag += 1;
                        item.versions += 1;
                        answer(
                            200,
                            item_json(&upload.drive, self.item(drive, &id).expect("present")),
                        )
                    }
                }
            }
            _ => error(405, Some("methodNotAllowed")),
        }
    }
}
