use opendyv_platform::{
    AppMatch, AppPolicyMode, AppRule, Hotkey, InputGate, LensScope, LensTarget, NormalizedRect, PolicyEdit,
    PrivacyProfile, ProfileLens, RegionKind, RegionMask, RuleMode, RuleScope, Shield, WindowId, WindowSnapshot,
};

pub(crate) use opendyv_platform::LensAppField as AppField;

use crate::preferences::CliPrivacy;
use opendyv_platform::privacy::SecretPatterns;

#[derive(Debug, Default, Clone, clap::Args)]
pub struct PrivacyArgs {
    #[arg(long, value_name = "NAME", value_parser = ParseProfile, help_heading = "Privacy",
          help = "Select a saved or built-in privacy profile by name (case-insensitive)")]
    privacy_profile: Option<PrivacyProfile>,
    #[arg(long = "deny-app", value_name = "[FIELD=]ID", value_parser = parse_app, help_heading = "Privacy",
          help = "Hide an app and refuse input to it, by app_id, wm_class, executable or bundle_id; any of them without FIELD= (repeatable)")]
    deny_apps: Vec<AppMatcher>,
    #[arg(long = "deny-title", value_name = "GLOB", value_parser = parse_title, help_heading = "Privacy",
          help = "Hide windows whose title matches GLOB (* and ?) and refuse input to them (repeatable)")]
    deny_titles: Vec<String>,
    #[arg(long = "allow-app", value_name = "[FIELD=]ID", value_parser = parse_app, help_heading = "Privacy",
          help = "Show only apps and windows an allow rule covers, saved ones included, hiding the rest and refusing input to them (repeatable)")]
    allow_apps: Vec<AppMatcher>,
    #[arg(long = "allow-title", value_name = "GLOB", value_parser = parse_title, help_heading = "Privacy",
          help = "Show only windows whose title matches GLOB, with --allow-app apps and saved allow rules (repeatable)")]
    allow_titles: Vec<String>,
    #[arg(long = "mask-region", value_name = "X,Y,W,H[:LABEL]", value_parser = parse_region, help_heading = "Privacy",
          help = "Hide a region of the display, in fractions of its size, and refuse input there (repeatable)")]
    mask_regions: Vec<(NormalizedRect, String)>,
    #[arg(long, visible_alias = "geofence", value_name = "X,Y,W,H", value_parser = parse_rect,
          help_heading = "Privacy",
          help = "Show only this region of the display, in fractions of its size, and refuse input outside it")]
    spotlight: Option<NormalizedRect>,
    #[arg(long = "deny-hotkeys", value_name = "CHORD,...", value_delimiter = ',', value_parser = parse_hotkey,
          help_heading = "Privacy", help = "Refuse these key chords, such as ctrl+alt+delete,super+l (repeatable)")]
    deny_hotkeys: Vec<Hotkey>,
    #[arg(long, help_heading = "Privacy", help = "Ask here before input reaches a different app")]
    confirm_on_app_switch: bool,
    #[arg(
        long,
        help_heading = "Privacy",
        help = "Ask before typing into a password field. Refuse keyboard input if AT-SPI2 focus is unreadable"
    )]
    confirm_on_password_field: bool,
    #[arg(long, help_heading = "Privacy", help = "Ask here before text, Enter or a paste reaches a terminal")]
    confirm_on_terminal_type: bool,
    #[arg(
        long,
        help_heading = "Privacy",
        help = "Hide windows you have not accepted; with no way to accept one yet, every window no allow rule covers"
    )]
    mask_unknown_windows: bool,
    #[arg(long, help_heading = "Privacy", help = "Hide opendyv's own windows")]
    mask_self: bool,
    #[arg(long, help_heading = "Privacy", help = "Mask secrets in visible AT-SPI2 text before encoding")]
    redact_secret_patterns: bool,
    #[arg(long, value_name = "FILE", value_parser = parse_secret_patterns, help_heading = "Privacy",
        help = "Enable secret masking and add literal or regex patterns from a local JSON array")]
    secret_patterns_file: Option<SecretPatterns>,
}

#[derive(Debug, Default, Clone, clap::Args)]
pub struct LensArgs {
    #[arg(long, value_name = "APP|WINDOW_ID|portal", value_parser = parse_app_lens, group = "lens",
          conflicts_with_all = ["workspace_lens", "no_video"], help_heading = "Privacy",
          help = "Share only one app's windows, by [FIELD=]ID as for --deny-app, or one window by its id; `portal` picks a window in the desktop portal, watch-only")]
    app_lens: Option<LensRequest>,
    #[arg(long, value_name = "NAME|INDEX", value_parser = parse_workspace_lens, group = "lens",
          conflicts_with_all = ["no_video"], help_heading = "Privacy",
          help = "Share only one workspace, by its name or number")]
    workspace_lens: Option<LensRequest>,
    #[arg(
        long,
        requires = "lens",
        help_heading = "Privacy",
        help = "Also share the dialogs, menus and other child windows of the windows a lens shares"
    )]
    lens_children: bool,
}

