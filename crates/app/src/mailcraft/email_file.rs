//! "Email this file": a Teams file in a MailCraft draft, for chat file cards and the Files rail.
//!
//! Through MailCraft's control channel the file goes in by path. A download is fetched into a
//! private staging slot first (a file on this machine is used where it is), and the staged copy
//! is removed as soon as MailCraft has answered, whatever the answer. Without the channel the
//! file is saved to Downloads, a new message opens from a `mailto:` link without it, and the toast
//! says so. Teams never sends: the user sees the draft and sends it in MailCraft.

use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use gpui_kit::*;
use mailcraft_link::{
    AppStatus, Capabilities, ComposeOutcome, ControlClient, ControlError, Install,
    MAX_ATTACHMENT_BYTES, Staging, mailto_link,
};

use super::service::{MailCraft, MailCraftService, Started};
use super::world::OPEN_WAIT;
use super::{
    EmailFile, EmailLevel, EmailStep, FileFetch, FileSource, Reach, email_step, setup_card,
};
use crate::app_state::AppHandle;
use crate::downloads;
use crate::i18n::{tr, tr_with};
use crate::notice::{NoticeAction, short_error};

/// Whether "Email this file" is offered: once detection has answered, unless this build of
/// Teams cannot use MailCraft at all (the Flatpak build). A missing or too old MailCraft offers
/// it too; the click opens the setup card.
pub fn email_offered(cx: &App) -> bool {
    MailCraftService::get(cx)
        .is_some_and(|mailcraft| mailcraft.read(cx).model().email_level() != EmailLevel::None)
}

/// "Email this file": the setup card, the "too large" toast, a draft with the file attached, or
/// a new message without it.
pub fn email_file(req: EmailFile, window: &mut Window, cx: &mut App) {
    let Some(mailcraft) = MailCraftService::get(cx) else {
        return;
    };
    let service = mailcraft.read(cx);
    // The demo's MailCraft is not there: no process, no connection, no file, only the toast.
    if service.demo() {
        notice(tr("mailcraft.draft_opened"), None, cx);
        return;
    }
    let model = service.model();
    if model.email_level() == EmailLevel::None {
        return;
    }
    let client = service.client();
    let key_present = client.as_ref().is_some_and(ControlClient::key_present);
    let step = email_step(model, service.settings(), key_present, req.size);
    let known = match model.reach {
        Reach::Connected(capabilities) => Some(capabilities),
        _ => None,
    };
    let control_port = service
        .settings()
        .launch_with_control
        .then_some(service.settings().port);
    let (install, staging) = (service.install().cloned(), service.staging().cloned());
    match step {
        EmailStep::Setup => setup_card::open(window, cx),
        EmailStep::TooLarge => notice(tr("mailcraft.too_large"), None, cx),
        EmailStep::Mailto | EmailStep::Attach { .. } => {
            // Installed, so detection kept what it found.
            let Some(install) = install else {
                return;
            };
            // The draft opens in the tab, so the tab comes first, also from another window.
            if mailcraft.read(cx).opens_inside() {
                mailcraft.update(cx, |mailcraft, cx| mailcraft.bring_tab_to_front(cx));
                crate::main_window::show(cx);
            }
            match (step, client, staging) {
                (EmailStep::Attach { launch_first }, Some(client), Some(staging)) => {
                    let path = AttachPath {
                        install,
                        client,
                        staging,
                        known,
                        control_port,
                        mailcraft: mailcraft.downgrade(),
                    };
                    attach(req, launch_first, path, cx);
                }
                // Also without a settings folder to find the key file in, or a data folder to
                // stage in.
                _ => {
                    let folder = downloads::downloads_directory();
                    mailto(req, install, folder, control_port, cx)
                }
            }
        }
    }
}

/// What the attach path needs, as it was when the user clicked.
struct AttachPath {
    install: Install,
    client: ControlClient,
    staging: Staging,
    /// What MailCraft can do, when the service has asked already.
    known: Option<Capabilities>,
    /// The port when "Start MailCraft with its control channel" is on: every start, the
    /// `mailto:` hand-off's too, asks for the channel.
    control_port: Option<u16>,
    mailcraft: WeakEntity<MailCraft>,
}

/// Through the control channel: MailCraft gets the file by path in a new draft.
fn attach(req: EmailFile, launch_first: bool, path: AttachPath, cx: &mut App) {
    notice(
        tr_with("mailcraft.preparing", &[("name", req.name.as_str())]),
        None,
        cx,
    );
    cx.spawn(async move |cx| {
        match ready(&path, launch_first, cx).await {
            Ready::Open(capabilities) if capabilities.compose && capabilities.attach_path => {}
            Ready::Open(_) | Ready::NoChannel => {
                let folder = downloads::downloads_directory();
                cx.update(|cx| mailto(req, path.install, folder, path.control_port, cx));
                return;
            }
            Ready::StartFailed => return,
            Ready::Stop(reason) => {
                cx.update(|cx| notice(reason, None, cx));
                return;
            }
        }
        let prepared = cx.update(|cx| prepare(&req, &path.staging, cx));
        let attached = match prepared {
            Ok(prepared) => attach_prepared(prepared, &req.name, &path.staging, &path.client).await,
            Err(reason) => Attached::Failed(reason),
        };
        cx.update(|cx| notice(attached.text(), None, cx));
    })
    .detach();
}

/// How the attach path goes on once MailCraft was asked.
#[derive(Debug, PartialEq)]
enum Ready {
    Open(Capabilities),
    /// No usable control channel: the `mailto:` path.
    NoChannel,
    /// The start failed; the service detects MailCraft again and shows the setup card, or the
    /// error while MailCraft is still installed.
    StartFailed,
    /// Stop here, with this toast.
    Stop(String),
}

