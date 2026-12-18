use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use opendyv_platform::{
    BlockReason, DesktopCommandExecutor, DisplayCoordinateSpace, DisplayInfo, ExecutorConfig, FOCUS_SETTLE,
    OverlayState, WindowRect, detect_display_server, detect_input_backend, list_displays_detailed, staleness_limit,
};
use opendyv_protocol::{CommandBody, CommandKind, CommandPoint};
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::{Instant, sleep, timeout};
use uuid::Uuid;

use super::evidence::{Finding, inspect};
use super::{Action, Bindings, Check, MAX_BYTES, Outcome, Procedure, Step, Target};
use crate::preferences::PrivacyOptions;
use crate::runner::SessionPrivacy;

const PROCEDURE_FPS: u32 = 4;
const STABLE_OBSERVE_PASSES: usize = 3;

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Control {
    role: String,
    name: String,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    #[serde(default)]
    focused: bool,
    #[serde(default)]
    owns_center: bool,
}

impl Control {
    fn rect_on(&self, display: &DisplayInfo) -> WindowRect {
        WindowRect::new(
            display.x.saturating_add(i32::try_from(self.x).unwrap_or(i32::MAX)),
            display.y.saturating_add(i32::try_from(self.y).unwrap_or(i32::MAX)),
            self.width,
            self.height,
        )
    }
}

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    scope: String,
    display: DisplayInfo,
    coordinate_space: DisplayCoordinateSpace,
    controls: Vec<Control>,
}

impl Snapshot {
    fn matches(&self, target: &Target) -> impl Iterator<Item = &Control> {
        self.controls.iter().filter(move |c| c.role == target.role && c.name == target.name)
    }

    fn unique(&self, target: &Target) -> Result<&Control> {
        let mut matches = self.matches(target);
        let Some(control) = matches.next() else { bail!("paused - target missing") };
        ensure!(matches.next().is_none(), "paused - ambiguous target");
        Ok(control)
    }

    fn highlight(&self, target: &Target, overlay: &OverlayState) -> Result<String> {
        overlay.clear();
        let control = self.unique(target)?;
        let mut rect = CommandBody::empty(CommandKind::Rect);
        let point = |x, y| CommandPoint {
            x: f64::from(x) / f64::from(self.display.width),
            y: f64::from(y) / f64::from(self.display.height),
        };
        rect.origin = Some(point(control.x, control.y));
        rect.to = Some(point(control.x + control.width, control.y + control.height));
        overlay.apply_command(&rect);
        Ok(format!(
            "Target at ({}, {}), {} x {} on {} x {}",
            control.x, control.y, control.width, control.height, self.display.width, self.display.height
        ))
    }

    fn command(&self, step: &Step, values: &Bindings) -> Result<CommandBody> {
        let c = self.unique(step.target.as_ref().unwrap())?;
        match &step.action {
            Action::Click {} => {
                ensure!(c.owns_center, "paused - observer could not confirm the control owns the click point");
                let mut click = CommandBody::empty(CommandKind::Click);
                let x = c.x + c.width / 2;
                let y = c.y + c.height / 2;
                ensure!(x > 1 || y > 1, "paused - ambiguous pixel coordinates");
                click.x = Some(f64::from(x));
                click.y = Some(f64::from(y));
                Ok(click)
            }
            Action::Type { input } => {
                ensure!(
                    c.focused && self.controls.iter().filter(|c| c.focused).count() == 1,
                    "paused - text target lacks unique focus"
                );
                let mut text = CommandBody::empty(CommandKind::Text);
                text.text = Some(values[input].clone());
                Ok(text)
            }
            Action::Unresolved { .. } => bail!("unresolved gesture"),
        }
    }
}

trait Observer {
    async fn snapshot(&mut self) -> Option<Snapshot>;
}

