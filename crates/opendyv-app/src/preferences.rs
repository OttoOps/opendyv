use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use directories::ProjectDirs;
use opendyv_platform::{
    AppRule, DisplayInfo, LensSource, PendingWindow, PolicyEdit, PolicyError, PolicyLock, PolicyOrigin, PolicyRefusal,
    PrivacyMaskProvider, PrivacyPolicy, PrivacyPolicyHandle, PrivacyPolicyState, PrivacyProfile, ProfileLensKind,
    RegionMask, RevealFor, RevealTarget, RuleMode, RuleScope, ScreenGuards, WindowTracker, WindowTrackingProbe,
    probe_window_tracking, session_window_tracker,
};
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

pub const SCHEMA: u64 = 2;
const FILE_NAME: &str = "preferences.json";
const CONFIG_DIR_ENV: &str = "OPENDYV_CONFIG_DIR";

#[derive(Debug, thiserror::Error)]
pub enum PreferencesError {
    #[error("{CONFIG_DIR_ENV} must be an absolute path, not `{}`", .0.display())]
    RelativeConfigDir(PathBuf),
    #[error("no home directory for privacy preferences; set {CONFIG_DIR_ENV} to an absolute path")]
    NoConfigDir,
    #[error("cannot read privacy preferences {}: {source}", .path.display())]
    Read { path: PathBuf, source: io::Error },
    #[error("cannot parse privacy preferences {}: {source}", .path.display())]
    Parse { path: PathBuf, source: serde_json::Error },
    #[error("privacy preferences {} have no `schema` field", .path.display())]
    MissingSchema { path: PathBuf },
    #[error("privacy preferences {} use schema {found}, but this build reads schemas 1 and {SCHEMA}; update opendyv", .path.display())]
    NewerSchema { path: PathBuf, found: u64 },
    #[error("privacy preferences {} use unsupported schema {found}; this build reads schemas 1 and {SCHEMA}", .path.display())]
    UnsupportedSchema { path: PathBuf, found: u64 },
    #[error("privacy preferences {} use a custom profile in schema 1", .path.display())]
    LegacyName { path: PathBuf },
    #[error("privacy preferences {} name an unknown active profile", .path.display())]
    UnknownActive { path: PathBuf },
    #[cfg(unix)]
    #[error("refusing {} for privacy preferences: {reason}", .path.display())]
    Insecure { path: PathBuf, reason: &'static str },
    #[cfg(unix)]
    #[error("cannot restrict privacy preferences {} to their owner: {source}", .path.display())]
    Restrict { path: PathBuf, source: io::Error },
    #[error("cannot save privacy preferences {}: {source}", .path.display())]
    Write { path: PathBuf, source: io::Error },
}

pub fn preferences_path() -> Result<PathBuf, PreferencesError> {
    config_directory().map(|dir| dir.join(FILE_NAME))
}

pub fn config_directory() -> Result<PathBuf, PreferencesError> {
    config_dir(std::env::var_os(CONFIG_DIR_ENV))
}

fn config_dir(over: Option<OsString>) -> Result<PathBuf, PreferencesError> {
    match over.filter(|dir| !dir.is_empty()).map(PathBuf::from) {
        Some(dir) if dir.is_absolute() => Ok(dir),
        Some(dir) => Err(PreferencesError::RelativeConfigDir(dir)),
        None => ProjectDirs::from_path(PathBuf::from("opendyv"))
            .map(|dirs| dirs.config_dir().to_path_buf())
            .ok_or(PreferencesError::NoConfigDir),
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Preferences {
    pub active_profile: PrivacyProfile,
    pub profiles: BTreeMap<PrivacyProfile, PrivacyPolicy>,
}

#[derive(Deserialize)]
struct SchemaProbe {
    schema: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema: u64,
    #[serde(default)]
    active_profile: PrivacyProfile,
    #[serde(default, deserialize_with = "unique_profiles")]
    profiles: BTreeMap<PrivacyProfile, PrivacyPolicy>,
}

fn unique_profiles<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<PrivacyProfile, PrivacyPolicy>, D::Error> {
    struct Profiles;

    impl<'de> Visitor<'de> for Profiles {
        type Value = BTreeMap<PrivacyProfile, PrivacyPolicy>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a map from profile names to profiles")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut profiles = BTreeMap::new();
            while let Some((name, policy)) = map.next_entry::<PrivacyProfile, PrivacyPolicy>()? {
                if profiles.insert(name.clone(), policy).is_some() {
                    return Err(de::Error::custom(format_args!("duplicate profile `{name}`")));
                }
            }
            Ok(profiles)
        }
    }

    deserializer.deserialize_map(Profiles)
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CliPrivacy {
    pub profile: Option<PrivacyProfile>,
    pub restrictions: Vec<PolicyEdit>,
}

#[derive(Debug)]
pub(crate) enum WindowRefreshSignal {
    Wake,
    Sync(tokio::sync::oneshot::Sender<()>),
    Stop,
}

/// Coordinates on-demand wakes and live running-windows polling with the session's window tracker.
#[derive(Debug, Default)]
pub struct WindowRefreshControl {
    watching: AtomicBool,
    signal: Mutex<Option<std::sync::mpsc::Sender<WindowRefreshSignal>>>,
}

impl WindowRefreshControl {
    pub(crate) fn new(sender: std::sync::mpsc::Sender<WindowRefreshSignal>) -> Self {
        Self { watching: AtomicBool::new(false), signal: Mutex::new(Some(sender)) }
    }

    pub fn set_watching(&self, on: bool) {
        let prev = self.watching.swap(on, Ordering::AcqRel);
        if on && !prev {
            self.wake();
        }
    }

    pub fn is_watching(&self) -> bool {
        self.watching.load(Ordering::Acquire)
    }

    pub fn wake(&self) {
        if let Some(tx) = self.signal.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            let _ = tx.send(WindowRefreshSignal::Wake);
        }
    }

    pub(crate) fn refresh_now(&self) -> Option<tokio::sync::oneshot::Receiver<()>> {
        let tx = self.signal.lock().unwrap_or_else(PoisonError::into_inner);
        let sender = tx.as_ref()?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        sender.send(WindowRefreshSignal::Sync(reply_tx)).ok()?;
        Some(reply_rx)
    }

    pub(crate) fn stop(&self) {
        if let Some(tx) = self.signal.lock().unwrap_or_else(PoisonError::into_inner).take() {
            let _ = tx.send(WindowRefreshSignal::Stop);
        }
    }
}

#[derive(Debug)]
pub struct LauncherPolicy {
    pub provider: Arc<PrivacyMaskProvider>,
    pub display: DisplayInfo,
    pub fps: u32,
    pub max_width: u32,
    pub video_enabled: bool,
    pub cli_lens_locked: bool,
    pub is_ghost: bool,
    pub window_source: Option<opendyv_platform::WindowSource>,
    pub window_refresh: Option<Arc<WindowRefreshControl>>,
}

impl LauncherPolicy {
    pub fn wake_windows(&self) {
        if let Some(control) = &self.window_refresh {
            control.wake();
        }
    }

    pub fn set_watching_windows(&self, watching: bool) {
        if let Some(control) = &self.window_refresh {
            control.set_watching(watching);
        }
    }
}

pub type LauncherSlot = Arc<OnceLock<Arc<LauncherPolicy>>>;

/// The launcher's curtain. With no session bound it holds the launcher's choice, which each
/// session starts with; while sessions are bound it moves all of their curtains as `/curtain`
/// does in one, so a fork's branches go behind it with the launcher's own session.
#[derive(Debug, Default)]
pub struct LauncherCurtain(Mutex<CurtainState>);

#[derive(Debug, Default)]
struct CurtainState {
    up: bool,
    next: u64,
    bound: Vec<(u64, PrivacyPolicyHandle)>,
}

impl CurtainState {
    fn is_up(&self) -> bool {
        if self.bound.is_empty() {
            self.up
        } else {
            self.bound.iter().any(|(_, policy)| policy.load().curtain_active())
        }
    }
}

impl LauncherCurtain {
    pub fn is_up(&self) -> bool {
        self.state().is_up()
    }

    pub fn is_locked(&self) -> bool {
        self.state().bound.iter().any(|(_, policy)| {
            let state = policy.load();
            state.curtain_active() && state.is_locked(&PolicyLock::Curtain)
        })
    }

    pub fn set(&self, up: bool) -> Vec<crate::runner::SessionEvent> {
        let mut state = self.state();
        state.up = up;
        state.bound.iter().flat_map(|(_, policy)| crate::runner::set_curtain(policy, up)).collect()
    }

    /// Puts a starting session's policy behind the curtain when it is up, and on the switch until
    /// the returned binding drops.
    pub(crate) fn bind(self: &Arc<Self>, policy: &PrivacyPolicyHandle) -> Result<CurtainBinding, PolicyRefusal> {
        let mut state = self.state();
        if state.is_up() {
            policy.update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session)?;
        }
        state.next += 1;
        let id = state.next;
        state.bound.push((id, policy.clone()));
        Ok(CurtainBinding { curtain: Arc::clone(self), id })
    }

    fn state(&self) -> MutexGuard<'_, CurtainState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A session's place on the launcher's curtain. When the last one drops, the switch keeps the
/// curtain where that session left it.
#[derive(Debug)]
pub(crate) struct CurtainBinding {
    curtain: Arc<LauncherCurtain>,
    id: u64,
}

impl Drop for CurtainBinding {
    fn drop(&mut self) {
        let mut state = self.curtain.state();
        if let Some(index) = state.bound.iter().position(|(id, _)| *id == self.id) {
            let (_, policy) = state.bound.remove(index);
            if state.bound.is_empty() {
                state.up = policy.load().curtain_active();
            }
        }
    }
}

/// The session-only mask zones drawn in the launcher. Every session the launcher starts, a fork's
/// branches included, begins with them, and the launcher keeps the ones a session leaves, as it
/// keeps the curtain.
#[derive(Debug, Default)]
pub struct LauncherMasks(Mutex<Vec<RegionMask>>, ScreenGuards);

impl LauncherMasks {
    /// Zones whose screen guards every opendyv process on this desktop honours.
    pub fn on_desktop() -> Self {
        Self(Mutex::default(), ScreenGuards::on_desktop())
    }

    pub fn regions(&self) -> Vec<RegionMask> {
        self.state().clone()
    }

    /// Adds the zones to a starting session's policy, before it masks a frame.
    pub(crate) fn apply(&self, policy: &PrivacyPolicyHandle) -> Result<(), PolicyRefusal> {
        policy.share_guards(&self.1);
        self.apply_regions_only(policy)
    }

    /// Adds the launcher's session-only region masks without sharing host desktop screen guards,
    /// keeping isolated ghost sessions decoupled from host `$XDG_RUNTIME_DIR` guard files.
    pub(crate) fn apply_regions_only(&self, policy: &PrivacyPolicyHandle) -> Result<(), PolicyRefusal> {
        for region in self.regions() {
            policy.update(PolicyEdit::AddRegion(region), PolicyOrigin::Session)?;
        }
        Ok(())
    }

    /// Takes the zones it holds, and the one `added` names, from `state` as they are now.
    pub fn follow(&self, state: &PrivacyPolicyState, added: Option<&str>) {
        let mut regions = self.state();
        let kept = |id: &str| added == Some(id) || regions.iter().any(|kept| kept.id == id);
        let next =
            state.policy().regions.iter().filter(|r| r.scope == RuleScope::Session && kept(&r.id)).cloned().collect();
        *regions = next;
    }

    fn state(&self) -> MutexGuard<'_, Vec<RegionMask>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
#[derive(Clone)]
pub struct TestTracker(Arc<dyn Fn() -> Result<Box<dyn WindowTracker>, String> + Send + Sync>);

#[cfg(test)]
impl TestTracker {
    pub fn new(factory: impl Fn() -> Result<Box<dyn WindowTracker>, String> + Send + Sync + 'static) -> Self {
        Self(Arc::new(factory))
    }
}

#[cfg(test)]
impl fmt::Debug for TestTracker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TestTracker(..)")
    }
}

#[derive(Debug, Clone, Default)]
pub struct PrivacyOptions {
    pub launcher_policy: Option<LauncherSlot>,
    pub launcher_curtain: Option<Arc<LauncherCurtain>>,
    pub launcher_masks: Option<Arc<LauncherMasks>>,
    pub cli: CliPrivacy,
    /// Additional session-only privacy edits carried from an active GUI Preferences editor.
    pub session_edits: Vec<PolicyEdit>,
    /// Additional session-only, restrict-only privacy edits supplied by an MCP client.
    pub mcp_edits: Vec<PolicyEdit>,
    pub preferences: Option<Preferences>,
    pub audit_window_titles: bool,
    /// Omit saved rule and region labels from local stderr `[privacy]` audit lines (used by MCP).
    pub omit_stderr_labels: bool,
    /// The App Lens `--app-lens` or `--workspace-lens` asked for. Overrides any lens saved in the
    /// active profile for this session only and locks the session's lens.
    pub lens: Option<crate::privacy_args::LensChoice>,
    /// Session-only lens override chosen interactively in the GUI (for example, starting a Portal
    /// App Lens from the fallback dialog). Overrides any profile lens for this session without
    /// counting as a CLI launch-flag lock.
    pub(crate) session_lens: Option<crate::privacy_args::LensChoice>,
    #[cfg(test)]
    pub no_tracker: Option<&'static str>,
    #[cfg(test)]
    pub test_tracker: Option<TestTracker>,
}

#[derive(Debug, thiserror::Error)]
pub enum PrivacyError {
    #[error(transparent)]
    Preferences(#[from] PreferencesError),
    #[error(transparent)]
    Profile(PolicyRefusal),
    #[error("--privacy-profile: unknown privacy profile, check the name in preferences.json")]
    UnknownProfile,
    #[error("{flag}: {refusal}")]
    Flag { flag: String, refusal: PolicyRefusal },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedLensChoice {
    pub choice: crate::privacy_args::LensChoice,
    pub source: Option<LensSource>,
}

/// Resolves the effective lens for a session: CLI flag overrides any GUI session override and any
/// lens saved in `policy`, without mutating the saved profile.
pub(crate) fn resolve_lens_choice(
    cli_lens: Option<&crate::privacy_args::LensChoice>,
    session_lens: Option<&crate::privacy_args::LensChoice>,
    policy: &PrivacyPolicy,
) -> Option<ResolvedLensChoice> {
    if let Some(choice) = cli_lens {
        Some(ResolvedLensChoice { choice: choice.clone(), source: Some(LensSource::Flag) })
    } else if let Some(choice) = session_lens {
        Some(ResolvedLensChoice { choice: choice.clone(), source: None })
    } else {
        policy.lens.as_ref().map(|saved| ResolvedLensChoice {
            choice: crate::privacy_args::LensChoice::from_profile(saved),
            source: Some(LensSource::Profile),
        })
    }
}

impl PrivacyOptions {
    pub fn load_preferences(&self) -> Result<Preferences, PreferencesError> {
        match &self.preferences {
            Some(preferences) => Ok(preferences.clone()),
            None => Ok(Preferences::load(&preferences_path()?)?.unwrap_or_default()),
        }
    }

    pub fn policy_handle(&self) -> Result<PrivacyPolicyHandle, PrivacyError> {
        let preferences = self.load_preferences()?;
        preferences.policy_handle_with_lens(&self.cli, self.lens.as_ref())
    }

    /// The window tracker for a session on the user's own desktop. Tests stand in a desktop that
    /// tracks no windows.
    pub fn tracker(&self) -> Result<Box<dyn WindowTracker>, String> {
        #[cfg(test)]
        if let Some(factory) = &self.test_tracker {
            return (factory.0)();
        }
        #[cfg(test)]
        if let Some(reason) = self.no_tracker {
            return Err(reason.into());
        }
        session_window_tracker()
    }
}

/// Gives a command-line rule or region whose id a saved one already uses the next free suffix, so
/// a saved id cannot turn a flag into a duplicate.
pub(crate) fn unclaimed(edit: &PolicyEdit, policy: &PrivacyPolicy) -> PolicyEdit {
    let free = |base: &str, taken: &dyn Fn(&str) -> bool| {
        let ids = std::iter::once(base.to_owned()).chain((2..).map(|n| format!("{base}-{n}")));
        ids.into_iter().find(|id| !taken(id)).unwrap_or_default()
    };
    match edit {
        PolicyEdit::AddAppRule(rule) => {
            let id = free(&rule.id, &|id| policy.app_rules.iter().any(|rule| rule.id == id));
            PolicyEdit::AddAppRule(AppRule { id, ..rule.clone() })
        }
        PolicyEdit::AddRegion(region) => {
            let id = free(&region.id, &|id| policy.regions.iter().any(|region| region.id == id));
            PolicyEdit::AddRegion(RegionMask { id, ..region.clone() })
        }
        edit => edit.clone(),
    }
}

impl Preferences {
    pub fn load(path: &Path) -> Result<Option<Self>, PreferencesError> {
        read_private(path)?.map(|bytes| Self::parse(path, &bytes)).transpose()
    }

    fn parse(path: &Path, bytes: &[u8]) -> Result<Self, PreferencesError> {
        let parse_error = |source| PreferencesError::Parse { path: path.to_owned(), source };
        match serde_json::from_slice::<SchemaProbe>(bytes).map_err(parse_error)?.schema {
            Some(1 | SCHEMA) => {}
            None => return Err(PreferencesError::MissingSchema { path: path.to_owned() }),
            Some(found) if found > SCHEMA => {
                return Err(PreferencesError::NewerSchema { path: path.to_owned(), found });
            }
            Some(found) => return Err(PreferencesError::UnsupportedSchema { path: path.to_owned(), found }),
        }
        let document: Document = serde_json::from_slice(bytes).map_err(parse_error)?;
        if document.schema == 1
            && (!document.active_profile.is_builtin() || document.profiles.keys().any(|p| !p.is_builtin()))
        {
            return Err(PreferencesError::LegacyName { path: path.to_owned() });
        }
        let mut preferences = Self { active_profile: document.active_profile, profiles: document.profiles };
        preferences.active_profile = preferences.active_name(path)?;
        Ok(preferences)
    }

    fn active_name(&self, path: &Path) -> Result<PrivacyProfile, PreferencesError> {
        self.resolve(&self.active_profile).ok_or_else(|| PreferencesError::UnknownActive { path: path.to_owned() })
    }

    pub fn resolve(&self, name: &PrivacyProfile) -> Option<PrivacyProfile> {
        if name.is_builtin() {
            Some(name.clone())
        } else {
            self.profiles.get_key_value(name).map(|(stored, _)| stored.clone())
        }
    }

    pub fn profile(&self, name: &PrivacyProfile) -> Option<PrivacyPolicy> {
        self.profiles.get(name).cloned().or_else(|| name.template())
    }

    /// Builds the session's policy: the saved active profile, then the command line's profile
    /// switch and restrictions. A refusal that a saved profile caused quotes nothing from the file.
    #[cfg(test)]
    pub fn policy_handle(&self, cli: &CliPrivacy) -> Result<PrivacyPolicyHandle, PrivacyError> {
        self.policy_handle_with_lens(cli, None)
    }

    /// Like [`Self::policy_handle`], also recording a CLI `--app-lens` / `--workspace-lens`
    /// override in the CLI layer so `PolicyLock::Lens` and `PrivacyPolicyState::lens_source()`
    /// reflect it without modifying the saved profile layer.
    pub fn policy_handle_with_lens(
        &self,
        cli: &CliPrivacy,
        cli_lens: Option<&crate::privacy_args::LensChoice>,
    ) -> Result<PrivacyPolicyHandle, PrivacyError> {
        let policy = self.profile(&self.active_profile).ok_or(PrivacyError::UnknownProfile)?;
        let handle = PrivacyPolicyHandle::new(self.active_profile.clone(), policy)
            .map_err(|error| PrivacyError::Profile(error.into()))?;
        let switch = if let Some(name) = &cli.profile {
            let profile = self.resolve(name).ok_or(PrivacyError::UnknownProfile)?;
            let policy = self.profile(&profile).ok_or(PrivacyError::UnknownProfile)?;
            Some(PolicyEdit::SwitchProfile(profile, Box::new(policy)))
        } else {
            None
        };
        let cli_lens_edit = match cli_lens {
            Some(choice) => {
                let lens = choice.to_profile().map_err(|reason| PrivacyError::Flag {
                    flag: choice.flag().to_owned(),
                    refusal: PolicyRefusal::Invalid(PolicyError::InvalidLens(reason)),
                })?;
                Some(PolicyEdit::SetLens(Some(lens)))
            }
            None => None,
        };
        for edit in switch.iter().chain(&cli.restrictions).chain(cli_lens_edit.iter()) {
            let edit = &unclaimed(edit, handle.load().policy());
            handle.update(edit.clone(), PolicyOrigin::Cli).map_err(|refusal| match (edit, refusal) {
                (PolicyEdit::SwitchProfile(..), refusal @ PolicyRefusal::Invalid(_)) => PrivacyError::Profile(refusal),
                (edit, refusal) => PrivacyError::Flag { flag: crate::privacy_args::flag_of(edit), refusal },
            })?;
        }
        Ok(handle)
    }
}

pub enum ProfileEdit {
    Switch(PrivacyProfile),
    Policy(PolicyEdit),
    Pending(Arc<LauncherPolicy>, Box<PendingWindow>, RuleMode),
    Session(PolicyEdit),
    Reveal(Arc<LauncherPolicy>, RevealTarget, RevealFor),
    Import { name: PrivacyProfile, json: String },
    Create { name: PrivacyProfile, template: PrivacyProfile },
    Duplicate { name: PrivacyProfile, source: PrivacyProfile },
    Rename { source: PrivacyProfile, name: PrivacyProfile },
    Delete(PrivacyProfile),
}

#[derive(Debug, thiserror::Error)]
pub enum ProfileEditError {
    #[error("The window is no longer pending.")]
    StaleWindow,
    #[error("Another launcher is saving preferences. Try again.")]
    Busy,
    #[error("Preferences changed on disk. Reopen Preferences or reconnect to reload them.")]
    Changed,
    #[error("Import a valid preferences document containing exactly one active, saved profile.")]
    InvalidImport,
    #[error(transparent)]
    Refused(#[from] PolicyRefusal),
    #[error("that privacy profile already exists")]
    Duplicate,
    #[error("unknown privacy profile")]
    Unknown,
    #[error("choose a built-in template")]
    InvalidTemplate,
    #[error("built-in profiles cannot be renamed or deleted")]
    BuiltIn,
    #[error("--privacy-profile locks this profile for the session")]
    Locked,
    #[error(transparent)]
    Save(#[from] PreferencesError),
}

impl Preferences {
    pub fn export_profile(&self, name: &PrivacyProfile) -> Result<String, ProfileEditError> {
        let policy = self.profile(name).ok_or(ProfileEditError::Unknown)?;
        let single = Self { active_profile: name.clone(), profiles: BTreeMap::from([(name.clone(), policy)]) };
        Ok(serde_json::to_string_pretty(&single.document()).expect("a validated profile serializes"))
    }

    pub fn edit_profiles(
        &mut self,
        path: &Path,
        cli: &CliPrivacy,
        handle: &PrivacyPolicyHandle,
        baseline: Option<&Self>,
        edit: ProfileEdit,
    ) -> Result<(), ProfileEditError> {
        let mut next = self.clone();
        let mut live = None;
        let mut remember = false;
        let mut pending = None;
        match edit {
            ProfileEdit::Import { name, json } => {
                let imported = Self::parse(path, json.as_bytes()).map_err(|_| ProfileEditError::InvalidImport)?;
                if imported.profiles.len() != 1 {
                    return Err(ProfileEditError::InvalidImport);
                }
                let policy = imported.profiles.get(&imported.active_profile).ok_or(ProfileEditError::InvalidImport)?;
                next.insert_profile(name, policy.clone())?;
            }
            ProfileEdit::Session(edit) => {
                handle.update(edit, PolicyOrigin::Session)?;
                return Ok(());
            }
            ProfileEdit::Reveal(session, target, span) => {
                session.provider.reveal(target, span)?;
                return Ok(());
            }
            ProfileEdit::Pending(session, window, mode) => {
                pending = Some((session, window, mode));
                remember = true;
            }
            ProfileEdit::Policy(edit) => {
                live = Some(edit);
                remember = true;
            }
            ProfileEdit::Switch(name) => {
                next.active_profile = self.resolve(&name).ok_or(ProfileEditError::Unknown)?;
                live = Some(next.switch_edit()?);
            }
            ProfileEdit::Create { name, template } => {
                next.insert_profile(name, template.template().ok_or(ProfileEditError::InvalidTemplate)?)?;
            }
            ProfileEdit::Duplicate { name, source } => {
                next.insert_profile(name, self.profile(&source).ok_or(ProfileEditError::Unknown)?)?;
            }
            ProfileEdit::Rename { source, name } => {
                let policy = next.remove_profile(&source, cli)?;
                if source == self.active_profile {
                    next.active_profile = name.clone();
                    if cli.profile.is_none() {
                        live = Some(PolicyEdit::RenameProfile(name.clone()));
                    }
                }
                next.insert_profile(name, policy)?;
            }
            ProfileEdit::Delete(source) => {
                next.remove_profile(&source, cli)?;
                if source == self.active_profile {
                    next.active_profile = PrivacyProfile::Default;
                    if cli.profile.is_none() {
                        live = Some(next.switch_edit()?);
                    }
                }
            }
        }
        let guard = self.lock_for_edit(path, baseline.unwrap_or(self));
        if let Err(err @ (ProfileEditError::Busy | ProfileEditError::Changed)) = guard {
            return Err(err);
        }
        let update_live = pending.is_some() || live.is_some();
        if let Some((session, window, mode)) = pending {
            if !Arc::ptr_eq(&session.provider.policy().load(), &handle.load())
                || !session.provider.decide_pending(&session.display, session.fps, &window, Some(mode))?
            {
                return Err(ProfileEditError::StaleWindow);
            }
        } else if let Some(edit) = live {
            handle.update(edit, PolicyOrigin::Profile)?;
        }
        if update_live {
            if remember {
                next.remember(&handle.load());
            }
            *self = next;
            let _guard = guard?;
            self.save(path)?;
        } else {
            let _guard = guard?;
            next.persist(path)?;
            *self = next;
            sync_parent(path)?;
        }
        Ok(())
    }

    fn lock_for_edit(&self, path: &Path, baseline: &Self) -> Result<fs::File, ProfileEditError> {
        let guard = lock_preferences(path)?;
        let disk = Self::load(path)?.unwrap_or_default();
        if !disk.same_document(baseline) && !disk.same_document(self) {
            return Err(ProfileEditError::Changed);
        }
        Ok(guard)
    }

    pub fn same_document(&self, other: &Self) -> bool {
        self == other
            && self.active_profile.name() == other.active_profile.name()
            && self.profiles.keys().map(PrivacyProfile::name).eq(other.profiles.keys().map(PrivacyProfile::name))
    }

    pub fn retry_save(&self, path: &Path, baseline: &Self) -> Result<(), ProfileEditError> {
        let _guard = self.lock_for_edit(path, baseline)?;
        self.save(path)?;
        Ok(())
    }

    /// Applies one persistent edit to `profile` (or the saved active profile when `None`),
    /// preserving `active_profile` and every other profile. Acquires the preferences lock before
    /// reading and writing whenever the config directory exists, so concurrent edits cannot race
    /// with a no-op result. When the config directory does not exist yet, a failing or no-op edit
    /// returns without creating it.
    pub fn edit_profile_file<T, E>(
        path: &Path,
        profile: Option<&PrivacyProfile>,
        mut edit: impl FnMut(&PrivacyProfile, &PrivacyPolicyHandle) -> Result<(bool, T), E>,
    ) -> Result<T, E>
    where
        E: From<ProfileEditError> + From<PreferencesError> + From<PolicyRefusal>,
    {
        if fs::symlink_metadata(parent(path)).is_err() {
            let mut preview = Self::default();
            let (changed, output) = preview.apply_profile_edit(profile, &mut edit)?;
            if !changed {
                return Ok(output);
            }
        }

        let _guard = lock_preferences(path)?;
        let mut locked = Self::load(path)?.unwrap_or_default();
        let (changed, output) = locked.apply_profile_edit(profile, &mut edit)?;
        if changed {
            locked.save(path)?;
        }
        Ok(output)
    }

    fn apply_profile_edit<T, E, F>(&mut self, profile: Option<&PrivacyProfile>, edit: &mut F) -> Result<(bool, T), E>
    where
        F: FnMut(&PrivacyProfile, &PrivacyPolicyHandle) -> Result<(bool, T), E>,
        E: From<ProfileEditError> + From<PolicyRefusal>,
    {
        let requested = profile.unwrap_or(&self.active_profile);
        let target = self.resolve(requested).ok_or(ProfileEditError::Unknown)?;
        let policy = self.profile(&target).ok_or(ProfileEditError::Unknown)?;
        let handle = PrivacyPolicyHandle::new(target.clone(), policy).map_err(PolicyRefusal::from)?;
        let (changed, output) = edit(&target, &handle)?;
        if changed {
            self.remember(&handle.load());
        }
        Ok((changed, output))
    }

    fn switch_edit(&self) -> Result<PolicyEdit, ProfileEditError> {
        let policy = self.profile(&self.active_profile).ok_or(ProfileEditError::Unknown)?;
        Ok(PolicyEdit::SwitchProfile(self.active_profile.clone(), Box::new(policy)))
    }

    fn insert_profile(&mut self, name: PrivacyProfile, policy: PrivacyPolicy) -> Result<(), ProfileEditError> {
        if name.is_builtin() || self.profiles.contains_key(&name) {
            return Err(ProfileEditError::Duplicate);
        }
        self.profiles.insert(name, policy);
        Ok(())
    }

    fn remove_profile(&mut self, name: &PrivacyProfile, cli: &CliPrivacy) -> Result<PrivacyPolicy, ProfileEditError> {
        if name.is_builtin() {
            return Err(ProfileEditError::BuiltIn);
        }
        if cli.profile.as_ref() == Some(name) {
            return Err(ProfileEditError::Locked);
        }
        self.profiles.remove(name).ok_or(ProfileEditError::Unknown)
    }

    pub fn remember(&mut self, state: &PrivacyPolicyState) {
        self.profiles.insert(state.active_profile(), state.persistent_policy().clone());
    }

    pub fn save(&self, path: &Path) -> Result<(), PreferencesError> {
        self.persist(path)?;
        sync_parent(path)
    }

    fn document(&self) -> Document {
        let mut profiles = self.profiles.clone();
        for policy in profiles.values_mut() {
            policy.app_rules.retain(|rule| rule.scope == RuleScope::Persistent);
            policy.regions.retain(|region| region.scope == RuleScope::Persistent);
        }
        Document { schema: SCHEMA, active_profile: self.active_profile.clone(), profiles }
    }

    fn persist(&self, path: &Path) -> Result<(), PreferencesError> {
        let write_error = |source| PreferencesError::Write { path: path.to_owned(), source };
        let directory = parent(path);
        create_private_dir(directory)?;
        let mut document = self.document();
        document.active_profile = self.active_name(path)?;
        let mut bytes = serde_json::to_vec_pretty(&document).map_err(io::Error::other).map_err(write_error)?;
        bytes.push(b'\n');
        let mut builder = tempfile::Builder::new();
        builder.prefix(".preferences-").suffix(".tmp");
        #[cfg(unix)]
        builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600));
        let mut temp = builder.tempfile_in(directory).map_err(write_error)?;
        temp.write_all(&bytes).map_err(write_error)?;
        temp.as_file().sync_all().map_err(write_error)?;
        temp.persist(path).map_err(|err| write_error(err.error))?;
        Ok(())
    }
}

fn lock_preferences(path: &Path) -> Result<fs::File, ProfileEditError> {
    create_private_dir(parent(path))?;
    let lock_path = path.with_file_name("preferences.lock");
    let write_error = |source| PreferencesError::Write { path: lock_path.clone(), source };
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(&lock_path).map_err(write_error)?;
    #[cfg(unix)]
    {
        let metadata = file.metadata().map_err(write_error)?;
        check_private(&lock_path, &metadata)?;
        if !metadata.is_file() {
            return Err(insecure(&lock_path, "it is not a regular file").into());
        }
    }
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(fs::TryLockError::WouldBlock) => Err(ProfileEditError::Busy),
        Err(fs::TryLockError::Error(source)) => Err(write_error(source).into()),
    }
}

fn sync_parent(path: &Path) -> Result<(), PreferencesError> {
    sync_dir(parent(path)).map_err(|source| PreferencesError::Write { path: path.to_owned(), source })
}

fn parent(path: &Path) -> &Path {
    path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

#[cfg(unix)]
fn read_private(path: &Path) -> Result<Option<Vec<u8>>, PreferencesError> {
    use std::io::Read as _;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    let read_error = |source| PreferencesError::Read { path: path.to_owned(), source };
    let opened = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path);
    let mut file = match opened {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(insecure(path, "it is a symbolic link"));
        }
        Err(err) => return Err(read_error(err)),
    };
    let directory = parent(path);
    let directory_metadata =
        fs::metadata(directory).map_err(|source| PreferencesError::Read { path: directory.to_owned(), source })?;
    check_private(directory, &directory_metadata)?;
    let metadata = file.metadata().map_err(read_error)?;
    if !metadata.is_file() {
        return Err(insecure(path, "it is not a regular file"));
    }
    check_private(path, &metadata)?;
    if metadata.mode() & 0o077 != 0 {
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|source| PreferencesError::Restrict { path: path.to_owned(), source })?;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(read_error)?;
    Ok(Some(bytes))
}

#[cfg(not(unix))]
fn read_private(path: &Path) -> Result<Option<Vec<u8>>, PreferencesError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(PreferencesError::Read { path: path.to_owned(), source }),
    }
}

