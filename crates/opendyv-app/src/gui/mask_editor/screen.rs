use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use opendyv_auth::sanitize_diagnostic_text;
use opendyv_platform::{
    AnnotationCapability, DisplayInfo, NormalizedRect, PrivacyPolicyHandle, RegionKind, ScreenSelector, Selection,
    ZoneBorder, list_displays_detailed, probe_screen_mask_tools,
};

pub(super) const GHOST: &str = "A ghost session runs on a desktop of its own, so there is no screen to draw on here.";
const CHECKING: &str = "Checking whether this desktop can draw on screen…";
/// How often the display is read again, so the tools follow a change to its size, place or scale.
const RECHECK: Duration = Duration::from_secs(10);

pub(super) type Found = Result<(DisplayInfo, AnnotationCapability), String>;

/// Whether this desktop can show the on-screen mask tools, for the display a session captures.
/// A check under way keeps the answer before it, so the tools stay up while it runs.
pub(super) enum Probe {
    None,
    Checking(Option<DisplayInfo>, mpsc::Receiver<Found>, Option<Found>),
    Known(Option<DisplayInfo>, Found, Instant),
}

const DISPLAY_GONE: &str = "the display this session captures is no longer connected";
const NO_DISPLAYS: &str = "cannot read this desktop's displays";

/// The display named `display` as it is now. A display that is gone, or a desktop whose displays
/// cannot be read, has no tools: they could open on another output.
fn current(display: &DisplayInfo) -> Result<DisplayInfo, String> {
    let found = list_displays_detailed().map_err(|_| NO_DISPLAYS.to_owned())?;
    found.displays.into_iter().find(|now| now.name == display.name).ok_or_else(|| DISPLAY_GONE.to_owned())
}

/// What the tools can do now.
enum Tools<'a> {
    Checking,
    Ready(&'a DisplayInfo),
    Off(String),
}

struct Border {
    handle: PrivacyPolicyHandle,
    display: DisplayInfo,
    _window: ZoneBorder,
}

/// Draws mask zones over the live desktop and outlines them there, for the user only.
pub(super) struct ScreenTools {
    pub(super) probe: Probe,
    selector: Option<ScreenSelector>,
    /// A selection that has ended and waits for the editor to take it.
    pub(super) selected: Option<Selection>,
    pub(super) outline: bool,
    border: Option<Border>,
    lost: Arc<Mutex<Option<&'static str>>>,
    pub(super) error: Option<String>,
}

impl Default for ScreenTools {
    fn default() -> Self {
        Self {
            probe: Probe::None,
            selector: None,
            selected: None,
            outline: false,
            border: None,
            lost: Arc::default(),
            error: None,
        }
    }
}

impl ScreenTools {
    /// Checks whether this desktop can show the tools on the display `session` captures, or the
    /// one a session would capture now, and reads that display again every ten seconds while the editor or the outline is open.
    pub(super) fn check(&mut self, ctx: &egui::Context, session: Option<DisplayInfo>, dry_run: bool) {
        let key = session.clone();
        let previous = match std::mem::replace(&mut self.probe, Probe::None) {
            Probe::Checking(checked, receive, previous) if checked == key => {
                self.probe = match receive.try_recv() {
                    Ok(found) => Probe::Known(key, found, Instant::now()),
                    Err(mpsc::TryRecvError::Empty) => Probe::Checking(key, receive, previous),
                    Err(mpsc::TryRecvError::Disconnected) => {
                        Probe::Known(key, Err("the check stopped".into()), Instant::now())
                    }
                };
                return;
            }
            Probe::Known(checked, found, at) if checked == key => {
                if at.elapsed() < RECHECK {
                    ctx.request_repaint_after(RECHECK.saturating_sub(at.elapsed()));
                    self.probe = Probe::Known(key, found, at);
                    return;
                }
                Some(found)
            }
            _ => None,
        };
        let (send, receive) = mpsc::channel();
        let ctx = ctx.clone();
        let spawned = thread::Builder::new().name("opendyv-mask-tools".into()).spawn(move || {
            let display = match session {
                Some(display) => current(&display),
                None => crate::runner::launch_display(dry_run, false)
                    .map(|(_, display)| display)
                    .map_err(|error| sanitize_diagnostic_text(&format!("{error:#}"))),
            };
            let found = display.map(|display| {
                let capability = probe_screen_mask_tools(Some(&display));
                (display, capability)
            });
            let _ = send.send(found);
            ctx.request_repaint();
        });
        self.probe = match spawned {
            Ok(_) => Probe::Checking(key, receive, previous),
            Err(error) => Probe::Known(key, Err(error.to_string()), Instant::now()),
        };
    }