impl Observer for Option<u16> {
    async fn snapshot(&mut self) -> Option<Snapshot> {
        let port = (*self)?;
        timeout(Duration::from_secs(2), async {
            let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await.ok()?;
            let mut bytes = Vec::new();
            stream.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes).await.ok()?;
            if bytes.len() > MAX_BYTES {
                return None;
            }
            let state: Snapshot = serde_json::from_slice(&bytes).ok()?;
            (state.display.is_primary
                && !state.display.name.trim().is_empty()
                && state.display.scale_factor.is_finite()
                && state.display.scale_factor > 0.
                && state.display.width > 0
                && state.display.height > 0
                && state.controls.iter().all(|c| {
                    c.width > 0
                        && c.height > 0
                        && c.x.checked_add(c.width).is_some_and(|x| x <= state.display.width)
                        && c.y.checked_add(c.height).is_some_and(|y| y <= state.display.height)
                }))
            .then_some(state)
        })
        .await
        .ok()
        .flatten()
    }
}

trait Input {
    fn display(&self) -> (&DisplayInfo, DisplayCoordinateSpace);
    fn enforces_privacy(&self) -> bool {
        false
    }
    fn needs_windows(&self, _check_focus: bool) -> bool {
        false
    }
    fn windows_taken_at(&self) -> Option<std::time::Instant> {
        None
    }
    fn check_screen(&self) -> Result<(), BlockReason> {
        Ok(())
    }
    fn check_target(&self, _rect: WindowRect, _check_focus: bool) -> Result<(), BlockReason> {
        Ok(())
    }
    async fn wait_for_windows(&self, _after: std::time::Instant, _cancel: &watch::Receiver<bool>) -> bool {
        false
    }
    async fn validate_text(&self, _text: &str, _cancel: &watch::Receiver<bool>) -> Result<()> {
        Ok(())
    }
    async fn send(&self, command: CommandBody, cancel: &watch::Receiver<bool>) -> Result<()>;
    async fn shutdown(&self) -> Result<()>;
}

struct Desktop {
    display: DisplayInfo,
    space: DisplayCoordinateSpace,
    executor: DesktopCommandExecutor,
    privacy: SessionPrivacy,
}

impl Desktop {
    async fn open(overlay: Arc<OverlayState>, private_text: bool, privacy: PrivacyOptions) -> Result<Self> {
        let backend = detect_input_backend(detect_display_server());
        let discovery = list_displays_detailed()?;
        let display = discovery.primary_for_input_backend(backend)?;
        let space = discovery.coordinate_space;
        let bound = SessionPrivacy::bind_for_procedure(&privacy, privacy.tracker(), &display, PROCEDURE_FPS).await?;
        let config = ExecutorConfig {
            display: display.clone(),
            dry_run: false,
            force_backend: Some(backend),
            ghost: None,
            privacy: Some(bound.input(PROCEDURE_FPS)),
        };
        Ok(Self {
            display,
            space,
            executor: DesktopCommandExecutor::new_with_text_privacy(config, overlay, private_text)?,
            privacy: bound,
        })
    }
}

impl Input for Desktop {
    fn display(&self) -> (&DisplayInfo, DisplayCoordinateSpace) {
        (&self.display, self.space)
    }

    fn enforces_privacy(&self) -> bool {
        true
    }

    fn needs_windows(&self, check_focus: bool) -> bool {
        let now = std::time::Instant::now();
        if check_focus {
            self.privacy.provider().needs_windows_for_focus(&self.display, now)
        } else {
            self.privacy.provider().needs_windows(now)
        }
    }

    fn windows_taken_at(&self) -> Option<std::time::Instant> {
        self.privacy.provider().windows_taken_at()
    }

    fn check_screen(&self) -> Result<(), BlockReason> {
        self.privacy.provider().check_screen(&self.display, PROCEDURE_FPS)
    }

    fn check_target(&self, rect: WindowRect, check_focus: bool) -> Result<(), BlockReason> {
        self.privacy.provider().check_target(&self.display, rect, check_focus, PROCEDURE_FPS)
    }

    async fn wait_for_windows(&self, after: std::time::Instant, cancel: &watch::Receiver<bool>) -> bool {
        wait_for_provider_windows(&self.privacy, after, cancel).await
    }