#[derive(Debug, Default, Clone, clap::Args)]
pub struct DoctorLensArgs {
    #[arg(long, value_name = "APP|WINDOW_ID|portal", value_parser = parse_app_lens, group = "lens",
          conflicts_with = "workspace_lens", help_heading = "Privacy",
          help = "Preview an --app-lens override without modifying saved preferences")]
    app_lens: Option<LensRequest>,
    #[arg(long, value_name = "NAME|INDEX", value_parser = parse_workspace_lens, group = "lens",
          help_heading = "Privacy",
          help = "Preview a --workspace-lens override without modifying saved preferences")]
    workspace_lens: Option<LensRequest>,
    #[arg(
        long,
        requires = "lens",
        help_heading = "Privacy",
        help = "Preview including child windows and dialogs with the lens flag"
    )]
    lens_children: bool,
}

impl DoctorLensArgs {
    pub fn choice(&self) -> Option<LensChoice> {
        let request = self.app_lens.clone().or_else(|| self.workspace_lens.clone())?;
        Some(LensChoice { request, children: self.lens_children })
    }
}

/// What `--app-lens` or `--workspace-lens` asked to share, before the session's window tracker
/// names the windows it means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LensRequest {
    Window(WindowId),
    App(AppMatcher),
    Workspace(String),
    Portal,
}

/// The lens a session asked for, as the command line gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LensChoice {
    pub request: LensRequest,
    pub children: bool,
}

/// The lens a session runs with: one on its desktop, or the window a portal streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionLens {
    Desktop(LensScope),
    Portal,
}

impl LensArgs {
    pub fn choice(&self) -> Option<LensChoice> {
        let request = self.app_lens.clone().or_else(|| self.workspace_lens.clone())?;
        Some(LensChoice { request, children: self.lens_children })
    }
}

impl LensChoice {
    pub fn is_portal(&self) -> bool {
        self.request == LensRequest::Portal
    }

    pub fn from_profile(lens: &ProfileLens) -> Self {
        match lens {
            ProfileLens::App { field, value, children } => Self {
                request: LensRequest::App(AppMatcher { field: *field, value: value.clone() }),
                children: *children,
            },
            ProfileLens::Window { id, children } => Self { request: LensRequest::Window(*id), children: *children },
            ProfileLens::Workspace { name, children } => {
                Self { request: LensRequest::Workspace(name.clone()), children: *children }
            }
            ProfileLens::Portal => Self { request: LensRequest::Portal, children: false },
        }
    }