    fn tools(&self, ghost: bool) -> Tools<'_> {
        if ghost {
            return Tools::Off(GHOST.into());
        }
        let found = match &self.probe {
            Probe::None | Probe::Checking(_, _, None) => return Tools::Checking,
            Probe::Checking(_, _, Some(found)) | Probe::Known(_, found, _) => found,
        };
        match found {
            Ok((display, AnnotationCapability::Available { .. })) => Tools::Ready(display),
            Ok((_, AnnotationCapability::Unavailable { reason } | AnnotationCapability::Unknown { reason })) => {
                Tools::Off(reason.clone())
            }
            Err(error) => Tools::Off(error.clone()),
        }
    }

    /// Shows the tools' controls, or why this desktop cannot have them, and returns the zone a
    /// selection drew once it ends.
    pub(super) fn ui(
        &mut self,
        ui: &mut egui::Ui,
        handle: &PrivacyPolicyHandle,
        kind: RegionKind,
        ghost: bool,
    ) -> Option<NormalizedRect> {
        if let Some(selector) = &mut self.selector
            && let Some(selection) = selector.poll()
        {
            self.selector = None;
            self.selected = Some(selection);
        }
        let drawn = match self.selected.take() {
            Some(Selection::Drawn(rect)) => Some(rect),
            Some(Selection::Failed(reason)) => {
                self.error = Some(format!("Cannot draw on screen: {reason}"));
                None
            }
            Some(Selection::Cancelled) | None => None,
        };
        match self.tools(ghost) {
            Tools::Checking => {
                ui.small(CHECKING);
            }
            Tools::Off(reason) => {
                ui.small(format!("Drawing on screen is off: {reason}"));
            }
            Tools::Ready(display) => {
                let display = display.clone();
                ui.horizontal_wrapped(|ui| {
                    let selecting = self.selector.is_some();
                    let text = if selecting { "Drawing on screen…" } else { "Draw on screen" };
                    if ui
                        .add_enabled(!selecting, egui::Button::new(text))
                        .on_hover_text(
                            "Drag a zone over your desktop. The stream is masked and input refused while you draw.",
                        )
                        .clicked()
                    {
                        self.start(ui.ctx(), &display, handle, kind);
                    }
                    ui.checkbox(&mut self.outline, "Outline zones on screen")
                        .on_hover_text("A thin border around each zone, for you only: the stream never shows it");
                });
            }
        }
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        drawn
    }

    fn start(&mut self, ctx: &egui::Context, display: &DisplayInfo, handle: &PrivacyPolicyHandle, kind: RegionKind) {
        self.error = None;
        let ctx = ctx.clone();
        match ScreenSelector::start(display, handle, kind, move || ctx.request_repaint()) {
            Ok(selector) => self.selector = Some(selector),
            Err(reason) => self.error = Some(format!("Cannot draw on screen: {reason}")),
        }
    }

    /// Ends a selection under way, which cancels it.
    pub(super) fn cancel(&mut self) {
        self.selector = None;
    }

    /// Keeps the border in step with the toggle and with `handle`, the policy the launcher edits
    /// now. A border that follows another policy is replaced, the new one opening before the old
    /// one closes.
    pub(super) fn keep_border(&mut self, handle: Option<&PrivacyPolicyHandle>, ghost: bool) {
        if let Some(reason) = self.lost.lock().unwrap_or_else(PoisonError::into_inner).take() {
            self.outline = false;
            self.border = None;
            self.error = Some(format!("The zone outline closed: {reason}"));
        }
        let wanted = match (self.outline, self.tools(ghost), handle) {
            (true, Tools::Ready(display), Some(handle)) => Some((display.clone(), handle)),
            _ => None,
        };
        let Some((display, handle)) = wanted else {
            self.border = None;
            return;
        };
        if self.border.as_ref().is_some_and(|border| border.handle.same(handle) && border.display == display) {
            return;
        }
        let lost = Arc::clone(&self.lost);
        let started = ZoneBorder::start(&display, handle, move |reason| {
            *lost.lock().unwrap_or_else(PoisonError::into_inner) = Some(reason);
        });
        match started {
            Ok(window) => {
                self.border = Some(Border { handle: handle.clone(), display, _window: window });
            }
            Err(reason) => {
                self.outline = false;
                self.border = None;
                self.error = Some(format!("Cannot outline zones on screen: {reason}"));
            }
        }
    }

    pub(super) fn wants_border(&self) -> bool {
        self.outline || self.border.is_some()
    }

    #[cfg(test)]
    pub(super) fn has_border(&self) -> bool {
        self.border.is_some()
    }
}