    async fn validate_text(&self, text: &str, cancel: &watch::Receiver<bool>) -> Result<()> {
        if self.executor.validate_text_cancellable(text, Some(cancel)).await.is_err() {
            ensure!(!*cancel.borrow(), "procedure cancelled");
            bail!("desktop action failed");
        }
        Ok(())
    }

    async fn send(&self, command: CommandBody, cancel: &watch::Receiver<bool>) -> Result<()> {
        let result = self.executor.execute_cancellable("procedure", &command, Some(cancel)).await;
        if let Some(line) = crate::runner::refusal_line(&command.kind, &result, &self.executor.block_detail()) {
            eprintln!("{line}");
            bail!("{}", result.error.as_deref().unwrap_or("blocked_by_privacy_policy"));
        }
        ensure!(result.ok, "desktop action failed");
        Ok(())
    }

    async fn shutdown(&self) -> Result<()> {
        self.executor.shutdown().await?;
        Ok(())
    }
}

pub(crate) enum Mode {
    Verify,
    Teach,
    Validate { example: Bindings, example_session: Option<Uuid> },
    DryRun,
    Run,
}

pub(crate) struct Session {
    pub mode: Mode,
    pub procedure: Procedure,
    pub values: Bindings,
    pub ui_port: Option<u16>,
    pub scope: String,
    pub privacy: PrivacyOptions,
    pub overlay: Arc<OverlayState>,
    pub canvas: watch::Sender<(u32, u32)>,
    pub cancel: watch::Receiver<bool>,
}

fn describe(step: &Step, index: usize) -> String {
    let target = step.target.as_ref().unwrap();
    let action = match &step.action {
        Action::Click {} => "Click".to_owned(),
        Action::Type { input } => format!("Type input {input} into"),
        Action::Unresolved { .. } => unreachable!(),
    };
    format!("Step {}. {action} {:?} {:?} - {:?}", index + 1, target.role, target.name, step.explanation)
}

enum Baseline {
    None,
    Existing { len: u64, modified: std::time::SystemTime },
}

impl Baseline {
    fn capture(check: &Check, values: &Bindings) -> Result<Self> {
        let path = match check {
            Check::FileExists { input } | Check::CsvProjection { output: input, .. } => &values[input],
            Check::UiVisible { .. } => return Ok(Self::None),
        };
        match std::fs::metadata(path) {
            Ok(meta) if meta.is_file() => Ok(Self::Existing { len: meta.len(), modified: meta.modified()? }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::None),
            _ => bail!("cannot establish previous output state"),
        }
    }

    fn evaluate(&self, check: &Check, values: &Bindings, state: Option<&Snapshot>) -> Finding {
        if let Self::Existing { len, modified } = self {
            match Self::capture(check, values) {
                Ok(Self::Existing { len: now, modified: time }) if now != *len || time != *modified => {}
                _ => return Finding(Outcome::Unverifiable, "no fresh output observed"),
            }
        }
        if let Check::UiVisible { target } = check {
            return match state {
                None => Finding(Outcome::Unverifiable, "UI evidence unavailable"),
                Some(state) if state.matches(target).next().is_some() => Finding(Outcome::Passed, "control visible"),
                Some(_) => Finding(Outcome::Failed, "control absent"),
            };
        }
        inspect(check, values)
    }
}

impl Session {
    async fn observe(&self, observer: &mut impl Observer) -> Option<Snapshot> {
        observer.snapshot().await.filter(|state| state.scope == self.scope)
    }

    pub async fn start(&mut self, report: impl FnMut(String), consent: impl Future<Output = bool>) -> Result<()> {
        let mut observer = self.ui_port;
        self.execute(&mut observer, report, consent, Desktop::open).await
    }

