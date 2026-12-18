//! The Teams bridge card's view model: when the switch works, which setting
//! the bridge holds, what turning it off says, and which open sessions a
//! change restarts.

use omp::{APPROVAL_MODE_KEY, Restored};
use state::omp::{BridgeChange, BridgeModel, BridgeNotice, BridgePhase, OpenSession};

fn held() -> Vec<String> {
    vec![APPROVAL_MODE_KEY.to_owned()]
}

fn open(id: &str, busy: bool, pinned: bool) -> OpenSession {
    OpenSession {
        id: id.to_owned(),
        busy,
        pinned,
    }
}

#[test]
fn turning_on_needs_the_teams_mcp_server_and_locks_the_approval_mode() {
    let mut model = BridgeModel::new(false, Vec::new());
    assert_eq!(model.phase(), BridgePhase::Off);
    assert!(!model.switch_on());
    // The app's MCP server is off: nothing for omp to reach.
    assert!(model.server_off());
    assert!(!model.can_toggle());
    assert!(!model.begin(true));
    model.set_server_running(true);
    assert!(model.can_toggle());
    assert!(!model.is_locked(APPROVAL_MODE_KEY));
    assert!(model.begin(true));
    assert_eq!(model.phase(), BridgePhase::TurningOn);
    assert!(model.switch_on());
    // One change at a time.
    assert!(!model.can_toggle());
    assert!(!model.begin(true));
    assert!(!model.begin(false));
    model.finish(true, held(), Ok(None));
    assert_eq!(model.phase(), BridgePhase::On);
    assert!(model.is_locked(APPROVAL_MODE_KEY));
    assert!(!model.is_locked("tools.approval"));
    assert_eq!(model.locked_keys(), held());
    // Off works even when the server stopped meanwhile.
    model.set_server_running(false);
    assert!(model.can_toggle());
    assert!(model.begin(false));
    assert_eq!(model.phase(), BridgePhase::TurningOff);
    assert!(!model.switch_on());
}

#[test]
fn turning_off_says_which_approval_mode_came_back() {
    let mut model = BridgeModel::new(true, held());
    assert!(model.begin(false));
    model.finish(
        false,
        Vec::new(),
        Ok(Some(Restored::Previous("write".to_owned()))),
    );
    assert_eq!(model.phase(), BridgePhase::Off);
    assert!(!model.is_locked(APPROVAL_MODE_KEY));
    assert_eq!(
        model.notice(),
        Some(&BridgeNotice::Restored("write".to_owned()))
    );
    // `yolo` before: the asking mode stays, and the card says so.
    let mut model = BridgeModel::new(true, held());
    model.set_server_running(true);
    assert!(model.begin(false));
    model.finish(
        false,
        Vec::new(),
        Ok(Some(Restored::KeptAsking {
            was: Some("yolo".to_owned()),
        })),
    );
    assert_eq!(
        model.notice(),
        Some(&BridgeNotice::KeptAsking {
            was: Some("yolo".to_owned())
        })
    );
    // A new change clears the old notice.
    assert!(model.begin(true));
    assert_eq!(model.notice(), None);
}

#[test]
fn a_failed_change_shows_why_and_keeps_what_the_bridge_reports() {
    let mut model = BridgeModel::new(false, Vec::new());
    model.set_server_running(true);
    assert!(model.begin(true));
    // The bridge kept the intent (and the lock) though registering failed.
    model.finish(true, held(), Err("mcp.json is a folder".to_owned()));
    assert_eq!(model.phase(), BridgePhase::On);
    assert_eq!(model.error(), Some("mcp.json is a folder"));
    assert!(model.is_locked(APPROVAL_MODE_KEY));
    // Turning off is the way out; trying clears the error.
    assert!(model.begin(false));
    assert_eq!(model.error(), None);
    // The registration went but the mode did not come back: still held.
    model.finish(false, held(), Err("omp config set failed".to_owned()));
    assert_eq!(model.phase(), BridgePhase::Off);
    assert!(model.is_locked(APPROVAL_MODE_KEY));
}

#[test]
fn outside_changes_to_the_approval_mode_are_reported() {
    let mut model = BridgeModel::new(true, held());
    model.reasserted();
    assert_eq!(model.notice(), Some(&BridgeNotice::Reasserted));
    model.overridden("overlay".to_owned());
    assert_eq!(
        model.notice(),
        Some(&BridgeNotice::Overridden("overlay".to_owned()))
    );
}

#[test]
fn a_change_restarts_the_sessions_it_concerns() {
    let sessions = [
        open("idle-without", false, false),
        open("busy-without", true, false),
        open("idle-with", false, true),
        open("busy-with", true, true),
    ];
    // On: sessions without the Teams tools gain them, a running turn is left alone.
    assert_eq!(
        BridgeModel::sessions_to_restart(BridgeChange::On, &sessions),
        ["idle-without"]
    );
    // Off: every session that has them loses them now, running or not.
    assert_eq!(
        BridgeModel::sessions_to_restart(BridgeChange::Off, &sessions),
        ["idle-with", "busy-with"]
    );
    // A new token or port: idle sessions with the tools reconnect.
    assert_eq!(
        BridgeModel::sessions_to_restart(BridgeChange::NewEndpoint, &sessions),
        ["idle-with"]
    );
}

#[test]
fn restarts_are_counted_for_the_card() {
    let mut model = BridgeModel::new(false, Vec::new());
    model.set_server_running(true);
    assert!(model.begin(true));
    model.finish(true, held(), Ok(None));
    model.sessions_restarted(2);
    assert_eq!(model.restarted(), 2);
    assert!(model.begin(false));
    assert_eq!(model.restarted(), 0);
}
