use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use opendyv_platform::{
    DesktopCommandExecutor, DisplayCoordinateSpace, DisplayInfo, ExecutorConfig, OverlayState, detect_display_server,
    detect_input_backend, list_displays_detailed,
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

#[derive(Deserialize)]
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

#[derive(Deserialize)]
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
    async fn send(&self, command: CommandBody, cancel: &watch::Receiver<bool>) -> Result<()>;
    async fn shutdown(&self) -> Result<()>;
}

struct Desktop {
    display: DisplayInfo,
    space: DisplayCoordinateSpace,
    executor: DesktopCommandExecutor,
}

impl Desktop {
    fn open(overlay: Arc<OverlayState>, private_text: bool) -> Result<Self> {
        let backend = detect_input_backend(detect_display_server());
        let discovery = list_displays_detailed()?;
        let display = discovery.primary_for_input_backend(backend)?;
        let space = discovery.coordinate_space;
        let config = ExecutorConfig {
            display: display.clone(),
            dry_run: false,
            force_backend: Some(backend),
            ghost: None,
            privacy: None,
        };
        Ok(Self {
            display,
            space,
            executor: DesktopCommandExecutor::new_with_text_privacy(config, overlay, private_text)?,
        })
    }
}

impl Input for Desktop {
    fn display(&self) -> (&DisplayInfo, DisplayCoordinateSpace) {
        (&self.display, self.space)
    }

    async fn send(&self, command: CommandBody, cancel: &watch::Receiver<bool>) -> Result<()> {
        let result = self.executor.execute_cancellable("procedure", &command, Some(cancel)).await;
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

    async fn execute<I: Input>(
        &mut self,
        observer: &mut impl Observer,
        mut report: impl FnMut(String),
        consent: impl Future<Output = bool>,
        open: impl FnOnce(Arc<OverlayState>, bool) -> Result<I>,
    ) -> Result<()> {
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
                    let input = desktop.insert(open(self.overlay.clone(), private_text)?);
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
                let Some(initial) = self.observe(observer).await else {
                    bail!("paused - UI unavailable or scope changed")
                };
                if let Check::UiVisible { target: post } = expected {
                    initial.unique(target)?;
                    ensure!(
                        initial.matches(post).next().is_none(),
                        "paused - step {} expected state is already visible, restore the initial state",
                        index + 1
                    );
                }
                let mut highlight = None;
                if let Some(input) = input {
                    ensure!(
                        input.display() == (&initial.display, initial.coordinate_space),
                        "paused - display changed"
                    );
                    let command = initial.command(step, &self.values)?;
                    ensure!(!*self.cancel.borrow(), "procedure cancelled");
                    input.send(command, &self.cancel).await?;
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
                        self.observe(observer).await
                    } else {
                        None
                    };
                    if input.is_none() {
                        let Some(state) = &state else { bail!("paused - UI observer unavailable") };
                        self.canvas.send_replace((state.display.width, state.display.height));
                        let position = state.highlight(target, &self.overlay).ok();
                        if highlight != position {
                            if let Some(text) = &position {
                                report(text.clone());
                            }
                            highlight = position;
                        }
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
            let state = if matches!(assertion, Check::UiVisible { .. }) { self.observe(observer).await } else { None };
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
}

#[cfg(test)]
mod tests;