    async fn execute<I: Input, F: Future<Output = Result<I>>>(
        &mut self,
        observer: &mut impl Observer,
        mut report: impl FnMut(String),
        consent: impl Future<Output = bool>,
        open: impl FnOnce(Arc<OverlayState>, bool, PrivacyOptions) -> F,
    ) -> Result<()> {
        SessionPrivacy::validate_procedure_options(&self.privacy)?;
        self.procedure.review()?;
        if self.ui_port.is_some() && !matches!(self.mode, Mode::DryRun) {
            ensure!(
                self.scope.split('/').count() >= 3 && self.scope.split('/').all(super::valid_text),
                "provide the trusted observer scope as application/window/ancestor"
            );
        }
        if matches!(self.mode, Mode::Verify) {
            ensure!(
                self.values.keys().all(|name| self.procedure.inputs().iter().any(|i| &i.name == name)),
                "unexpected input"
            );
        } else {
            self.procedure.validate_bindings(&self.values)?;
        }
        let mut private_text = false;
        if !matches!(self.mode, Mode::Verify) {
            for step in self.procedure.steps() {
                if let Action::Type { input } = &step.action {
                    ensure!(
                        !self.values[input].chars().any(char::is_control),
                        "text input contains a control character"
                    );
                    private_text |= self.procedure.inputs().iter().any(|i| i.name == *input && i.private);
                }
            }
            let checks =
                self.procedure.checks().iter().chain(self.procedure.steps().iter().filter_map(|s| s.expected.as_ref()));
            for check in checks {
                if let Check::CsvProjection { source, output, .. } = check {
                    let (source, output) = (&self.values[source], &self.values[output]);
                    ensure!(
                        source != output
                            && !(std::path::Path::new(source).is_file()
                                && std::path::Path::new(output).is_file()
                                && same_file::is_same_file(source, output)?),
                        "source and output must be independent files"
                    );
                }
            }
        }
        if let Mode::Validate { example, example_session } = &self.mode {
            if let Some(id) = example_session {
                ensure!(
                    !id.is_nil() && self.procedure.inputs().is_empty(),
                    "expected input-free procedure and original session ID"
                );
            } else {
                self.procedure.validate_fresh(example, &self.values)?;
            }
        }
        if matches!(self.mode, Mode::Teach | Mode::Validate { .. }) {
            ensure!(self.ui_port.is_some(), "teaching requires a trusted UI observer");
        }
        let mut cancel = self.cancel.clone();
        let mut desktop = None;
        let result = tokio::select! {
            biased;
            _ = cancel.wait_for(|stop| *stop) => Err(anyhow::anyhow!("procedure cancelled")),
            result = async {
                if matches!(self.mode, Mode::Run | Mode::DryRun) {
                    for (i, step) in self.procedure.steps().iter().enumerate() {
                        report(describe(step, i));
                    }
                    if matches!(self.mode, Mode::DryRun) {
                        report("Dry run complete. No desktop actions performed.".into());
                        return Ok(());
                    }
                    ensure!(self.ui_port.is_some(), "live control requires a trusted UI observer");
                    report(format!("Live control scope {:?}", self.scope));
                    ensure!(consent.await && !*self.cancel.borrow(), "live control denied");
                    let input = desktop.insert(open(self.overlay.clone(), private_text, self.privacy.clone()).await?);
                    // Wait for backend setup (including portal consent) before sampling the first target.
                    input.send(CommandBody::empty(CommandKind::Release), &self.cancel).await?;
                }
                self.follow(observer, &mut report, desktop.as_ref()).await
            } => result,
        };
        self.overlay.clear();
        self.overlay.set_status_label(None);
        if let Some(input) = desktop {
            input.shutdown().await?;
        }
        result
    }

