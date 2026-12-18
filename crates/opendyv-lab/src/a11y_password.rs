use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use dbus::Path;
use dbus::arg::Variant;
use dbus::blocking::Connection;
use dbus::channel::{MatchingReceiver, Sender};
use dbus::message::MatchRule;

const BUS: &str = "org.a11y.Bus";
const REGISTRY: &str = "org.a11y.atspi.Registry";
const ROOT: &str = "/org/a11y/atspi/accessible/root";
const APP_PATH: &str = "/app";
const PASSWORD_PATH: &str = "/app/password";

const ROLE_PASSWORD_TEXT: u32 = 40;
const ROLE_APPLICATION: u32 = 75;
const FOCUSED: u32 = 1 << 12;
const SHOWING: u32 = 1 << 25;
const VISIBLE: u32 = 1 << 30;

type Node = (String, Path<'static>);

#[derive(Debug, Clone, Copy)]
struct SharedState {
    origin: (i32, i32),
    rect: (i32, i32, i32, i32),
    focused: bool,
}

/// Minimal in-process AT-SPI2 D-Bus service exposing a single accessible `ROLE_PASSWORD_TEXT`
/// widget owned by the same PID as the `opendyv-lab` window.
///
/// Serves both screen-relative (`mode == 0`, X11) and window-relative (`mode == 1`, Wayland)
/// `org.a11y.atspi.Component.GetExtents` coordinates so `opendyv-platform`'s real AT-SPI2 client
/// exercises both X11 direct screen bounds and Wayland `SwayWindowTracker` `client_origin`
/// composition end to end.
pub struct A11yPasswordServer {
    state: Arc<Mutex<SharedState>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl A11yPasswordServer {
    pub fn start(rect: (i32, i32, u32, u32)) -> Result<Self> {
        let w = i32::try_from(rect.2).context("password rect width exceeds i32")?;
        let h = i32::try_from(rect.3).context("password rect height exceeds i32")?;
        ensure!(w > 0 && h > 0, "password rect width and height must be positive");

        let address = std::env::var("DBUS_SESSION_BUS_ADDRESS")
            .context("--a11y-password-rect requires DBUS_SESSION_BUS_ADDRESS")?;
        ensure!(
            address.starts_with("unix:") && !address.contains(';') && !address.contains('\0'),
            "unsupported DBUS_SESSION_BUS_ADDRESS for AT-SPI2 lab widget"
        );

        let conn = Connection::new_session().context("cannot connect to session D-Bus for AT-SPI2 password widget")?;
        for name in [BUS, REGISTRY] {
            let reply = conn
                .request_name(name, false, false, true)
                .with_context(|| format!("cannot claim {name} on session D-Bus"))?;
            ensure!(
                reply == dbus::blocking::stdintf::org_freedesktop_dbus::RequestNameReply::PrimaryOwner,
                "expected primary ownership of {name} on session D-Bus, got {reply:?}"
            );
        }
        let owner = conn.unique_name().to_string();

        let state = Arc::new(Mutex::new(SharedState { origin: (0, 0), rect: (rect.0, rect.1, w, h), focused: false }));
        let stop = Arc::new(AtomicBool::new(false));
        let state_ref = Arc::clone(&state);
        let stop_ref = Arc::clone(&stop);

        conn.start_receive(
            MatchRule::new_method_call(),
            Box::new(move |msg, conn| {
                let Some(path) = msg.path().map(|p| p.to_string()) else {
                    return true;
                };
                let Some(member) = msg.member().map(|m| m.to_string()) else {
                    return true;
                };
                let reply = msg.method_return();
                let response = match member.as_str() {
                    "Get" if path == "/org/a11y/bus" => reply.append1(Variant(true)),
                    "GetAddress" if path == "/org/a11y/bus" => reply.append1(address.clone()),
                    "GetChildren" => {
                        let children: Vec<Node> = match path.as_str() {
                            ROOT => vec![(owner.clone(), Path::new(APP_PATH).expect("valid path"))],
                            APP_PATH => vec![(owner.clone(), Path::new(PASSWORD_PATH).expect("valid path"))],
                            _ => Vec::new(),
                        };
                        reply.append1(children)
                    }
                    "GetState" => {
                        let focused = state_ref.lock().unwrap_or_else(|e| e.into_inner()).focused;
                        let bits = match path.as_str() {
                            APP_PATH => SHOWING | VISIBLE,
                            PASSWORD_PATH => SHOWING | VISIBLE | if focused { FOCUSED } else { 0 },
                            _ => 0,
                        };
                        reply.append1(vec![bits, 0u32])
                    }
                    "GetRole" => {
                        let role = match path.as_str() {
                            APP_PATH => ROLE_APPLICATION,
                            PASSWORD_PATH => ROLE_PASSWORD_TEXT,
                            _ => 0,
                        };
                        reply.append1(role)
                    }
                    "GetInterfaces" => reply.append1(Vec::<String>::new()),
                    "GetExtents" if path == PASSWORD_PATH => {
                        let mode = msg.read1::<u32>().unwrap_or(0);
                        let snapshot = *state_ref.lock().unwrap_or_else(|e| e.into_inner());
                        let (x, y) = if mode == 0 {
                            (
                                snapshot.origin.0.saturating_add(snapshot.rect.0),
                                snapshot.origin.1.saturating_add(snapshot.rect.1),
                            )
                        } else {
                            (snapshot.rect.0, snapshot.rect.1)
                        };
                        reply.append1((x, y, snapshot.rect.2, snapshot.rect.3))
                    }
                    _ => dbus::Message::error(
                        &msg,
                        &dbus::strings::ErrorName::from("org.freedesktop.DBus.Error.UnknownMethod"),
                        c"unsupported AT-SPI2 method",
                    ),
                };
                let _ = conn.send(response);
                true
            }),
        );

        let thread = thread::Builder::new()
            .name("lab-a11y-password".into())
            .spawn(move || {
                while !stop_ref.load(Ordering::Acquire) {
                    if conn.process(Duration::from_millis(5)).is_err() {
                        break;
                    }
                }
            })
            .context("cannot spawn AT-SPI2 password widget thread")?;

        Ok(Self { state, stop, thread: Some(thread) })
    }

    pub fn set_origin(&self, x: i32, y: i32) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).origin = (x, y);
    }

    pub fn set_focused(&self, focused: bool) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).focused = focused;
    }
}

impl Drop for A11yPasswordServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
