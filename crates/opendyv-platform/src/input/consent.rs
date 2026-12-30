//! Local confirmation for input that the policy's confirmation gates mark as risky. The gate asks
//! the runner instead of calling a driver, and an approval covers one command, once: that
//! command's ID, the policy revision, the target window and the gate that asked.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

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

/// A window that input reaches, as an approval binds it. The title is kept for the local audit
/// log only and binds nothing, so a window that retitles itself keeps its approval.
#[derive(Debug, Clone)]
pub(crate) struct Target {
    window: WindowId,
    pub(super) app: AppKey,
    label: Option<String>,
    pub(super) terminal: bool,
    title: Option<String>,
}

impl PartialEq for Target {
    fn eq(&self, other: &Self) -> bool {
        (self.window, &self.app, &self.label, self.terminal) == (other.window, &other.app, &other.label, other.terminal)
    }
}

impl Eq for Target {}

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
        Self {
            window: window.id,
            app,
            label,
            terminal: SensitiveAppPreset::Terminals.matches(&window.identity()),
            title: window.title.clone(),
        }
    }
}

/// A command the policy wants the user at this machine to confirm before it reaches its target.
/// Held input was released before the request was made. Only [`ConfirmationRequest::approve`],
/// which takes the request, makes an approval, and it covers this command, revision, target
/// window and gate.
#[derive(Debug, PartialEq, Eq)]
pub struct ConfirmationRequest {
    command_id: String,
    gate: InputGate,
    revision: u64,
    desktop_generation: u64,
    target: Target,
}

impl ConfirmationRequest {
    pub(super) fn new(gate: InputGate, revision: u64, desktop_generation: u64, target: Target) -> Self {
        Self { command_id: String::new(), gate, revision, desktop_generation, target }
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

    /// The target window's title, for the local audit log. It never goes on the wire.
    pub fn title(&self) -> Option<&str> {
        self.target.title.as_deref()
    }

    pub fn approve(self) -> InputApproval {
        InputApproval { request: self, taken: AtomicBool::new(false), approved_at: Instant::now() }
    }

    fn copy(&self) -> Self {
        Self {
            command_id: self.command_id.clone(),
            gate: self.gate,
            revision: self.revision,
            desktop_generation: self.desktop_generation,
            target: self.target.clone(),
        }
    }

    fn asks_the_same(&self, other: &Self) -> bool {
        (self.gate, self.revision, self.desktop_generation, &self.target)
            == (other.gate, other.revision, other.desktop_generation, &other.target)
    }
}

/// The user's approval of one [`ConfirmationRequest`]. It covers its command's retries until a
/// run goes ahead with it, and no run after that. One run at a time holds it. A run that uses it
/// reads windows only from a snapshot taken after the approval, since answering may move focus.
#[derive(Debug)]
pub struct InputApproval {
    request: ConfirmationRequest,
    taken: AtomicBool,
    approved_at: Instant,
}

impl InputApproval {
    pub(super) fn command_id(&self) -> &str {
        &self.request.command_id
    }

    pub(super) fn desktop_generation(&self) -> u64 {
        self.request.desktop_generation
    }
}

/// The approvals one run took. They stay taken, so no other run can use them, unless the run
/// hands them back by asking for another confirmation before any input went out.
pub(super) struct Claim<'a>(Vec<&'a InputApproval>);

impl<'a> Claim<'a> {
    pub(super) fn take(command_id: &str, approvals: &'a [InputApproval]) -> Self {
        let free = |approval: &&InputApproval| {
            approval.request.command_id == command_id
                && approval.taken.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok()
        };
        Self(approvals.iter().filter(free).collect())
    }

    /// The consent the run checks with. It reads windows only from a snapshot taken after
    /// `sent`, the end of the last input, and after each approval it took, and binds to the
    /// session desktop generation observed when the command was accepted.
    pub(super) fn consent(&self, sent: Option<Instant>, desktop_generation: Option<u64>) -> Consent {
        let approvals = self.0.iter().map(|approval| approval.request.copy()).collect();
        let windows_after = self.0.iter().map(|approval| approval.approved_at).chain(sent).max();
        Consent { approvals, last: Arc::default(), windows_after, issued: Some(Instant::now()), desktop_generation }
    }

    pub(super) fn hand_back(self) {
        for approval in self.0 {
            approval.taken.store(false, Ordering::Release);
        }
    }
}