    async fn follow(
        &mut self,
        observer: &mut impl Observer,
        report: &mut impl FnMut(String),
        input: Option<&impl Input>,
    ) -> Result<()> {
        let mut outcomes = Vec::new();
        let mut observed_privacy: Option<(DisplayInfo, SessionPrivacy)> = None;
        let mut last_input: Option<std::time::Instant> = None;
        let verifying = matches!(self.mode, Mode::Verify);
        let baselines = self
            .procedure
            .checks()
            .iter()
            .map(|check| if verifying { Ok(Baseline::None) } else { Baseline::capture(check, &self.values) })
            .collect::<Result<Vec<_>>>()?;
        if !verifying {
            for (index, step) in self.procedure.steps().iter().enumerate() {
                let expected = step.expected.as_ref().unwrap();
                let baseline = Baseline::capture(expected, &self.values)?;
                let target = step.target.as_ref().unwrap();
                let check_focus = input.is_some() && matches!(step.action, Action::Type { .. });
                if check_focus && let (Some(input), Some(sent_at)) = (input, last_input) {
                    input.wait_for_windows(sent_at + FOCUS_SETTLE, &self.cancel).await;
                    ensure!(!*self.cancel.borrow(), "procedure cancelled");
                }
                let require_fresh = input.is_none() || matches!(expected, Check::UiVisible { .. });
                let Some(mut initial) = (match self
                    .observe_with_fresh_windows(
                        observer,
                        &mut observed_privacy,
                        input,
                        last_input.map(|sent| sent + FOCUS_SETTLE),
                        require_fresh,
                        false,
                    )
                    .await?
                {
                    Ok(snapshot) => snapshot,
                    Err(reason) => bail!("{reason}"),
                }) else {
                    bail!("paused - UI unavailable or scope changed")
                };
                let observed_at = std::time::Instant::now();
                if let Err(reason) = check_screen_privacy(observed_privacy.as_ref(), input) {
                    bail!("{reason}");
                }
                let mut target_rect = initial.unique(target)?.rect_on(&initial.display);
                let mut target_check = check_target_privacy(observed_privacy.as_ref(), input, target_rect, check_focus);
                if check_focus
                    && matches!(target_check, Err(BlockReason::WindowTrackingUnavailable))
                    && let Some(input) = input
                    && input.wait_for_windows(observed_at + FOCUS_SETTLE, &self.cancel).await
                {
                    ensure!(!*self.cancel.borrow(), "procedure cancelled");
                    let Some(refreshed) = self.observe(observer).await else {
                        bail!("paused - UI unavailable or scope changed")
                    };
                    check_snapshot_display(&self.privacy, &mut observed_privacy, Some(input), &refreshed).await?;
                    if let Err(reason) = input.check_screen() {
                        bail!("{reason}");
                    }
                    for focused in refreshed.controls.iter().filter(|c| c.focused) {
                        if let Err(reason) = input.check_target(focused.rect_on(&refreshed.display), true) {
                            bail!("{reason}");
                        }
                    }
                    target_rect = refreshed.unique(target)?.rect_on(&refreshed.display);
                    target_check = check_target_privacy(observed_privacy.as_ref(), Some(input), target_rect, true);
                    initial = refreshed;
                }
                if let Err(reason) = target_check {
                    bail!("{reason}");
                }
                if check_focus {
                    for focused in initial.controls.iter().filter(|c| c.focused) {
                        if let Err(reason) = check_target_privacy(
                            observed_privacy.as_ref(),
                            input,
                            focused.rect_on(&initial.display),
                            true,
                        ) {
                            bail!("{reason}");
                        }
                    }
                }
                if let Check::UiVisible { target: post } = expected {
                    if let Err(reason) = check_visible_privacy(observed_privacy.as_ref(), input, &initial, post) {
                        bail!("{reason}");
                    }
                    ensure!(
                        initial.matches(post).next().is_none(),
                        "paused - step {} expected state is already visible, restore the initial state",
                        index + 1
                    );
                }
                let mut highlight = None;
                if let Some(input) = input {
                    let command = initial.command(step, &self.values)?;
                    ensure!(!*self.cancel.borrow(), "procedure cancelled");
                    if command.kind == CommandKind::Text && input.enforces_privacy() {
                        let text = command.text.as_deref().unwrap_or("");
                        input.validate_text(text, &self.cancel).await?;
                        for ch in text.chars() {
                            let Some(state) = (match self
                                .observe_with_fresh_windows(
                                    observer,
                                    &mut observed_privacy,
                                    Some(input),
                                    last_input.map(|sent| sent + FOCUS_SETTLE),
                                    true,
                                    true,
                                )
                                .await?
                            {
                                Ok(snapshot) => snapshot,
                                Err(reason) => bail!("{reason}"),
                            }) else {
                                bail!("paused - UI unavailable or scope changed")
                            };
                            if let Err(reason) = input.check_screen() {
                                bail!("{reason}");
                            }
                            for focused in state.controls.iter().filter(|c| c.focused) {
                                if let Err(reason) = input.check_target(focused.rect_on(&state.display), true) {
                                    bail!("{reason}");
                                }
                            }
                            let current = state.unique(target)?;
                            ensure!(
                                current.focused && state.controls.iter().filter(|c| c.focused).count() == 1,
                                "paused - text target lacks unique focus"
                            );
                            target_rect = current.rect_on(&state.display);
                            if let Err(reason) = input.check_target(target_rect, true) {
                                bail!("{reason}");
                            }
                            ensure!(!*self.cancel.borrow(), "procedure cancelled");
                            let mut piece = CommandBody::empty(CommandKind::Text);
                            piece.text = Some(ch.to_string());
                            input.send(piece, &self.cancel).await?;
                            last_input = Some(std::time::Instant::now());
                        }
                    } else {
                        input.send(command, &self.cancel).await?;
                        last_input = Some(std::time::Instant::now());
                    }
                } else {
                    let label = describe(step, index);
                    self.overlay.clear();
                    self.canvas.send_replace((initial.display.width, initial.display.height));
                    self.overlay.set_status_label(Some(label.clone()));
                    report(label);
                    let position = initial.highlight(target, &self.overlay)?;
                    report(position.clone());
                    highlight = Some(position);
                }
                let started = Instant::now();
                let mut waiting = None;
                loop {
                    let state = if input.is_none() || matches!(expected, Check::UiVisible { .. }) {
                        match self
                            .observe_with_fresh_windows(
                                observer,
                                &mut observed_privacy,
                                input,
                                last_input.map(|sent| sent + FOCUS_SETTLE),
                                true,
                                false,
                            )
                            .await?
                        {
                            Ok(snapshot) => snapshot,
                            Err(reason) => bail!("{reason}"),
                        }
                    } else {
                        None
                    };
                    if state.is_some()
                        && let Err(reason) = check_screen_privacy(observed_privacy.as_ref(), input)
                    {
                        bail!("{reason}");
                    }
                    if input.is_none() {
                        let Some(state) = &state else { bail!("paused - UI observer unavailable") };
                        if let Ok(control) = state.unique(target)
                            && let Err(reason) = check_target_privacy(
                                observed_privacy.as_ref(),
                                input,
                                control.rect_on(&state.display),
                                false,
                            )
                        {
                            bail!("{reason}");
                        }
                        self.canvas.send_replace((state.display.width, state.display.height));
                        let position = state.highlight(target, &self.overlay).ok();
                        if highlight != position {
                            if let Some(text) = &position {
                                report(text.clone());
                            }
                            highlight = position;
                        }
                    }
                    if let (Check::UiVisible { target: post }, Some(state)) = (expected, state.as_ref())
                        && let Err(reason) = check_visible_privacy(observed_privacy.as_ref(), input, state, post)
                    {
                        bail!("{reason}");
                    }
                    let result = baseline.evaluate(expected, &self.values, state.as_ref());
                    if result.0 == Outcome::Passed {
                        report(format!("Step {} {result}", index + 1));
                        outcomes.push(result.0);
                        break;
                    }
                    if input.is_none() && waiting != Some(result.0) {
                        report(format!("Waiting for step {} - {}", index + 1, result.1));
                        waiting = Some(result.0);
                    }
                    if input.is_some() && started.elapsed() >= Duration::from_secs(10) {
                        bail!("paused - step {} {result}", index + 1);
                    }
                    sleep(Duration::from_millis(150)).await;
                }
            }
        }
        for (index, assertion) in self.procedure.checks().iter().enumerate() {
            ensure!(!*self.cancel.borrow(), "procedure cancelled");
            let state = if matches!(assertion, Check::UiVisible { .. }) {
                match self
                    .observe_with_fresh_windows(
                        observer,
                        &mut observed_privacy,
                        input,
                        last_input.map(|sent| sent + FOCUS_SETTLE),
                        true,
                        false,
                    )
                    .await?
                {
                    Ok(snapshot) => snapshot,
                    Err(reason) => {
                        if verifying {
                            report(format!("Check {} unverifiable - {reason}", index + 1));
                            outcomes.push(Outcome::Unverifiable);
                            continue;
                        }
                        bail!("{reason}");
                    }
                }
            } else {
                None
            };
            if let (Check::UiVisible { target }, Some(state)) = (assertion, state.as_ref())
                && let Err(reason) = check_screen_privacy(observed_privacy.as_ref(), input)
                    .and_then(|()| check_visible_privacy(observed_privacy.as_ref(), input, state, target))
            {
                if verifying {
                    report(format!("Check {} unverifiable - {reason}", index + 1));
                    outcomes.push(Outcome::Unverifiable);
                    continue;
                }
                bail!("{reason}");
            }
            let result = baselines[index].evaluate(assertion, &self.values, state.as_ref());
            report(format!("Check {} {result}", index + 1));
            outcomes.push(result.0);
        }
        if let Mode::Validate { example, example_session } = &self.mode {
            let mut results = outcomes.into_iter();
            let review = self.procedure.review()?;
            if let Some(session) = example_session {
                review.validate_in_session(*session, Uuid::new_v4(), |_, _| results.next().unwrap())?;
            } else {
                review.validate(example, &self.values, |_, _| results.next().unwrap())?;
            }
        } else {
            ensure!(outcomes.iter().all(|r| *r == Outcome::Passed), "verification incomplete or failed");
        }
        Ok(())
    }