/// Starts MailCraft when asked to (or when its key file outlived it), waits up to 60 s for its
/// mailbox, and asks what it can do unless the service knows already.
async fn ready(path: &AttachPath, launch_first: bool, cx: &mut AsyncApp) -> Ready {
    let mut launch = launch_first;
    if !launch {
        let client = path.client.clone();
        match on_runtime(async move { open_now(&client).await }).await {
            Ok(()) => {}
            // MailCraft ended without removing its key file: start it again.
            Err(ControlError::NotRunning) if path.control_port.is_some() => launch = true,
            Err(error) => return stopped(error),
        }
    }
    if launch {
        let Ok(started) = path
            .mailcraft
            .update(cx, |mailcraft, cx| mailcraft.launch(cx))
        else {
            return Ready::StartFailed;
        };
        if let Some(ready) = after_start(started.await) {
            return ready;
        }
    }
    match path.known.filter(|_| !launch) {
        Some(capabilities) => Ready::Open(capabilities),
        None => {
            let client = path.client.clone();
            match on_runtime(async move { client.capabilities().await }).await {
                Ok(capabilities) => Ready::Open(capabilities),
                Err(error) => stopped(error),
            }
        }
    }
}

/// MailCraft answers with its mailbox open, or opens it within 60 s.
async fn open_now(client: &ControlClient) -> Result<(), ControlError> {
    match client.status().await {
        Ok(AppStatus::Open) => Ok(()),
        Ok(AppStatus::Opening) | Err(ControlError::StillOpening) => {
            client.wait_open(OPEN_WAIT).await
        }
        Err(error) => Err(error),
    }
}

/// Where a start leaves the attach path; `None` goes on to ask MailCraft what it can do.
fn after_start(started: Started) -> Option<Ready> {
    match started {
        Started::Failed => Some(Ready::StartFailed),
        // Started without the channel, or taken over by a MailCraft that runs without it.
        Started::WithoutControl => Some(Ready::NoChannel),
        Started::WithControl(Err(error)) => Some(stopped(error)),
        Started::WithControl(Ok(())) => None,
    }
}

/// Where a control-channel error leaves the attach path.
fn stopped(error: ControlError) -> Ready {
    match error {
        // Nothing listens, another program answers on the port, or MailCraft refused the key.
        ControlError::NotRunning | ControlError::Impostor | ControlError::Unauthorized => {
            Ready::NoChannel
        }
        ControlError::StillOpening | ControlError::Timeout => {
            Ready::Stop(tr("mailcraft.still_opening"))
        }
        error => Ready::Stop(short_error(&error)),
    }
}

/// Runs a control-channel call on the network runtime, where its socket lives.
async fn on_runtime<T: Send + 'static>(
    call: impl Future<Output = Result<T, ControlError>> + Send + 'static,
) -> Result<T, ControlError> {
    crate::runtime::spawn(call)
        .await
        .unwrap_or_else(|_| Err(ControlError::Io(io::ErrorKind::Interrupted.into())))
}

/// The file on its way to MailCraft.
enum Prepared {
    /// A file on this machine, where it is.
    Local(PathBuf),
    /// The download into a fresh staging slot (`<root>/<uuid>/<name>`).
    Staged {
        slot: PathBuf,
        download: Task<Result<PathBuf, String>>,
    },
}

/// Starts the download into a new staging slot; a local file stays where it is.
fn prepare(req: &EmailFile, staging: &Staging, cx: &mut App) -> Result<Prepared, String> {
    match &req.source {
        FileSource::Local(path) => Ok(Prepared::Local(path.clone())),
        FileSource::Fetch(fetch) => {
            let slot = staging
                .slot(&req.name)
                .map_err(|error| short_error(&error))?;
            Ok(Prepared::Staged {
                download: fetch(slot.clone(), cx),
                slot,
            })
        }
    }
}

/// MailCraft's side of the attach path: the control client, and a fake in the tests.
trait ComposeRunner {
    /// A new draft with `subject` and `file` attached, popped out and brought forward.
    fn compose(
        &self,
        subject: &str,
        file: &Path,
    ) -> Pin<Box<dyn Future<Output = Result<ComposeOutcome, ControlError>>>>;
}

impl ComposeRunner for ControlClient {
    fn compose(
        &self,
        subject: &str,
        file: &Path,
    ) -> Pin<Box<dyn Future<Output = Result<ComposeOutcome, ControlError>>>> {
        let (client, subject, files) = (self.clone(), subject.to_owned(), vec![file.to_owned()]);
        Box::pin(on_runtime(async move {
            client.compose_with_files(&subject, &files).await
        }))
    }
}

/// How the attach path ended.
#[derive(Debug, PartialEq, Eq)]
enum Attached {
    /// The draft is open in MailCraft with the file in it.
    Opened,
    TooLarge,
    StillOpening,
    /// The draft is open in MailCraft without the file; MailCraft's reason.
    AttachFailed(String),
    /// No draft: the download failed, or MailCraft refused or could not be reached.
    Failed(String),
}

impl Attached {
    fn text(&self) -> String {
        match self {
            Attached::Opened => tr("mailcraft.draft_opened"),
            Attached::TooLarge => tr("mailcraft.too_large"),
            Attached::StillOpening => tr("mailcraft.still_opening"),
            Attached::AttachFailed(detail) => {
                tr_with("mailcraft.attach_failed", &[("detail", detail.as_str())])
            }
            Attached::Failed(reason) => reason.clone(),
        }
    }
}

fn attached(answer: Result<ComposeOutcome, ControlError>) -> Attached {
    match answer {
        Ok(_) => Attached::Opened,
        Err(ControlError::AttachFailed { message, .. }) => {
            Attached::AttachFailed(short_error(&message))
        }
        Err(ControlError::StillOpening | ControlError::Timeout) => Attached::StillOpening,
        Err(error) => Attached::Failed(short_error(&error)),
    }
}

