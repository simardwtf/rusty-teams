//! View model of the Teams bridge card on omp's MCP settings page: when its
//! switch works, what it reports, which setting the bridge holds, and which
//! open sessions a change restarts. Nothing here runs omp or writes files;
//! the card feeds it what `omp::Bridge` did.

use omp::Restored;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BridgePhase {
    #[default]
    Off,
    TurningOn,
    On,
    TurningOff,
}

/// What the card reports after a change or a check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeNotice {
    /// Turned off: the approval mode from before is back.
    Restored(String),
    /// Turned off: the mode before ran tools without asking (or is not
    /// known), so the asking mode stays.
    KeptAsking { was: Option<String> },
    /// Something changed the approval mode while the bridge was on; it asks
    /// again.
    Reasserted,
    /// Another layer (an overlay) sets the approval mode; sessions still
    /// start in the asking mode.
    Overridden(String),
}

/// A bridge change, for [`BridgeModel::sessions_to_restart`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeChange {
    On,
    Off,
    /// The app's MCP server has a new token or port.
    NewEndpoint,
}

/// An open session as a bridge change sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenSession {
    pub id: String,
    /// A turn is running.
    pub busy: bool,
    /// Its child started while the bridge was on (pinned to the asking
    /// mode): it has the Teams tools.
    pub pinned: bool,
}

#[derive(Debug, Clone, Default)]
pub struct BridgeModel {
    phase: BridgePhase,
    server_running: bool,
    locked: Vec<String>,
    error: Option<String>,
    notice: Option<BridgeNotice>,
    restarted: usize,
    stopped: usize,
}

impl BridgeModel {
    /// The state `omp::Bridge` reports: on or off, and the settings it holds.
    pub fn new(enabled: bool, locked: Vec<String>) -> Self {
        BridgeModel {
            phase: if enabled {
                BridgePhase::On
            } else {
                BridgePhase::Off
            },
            locked,
            ..BridgeModel::default()
        }
    }

    pub fn phase(&self) -> BridgePhase {
        self.phase
    }

    /// Where the switch stands: on while on or turning on.
    pub fn switch_on(&self) -> bool {
        matches!(self.phase, BridgePhase::On | BridgePhase::TurningOn)
    }

    /// Off needs nothing; on needs the app's MCP server running; nothing
    /// while a change runs.
    pub fn can_toggle(&self) -> bool {
        match self.phase {
            BridgePhase::Off => self.server_running,
            BridgePhase::On => true,
            BridgePhase::TurningOn | BridgePhase::TurningOff => false,
        }
    }

    /// The app's MCP server is not running: omp cannot reach the Teams tools.
    pub fn server_off(&self) -> bool {
        !self.server_running
    }

    pub fn set_server_running(&mut self, running: bool) {
        self.server_running = running;
    }

    /// Starts a change to `on`, clearing the last outcome; false when the
    /// switch cannot be used now.
    pub fn begin(&mut self, on: bool) -> bool {
        if !self.can_toggle() || on == self.switch_on() {
            return false;
        }
        self.phase = if on {
            BridgePhase::TurningOn
        } else {
            BridgePhase::TurningOff
        };
        self.set_error(None);
        self.notice = None;
        self.restarted = 0;
        true
    }

    /// A change (or the start-up restore) ended: the bridge's state now and
    /// the settings it holds, and what it gave back or why it failed.
    pub fn finish(
        &mut self,
        enabled: bool,
        locked: Vec<String>,
        outcome: Result<Option<Restored>, String>,
    ) {
        self.phase = if enabled {
            BridgePhase::On
        } else {
            BridgePhase::Off
        };
        self.locked = locked;
        match outcome {
            Ok(restored) => {
                self.notice = match restored {
                    Some(Restored::Previous(mode)) => Some(BridgeNotice::Restored(mode)),
                    Some(Restored::KeptAsking { was }) => Some(BridgeNotice::KeptAsking { was }),
                    Some(Restored::Nothing) | None => self.notice.take(),
                }
            }
            Err(error) => self.set_error(Some(error)),
        }
    }

    pub fn reasserted(&mut self) {
        self.notice = Some(BridgeNotice::Reasserted);
    }

    pub fn overridden(&mut self, layer: String) {
        self.notice = Some(BridgeNotice::Overridden(layer));
    }

    pub fn set_error(&mut self, error: Option<String>) {
        self.error = error;
        self.stopped = 0;
    }

    /// The profile has a rule the bridge refuses, and `stopped` pinned
    /// sessions were stopped for it. The count adds up over the looks that
    /// find such a rule: a later look stops nothing more, and the sessions
    /// stopped before are still stopped.
    pub fn rule_refused(&mut self, error: String, stopped: usize) {
        self.error = Some(error);
        self.stopped += stopped;
    }

    /// Pinned sessions stopped for the rule [`Self::error`] names.
    pub fn stopped(&self) -> usize {
        self.stopped
    }

    pub fn sessions_restarted(&mut self, count: usize) {
        self.restarted = count;
    }

    /// Open sessions the last change restarted.
    pub fn restarted(&self) -> usize {
        self.restarted
    }

    /// Settings the bridge holds: the settings page shows them locked.
    pub fn locked_keys(&self) -> Vec<String> {
        self.locked.clone()
    }

    pub fn is_locked(&self, key: &str) -> bool {
        self.locked.iter().any(|locked| locked == key)
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn notice(&self) -> Option<&BridgeNotice> {
        self.notice.as_ref()
    }

    /// The open sessions a change restarts, since omp finds MCP servers
    /// only when a child starts. On: idle sessions without the Teams tools
    /// gain them (a running turn is left alone; it has no Teams tools).
    /// Off: every session with them, running or not, or it would keep them.
    /// A new token or port: idle sessions with the tools reconnect.
    pub fn sessions_to_restart(change: BridgeChange, open: &[OpenSession]) -> Vec<String> {
        open.iter()
            .filter(|session| match change {
                BridgeChange::On => !session.pinned && !session.busy,
                BridgeChange::Off => session.pinned,
                BridgeChange::NewEndpoint => session.pinned && !session.busy,
            })
            .map(|session| session.id.clone())
            .collect()
    }
}