    async fn observe_with_fresh_windows(
        &self,
        observer: &mut impl Observer,
        observed_privacy: &mut Option<(DisplayInfo, SessionPrivacy)>,
        input: Option<&impl Input>,
        min_after: Option<std::time::Instant>,
        require_fresh_windows: bool,
        check_focus: bool,
    ) -> Result<std::result::Result<Option<Snapshot>, BlockReason>> {
        let Some(mut state) = self.observe(observer).await else {
            return Ok(Ok(None));
        };
        check_snapshot_display(&self.privacy, observed_privacy, input, &state).await?;
        if !require_fresh_windows {
            return Ok(Ok(Some(state)));
        }
        for _ in 0..STABLE_OBSERVE_PASSES {
            let observed_at = std::time::Instant::now();
            let after = min_after.map_or(observed_at, |min| observed_at.max(min));
            match ensure_windows_fresh(observed_privacy.as_ref(), input, after, &self.cancel, check_focus).await? {
                Ok(false) => return Ok(Ok(Some(state))),
                Ok(true) => {
                    let Some(refreshed) = self.observe(observer).await else {
                        return Ok(Ok(None));
                    };
                    check_snapshot_display(&self.privacy, observed_privacy, input, &refreshed).await?;
                    if refreshed == state {
                        return Ok(Ok(Some(refreshed)));
                    }
                    state = refreshed;
                }
                Err(reason) => return Ok(Err(reason)),
            }
        }
        Ok(Err(BlockReason::WindowTrackingUnavailable))
    }
}