    pub fn to_profile(&self) -> Result<ProfileLens, &'static str> {
        match &self.request {
            LensRequest::Portal if self.children => Err(
                "--lens-children needs a window, app or workspace lens, since the portal streams only the window you pick",
            ),
            LensRequest::Portal => Ok(ProfileLens::Portal),
            LensRequest::App(app) => {
                Ok(ProfileLens::App { field: app.field, value: app.value.clone(), children: self.children })
            }
            LensRequest::Window(id) => Ok(ProfileLens::Window { id: *id, children: self.children }),
            LensRequest::Workspace(name) => Ok(ProfileLens::Workspace { name: name.clone(), children: self.children }),
        }
    }

    pub fn flag(&self) -> &'static str {
        if matches!(self.request, LensRequest::Workspace(_)) { "--workspace-lens" } else { "--app-lens" }
    }

    /// Names the windows this lens means in `snapshot`. A window id must name a window in it, an
    /// app must have a window in it, and a workspace must be shown or hold a window in it. An app
    /// with no FIELD= matches by the first identity field, in `--deny-app` order, that any of its
    /// windows carries.
    pub fn resolve(&self, snapshot: &WindowSnapshot) -> Result<SessionLens, String> {
        let flag = self.flag();
        let target = match &self.request {
            LensRequest::Portal if self.children => {
                return Err(format!(
                    "{flag}: --lens-children needs a window, app or workspace lens, since the portal streams only the window you pick"
                ));
            }
            LensRequest::Portal => return Ok(SessionLens::Portal),
            LensRequest::Window(id) => {
                snapshot.window(*id).ok_or_else(|| format!("{flag}: no window {id} is open on this desktop"))?;
                LensTarget::Window(*id)
            }
            LensRequest::App(app) => {
                let fields = app.field.map_or(AppField::ALL.to_vec(), |field| vec![field]);
                let matcher = fields
                    .into_iter()
                    .map(|field| field.matcher(&app.value))
                    .find(|matcher| snapshot.windows().iter().any(|window| matcher.matches(&window.identity())))
                    .ok_or_else(|| {
                        format!("{flag}: no window of that app is open on this desktop; start the app first")
                    })?;
                LensTarget::App(matcher)
            }
            LensRequest::Workspace(name) => {
                let mut known: Vec<&str> = snapshot
                    .shown_workspaces()
                    .iter()
                    .map(|shown| shown.name.as_str())
                    .chain(snapshot.windows().iter().filter_map(|window| window.workspace.as_deref()))
                    .collect();
                known.sort_unstable();
                known.dedup();
                if !known.contains(&name.as_str()) {
                    let known = if known.is_empty() { "none".to_owned() } else { known.join(", ") };
                    return Err(format!(
                        "{flag}: no workspace {name:?} is shown or holds a window on this desktop (known: {known})"
                    ));
                }
                LensTarget::Workspace(name.clone())
            }
        };
        Ok(SessionLens::Desktop(LensScope { target, children: self.children }))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppMatcher {
    pub(crate) field: Option<AppField>,
    pub(crate) value: String,
}

impl PrivacyArgs {
    pub fn check_profile(&self) -> anyhow::Result<()> {
        use crate::preferences::{Preferences, PrivacyError, preferences_path};

        if let Some(name) = &self.privacy_profile
            && !name.is_builtin()
        {
            let saved = preferences_path()
                .and_then(|path| Preferences::load(&path))
                .map_err(|_| anyhow::anyhow!(crate::runner::UNUSABLE_PREFERENCES))?;
            if !saved.is_some_and(|prefs| prefs.profiles.contains_key(name)) {
                return Err(PrivacyError::UnknownProfile.into());
            }
        }
        Ok(())
    }

    /// The command-line layer of the session's policy. The profile switch lands first, then the
    /// restrictions. The allow rules and the switch to an allowlist they need come before the
    /// shields, so a saved unknown-window shield refuses them and a command-line one does not.
    pub fn cli_privacy(&self) -> CliPrivacy {
        let mut edits = Vec::new();
        let rule = |id: String, mode: RuleMode, matcher: AppMatch| {
            PolicyEdit::AddAppRule(AppRule {
                enabled: true,
                id,
                label: String::new(),
                mode,
                matcher,
                scope: RuleScope::Session,
            })
        };
        let app_rules = |verb: &str, mode: RuleMode, apps: &[AppMatcher]| {
            apps.iter()
                .enumerate()
                .flat_map(|(n, app)| {
                    let fields = app.field.map_or(AppField::ALL.to_vec(), |field| vec![field]);
                    fields.into_iter().map(move |field| {
                        rule(format!("cli-{verb}-app-{}-{}", n + 1, field.name()), mode, field.matcher(&app.value))
                    })
                })
                .collect::<Vec<_>>()
        };
        let title_rules = |verb: &str, mode: RuleMode, titles: &[String]| {
            titles
                .iter()
                .enumerate()
                .map(|(n, glob)| {
                    let matcher = AppMatch { title_glob: Some(glob.clone()), ..AppMatch::default() };
                    rule(format!("cli-{verb}-title-{}", n + 1), mode, matcher)
                })
                .collect::<Vec<_>>()
        };
        edits.extend(app_rules("deny", RuleMode::Deny, &self.deny_apps));
        edits.extend(title_rules("deny", RuleMode::Deny, &self.deny_titles));
        let region = |id: String, kind: RegionKind, rect: NormalizedRect, label: &str| {
            PolicyEdit::AddRegion(RegionMask {
                id,
                label: label.to_owned(),
                kind,
                display: None,
                rect,
                enabled: true,
                scope: RuleScope::Session,
            })
        };
        for (n, (rect, label)) in self.mask_regions.iter().enumerate() {
            edits.push(region(format!("cli-mask-region-{}", n + 1), RegionKind::Exclude, *rect, label));
        }
        if let Some(rect) = self.spotlight {
            edits.push(region("cli-spotlight".into(), RegionKind::Spotlight, rect, ""));
        }
        edits.extend(self.deny_hotkeys.iter().cloned().map(PolicyEdit::AddDeniedHotkey));
        for (on, gate) in [
            (self.confirm_on_app_switch, InputGate::ConfirmOnAppSwitch),
            (self.confirm_on_password_field, InputGate::ConfirmOnPasswordField),
            (self.confirm_on_terminal_type, InputGate::ConfirmOnTerminalType),
        ] {
            if on {
                edits.push(PolicyEdit::SetInputGate(gate, true));
            }
        }
        let allows = app_rules("allow", RuleMode::Allow, &self.allow_apps)
            .into_iter()
            .chain(title_rules("allow", RuleMode::Allow, &self.allow_titles))
            .collect::<Vec<_>>();
        if !allows.is_empty() {
            edits.extend(allows);
            edits.push(PolicyEdit::SetAppPolicyMode(AppPolicyMode::Allowlist));
        }
        if let Some(patterns) = &self.secret_patterns_file {
            edits.push(PolicyEdit::AddSecretPatterns(patterns.clone()));
        }
        for (on, shield) in [
            (self.redact_secret_patterns || self.secret_patterns_file.is_some(), Shield::RedactSecretPatterns),
            (self.mask_unknown_windows, Shield::MaskUnknownWindows),
            (self.mask_self, Shield::MaskSelf),
        ] {
            if on {
                edits.push(PolicyEdit::SetShield(shield, true));
            }
        }
        CliPrivacy { profile: self.privacy_profile.clone(), restrictions: edits }
    }
}

pub fn flag_of(edit: &PolicyEdit) -> String {
    let kebab = |name: &str| format!("--{}", name.replace('_', "-"));
    match edit {
        PolicyEdit::AddAppRule(rule) => {
            let verb = if rule.mode == RuleMode::Deny { "deny" } else { "allow" };
            let noun = if rule.matcher.title_glob.is_some() { "title" } else { "app" };
            format!("--{verb}-{noun}")
        }
        PolicyEdit::SetAppPolicyMode(_) => "--allow-app or --allow-title".into(),
        PolicyEdit::AddRegion(region) if region.kind == RegionKind::Spotlight => "--spotlight".into(),
        PolicyEdit::AddRegion(_) => "--mask-region".into(),
        PolicyEdit::AddDeniedHotkey(_) => "--deny-hotkeys".into(),
        PolicyEdit::SetInputGate(gate, _) => kebab(gate.name()),
        PolicyEdit::AddSecretPatterns(_) => "--secret-patterns-file".into(),
        PolicyEdit::SetShield(shield, _) => kebab(shield.name()),
        PolicyEdit::SetLens(Some(ProfileLens::Workspace { .. })) => "--workspace-lens".into(),
        PolicyEdit::SetLens(_) => "--app-lens".into(),
        PolicyEdit::SwitchProfile(..) => "--privacy-profile".into(),
        _ => "a privacy flag".into(),
    }
}

#[derive(Clone)]
pub(crate) struct ParseProfile;

impl clap::builder::TypedValueParser for ParseProfile {
    type Value = PrivacyProfile;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &std::ffi::OsStr,
    ) -> Result<Self::Value, clap::Error> {
        let flag = arg.and_then(|arg| arg.get_long()).unwrap_or("privacy-profile");
        let invalid = |why: &str| {
            clap::Error::raw(clap::error::ErrorKind::ValueValidation, format!("invalid --{flag}: {why}")).with_cmd(cmd)
        };
        let raw = value.to_str().ok_or_else(|| invalid("expected an ASCII name"))?;
        PrivacyProfile::try_from(raw.to_owned()).map_err(invalid)
    }
}