/// Hands the file to MailCraft once its size on disk is fine. A staged copy is released
/// whatever happened, as soon as its slot exists; a local file is never touched.
///
/// What the fetch callback reports is checked before anything is done to it: a regular file
/// directly in the slot it was given. A path anywhere else (or a link) is an error, it is not
/// changed, and the slot is discarded.
async fn attach_prepared(
    prepared: Prepared,
    name: &str,
    staging: &Staging,
    mailcraft: &dyn ComposeRunner,
) -> Attached {
    match prepared {
        Prepared::Local(path) => hand_over(&path, name, mailcraft).await,
        Prepared::Staged { slot, download } => {
            let fetched = download.await.and_then(|path| {
                let slot_folder = slot.parent().unwrap_or(Path::new(""));
                regular_file_in(&path, slot_folder).map_err(|error| short_error(&error))?;
                Ok(path)
            });
            let attached = match &fetched {
                Ok(path) => match make_private(path) {
                    Ok(()) => hand_over(path, name, mailcraft).await,
                    Err(error) => Attached::Failed(short_error(&error)),
                },
                Err(reason) => Attached::Failed(reason.clone()),
            };
            let removed = match &fetched {
                Ok(path) => staging.release(path),
                // A failed download leaves the empty slot, a misbehaving one whatever it left.
                Err(_) => staging.discard(&slot),
            };
            if let Err(error) = removed {
                log::warn!("MailCraft staging slot not removed, the next start sweeps it: {error}");
            }
            attached
        }
    }
}

/// `path` is a regular file (not a link) directly in `folder`.
fn regular_file_in(path: &Path, folder: &Path) -> io::Result<()> {
    let refused = |what: &str| io::Error::new(io::ErrorKind::PermissionDenied, what.to_owned());
    if !std::fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(refused("the download is not a regular file"));
    }
    let parent = path
        .parent()
        .ok_or_else(|| refused("the download has no folder"))?;
    if std::fs::canonicalize(parent)? != std::fs::canonicalize(folder)? {
        return Err(refused("the download is not in the folder it was given"));
    }
    Ok(())
}

/// Re-checks the size on disk, then asks MailCraft for the draft.
async fn hand_over(path: &Path, name: &str, mailcraft: &dyn ComposeRunner) -> Attached {
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() > MAX_ATTACHMENT_BYTES => Attached::TooLarge,
        Ok(_) => attached(mailcraft.compose(name, path).await),
        Err(error) => Attached::Failed(short_error(&error)),
    }
}

