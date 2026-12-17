//! Local confirmation for input that the policy's confirmation gates mark as risky. The gate asks
//! the runner instead of calling a driver, and an approval covers one command, once: that
//! command's ID, the policy revision, the target window and the gate that asked.
use std::sync::{Arc, Mutex};

use opendyv_protocol::CommandExecutionResult;

use crate::PlatformError;
use crate::privacy::{InputGate, SensitiveAppPreset};
use crate::window_tracking::{WindowId, WindowInfo};

use super::BlockReason;

/// The app a window belongs to, so two windows of one app count as one app. A window that
/// reports no app identity falls back to its process, then to the window itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AppKey {
    Named([Option<String>; 4]),
    Process(u32),
    Window(WindowId),
}

/// A window that input reaches, as an approval binds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Target {
    window: WindowId,
    pub(super) app: AppKey,
    label: Option<String>,
    pub(super) terminal: bool,
}

impl Target {
    pub(super) fn of(window: &WindowInfo) -> Self {
        let names =
            [window.app_id.clone(), window.wm_class.clone(), window.executable.clone(), window.bundle_id.clone()];
        let label = names.iter().flatten().next().cloned();
        let app = match (names.iter().any(Option::is_some), window.pid) {
            (true, _) => AppKey::Named(names),
            (false, Some(pid)) => AppKey::Process(pid),
            (false, None) => AppKey::Window(window.id),
        };
        Self { window: window.id, app, label, terminal: SensitiveAppPreset::Terminals.matches(&window.identity()) }
    }
}

/// A command the policy wants the user at this machine to confirm before it reaches its target.
/// Held input was released before the request was made. Only [`ConfirmationRequest::approve`]
/// makes an approval, and it covers this command, revision, target window and gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmationRequest {
    command_id: String,
    gate: InputGate,
    revision: u64,
    target: Target,
}

impl ConfirmationRequest {
    pub(super) fn new(gate: InputGate, revision: u64, target: Target) -> Self {
        Self { command_id: String::new(), gate, revision, target }
    }

    pub(super) fn for_command(mut self, command_id: &str) -> Self {
        command_id.clone_into(&mut self.command_id);
        self
    }

    pub fn command_id(&self) -> &str {
        &self.command_id
    }

    pub fn gate(&self) -> InputGate {
        self.gate
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn window(&self) -> WindowId {
        self.target.window
    }

    /// The target app's name, for a prompt shown on this machine. It never goes on the wire.
    pub fn app(&self) -> Option<&str> {
        self.target.label.as_deref()
    }

    pub fn approve(&self) -> InputApproval {
        InputApproval(self.clone())
    }

    fn asks_the_same(&self, other: &Self) -> bool {
        (self.gate, self.revision, &self.target) == (other.gate, other.revision, &other.target)
    }
}

/// The user's approval of one [`ConfirmationRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputApproval(ConfirmationRequest);

/// What running a command came to: a result, or a request for the user's confirmation before
/// the command may run.
#[derive(Debug)]
pub enum InputOutcome {
    Done(CommandExecutionResult),
    Confirm(ConfirmationRequest),
}

/// When the gate checks a command: before any of its input goes out, when a missing approval
/// is asked for, or between its events, when it refuses the rest of the command, since asking
/// then would send its first events twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Moment {
    Start,
    Midway,
}

#[derive(Debug, Clone)]
struct Reach {
    app: AppKey,
    approved_at: Option<u64>,
}

#[derive(Debug, Default)]
struct Reached {
    apps: Vec<Reach>,
    last: Option<AppKey>,
}

/// The approvals one command runs with, and the apps its checks let it reach. Clones share them,
/// so the checks on the executor, on the input worker and under the X11 grab add up.
#[derive(Debug, Clone, Default)]
pub(crate) struct Consent {
    approvals: Arc<[ConfirmationRequest]>,
    reached: Arc<Mutex<Reached>>,
}

impl Consent {
    pub(super) fn new(command_id: &str, approvals: &[InputApproval]) -> Self {
        let approvals = approvals.iter().filter(|approval| approval.0.command_id == command_id);
        Self { approvals: approvals.map(|approval| approval.0.clone()).collect(), reached: Arc::default() }
    }

    fn reached(&self) -> std::sync::MutexGuard<'_, Reached> {
        self.reached.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether `app` is one this command already reached, by a check that needed no approval or
    /// by one approved at `revision`.
    pub(super) fn has_reached(&self, app: &AppKey, revision: u64) -> bool {
        self.reached().apps.iter().any(|reach| reach.app == *app && reach.approved_at.is_none_or(|at| at == revision))
    }

    pub(super) fn reach(&self, app: &AppKey, approved_at: Option<u64>) {
        let mut reached = self.reached();
        reached.apps.push(Reach { app: app.clone(), approved_at });
    }

    pub(super) fn arrive(&self, app: AppKey) {
        self.reached().last = Some(app);
    }

    /// The app the command's last passing check reached.
    pub(super) fn last(&self) -> Option<AppKey> {
        self.reached().last.clone()
    }

    /// Passes when an approval covers `request`. Otherwise asks for one at the start of the
    /// command and refuses between its events.
    pub(super) fn ask(&self, request: ConfirmationRequest, moment: Moment) -> Result<(), PlatformError> {
        if self.approvals.iter().any(|approval| approval.asks_the_same(&request)) {
            return Ok(());
        }
        match moment {
            Moment::Start => Err(PlatformError::ConfirmationRequired(Box::new(request))),
            Moment::Midway => Err(PlatformError::Blocked(BlockReason::ConfirmationUnavailable)),
        }
    }
}