#[cfg(unix)]
pub fn create_private_dir(directory: &Path) -> Result<(), PreferencesError> {
    use std::os::unix::fs::DirBuilderExt;

    let write_error = |source| PreferencesError::Write { path: directory.to_owned(), source };
    fs::DirBuilder::new().recursive(true).mode(0o700).create(directory).map_err(write_error)?;
    check_private(directory, &fs::metadata(directory).map_err(write_error)?)
}

#[cfg(not(unix))]
pub fn create_private_dir(directory: &Path) -> Result<(), PreferencesError> {
    fs::create_dir_all(directory).map_err(|source| PreferencesError::Write { path: directory.to_owned(), source })
}

#[cfg(unix)]
fn sync_dir(directory: &Path) -> io::Result<()> {
    fs::File::open(directory)?.sync_all()
}

#[cfg(not(unix))]
fn sync_dir(_directory: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn check_private(path: &Path, metadata: &fs::Metadata) -> Result<(), PreferencesError> {
    use std::os::unix::fs::MetadataExt;

    // SAFETY: geteuid takes no arguments and has no preconditions.
    let euid = unsafe { libc::geteuid() };
    match ownership_problem(metadata.uid(), metadata.mode(), euid) {
        Some(reason) => Err(insecure(path, reason)),
        None => Ok(()),
    }
}

#[cfg(unix)]
fn ownership_problem(uid: u32, mode: u32, euid: u32) -> Option<&'static str> {
    if uid != euid {
        Some("another user owns it")
    } else if mode & 0o022 != 0 {
        Some("group or others can write to it")
    } else {
        None
    }
}