/// The download writes the copy like any download (0666 minus the umask); only the user may
/// read it by the time MailCraft is told where it is. Its 0700 slot keeps everyone else out
/// before that.
#[cfg(unix)]
fn make_private(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn make_private(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Without the control channel: the file is saved to `folder` (a local file stays where it is),
/// the detected MailCraft opens a new message from a `mailto:` link, which never carries the
/// file, and the toast says the file is not attached and where it is. MailCraft gets
/// `control_port` with the link, so a fresh start keeps its control channel. When MailCraft does
/// not take the link, the toast says so and where the file is, and detection runs again (the
/// setup card opens if MailCraft is gone).
fn mailto(
    req: EmailFile,
    install: Install,
    folder: PathBuf,
    control_port: Option<u16>,
    cx: &mut App,
) {
    let link = mailto_link(&req.name);
    let EmailFile { name, source, .. } = req;
    cx.spawn(async move |cx| {
        let saved = match source {
            FileSource::Local(path) => Ok(path),
            FileSource::Fetch(fetch) => {
                cx.update(|cx| {
                    notice(
                        tr_with("mailcraft.preparing", &[("name", name.as_str())]),
                        None,
                        cx,
                    )
                });
                save_to_folder(&fetch, &name, &folder, cx).await
            }
        };
        let path = match saved {
            Ok(path) => path,
            Err(reason) => {
                cx.update(|cx| notice(reason, None, cx));
                return;
            }
        };
        let handed = cx
            .update(|cx| open_link(install, link, control_port, cx))
            .await;
        cx.update(|cx| match handed {
            Ok(()) => notice(fallback_message(&path), Some(show_in_folder(path)), cx),
            Err(error) => {
                log::warn!("MailCraft did not take the new message: {error}");
                let detail = short_error(&error);
                let file = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let folder = folder_name(&path);
                let text = tr_with(
                    "mailcraft.hand_off_failed",
                    &[("detail", &detail), ("name", &file), ("folder", &folder)],
                );
                notice(text, Some(show_in_folder(path)), cx);
                if let Some(mailcraft) = MailCraftService::get(cx) {
                    mailcraft.update(cx, |mailcraft, cx| mailcraft.hand_off_failed(cx));
                }
            }
        });
    })
    .detach();
}

/// Opens a new message for the link: in the tab where MailCraft opens inside Teams, else in
/// MailCraft's own window.
fn open_link(
    install: Install,
    link: String,
    control_port: Option<u16>,
    cx: &mut App,
) -> Task<io::Result<()>> {
    if let Some(mailcraft) = MailCraftService::get(cx)
        && mailcraft.read(cx).opens_inside()
    {
        mailcraft.update(cx, |mailcraft, cx| mailcraft.open_link_inside(link, cx));
        return Task::ready(Ok(()));
    }
    cx.background_spawn(async move { mailcraft_link::open_mailto(&install, &link, control_port) })
}

/// The most numbered names tried (`name (1)`, `name (2)`, ...) before the folder counts as full.
const PUBLISH_ATTEMPTS: usize = 10_000;

/// Downloads the file into a private folder inside `folder` and then gives it its name there,
/// the first free one of the usual numbering. The download never writes to a name in `folder`
/// itself, so a file that appears there meanwhile (or a link, even a dangling one) is never
/// replaced or followed.
async fn save_to_folder(
    fetch: &FileFetch,
    name: &str,
    folder: &Path,
    cx: &mut AsyncApp,
) -> Result<PathBuf, String> {
    let file_name = downloads::numbered_name(&downloads::safe_file_name(name), 0);
    let staged = {
        let (folder, file_name) = (folder.to_owned(), file_name.clone());
        cx.background_executor()
            .spawn(async move { stage_in(&folder, &file_name) })
            .await
    };
    let (staging, target) = staged.map_err(|error| short_error(&error))?;
    let fetched = cx.update(|cx| fetch(target, cx)).await;
    let folder = folder.to_owned();
    cx.background_executor()
        .spawn(async move { publish(staging, fetched, &folder, &file_name) })
        .await
}

/// A fresh private folder in `folder`, and the path for `file_name` in it.
fn stage_in(folder: &Path, file_name: &str) -> io::Result<(tempfile::TempDir, PathBuf)> {
    std::fs::create_dir_all(folder)?;
    let staging = tempfile::Builder::new()
        .prefix(".mailcraft-")
        .tempdir_in(folder)?;
    let target = staging.path().join(file_name);
    Ok((staging, target))
}

/// Links the downloaded file into `folder` under the first free name and removes the private
/// folder either way. A link fails when the name is taken, whatever is there, so nothing is
/// ever replaced. Where the file system cannot link, the user gets the error and no message.
fn publish(
    staging: tempfile::TempDir,
    fetched: Result<PathBuf, String>,
    folder: &Path,
    file_name: &str,
) -> Result<PathBuf, String> {
    let published = fetched.and_then(|downloaded| {
        regular_file_in(&downloaded, staging.path()).map_err(|error| short_error(&error))?;
        for number in 0..PUBLISH_ATTEMPTS {
            let candidate = folder.join(downloads::numbered_name(file_name, number));
            match std::fs::hard_link(&downloaded, &candidate) {
                Ok(()) => return Ok(candidate),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(short_error(&error)),
            }
        }
        Err(short_error(&io::Error::other("no free file name")))
    });
    if let Err(error) = staging.close() {
        log::warn!("MailCraft download folder not removed: {error}");
    }
    published
}

/// The toast after the `mailto:` hand-off: no attachment, and the folder the file is in.
fn fallback_message(path: &Path) -> String {
    tr_with(
        "mailcraft.fallback_no_attach",
        &[("folder", folder_name(path).as_str())],
    )
}

/// The name of the folder `path` is in, as a toast shows it.
fn folder_name(path: &Path) -> String {
    path.parent()
        .map(|folder| match folder.file_name() {
            Some(name) => name.to_string_lossy().into_owned(),
            None => folder.display().to_string(),
        })
        .unwrap_or_default()
}

/// [Show in folder]: the file manager at the file.
fn show_in_folder(path: PathBuf) -> NoticeAction {
    NoticeAction::new(&tr("mailcraft.show_in_folder"), move |_, _| {
        downloads::reveal_in_file_manager(&path)
    })
}

/// A toast on the main window.
pub(super) fn notice(text: String, action: Option<NoticeAction>, cx: &mut App) {
    let Some(app) = cx.try_global::<AppHandle>().map(|handle| handle.0.clone()) else {
        return;
    };
    app.update(cx, |state, cx| state.raise_notice(text, action, cx));
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use gpui_kit::{
        AppContext as _, Context, Entity, IntoElement, Render, Task, TestAppContext, Window, div,
    };
    use mailcraft_link::{ComposeOutcome, ControlError, Install, Launch, Staging, Version};
    use store::Store;

    use super::{
        Attached, ComposeRunner, EmailFile, FileSource, Prepared, Ready, after_start,
        attach_prepared, email_file, fallback_message, mailto, stopped,
    };
    use crate::app_state::{AppHandle, AppState, Mode};
    use crate::mailcraft::service::Started;

    /// MailCraft refuses a larger attachment: 64 MiB.
    const LIMIT: u64 = 64 * 1024 * 1024;
    const PDF: &[u8] = b"%PDF-1.7 invented";

    /// MailCraft as a test scripts it: at most one answer, and what it was handed.
    struct FakeMailCraft {
        answer: RefCell<Option<Result<ComposeOutcome, ControlError>>>,
        handed: RefCell<Vec<Handed>>,
    }

    /// A file as MailCraft found it when it was handed over.
    struct Handed {
        subject: String,
        path: PathBuf,
        bytes: Option<Vec<u8>>,
        file: Option<std::fs::Metadata>,
        folder: Option<std::fs::Metadata>,
    }

    impl FakeMailCraft {
        fn answering(answer: Result<ComposeOutcome, ControlError>) -> Self {
            FakeMailCraft {
                answer: RefCell::new(Some(answer)),
                handed: RefCell::default(),
            }
        }

        /// A MailCraft the test expects never to be asked.
        fn unasked() -> Self {
            FakeMailCraft {
                answer: RefCell::new(None),
                handed: RefCell::default(),
            }
        }
    }

    impl ComposeRunner for FakeMailCraft {
        fn compose(
            &self,
            subject: &str,
            file: &Path,
        ) -> Pin<Box<dyn Future<Output = Result<ComposeOutcome, ControlError>>>> {
            self.handed.borrow_mut().push(Handed {
                subject: subject.to_owned(),
                path: file.to_path_buf(),
                bytes: std::fs::read(file).ok(),
                file: std::fs::metadata(file).ok(),
                folder: file
                    .parent()
                    .and_then(|folder| std::fs::metadata(folder).ok()),
            });
            let answer = self
                .answer
                .borrow_mut()
                .take()
                .expect("MailCraft was asked, or asked twice");
            Box::pin(async move { answer })
        }
    }

    fn opened() -> Result<ComposeOutcome, ControlError> {
        Ok(ComposeOutcome {
            compose_id: 1,
            attached: vec!["Plan.pdf".to_owned()],
            popped_out: true,
        })
    }

    fn attach_failed() -> Result<ComposeOutcome, ControlError> {
        Err(ControlError::AttachFailed {
            compose_id: 4,
            message: "Plan.pdf could not be read".to_owned(),
        })
    }

    /// A staging area of its own, and its root.
    fn staging() -> (tempfile::TempDir, Staging, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("mailcraft-outgoing");
        (dir, Staging::new(root.clone()), root)
    }

    /// The slots left in the staging root.
    fn slots(root: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(root)
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default()
    }

    /// A download as `save_file` leaves it: the bytes at the target, readable like any download.
    fn downloaded(target: &Path, bytes: &[u8]) -> Task<Result<PathBuf, String>> {
        std::fs::write(target, bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(target, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        Task::ready(Ok(target.to_path_buf()))
    }

    /// `Plan.pdf` downloaded into a fresh slot.
    fn staged(staging: &Staging) -> (PathBuf, Prepared) {
        let slot = staging.slot("Plan.pdf").unwrap();
        let download = downloaded(&slot, PDF);
        (slot.clone(), Prepared::Staged { slot, download })
    }

    #[test]
    fn fallback_toast_names_downloads_and_says_no_attachment() {
        let _guard = crate::i18n::locale_test_lock();
        app_base::ui_locale::apply_locale("en");
        assert_eq!(
            fallback_message(Path::new("/srv/teams/Downloads/Plan (1).pdf")),
            "MailCraft can't take files from Teams right now, so the message was opened without \
             the attachment. The file is in Downloads."
        );
    }

    /// Where a control-channel error leaves the attach path: no usable channel falls back to
    /// `mailto:`, a MailCraft that is still opening says so, anything else stops with its reason.
    #[test]
    fn control_errors_route_to_mailto_still_opening_or_stop() {
        let _guard = crate::i18n::locale_test_lock();
        app_base::ui_locale::apply_locale("en");
        let still_opening =
            || Ready::Stop("MailCraft is still opening. Try again in a moment.".into());
        let stop = |error: ControlError| Ready::Stop(crate::notice::short_error(&error));
        let errors: [(fn() -> ControlError, Ready); 10] = [
            (|| ControlError::NotRunning, Ready::NoChannel),
            (|| ControlError::Impostor, Ready::NoChannel),
            (|| ControlError::Unauthorized, Ready::NoChannel),
            (|| ControlError::StillOpening, still_opening()),
            (|| ControlError::Timeout, still_opening()),
            (
                || ControlError::Refused("13 messages are open for writing".into()),
                Ready::Stop("13 messages are open for writing".into()),
            ),
            (
                || ControlError::LineTooLong,
                stop(ControlError::LineTooLong),
            ),
            (
                || ControlError::Protocol("a reply was not JSON".into()),
                stop(ControlError::Protocol("a reply was not JSON".into())),
            ),
            (
                || ControlError::Io(std::io::ErrorKind::BrokenPipe.into()),
                stop(ControlError::Io(std::io::ErrorKind::BrokenPipe.into())),
            ),
            (
                || ControlError::AttachFailed {
                    compose_id: 3,
                    message: "unreadable".into(),
                },
                Ready::Stop("unreadable".into()),
            ),
        ];
        for (error, ready) in errors {
            let label = format!("{:?}", error());
            assert_eq!(stopped(error()), ready, "stopped({label})");
            assert_eq!(
                after_start(Started::WithControl(Err(error()))),
                Some(ready),
                "after_start({label})"
            );
        }
    }

    /// How a start leaves the attach path.
    #[test]
    fn a_start_routes_to_the_start_failure_mailto_or_on() {
        assert_eq!(after_start(Started::Failed), Some(Ready::StartFailed));
        assert_eq!(after_start(Started::WithoutControl), Some(Ready::NoChannel));
        assert_eq!(after_start(Started::WithControl(Ok(()))), None);
    }

    #[tokio::test]
    async fn release_runs_after_success_and_after_attach_error() {
        let answers = [
            (opened(), Attached::Opened),
            (
                attach_failed(),
                Attached::AttachFailed("Plan.pdf could not be read".to_owned()),
            ),
        ];
        for (answer, expected) in answers {
            let (_dir, staging, root) = staging();
            let (slot, prepared) = staged(&staging);
            let mailcraft = FakeMailCraft::answering(answer);
            let attached = attach_prepared(prepared, "Plan.pdf", &staging, &mailcraft).await;
            assert_eq!(attached, expected);
            let handed = mailcraft.handed.borrow();
            assert_eq!(handed.len(), 1);
            assert_eq!(handed[0].subject, "Plan.pdf");
            assert_eq!(handed[0].path, slot);
            assert_eq!(handed[0].bytes.as_deref(), Some(PDF));
            assert_eq!(slots(&root), Vec::<PathBuf>::new(), "{expected:?}");
        }
    }

    #[tokio::test]
    async fn release_runs_whatever_else_mailcraft_answers() {
        let answers = [
            (Err(ControlError::StillOpening), Attached::StillOpening),
            (Err(ControlError::Timeout), Attached::StillOpening),
            (
                Err(ControlError::Refused(
                    "13 messages are open for writing".to_owned(),
                )),
                Attached::Failed("13 messages are open for writing".to_owned()),
            ),
            (
                Err(ControlError::NotRunning),
                Attached::Failed(ControlError::NotRunning.to_string()),
            ),
        ];
        for (answer, expected) in answers {
            let (_dir, staging, root) = staging();
            let (_, prepared) = staged(&staging);
            let mailcraft = FakeMailCraft::answering(answer);
            let attached = attach_prepared(prepared, "Plan.pdf", &staging, &mailcraft).await;
            assert_eq!(attached, expected);
            assert_eq!(mailcraft.handed.borrow().len(), 1);
            assert_eq!(slots(&root), Vec::<PathBuf>::new(), "{expected:?}");
        }
    }

    #[tokio::test]
    async fn a_failed_download_releases_its_slot_and_reaches_no_mailcraft() {
        let (_dir, staging, root) = staging();
        let slot = staging.slot("Plan.pdf").unwrap();
        let prepared = Prepared::Staged {
            slot,
            download: Task::ready(Err("The download failed".to_owned())),
        };
        let mailcraft = FakeMailCraft::unasked();
        let attached = attach_prepared(prepared, "Plan.pdf", &staging, &mailcraft).await;
        assert_eq!(attached, Attached::Failed("The download failed".to_owned()));
        assert!(mailcraft.handed.borrow().is_empty());
        assert_eq!(slots(&root), Vec::<PathBuf>::new());
    }

    #[tokio::test]
    async fn local_source_is_never_released() {
        let (dir, staging, root) = staging();
        let local = dir.path().join("Plan.pdf");
        std::fs::write(&local, PDF).unwrap();
        for answer in [opened(), attach_failed(), Err(ControlError::StillOpening)] {
            let mailcraft = FakeMailCraft::answering(answer);
            attach_prepared(
                Prepared::Local(local.clone()),
                "Plan.pdf",
                &staging,
                &mailcraft,
            )
            .await;
            assert_eq!(mailcraft.handed.borrow()[0].path, local);
            assert_eq!(std::fs::read(&local).unwrap(), PDF);
        }
        assert!(!root.exists(), "a local file needs no staging");
    }

    #[tokio::test]
    async fn size_after_fetch_over_limit_releases_and_reports_too_large() {
        let (_dir, staging, root) = staging();
        let slot = staging.slot("Huge.bin").unwrap();
        std::fs::File::create(&slot)
            .unwrap()
            .set_len(LIMIT + 1)
            .unwrap();
        let prepared = Prepared::Staged {
            slot: slot.clone(),
            download: Task::ready(Ok(slot)),
        };
        let mailcraft = FakeMailCraft::unasked();
        let attached = attach_prepared(prepared, "Huge.bin", &staging, &mailcraft).await;
        assert_eq!(attached, Attached::TooLarge);
        assert!(mailcraft.handed.borrow().is_empty());
        assert_eq!(slots(&root), Vec::<PathBuf>::new());
    }

    #[tokio::test]
    async fn a_local_file_over_the_limit_is_too_large_and_kept() {
        let (dir, staging, _root) = staging();
        let local = dir.path().join("Huge.bin");
        std::fs::File::create(&local)
            .unwrap()
            .set_len(LIMIT + 1)
            .unwrap();
        let mailcraft = FakeMailCraft::unasked();
        let attached = attach_prepared(
            Prepared::Local(local.clone()),
            "Huge.bin",
            &staging,
            &mailcraft,
        )
        .await;
        assert_eq!(attached, Attached::TooLarge);
        assert_eq!(std::fs::metadata(&local).unwrap().len(), LIMIT + 1);
    }

    /// Ruling R11: only the user can read the copy by the time MailCraft is told where it is.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_staged_copy_is_private_when_mailcraft_gets_it() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, staging, _root) = staging();
        let (_, prepared) = staged(&staging);
        let mailcraft = FakeMailCraft::answering(opened());
        attach_prepared(prepared, "Plan.pdf", &staging, &mailcraft).await;
        let handed = mailcraft.handed.borrow();
        let mode = |meta: &Option<std::fs::Metadata>| meta.as_ref().unwrap().permissions().mode();
        assert_eq!(mode(&handed[0].file) & 0o777, 0o600);
        assert_eq!(mode(&handed[0].folder) & 0o777, 0o700);
    }

    /// What a fetch callback that went wrong could report: a file outside its slot, or in
    /// another slot. Neither is touched, not even its mode, and the slot is released.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_fetch_result_outside_its_slot_is_refused_and_left_alone() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, staging, _root) = staging();
        let foreign = dir.path().join("Documents.txt");
        std::fs::write(&foreign, b"mine").unwrap();
        std::fs::set_permissions(&foreign, std::fs::Permissions::from_mode(0o644)).unwrap();
        let neighbour = staging.slot("Other.pdf").unwrap();
        std::fs::write(&neighbour, PDF).unwrap();
        for returned in [foreign.clone(), neighbour.clone()] {
            let slot = staging.slot("Plan.pdf").unwrap();
            let prepared = Prepared::Staged {
                slot: slot.clone(),
                download: Task::ready(Ok(returned)),
            };
            let mailcraft = FakeMailCraft::unasked();
            let attached = attach_prepared(prepared, "Plan.pdf", &staging, &mailcraft).await;
            assert!(matches!(attached, Attached::Failed(_)), "{attached:?}");
            assert!(mailcraft.handed.borrow().is_empty());
            assert!(!slot.parent().unwrap().exists(), "the slot was kept");
        }
        assert_eq!(std::fs::read(&foreign).unwrap(), b"mine");
        let mode = std::fs::metadata(&foreign).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644, "the foreign file was chmodded");
        assert_eq!(
            std::fs::read(&neighbour).unwrap(),
            PDF,
            "another slot was released"
        );
    }

    /// A link in the slot is not followed: its target is not chmodded or handed over.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_in_the_slot_is_refused_and_its_target_left_alone() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, staging, root) = staging();
        let foreign = dir.path().join("Documents.txt");
        std::fs::write(&foreign, b"mine").unwrap();
        std::fs::set_permissions(&foreign, std::fs::Permissions::from_mode(0o644)).unwrap();
        let slot = staging.slot("Plan.pdf").unwrap();
        std::os::unix::fs::symlink(&foreign, &slot).unwrap();
        let prepared = Prepared::Staged {
            slot: slot.clone(),
            download: Task::ready(Ok(slot)),
        };
        let mailcraft = FakeMailCraft::unasked();
        let attached = attach_prepared(prepared, "Plan.pdf", &staging, &mailcraft).await;
        assert!(matches!(attached, Attached::Failed(_)), "{attached:?}");
        assert!(mailcraft.handed.borrow().is_empty());
        assert_eq!(std::fs::read(&foreign).unwrap(), b"mine");
        let mode = std::fs::metadata(&foreign).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644, "the link's target was chmodded");
        assert_eq!(slots(&root), Vec::<PathBuf>::new());
    }

    struct Blank;

    impl Render for Blank {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    /// The app state the toasts go to.
    fn app_with_notices(cx: &mut TestAppContext) -> Entity<AppState> {
        cx.update(gpui_kit::init);
        let store = Arc::new(Store::open_in_memory().unwrap());
        let app = cx.update(|cx| cx.new(|_| AppState::new(store, Mode::default())));
        cx.update(|cx| cx.set_global(AppHandle(app.clone())));
        app
    }

    /// The toast's text and its button's label.
    fn toast(app: &Entity<AppState>, cx: &mut TestAppContext) -> Option<(String, Option<String>)> {
        app.read_with(cx, |state, _| {
            state.notice.as_ref().map(|notice| {
                let label = notice.action.as_ref().map(|action| action.label.clone());
                (notice.text.clone(), label)
            })
        })
    }

    #[gpui_kit::test]
    fn the_demo_says_draft_opened_and_touches_nothing(cx: &mut TestAppContext) {
        let app = app_with_notices(cx);
        let store = Arc::new(Store::open_in_memory().unwrap());
        cx.update(|cx| super::super::service::install(store, true, cx));
        let fetched = Rc::new(Cell::new(false));
        let fetch = fetched.clone();
        let request = EmailFile {
            name: "Plan.pdf".to_owned(),
            size: Some(PDF.len() as u64),
            source: FileSource::Fetch(Rc::new(move |_, _| {
                fetch.set(true);
                Task::ready(Err("the demo downloads nothing".to_owned()))
            })),
        };
        let (_, window) = cx.add_window_view(|_, _| Blank);
        window.update(|window, cx| email_file(request, window, cx));
        window.run_until_parked();
        assert!(!fetched.get(), "the demo fetched the file");
        assert_eq!(
            toast(&app, cx),
            Some(("Draft opened in MailCraft".to_owned(), None))
        );
    }

    /// A `mailcraft` that writes the arguments it got to `arguments` and does nothing else.
    #[cfg(unix)]
    fn recording_mailcraft(dir: &Path) -> (Install, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("mailcraft");
        let arguments = dir.join("arguments");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{0}.part' && mv '{0}.part' '{0}'\n",
                arguments.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let install = Install {
            launch: Launch::Native(script),
            cli: None,
            version: Version(0, 18, 0),
        };
        (install, arguments)
    }

    /// Waits until the recording `mailcraft` ran and the toast is up.
    #[cfg(unix)]
    fn handed_over(
        arguments: &Path,
        app: &Entity<AppState>,
        cx: &mut TestAppContext,
    ) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            if let Ok(text) = std::fs::read_to_string(arguments)
                && toast(app, cx).is_some()
            {
                return text.lines().map(str::to_owned).collect();
            }
            assert!(
                Instant::now() < deadline,
                "MailCraft was not handed the link"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Without the control channel: the detected MailCraft gets the `mailto:` link and nothing
    /// else, the file is saved to Downloads and stays there, and the toast says it is not attached.
    #[cfg(unix)]
    #[gpui_kit::test]
    fn mailto_hands_over_only_the_link_and_keeps_the_saved_file(cx: &mut TestAppContext) {
        let app = app_with_notices(cx);
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let downloads = dir.path().join("Downloads");
        std::fs::create_dir(&downloads).unwrap();
        let (install, arguments) = recording_mailcraft(dir.path());
        let request = EmailFile {
            name: "Plan & notes.pdf".to_owned(),
            size: Some(PDF.len() as u64),
            source: FileSource::Fetch(Rc::new(|target, _| downloaded(&target, PDF))),
        };
        cx.update(|cx| mailto(request, install.clone(), downloads.clone(), None, cx));
        assert_eq!(
            handed_over(&arguments, &app, cx),
            ["mailto:?subject=Plan%20%26%20notes.pdf"]
        );
        assert_eq!(
            std::fs::read(downloads.join("Plan & notes.pdf")).unwrap(),
            PDF
        );
        assert_eq!(
            toast(&app, cx),
            Some((
                fallback_message(&downloads.join("Plan & notes.pdf")),
                Some("Show in folder".to_owned())
            ))
        );

        // A file on this machine goes nowhere and stays as it is.
        std::fs::remove_file(&arguments).unwrap();
        app.update(cx, |state, cx| state.dismiss_notice(cx));
        let documents = dir.path().join("Documents");
        std::fs::create_dir(&documents).unwrap();
        let local = documents.join("Report.pdf");
        std::fs::write(&local, PDF).unwrap();
        let request = EmailFile {
            name: "Report.pdf".to_owned(),
            size: None,
            source: FileSource::Local(local.clone()),
        };
        cx.update(|cx| mailto(request, install, downloads.clone(), None, cx));
        assert_eq!(
            handed_over(&arguments, &app, cx),
            ["mailto:?subject=Report.pdf"]
        );
        assert_eq!(std::fs::read(&local).unwrap(), PDF);
        assert!(!downloads.join("Report.pdf").exists());
        assert_eq!(
            toast(&app, cx).map(|(text, _)| text),
            Some(fallback_message(&local))
        );
    }

    /// MailCraft did not take the link after the file was saved: the toast says so, names the
    /// saved file and its folder, and offers [Show in folder].
    #[cfg(unix)]
    #[gpui_kit::test]
    fn a_failed_hand_off_names_the_saved_file(cx: &mut TestAppContext) {
        let app = app_with_notices(cx);
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let downloads = dir.path().join("Downloads");
        std::fs::create_dir(&downloads).unwrap();
        let install = Install {
            launch: Launch::Native(dir.path().join("gone").join("mailcraft")),
            cli: None,
            version: Version(0, 18, 0),
        };
        let request = EmailFile {
            name: "Plan.pdf".to_owned(),
            size: Some(PDF.len() as u64),
            source: FileSource::Fetch(Rc::new(|target, _| downloaded(&target, PDF))),
        };
        cx.update(|cx| mailto(request, install, downloads.clone(), None, cx));
        let deadline = Instant::now() + Duration::from_secs(10);
        while toast(&app, cx).is_none_or(|(text, _)| text.starts_with("Preparing")) {
            cx.run_until_parked();
            assert!(Instant::now() < deadline, "no toast after the hand-off");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(std::fs::read(downloads.join("Plan.pdf")).unwrap(), PDF);
        let (text, label) = toast(&app, cx).unwrap();
        assert!(
            text.starts_with("MailCraft did not open a new message ("),
            "{text}"
        );
        assert!(text.ends_with("). Plan.pdf is in Downloads."), "{text}");
        assert_eq!(label.as_deref(), Some("Show in folder"));
    }

    /// Names that appear in Downloads while the file is being fetched: a file, and a link
    /// pointing nowhere. The download goes beside them and replaces neither.
    #[cfg(unix)]
    #[gpui_kit::test]
    fn the_saved_file_never_replaces_what_appeared_in_downloads_meanwhile(cx: &mut TestAppContext) {
        let app = app_with_notices(cx);
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let downloads = dir.path().join("Downloads");
        std::fs::create_dir(&downloads).unwrap();
        let (install, arguments) = recording_mailcraft(dir.path());
        let outside = dir.path().join("outside.txt");
        let request = EmailFile {
            name: "Plan.pdf".to_owned(),
            size: Some(PDF.len() as u64),
            source: FileSource::Fetch(Rc::new({
                let (downloads, outside) = (downloads.clone(), outside.clone());
                move |target, _| {
                    std::fs::write(downloads.join("Plan.pdf"), b"theirs").unwrap();
                    std::os::unix::fs::symlink(&outside, downloads.join("Plan (1).pdf")).unwrap();
                    downloaded(&target, PDF)
                }
            })),
        };
        cx.update(|cx| mailto(request, install, downloads.clone(), None, cx));
        assert_eq!(
            handed_over(&arguments, &app, cx),
            ["mailto:?subject=Plan.pdf"]
        );
        assert_eq!(
            std::fs::read(downloads.join("Plan.pdf")).unwrap(),
            b"theirs"
        );
        assert!(
            std::fs::symlink_metadata(downloads.join("Plan (1).pdf"))
                .unwrap()
                .is_symlink()
        );
        assert!(!outside.exists(), "the link was followed");
        assert_eq!(std::fs::read(downloads.join("Plan (2).pdf")).unwrap(), PDF);
        let mut names: Vec<String> = std::fs::read_dir(&downloads)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["Plan (1).pdf", "Plan (2).pdf", "Plan.pdf"]);
        assert_eq!(
            toast(&app, cx).map(|(text, _)| text),
            Some(fallback_message(&downloads.join("Plan (2).pdf")))
        );
    }

    /// A fetch callback that reports a file somewhere else saved nothing: the user gets the
    /// error, MailCraft is not asked to open a message, and that file stays where it is.
    #[cfg(unix)]
    #[gpui_kit::test]
    fn a_fetch_result_outside_its_folder_is_an_error_and_opens_no_message(cx: &mut TestAppContext) {
        let app = app_with_notices(cx);
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let downloads = dir.path().join("Downloads");
        std::fs::create_dir(&downloads).unwrap();
        let (install, arguments) = recording_mailcraft(dir.path());
        let foreign = dir.path().join("Report.pdf");
        std::fs::write(&foreign, PDF).unwrap();
        let request = EmailFile {
            name: "Plan.pdf".to_owned(),
            size: None,
            source: FileSource::Fetch(Rc::new({
                let foreign = foreign.clone();
                move |_, _| Task::ready(Ok(foreign.clone()))
            })),
        };
        cx.update(|cx| mailto(request, install, downloads.clone(), None, cx));
        let deadline = Instant::now() + Duration::from_secs(10);
        while toast(&app, cx).is_none_or(|(text, _)| text.starts_with("Preparing")) {
            cx.run_until_parked();
            assert!(Instant::now() < deadline, "no error was shown");
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(300));
        cx.run_until_parked();
        assert!(!arguments.exists(), "a message was opened");
        assert_eq!(std::fs::read(&foreign).unwrap(), PDF);
        assert_eq!(std::fs::read_dir(&downloads).unwrap().count(), 0);
        assert_ne!(
            toast(&app, cx).map(|(text, _)| text),
            Some(fallback_message(&foreign))
        );
    }
}