fn parse_secret_patterns(path: &str) -> Result<SecretPatterns, &'static str> {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|_| "cannot open secret patterns file")?;
    if !file.metadata().is_ok_and(|meta| meta.is_file()) {
        return Err("expected a regular file for secret patterns");
    }
    let mut bytes = Vec::new();
    file.take(65537).read_to_end(&mut bytes).map_err(|_| "cannot read secret patterns file")?;
    if bytes.len() > 65536 {
        return Err("secret patterns file exceeds 64 KiB");
    }
    serde_json::from_slice(&bytes).map_err(|_| "expected a JSON array of up to 16 literal or regex patterns, each 1 to 512 bytes, with valid bounded expressions")
}

pub(crate) fn parse_app(raw: &str) -> Result<AppMatcher, String> {
    let (field, value) = match raw.split_once('=') {
        Some((name, value)) => {
            let field = AppField::ALL.into_iter().find(|field| field.name() == name.trim()).ok_or_else(|| {
                format!("expected FIELD to be one of {}", AppField::ALL.map(AppField::name).join(", "))
            })?;
            (Some(field), value)
        }
        None => (None, raw),
    };
    let value = value.trim();
    if value.is_empty() {
        return Err("expected an app identity".into());
    }
    Ok(AppMatcher { field, value: value.to_owned() })
}

pub(crate) fn parse_window_id(raw: &str) -> Result<WindowId, String> {
    let id = raw.trim();
    let parsed = match id.strip_prefix("0x").or_else(|| id.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None if !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()) => id.parse().ok(),
        None => None,
    };
    parsed.map(WindowId).ok_or_else(|| "expected a decimal or 0x hexadecimal window id".into())
}

fn parse_app_lens(raw: &str) -> Result<LensRequest, String> {
    let raw = raw.trim();
    if raw == "portal" {
        return Ok(LensRequest::Portal);
    }
    let window = raw.strip_prefix("window=").map(str::trim);
    let id = window.unwrap_or(raw);
    match (parse_window_id(id).ok(), window) {
        (Some(id), _) => Ok(LensRequest::Window(id)),
        (None, Some(_)) => Err("expected window=ID with a decimal or 0x hexadecimal window id".into()),
        (None, None) => parse_app(raw).map(LensRequest::App),
    }
}

pub(crate) fn parse_workspace_lens(raw: &str) -> Result<LensRequest, String> {
    let name = raw.trim();
    if name.is_empty() || name.contains(['\n', '\0']) {
        return Err("expected a single-line workspace name or number".into());
    }
    Ok(LensRequest::Workspace(name.to_owned()))
}

pub(crate) fn parse_title(raw: &str) -> Result<String, String> {
    if raw.trim().is_empty() { Err("expected a title pattern".into()) } else { Ok(raw.to_owned()) }
}

pub(crate) fn parse_rect(raw: &str) -> Result<NormalizedRect, String> {
    let expected = || "expected X,Y,W,H with fractions of the display from 0 to 1, such as 0.5,0,0.5,1".to_owned();
    let values: Vec<f64> =
        raw.split(',').map(|part| part.trim().parse::<f64>()).collect::<Result<_, _>>().map_err(|_| expected())?;
    let [x, y, width, height] = values[..] else { return Err(expected()) };
    NormalizedRect::new(x, y, width, height).map_err(|error| error.to_string())
}

