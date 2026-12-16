use std::sync::{Arc, Mutex};

use anyhow::{Result, ensure};
use opendyv_protocol::{CloseReason, CommandKind, SafetyOutcome};

use super::{Action, Document, Gesture, Input, MAX_STEPS, Procedure, Status, Step, VERSION};
use crate::runner::{SessionEvent, SessionHooks};

#[derive(Debug)]
enum Recorded {
    Click,
    Text,
    Gesture(Gesture),
    Finish,
    TaskFinish,
}

impl Recorded {
    fn from_command(kind: &CommandKind, non_default_click: bool) -> Option<Self> {
        Some(match kind {
            CommandKind::Click if non_default_click => Self::Gesture(Gesture::Click),
            CommandKind::Click => Self::Click,
            CommandKind::Text => Self::Text,
            CommandKind::Move => Self::Gesture(Gesture::Move),
            CommandKind::Drag => Self::Gesture(Gesture::Drag),
            CommandKind::Scroll => Self::Gesture(Gesture::Scroll),
            CommandKind::Press => Self::Gesture(Gesture::Press),
            CommandKind::Hold => Self::Gesture(Gesture::Hold),
            CommandKind::Hotkey => Self::Gesture(Gesture::Hotkey),
            CommandKind::Release => Self::Gesture(Gesture::Release),
            CommandKind::Stop | CommandKind::Hangup => Self::Finish,
            CommandKind::TaskFinish => Self::TaskFinish,
            _ => return None,
        })
    }
}

#[derive(Debug, Default)]
pub struct SessionTrace(Arc<Mutex<Recording>>);

impl SessionTrace {
    pub fn attach(hooks: &mut SessionHooks) -> Self {
        let trace = Self::default();
        let recording = Arc::clone(&trace.0);
        let observe = Arc::clone(&hooks.observe);
        hooks.observe = Arc::new(move |event| {
            recording.lock().unwrap().observe(&event);
            observe(event);
        });
        trace
    }

    pub fn draft(&self) -> Result<Procedure> {
        self.0.lock().unwrap().draft()
    }
}

#[derive(Debug, Default)]
struct Recording {
    pending: Option<(u64, Recorded)>,
    actions: Vec<Recorded>,
    completed: bool,
    ended: bool,
    invalid: bool,
}

impl Recording {
    fn pending_task_finish(&self, seq: u64) -> bool {
        matches!(self.pending, Some((pending, Recorded::TaskFinish)) if pending == seq)
    }

    fn observe(&mut self, event: &SessionEvent) {
        if self.ended || self.invalid {
            return;
        }
        match event {
            SessionEvent::Action { seq, kind, non_default_click } => {
                self.invalid = self.pending.is_some();
                self.pending = Recorded::from_command(kind, *non_default_click).map(|action| (*seq, action));
            }
            SessionEvent::Result { seq, .. } if self.pending_task_finish(*seq) => {}
            SessionEvent::TaskFinished { seq } if self.pending_task_finish(*seq) => self.pending = None,
            SessionEvent::Result { seq, ok } => {
                if !ok {
                    self.invalid = true;
                } else if let Some((pending, action)) = self.pending.take() {
                    if pending != *seq {
                        self.invalid = true;
                    } else if matches!(action, Recorded::Finish) {
                        self.completed = true;
                    } else if self.actions.len() == MAX_STEPS {
                        self.invalid = true;
                    } else {
                        self.actions.push(action);
                    }
                }
            }
            SessionEvent::SessionClosed { reason } => match reason {
                Some(CloseReason::ServerClosed | CloseReason::ClientClosed) => self.completed = true,
                Some(CloseReason::ProtocolError | CloseReason::Expired) => self.invalid = true,
                None => {}
            },
            SessionEvent::Safety { outcome, .. } => self.invalid = *outcome != SafetyOutcome::Allowed,
            SessionEvent::Error(_) => self.invalid = true,
            SessionEvent::Ended { ok } => {
                self.ended = true;
                self.invalid = !ok;
            }
            _ => {}
        }
    }

    fn draft(&self) -> Result<Procedure> {
        ensure!(
            self.ended && self.completed && !self.invalid && self.pending.is_none() && !self.actions.is_empty(),
            "expected a complete successful session with desktop actions"
        );
        let mut inputs = Vec::new();
        let mut steps = Vec::new();
        for action in &self.actions {
            let action = match action {
                Recorded::Click => Action::Click {},
                Recorded::Text => {
                    let input = format!("value_{}", inputs.len() + 1);
                    inputs.push(Input { name: input.clone(), private: true });
                    Action::Type { input }
                }
                Recorded::Gesture(gesture) => Action::Unresolved { gesture: *gesture },
                Recorded::Finish | Recorded::TaskFinish => unreachable!(),
            };
            steps.push(Step { action, target: None, explanation: String::new(), expected: None });
        }
        Ok(Procedure(Document { version: VERSION, status: Status::Draft, inputs, steps, checks: Vec::new() }))
    }
}