#[cfg(unix)]
fn insecure(path: &Path, reason: &'static str) -> PreferencesError {
    PreferencesError::Insecure { path: path.to_owned(), reason }
}

#[derive(Debug, Clone, PartialEq)]
pub enum PreferencesStatus {
    Missing,
    Loaded,
    Error(String),
}

impl PreferencesStatus {
    fn label(&self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Loaded => "loaded",
            Self::Error(_) => "error",
        }
    }
}

/// Sanitized summary of an active App Lens for diagnostics and status output. Never names the
/// target application, window ID or workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct LensDiagnostic {
    pub kind: ProfileLensKind,
    pub children: bool,
    pub source: LensSource,
}

impl LensDiagnostic {
    pub fn from_profile(lens: &opendyv_platform::ProfileLens) -> Self {
        Self { kind: lens.kind(), children: lens.children(), source: LensSource::Profile }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PolicySummary {
    pub active_profile: PrivacyProfile,
    pub has_app_rules: bool,
    pub has_regions: bool,
    pub lens: Option<LensDiagnostic>,
}

impl PolicySummary {
    fn of(state: &PrivacyPolicyState) -> Self {
        let policy = state.policy();
        let lens = policy.lens.as_ref().zip(state.lens_source()).map(|(lens, source)| LensDiagnostic {
            kind: lens.kind(),
            children: lens.children(),
            source,
        });
        Self {
            active_profile: state.active_profile(),
            has_app_rules: !policy.app_rules.is_empty() || !policy.presets.is_empty(),
            has_regions: !policy.regions.is_empty(),
            lens,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PrivacyDiagnostics {
    pub path: Option<PathBuf>,
    pub status: PreferencesStatus,
    pub summary: Option<PolicySummary>,
    pub window_tracking: WindowTrackingProbe,
    pub lock_monitor_available: bool,
    pub at_spi_available: bool,
    /// A Wayland session, where `--app-lens portal` can ask the desktop portal for one window.
    pub portal_window: bool,
}

impl PrivacyDiagnostics {
    pub fn inspect_with_options(options: &PrivacyOptions) -> Self {
        let portal_window = opendyv_platform::detect_display_server() == opendyv_platform::DisplayServer::Wayland;
        let window_tracking = probe_window_tracking();
        let lock_monitor_available = opendyv_platform::privacy::lock_monitor_available();
        let at_spi_available = opendyv_platform::privacy::at_spi_available();
        if let Some(preferences) = &options.preferences {
            let (status, summary) = match preferences.policy_handle_with_lens(&options.cli, options.lens.as_ref()) {
                Ok(handle) => (PreferencesStatus::Loaded, Some(PolicySummary::of(&handle.load()))),
                Err(error) => (PreferencesStatus::Error(error.to_string()), None),
            };
            return Self {
                path: preferences_path().ok(),
                status,
                summary,
                window_tracking,
                lock_monitor_available,
                at_spi_available,
                portal_window,
            };
        }
        Self {
            portal_window,
            ..Self::inspect_at_with_cli(
                preferences_path(),
                &options.cli,
                options.lens.as_ref(),
                window_tracking,
                lock_monitor_available,
                at_spi_available,
            )
        }
    }

    /// Whether this desktop can run a window, app or workspace lens, which needs window
    /// positions, and whether it can run the watch-only portal window lens.
    pub fn app_lens(&self) -> (bool, bool) {
        (self.window_tracking.capability == opendyv_platform::WindowTrackingCapability::Full, self.portal_window)
    }

    #[cfg(test)]
    fn inspect_at(
        path: Result<PathBuf, PreferencesError>,
        window_tracking: WindowTrackingProbe,
        lock_monitor_available: bool,
        at_spi_available: bool,
    ) -> Self {
        Self::inspect_at_with_cli(
            path,
            &CliPrivacy::default(),
            None,
            window_tracking,
            lock_monitor_available,
            at_spi_available,
        )
    }

    fn inspect_at_with_cli(
        path: Result<PathBuf, PreferencesError>,
        cli: &CliPrivacy,
        cli_lens: Option<&crate::privacy_args::LensChoice>,
        window_tracking: WindowTrackingProbe,
        lock_monitor_available: bool,
        at_spi_available: bool,
    ) -> Self {
        let path = match path {
            Ok(path) => path,
            Err(err) => {
                return Self {
                    path: None,
                    status: PreferencesStatus::Error(err.to_string()),
                    summary: None,
                    window_tracking,
                    lock_monitor_available,
                    at_spi_available,
                    portal_window: false,
                };
            }
        };
        let loaded = Preferences::load(&path).map_err(|err| err.to_string()).and_then(|preferences| {
            let status = if preferences.is_some() { PreferencesStatus::Loaded } else { PreferencesStatus::Missing };
            let handle = preferences.unwrap_or_default().policy_handle_with_lens(cli, cli_lens);
            handle.map(|handle| (status, PolicySummary::of(&handle.load()))).map_err(|err| err.to_string())
        });
        let (status, summary) = match loaded {
            Ok((status, summary)) => (status, Some(summary)),
            Err(error) => (PreferencesStatus::Error(error), None),
        };
        Self {
            path: Some(path),
            status,
            summary,
            window_tracking,
            lock_monitor_available,
            at_spi_available,
            portal_window: false,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut value = self.summary_json();
        let error = match &self.status {
            PreferencesStatus::Error(error) => Some(error),
            _ => None,
        };
        value["at_spi"] = json!({ "available": self.at_spi_available });
        value["secret_scanning"] = value["at_spi"].clone();
        value["lock_monitor"] = json!({ "available": self.lock_monitor_available });
        value["preferences"] = json!({
            "path": self.path.as_ref().map(|path| path.display().to_string()),
            "status": self.status.label(),
            "error": error,
        });
        value["active_profile"] = json!(self.summary.as_ref().map(|summary| &summary.active_profile));
        value
    }

    pub fn summary_json(&self) -> Value {
        let (desktop, portal_window) = self.app_lens();
        json!({
            "has_app_rules": self.summary.as_ref().map(|summary| summary.has_app_rules),
            "has_regions": self.summary.as_ref().map(|summary| summary.has_regions),
            "window_tracking": self.window_tracking,
            "app_lens": { "desktop": desktop, "portal_window": portal_window },
            "lens": self.summary.as_ref().and_then(|summary| summary.lens),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use opendyv_platform::{
        AppMatch, AppPolicyMode, AppRule, NormalizedRect, PolicyLock, RegionKind, RegionMask, RuleMode, RuleScope,
        SensitiveAppPreset, Shield,
    };

    use super::*;

    #[test]
    fn the_launcher_curtain_arms_before_a_session_and_follows_the_bound_one() {
        let curtain = Arc::new(LauncherCurtain::default());
        assert!(curtain.set(true).is_empty() && curtain.is_up());
        let policy = PrivacyPolicyHandle::default();
        let session = curtain.bind(&policy).unwrap();
        assert!(policy.load().curtain_active() && !curtain.is_locked());
        let lowered = curtain.set(false);
        assert!(!policy.load().curtain_active());
        assert!(matches!(lowered.as_slice(), [
            crate::runner::SessionEvent::Privacy { paused: None, curtain: false },
            crate::runner::SessionEvent::Log(line),
        ] if line.starts_with("Curtain down")));

        policy.update(PolicyEdit::SetCurtain(true), PolicyOrigin::Cli).unwrap();
        assert!(curtain.is_up() && curtain.is_locked());
        let refused = curtain.set(false);
        assert!(
            matches!(refused.as_slice(), [crate::runner::SessionEvent::Log(line)]
            if line == "Cannot change the curtain: locked by a command-line flag: curtain"),
            "{refused:?}"
        );
        assert!(policy.load().curtain_active());

        drop(session);
        assert!(curtain.is_up() && !curtain.is_locked(), "the next session starts behind the curtain, unlocked");
        let next = PrivacyPolicyHandle::default();
        curtain.set(false);
        let _next = curtain.bind(&next).unwrap();
        assert!(!next.load().curtain_active());
    }

    #[test]
    fn the_launcher_curtain_moves_every_bound_session_and_covers_one_that_starts_behind_it() {
        let curtain = Arc::new(LauncherCurtain::default());
        let (first, second, late) =
            (PrivacyPolicyHandle::default(), PrivacyPolicyHandle::default(), PrivacyPolicyHandle::default());
        let first_binding = curtain.bind(&first).unwrap();
        let second_binding = curtain.bind(&second).unwrap();
        curtain.set(true);
        assert!(first.load().curtain_active() && second.load().curtain_active());
        let late_binding = curtain.bind(&late).unwrap();
        assert!(late.load().curtain_active(), "a session that starts while the curtain is up starts behind it");
        drop(first_binding);
        curtain.set(false);
        assert!(first.load().curtain_active(), "an ended session is off the switch");
        assert!(!second.load().curtain_active() && !late.load().curtain_active());
        curtain.set(true);
        drop((second_binding, late_binding));
        assert!(curtain.is_up(), "the last session leaves the switch where its curtain stood");
    }

    #[test]
    fn launcher_masks_start_each_session_and_keep_only_the_launchers_session_zones() {
        let zone = |id: &str, scope| RegionMask {
            id: id.into(),
            label: String::new(),
            kind: RegionKind::Exclude,
            display: None,
            rect: NormalizedRect::new(0.0, 0.0, 0.5, 0.5).unwrap(),
            enabled: true,
            scope,
        };
        let saved = PrivacyPolicy { regions: vec![zone("saved", RuleScope::Persistent)], ..PrivacyPolicy::default() };
        let launcher = PrivacyPolicyHandle::new(PrivacyProfile::Default, saved.clone()).unwrap();
        let masks = LauncherMasks::default();
        launcher.update(PolicyEdit::AddRegion(zone("drawn", RuleScope::Session)), PolicyOrigin::Session).unwrap();
        launcher.update(PolicyEdit::AddRegion(zone("cli", RuleScope::Session)), PolicyOrigin::Cli).unwrap();
        masks.follow(&launcher.load(), Some("drawn"));
        assert_eq!(masks.regions(), [zone("drawn", RuleScope::Session)]);

        let session = PrivacyPolicyHandle::new(PrivacyProfile::Default, saved).unwrap();
        masks.apply(&session).unwrap();
        assert_eq!(session.load().revision(), 1);
        assert!(session.load().policy().regions.contains(&zone("drawn", RuleScope::Session)));
        session.update(PolicyEdit::PromoteRegion("drawn".into()), PolicyOrigin::Profile).unwrap();
        masks.follow(&session.load(), None);
        assert!(masks.regions().is_empty(), "a promoted zone is saved, so the next session reads it from disk");

        let refused = PrivacyPolicyHandle::default();
        refused.update(PolicyEdit::AddRegion(zone("drawn", RuleScope::Session)), PolicyOrigin::Session).unwrap();
        masks.follow(&refused.load(), Some("drawn"));
        refused.update(PolicyEdit::RemoveRegion("drawn".into()), PolicyOrigin::Session).unwrap();
        refused.update(PolicyEdit::AddRegion(zone("drawn", RuleScope::Persistent)), PolicyOrigin::Profile).unwrap();
        assert!(masks.apply(&refused).is_err(), "a zone the session cannot take stops it from starting");
    }

    fn rule(id: &str, mode: RuleMode, scope: RuleScope) -> AppRule {
        AppRule {
            enabled: true,
            id: id.into(),
            label: format!("{id} label"),
            mode,
            matcher: AppMatch { app_id: Some(format!("org.example.{id}")), ..AppMatch::default() },
            scope,
        }
    }

    fn region(id: &str) -> RegionMask {
        RegionMask {
            id: id.into(),
            label: "Chat".into(),
            kind: RegionKind::Exclude,
            display: Some("DP-1".into()),
            rect: NormalizedRect::new(0.75, 0.0, 0.25, 0.4).unwrap(),
            enabled: true,
            scope: RuleScope::Persistent,
        }
    }

    fn saved() -> Preferences {
        let mut strict = PrivacyProfile::Strict.template().unwrap();
        strict.app_rules.push(rule("vault", RuleMode::Deny, RuleScope::Persistent));
        strict.regions.push(region("z1"));
        let mut default = PrivacyPolicy::default();
        default.shields.mask_notifications = true;
        Preferences {
            active_profile: PrivacyProfile::Default,
            profiles: BTreeMap::from([(PrivacyProfile::Default, default), (PrivacyProfile::Strict, strict)]),
        }
    }

    fn write(path: &Path, text: &str) {
        fs::write(path, text).unwrap();
        #[cfg(unix)]
        fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    }

    fn private_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        fs::set_permissions(dir.path(), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        dir
    }

    fn load_error(text: &str) -> String {
        let dir = private_dir();
        let path = dir.path().join(FILE_NAME);
        write(&path, text);
        let error = Preferences::load(&path).unwrap_err().to_string();
        assert!(error.contains(&path.display().to_string()), "error does not name the file: {error}");
        error
    }

    #[test]
    fn config_dir_takes_an_absolute_override_and_refuses_a_relative_one() {
        let absolute = std::env::temp_dir().join("opendyv-config");
        assert_eq!(config_dir(Some(absolute.clone().into())).unwrap(), absolute);
        let relative = config_dir(Some("relative/dir".into())).unwrap_err().to_string();
        assert!(relative.contains(CONFIG_DIR_ENV) && relative.contains("relative/dir"), "{relative}");
        assert_eq!(config_dir(Some(OsString::new())).ok(), config_dir(None).ok());
    }

    fn named(name: &str) -> PrivacyProfile {
        PrivacyProfile::try_from(name.to_owned()).unwrap()
    }

    #[test]
    fn schema_one_migrates_without_rewriting_or_losing_saved_policies() {
        let dir = private_dir();
        let path = dir.path().join(FILE_NAME);
        let mut original = saved();
        original.active_profile = PrivacyProfile::Strict;
        let legacy = json!({"schema": 1, "active_profile": "Strict", "profiles": original.profiles});
        write(&path, &legacy.to_string());
        let loaded = Preferences::load(&path).unwrap().unwrap();
        assert_eq!(loaded, original);
        assert_eq!(fs::read_to_string(&path).unwrap(), legacy.to_string());
        loaded.save(&path).unwrap();
        let mut expected = legacy;
        expected["schema"] = json!(2);
        assert_eq!(serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(), expected);
        assert_eq!(Preferences::load(&path).unwrap(), Some(original));
    }

    #[test]
    fn bad_names_duplicates_and_missing_profiles_fail_closed() {
        for name in ["", " ", " demo", "demo ", "-demo", "a/b", "a\nb", "a\u{1b}", "a\u{202e}", &"a".repeat(65)] {
            assert!(PrivacyProfile::try_from(name.to_owned()).is_err());
            let text = json!({"schema": 2, "profiles": { (name): {} }}).to_string();
            assert!(load_error(&text).contains("1 to 64"));
        }
        assert_eq!(named(&"a".repeat(64)).name().len(), 64);
        for text in [
            r#"{"schema":2,"profiles":{"Demo":{},"dEMO":{}}}"#,
            r#"{"schema":2,"profiles":{"Demo":{},"Demo":{}}}"#,
            r#"{"schema":2,"profiles":{"Default":{},"DEFAULT":{}}}"#,
            r#"{"schema":2,"profiles":{"Demo":{"shields":{"future":true}}}}"#,
            r#"{"schema":2,"active_profile":"absent"}"#,
            r#"{"schema":1,"active_profile":"Demo","profiles":{"Demo":{}}}"#,
            r#"{"schema":1,"profiles":{"strict":{}}}"#,
        ] {
            load_error(text);
        }
    }

    #[test]
    fn profile_edits_round_trip_and_follow_the_active_name() {
        use ProfileEdit::*;
        let dir = private_dir();
        let path = dir.path().join(FILE_NAME);
        let mut prefs = saved();
        let cli = CliPrivacy::default();
        prefs.save(&path).unwrap();
        let fresh = named("Work_1");
        let draft = named("Work 2");
        let edit = |prefs: &mut Preferences, change| {
            prefs.edit_profiles(&path, &cli, &prefs.policy_handle(&cli).unwrap(), None, change).unwrap();
            let loaded = Preferences::load(&path).unwrap().unwrap();
            assert_eq!(*prefs, loaded);
            *prefs = loaded;
        };
        edit(&mut prefs, Create { name: fresh.clone(), template: PrivacyProfile::Strict });
        assert_eq!(prefs.profile(&fresh), PrivacyProfile::Strict.template());
        edit(&mut prefs, Duplicate { name: draft.clone(), source: PrivacyProfile::Strict });
        assert_eq!(prefs.profile(&draft), prefs.profile(&PrivacyProfile::Strict));
        assert_ne!(prefs.profile(&draft), prefs.profile(&fresh));
        prefs.active_profile = draft.clone();
        prefs.save(&path).unwrap();
        edit(&mut prefs, Rename { source: named("work 2"), name: named("Review") });
        assert!(!prefs.profiles.contains_key(&draft));
        assert_eq!(prefs.active_profile.name(), "Review");
        assert_eq!(prefs.profile(&prefs.active_profile), prefs.profile(&PrivacyProfile::Strict));
        edit(&mut prefs, Rename { source: named("Review"), name: named("REVIEW") });
        assert_eq!(prefs.active_profile.name(), "REVIEW");
        edit(&mut prefs, Delete(fresh));
        assert_eq!(prefs.active_profile.name(), "REVIEW");
        edit(&mut prefs, Delete(named("review")));
        assert_eq!(prefs, saved());
    }

    #[test]
    fn refused_edits_leave_the_file_and_model_alone() {
        use ProfileEdit::*;
        let dir = private_dir();
        let path = dir.path().join(FILE_NAME);
        let mut prefs = saved();
        let name = named("Demo");
        prefs.profiles.insert(name.clone(), PrivacyPolicy::default());
        prefs.save(&path).unwrap();
        let before = fs::read(&path).unwrap();
        let original = prefs.clone();
        let cli = CliPrivacy { profile: Some(named("DEMO")), ..Default::default() };
        let handle = prefs.policy_handle(&cli).unwrap();
        for source in PrivacyProfile::BUILT_INS {
            assert!(matches!(
                prefs.edit_profiles(&path, &cli, &handle, None, Delete(source.clone())),
                Err(ProfileEditError::BuiltIn)
            ));
            let rename = Rename { source, name: named("Another") };
            assert!(matches!(prefs.edit_profiles(&path, &cli, &handle, None, rename), Err(ProfileEditError::BuiltIn)));
        }
        for edit in [Delete(name.clone()), Rename { source: name.clone(), name: named("Other") }] {
            assert!(matches!(prefs.edit_profiles(&path, &cli, &handle, None, edit), Err(ProfileEditError::Locked)));
        }
        let cli = CliPrivacy::default();
        let handle = prefs.policy_handle(&cli).unwrap();
        for edit in [
            Create { name: named("demo"), template: PrivacyProfile::Default },
            Duplicate { name: PrivacyProfile::Coding, source: name.clone() },
            Rename { source: name.clone(), name: PrivacyProfile::Default },
            Delete(named("absent")),
            Duplicate { name: named("New"), source: named("absent") },
        ] {
            assert!(prefs.edit_profiles(&path, &cli, &handle, None, edit).is_err());
        }
        assert!(prefs.edit_profiles(&path.join("invalid"), &cli, &handle, None, Delete(name)).is_err());
        assert_eq!(original, prefs);
        assert_eq!(before, fs::read(&path).unwrap());
    }

    #[test]
    fn concurrent_launchers_cannot_replace_a_newer_profile() {
        let dir = private_dir();
        let path = dir.path().join(FILE_NAME);
        let cli = CliPrivacy::default();
        let mut first = saved();
        first.profiles.insert(named("Demo"), PrivacyPolicy::default());
        first.save(&path).unwrap();
        let mut second = Preferences::load(&path).unwrap().unwrap();
        let handle = second.policy_handle(&cli).unwrap();
        let edit = || ProfileEdit::Switch(PrivacyProfile::Strict);
        let guard = lock_preferences(&path).unwrap();
        assert!(matches!(second.edit_profiles(&path, &cli, &handle, None, edit()), Err(ProfileEditError::Busy)));
        drop(guard);
        let rename = ProfileEdit::Rename { source: named("Demo"), name: named("DEMO") };
        first.edit_profiles(&path, &cli, &first.policy_handle(&cli).unwrap(), None, rename).unwrap();
        assert!(matches!(second.edit_profiles(&path, &cli, &handle, None, edit()), Err(ProfileEditError::Changed)));
        let disk = Preferences::load(&path).unwrap().unwrap();
        assert!(disk.same_document(&first));
        assert_eq!(handle.load().active_profile(), PrivacyProfile::Default);
    }

    #[test]
    fn save_then_load_round_trips_and_leaves_no_temporary_file() {
        let dir = private_dir();
        let path = dir.path().join("nested").join(FILE_NAME);
        let preferences = saved();
        preferences.save(&path).unwrap();
        assert_eq!(Preferences::load(&path).unwrap(), Some(preferences.clone()));
        let mut changed = preferences;
        changed.active_profile = PrivacyProfile::Strict;
        changed.save(&path).unwrap();
        assert_eq!(Preferences::load(&path).unwrap(), Some(changed));
        let names: Vec<_> = fs::read_dir(parent(&path)).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(names, [FILE_NAME]);
        let document: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(document["schema"], 2);
        assert_eq!(document["active_profile"], "Strict");
        assert_eq!(document["profiles"]["Strict"]["regions"][0]["rect"], json!([0.75, 0.0, 0.25, 0.4]));
    }

    #[test]
    fn save_drops_rules_and_regions_that_are_not_persistent() {
        let dir = private_dir();
        let path = dir.path().join(FILE_NAME);
        let mut preferences = saved();
        let strict = preferences.profiles.get_mut(&PrivacyProfile::Strict).unwrap();
        strict.app_rules.push(rule("chat", RuleMode::Deny, RuleScope::Session));
        let later = std::time::Instant::now() + std::time::Duration::from_secs(60);
        strict.regions.push(RegionMask { scope: RuleScope::TemporaryUntil(later), ..region("z2") });
        let json = preferences.export_profile(&PrivacyProfile::Strict).unwrap();
        let export = Preferences::parse(&path, json.as_bytes()).unwrap();
        assert_eq!(export.profiles.len(), 1);
        assert_eq!(export.profile(&PrivacyProfile::Strict), saved().profile(&PrivacyProfile::Strict));
        preferences.save(&path).unwrap();
        assert_eq!(Preferences::load(&path).unwrap(), Some(saved()));
    }

    #[test]
    fn missing_file_and_missing_directory_load_as_nothing() {
        let dir = private_dir();
        assert_eq!(Preferences::load(&dir.path().join(FILE_NAME)).unwrap(), None);
        assert_eq!(Preferences::load(&dir.path().join("absent").join(FILE_NAME)).unwrap(), None);
    }

    #[test]
    fn saving_keeps_only_the_persistent_profile_layer() {
        let mut preferences = saved();
        let cli =
            CliPrivacy { profile: None, restrictions: vec![PolicyEdit::AddPreset(SensitiveAppPreset::Terminals)] };
        let handle = preferences.policy_handle(&cli).unwrap();
        handle
            .update(PolicyEdit::AddAppRule(rule("chat", RuleMode::Deny, RuleScope::Session)), PolicyOrigin::Session)
            .unwrap();
        handle.update(PolicyEdit::SetShield(Shield::MaskSelf, true), PolicyOrigin::Session).unwrap();
        handle.update(PolicyEdit::AddRegion(region("z2")), PolicyOrigin::Profile).unwrap();
        let state = handle.load();
        assert!(state.policy().presets.contains(&SensitiveAppPreset::Terminals));

        preferences.remember(&state);
        let dir = private_dir();
        let path = dir.path().join(FILE_NAME);
        preferences.save(&path).unwrap();
        let stored = Preferences::load(&path).unwrap().unwrap().profile(&PrivacyProfile::Default).unwrap();
        assert_eq!(&stored, state.persistent_policy());
        assert_eq!(stored.regions, [region("z2")]);
        assert!(stored.app_rules.is_empty() && stored.presets.is_empty() && !stored.shields.mask_self);
    }

    #[test]
    fn corrupt_files_fail_closed_with_the_file_named() {
        for text in ["", "{", "[]", "{\"schema\": \"1\"}", "{\"schema\": 1, \"profiles\": []}"] {
            let error = load_error(text);
            assert!(error.starts_with("cannot parse privacy preferences"), "{text:?}: {error}");
        }
        let invalid_rect = r#"{"schema": 1, "profiles": {"Default": {"regions": [
            {"id": "z1", "label": "Chat", "kind": "exclude", "rect": [0.5, 0.0, 0.75, 0.5]}]}}}"#;
        assert!(load_error(invalid_rect).contains("must be finite, inside [0, 1] and non-empty"));
        let duplicate = r#"{"schema": 1, "profiles": {"Default": {}, "Default": {"mask_style": "solid_black"}}}"#;
        assert!(load_error(duplicate).contains("duplicate profile `Default`"));
        assert!(load_error(r#"{"schema": 1, "profiles": {"Paranoid": {}}}"#).contains("custom profile in schema 1"));
    }

    #[test]
    fn missing_newer_and_older_schemas_fail_closed() {
        assert!(load_error(r#"{"active_profile": "Strict"}"#).contains("no `schema` field"));
        let newer = load_error(r#"{"schema": 3, "profiles": {"Default": {"future_shield": true}}}"#);
        assert!(newer.contains("schema 3, but this build reads schemas 1 and 2"), "{newer}");
        assert!(load_error(r#"{"schema": 0}"#).contains("unsupported schema 0"));
    }

    #[test]
    fn unknown_fields_fail_closed_at_every_level() {
        for text in [
            r#"{"schema": 1, "curtain": true}"#,
            r#"{"schema": 1, "profiles": {"Default": {"future_rule": []}}}"#,
            r#"{"schema": 1, "profiles": {"Default": {"shields": {"mask_everything": true}}}}"#,
            r#"{"schema": 1, "profiles": {"Default": {"input_gates": {"confirm_on_paste": true}}}}"#,
            r#"{"schema": 1, "profiles": {"Default": {"app_rules": [
                {"id": "r1", "label": "Vault", "mode": "deny", "match": {"app_id": "org.example.Vault", "pid": 4}}]}}}"#,
        ] {
            assert!(load_error(text).contains("unknown field"), "{text}");
        }
    }

    #[test]
    fn the_adr_example_loads() {
        let dir = private_dir();
        let path = dir.path().join(FILE_NAME);
        write(
            &path,
            r#"{
              "schema": 1,
              "active_profile": "Default",
              "profiles": {
                "Default": {
                  "app_policy_mode": "denylist",
                  "presets": ["password_managers", "authenticators", "auth_prompts"],
                  "app_rules": [
                    { "id": "r1", "label": "Vault", "mode": "deny", "match": { "app_id": "org.example.Vault" } },
                    { "id": "r2", "label": "Private window", "mode": "deny", "match": { "title_glob": "*Private Browsing*" } }
                  ],
                  "regions": [
                    { "id": "z1", "label": "Chat", "kind": "exclude", "display": "DP-1", "rect": [0.75, 0.0, 0.25, 0.4], "enabled": true }
                  ],
                  "mask_style": "opaque_labeled",
                  "shields": {
                    "mask_self": true, "mask_notifications": false, "mask_password_fields": false,
                    "redact_secret_patterns": false, "mask_unknown_windows": false,
                    "blank_on_screen_lock": true, "mute_mic_on_curtain": true
                  },
                  "input_gates": {
                    "confirm_on_app_switch": false, "confirm_on_password_field": false,
                    "confirm_on_terminal_type": false, "denied_hotkeys": ["ctrl+alt+delete", "super+l"]
                  }
                }
              }
            }"#,
        );
        let policy = Preferences::load(&path).unwrap().unwrap().profile(&PrivacyProfile::Default).unwrap();
        assert_eq!(policy.app_rules.len(), 2);
        assert_eq!(policy.regions, [region("z1")]);
        assert_eq!(policy.input_gates.denied_hotkeys.len(), 2);
    }

    #[test]
    fn a_profile_missing_from_the_file_uses_its_template() {
        let preferences = saved();
        assert_eq!(preferences.profile(&PrivacyProfile::Coding).unwrap(), PrivacyProfile::Coding.template().unwrap());
        assert_ne!(preferences.profile(&PrivacyProfile::Strict).unwrap(), PrivacyProfile::Strict.template().unwrap());
    }

    #[test]
    fn a_cli_profile_overrides_the_saved_active_profile_and_locks_it() {
        let preferences = saved();
        let cli = CliPrivacy { profile: Some(PrivacyProfile::Strict), restrictions: Vec::new() };
        let handle = preferences.policy_handle(&cli).unwrap();
        let state = handle.load();
        assert_eq!(state.active_profile(), PrivacyProfile::Strict);
        assert_eq!(state.persistent_policy(), &preferences.profile(&PrivacyProfile::Strict).unwrap());
        assert!(state.is_locked(&PolicyLock::Profile));
        let back = PolicyEdit::SwitchProfile(
            PrivacyProfile::Default,
            Box::new(preferences.profile(&PrivacyProfile::Default).unwrap()),
        );
        assert_eq!(handle.update(back, PolicyOrigin::Session), Err(PolicyRefusal::Locked(PolicyLock::Profile)));
        assert_eq!(handle.load().active_profile(), PrivacyProfile::Strict);
    }

    #[test]
    fn cli_restrictions_beat_the_profile_and_live_session_overrides_cannot_weaken_them() {
        let preferences = saved();
        let cli = CliPrivacy {
            profile: None,
            restrictions: vec![
                PolicyEdit::SetShield(Shield::MaskSelf, true),
                PolicyEdit::AddPreset(SensitiveAppPreset::PasswordManagers),
                PolicyEdit::AddAppRule(rule("bank", RuleMode::Deny, RuleScope::Session)),
            ],
        };
        let handle = preferences.policy_handle(&cli).unwrap();
        assert!(!preferences.profile(&PrivacyProfile::Default).unwrap().shields.mask_self);
        assert!(handle.load().policy().shields.mask_self);

        for (edit, lock) in [
            (PolicyEdit::SetShield(Shield::MaskSelf, false), PolicyLock::Shield(Shield::MaskSelf)),
            (
                PolicyEdit::RemovePreset(SensitiveAppPreset::PasswordManagers),
                PolicyLock::Preset(SensitiveAppPreset::PasswordManagers),
            ),
            (PolicyEdit::RemoveAppRule("bank".into()), PolicyLock::AppRule("bank".into())),
        ] {
            for origin in [PolicyOrigin::Session, PolicyOrigin::Profile] {
                assert_eq!(handle.update(edit.clone(), origin), Err(PolicyRefusal::Locked(lock.clone())));
            }
        }
        let state = handle.load();
        assert!(state.policy().shields.mask_self);
        assert!(state.policy().presets.contains(&SensitiveAppPreset::PasswordManagers));
        assert!(state.policy().app_rules.iter().any(|rule| rule.id == "bank"));

        handle.update(PolicyEdit::SetShield(Shield::MaskNotifications, false), PolicyOrigin::Session).unwrap();
        assert!(!handle.load().policy().shields.mask_notifications);
    }

    #[test]
    fn the_cli_profile_switch_lands_before_the_cli_restrictions() {
        let mut preferences = saved();
        let mut single = PrivacyProfile::SingleApp.template().unwrap();
        single.app_rules.push(rule("editor", RuleMode::Allow, RuleScope::Persistent));
        preferences.profiles.insert(PrivacyProfile::SingleApp, single);
        let cli = CliPrivacy {
            profile: Some(PrivacyProfile::SingleApp),
            restrictions: vec![PolicyEdit::SetAppPolicyMode(AppPolicyMode::Allowlist)],
        };
        let handle = preferences.policy_handle(&cli).unwrap();
        let state = handle.load();
        assert_eq!(state.active_profile(), PrivacyProfile::SingleApp);
        assert_eq!(state.policy().app_policy_mode, AppPolicyMode::Allowlist);
        assert!(state.policy().app_rules.iter().any(|rule| rule.id == "editor"));
        assert!(state.is_locked(&PolicyLock::Profile) && state.is_locked(&PolicyLock::AppPolicyMode));

        let reversed =
            PrivacyPolicyHandle::new(PrivacyProfile::Default, preferences.profile(&PrivacyProfile::Default).unwrap());
        let reversed = reversed.unwrap();
        reversed.update(PolicyEdit::SetAppPolicyMode(AppPolicyMode::Allowlist), PolicyOrigin::Cli).unwrap();
        let switch = PolicyEdit::SwitchProfile(
            PrivacyProfile::SingleApp,
            Box::new(preferences.profile(&PrivacyProfile::SingleApp).unwrap()),
        );
        assert_eq!(reversed.update(switch, PolicyOrigin::Cli), Err(PolicyRefusal::Locked(PolicyLock::AppPolicyMode)));
    }

    #[test]
    fn a_cli_layer_that_would_weaken_the_policy_is_refused() {
        let preferences = saved();
        for edit in [
            PolicyEdit::SetShield(Shield::MaskNotifications, false),
            PolicyEdit::RemoveRegion("z1".into()),
            PolicyEdit::AddAppRule(rule("vault", RuleMode::Deny, RuleScope::Persistent)),
        ] {
            let cli = CliPrivacy { profile: None, restrictions: vec![edit] };
            let error = preferences.policy_handle(&cli).unwrap_err();
            assert!(
                matches!(&error, PrivacyError::Flag { refusal: PolicyRefusal::RestrictOnly(PolicyOrigin::Cli), .. }),
                "{cli:?}: {error:?}"
            );
        }
    }

    #[test]
    fn a_broken_profile_named_on_the_command_line_is_a_preferences_error() {
        let mut preferences = saved();
        let strict = preferences.profiles.get_mut(&PrivacyProfile::Strict).unwrap();
        strict.app_rules.push(rule("vault", RuleMode::Deny, RuleScope::Persistent));
        let cli = CliPrivacy { profile: Some(PrivacyProfile::Strict), restrictions: Vec::new() };
        let error = preferences.policy_handle(&cli).unwrap_err();
        assert!(matches!(error, PrivacyError::Profile(PolicyRefusal::Invalid(_))), "{error:?}");
    }

    #[test]
    fn a_flag_whose_id_a_saved_rule_uses_takes_the_next_free_one() {
        let mut preferences = saved();
        let default = preferences.profiles.get_mut(&PrivacyProfile::Default).unwrap();
        default.app_rules.push(rule("cli-deny-title-1", RuleMode::Deny, RuleScope::Persistent));
        default.regions.push(region("cli-mask-region-1"));
        let restrictions = vec![
            PolicyEdit::AddAppRule(rule("cli-deny-title-1", RuleMode::Deny, RuleScope::Session)),
            PolicyEdit::AddRegion(RegionMask { scope: RuleScope::Session, ..region("cli-mask-region-1") }),
        ];
        let state = preferences.policy_handle(&CliPrivacy { profile: None, restrictions }).unwrap().load();
        let rules: Vec<_> = state.policy().app_rules.iter().map(|rule| rule.id.as_str()).collect();
        let regions: Vec<_> = state.policy().regions.iter().map(|region| region.id.as_str()).collect();
        assert_eq!(rules, ["cli-deny-title-1", "cli-deny-title-1-2"]);
        assert_eq!(regions, ["cli-mask-region-1", "cli-mask-region-1-2"]);
    }

    #[test]
    fn profile_lenses_of_each_kind_round_trip_and_preserve_profiles_without_a_lens() {
        use opendyv_platform::{LensAppField, ProfileLens, WindowId};

        let dir = private_dir();
        let path = dir.path().join(FILE_NAME);
        let cases = [
            (
                "AppAny",
                ProfileLens::App { field: None, value: "org.example.Editor".into(), children: false },
                json!({"kind": "app", "value": "org.example.Editor"}),
            ),
            (
                "AppFieldChildren",
                ProfileLens::App { field: Some(LensAppField::WmClass), value: "Editor".into(), children: true },
                json!({"kind": "app", "field": "wm_class", "value": "Editor", "children": true}),
            ),
            (
                "WindowLens",
                ProfileLens::Window { id: WindowId(0x40_0003), children: true },
                json!({"kind": "window", "id": 0x40_0003u64, "children": true}),
            ),
            (
                "WorkspaceLens",
                ProfileLens::Workspace { name: "mail".into(), children: true },
                json!({"kind": "workspace", "name": "mail", "children": true}),
            ),
            ("PortalLens", ProfileLens::Portal, json!({"kind": "portal"})),
        ];

        let mut prefs = Preferences::default();
        prefs.profiles.insert(PrivacyProfile::Default, PrivacyPolicy::default());
        for (name, lens, _) in &cases {
            prefs.profiles.insert(named(name), PrivacyPolicy { lens: Some(lens.clone()), ..PrivacyPolicy::default() });
        }
        prefs.save(&path).unwrap();

        let raw: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(raw["profiles"]["Default"].get("lens").is_none(), "profiles without a lens omit `lens`: {raw}");
        for (name, _, expected_json) in &cases {
            assert_eq!(&raw["profiles"][*name]["lens"], expected_json, "{name}");
        }

        let loaded = Preferences::load(&path).unwrap().unwrap();
        assert_eq!(loaded, prefs);
        assert_eq!(loaded.profile(&PrivacyProfile::Default).unwrap().lens, None);
        for (name, expected_lens, _) in &cases {
            assert_eq!(loaded.profile(&named(name)).unwrap().lens.as_ref(), Some(expected_lens), "{name}");
            let exported = loaded.export_profile(&named(name)).unwrap();
            let reimported = Preferences::parse(&path, exported.as_bytes()).unwrap();
            assert_eq!(reimported.profile(&named(name)).unwrap().lens.as_ref(), Some(expected_lens), "{name}");
        }
    }

    #[test]
    fn invalid_profile_lenses_fail_closed() {
        for text in [
            r#"{"schema":2,"profiles":{"Default":{"lens":{"kind":"portal","children":true}}}}"#,
            r#"{"schema":2,"profiles":{"Default":{"lens":{"kind":"portal","children":false}}}}"#,
            r#"{"schema":2,"profiles":{"Default":{"lens":{"kind":"app","value":"   "}}}}"#,
            r#"{"schema":2,"profiles":{"Default":{"lens":{"kind":"app","value":"a\nb"}}}}"#,
            r#"{"schema":2,"profiles":{"Default":{"lens":{"kind":"workspace","name":""}}}}"#,
            r#"{"schema":2,"profiles":{"Default":{"lens":{"kind":"workspace","name":"1\n2"}}}}"#,
            r#"{"schema":2,"profiles":{"Default":{"lens":{"kind":"app","value":"x","extra":true}}}}"#,
            r#"{"schema":2,"profiles":{"Default":{"lens":{"kind":"unknown"}}}}"#,
        ] {
            load_error(text);
        }
    }

    #[test]
    fn cli_lens_overrides_profile_lens_without_changing_saved_preferences_and_locks_it() {
        use opendyv_platform::{LensAppField, LensSource, ProfileLens};

        let dir = private_dir();
        let path = dir.path().join(FILE_NAME);
        let saved_lens = ProfileLens::App {
            field: Some(LensAppField::AppId),
            value: "org.example.SecretEditor".into(),
            children: false,
        };
        let mut prefs = Preferences::default();
        prefs.profiles.insert(
            PrivacyProfile::Default,
            PrivacyPolicy { lens: Some(saved_lens.clone()), ..PrivacyPolicy::default() },
        );
        prefs.save(&path).unwrap();

        // Without CLI lens: profile lens is active and unlocked.
        let handle = prefs.policy_handle_with_lens(&CliPrivacy::default(), None).unwrap();
        let state = handle.load();
        assert_eq!(state.policy().lens.as_ref(), Some(&saved_lens));
        assert_eq!(state.lens_source(), Some(LensSource::Profile));
        assert!(!state.is_locked(&PolicyLock::Lens));
        assert_eq!(
            handle.update(PolicyEdit::SetLens(None), PolicyOrigin::Mcp),
            Err(PolicyRefusal::RestrictOnly(PolicyOrigin::Mcp))
        );

        // With CLI lens: CLI overrides effective lens, locks it, and leaves persistent profile untouched.
        let cli_lens = crate::privacy_args::LensChoice {
            request: crate::privacy_args::LensRequest::Workspace("SecretWork".into()),
            children: true,
        };
        let handle = prefs.policy_handle_with_lens(&CliPrivacy::default(), Some(&cli_lens)).unwrap();
        let state = handle.load();
        assert_eq!(state.policy().lens, Some(ProfileLens::Workspace { name: "SecretWork".into(), children: true }));
        assert_eq!(state.lens_source(), Some(LensSource::Flag));
        assert!(state.is_locked(&PolicyLock::Lens));
        assert_eq!(state.persistent_policy().lens.as_ref(), Some(&saved_lens));
        for origin in [PolicyOrigin::Profile, PolicyOrigin::Session] {
            assert_eq!(handle.update(PolicyEdit::SetLens(None), origin), Err(PolicyRefusal::Locked(PolicyLock::Lens)));
        }
        // Remembering and saving the state keeps the saved profile's lens, never the CLI override.
        let mut updated = prefs.clone();
        updated.remember(&handle.load());
        updated.save(&path).unwrap();
        let on_disk = Preferences::load(&path).unwrap().unwrap();
        assert_eq!(on_disk.profile(&PrivacyProfile::Default).unwrap().lens.as_ref(), Some(&saved_lens));

        // Diagnostics report source accurately and never leak target names.
        let unavailable = WindowTrackingProbe {
            capability: opendyv_platform::WindowTrackingCapability::Unavailable { reason: "not built".into() },
            source: None,
            limits: Vec::new(),
        };
        let from_profile = PrivacyDiagnostics::inspect_at_with_cli(
            Ok(path.clone()),
            &CliPrivacy::default(),
            None,
            unavailable.clone(),
            false,
            false,
        );
        assert_eq!(from_profile.to_json()["lens"], json!({"kind": "app", "children": false, "source": "profile"}));
        assert_eq!(from_profile.summary_json()["lens"], from_profile.to_json()["lens"]);
        assert!(!from_profile.to_json().to_string().contains("SecretEditor"));

        let from_flag = PrivacyDiagnostics::inspect_at_with_cli(
            Ok(path),
            &CliPrivacy::default(),
            Some(&cli_lens),
            unavailable,
            false,
            false,
        );
        assert_eq!(from_flag.to_json()["lens"], json!({"kind": "workspace", "children": true, "source": "flag"}));
        assert_eq!(from_flag.summary_json()["lens"], from_flag.to_json()["lens"]);
        let rendered = from_flag.to_json().to_string();
        assert!(!rendered.contains("SecretWork") && !rendered.contains("SecretEditor"), "{rendered}");
    }

    #[test]
    fn diagnostics_report_status_and_presence_without_rule_names() {
        let unavailable = WindowTrackingProbe {
            capability: opendyv_platform::WindowTrackingCapability::Unavailable { reason: "not built".into() },
            source: None,
            limits: Vec::new(),
        };
        let dir = private_dir();
        let path = dir.path().join(FILE_NAME);

        let missing = PrivacyDiagnostics::inspect_at(Ok(path.clone()), unavailable.clone(), true, false);
        assert_eq!(missing.status, PreferencesStatus::Missing);
        assert_eq!(missing.to_json()["has_app_rules"], false);
        assert_eq!(missing.to_json()["active_profile"], "Default");

        let mut preferences = saved();
        preferences.active_profile = PrivacyProfile::Strict;
        preferences.save(&path).unwrap();
        let loaded = PrivacyDiagnostics::inspect_at(Ok(path.clone()), unavailable.clone(), true, false);
        let json = loaded.to_json();
        assert_eq!(json["preferences"]["status"], "loaded");
        assert_eq!(json["preferences"]["path"], path.display().to_string());
        assert_eq!(json["preferences"]["error"], Value::Null);
        assert_eq!(json["active_profile"], "Strict");
        assert_eq!((json["has_app_rules"].clone(), json["has_regions"].clone()), (json!(true), json!(true)));
        assert_eq!(json["window_tracking"], json!({"capability": "unavailable", "reason": "not built"}));
        let summary = loaded.summary_json();
        assert_eq!(summary.as_object().unwrap().len(), 5, "{summary}");
        assert_eq!(summary["app_lens"], json!({"desktop": false, "portal_window": false}));
        assert_eq!(summary["lens"], Value::Null);
        assert!(summary.get("preferences").is_none() && summary.get("active_profile").is_none());
        for rendered in [json.to_string(), summary.to_string()] {
            assert!(!rendered.contains("vault") && !rendered.contains("Chat"), "{rendered}");
        }

        write(&path, r#"{"schema": 1, "profiles": {"Default": {"app_rules": [{"id": "secret-bank"}]}}}"#);
        let broken = PrivacyDiagnostics::inspect_at(Ok(path.clone()), unavailable.clone(), true, false);
        assert!(
            matches!(&broken.status, PreferencesStatus::Error(error) if error.contains(&path.display().to_string()))
        );
        assert_eq!(broken.summary, None);
        assert_eq!(broken.to_json()["active_profile"], Value::Null);
        let summary = broken.summary_json().to_string();
        assert!(!summary.contains("secret-bank") && !summary.contains(&path.display().to_string()), "{summary}");

        let unresolved = PrivacyDiagnostics::inspect_at(Err(PreferencesError::NoConfigDir), unavailable, false, true);
        assert_eq!(unresolved.to_json()["preferences"]["path"], Value::Null);
        assert_eq!(unresolved.to_json()["preferences"]["status"], "error");
    }

    #[test]
    fn doctor_diagnostics_reject_invalid_portal_lens_with_children_instead_of_reporting_active() {
        let invalid =
            crate::privacy_args::LensChoice { request: crate::privacy_args::LensRequest::Portal, children: true };
        let unavailable = WindowTrackingProbe {
            capability: opendyv_platform::WindowTrackingCapability::Unavailable { reason: "not built".into() },
            source: None,
            limits: Vec::new(),
        };

        // 1. With in-memory preferences (PrivacyOptions).
        let diag = PrivacyDiagnostics::inspect_with_options(&PrivacyOptions {
            preferences: Some(Preferences::default()),
            lens: Some(invalid.clone()),
            ..Default::default()
        });
        assert!(
            matches!(&diag.status, PreferencesStatus::Error(err) if err.contains("--lens-children")),
            "{:?}",
            diag.status
        );
        assert_eq!(diag.summary, None);
        assert_eq!(diag.to_json()["lens"], Value::Null);
        assert_eq!(diag.summary_json()["lens"], Value::Null);

        // 2. With missing preferences.json on disk.
        let dir = private_dir();
        let path = dir.path().join(FILE_NAME);
        let diag_missing = PrivacyDiagnostics::inspect_at_with_cli(
            Ok(path),
            &CliPrivacy::default(),
            Some(&invalid),
            unavailable,
            false,
            false,
        );
        assert!(
            matches!(&diag_missing.status, PreferencesStatus::Error(err) if err.contains("--lens-children")),
            "{:?}",
            diag_missing.status
        );
        assert_eq!(diag_missing.summary, None);
        assert_eq!(diag_missing.to_json()["lens"], Value::Null);
    }

    #[test]
    fn the_set_of_presets_survives_a_round_trip() {
        let dir = private_dir();
        let path = dir.path().join(FILE_NAME);
        let mut preferences = Preferences::default();
        let policy = PrivacyPolicy { presets: BTreeSet::from(SensitiveAppPreset::ALL), ..PrivacyPolicy::default() };
        preferences.profiles.insert(PrivacyProfile::SingleApp, policy.clone());
        preferences.save(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"Single-App\""), "{text}");
        assert_eq!(Preferences::load(&path).unwrap().unwrap().profile(&PrivacyProfile::SingleApp).unwrap(), policy);
    }

    #[cfg(unix)]
    mod unix {
        use std::os::unix::fs::{PermissionsExt, symlink};

        use super::*;

        fn mode(path: &Path) -> u32 {
            fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
        }

        #[test]
        fn save_creates_an_owner_only_directory_and_file() {
            let dir = private_dir();
            let config = dir.path().join("opendyv");
            let path = config.join(FILE_NAME);
            saved().save(&path).unwrap();
            assert_eq!(mode(&config), 0o700);
            assert_eq!(mode(&path), 0o600);
            saved().save(&path).unwrap();
            assert_eq!(mode(&path), 0o600);
        }

        #[test]
        fn a_readable_file_is_tightened_before_it_is_read() {
            let dir = private_dir();
            let path = dir.path().join(FILE_NAME);
            saved().save(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(Preferences::load(&path).unwrap(), Some(saved()));
            assert_eq!(mode(&path), 0o600);
        }

        #[test]
        fn writable_files_and_directories_and_symlinks_are_refused() {
            let dir = private_dir();
            let path = dir.path().join(FILE_NAME);
            saved().save(&path).unwrap();

            fs::set_permissions(&path, fs::Permissions::from_mode(0o620)).unwrap();
            let error = Preferences::load(&path).unwrap_err().to_string();
            assert!(error.contains("group or others can write to it"), "{error}");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o777)).unwrap();
            let error = Preferences::load(&path).unwrap_err().to_string();
            assert!(error.contains(&dir.path().display().to_string()) && error.contains("can write"), "{error}");
            assert!(saved().save(&path).unwrap_err().to_string().contains("can write"));
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();

            let target = dir.path().join("elsewhere.json");
            fs::rename(&path, &target).unwrap();
            symlink(&target, &path).unwrap();
            let error = Preferences::load(&path).unwrap_err().to_string();
            assert!(error.contains("symbolic link"), "{error}");
        }

        #[test]
        fn a_non_regular_file_is_refused_without_blocking() {
            let dir = private_dir();
            let path = dir.path().join(FILE_NAME);
            let fifo = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: `fifo` is a valid NUL-terminated path that outlives the call.
            assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
            let error = Preferences::load(&path).unwrap_err().to_string();
            assert!(error.contains("not a regular file"), "{error}");
        }

        #[test]
        fn files_owned_by_another_user_are_refused() {
            assert_eq!(ownership_problem(1000, 0o600, 1000), None);
            assert_eq!(ownership_problem(1001, 0o600, 1000), Some("another user owns it"));
            assert_eq!(ownership_problem(1000, 0o602, 1000), Some("group or others can write to it"));
            assert_eq!(ownership_problem(1000, 0o40755, 1000), None);
        }
    }
}