/// What running a command came to: a result, or a request for the user's confirmation before
/// the command may run.
#[derive(Debug)]
pub enum InputOutcome {
    Done(CommandExecutionResult),
    Confirm(ConfirmationRequest),
}

/// When the gate checks a command: before any of its input goes out, when a missing approval
/// is asked for, or between its events, when it refuses the rest of the command, since asking
/// then would send its first events twice. A check between events looks at the whole command
/// (`Midway`) or at the one point a press or scroll tick lands on (`Point`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Moment {
    Start,
    Midway,
    Point,
}

/// The approvals one command runs with, the app its last passing check reached, the moment
/// its window snapshot must postdate, and when the command was issued. Clones share them, so the
/// checks on the executor, on the input worker and under the X11 grab add up.
#[derive(Debug, Clone, Default)]
pub(crate) struct Consent {
    approvals: Arc<[ConfirmationRequest]>,
    last: Arc<Mutex<Option<AppKey>>>,
    windows_after: Option<Instant>,
    issued: Option<Instant>,
    desktop_generation: Option<u64>,
}

impl Consent {
    /// The last input, or approval, that may have moved focus before this command. A snapshot
    /// taken before it may show the wrong window focused or under a point.
    pub(super) fn windows_after(&self) -> Option<Instant> {
        self.windows_after
    }

    /// Whether a curtain rose after the command was issued and has since been lowered. The
    /// command was cut off by it, so the rest of it never runs.
    pub(super) fn outlived_curtain(&self, resumed_at: Option<Instant>) -> bool {
        matches!((self.issued, resumed_at), (Some(issued), Some(resumed)) if resumed > issued)
    }

    /// Whether the session desktop switched away (and possibly returned) after this command was
    /// accepted, so it must be rejected instead of replayed on the resumed desktop.
    pub(crate) fn outlived_desktop(&self, current_generation: u64) -> bool {
        self.desktop_generation.is_some_and(|generation| generation != current_generation)
    }

    pub(super) fn arrive(&self, app: AppKey) {
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Some(app);
    }

    /// The app the command's last passing check reached.
    pub(super) fn last(&self) -> Option<AppKey> {
        self.last.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// A record of which approvals one check uses, all unused.
    pub(super) fn unused(&self) -> Vec<bool> {
        vec![false; self.approvals.len()]
    }

    /// Passes when an approval covers `request`, and marks it used. Otherwise asks for one at the
    /// start of the command and refuses between its events. It also refuses when an approval
    /// this check has not used yet is outstanding: each check asks in the same order, so an
    /// earlier approval goes unused only when the command no longer reaches what was approved.
    pub(super) fn ask(
        &self,
        request: ConfirmationRequest,
        moment: Moment,
        used: &mut [bool],
    ) -> Result<(), PlatformError> {
        if let Some(index) = self.approvals.iter().position(|approval| approval.asks_the_same(&request)) {
            used[index] = true;
            return Ok(());
        }
        match moment {
            Moment::Start if used.iter().all(|&used| used) => {
                Err(PlatformError::ConfirmationRequired(Box::new(request)))
            }
            _ => Err(PlatformError::Blocked(BlockReason::ConfirmationUnavailable)),
        }
    }
}

/// Refuses a whole-command check that left an approval unused: the command no longer reaches
/// the target, or no longer needs the gate, that the user approved, so it is not the command
/// they approved. A check of one point may leave some unused.
pub(super) fn all_used(used: &[bool]) -> Result<(), PlatformError> {
    if used.iter().all(|&used| used) {
        Ok(())
    } else {
        Err(PlatformError::Blocked(BlockReason::ConfirmationUnavailable))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_run_at_a_time_takes_an_approval_and_only_a_new_ask_hands_it_back() {
        let target = Target::of(&WindowInfo { app_id: Some("org.gnome.Terminal".into()), ..WindowInfo::default() });
        let request = ConfirmationRequest::new(InputGate::ConfirmOnTerminalType, 1, 0, target).for_command("c");
        let approvals = [request.approve()];
        let first = Claim::take("c", &approvals);
        assert_eq!(first.consent(None, None).approvals.len(), 1);
        assert!(Claim::take("c", &approvals).0.is_empty());
        first.hand_back();
        assert!(Claim::take("other", &approvals).0.is_empty());
        let retry = Claim::take("c", &approvals);
        assert_eq!(retry.0.len(), 1);
        drop(retry);
        assert!(Claim::take("c", &approvals).0.is_empty());
    }
}