async fn check_snapshot_display(
    options: &PrivacyOptions,
    observed: &mut Option<(DisplayInfo, SessionPrivacy)>,
    input: Option<&impl Input>,
    snapshot: &Snapshot,
) -> Result<()> {
    if let Some(input) = input {
        ensure!(input.display() == (&snapshot.display, snapshot.coordinate_space), "paused - display changed");
        return Ok(());
    }
    let bound_display = match observed {
        Some((display, _)) => display,
        None => {
            let bound =
                SessionPrivacy::bind_for_procedure(options, options.tracker(), &snapshot.display, PROCEDURE_FPS)
                    .await?;
            &observed.insert((snapshot.display.clone(), bound)).0
        }
    };
    ensure!(*bound_display == snapshot.display, "paused - display changed");
    Ok(())
}

async fn wait_for_provider_windows(
    privacy: &SessionPrivacy,
    after: std::time::Instant,
    cancel: &watch::Receiver<bool>,
) -> bool {
    let provider = privacy.provider();
    let deadline = after + staleness_limit(PROCEDURE_FPS);
    let mut cancel = cancel.clone();
    let mut waited = false;
    let mut woke_at: Option<std::time::Instant> = None;
    while let Some(taken) = provider.windows_taken_at()
        && taken < after
        && std::time::Instant::now() < deadline
        && !*cancel.borrow()
    {
        waited = true;
        let now = std::time::Instant::now();
        let step = if now < after {
            (after - now).min(Duration::from_millis(15))
        } else {
            if woke_at != Some(taken) {
                privacy.wake_windows();
                woke_at = Some(taken);
            }
            Duration::from_millis(15)
        };
        tokio::select! {
            biased;
            _ = cancel.wait_for(|stop| *stop) => break,
            _ = sleep(step) => {}
        }
    }
    waited
}

