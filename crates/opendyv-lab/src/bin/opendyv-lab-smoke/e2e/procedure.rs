use std::fs::File;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};

use opendyv_lab::record::Event;
use opendyv_platform::ghost::bridge::{EisBridge, InputWorker};

use super::*;
use crate::input_verify::ProbeSession;
use crate::{expect, wayland, x11};

const SCOPE: &str = "orders/main/table";
const HEADER: &str = "order_id,quantity,status,notes\n";
const EXAMPLE: &str = "sample42,7,open,secretmemo\nsample50,3,closed,archive\n";
const FRESH: &str = "r38,41,open,pickup\nr52,9,closed,fragile\nr14,2,open,private\n";
const EXPECTED: &str = "order_id,quantity\nr38,41\nr14,2\n";
const X11_OPEN: &str = "trying to establish a x11";
const LOG: &[(&str, &str)] = &[("RUST_LOG", "enigo=debug")];

struct Lab<'a> {
    sup: &'a mut Supervisor,
    ctx: &'a Context<'a>,
    data: PathBuf,
    wayland: Option<(InputWorker, EisBridge, EisBridge)>,
    log: LogTail,
    marker: PathBuf,
    port: String,
}

pub fn exercise(
    sup: &mut Supervisor,
    ctx: &Context,
    display: DisplayServer,
    saved: &mut Option<Vec<u8>>,
) -> Result<()> {
    let _relay;
    let wayland = if display == DisplayServer::Wayland {
        let (runtime, input, relay) = wayland::start(sup, ctx)?;
        _relay = relay;
        let app = input.start_bridge(runtime.join("app.sock"))?;
        let learner = input.start_bridge(runtime.join("learner.sock"))?;
        sup.set_env("LIBEI_SOCKET", "app.sock");
        Some((input, app, learner))
    } else {
        x11::start(sup, ctx)?;
        None
    };
    let data = sup.dir().join("data");
    fs::create_dir(&data)?;
    let marker = Path::new(sup.env("XDG_RUNTIME_DIR").unwrap()).join("orders.sock");
    let log = LogTail::new(&sup.dir().join("orders.jsonl"));
    let mut lab = Lab { sup, ctx, data, wayland, log, marker, port: String::new() };
    if let Some(bytes) = saved.take() {
        fs::write(lab.data.join("procedure.json"), &bytes)?;
        lab.import(&bytes)
    } else {
        *saved = Some(lab.author()?);
        Ok(())
    }
}

fn path(file: &Path) -> Result<&str> {
    file.to_str().context("non-UTF8 lab path")
}

fn terminal_until(sup: &mut Supervisor, terminal: &mut File, wait: Duration, needle: &str) -> Result<String> {
    let mut text = String::new();
    sup.wait_for(wait, needle, |_, _| {
        let mut buf = [0; 4096];
        match terminal.read(&mut buf) {
            Ok(n) => text.push_str(&String::from_utf8_lossy(&buf[..n])),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
            Err(e) => return Err(e.into()),
        }
        Ok(text.contains(needle).then(|| text.clone()))
    })
}

