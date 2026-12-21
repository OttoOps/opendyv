use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui;
use tokio::sync::oneshot;
use tokio::time::{Instant, timeout_at};

use crate::runner::{ConfirmHandler, ConfirmRequest, ConfirmResponse, ConfirmSource};

const TIMEOUT: Duration = Duration::from_secs(60);

struct Dialog {
    id: egui::Id,
    request: Arc<ConfirmRequest>,
    reply: oneshot::Sender<bool>,
}

#[derive(Clone, Default)]
pub(super) struct Confirmations(Arc<Mutex<Option<Dialog>>>);

struct Pending {
    dialogs: Confirmations,
    id: egui::Id,
    ctx: egui::Context,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.dialogs.take(self.id);
        self.ctx.request_repaint();
    }
}

impl Confirmations {
    pub fn handler(&self, ctx: egui::Context) -> ConfirmHandler {
        let dialogs = self.clone();
        Arc::new(move |request| {
            let dialogs = dialogs.clone();
            let ctx = ctx.clone();
            Box::pin(async move {
                let deadline = Instant::now() + TIMEOUT;
                let id = egui::Id::unique(uuid::Uuid::new_v4());
                let (reply, answer) = oneshot::channel();
                *dialogs.0.lock().unwrap() = Some(Dialog { id, request: Arc::new(request), reply });
                let pending = Pending { dialogs, id, ctx };
                pending.ctx.request_repaint();
                match timeout_at(deadline, answer).await {
                    Ok(Ok(true)) if Instant::now() < deadline => ConfirmResponse::Approved,
                    _ => ConfirmResponse::Denied { reason: "confirmation denied".into() },
                }
            })
        })
    }

    fn take(&self, id: egui::Id) -> Option<Dialog> {
        self.0.lock().unwrap().take_if(|dialog| dialog.id == id)
    }

    pub fn pending(&self) -> bool {
        self.0.lock().unwrap().is_some()
    }

    pub fn dismiss(&self) {
        self.0.lock().unwrap().take();
    }

    pub fn show(&self, ctx: &egui::Context) -> bool {
        let Some((id, request)) = self.0.lock().unwrap().as_ref().map(|d| (d.id, d.request.clone())) else {
            return false;
        };
        let mut stop = false;
        let mut answer = None;
        let modal = egui::Modal::new(egui::Id::unique("session_confirmation")).show(ctx, |ui| {
            ui.set_width(360.0);
            ui.heading(match request.source {
                ConfirmSource::Privacy => "Local privacy check",
                ConfirmSource::Skydive => "Skydive request",
            });
            ui.push_id(id, |ui| {
                egui::ScrollArea::vertical().max_height(140.0).show(ui, |ui| {
                    ui.add(egui::Label::new(&request.prompt).wrap());
                });
                ui.separator();
                ui.small(format!("Automatically denied after {} seconds.", TIMEOUT.as_secs()));
                ui.horizontal(|ui| {
                    if ui.button("Deny").clicked() {
                        answer = Some(false);
                    }
                    if ui.button("Approve").clicked() {
                        answer = Some(true);
                    }
                    stop = ui.button("STOP (Esc)").clicked();
                });
            });
        });
        if stop {
            return true;
        }
        if modal.should_close() {
            answer = Some(false);
        }
        if let Some(approve) = answer
            && let Some(dialog) = self.take(id)
        {
            let _ = dialog.reply.send(approve);
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::{
        SessionHooks,
        tests::{revocation, run_mock_stream},
    };
    use egui::{Event, FullOutput, Pos2};
    use opendyv_protocol::{CommandBody, CommandKind};
    use tokio::sync::{mpsc, watch};

    fn hooks(ctx: &egui::Context, dialogs: &Confirmations) -> SessionHooks {
        let publisher = super::super::Publisher { ctx: ctx.clone(), updates: watch::channel(Default::default()).0 };
        publisher.hooks(Arc::default(), mpsc::channel(1).1, dialogs)
    }

    fn frame(ctx: &egui::Context, dialogs: &Confirmations, events: Vec<Event>) -> FullOutput {
        let mut output = ctx.run_ui(
            egui::RawInput {
                events,
                screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, egui::vec2(500.0, 320.0))),
                ..Default::default()
            },
            |ui| {
                assert!(!dialogs.show(ui.ctx()));
            },
        );
        output.textures_delta.clear();
        output
    }

    fn position(output: &FullOutput, text: &str) -> Option<Pos2> {
        output.shapes.iter().find_map(|s| match &s.shape {
            egui::Shape::Text(label) if label.galley.text() == text => Some(label.visual_bounding_rect().center()),
            _ => None,
        })
    }