async fn ensure_windows_fresh(
    observed: Option<&(DisplayInfo, SessionPrivacy)>,
    input: Option<&impl Input>,
    after: std::time::Instant,
    cancel: &watch::Receiver<bool>,
    check_focus: bool,
) -> Result<std::result::Result<bool, BlockReason>> {
    let needs_windows = match (input, observed) {
        (Some(input), _) => input.needs_windows(check_focus),
        (None, Some((display, privacy))) => {
            let now = std::time::Instant::now();
            if check_focus {
                privacy.provider().needs_windows_for_focus(display, now)
            } else {
                privacy.provider().needs_windows(now)
            }
        }
        (None, None) => false,
    };
    if !needs_windows {
        return Ok(Ok(false));
    }
    let (waited, taken) = match (input, observed) {
        (Some(input), _) => {
            let waited = input.wait_for_windows(after, cancel).await;
            (waited, input.windows_taken_at())
        }
        (None, Some((_, privacy))) => {
            let waited = wait_for_provider_windows(privacy, after, cancel).await;
            (waited, privacy.provider().windows_taken_at())
        }
        (None, None) => (false, None),
    };
    ensure!(!*cancel.borrow(), "procedure cancelled");
    if taken.is_some_and(|t| t >= after) { Ok(Ok(waited)) } else { Ok(Err(BlockReason::WindowTrackingUnavailable)) }
}

fn check_screen_privacy(
    observed: Option<&(DisplayInfo, SessionPrivacy)>,
    input: Option<&impl Input>,
) -> Result<(), BlockReason> {
    if let Some(input) = input {
        return input.check_screen();
    }
    if let Some((display, privacy)) = observed {
        return privacy.provider().check_screen(display, PROCEDURE_FPS);
    }
    Ok(())
}

fn check_target_privacy(
    observed: Option<&(DisplayInfo, SessionPrivacy)>,
    input: Option<&impl Input>,
    rect: WindowRect,
    check_focus: bool,
) -> Result<(), BlockReason> {
    if let Some(input) = input {
        return input.check_target(rect, check_focus);
    }
    if let Some((display, privacy)) = observed {
        return privacy.provider().check_target(display, rect, check_focus, PROCEDURE_FPS);
    }
    Ok(())
}

fn check_visible_privacy(
    observed: Option<&(DisplayInfo, SessionPrivacy)>,
    input: Option<&impl Input>,
    snapshot: &Snapshot,
    target: &Target,
) -> Result<(), BlockReason> {
    for control in snapshot.matches(target) {
        check_target_privacy(observed, input, control.rect_on(&snapshot.display), false)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