pub(crate) fn parse_region(raw: &str) -> Result<(NormalizedRect, String), String> {
    let (rect, label) = raw.split_once(':').unwrap_or((raw, ""));
    Ok((parse_rect(rect)?, label.trim().to_owned()))
}

pub(crate) fn parse_hotkey(raw: &str) -> Result<Hotkey, String> {
    Hotkey::parse(raw.trim()).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use opendyv_platform::{InputGateConfig, PolicyOrigin, PolicyRefusal};

    use super::*;
    use crate::preferences::{Preferences, PrivacyError};
    use crate::{Cli, Commands, RunOptions};

    const FLAGS: [&str; 18] = [
        "--privacy-profile",
        "strict",
        "--deny-app",
        "org.example.Vault",
        "--deny-title",
        "*Statement*",
        "--mask-region",
        "0,0,0.25,0.25:Corner",
        "--geofence",
        "0, 0, 0.5, 1",
        "--deny-hotkeys",
        "ctrl+shift+q,super+e",
        "--deny-hotkeys",
        "alt+f4",
        "--confirm-on-app-switch",
        "--confirm-on-terminal-type",
        "--mask-unknown-windows",
        "--mask-self",
    ];

    fn privacy_of(argv: &[&str]) -> CliPrivacy {
        match Cli::try_parse_from(argv).unwrap().command {
            Commands::Run(args) | Commands::Gui(crate::GuiArgs { args, .. }) => RunOptions::from(args).privacy.cli,
            Commands::Mcp(args) => RunOptions::from(args).privacy.cli,
            Commands::Exec { privacy, .. } => privacy.cli_privacy(),
            Commands::Procedure(procedure) => procedure.privacy().unwrap().cli_privacy(),
            _ => unreachable!(),
        }
    }

    fn args(flags: &[&str]) -> PrivacyArgs {
        let Commands::Exec { privacy, .. } =
            Cli::try_parse_from(["opendyv", "exec"].iter().chain(flags).chain(&["click 1,1"])).unwrap().command
        else {
            unreachable!()
        };
        privacy
    }

    #[test]
    fn custom_secret_patterns_stay_local_and_only_add_to_the_profile() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        let marker = "synthetic-marker";
        std::fs::write(path, r#"[{"literal":"synthetic-marker"}]"#).unwrap();
        let cli = args(&["--secret-patterns-file", path]).cli_privacy();
        let mut prefs = Preferences::default();
        let policy = serde_json::from_str(r#"{"secret_patterns":[{"regex":"example[0-9]+"}]}"#).unwrap();
        prefs.profiles.insert(PrivacyProfile::Default, policy);
        let handle = prefs.policy_handle(&cli).unwrap();
        let state = handle.load();
        assert!(state.policy().shields.redact_secret_patterns);
        assert!(!state.persistent_policy().shields.redact_secret_patterns);
        assert!(!format!("{cli:?} {handle:?} {state:?}").contains(marker));
        assert_eq!(serde_json::to_value(&state.policy().secret_patterns).unwrap().as_array().unwrap().len(), 2);
        assert_eq!(&prefs.profile(&PrivacyProfile::Default).unwrap(), state.persistent_policy());
        assert!(
            handle.update(PolicyEdit::SetShield(Shield::RedactSecretPatterns, false), PolicyOrigin::Session).is_err()
        );
        std::fs::write(path, r#"[{"regex":"synthetic-marker(?=x)"}]"#).unwrap();
        let err = Cli::try_parse_from(["opendyv", "exec", "--secret-patterns-file", path, "click 1,1"]).unwrap_err();
        assert!(err.to_string().contains("patterns"));
        assert!(!format!("{err} {err:?}").contains(marker));
    }

    fn rules(edits: &[PolicyEdit]) -> Vec<(&str, RuleMode, &AppMatch)> {
        edits
            .iter()
            .filter_map(|edit| match edit {
                PolicyEdit::AddAppRule(rule) => Some((rule.id.as_str(), rule.mode, &rule.matcher)),
                _ => None,
            })
            .collect()
    }

    fn hotkey(chord: &str) -> Hotkey {
        Hotkey::parse(chord).unwrap()
    }

    #[test]
    fn the_flags_reach_the_policy_on_each_subcommand() {
        let subcommands: [&[&str]; 8] = [
            &["run"],
            &["gui"],
            &["mcp"],
            &["exec"],
            &["procedure", "teach"],
            &["procedure", "run"],
            &["procedure", "verify"],
            &["procedure", "validate"],
        ];
        let cli = privacy_of(&[&["opendyv", "run"][..], &FLAGS, &["go"]].concat());
        for subcommand in subcommands {
            let tail: &[&str] = match subcommand {
                ["exec"] => &["click 1,1"],
                ["procedure", "validate"] => {
                    &["draft.json", "--reviewed", "--example", "example.json", "--save-as", "verified.json"]
                }
                ["procedure", _] => &["procedure.json"],
                _ => &[],
            };
            let argv = [&["opendyv"][..], subcommand, &FLAGS, tail].concat();
            assert_eq!(privacy_of(&argv), cli, "{subcommand:?}");
        }

        let state = Preferences::default().policy_handle(&cli).unwrap().load();
        let policy = state.policy();
        assert_eq!(state.active_profile(), PrivacyProfile::Strict);
        let vault = |rule: &&AppRule| rule.id.starts_with("cli-deny-app-1-") && rule.mode == RuleMode::Deny;
        let vaults: Vec<_> = policy.app_rules.iter().filter(vault).map(|rule| rule.matcher.clone()).collect();
        assert_eq!(vaults, AppField::ALL.map(|field| field.matcher("org.example.Vault")));
        let title = policy.app_rules.iter().find(|rule| rule.id == "cli-deny-title-1").unwrap();
        assert_eq!(title.matcher.title_glob.as_deref(), Some("*Statement*"));
        assert!(policy.app_rules.iter().filter(|rule| rule.id.starts_with("cli-")).all(|rule| rule.label.is_empty()));
        let mask = policy.regions.iter().find(|region| region.id == "cli-mask-region-1").unwrap();
        assert_eq!((mask.kind, mask.label.as_str()), (RegionKind::Exclude, "Corner"));
        assert_eq!(mask.rect, NormalizedRect::new(0.0, 0.0, 0.25, 0.25).unwrap());
        let spotlight = policy.regions.iter().find(|region| region.id == "cli-spotlight").unwrap();
        assert_eq!(spotlight.kind, RegionKind::Spotlight);
        assert_eq!(spotlight.rect, NormalizedRect::new(0.0, 0.0, 0.5, 1.0).unwrap());
        for chord in ["ctrl+shift+q", "super+e", "alt+f4"] {
            assert!(policy.input_gates.denied_hotkeys.contains(&hotkey(chord)), "{chord}");
        }
        assert!(policy.input_gates.confirm_on_app_switch && policy.input_gates.confirm_on_terminal_type);
        assert!(policy.shields.mask_unknown_windows && policy.shields.mask_self);
        assert!(!state.locks().is_empty(), "the command line locks what it set");
        let edit = PolicyEdit::SetInputGate(InputGate::ConfirmOnAppSwitch, false);
        let handle = Preferences::default().policy_handle(&cli).unwrap();
        assert!(handle.update(edit, PolicyOrigin::Session).is_err(), "a session cannot undo a flag");
    }

    #[test]
    fn no_flags_leave_the_saved_preferences_alone() {
        for argv in [
            &["opendyv", "run", "go"][..],
            &["opendyv", "mcp"],
            &["opendyv", "exec", "click 1,1"],
            &["opendyv", "procedure", "teach", "procedure.json"],
            &["opendyv", "procedure", "run", "procedure.json"],
            &["opendyv", "procedure", "verify", "procedure.json"],
        ] {
            assert_eq!(privacy_of(argv), CliPrivacy::default(), "{argv:?}");
        }
        let state = Preferences::default().policy_handle(&CliPrivacy::default()).unwrap().load();
        assert_eq!(state.policy().input_gates, InputGateConfig::default());
        assert!(state.locks().is_empty());
    }

    #[test]
    fn a_field_names_one_identity_and_no_field_names_any() {
        let edits = args(&["--deny-app", "wm_class=Vault", "--deny-app", "vault"]).cli_privacy().restrictions;
        let ids: Vec<_> = rules(&edits).into_iter().map(|(id, ..)| id).collect();
        assert_eq!(
            ids,
            [
                "cli-deny-app-1-wm_class",
                "cli-deny-app-2-app_id",
                "cli-deny-app-2-wm_class",
                "cli-deny-app-2-executable",
                "cli-deny-app-2-bundle_id",
            ]
        );
        assert_eq!(rules(&edits)[0].2, &AppMatch { wm_class: Some("Vault".into()), ..AppMatch::default() });
        for bad in ["title=Vault", "app_id=", " "] {
            let error = Cli::try_parse_from(["opendyv", "run", "--deny-app", bad, "go"]).unwrap_err().to_string();
            assert!(error.contains("--deny-app"), "{bad:?}: {error}");
        }
    }

    #[test]
    fn allow_flags_turn_the_session_into_an_allowlist_after_their_rules() {
        let edits = args(&["--allow-app", "org.example.Editor", "--allow-title", "Notes*"]).cli_privacy().restrictions;
        assert!(matches!(edits.last(), Some(PolicyEdit::SetAppPolicyMode(AppPolicyMode::Allowlist))));
        assert_eq!(rules(&edits).iter().filter(|(_, mode, _)| *mode == RuleMode::Allow).count(), 5);
        let state = Preferences::default().policy_handle(&CliPrivacy { profile: None, restrictions: edits }).unwrap();
        assert_eq!(state.load().policy().app_policy_mode, AppPolicyMode::Allowlist);
    }

    #[test]
    fn an_allow_flag_cannot_widen_an_allowlist_profile() {
        let cli = args(&["--privacy-profile", "Single-App", "--allow-app", "org.example.Editor"]).cli_privacy();
        let error = Preferences::default().policy_handle(&cli).unwrap_err();
        let PrivacyError::Flag { flag, refusal } = &error else { panic!("{error}") };
        assert_eq!(flag, "--allow-app");
        assert_eq!(refusal, &PolicyRefusal::RestrictOnly(PolicyOrigin::Cli));
        assert!(error.to_string().starts_with("--allow-app: "), "{error}");
    }

    #[test]
    fn an_allow_flag_cannot_accept_windows_the_profile_hides_as_unknown() {
        let cli = args(&["--privacy-profile", "Strict", "--allow-app", "org.example.Editor"]).cli_privacy();
        let error = Preferences::default().policy_handle(&cli).unwrap_err();
        let PrivacyError::Flag { flag, .. } = &error else { panic!("{error}") };
        assert_eq!(flag, "--allow-app");
        let cli = args(&["--mask-unknown-windows", "--allow-app", "org.example.Editor"]).cli_privacy();
        let policy = Preferences::default().policy_handle(&cli).unwrap().load().policy().clone();
        assert!(policy.shields.mask_unknown_windows);
        assert_eq!(policy.app_policy_mode, AppPolicyMode::Allowlist);
    }

    #[test]
    fn profile_names_match_any_case_and_invalid_input_is_never_echoed() {
        for (raw, profile) in [("STRICT", PrivacyProfile::Strict), ("single-app", PrivacyProfile::SingleApp)] {
            assert_eq!(args(&["--privacy-profile", raw]).cli_privacy().profile, Some(profile));
        }
        let error = Cli::try_parse_from(["opendyv", "run", "--privacy-profile", "bad\nname", "go"]).unwrap_err();
        assert!(error.to_string().contains("--privacy-profile") && !error.to_string().contains("bad"), "{error}");
    }

    #[test]
    fn regions_take_four_fractions_and_an_optional_label() {
        assert_eq!(parse_region("0.5,0,0.5,1").unwrap(), (NormalizedRect::new(0.5, 0.0, 0.5, 1.0).unwrap(), "".into()));
        assert_eq!(parse_region("0,0,1,0.1: Top bar ").unwrap().1, "Top bar");
        for bad in ["0,0,1", "0,0,1,1,1", "a,0,1,1", "0.5,0,0.75,1", "0,0,0,1", ""] {
            assert!(parse_rect(bad).is_err(), "{bad:?}");
        }
        let error = Cli::try_parse_from(["opendyv", "gui", "--spotlight", "0,0,2,1"]).unwrap_err().to_string();
        assert!(error.contains("--spotlight"), "{error}");
    }

    #[test]
    fn each_refused_edit_names_the_flag_that_made_it() {
        let cli = args(&[
            "--deny-title",
            "*",
            "--allow-app",
            "x",
            "--mask-region",
            "0,0,1,1",
            "--spotlight",
            "0,0,1,1",
            "--deny-hotkeys",
            "super+l",
            "--confirm-on-password-field",
            "--mask-self",
            "--privacy-profile",
            "coding",
        ])
        .cli_privacy();
        let flags: Vec<String> = cli.restrictions.iter().map(flag_of).collect();
        assert_eq!(
            flags,
            [
                "--deny-title",
                "--mask-region",
                "--spotlight",
                "--deny-hotkeys",
                "--confirm-on-password-field",
                "--allow-app",
                "--allow-app",
                "--allow-app",
                "--allow-app",
                "--allow-app or --allow-title",
                "--mask-self",
            ]
        );
        let profile =
            PolicyEdit::SwitchProfile(PrivacyProfile::Coding, Box::new(PrivacyProfile::Coding.template().unwrap()));
        assert_eq!(flag_of(&profile), "--privacy-profile");
    }

    fn lens_of(argv: &[&str]) -> Result<Option<LensChoice>, String> {
        let cli = Cli::try_parse_from(argv).map_err(|error| error.to_string())?;
        Ok(match cli.command {
            Commands::Run(args) | Commands::Gui(crate::GuiArgs { args, .. }) => RunOptions::from(args).privacy.lens,
            Commands::Mcp(args) => RunOptions::from(args).privacy.lens,
            _ => unreachable!(),
        })
    }

    fn lens(request: LensRequest, children: bool) -> Option<LensChoice> {
        Some(LensChoice { request, children })
    }

    #[test]
    fn lens_flags_reach_the_session_on_run_gui_and_mcp() {
        let editor = AppMatcher { field: None, value: "org.example.Editor".into() };
        let wm_class = AppMatcher { field: Some(AppField::WmClass), value: "Editor".into() };
        let cases: [(&[&str], Option<LensChoice>); 8] = [
            (&[], None),
            (&["--app-lens", "org.example.Editor"], lens(LensRequest::App(editor), false)),
            (&["--app-lens", "wm_class=Editor", "--lens-children"], lens(LensRequest::App(wm_class), true)),
            (&["--app-lens", "4194307"], lens(LensRequest::Window(WindowId(4_194_307)), false)),
            (&["--app-lens", "0x400003"], lens(LensRequest::Window(WindowId(0x40_0003)), false)),
            (&["--app-lens", "window=12"], lens(LensRequest::Window(WindowId(12)), false)),
            (&["--app-lens", "portal"], lens(LensRequest::Portal, false)),
            (&["--workspace-lens", " mail "], lens(LensRequest::Workspace("mail".into()), false)),
        ];
        for subcommand in ["run", "gui", "mcp"] {
            for (flags, expected) in &cases {
                let argv = [&["opendyv", subcommand][..], flags].concat();
                assert_eq!(&lens_of(&argv).unwrap(), expected, "{argv:?}");
            }
        }
    }

    #[test]
    fn lens_flags_refuse_bad_targets_and_each_other() {
        let refused: [(&[&str], &str); 8] = [
            (&["--app-lens", "org.example.Editor", "--workspace-lens", "1"], "--workspace-lens"),
            (&["--app-lens", "title=Editor"], "--app-lens"),
            (&["--app-lens", "window=editor"], "window=ID"),
            (&["--app-lens", " "], "--app-lens"),
            (&["--workspace-lens", ""], "--workspace-lens"),
            (&["--lens-children"], "--lens-children"),
            (&["--app-lens", "portal", "--no-video"], "--no-video"),
            (&["--workspace-lens", "1", "--no-video"], "--no-video"),
        ];
        for (flags, named) in refused {
            let argv = [&["opendyv", "run"][..], flags].concat();
            let error = lens_of(&argv).unwrap_err();
            assert!(error.contains(named), "{flags:?}: {error}");
        }
        for flags in [&["--ghost", "--app-lens", "org.example.Editor"][..], &["--ghost", "--workspace-lens", "1"][..]] {
            let argv = [&["opendyv", "run"][..], flags].concat();
            assert!(lens_of(&argv).unwrap().is_some(), "{flags:?}");
        }
        let exec = Cli::try_parse_from(["opendyv", "exec", "--app-lens", "portal", "click 1,1"]).unwrap_err();
        assert!(exec.to_string().contains("--app-lens"), "exec streams no video to crop: {exec}");
    }

    fn reading(windows: Vec<opendyv_platform::WindowInfo>, shown: &[&str]) -> WindowSnapshot {
        let shown_workspaces = shown
            .iter()
            .map(|name| opendyv_platform::ShownWorkspace {
                name: (*name).into(),
                bounds: opendyv_platform::WindowRect::new(0, 0, 1280, 720),
            })
            .collect();
        let query = opendyv_platform::WindowQuery {
            taken_at: std::time::Instant::now(),
            capability: opendyv_platform::WindowTrackingCapability::Full,
            windows,
            shown_workspaces,
            focus_known: true,
            popups_known: true,
        };
        WindowSnapshot::new(1, query).unwrap()
    }

    fn window(id: u64, wm_class: &str, workspace: &str) -> opendyv_platform::WindowInfo {
        opendyv_platform::WindowInfo {
            id: WindowId(id),
            wm_class: Some(wm_class.into()),
            workspace: Some(workspace.into()),
            bounds: opendyv_platform::WindowRect::new(10 * id as i32, 0, 100, 100),
            z_index: id as u32,
            is_visible: true,
            ..Default::default()
        }
    }

    #[test]
    fn a_lens_names_the_windows_the_tracker_reads() {
        let snapshot = reading(vec![window(1, "Editor", "1"), window(2, "Mail", "mail")], &["1"]);
        let resolve = |flags: &[&str]| {
            let argv = [&["opendyv", "run"][..], flags].concat();
            lens_of(&argv).unwrap().unwrap().resolve(&snapshot)
        };
        let desktop = |target, children| Ok(SessionLens::Desktop(LensScope { target, children }));
        let wm_class = |value: &str| LensTarget::App(AppMatch { wm_class: Some(value.into()), ..AppMatch::default() });

        assert_eq!(resolve(&["--app-lens", "Editor"]), desktop(wm_class("Editor"), false));
        assert_eq!(resolve(&["--app-lens", "wm_class=Mail", "--lens-children"]), desktop(wm_class("Mail"), true));
        assert_eq!(resolve(&["--app-lens", "2"]), desktop(LensTarget::Window(WindowId(2)), false));
        assert_eq!(resolve(&["--workspace-lens", "1"]), desktop(LensTarget::Workspace("1".into()), false));
        assert_eq!(resolve(&["--workspace-lens", "mail"]), desktop(LensTarget::Workspace("mail".into()), false));
        assert_eq!(resolve(&["--app-lens", "portal"]), Ok(SessionLens::Portal));

        let refused: [(&[&str], &str); 5] = [
            (&["--app-lens", "app_id=Editor"], "no window of that app"),
            (&["--app-lens", "org.example.Vault"], "no window of that app"),
            (&["--app-lens", "3"], "no window 0x3 is open"),
            (&["--workspace-lens", "3"], "known: 1, mail"),
            (&["--app-lens", "portal", "--lens-children"], "--lens-children"),
        ];
        for (flags, why) in refused {
            let error = resolve(flags).unwrap_err();
            assert!(error.starts_with(flags[0]) && error.contains(why), "{flags:?}: {error}");
        }
    }
}
