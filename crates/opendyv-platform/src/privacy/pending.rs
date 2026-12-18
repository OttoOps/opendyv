use std::sync::PoisonError;
use std::time::Instant;

use super::{
    AppMatch, AppRule, PolicyEdit, PolicyLock, PolicyOrigin, PolicyRefusal, PrivacyMaskProvider, PrivacyPolicyState,
    RuleMode, RuleScope, Shield, staleness_limit,
};
use crate::{DisplayInfo, ProtectedSet, ResolveContext, WindowId, WindowInfo, WindowSnapshot};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PendingWindow {
    id: WindowId,
    instance: u64,
    revision: u64,
    matcher: AppMatch,
}

impl PendingWindow {
    fn new(snapshot: &WindowSnapshot, window: &WindowInfo, revision: u64) -> Self {
        let mut matcher = AppMatch::default();
        let present = |name: &Option<String>| name.clone().filter(|s| !s.trim().is_empty());
        if let Some(name) = present(&window.app_id) {
            matcher.app_id = Some(name);
        } else if let Some(name) = present(&window.bundle_id) {
            matcher.bundle_id = Some(name);
        } else if let Some(name) = present(&window.wm_class) {
            matcher.wm_class = Some(name);
        } else if let Some(name) = present(&window.executable) {
            matcher.executable = Some(name);
        } else {
            matcher.wm_class = present(&window.wm_instance);
        }
        Self { id: window.id, instance: snapshot.instance(window.id), revision, matcher }
    }

    pub fn id(&self) -> WindowId {
        self.id
    }

    pub fn app(&self) -> Option<&str> {
        let m = &self.matcher;
        m.app_id.as_deref().or(m.bundle_id.as_deref()).or(m.wm_class.as_deref()).or(m.executable.as_deref())
    }

    pub fn locked(state: &PrivacyPolicyState) -> bool {
        state.is_locked(&PolicyLock::AppPolicyMode) || state.is_locked(&PolicyLock::Shield(Shield::MaskUnknownWindows))
    }
}

impl PrivacyMaskProvider {
    pub fn pending_windows(&self, display: &DisplayInfo, fps: u32) -> Vec<PendingWindow> {
        let Some(windows) = self.windows() else { return vec![] };
        self.pending_in(&windows.load(), display, fps)
    }

    fn pending_in(&self, snapshot: &WindowSnapshot, display: &DisplayInfo, fps: u32) -> Vec<PendingWindow> {
        let state = self.policy().load();
        if !state.policy().shields.mask_unknown_windows {
            return vec![];
        }
        let scope = self.window_scope();
        let now = Instant::now();
        let enforced = self.enforced_on(&state, display, Some(snapshot), now, staleness_limit(fps));
        let context = ResolveContext {
            now,
            pixels_at: now,
            display,
            max_snapshot_age: staleness_limit(fps),
            known_windows: &scope.known_windows,
            excluded_workspaces: &scope.excluded_workspaces,
            excluded_displays: &scope.excluded_displays,
            overlay_window: self.overlay_window(),
        };
        let Ok(set) = ProtectedSet::resolve(&enforced.policy, Some(snapshot), &context) else { return vec![] };
        set.pending()
            .iter()
            .filter_map(|&id| snapshot.window(id))
            .map(|window| PendingWindow::new(snapshot, window, state.revision()))
            .collect()
    }

    pub fn decide_pending(
        &self,
        display: &DisplayInfo,
        fps: u32,
        pending: &PendingWindow,
        save: Option<RuleMode>,
    ) -> Result<bool, PolicyRefusal> {
        let Some(windows) = self.windows() else { return Ok(false) };
        let _writer = self.policy().inner.writer.lock().unwrap_or_else(PoisonError::into_inner);
        windows.with_current(|snapshot| {
            if !self.pending_in(snapshot, display, fps).contains(pending) {
                return Ok(false);
            }
            let state = self.policy().load();
            if state.revision() != pending.revision || (save != Some(RuleMode::Deny) && PendingWindow::locked(&state)) {
                return Ok(false);
            }
            if let Some(mode) = save {
                if pending.app().is_none() {
                    return Ok(false);
                }
                let id = (1..)
                    .map(|n| format!("pending-{n}"))
                    .find(|id| !state.policy().app_rules.iter().any(|r| r.id == *id))
                    .unwrap();
                let rule = AppRule {
                    enabled: true,
                    id,
                    label: String::new(),
                    mode,
                    matcher: pending.matcher.clone(),
                    scope: RuleScope::Persistent,
                };
                self.policy().update_locked(PolicyEdit::AddAppRule(rule), PolicyOrigin::Profile)?;
            } else {
                let mut scope = (*self.window_scope()).clone();
                scope.known_windows.reveal(
                    snapshot,
                    snapshot.window(pending.id).unwrap(),
                    state.policy().app_policy_mode,
                );
                self.set_window_scope(scope);
            }
            Ok(true)
        })
    }
}