    fn pointer(pos: Pos2, pressed: bool) -> Vec<Event> {
        vec![
            Event::PointerMoved(pos),
            Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }

    #[tokio::test]
    async fn server_dialog_redacts_the_request_and_only_approval_runs_the_guarded_command() {
        for action in ["Approve", "Deny", "outside", "revoke", "disconnect"] {
            let ctx = egui::Context::default();
            let dialogs = Confirmations::default();
            let (tx, rx) = mpsc::channel(4);
            let mut ask = CommandBody::empty(CommandKind::Confirm);
            ask.title = Some("Allow synthetic-test-token\nacct-synthetic\x1b?".into());
            let batch = vec![ask, CommandBody::empty(CommandKind::Click)];
            let run = run_mock_stream(hooks(&ctx, &dialogs), std::future::pending(), batch, (tx.clone(), rx));
            let drive = async {
                while dialogs.0.lock().unwrap().is_none() {
                    tokio::task::yield_now().await;
                }
                frame(&ctx, &dialogs, vec![]);
                let out = frame(&ctx, &dialogs, vec![]);
                assert!(position(&out, "Skydive request").is_some());
                assert!(position(&out, "Allow <redacted>\\n<redacted>\\u{1b}?").is_some());
                match action {
                    "disconnect" => tx.send(revocation("close")).await.unwrap(),
                    "revoke" => tx.send(revocation("cancel")).await.unwrap(),
                    _ => {
                        let pos = if action == "outside" { Pos2::ZERO } else { position(&out, action).unwrap() };
                        frame(&ctx, &dialogs, pointer(pos, true));
                        frame(&ctx, &dialogs, pointer(pos, false));
                    }
                }
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(run, drive) })
                .await
                .unwrap_or_else(|_| panic!("hung on {action}"));
            assert_eq!(result.unwrap().contains(&CommandKind::Click), action == "Approve", "{action}");
            assert!(dialogs.0.lock().unwrap().is_none(), "{action}");
            assert!(position(&frame(&ctx, &dialogs, vec![]), "Approve").is_none());
        }
    }

    fn local_request() -> ConfirmRequest {
        ConfirmRequest {
            source: ConfirmSource::Privacy,
            command_id: "same".into(),
            prompt: "Allow the next action to type into a terminal?".into(),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn closing_the_launcher_denies_a_pending_question() {
        use clap::Parser;
        let crate::Commands::Gui(args) = crate::Cli::try_parse_from(["opendyv", "gui"]).unwrap().command else {
            unreachable!()
        };
        let mut session = super::super::Session::new(args.into());
        let ctx = egui::Context::default();
        session.submit(&ctx, None, std::future::pending()).unwrap();
        let dialogs = session.worker.as_ref().unwrap().confirmations.clone();
        let mut answer = hooks(&ctx, &dialogs).confirm.unwrap()(local_request());
        tokio::select! {
            biased;
            _ = &mut answer => panic!("answered before close"),
            _ = std::future::ready(()) => {}
        }
        assert!(dialogs.0.lock().unwrap().is_some());
        let mut input = egui::RawInput::default();
        input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().events.push(egui::ViewportEvent::Close);
        ctx.run_ui(input, |ui| session.poll(ui.ctx())).textures_delta.clear();
        assert!(dialogs.0.lock().unwrap().is_none());
        assert!(matches!(answer.await, ConfirmResponse::Denied { .. }));
    }

    #[tokio::test(start_paused = true)]
    async fn a_revoked_click_cannot_approve_a_new_request_and_timeout_needs_no_frames() {
        let ctx = egui::Context::default();
        let dialogs = Confirmations::default();
        let confirm = hooks(&ctx, &dialogs).confirm.unwrap();
        let first = tokio::spawn(confirm(local_request()));
        tokio::task::yield_now().await;
        frame(&ctx, &dialogs, vec![]);
        let out = frame(&ctx, &dialogs, vec![]);
        assert!(position(&out, "Local privacy check").is_some());
        let approve = position(&out, "Approve").unwrap();
        frame(&ctx, &dialogs, pointer(approve, true));
        first.abort();
        assert!(matches!(first.await, Err(e) if e.is_cancelled()));
        assert!(dialogs.0.lock().unwrap().is_none());

        let second = tokio::spawn(confirm(local_request()));
        tokio::task::yield_now().await;
        frame(&ctx, &dialogs, pointer(approve, false));
        tokio::time::advance(TIMEOUT - Duration::from_secs(1)).await;
        assert!(!second.is_finished());
        assert!(dialogs.0.lock().unwrap().is_some());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(matches!(second.await.unwrap(), ConfirmResponse::Denied { .. }));
        assert!(dialogs.0.lock().unwrap().is_none());
    }
}