impl Lab<'_> {
    fn start(&mut self, rows: &str, x: u32, duplicate: bool) -> Result<i32> {
        let source = self.data.join("orders.csv");
        fs::write(&source, format!("{HEADER}{rows}"))?;
        let log = self.sup.dir().join(if duplicate { "duplicate.jsonl" } else { "orders.jsonl" });
        let ports = log.with_extension("port");
        self.log = LogTail::new(&log);
        self.marker.set_file_name(if duplicate { "duplicate.sock" } else { "orders.sock" });
        let xarg = x.to_string();
        let mut args = vec![
            "--orders",
            path(&source)?,
            "--export-x",
            &xarg,
            "--observer-port-file",
            path(&ports)?,
            "--barrier-sock",
            path(&self.marker)?,
            "--log",
            path(&log)?,
        ];
        if duplicate {
            args.push("--duplicate-export");
        }
        let pid = self.sup.start(if duplicate { "duplicate" } else { "orders" }, self.ctx.lab_bin, args)?;
        expect::presented(self.sup, &mut self.log, self.ctx.timeout, (WIDTH, HEIGHT))?;
        self.port = fs::read_to_string(ports)?.trim().to_owned();
        self.sup.wait_for(self.ctx.timeout, "owned export controls", |_, _| {
            let socket = TcpStream::connect(("127.0.0.1", self.port.parse::<u16>()?))?;
            socket.set_read_timeout(Some(Duration::from_secs(2)))?;
            let Ok(state) = serde_json::from_reader::<_, Value>(socket) else { return Ok(None) };
            let buttons = state["controls"].as_array().context("no controls")?;
            ensure!(
                state["scope"] == SCOPE && buttons.len() == if duplicate { 2 } else { 1 } && buttons[0]["x"] == x,
                "unexpected export layout"
            );
            Ok(buttons.iter().all(|c| c["name"] == "Export" && c["owns_center"] == true).then_some(()))
        })?;
        self.events()?;
        Ok(pid)
    }

    fn events(&mut self) -> Result<Vec<Event>> {
        if let Some((input, app, learner)) = &self.wayland {
            for bridge in [app, learner] {
                bridge.drain_input(self.sup, self.ctx.timeout)?;
            }
            input.sync(self.sup)?;
        } else {
            self.sup.run("xdotool", ["getmouselocation"], deadline(self.ctx.timeout)?)?;
        }
        input_verify::send_lab_marker(&self.marker, 1)?;
        let mut events = vec![];
        let until = deadline(self.ctx.timeout)?;
        loop {
            let event = self
                .log
                .pop_next(self.sup, until.saturating_duration_since(Instant::now()), "procedure barrier")?
                .event;
            if matches!(event, Event::Marker { id: 1 }) {
                return Ok(events);
            }
            events.push(event);
        }
    }

    fn connections(&mut self) -> Result<usize> {
        if let Some((_, app, _)) = &self.wayland {
            return Ok(app.sync_snapshot(self.sup, self.ctx.timeout)?.0);
        }
        Ok(0)
    }

    fn bindings(&self, name: &str, filename: &str) -> Result<PathBuf> {
        let file = self.data.join(name);
        fs::write(
            &file,
            json!({"source":self.data.join("orders.csv"),"status":"open","value_1":self.data.join(filename)})
                .to_string(),
        )?;
        Ok(file)
    }

    fn author(&mut self) -> Result<Vec<u8>> {
        self.start(EXAMPLE, 64, false)?;
        let wait = self.ctx.timeout;
        let draft = self.data.join("draft.json");
        let example = self.data.join("example-secret.csv");
        let token = with_mock(wait, MockPeer::new(), None, |runtime, server, peer, token| {
            let (pid, mut terminal) = self.sup.start_terminal(
                "record",
                self.ctx.app_bin,
                &[
                    "run",
                    "--no-audio",
                    "--no-ice-servers",
                    "--backend-url",
                    &server.backend_base_url(),
                    "--record-procedure",
                    "--save-as-procedure",
                    path(&draft)?,
                    "export synthetic orders",
                ],
                &[("OPENDYV_ACCESS_TOKEN", token)],
            )?;
            self.sup.wait_for(wait, "recording DataChannel and video", |_, _| {
                let seen = peer.observation();
                Ok((seen.channel_opened && seen.video.iter().any(|v| v.frames > 0)).then_some(()))
            })?;
            let mut live = LiveSession { runtime, peer, wait, batch: 0, ids: vec![] };
            live.send_commands(vec![ready("authorize", parse_dsl_line("confirm synthetic-approval-marker")?)])?;
            let prompt = terminal_until(self.sup, &mut terminal, wait, " / n]: ")?;
            let code =
                prompt.split("[confirm #").nth(1).and_then(|s| s.split(']').next()).context("confirmation code")?;
            writeln!(terminal, "y {code}")?;
            live.wait_results(self.sup)?;
            live.execute_dsl_ok(self.sup, "open", "click 184,634")?;
            live.execute_dsl_ok(self.sup, "path", &format!("type {}", path(&example)?))?;
            live.execute_dsl_ok(self.sup, "save", "click 1064,444")?;
            let child = self.sup.expect_daemon_exit(pid)?;
            live.send_commands(vec![ready("stop", CommandBody::empty(CommandKind::Stop))])?;
            self.sup.finish_expected_daemon(child, deadline(wait)?)?;
            expect_closed(self.sup, peer, pid, deadline(wait)?)?;
            ensure!(results_complete(&peer.observation(), 0, &live.ids)?, "incomplete recording");
            Ok(token.to_owned())
        })?;
        self.events()?;
        ensure!(fs::read_to_string(&example)? == "order_id,quantity\nsample42,7\n", "wrong recording export");
        let raw = fs::read_to_string(&draft)?;
        let mut doc: Value = serde_json::from_str(&raw)?;
        let click = json!({"kind":"click"});
        let typed = json!({"kind":"type","input":"value_1"});
        let steps: Vec<_> = [&click, &typed, &click]
            .map(|action| json!({"action":action,"target":null,"explanation":"","expected":null}))
            .into();
        ensure!(
            doc == json!({"version":1,"status":"draft","steps":steps,"inputs":[{"name":"value_1","private":true}],"checks":[]}),
            "draft must contain only abstract actions and a private placeholder"
        );
        let filename = json!({"role":"textbox","name":"Filename"});
        let save = json!({"role":"button","name":"Save"});
        let csv = json!({"kind":"csv_projection","source":"source","output":"value_1","filter_column":"status","equals_input":"status","columns":["order_id","quantity"]});
        for (i, (target, reason, expected)) in [
            (
                json!({"role":"button","name":"Export"}),
                "Export open orders",
                json!({"kind":"ui_visible","target":filename}),
            ),
            (filename, "Choose a private destination", json!({"kind":"ui_visible","target":save})),
            (save, "Save only IDs and quantities", csv.clone()),
        ]
        .into_iter()
        .enumerate()
        {
            let step = &mut doc["steps"][i];
            step["target"] = target;
            step["explanation"] = json!(reason);
            step["expected"] = expected;
        }
        doc["inputs"]
            .as_array_mut()
            .unwrap()
            .extend(["source", "status"].map(|name| json!({"name":name,"private":false})));
        doc["checks"] = json!([csv]);
        fs::write(self.data.join("edited.json"), doc.to_string())?;
        self.bindings("example.json", "example-secret.csv")?;
        self.guide(true, "validation.csv")?;
        let bytes = fs::read(self.data.join("procedure.json"))?;
        doc["status"] = json!("verified");
        ensure!(serde_json::from_slice::<Value>(&bytes)? == doc, "validation added session data");
        for seed in [
            token.as_str(),
            "example-secret",
            "sample42",
            "secretmemo",
            "synthetic-approval-marker",
            "confirmed",
            "audio",
            "video",
            "screen",
            "validation.csv",
            path(&self.data)?,
        ] {
            ensure!(!raw.contains(seed) && !String::from_utf8_lossy(&bytes).contains(seed), "session data leaked");
        }
        (self.ctx.say)(
            "procedure: recorded a confirmed mock export, reviewed and validated only parameterized actions",
        );
        Ok(bytes)
    }

    fn guide(&mut self, validate: bool, out: &str) -> Result<()> {
        let before = self.connections()?;
        let wait = self.ctx.timeout;
        let mut learner =
            ProbeSession::start(self.sup, "learner", false, None, &[("LIBEI_SOCKET", "learner.sock")], wait)?;
        let mode = if validate { "validate" } else { "teach" };
        let file = self.data.join(if validate { "edited.json" } else { "procedure.json" });
        let bindings = self.bindings("guided.json", out)?;
        let dest = self.data.join("procedure.json");
        let example = self.data.join("example.json");
        let mut args = vec![
            "procedure",
            mode,
            path(&file)?,
            "--bindings",
            path(&bindings)?,
            "--ui-port",
            &self.port,
            "--ui-scope",
            SCOPE,
        ];
        if validate {
            args.extend(["--reviewed", "--example", path(&example)?, "--save-as", path(&dest)?]);
        }
        let pid = self.sup.start_with(mode, self.ctx.app_bin, args, LOG, None)?;
        let log = self.sup.dir().join(format!("logs/{mode}.log"));
        let output = self.data.join(out);
        let mut expected = vec!["F2".to_owned()];
        expected.extend(path(&output)?.chars().map(|c| c.to_string()));
        expected.push("Enter".into());
        let child = self.sup.expect_daemon_exit(pid)?;
        for (i, line) in ["press f2", &format!("type {}", path(&output)?), "press enter"].iter().enumerate() {
            self.sup.wait_for(wait, "guided step", |_, _| {
                let text = fs::read_to_string(&log)?;
                Ok((text.contains(&format!("Waiting for step {} -", i + 1)) && text.matches("Target (#)").count() > i)
                    .then_some(()))
            })?;
            learner.execute_dsl_ok(self.sup, "learner", line)?;
        }
        self.sup.finish_expected_daemon(child, deadline(wait)?)?;
        learner.shutdown_and_finish(self.sup)?;
        let report = fs::read_to_string(log)?;
        ensure!(
            report.contains("Check 1 passed")
                && !report.contains(X11_OPEN)
                && !report.contains(out)
                && self.connections()? == before,
            "unexpected guided backend or report: {report}"
        );
        let mut held = None;
        let mut keys = vec![];
        for event in self.events()? {
            match event {
                Event::Key { key, pressed: true, repeat: false, .. } => {
                    ensure!(held.replace(key.clone()).is_none(), "overlapping learner input");
                    keys.push(key);
                }
                Event::Key { key, pressed: false, .. } => ensure!(held.take() == Some(key), "unexpected release"),
                Event::Modifiers(m) if !m.shift && !m.ctrl && !m.alt && !m.super_key => (),
                _ => anyhow::bail!("unexpected guided event {event:?}"),
            }
        }
        ensure!(keys == expected && held.is_none(), "learner keys differ: {keys:?}");
        Ok(())
    }

    fn passive(&mut self, args: &[&str], success: bool, expected: &str) -> Result<String> {
        let before = self.connections()?;
        let files = inventory(&self.data)?;
        let result = self.sup.try_run_named_with(args[1], self.ctx.app_bin, args, LOG, deadline(self.ctx.timeout)?)?;
        let stdout = result.stdout_text();
        ensure!(
            libc::WIFEXITED(result.status) && result.success() == success && stdout.contains(expected),
            "unexpected {} result: {stdout} {}",
            args[1],
            result.stderr
        );
        ensure!(
            !result.stderr.contains(X11_OPEN) && self.connections()? == before && self.events()?.is_empty(),
            "{} opened input or sent events",
            args[1]
        );
        ensure!(files == inventory(&self.data)?, "{} changed procedure files", args[1]);
        ensure!(
            !stdout.contains(path(&self.data)?) && !result.stderr.contains(path(&self.data)?),
            "private path printed"
        );
        Ok(stdout)
    }

    fn import(&mut self, bytes: &[u8]) -> Result<()> {
        let pid = self.start(FRESH, 918, false)?;
        let file = self.data.join("procedure.json");
        let bindings = self.bindings("live.json", "fresh.csv")?;
        let review = self.passive(&["procedure", "review", path(&file)?], true, "csv_projection")?;
        let mut parsed: Value = serde_json::from_slice(bytes)?;
        parsed["status"] = json!("draft");
        ensure!(serde_json::from_str::<Value>(&review)? == parsed, "import retained trust or changed actions");
        let port = self.port.clone();
        let preview = self.passive(
            &[
                "procedure",
                "run",
                path(&file)?,
                "--bindings",
                path(&bindings)?,
                "--ui-port",
                &port,
                "--ui-scope",
                SCOPE,
                "--dry-run",
            ],
            true,
            "Dry run complete",
        )?;
        check_preview(&preview)?;
        self.guide(false, "taught.csv")?;
        ensure!(fs::read_to_string(self.data.join("taught.csv"))? == EXPECTED, "wrong taught export");
        (self.ctx.say)("procedure: inert review, dry-run and Teach with F2, filename and Enter. No application input");
        self.run(Trial::Deny)?;
        self.run(Trial::Export)?;
        ensure!(
            fs::read_to_string(self.data.join("fresh.csv"))? == EXPECTED,
            "wrong fresh order IDs, quantities or columns"
        );
        self.verify()?;
        self.run(Trial::Cancel)?;
        self.sup.kill_daemon(pid, deadline(self.ctx.timeout)?)?;
        self.start(FRESH, 918, true)?;
        self.run(Trial::Ambiguous)?;
        ensure!(fs::read(file)? == bytes, "procedure changed");
        (self.ctx.say)("procedure: fresh consent, moved Export, exact open rows, cancellation and ambiguity checked");
        Ok(())
    }

    fn run(&mut self, trial: Trial) -> Result<()> {
        let wait = self.ctx.timeout;
        let file = self.data.join("procedure.json");
        let name = format!("run-{trial:?}");
        let out = match trial {
            Trial::Cancel => "pending",
            Trial::Ambiguous => "ambiguous.csv",
            _ => "fresh.csv",
        };
        let bindings = self.bindings("live.json", out)?;
        let before = self.connections()?;
        let trace_backend = matches!(trial, Trial::Deny | Trial::Ambiguous);
        let (pid, mut terminal) = self.sup.start_terminal(
            &name,
            self.ctx.app_bin,
            &[
                "procedure",
                "run",
                path(&file)?,
                "--bindings",
                path(&bindings)?,
                "--ui-port",
                &self.port,
                "--ui-scope",
                SCOPE,
            ],
            if trace_backend { LOG } else { &[] },
        )?;
        let prompt = terminal_until(self.sup, &mut terminal, wait, " to approve: ")?;
        check_preview(&prompt)?;
        ensure!(
            prompt.contains(SCOPE)
                && !prompt.contains(out)
                && !prompt.contains(path(&self.data)?)
                && self.events()?.is_empty(),
            "unsafe preview: {prompt}"
        );
        let code = prompt
            .split("Enter y ")
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .context("missing consent challenge")?;
        let child = self.sup.expect_daemon_exit(pid)?;
        writeln!(terminal, "y {}", if trial == Trial::Deny { "invalid" } else { code })?;
        if trial == Trial::Cancel {
            terminal_until(self.sup, &mut terminal, wait, "Step 1 passed")?;
            child.interrupt()?;
        }
        if trial == Trial::Export {
            self.sup.finish_expected_daemon(child, deadline(wait)?)?;
        } else {
            self.sup.finish_rejected(child, deadline(wait)?)?;
        }
        let log = fs::read_to_string(self.sup.dir().join(format!("logs/{name}.log")))?;
        ensure!(!log.contains(path(&self.data)?), "private binding in diagnostics");
        let opened = if self.wayland.is_some() { self.connections()? > before } else { log.contains(X11_OPEN) };
        if self.wayland.is_some() || trace_backend {
            ensure!(opened == (trial != Trial::Deny), "unexpected backend state in {name}: {log}");
        }
        let events = self.events()?;
        let buttons: Vec<_> = events
            .iter()
            .filter_map(|ev| {
                if let Event::Button { button, pressed, x, y } = ev { Some((*button, *pressed, *x, *y)) } else { None }
            })
            .collect();
        let mut clicks = vec![];
        for (x, y) in [(1038., 634.), (1064., 444.)].into_iter().take(match trial {
            Trial::Export => 2,
            Trial::Cancel => 1,
            _ => 0,
        }) {
            for down in [true, false] {
                clicks.push((Button::Left, down, Some(x), Some(y)));
            }
        }
        ensure!(buttons == clicks, "wrong clicks in {name}: {buttons:?}");
        if trial == Trial::Export {
            return Ok(());
        }
        let reason = match trial {
            Trial::Deny => "live control denied",
            Trial::Ambiguous => "paused - ambiguous target",
            Trial::Cancel => "procedure cancelled",
            Trial::Export => unreachable!(),
        };
        ensure!(log.contains(reason) && !self.data.join(out).exists(), "{name}: {log}");
        if trial == Trial::Cancel {
            let mut held = HashSet::new();
            for event in events {
                if let Event::Key { code, pressed, .. } = event {
                    ensure!(if pressed { held.insert(code) } else { held.remove(&code) }, "unbalanced keyboard input");
                }
            }
            ensure!(held.is_empty(), "keys left held after cancel: {held:?}");
        } else {
            ensure!(events.is_empty(), "unexpected events in {name}: {events:?}");
        }
        Ok(())
    }

    fn verify(&mut self) -> Result<()> {
        let file = self.data.join("procedure.json");
        fs::write(self.data.join("missing.csv"), "order_id,quantity\nr38,41\n")?;
        let mut operator =
            ProbeSession::start(self.sup, "notes", false, None, &[("LIBEI_SOCKET", "learner.sock")], self.ctx.timeout)?;
        let extra = self.data.join("extra.csv");
        for line in ["press f2", "click 780,344", &format!("type {}", path(&extra)?), "press enter"] {
            operator.execute_dsl_ok(self.sup, "notes", line)?;
        }
        operator.shutdown_and_finish(self.sup)?;
        self.events()?;
        ensure!(
            fs::read_to_string(extra)? == "order_id,quantity,notes\nr38,41,pickup\nr14,2,private\n",
            "notes selection ignored"
        );
        for (output, source, expected) in [
            ("fresh.csv", "orders.csv", "passed - columns and all filtered rows match"),
            ("missing.csv", "orders.csv", "failed - missing or extra output rows"),
            ("extra.csv", "orders.csv", "failed - output columns differ"),
            ("fresh.csv", "absent.csv", "unverifiable - source CSV unavailable"),
            ("absent.csv", "orders.csv", "unverifiable - output CSV unavailable"),
        ] {
            let bindings = self.data.join("verify.json");
            fs::write(
                &bindings,
                json!({"source":self.data.join(source),"status":"open","value_1":self.data.join(output)}).to_string(),
            )?;
            self.passive(
                &["procedure", "verify", path(&file)?, "--bindings", path(&bindings)?],
                expected.starts_with("passed"),
                &format!("Check 1 {expected}"),
            )?;
        }
        (self.ctx.say)(
            "procedure: Verify passed exact CSV, failed missing row and extra notes, reported missing evidence unverifiable. No input or file changes",
        );
        Ok(())
    }
}

#[derive(Debug, PartialEq)]
enum Trial {
    Deny,
    Export,
    Cancel,
    Ambiguous,
}

fn check_preview(report: &str) -> Result<()> {
    for step in [
        "Step 1. Click \"button\" \"Export\"",
        "Step 2. Type input value_1 into \"textbox\" \"Filename\"",
        "Step 3. Click \"button\" \"Save\"",
    ] {
        ensure!(report.contains(step), "preview missing {step}");
    }
    Ok(())
}

fn inventory(dir: &Path) -> Result<std::collections::BTreeMap<PathBuf, (Vec<u8>, SystemTime)>> {
    fs::read_dir(dir)?
        .map(|entry| {
            let path = entry?.path();
            let contents = fs::read(&path)?;
            let modified = path.metadata()?.modified()?;
            Ok((path, (contents, modified)))
        })
        .collect()
}
