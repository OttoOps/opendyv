use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::Parser;
use opendyv_platform::{
    DisplayInfo, H264ScreenCapturer, InputBackendKind, NormalizedRect, PrivacyPolicy, PrivacyProfile, ProfileLens,
    RegionKind, RegionMask, RuleScope, WindowId, WindowInfo, WindowQuery, WindowRect, WindowTracker,
    WindowTrackingCapability,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, duplex};
use tokio::sync::oneshot;
use tokio::time::{Instant, timeout};

use super::*;
use crate::mcp::{McpOptions, serve_options};
use crate::preferences::{Preferences, TestTracker};
use crate::{Cli, Commands};

const WAIT: Duration = Duration::from_secs(10);
const MAGENTA: [u8; 4] = [255, 0, 255, 255];
const GREEN: [u8; 4] = [0, 200, 50, 255];
const RED: [u8; 4] = [220, 20, 20, 255];
const BLUE: [u8; 4] = [20, 40, 220, 255];

fn mcp_options(flags: &[&str]) -> McpOptions {
    let Commands::Mcp(args) = Cli::try_parse_from([&["opendyv", "mcp"], flags].concat()).unwrap().command else {
        panic!("expected mcp subcommand")
    };
    args.into()
}

fn synthetic_display(width: u32, height: u32) -> DisplayInfo {
    DisplayInfo { id: 1, name: "Synthetic-1".into(), x: 0, y: 0, width, height, scale_factor: 1.0, is_primary: true }
}

fn solid_rgba(width: u32, height: u32, color: [u8; 4]) -> Vec<u8> {
    color.repeat((width * height) as usize)
}

fn split_rgba(width: u32, height: u32, left: [u8; 4], right: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity((width * height * 4) as usize);
    let mid = width / 2;
    for _y in 0..height {
        for x in 0..width {
            out.extend_from_slice(if x < mid { &left } else { &right });
        }
    }
    out
}

fn box_rgba(width: u32, height: u32, bg: [u8; 4], rect: (u32, u32, u32, u32), fg: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity((width * height * 4) as usize);
    let (x0, y0, x1, y1) = rect;
    for y in 0..height {
        for x in 0..width {
            let inside = (x0..x1).contains(&x) && (y0..y1).contains(&y);
            out.extend_from_slice(if inside { &fg } else { &bg });
        }
    }
    out
}

fn decode_png_rgb(b64: &str) -> (u32, u32, Vec<u8>) {
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).expect("valid base64 PNG");
    let mut decoder = png::Decoder::new(std::io::Cursor::new(&bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().expect("valid PNG header");
    let mut buf = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut buf).expect("valid PNG image frame");
    assert_eq!(info.color_type, png::ColorType::Rgb);
    buf.truncate(info.buffer_size());
    (info.width, info.height, buf)
}

fn count_magenta(rgb: &[u8]) -> usize {
    rgb.as_chunks::<3>().0.iter().filter(|[r, g, b]| r.saturating_sub(*g) > 100 && b.saturating_sub(*g) > 100).count()
}

fn count_green(rgb: &[u8]) -> usize {
    rgb.as_chunks::<3>().0.iter().filter(|[r, g, b]| g.saturating_sub(*r) > 100 && g.saturating_sub(*b) > 80).count()
}

fn synthetic_window(id: u64, app_id: &str, title: &str, bounds: (i32, i32, u32, u32), focused: bool) -> WindowInfo {
    WindowInfo {
        id: WindowId(id),
        app_id: Some(app_id.into()),
        title: Some(title.into()),
        bounds: WindowRect::new(bounds.0, bounds.1, bounds.2, bounds.3),
        z_index: id as u32,
        is_visible: true,
        is_focused: focused,
        ..WindowInfo::default()
    }
}

struct StaticTracker(Vec<WindowInfo>);

impl WindowTracker for StaticTracker {
    fn capability(&self) -> WindowTrackingCapability {
        WindowTrackingCapability::Full
    }

    fn query(&self) -> Result<WindowQuery, String> {
        Ok(WindowQuery {
            taken_at: std::time::Instant::now(),
            capability: WindowTrackingCapability::Full,
            windows: self.0.clone(),
            shown_workspaces: Vec::new(),
            focus_known: true,
            popups_known: true,
        })
    }
}

async fn send(client: &mut DuplexStream, mut message: Value) {
    message["jsonrpc"] = json!("2.0");
    client.write_all(format!("{message}\n").as_bytes()).await.unwrap();
}

async fn read(lines: &mut Lines<BufReader<DuplexStream>>) -> Value {
    let line = timeout(WAIT, lines.next_line()).await.unwrap().unwrap().expect("unexpected MCP EOF");
    serde_json::from_str(&line).unwrap()
}

async fn handshake(client: &mut DuplexStream, lines: &mut Lines<BufReader<DuplexStream>>, elicit: bool) {
    let capabilities = if elicit { json!({"elicitation":{}}) } else { json!({}) };
    send(
        client,
        json!({"id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":capabilities}}),
    )
    .await;
    assert_eq!(read(lines).await["id"], 1);
    send(client, json!({"method":"notifications/initialized"})).await;
}

fn with_synthetic_frames(
    mut opts: McpOptions,
    display: DisplayInfo,
    frames: Vec<Vec<u8>>,
    force_executor_dry_run: bool,
) -> (McpOptions, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let started = Arc::new(AtomicUsize::new(0));
    let captured = Arc::new(AtomicUsize::new(0));
    let frames = Arc::new(Mutex::new(Some(frames)));
    let disp_for_display = display.clone();
    opts.run.privacy.preferences.get_or_insert_with(Preferences::default);
    opts.test_control = Some(Arc::new(TestControlBackend {
        display: Some(Arc::new(move |dry_run, _| {
            Ok(((!dry_run).then_some(InputBackendKind::DryRun), disp_for_display.clone()))
        })),
        capture: Some(Arc::new(move |disp, max_width, fps, _| {
            let batch = frames.lock().unwrap().clone().unwrap_or_default();
            H264ScreenCapturer::from_rgba_frames(disp.clone(), batch, max_width, fps)
        })),
        force_executor_dry_run,
        zero_settle: true,
        started: Some(Arc::clone(&started)),
        captured_count: Some(Arc::clone(&captured)),
        ..Default::default()
    }));
    (opts, started, captured)
}

#[test]
fn allow_control_flag_is_opt_in_and_mcp_only() {
    assert!(!mcp_options(&[]).allow_control);
    assert!(mcp_options(&["--allow-control"]).allow_control);
    for command in ["run", "gui", "exec", "fork", "procedure"] {
        let argv = match command {
            "exec" => vec!["opendyv", "exec", "--allow-control", "click 1,1"],
            "fork" => vec!["opendyv", "fork", "--allow-control", "--workspace", "/tmp/ws"],
            "procedure" => vec!["opendyv", "procedure", "run", "--allow-control", "p.json"],
            other => vec!["opendyv", other, "--allow-control"],
        };
        assert!(Cli::try_parse_from(argv).is_err(), "{command} must reject --allow-control");
    }
}

#[tokio::test]
async fn default_mcp_exposes_no_control_tool_or_frames() {
    let opts = mcp_options(&["--dry-run", "--no-video"]);
    let (mut client, input) = duplex(8192);
    let (output, response) = duplex(8192);
    let mut lines = BufReader::new(response).lines();
    let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!("unexpected skydive") });
    let drive = async {
        handshake(&mut client, &mut lines, false).await;
        send(&mut client, json!({"id":2,"method":"tools/list"})).await;
        let list = read(&mut lines).await;
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 6);
        assert!(tools.iter().all(|t| t["name"] != "control"));

        send(
            &mut client,
            json!({"id":3,"method":"tools/call","params":{"name":"control","arguments":{"steps":[{"kind":"wait","ms":1}]}}}),
        )
        .await;
        let resp = read(&mut lines).await;
        assert_eq!(resp["error"]["code"], -32602);
        drop(client);
    };
    let (served, ()) = tokio::join!(run, drive);
    served.unwrap();
}

#[tokio::test]
async fn validates_1_to_50_steps_before_starting_or_sending_input() {
    let display = synthetic_display(320, 180);
    let (opts, started, captured) =
        with_synthetic_frames(mcp_options(&["--allow-control", "--dry-run", "--no-video"]), display, vec![], true);
    let (mut client, input) = duplex(32768);
    let (output, response) = duplex(32768);
    let mut lines = BufReader::new(response).lines();
    let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!("unexpected skydive") });
    let drive = async {
        handshake(&mut client, &mut lines, false).await;
        send(&mut client, json!({"id":2,"method":"tools/list"})).await;
        let list = read(&mut lines).await;
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 7);
        let control = tools.iter().find(|t| t["name"] == "control").unwrap();
        assert_eq!(control["inputSchema"]["additionalProperties"], false);
        assert_eq!(control["inputSchema"]["required"], json!(["steps"]));
        assert_eq!(control["inputSchema"]["properties"]["steps"]["minItems"], 1);
        assert_eq!(control["inputSchema"]["properties"]["steps"]["maxItems"], 50);

        // 0 steps, 51 steps, and invalid 50th step after 49 valid steps must all fail -32602 before starting.
        let mut fifty_one = vec![json!({"kind":"wait","ms":1}); 51];
        let mut bad_fiftieth = vec![json!({"kind":"wait","ms":1}); 49];
        bad_fiftieth.push(json!({"kind":"key","key":"not-a-real-key"}));

        let secret_bad_text = "SECRET_TEXT_MUST_NOT_ECHO\0";
        let invalid_cases = vec![
            json!(null),
            json!({}),
            json!({"steps":[]}),
            json!({"steps":fifty_one.split_off(0)}),
            json!({"steps":bad_fiftieth}),
            json!({"steps":[{"kind":"wait","ms":1}],"dry_run":false}),
            json!({"steps":[{"kind":"wait","ms":1}],"allow_control":true}),
            json!({"steps":[{"kind":"wait","ms":1}],"timeout_secs":0}),
            json!({"steps":[{"kind":"wait","ms":1}],"timeout_secs":-2}),
            json!({"steps":[{"kind":"wait","ms":1}],"timeout_secs":1e100}),
            json!({"steps":[{"kind":"wait","ms":1}],"privacy":{"curtain":false}}),
            json!({"steps":[{"kind":"wait","ms":1}],"privacy":{"allow_apps":["org.example.Editor"]}}),
            json!({"steps":[{"kind":"key","key":""}]}),
            json!({"steps":[{"kind":"key","key":"   "}]}),
            json!({"steps":[{"kind":"key","key":"Return\n"}]}),
            json!({"steps":[{"kind":"key","key":"ctrl+"}]}),
            json!({"steps":[{"kind":"key","key":"+t"}]}),
            json!({"steps":[{"kind":"key","key":"ctrl+ "}]}),
            json!({"steps":[{"kind":"key","key":"ctrl+ctrl+t"}]}),
            json!({"steps":[{"kind":"key","key":"caps_lock+capslock+a"}]}),
            json!({"steps":[{"kind":"key","key":"Return"},{"kind":"key","key":"caps_lock+capslock+a"}]}),
            json!({"steps":[{"kind":"key","key":"caps_lock+caps_lock+a"}]}),
            json!({"steps":[{"kind":"key","key":"capslock+capslock+a"}]}),
            json!({"steps":[{"kind":"key","key":"Return","extra":true}]}),
            json!({"steps":[{"kind":"type","text":""}]}),
            json!({"steps":[{"kind":"type","text":secret_bad_text}]}),
            json!({"steps":[{"kind":"type","text":"a".repeat(MAX_TEXT_BYTES + 1)}]}),
            json!({"steps":[{"kind":"type","text":"ok","extra":1}]}),
            json!({"steps":[{"kind":"click","x":10}]}),
            json!({"steps":[{"kind":"click","x":10,"y":10}]}),
            json!({"steps":[{"kind":"click","coordinates":"other","x":10,"y":10}]}),
            json!({"steps":[{"kind":"click","coordinates":"normalized","x":1.5,"y":0.5}]}),
            json!({"steps":[{"kind":"click","coordinates":"normalized","x":0.5,"y":-0.1}]}),
            json!({"steps":[{"kind":"click","coordinates":"pixels","x":-1,"y":10}]}),
            json!({"steps":[{"kind":"click","coordinates":"pixels","x":10,"y":1_000_001}]}),
            json!({"steps":[{"kind":"click","coordinates":"pixels","x":10,"y":10,"button":"side"}]}),
            json!({"steps":[{"kind":"click","coordinates":"pixels","x":10,"y":10,"action":"quadruple"}]}),
            json!({"steps":[{"kind":"wait","ms":0}]}),
            json!({"steps":[{"kind":"wait","ms":30_001}]}),
            json!({"steps":[{"kind":"wait","ms":1.5}]}),
            json!({"steps":[{"kind":"wait_still","quiet_ms":0}]}),
            json!({"steps":[{"kind":"wait_still","quiet_ms":500,"timeout_ms":400}]}),
            json!({"steps":[{"kind":"wait_still","timeout_ms":30_001}]}),
            json!({"steps":[{"kind":"drag","x":1,"y":2}]}),
        ];

        for (i, args) in invalid_cases.into_iter().enumerate() {
            let id = 10 + i as u64;
            send(&mut client, json!({"id":id,"method":"tools/call","params":{"name":"control","arguments":args}}))
                .await;
            let raw = timeout(WAIT, lines.next_line()).await.unwrap().unwrap().unwrap();
            assert!(!raw.contains("SECRET_TEXT_MUST_NOT_ECHO"), "validation error echoed text: {raw}");
            let resp: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(resp["error"]["code"], -32602, "case {i} expected -32602: {resp}");
        }
        assert_eq!(started.load(Ordering::SeqCst), 0, "invalid calls must never start a session");
        assert_eq!(captured.load(Ordering::SeqCst), 0);

        // Exactly 50 valid steps (including all key/chord/type/click/wait variants) succeeds cleanly in dry-run.
        let mut fifty = vec![
            json!({"kind":"key","key":"Return"}),
            json!({"kind":"key","key":"Enter"}),
            json!({"kind":"key","key":"Escape"}),
            json!({"kind":"key","key":" "}),
            json!({"kind":"key","key":"+"}),
            json!({"kind":"key","key":"plus"}),
            json!({"kind":"key","key":"ctrl+alt+t"}),
            json!({"kind":"key","key":"ctrl+plus"}),
            json!({"kind":"key","key":"caps_lock+a"}),
            json!({"kind":"type","text":"date"}),
            json!({"kind":"click","coordinates":"pixels","x":100,"y":50,"button":"left","action":"single"}),
            json!({"kind":"click","coordinates":"normalized","x":0.5,"y":0.5,"button":"right","action":"double"}),
            json!({"kind":"click","coordinates":"pixels","x":10,"y":10,"button":"middle","action":"triple"}),
        ];
        while fifty.len() < 50 {
            fifty.push(json!({"kind":"wait","ms":1}));
        }
        send(
            &mut client,
            json!({"id":999,"method":"tools/call","params":{"name":"control","arguments":{"steps":fifty}}}),
        )
        .await;
        let raw = timeout(WAIT, lines.next_line()).await.unwrap().unwrap().unwrap();
        assert!(!raw.contains(r#""image""#) && !raw.contains("image/png"), "--no-video must omit image: {raw}");
        let resp: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(resp["result"]["isError"], false, "{resp}");
        assert_eq!(resp["result"]["content"].as_array().unwrap().len(), 1);
        let data = &resp["result"]["structuredContent"];
        assert_eq!(data["outcome"], "finished");
        assert_eq!(data["dry_run"], true);
        assert_eq!(data["executed_steps"], 50);
        assert_eq!(data["failed_steps"], 0);
        assert_eq!(data["steps"].as_array().unwrap().len(), 50);
        assert_eq!(captured.load(Ordering::SeqCst), 0);
        drop(client);
    };
    let (served, ()) = tokio::join!(run, drive);
    served.unwrap();
}

#[tokio::test]
async fn stops_on_first_error_and_never_runs_later_steps() {
    let display = synthetic_display(320, 180);
    let (opts, _, _) = with_synthetic_frames(
        mcp_options(&["--allow-control", "--dry-run", "--no-video", "--deny-hotkeys", "ctrl+q"]),
        display,
        vec![],
        true,
    );
    let (mut client, input) = duplex(8192);
    let (output, response) = duplex(8192);
    let mut lines = BufReader::new(response).lines();
    let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!("unexpected skydive") });
    let drive = async {
        handshake(&mut client, &mut lines, false).await;
        send(
            &mut client,
            json!({
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "control",
                    "arguments": {
                        "steps": [
                            {"kind": "key", "key": "a"},
                            {"kind": "key", "key": "ctrl+q"},
                            {"kind": "type", "text": "NEVER_RUN_STEP_3"}
                        ]
                    }
                }
            }),
        )
        .await;
        let raw = timeout(WAIT, lines.next_line()).await.unwrap().unwrap().unwrap();
        assert!(!raw.contains("NEVER_RUN_STEP_3"));
        let resp: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(resp["result"]["isError"], true);
        let data = &resp["result"]["structuredContent"];
        assert_eq!(data["outcome"], "denied", "{data}");
        assert_eq!(data["executed_steps"], 2);
        assert_eq!(data["failed_steps"], 1);
        let steps = data["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0]["ok"], true);
        assert_eq!(steps[0]["line"], "1. key: ok");
        assert_eq!(steps[1]["ok"], false);
        assert_eq!(steps[1]["error"], "denied_hotkey");
        assert_eq!(steps[1]["line"], "2. key: failed (denied_hotkey)");
        drop(client);
    };
    let (served, ()) = tokio::join!(run, drive);
    served.unwrap();
}

#[tokio::test]
async fn refuses_unsafe_configurations_and_no_video_wait_still_before_input() {
    let display = synthetic_display(320, 180);

    // 1. --no-video with wait_still refuses before executing any step.
    {
        let (opts, _, captured) = with_synthetic_frames(
            mcp_options(&["--allow-control", "--dry-run", "--no-video"]),
            display.clone(),
            vec![],
            true,
        );
        let (mut client, input) = duplex(8192);
        let (output, response) = duplex(8192);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {
                            "steps": [
                                {"kind": "key", "key": "a"},
                                {"kind": "wait_still"}
                            ]
                        }
                    }
                }),
            )
            .await;
            let resp = read(&mut lines).await;
            assert_eq!(resp["result"]["isError"], true);
            let data = &resp["result"]["structuredContent"];
            assert_eq!(data["outcome"], "error");
            assert_eq!(data["executed_steps"], 0, "must refuse before step 0 runs");
            assert!(data["error"].as_str().unwrap().contains("--no-video"));
            assert_eq!(captured.load(Ordering::SeqCst), 0);
            drop(client);
        };
        let (served, ()) = tokio::join!(run, drive);
        served.unwrap();
    }

    // 2. --deny-app without window tracking refuses before input or capture.
    {
        let (mut opts, _, captured) = with_synthetic_frames(
            mcp_options(&["--allow-control", "--dry-run", "--deny-app", "org.example.Vault"]),
            display.clone(),
            vec![solid_rgba(320, 180, GREEN); 4],
            true,
        );
        opts.run.privacy.no_tracker = Some("compositor has no window tracker");
        let (mut client, input) = duplex(8192);
        let (output, response) = duplex(8192);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({"id":2,"method":"tools/call","params":{"name":"control","arguments":{"steps":[{"kind":"key","key":"a"}]}}}),
            )
            .await;
            let resp = read(&mut lines).await;
            assert_eq!(resp["result"]["isError"], true);
            assert_eq!(resp["result"]["content"].as_array().unwrap().len(), 1, "no PNG on startup refusal");
            let data = &resp["result"]["structuredContent"];
            assert_eq!(data["outcome"], "error");
            assert_eq!(data["executed_steps"], 0);
            assert_eq!(captured.load(Ordering::SeqCst), 0);
            drop(client);
        };
        let (served, ()) = tokio::join!(run, drive);
        served.unwrap();
    }

    // 3. Conflicting MCP spotlight over saved spotlight refuses before input without leaking saved IDs.
    {
        let mut policy = PrivacyPolicy::default();
        policy.regions.push(RegionMask {
            id: "secret-saved-spotlight".into(),
            label: "SecretSpotlightLabel".into(),
            kind: RegionKind::Spotlight,
            display: None,
            rect: NormalizedRect::new(0.0, 0.0, 0.5, 1.0).unwrap(),
            enabled: true,
            scope: RuleScope::Persistent,
        });
        let (mut opts, _, captured) = with_synthetic_frames(
            mcp_options(&["--allow-control", "--dry-run"]),
            display.clone(),
            vec![solid_rgba(320, 180, GREEN); 4],
            true,
        );
        opts.run.privacy.preferences = Some(Preferences {
            active_profile: PrivacyProfile::Default,
            profiles: BTreeMap::from([(PrivacyProfile::Default, policy)]),
        });
        let (mut client, input) = duplex(8192);
        let (output, response) = duplex(8192);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {
                            "steps": [{"kind": "key", "key": "a"}],
                            "privacy": {"spotlight": "0.5,0,0.5,1"}
                        }
                    }
                }),
            )
            .await;
            let raw = timeout(WAIT, lines.next_line()).await.unwrap().unwrap().unwrap();
            assert!(!raw.contains("secret-saved-spotlight") && !raw.contains("SecretSpotlightLabel"), "{raw}");
            let resp: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(resp["result"]["isError"], true);
            assert_eq!(resp["result"]["structuredContent"]["executed_steps"], 0);
            assert_eq!(captured.load(Ordering::SeqCst), 0);
            drop(client);
        };
        let (served, ()) = tokio::join!(run, drive);
        served.unwrap();
    }

    // 4. Saved profile lens with --no-video refuses before input.
    {
        let (mut opts, _, _) = with_synthetic_frames(
            mcp_options(&["--allow-control", "--dry-run", "--no-video"]),
            display.clone(),
            vec![],
            true,
        );
        opts.run.privacy.preferences = Some(Preferences {
            active_profile: PrivacyProfile::Default,
            profiles: BTreeMap::from([(
                PrivacyProfile::Default,
                PrivacyPolicy {
                    lens: Some(ProfileLens::App { field: None, value: "org.example.Editor".into(), children: false }),
                    ..PrivacyPolicy::default()
                },
            )]),
        });
        let (mut client, input) = duplex(8192);
        let (output, response) = duplex(8192);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({"id":2,"method":"tools/call","params":{"name":"control","arguments":{"steps":[{"kind":"key","key":"a"}]}}}),
            )
            .await;
            let resp = read(&mut lines).await;
            assert_eq!(resp["result"]["isError"], true);
            assert_eq!(resp["result"]["structuredContent"]["executed_steps"], 0);
            drop(client);
        };
        let (served, ()) = tokio::join!(run, drive);
        served.unwrap();
    }

    // 5. Non-authoritative display in live mode refuses before input.
    {
        let mut opts = mcp_options(&["--allow-control", "--no-video"]);
        opts.run.privacy.preferences = Some(Preferences::default());
        opts.test_control = Some(Arc::new(TestControlBackend {
            display: Some(Arc::new(|_, _| anyhow::bail!("display layout geometry is not authoritative"))),
            ..Default::default()
        }));
        let (mut client, input) = duplex(8192);
        let (output, response) = duplex(8192);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({"id":2,"method":"tools/call","params":{"name":"control","arguments":{"steps":[{"kind":"click","coordinates":"pixels","x":10,"y":10}]}}}),
            )
            .await;
            let resp = read(&mut lines).await;
            assert_eq!(resp["result"]["isError"], true);
            let data = &resp["result"]["structuredContent"];
            assert_eq!(data["outcome"], "error");
            assert_eq!(data["executed_steps"], 0);
            assert!(data["error"].as_str().unwrap().contains("not authoritative"));
            drop(client);
        };
        let (served, ()) = tokio::join!(run, drive);
        served.unwrap();
    }
}

#[tokio::test]
async fn synthetic_pixels_enforce_region_spotlight_window_curtain_and_lens_masks_in_png() {
    let display = synthetic_display(320, 180);

    // 1. Region exclusion hides left half (magenta), keeps right half (green), and blocks left-half click.
    {
        let frame = split_rgba(320, 180, MAGENTA, GREEN);
        let (opts, _, _) = with_synthetic_frames(
            mcp_options(&["--allow-control", "--dry-run", "--mask-region", "0,0,0.5,1:SecretHalf"]),
            display.clone(),
            vec![frame; 4],
            true,
        );
        let (mut client, input) = duplex(131072);
        let (output, response) = duplex(131072);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {
                            "steps": [
                                {"kind": "click", "coordinates": "pixels", "x": 240, "y": 90},
                                {"kind": "click", "coordinates": "pixels", "x": 40, "y": 90}
                            ]
                        }
                    }
                }),
            )
            .await;
            let resp = read(&mut lines).await;
            let data = &resp["result"]["structuredContent"];
            assert_eq!(data["outcome"], "denied", "{data}");
            assert_eq!(data["steps"][0]["ok"], true);
            assert_eq!(data["steps"][1]["ok"], false);
            assert_eq!(data["steps"][1]["error"], "masked_region");
            let img = &resp["result"]["content"][1];
            assert_eq!(img["type"], "image");
            assert_eq!(img["mimeType"], "image/png");
            let (w, h, rgb) = decode_png_rgb(img["data"].as_str().unwrap());
            assert_eq!((w, h), (320, 180));
            assert_eq!(data["image"]["width"], 320);
            assert_eq!(data["image"]["height"], 180);
            assert_eq!(count_magenta(&rgb), 0, "masked region leaked magenta pixels into PNG");
            assert!(count_green(&rgb) > 20_000, "visible right half missing green pixels");
            drop(client);
        };
        let (served, ()) = tokio::join!(run, drive);
        served.unwrap();
    }

    // 2. Spotlight hides left half (magenta), keeps right half (green), and blocks click outside spotlight.
    {
        let frame = split_rgba(320, 180, MAGENTA, GREEN);
        let (opts, _, _) = with_synthetic_frames(
            mcp_options(&["--allow-control", "--dry-run", "--spotlight", "0.5,0,0.5,1"]),
            display.clone(),
            vec![frame; 4],
            true,
        );
        let (mut client, input) = duplex(131072);
        let (output, response) = duplex(131072);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {"steps": [{"kind": "click", "coordinates": "pixels", "x": 40, "y": 90}]}
                    }
                }),
            )
            .await;
            let resp = read(&mut lines).await;
            assert_eq!(resp["result"]["structuredContent"]["steps"][0]["error"], "outside_geofence");
            let (_, _, rgb) = decode_png_rgb(resp["result"]["content"][1]["data"].as_str().unwrap());
            assert_eq!(count_magenta(&rgb), 0, "spotlight exterior leaked magenta pixels into PNG");
            assert!(count_green(&rgb) > 20_000);
            drop(client);
        };
        let (served, ()) = tokio::join!(run, drive);
        served.unwrap();
    }

    // 3. Denied app window (via StaticTracker) masks the window in PNG and refuses click on it.
    {
        let frame = box_rgba(320, 180, GREEN, (20, 20, 140, 140), MAGENTA);
        let (mut opts, _, _) = with_synthetic_frames(
            mcp_options(&["--allow-control", "--dry-run", "--deny-app", "org.example.Vault"]),
            display.clone(),
            vec![frame; 4],
            true,
        );
        opts.run.privacy.test_tracker = Some(TestTracker::new(|| {
            Ok(Box::new(StaticTracker(vec![
                synthetic_window(1, "org.example.Vault", "Secret-Vault", (20, 20, 120, 120), false),
                synthetic_window(2, "org.example.Editor", "Notes", (160, 20, 140, 140), true),
            ])))
        }));
        let (mut client, input) = duplex(131072);
        let (output, response) = duplex(131072);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {
                            "steps": [
                                {"kind": "click", "coordinates": "pixels", "x": 200, "y": 80},
                                {"kind": "click", "coordinates": "pixels", "x": 60, "y": 60}
                            ]
                        }
                    }
                }),
            )
            .await;
            let raw = timeout(WAIT, lines.next_line()).await.unwrap().unwrap().unwrap();
            assert!(!raw.contains("Secret-Vault") && !raw.contains("org.example.Vault"), "{raw}");
            let resp: Value = serde_json::from_str(&raw).unwrap();
            let data = &resp["result"]["structuredContent"];
            assert_eq!(data["outcome"], "denied");
            assert_eq!(data["steps"][0]["ok"], true);
            assert_eq!(data["steps"][1]["error"], "denied_app");
            let (_, _, rgb) = decode_png_rgb(resp["result"]["content"][1]["data"].as_str().unwrap());
            assert_eq!(count_magenta(&rgb), 0, "denied window leaked magenta pixels into PNG");
            assert!(count_green(&rgb) > 20_000);
            drop(client);
        };
        let (served, ()) = tokio::join!(run, drive);
        served.unwrap();
    }

    // 4. Active MCP curtain blanks the entire PNG (zero green AND zero magenta) and refuses input.
    {
        let frame = split_rgba(320, 180, MAGENTA, GREEN);
        let (opts, _, _) = with_synthetic_frames(
            mcp_options(&["--allow-control", "--dry-run"]),
            display.clone(),
            vec![frame; 4],
            true,
        );
        let (mut client, input) = duplex(131072);
        let (output, response) = duplex(131072);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {
                            "steps": [{"kind": "key", "key": "a"}],
                            "privacy": {"curtain": true}
                        }
                    }
                }),
            )
            .await;
            let resp = read(&mut lines).await;
            assert_eq!(resp["result"]["structuredContent"]["outcome"], "denied");
            assert_eq!(resp["result"]["structuredContent"]["steps"][0]["error"], "curtain_active");
            let (_, _, rgb) = decode_png_rgb(resp["result"]["content"][1]["data"].as_str().unwrap());
            assert_eq!(count_magenta(&rgb), 0);
            assert_eq!(count_green(&rgb), 0, "curtain must blank the entire PNG");
            drop(client);
        };
        let (served, ()) = tokio::join!(run, drive);
        served.unwrap();
    }

    // 5. App Lens crops the PNG to the lensed window and hides everything outside it.
    {
        let frame = box_rgba(320, 180, MAGENTA, (160, 20, 300, 160), GREEN);
        let (mut opts, _, _) = with_synthetic_frames(
            mcp_options(&["--allow-control", "--dry-run", "--app-lens", "org.example.Editor"]),
            display.clone(),
            vec![frame; 4],
            true,
        );
        opts.run.privacy.test_tracker = Some(TestTracker::new(|| {
            Ok(Box::new(StaticTracker(vec![
                synthetic_window(1, "org.example.Vault", "Secret-Vault", (0, 0, 150, 180), false),
                synthetic_window(2, "org.example.Editor", "Notes", (160, 20, 140, 140), true),
            ])))
        }));
        let (mut client, input) = duplex(131072);
        let (output, response) = duplex(131072);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {"steps": [{"kind": "click", "coordinates": "pixels", "x": 50, "y": 50}]}
                    }
                }),
            )
            .await;
            let resp = read(&mut lines).await;
            assert_eq!(resp["result"]["isError"], false, "{resp}");
            let (w, h, rgb) = decode_png_rgb(resp["result"]["content"][1]["data"].as_str().unwrap());
            assert_eq!((w, h), (140, 140), "App Lens must crop PNG to lensed window");
            assert_eq!(count_magenta(&rgb), 0, "App Lens PNG leaked outside-lens magenta pixels");
            assert!(count_green(&rgb) > 15_000);
            drop(client);
        };
        let (served, ()) = tokio::join!(run, drive);
        served.unwrap();
    }

    // 6. Downscaled Clear frame respects --max-width so PNG matches PictureSize.
    {
        let big = synthetic_display(640, 360);
        let frame = solid_rgba(640, 360, GREEN);
        let (opts, _, _) = with_synthetic_frames(
            mcp_options(&["--allow-control", "--dry-run", "--max-width", "320"]),
            big,
            vec![frame; 4],
            true,
        );
        let (mut client, input) = duplex(131072);
        let (output, response) = duplex(131072);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({"id":2,"method":"tools/call","params":{"name":"control","arguments":{"steps":[{"kind":"wait","ms":1}]}}}),
            )
            .await;
            let resp = read(&mut lines).await;
            assert_eq!(resp["result"]["isError"], false);
            let (w, h, rgb) = decode_png_rgb(resp["result"]["content"][1]["data"].as_str().unwrap());
            assert_eq!((w, h), (320, 180));
            assert!(count_green(&rgb) > 50_000);
            drop(client);
        };
        let (served, ()) = tokio::join!(run, drive);
        served.unwrap();
    }
}

#[tokio::test]
async fn wait_still_settles_on_identical_frames_ignores_masked_changes_and_times_out_when_changing() {
    let display = synthetic_display(320, 180);

    // 1. Transitions red -> blue -> green -> green... and returns the settled green PNG.
    {
        let mut frames = vec![
            solid_rgba(320, 180, RED),  // opening
            solid_rgba(320, 180, RED),  // wait_still baseline
            solid_rgba(320, 180, BLUE), // changed
        ];
        frames.extend(vec![solid_rgba(320, 180, GREEN); 20]);
        let (opts, _, _) =
            with_synthetic_frames(mcp_options(&["--allow-control", "--dry-run"]), display.clone(), frames, true);
        let (mut client, input) = duplex(131072);
        let (output, response) = duplex(131072);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {
                            "steps": [
                                {"kind": "key", "key": "Return"},
                                {"kind": "wait_still", "quiet_ms": 40, "timeout_ms": 2000}
                            ]
                        }
                    }
                }),
            )
            .await;
            let resp = read(&mut lines).await;
            assert_eq!(resp["result"]["isError"], false, "{resp}");
            let data = &resp["result"]["structuredContent"];
            assert_eq!(data["outcome"], "finished");
            assert_eq!(data["executed_steps"], 2);
            let (_, _, rgb) = decode_png_rgb(resp["result"]["content"][1]["data"].as_str().unwrap());
            assert!(count_green(&rgb) > 50_000, "final PNG must be the settled green frame");
            drop(client);
        };
        let (served, ()) = tokio::join!(run, drive);
        served.unwrap();
    }

    // 2. Changes strictly inside a masked region do not prevent wait_still from settling (no timing leak).
    {
        let frames: Vec<Vec<u8>> = (0..20)
            .map(|i| {
                let changing = [(i * 13 % 255) as u8, ((i * 53 + 10) % 255) as u8, 255, 255];
                split_rgba(320, 180, changing, GREEN)
            })
            .collect();
        let (opts, _, _) = with_synthetic_frames(
            mcp_options(&["--allow-control", "--dry-run", "--mask-region", "0,0,0.5,1"]),
            display.clone(),
            frames,
            true,
        );
        let (mut client, input) = duplex(131072);
        let (output, response) = duplex(131072);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {"steps": [{"kind": "wait_still", "quiet_ms": 40, "timeout_ms": 1000}]}
                    }
                }),
            )
            .await;
            let resp = read(&mut lines).await;
            assert_eq!(resp["result"]["isError"], false, "masked-only changes must not disturb wait_still: {resp}");
            drop(client);
        };
        let (served, ()) = tokio::join!(run, drive);
        served.unwrap();
    }

    // 3. Continuously changing visible frames cause wait_still to time out and stop before later steps.
    {
        let frames: Vec<Vec<u8>> = (0..40).map(|i| solid_rgba(320, 180, [(i * 7 % 255) as u8, 10, 20, 255])).collect();
        let (opts, _, _) =
            with_synthetic_frames(mcp_options(&["--allow-control", "--dry-run"]), display.clone(), frames, true);
        let (mut client, input) = duplex(131072);
        let (output, response) = duplex(131072);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {
                            "steps": [
                                {"kind": "wait_still", "quiet_ms": 40, "timeout_ms": 80},
                                {"kind": "key", "key": "Return"}
                            ]
                        }
                    }
                }),
            )
            .await;
            let resp = read(&mut lines).await;
            assert_eq!(resp["result"]["isError"], true);
            let data = &resp["result"]["structuredContent"];
            assert_eq!(data["outcome"], "error");
            assert_eq!(data["executed_steps"], 1, "must stop on wait_still timeout before key step");
            assert_eq!(data["failed_steps"], 1);
            assert!(data["steps"][0]["error"].as_str().unwrap().contains("80 ms"));
            drop(client);
        };
        let (served, ()) = tokio::join!(run, drive);
        served.unwrap();
    }
}

#[tokio::test]
async fn cancellation_timeout_and_eof_interrupt_waits_wait_still_and_later_steps() {
    let display = synthetic_display(320, 180);

    // 1. notifications/cancelled interrupts wait and skips later steps.
    for mode in ["cancel-wait", "timeout-wait", "eof-wait", "cancel-wait-still"] {
        let frames: Vec<Vec<u8>> = if mode == "cancel-wait-still" {
            (0..200).map(|i| solid_rgba(320, 180, [(i * 11 % 255) as u8, 20, 30, 255])).collect()
        } else {
            vec![]
        };
        let flags: &[&str] = if mode == "cancel-wait-still" {
            &["--allow-control", "--dry-run"]
        } else {
            &["--allow-control", "--dry-run", "--no-video"]
        };
        let (opts, _, _) = with_synthetic_frames(mcp_options(flags), display.clone(), frames, true);
        let (mut client, input) = duplex(131072);
        let (output, response) = duplex(131072);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            let mut arguments = if mode == "cancel-wait-still" {
                json!({
                    "steps": [
                        {"kind": "wait_still", "quiet_ms": 5000, "timeout_ms": 30000},
                        {"kind": "key", "key": "Return"}
                    ]
                })
            } else {
                json!({
                    "steps": [
                        {"kind": "wait", "ms": 30000},
                        {"kind": "key", "key": "Return"}
                    ]
                })
            };
            if mode == "timeout-wait" {
                arguments["timeout_secs"] = json!(0.08);
            }
            let start = Instant::now();
            send(
                &mut client,
                json!({
                    "id": "ctrl",
                    "method": "tools/call",
                    "params": {"name": "control", "arguments": arguments, "_meta": {"progressToken": "p"}}
                }),
            )
            .await;
            // Wait for progress notification showing the long step started.
            loop {
                let msg = read(&mut lines).await;
                if msg["method"] == "notifications/progress"
                    && msg["params"]["message"].as_str().is_some_and(|m| m.starts_with("starting step 1/2"))
                {
                    break;
                }
            }
            if mode == "cancel-wait" || mode == "cancel-wait-still" {
                // While busy, a second control or skydive_task call must return Session busy.
                send(
                    &mut client,
                    json!({"id":"busy1","method":"tools/call","params":{"name":"skydive_task","arguments":{"prompt":"hi"}}}),
                )
                .await;
                assert_eq!(read(&mut lines).await["error"]["message"], "Session busy");
                send(
                    &mut client,
                    json!({"id":"busy2","method":"tools/call","params":{"name":"control","arguments":{"steps":[{"kind":"wait","ms":1}]}}}),
                )
                .await;
                assert_eq!(read(&mut lines).await["error"]["message"], "Session busy");
                // opendyv_privacy_status works mid-control and shows session_active: true.
                send(&mut client, json!({"id":"ps","method":"tools/call","params":{"name":"opendyv_privacy_status"}}))
                    .await;
                let ps = read(&mut lines).await;
                assert_eq!(ps["result"]["structuredContent"]["session_active"], true);

                send(&mut client, json!({"method":"notifications/cancelled","params":{"requestId":"ctrl"}})).await;
            } else if mode == "eof-wait" {
                client.shutdown().await.unwrap();
            }

            let resp = loop {
                let msg = read(&mut lines).await;
                if msg["id"] == "ctrl" {
                    break msg;
                }
            };
            assert!(start.elapsed() < Duration::from_secs(5), "{mode} took too long: {:?}", start.elapsed());
            assert_eq!(resp["result"]["isError"], true, "{mode}: {resp}");
            assert_eq!(resp["result"]["content"].as_array().unwrap().len(), 1, "{mode}: cancelled must emit no PNG");
            let expected = if mode == "timeout-wait" { "timeout" } else { "cancelled" };
            let data = &resp["result"]["structuredContent"];
            assert_eq!(data["outcome"], expected, "{mode}: {data}");
            assert_eq!(data["executed_steps"], 0, "{mode}: later steps must not run");
            drop(client);
        };
        let (served, ()) = timeout(WAIT, async { tokio::join!(run, drive) }).await.unwrap();
        served.unwrap();
    }
}

#[tokio::test]
async fn local_confirm_gates_elicit_in_control_and_deny_without_elicitation_or_on_decline() {
    let display = synthetic_display(320, 180);
    for (case, elicit, approve, expected_outcome, expected_error) in [
        ("approve", true, true, "finished", None),
        ("decline", true, false, "denied", Some("confirmation_denied")),
        ("unsupported", false, false, "denied", Some("confirmation_unavailable")),
    ] {
        let (mut opts, _, _) = with_synthetic_frames(
            mcp_options(&["--allow-control", "--no-video", "--confirm-on-terminal-type"]),
            display.clone(),
            vec![],
            true, // keep executor dry-run so zero real OS input occurs
        );
        opts.run.privacy.test_tracker = Some(TestTracker::new(|| {
            Ok(Box::new(StaticTracker(vec![synthetic_window(
                1,
                "org.gnome.Terminal",
                "Secret-Terminal-Title",
                (0, 0, 320, 180),
                true,
            )])))
        }));
        let (mut client, input) = duplex(16384);
        let (output, response) = duplex(16384);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, elicit).await;
            send(
                &mut client,
                json!({
                    "id": "c1",
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {
                            "steps": [
                                {"kind": "type", "text": "SYNTHETIC_SECRET_COMMAND"},
                                {"kind": "key", "key": "a"}
                            ]
                        }
                    }
                }),
            )
            .await;
            let mut elicited = false;
            loop {
                let raw = timeout(WAIT, lines.next_line()).await.unwrap().unwrap().unwrap();
                assert!(
                    !raw.contains("Secret-Terminal-Title")
                        && !raw.contains("org.gnome.Terminal")
                        && !raw.contains("SYNTHETIC_SECRET_COMMAND"),
                    "{case}: leaked sensitive detail: {raw}"
                );
                let msg: Value = serde_json::from_str(&raw).unwrap();
                if msg["method"] == "elicitation/create" {
                    elicited = true;
                    assert_eq!(msg["params"]["message"], "Allow the next action to type into a terminal?");
                    let reply = if approve {
                        json!({"id": msg["id"], "result": {"action": "accept", "content": {"approve": true}}})
                    } else {
                        json!({"id": msg["id"], "result": {"action": "decline"}})
                    };
                    send(&mut client, reply).await;
                    continue;
                }
                assert_eq!(msg["id"], "c1");
                assert_eq!(elicited, elicit);
                let data = &msg["result"]["structuredContent"];
                assert_eq!(data["outcome"], expected_outcome, "{case}: {data}");
                if let Some(err) = expected_error {
                    assert_eq!(data["executed_steps"], 1, "{case}: must stop before step 2");
                    assert_eq!(data["steps"][0]["error"], err);
                } else {
                    assert_eq!(data["executed_steps"], 2);
                    assert_eq!(msg["result"]["isError"], false);
                }
                break;
            }
            drop(client);
        };
        let (served, ()) = timeout(WAIT, async { tokio::join!(run, drive) }).await.unwrap();
        served.unwrap();
    }
}

#[tokio::test]
async fn skydive_task_blocks_control_until_it_ends() {
    let display = synthetic_display(320, 180);
    let (opts, _, _) =
        with_synthetic_frames(mcp_options(&["--allow-control", "--dry-run", "--no-video"]), display, vec![], true);
    let (started_tx, started_rx) = oneshot::channel::<()>();
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let started_tx = Arc::new(Mutex::new(Some(started_tx)));
    let release_rx = Arc::new(Mutex::new(Some(release_rx)));

    let (mut client, input) = duplex(16384);
    let (output, response) = duplex(16384);
    let mut lines = BufReader::new(response).lines();
    let run = serve_options(opts, BufReader::new(input), output, move |_, hooks, _, _| {
        let started_tx = Arc::clone(&started_tx);
        let release_rx = Arc::clone(&release_rx);
        async move {
            started_tx.lock().unwrap().take().unwrap().send(()).unwrap();
            let rx = release_rx.lock().unwrap().take().unwrap();
            let _ = rx.await;
            (hooks.observe)(crate::runner::SessionEvent::TaskFinished { seq: 1 });
            Ok(())
        }
    });
    let drive = async {
        handshake(&mut client, &mut lines, false).await;
        send(
            &mut client,
            json!({"id":"s1","method":"tools/call","params":{"name":"skydive_task","arguments":{"prompt":"go"}}}),
        )
        .await;
        started_rx.await.unwrap();
        send(
            &mut client,
            json!({"id":"c1","method":"tools/call","params":{"name":"control","arguments":{"steps":[{"kind":"wait","ms":1}]}}}),
        )
        .await;
        assert_eq!(read(&mut lines).await["error"]["message"], "Session busy");
        release_tx.send(()).unwrap();
        assert_eq!(read(&mut lines).await["id"], "s1");

        // Now control runs cleanly.
        send(
            &mut client,
            json!({"id":"c2","method":"tools/call","params":{"name":"control","arguments":{"steps":[{"kind":"wait","ms":1}]}}}),
        )
        .await;
        let resp = read(&mut lines).await;
        assert_eq!(resp["id"], "c2");
        assert_eq!(resp["result"]["isError"], false);
        assert_eq!(resp["result"]["structuredContent"]["outcome"], "finished");
        drop(client);
    };
    let (served, ()) = timeout(WAIT, async { tokio::join!(run, drive) }).await.unwrap();
    served.unwrap();
}

#[tokio::test]
async fn control_isolates_mcp_privacy_between_calls_cancels_elicitation_and_fails_closed_on_capture_error() {
    let display = synthetic_display(320, 180);

    // 1. Session isolation: call 1 sets MCP curtain + deny_hotkeys; call 2 does not inherit them while CLI locks hold.
    {
        let (opts, _, _) = with_synthetic_frames(
            mcp_options(&["--allow-control", "--dry-run", "--no-video", "--deny-hotkeys", "ctrl+q"]),
            display.clone(),
            vec![],
            true,
        );
        let (mut client, input) = duplex(16384);
        let (output, response) = duplex(16384);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {
                            "steps": [{"kind": "key", "key": "ctrl+k"}],
                            "privacy": {"curtain": true, "deny_hotkeys": ["ctrl+k"]}
                        }
                    }
                }),
            )
            .await;
            let first = read(&mut lines).await;
            assert_eq!(first["result"]["structuredContent"]["outcome"], "denied");
            assert_eq!(first["result"]["structuredContent"]["steps"][0]["error"], "curtain_active");

            // Second call has no MCP privacy additions: ctrl+k now succeeds, CLI ctrl+q stays blocked.
            send(
                &mut client,
                json!({
                    "id": 3,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {"steps": [{"kind": "key", "key": "ctrl+k"}, {"kind": "key", "key": "ctrl+q"}]}
                    }
                }),
            )
            .await;
            let second = read(&mut lines).await;
            let data = &second["result"]["structuredContent"];
            assert_eq!(data["outcome"], "denied");
            assert_eq!(data["steps"][0]["ok"], true);
            assert_eq!(data["steps"][1]["error"], "denied_hotkey");
            drop(client);
        };
        let (served, ()) = timeout(WAIT, async { tokio::join!(run, drive) }).await.unwrap();
        served.unwrap();
    }

    // 2. Cancelling while awaiting elicitation interrupts cleanly with no later steps.
    {
        let (mut opts, _, _) = with_synthetic_frames(
            mcp_options(&["--allow-control", "--no-video", "--confirm-on-terminal-type"]),
            display.clone(),
            vec![],
            true,
        );
        opts.run.privacy.test_tracker = Some(TestTracker::new(|| {
            Ok(Box::new(StaticTracker(vec![synthetic_window(
                1,
                "org.gnome.Terminal",
                "Secret-Term",
                (0, 0, 320, 180),
                true,
            )])))
        }));
        let (mut client, input) = duplex(16384);
        let (output, response) = duplex(16384);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, true).await;
            send(
                &mut client,
                json!({
                    "id": "elicit-cancel",
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {"steps": [{"kind": "type", "text": "echo hi"}, {"kind": "key", "key": "Return"}]}
                    }
                }),
            )
            .await;
            let prompt = read(&mut lines).await;
            assert_eq!(prompt["method"], "elicitation/create");
            send(&mut client, json!({"method":"notifications/cancelled","params":{"requestId":"elicit-cancel"}})).await;
            let resp = read(&mut lines).await;
            assert_eq!(resp["id"], "elicit-cancel");
            assert_eq!(resp["result"]["isError"], true);
            assert_eq!(resp["result"]["structuredContent"]["outcome"], "cancelled");
            assert_eq!(resp["result"]["structuredContent"]["executed_steps"], 0);
            drop(client);
        };
        let (served, ()) = timeout(WAIT, async { tokio::join!(run, drive) }).await.unwrap();
        served.unwrap();
    }

    // 3. Dry run simulates confirmation prompts without elicitation while still blocking denied apps.
    {
        let (mut opts, _, _) = with_synthetic_frames(
            mcp_options(&[
                "--allow-control",
                "--dry-run",
                "--no-video",
                "--confirm-on-terminal-type",
                "--deny-app",
                "org.example.SecretVault",
            ]),
            display.clone(),
            vec![],
            true,
        );
        opts.run.privacy.test_tracker = Some(TestTracker::new(|| {
            Ok(Box::new(StaticTracker(vec![
                synthetic_window(1, "org.gnome.Terminal", "Term", (0, 0, 160, 180), true),
                synthetic_window(2, "org.example.SecretVault", "Vault", (160, 0, 160, 180), false),
            ])))
        }));
        let (mut client, input) = duplex(16384);
        let (output, response) = duplex(16384);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, true).await;
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {
                            "steps": [
                                {"kind": "type", "text": "echo ok"},
                                {"kind": "click", "coordinates": "pixels", "x": 200, "y": 90}
                            ]
                        }
                    }
                }),
            )
            .await;
            let resp = read(&mut lines).await;
            assert_eq!(resp["id"], 2, "dry-run must not emit elicitation/create: {resp}");
            let data = &resp["result"]["structuredContent"];
            assert_eq!(data["outcome"], "denied");
            assert_eq!(data["steps"][0]["ok"], true);
            assert_eq!(data["steps"][1]["error"], "denied_app");
            drop(client);
        };
        let (served, ()) = timeout(WAIT, async { tokio::join!(run, drive) }).await.unwrap();
        served.unwrap();
    }

    // 4. Screen capture open failure refuses before executing step 0 and returns no PNG.
    {
        let mut opts = mcp_options(&["--allow-control", "--dry-run"]);
        opts.run.privacy.preferences = Some(Preferences::default());
        let disp = display.clone();
        opts.test_control = Some(Arc::new(TestControlBackend {
            display: Some(Arc::new(move |_, _| Ok((None, disp.clone())))),
            capture: Some(Arc::new(|_, _, _, _| Err(PlatformError::Capture("portal screen-cast denied".into())))),
            force_executor_dry_run: true,
            zero_settle: true,
            ..Default::default()
        }));
        let (mut client, input) = duplex(8192);
        let (output, response) = duplex(8192);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({"id":2,"method":"tools/call","params":{"name":"control","arguments":{"steps":[{"kind":"key","key":"a"}]}}}),
            )
            .await;
            let resp = read(&mut lines).await;
            assert_eq!(resp["result"]["isError"], true);
            assert_eq!(resp["result"]["content"].as_array().unwrap().len(), 1);
            assert_eq!(resp["result"]["structuredContent"]["executed_steps"], 0);
            drop(client);
        };
        let (served, ()) = timeout(WAIT, async { tokio::join!(run, drive) }).await.unwrap();
        served.unwrap();
    }
}

#[tokio::test]
async fn type_errors_never_echo_typed_text_on_preflight_or_execution() {
    let display = synthetic_display(320, 180);

    // 1. Preflight validation error from backend (e.g. Wayland EIS unreachable character) must not echo text.
    {
        let mut opts = mcp_options(&["--allow-control", "--dry-run", "--no-video"]);
        opts.run.privacy.preferences = Some(Preferences::default());
        let disp = display.clone();
        opts.test_control = Some(Arc::new(TestControlBackend {
            display: Some(Arc::new(move |_, _| Ok((None, disp.clone())))),
            validate_text: Some(Arc::new(|text| {
                Err(PlatformError::Input(format!("key '§' is not reachable in active XKB layout group 0 ({text})")))
            })),
            force_executor_dry_run: true,
            zero_settle: true,
            ..Default::default()
        }));
        let (mut client, input) = duplex(8192);
        let (output, response) = duplex(8192);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {
                            "steps": [
                                {"kind": "key", "key": "a"},
                                {"kind": "type", "text": "SECRET_PREFLIGHT_§_99"}
                            ]
                        }
                    }
                }),
            )
            .await;
            let raw = timeout(WAIT, lines.next_line()).await.unwrap().unwrap().unwrap();
            assert!(!raw.contains("SECRET_PREFLIGHT") && !raw.contains('§'), "preflight error echoed text: {raw}");
            let resp: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(resp["result"]["isError"], true);
            let data = &resp["result"]["structuredContent"];
            assert_eq!(data["outcome"], "error");
            assert_eq!(data["executed_steps"], 0, "preflight failure must stop before step 0");
            assert_eq!(data["error"], "cannot type requested text on this input backend");
            drop(client);
        };
        let (served, ()) = timeout(WAIT, async { tokio::join!(run, drive) }).await.unwrap();
        served.unwrap();
    }

    // 2. Execution failure on a `type` step must return a fixed text-independent error and stop before step 2.
    {
        let mut opts = mcp_options(&["--allow-control", "--dry-run", "--no-video"]);
        opts.run.privacy.preferences = Some(Preferences::default());
        let disp = display.clone();
        opts.test_control = Some(Arc::new(TestControlBackend {
            display: Some(Arc::new(move |_, _| Ok((None, disp.clone())))),
            fail_execute: Some(Arc::new(|cmd| {
                if cmd.kind == CommandKind::Text {
                    Some(format!(
                        "cannot type unshifted character 'X' literally while Shift is held ({})",
                        cmd.text.as_deref().unwrap_or_default()
                    ))
                } else {
                    None
                }
            })),
            force_executor_dry_run: true,
            zero_settle: true,
            ..Default::default()
        }));
        let (mut client, input) = duplex(8192);
        let (output, response) = duplex(8192);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {
                            "steps": [
                                {"kind": "type", "text": "SECRET_EXEC_TOKEN_42"},
                                {"kind": "key", "key": "Return"}
                            ]
                        }
                    }
                }),
            )
            .await;
            let raw = timeout(WAIT, lines.next_line()).await.unwrap().unwrap().unwrap();
            assert!(
                !raw.contains("SECRET_EXEC_TOKEN_42") && !raw.contains("unshifted character"),
                "type execution error echoed text: {raw}"
            );
            let resp: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(resp["result"]["isError"], true);
            let data = &resp["result"]["structuredContent"];
            assert_eq!(data["outcome"], "error");
            assert_eq!(data["executed_steps"], 1);
            assert_eq!(data["steps"][0]["error"], "text input failed");
            assert_eq!(data["steps"][0]["line"], "1. type: failed (text input failed)");
            drop(client);
        };
        let (served, ()) = timeout(WAIT, async { tokio::join!(run, drive) }).await.unwrap();
        served.unwrap();
    }
}

#[tokio::test]
async fn click_coordinates_disambiguate_origin_pixels_from_normalized_and_validate_bounds() {
    let display = synthetic_display(320, 180);

    // 1. Both video and --no-video resolve pixel (1, 1) inside top-left spotlight (0,0,0.1,0.1),
    //    while normalized (1, 1) resolves to bottom-right and is refused with outside_geofence.
    for no_video in [false, true] {
        let flags: Vec<&str> = if no_video {
            vec!["--allow-control", "--dry-run", "--no-video", "--spotlight", "0,0,0.1,0.1"]
        } else {
            vec!["--allow-control", "--dry-run", "--spotlight", "0,0,0.1,0.1"]
        };
        let frames = if no_video { vec![] } else { vec![solid_rgba(320, 180, GREEN); 4] };
        let (opts, _, _) = with_synthetic_frames(mcp_options(&flags), display.clone(), frames, true);
        let (mut client, input) = duplex(131072);
        let (output, response) = duplex(131072);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            // Origin-adjacent pixel clicks all land in top-left spotlight and succeed.
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {
                            "steps": [
                                {"kind": "click", "coordinates": "pixels", "x": 0, "y": 0},
                                {"kind": "click", "coordinates": "pixels", "x": 1, "y": 1},
                                {"kind": "click", "coordinates": "pixels", "x": 0, "y": 1},
                                {"kind": "click", "coordinates": "pixels", "x": 1, "y": 0}
                            ]
                        }
                    }
                }),
            )
            .await;
            let ok = read(&mut lines).await;
            assert_eq!(ok["result"]["isError"], false, "no_video={no_video}: {ok}");
            assert_eq!(ok["result"]["structuredContent"]["executed_steps"], 4);

            // Explicit normalized (1, 1) targets the far corner and is blocked by the top-left spotlight.
            send(
                &mut client,
                json!({
                    "id": 3,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {
                            "steps": [{"kind": "click", "coordinates": "normalized", "x": 1, "y": 1}]
                        }
                    }
                }),
            )
            .await;
            let denied = read(&mut lines).await;
            assert_eq!(denied["result"]["isError"], true, "no_video={no_video}: {denied}");
            assert_eq!(denied["result"]["structuredContent"]["steps"][0]["error"], "outside_geofence");

            // Out-of-bounds pixel (320, 10) or (10, 180) fails before executing step 0.
            for (req_id, x, y) in [(4, 320, 10), (5, 10, 180)] {
                send(
                    &mut client,
                    json!({
                        "id": req_id,
                        "method": "tools/call",
                        "params": {
                            "name": "control",
                            "arguments": {
                                "steps": [
                                    {"kind": "key", "key": "a"},
                                    {"kind": "click", "coordinates": "pixels", "x": x, "y": y}
                                ]
                            }
                        }
                    }),
                )
                .await;
                let oob = read(&mut lines).await;
                assert_eq!(oob["result"]["isError"], true, "no_video={no_video}: {oob}");
                let data = &oob["result"]["structuredContent"];
                assert_eq!(data["outcome"], "error");
                assert_eq!(data["executed_steps"], 0, "out-of-bounds pixel click must fail before step 0");
                assert!(data["error"].as_str().unwrap().contains("320x180"), "{data}");
            }
            drop(client);
        };
        let (served, ()) = timeout(WAIT, async { tokio::join!(run, drive) }).await.unwrap();
        served.unwrap();
    }

    // 2. Downscaled picture (640x360 display, --max-width 320 -> 320x180 PNG) validates pixel bounds
    //    against the 320x180 PNG and maps (1, 1) to top-left rather than bottom-right.
    {
        let big = synthetic_display(640, 360);
        let (opts, _, _) = with_synthetic_frames(
            mcp_options(&["--allow-control", "--dry-run", "--max-width", "320", "--spotlight", "0,0,0.1,0.1"]),
            big,
            vec![solid_rgba(640, 360, GREEN); 4],
            true,
        );
        let (mut client, input) = duplex(131072);
        let (output, response) = duplex(131072);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {"steps": [{"kind": "click", "coordinates": "pixels", "x": 1, "y": 1}]}
                    }
                }),
            )
            .await;
            let ok = read(&mut lines).await;
            assert_eq!(ok["result"]["isError"], false, "{ok}");

            send(
                &mut client,
                json!({
                    "id": 3,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {"steps": [{"kind": "click", "coordinates": "pixels", "x": 320, "y": 10}]}
                    }
                }),
            )
            .await;
            let oob = read(&mut lines).await;
            assert_eq!(oob["result"]["isError"], true);
            assert!(oob["result"]["structuredContent"]["error"].as_str().unwrap().contains("320x180"));
            drop(client);
        };
        let (served, ()) = timeout(WAIT, async { tokio::join!(run, drive) }).await.unwrap();
        served.unwrap();
    }

    // 3. App Lens (140x140 at (160, 20) on 320x180) resolves pixel (1, 1) to unmasked (161, 21),
    //    normalized (1, 1) to masked (299, 159), and rejects pixel (140, 10) as out of bounds.
    {
        let frame = box_rgba(320, 180, MAGENTA, (160, 20, 300, 160), GREEN);
        let (mut opts, _, _) = with_synthetic_frames(
            mcp_options(&[
                "--allow-control",
                "--dry-run",
                "--app-lens",
                "org.example.Editor",
                "--mask-region",
                "0.8,0,0.2,1",
            ]),
            display.clone(),
            vec![frame; 6],
            true,
        );
        opts.run.privacy.test_tracker = Some(TestTracker::new(|| {
            Ok(Box::new(StaticTracker(vec![synthetic_window(
                1,
                "org.example.Editor",
                "Notes",
                (160, 20, 140, 140),
                true,
            )])))
        }));
        let (mut client, input) = duplex(131072);
        let (output, response) = duplex(131072);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {"steps": [{"kind": "click", "coordinates": "pixels", "x": 1, "y": 1}]}
                    }
                }),
            )
            .await;
            let ok = read(&mut lines).await;
            assert_eq!(ok["result"]["isError"], false, "lens pixel (1,1) should land at unmasked (161,21): {ok}");

            send(
                &mut client,
                json!({
                    "id": 3,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {"steps": [{"kind": "click", "coordinates": "normalized", "x": 1, "y": 1}]}
                    }
                }),
            )
            .await;
            let masked = read(&mut lines).await;
            assert_eq!(masked["result"]["structuredContent"]["steps"][0]["error"], "masked_region");

            send(
                &mut client,
                json!({
                    "id": 4,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {"steps": [{"kind": "click", "coordinates": "pixels", "x": 140, "y": 10}]}
                    }
                }),
            )
            .await;
            let oob = read(&mut lines).await;
            assert_eq!(oob["result"]["isError"], true);
            assert!(
                oob["result"]["structuredContent"]["steps"][0]["error"].as_str().unwrap().contains("140x140"),
                "{oob}"
            );
            drop(client);
        };
        let (served, ()) = timeout(WAIT, async { tokio::join!(run, drive) }).await.unwrap();
        served.unwrap();
    }
}

#[tokio::test]
async fn wait_still_enforces_timeout_on_stalled_and_late_identical_captures() {
    let display = synthetic_display(320, 180);

    // 1. Stalled capture during polling (simulating 5s PipeWire wait) aborts at timeout_ms and does not succeed.
    {
        let (mut opts, _, _) = with_synthetic_frames(
            mcp_options(&["--allow-control", "--dry-run"]),
            display.clone(),
            vec![solid_rgba(320, 180, GREEN); 6],
            true,
        );
        let mut backend = (*opts.test_control.take().unwrap()).clone();
        backend.capture_delay = Some(Arc::new(|idx, cancel| {
            if idx >= 2 {
                for _ in 0..500 {
                    if cancel.load(Ordering::Acquire) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }));
        opts.test_control = Some(Arc::new(backend));
        let (mut client, input) = duplex(131072);
        let (output, response) = duplex(131072);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            let start = Instant::now();
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {
                            "steps": [
                                {"kind": "wait_still", "quiet_ms": 40, "timeout_ms": 80},
                                {"kind": "key", "key": "Return"}
                            ]
                        }
                    }
                }),
            )
            .await;
            let resp = read(&mut lines).await;
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "stalled capture exceeded timeout: {:?}",
                start.elapsed()
            );
            assert_eq!(resp["result"]["isError"], true, "{resp}");
            assert_eq!(
                resp["result"]["content"].as_array().unwrap().len(),
                1,
                "stalled polling timeout must omit stale PNG"
            );
            let data = &resp["result"]["structuredContent"];
            assert!(data.get("image").is_none());
            assert_eq!(data["outcome"], "error");
            assert_eq!(data["executed_steps"], 1);
            assert!(data["steps"][0]["error"].as_str().unwrap().contains("80 ms"), "{data}");
            drop(client);
        };
        let (served, ()) = timeout(WAIT, async { tokio::join!(run, drive) }).await.unwrap();
        served.unwrap();
    }

    // 2. A delayed identical frame arriving past timeout_ms must still time out, never report success.
    {
        let (mut opts, _, _) = with_synthetic_frames(
            mcp_options(&["--allow-control", "--dry-run"]),
            display.clone(),
            vec![solid_rgba(320, 180, GREEN); 6],
            true,
        );
        let mut backend = (*opts.test_control.take().unwrap()).clone();
        backend.capture_delay = Some(Arc::new(|idx, _| {
            if idx == 2 {
                std::thread::sleep(Duration::from_millis(120));
            }
        }));
        opts.test_control = Some(Arc::new(backend));
        let (mut client, input) = duplex(131072);
        let (output, response) = duplex(131072);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {"steps": [{"kind": "wait_still", "quiet_ms": 30, "timeout_ms": 60}]}
                    }
                }),
            )
            .await;
            let resp = read(&mut lines).await;
            assert_eq!(resp["result"]["isError"], true, "late identical frame must not pass wait_still: {resp}");
            assert_eq!(
                resp["result"]["content"].as_array().unwrap().len(),
                1,
                "late polling timeout must omit stale PNG"
            );
            let data = &resp["result"]["structuredContent"];
            assert!(data.get("image").is_none());
            assert_eq!(data["outcome"], "error");
            assert!(data["steps"][0]["error"].as_str().unwrap().contains("60 ms"), "{data}");
            drop(client);
        };
        let (served, ()) = timeout(WAIT, async { tokio::join!(run, drive) }).await.unwrap();
        served.unwrap();
    }

    // 3. Stalled capture during the baseline capture of wait_still bounds cleanly and omits stale PNG.
    {
        let (mut opts, _, _) = with_synthetic_frames(
            mcp_options(&["--allow-control", "--dry-run"]),
            display.clone(),
            vec![solid_rgba(320, 180, GREEN); 6],
            true,
        );
        let mut backend = (*opts.test_control.take().unwrap()).clone();
        backend.capture_delay = Some(Arc::new(|idx, cancel| {
            if idx >= 1 {
                for _ in 0..500 {
                    if cancel.load(Ordering::Acquire) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }));
        opts.test_control = Some(Arc::new(backend));
        let (mut client, input) = duplex(131072);
        let (output, response) = duplex(131072);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            let start = Instant::now();
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {"steps": [{"kind": "wait_still", "quiet_ms": 40, "timeout_ms": 80}]}
                    }
                }),
            )
            .await;
            let resp = read(&mut lines).await;
            assert!(start.elapsed() < Duration::from_secs(2), "baseline stall exceeded timeout: {:?}", start.elapsed());
            assert_eq!(resp["result"]["isError"], true, "{resp}");
            assert_eq!(resp["result"]["content"].as_array().unwrap().len(), 1, "baseline timeout must omit stale PNG");
            let data = &resp["result"]["structuredContent"];
            assert_eq!(data["outcome"], "error");
            assert!(data["steps"][0]["error"].as_str().unwrap().contains("80 ms"), "{data}");
            drop(client);
        };
        let (served, ()) = timeout(WAIT, async { tokio::join!(run, drive) }).await.unwrap();
        served.unwrap();
    }
}

struct DynamicTracker(Arc<Mutex<Vec<WindowInfo>>>);

impl WindowTracker for DynamicTracker {
    fn capability(&self) -> WindowTrackingCapability {
        WindowTrackingCapability::Full
    }

    fn query(&self) -> Result<WindowQuery, String> {
        Ok(WindowQuery {
            taken_at: std::time::Instant::now(),
            capability: WindowTrackingCapability::Full,
            windows: self.0.lock().unwrap().clone(),
            shown_workspaces: Vec::new(),
            focus_known: true,
            popups_known: true,
        })
    }
}

#[tokio::test]
async fn app_lens_refreshes_geometry_before_subsequent_clicks_and_fails_closed_when_hidden_or_shrunk() {
    let display = synthetic_display(320, 180);

    // 1. After step 1 moves/maximizes the lensed window from (160,20,140,140) to (0,0,320,180),
    //    step 3 click at pixel (10,10) must map from the refreshed (0,0) origin into the masked
    //    left half (0,0,0.5,1) instead of using the stale (160,20) origin.
    {
        let windows =
            Arc::new(Mutex::new(vec![synthetic_window(1, "org.example.Editor", "Notes", (160, 20, 140, 140), true)]));
        let (mut opts, _, _) = with_synthetic_frames(
            mcp_options(&[
                "--allow-control",
                "--dry-run",
                "--app-lens",
                "org.example.Editor",
                "--mask-region",
                "0,0,0.5,1",
            ]),
            display.clone(),
            vec![solid_rgba(320, 180, GREEN); 8],
            true,
        );
        let mut backend = (*opts.test_control.take().unwrap()).clone();
        let moved = Arc::clone(&windows);
        backend.fail_execute = Some(Arc::new(move |cmd| {
            if cmd.kind == CommandKind::Press {
                *moved.lock().unwrap() =
                    vec![synthetic_window(1, "org.example.Editor", "Notes", (0, 0, 320, 180), true)];
            }
            None
        }));
        opts.test_control = Some(Arc::new(backend));
        let tracker_windows = Arc::clone(&windows);
        opts.run.privacy.test_tracker =
            Some(TestTracker::new(move || Ok(Box::new(DynamicTracker(Arc::clone(&tracker_windows))))));

        let (mut client, input) = duplex(131072);
        let (output, response) = duplex(131072);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {
                            "steps": [
                                {"kind": "key", "key": "F11"},
                                {"kind": "wait", "ms": 1},
                                {"kind": "click", "coordinates": "pixels", "x": 10, "y": 10}
                            ]
                        }
                    }
                }),
            )
            .await;
            let resp = read(&mut lines).await;
            let data = &resp["result"]["structuredContent"];
            assert_eq!(data["outcome"], "denied", "refreshed lens origin must hit masked left half: {data}");
            assert_eq!(data["executed_steps"], 3);
            assert_eq!(data["steps"][2]["error"], "masked_region");
            drop(client);
        };
        let (served, ()) = timeout(WAIT, async { tokio::join!(run, drive) }).await.unwrap();
        served.unwrap();
    }

    // 2. If step 1 hides/closes the lensed window, step 2 click refreshes the lens to paused
    //    and fails closed with lens_paused.
    {
        let windows =
            Arc::new(Mutex::new(vec![synthetic_window(1, "org.example.Editor", "Notes", (160, 20, 140, 140), true)]));
        let (mut opts, _, _) = with_synthetic_frames(
            mcp_options(&["--allow-control", "--dry-run", "--app-lens", "org.example.Editor"]),
            display.clone(),
            vec![solid_rgba(320, 180, GREEN); 8],
            true,
        );
        let mut backend = (*opts.test_control.take().unwrap()).clone();
        let closed = Arc::clone(&windows);
        backend.fail_execute = Some(Arc::new(move |cmd| {
            if cmd.kind == CommandKind::Press {
                closed.lock().unwrap().clear();
            }
            None
        }));
        opts.test_control = Some(Arc::new(backend));
        let tracker_windows = Arc::clone(&windows);
        opts.run.privacy.test_tracker =
            Some(TestTracker::new(move || Ok(Box::new(DynamicTracker(Arc::clone(&tracker_windows))))));

        let (mut client, input) = duplex(131072);
        let (output, response) = duplex(131072);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {
                            "steps": [
                                {"kind": "key", "key": "Escape"},
                                {"kind": "click", "coordinates": "pixels", "x": 10, "y": 10}
                            ]
                        }
                    }
                }),
            )
            .await;
            let resp = read(&mut lines).await;
            let data = &resp["result"]["structuredContent"];
            assert_eq!(data["outcome"], "denied", "closed lens window must pause before clicking: {data}");
            assert_eq!(data["steps"][1]["error"], "lens_paused");
            drop(client);
        };
        let (served, ()) = timeout(WAIT, async { tokio::join!(run, drive) }).await.unwrap();
        served.unwrap();
    }

    // 3. If step 1 shrinks the lensed window from 140x140 to 80x80, step 2 pixel click at (100,50)
    //    is rejected against the refreshed 80x80 bounds.
    {
        let windows =
            Arc::new(Mutex::new(vec![synthetic_window(1, "org.example.Editor", "Notes", (160, 20, 140, 140), true)]));
        let (mut opts, _, _) = with_synthetic_frames(
            mcp_options(&["--allow-control", "--dry-run", "--app-lens", "org.example.Editor"]),
            display.clone(),
            vec![solid_rgba(320, 180, GREEN); 8],
            true,
        );
        let mut backend = (*opts.test_control.take().unwrap()).clone();
        let shrunk = Arc::clone(&windows);
        backend.fail_execute = Some(Arc::new(move |cmd| {
            if cmd.kind == CommandKind::Press {
                *shrunk.lock().unwrap() =
                    vec![synthetic_window(1, "org.example.Editor", "Notes", (160, 20, 80, 80), true)];
            }
            None
        }));
        opts.test_control = Some(Arc::new(backend));
        let tracker_windows = Arc::clone(&windows);
        opts.run.privacy.test_tracker =
            Some(TestTracker::new(move || Ok(Box::new(DynamicTracker(Arc::clone(&tracker_windows))))));

        let (mut client, input) = duplex(131072);
        let (output, response) = duplex(131072);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {
                            "steps": [
                                {"kind": "key", "key": "a"},
                                {"kind": "click", "coordinates": "pixels", "x": 100, "y": 50}
                            ]
                        }
                    }
                }),
            )
            .await;
            let resp = read(&mut lines).await;
            let data = &resp["result"]["structuredContent"];
            assert_eq!(data["outcome"], "error", "{data}");
            assert!(data["steps"][1]["error"].as_str().unwrap().contains("80x80"), "{data}");
            drop(client);
        };
        let (served, ()) = timeout(WAIT, async { tokio::join!(run, drive) }).await.unwrap();
        served.unwrap();
    }
}

#[tokio::test]
async fn ghost_startup_cancellation_awaits_in_progress_start_and_teardown() {
    // 1. Cancellation already set before starting skips both start and stop.
    {
        let (_cancel_tx, mut cancel_rx) = watch::channel(true);
        let started = Arc::new(AtomicUsize::new(0));
        let stopped = Arc::new(AtomicUsize::new(0));
        let s = Arc::clone(&started);
        let st = Arc::clone(&stopped);
        let res = start_ghost_cancellable(
            &mut cancel_rx,
            async move {
                s.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            move |_| async move {
                st.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .await
        .unwrap();
        assert!(res.is_none());
        assert_eq!(started.load(Ordering::SeqCst), 0);
        assert_eq!(stopped.load(Ordering::SeqCst), 0);
    }

    // 2. Cancellation arriving mid-startup awaits both startup completion and teardown before returning.
    {
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let (start_entered_tx, start_entered_rx) = oneshot::channel::<()>();
        let (start_finish_tx, start_finish_rx) = oneshot::channel::<()>();
        let (stop_entered_tx, stop_entered_rx) = oneshot::channel::<()>();
        let (stop_finish_tx, stop_finish_rx) = oneshot::channel::<()>();
        let stopped = Arc::new(AtomicUsize::new(0));
        let stopped_flag = Arc::clone(&stopped);

        let mut task = tokio::spawn(async move {
            start_ghost_cancellable(
                &mut cancel_rx,
                async move {
                    let _ = start_entered_tx.send(());
                    let _ = start_finish_rx.await;
                    Ok(42usize)
                },
                move |desktop| async move {
                    assert_eq!(desktop, 42);
                    let _ = stop_entered_tx.send(());
                    let _ = stop_finish_rx.await;
                    stopped_flag.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            )
            .await
        });

        start_entered_rx.await.unwrap();
        cancel_tx.send_replace(true);
        tokio::task::yield_now().await;
        assert!(!task.is_finished(), "must not return before in-progress ghost startup completes");

        start_finish_tx.send(()).unwrap();
        stop_entered_rx.await.unwrap();
        tokio::task::yield_now().await;
        assert!(!task.is_finished(), "must not return before ghost teardown finishes");

        stop_finish_tx.send(()).unwrap();
        let res = timeout(WAIT, &mut task).await.unwrap().unwrap().unwrap();
        assert!(res.is_none());
        assert_eq!(stopped.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn app_lens_click_waits_for_production_settle_and_handles_delayed_geometry_and_refresh_failure() {
    let display = synthetic_display(320, 180);

    // 1. Delayed maximize after step 1 during production FOCUS_SETTLE (50 ms) into an overlapping
    //    larger window (0,0,320,180) covering old (160,20,140,140). Both pixel and normalized clicks
    //    must wait for settle, refresh against the new origin, and hit the masked left half instead
    //    of dispatching against stale (160,20).
    for (mode, click_step) in [
        ("pixels", json!({"kind": "click", "coordinates": "pixels", "x": 10, "y": 10})),
        ("normalized", json!({"kind": "click", "coordinates": "normalized", "x": 0.1, "y": 0.1})),
    ] {
        let windows =
            Arc::new(Mutex::new(vec![synthetic_window(1, "org.example.Editor", "Notes", (160, 20, 140, 140), true)]));
        let (mut opts, _, _) = with_synthetic_frames(
            mcp_options(&[
                "--allow-control",
                "--dry-run",
                "--app-lens",
                "org.example.Editor",
                "--mask-region",
                "0,0,0.5,1",
            ]),
            display.clone(),
            vec![solid_rgba(320, 180, GREEN); 8],
            true,
        );
        let mut backend = (*opts.test_control.take().unwrap()).clone();
        backend.zero_settle = false; // enable production FOCUS_SETTLE (50 ms)
        let moved = Arc::clone(&windows);
        backend.fail_execute = Some(Arc::new(move |cmd| {
            if cmd.kind == CommandKind::Press {
                let moved = Arc::clone(&moved);
                std::thread::spawn(move || {
                    // Delayed geometry change arriving after an immediate capture would finish,
                    // but before production FOCUS_SETTLE (50 ms) completes.
                    std::thread::sleep(Duration::from_millis(20));
                    *moved.lock().unwrap() =
                        vec![synthetic_window(1, "org.example.Editor", "Notes", (0, 0, 320, 180), true)];
                });
            }
            None
        }));
        opts.test_control = Some(Arc::new(backend));
        let tracker_windows = Arc::clone(&windows);
        opts.run.privacy.test_tracker =
            Some(TestTracker::new(move || Ok(Box::new(DynamicTracker(Arc::clone(&tracker_windows))))));

        let (mut client, input) = duplex(131072);
        let (output, response) = duplex(131072);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {
                            "steps": [
                                {"kind": "key", "key": "F11"},
                                click_step
                            ]
                        }
                    }
                }),
            )
            .await;
            let resp = read(&mut lines).await;
            let data = &resp["result"]["structuredContent"];
            assert_eq!(
                data["outcome"], "denied",
                "{mode}: delayed maximize during FOCUS_SETTLE must map to masked left half: {data}"
            );
            assert_eq!(data["executed_steps"], 2);
            assert_eq!(data["steps"][1]["error"], "masked_region", "{mode}: {data}");
            drop(client);
        };
        let (served, ()) = timeout(WAIT, async { tokio::join!(run, drive) }).await.unwrap();
        served.unwrap();
    }

    // 2. Capture refresh failure before an App Lens click fails closed with zero click dispatched
    //    and omits the broken PNG.
    {
        let (mut opts, _, _) = with_synthetic_frames(
            mcp_options(&["--allow-control", "--dry-run", "--app-lens", "org.example.Editor"]),
            display.clone(),
            vec![solid_rgba(320, 180, GREEN); 1], // only opening frame; pre-click refresh fails
            true,
        );
        let click_attempts = Arc::new(AtomicUsize::new(0));
        let mut backend = (*opts.test_control.take().unwrap()).clone();
        backend.zero_settle = false;
        let seen_clicks = Arc::clone(&click_attempts);
        backend.fail_execute = Some(Arc::new(move |cmd| {
            if cmd.kind == CommandKind::Click {
                seen_clicks.fetch_add(1, Ordering::SeqCst);
            }
            None
        }));
        opts.test_control = Some(Arc::new(backend));
        opts.run.privacy.test_tracker = Some(TestTracker::new(|| {
            Ok(Box::new(StaticTracker(vec![synthetic_window(
                1,
                "org.example.Editor",
                "Notes",
                (160, 20, 140, 140),
                true,
            )])))
        }));

        let (mut client, input) = duplex(131072);
        let (output, response) = duplex(131072);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, false).await;
            send(
                &mut client,
                json!({
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {
                            "steps": [
                                {"kind": "key", "key": "a"},
                                {"kind": "click", "coordinates": "pixels", "x": 10, "y": 10}
                            ]
                        }
                    }
                }),
            )
            .await;
            let resp = read(&mut lines).await;
            assert_eq!(resp["result"]["isError"], true);
            assert_eq!(resp["result"]["content"].as_array().unwrap().len(), 1, "broken refresh must omit PNG");
            let data = &resp["result"]["structuredContent"];
            assert_eq!(data["outcome"], "error");
            assert_eq!(data["steps"][1]["ok"], false);
            assert_eq!(click_attempts.load(Ordering::SeqCst), 0, "refresh failure must prevent click dispatch");
            drop(client);
        };
        let (served, ()) = timeout(WAIT, async { tokio::join!(run, drive) }).await.unwrap();
        served.unwrap();
    }
}

#[tokio::test]
async fn app_lens_confirmation_retry_rejects_geometry_drift_for_pixel_and_normalized_clicks() {
    let display = synthetic_display(320, 180);

    // Middle-click into an App-Lensed terminal triggers --confirm-on-terminal-type elicitation.
    // Test drift both during elicitation and during the 50 ms post-approval settle window, for both
    // pixel and normalized clicks, plus the unchanged-geometry approval path.
    for (case, click_step, drift_mode) in [
        (
            "pixels-during-elicit",
            json!({"kind": "click", "coordinates": "pixels", "x": 10, "y": 10, "button": "middle"}),
            "during",
        ),
        (
            "normalized-during-elicit",
            json!({"kind": "click", "coordinates": "normalized", "x": 0.1, "y": 0.1, "button": "middle"}),
            "during",
        ),
        (
            "pixels-during-post-approval-settle",
            json!({"kind": "click", "coordinates": "pixels", "x": 10, "y": 10, "button": "middle"}),
            "post_approve",
        ),
        (
            "normalized-during-post-approval-settle",
            json!({"kind": "click", "coordinates": "normalized", "x": 0.1, "y": 0.1, "button": "middle"}),
            "post_approve",
        ),
        (
            "pixels-unchanged-succeeds",
            json!({"kind": "click", "coordinates": "pixels", "x": 10, "y": 10, "button": "middle"}),
            "none",
        ),
    ] {
        let windows =
            Arc::new(Mutex::new(vec![synthetic_window(1, "org.gnome.Terminal", "Term", (160, 20, 140, 140), true)]));
        let (mut opts, _, _) = with_synthetic_frames(
            mcp_options(&["--allow-control", "--app-lens", "org.gnome.Terminal", "--confirm-on-terminal-type"]),
            display.clone(),
            vec![solid_rgba(320, 180, GREEN); 8],
            true, // keep executor dry-run while exercising live elicitation + production FOCUS_SETTLE
        );
        let mut backend = (*opts.test_control.take().unwrap()).clone();
        backend.zero_settle = false; // production FOCUS_SETTLE (50 ms)
        opts.test_control = Some(Arc::new(backend));
        let tracker_windows = Arc::clone(&windows);
        opts.run.privacy.test_tracker =
            Some(TestTracker::new(move || Ok(Box::new(DynamicTracker(Arc::clone(&tracker_windows))))));

        let (mut client, input) = duplex(131072);
        let (output, response) = duplex(131072);
        let mut lines = BufReader::new(response).lines();
        let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!() });
        let drive = async {
            handshake(&mut client, &mut lines, true).await;
            send(
                &mut client,
                json!({
                    "id": "conf",
                    "method": "tools/call",
                    "params": {
                        "name": "control",
                        "arguments": {"steps": [click_step]}
                    }
                }),
            )
            .await;
            let prompt = read(&mut lines).await;
            assert_eq!(prompt["method"], "elicitation/create", "{case}: {prompt}");

            match drift_mode {
                "during" => {
                    *windows.lock().unwrap() =
                        vec![synthetic_window(1, "org.gnome.Terminal", "Term", (0, 0, 320, 180), true)];
                }
                "post_approve" => {
                    let moved = Arc::clone(&windows);
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(20));
                        *moved.lock().unwrap() =
                            vec![synthetic_window(1, "org.gnome.Terminal", "Term", (0, 0, 320, 180), true)];
                    });
                }
                _ => {}
            }

            send(
                &mut client,
                json!({"id": prompt["id"], "result": {"action": "accept", "content": {"approve": true}}}),
            )
            .await;
            let resp = read(&mut lines).await;
            assert_eq!(resp["id"], "conf");
            let data = &resp["result"]["structuredContent"];
            if drift_mode == "none" {
                assert_eq!(resp["result"]["isError"], false, "{case}: {data}");
                assert_eq!(data["outcome"], "finished");
                assert_eq!(data["executed_steps"], 1);
            } else {
                assert_eq!(resp["result"]["isError"], true, "{case}: geometry drift must fail closed: {data}");
                assert_eq!(data["outcome"], "error");
                assert!(
                    data["steps"][0]["error"].as_str().unwrap().contains("App Lens geometry changed"),
                    "{case}: {data}"
                );
            }
            drop(client);
        };
        let (served, ()) = timeout(WAIT, async { tokio::join!(run, drive) }).await.unwrap();
        served.unwrap();
    }
}

#[tokio::test]
async fn ghost_startup_cancellation_blocks_competing_sessions_until_teardown_finishes() {
    let display = synthetic_display(320, 180);
    let launched = Arc::new(AtomicUsize::new(0));
    let start_entered = Arc::new(Mutex::new(None::<oneshot::Sender<()>>));
    let start_release = Arc::new(Mutex::new(None::<oneshot::Receiver<()>>));
    let stop_entered = Arc::new(Mutex::new(None::<oneshot::Sender<()>>));
    let stop_release = Arc::new(Mutex::new(None::<oneshot::Receiver<()>>));

    let (se_tx, se_rx) = oneshot::channel::<()>();
    let (sr_tx, sr_rx) = oneshot::channel::<()>();
    let (te_tx, te_rx) = oneshot::channel::<()>();
    let (tr_tx, tr_rx) = oneshot::channel::<()>();
    *start_entered.lock().unwrap() = Some(se_tx);
    *start_release.lock().unwrap() = Some(sr_rx);
    *stop_entered.lock().unwrap() = Some(te_tx);
    *stop_release.lock().unwrap() = Some(tr_rx);

    let se = Arc::clone(&start_entered);
    let sr = Arc::clone(&start_release);
    let te = Arc::clone(&stop_entered);
    let tr = Arc::clone(&stop_release);

    let mut opts = mcp_options(&["--allow-control", "--dry-run", "--no-video", "--ghost", "--launch", "/bin/true"]);
    opts.run.privacy.preferences = Some(Preferences::default());
    opts.test_control = Some(Arc::new(TestControlBackend {
        ghost_hook: Some(Arc::new(TestGhostHook {
            display,
            start: Arc::new(move || {
                let se = Arc::clone(&se);
                let sr = Arc::clone(&sr);
                Box::pin(async move {
                    let tx = se.lock().unwrap().take();
                    if let Some(tx) = tx {
                        let _ = tx.send(());
                    }
                    let rx = sr.lock().unwrap().take();
                    if let Some(rx) = rx {
                        let _ = rx.await;
                    }
                    Ok(())
                })
            }),
            stop: Arc::new(move || {
                let te = Arc::clone(&te);
                let tr = Arc::clone(&tr);
                Box::pin(async move {
                    let tx = te.lock().unwrap().take();
                    if let Some(tx) = tx {
                        let _ = tx.send(());
                    }
                    let rx = tr.lock().unwrap().take();
                    if let Some(rx) = rx {
                        let _ = rx.await;
                    }
                    Ok(())
                })
            }),
            launched: Arc::clone(&launched),
        })),
        force_executor_dry_run: true,
        zero_settle: true,
        ..Default::default()
    }));

    let (mut client, input) = duplex(16384);
    let (output, response) = duplex(16384);
    let mut lines = BufReader::new(response).lines();
    let run = serve_options(opts, BufReader::new(input), output, |_, _, _, _| async { panic!("unexpected skydive") });
    let drive = async {
        handshake(&mut client, &mut lines, false).await;
        send(
            &mut client,
            json!({
                "id": "g1",
                "method": "tools/call",
                "params": {"name": "control", "arguments": {"steps": [{"kind": "key", "key": "a"}]}}
            }),
        )
        .await;
        se_rx.await.unwrap();

        // Cancel while ghost startup is still running.
        send(&mut client, json!({"method": "notifications/cancelled", "params": {"requestId": "g1"}})).await;
        tokio::task::yield_now().await;

        // Competing skydive_task must still see Session busy until startup finishes and tears down.
        send(
            &mut client,
            json!({"id": "busy-start", "method": "tools/call", "params": {"name": "skydive_task", "arguments": {"prompt": "hi"}}}),
        )
        .await;
        assert_eq!(read(&mut lines).await["error"]["message"], "Session busy");

        // Let startup finish -> teardown begins and must STILL keep the active slot busy.
        sr_tx.send(()).unwrap();
        te_rx.await.unwrap();
        send(
            &mut client,
            json!({"id": "busy-stop", "method": "tools/call", "params": {"name": "control", "arguments": {"steps": [{"kind": "wait", "ms": 1}]}}}),
        )
        .await;
        assert_eq!(read(&mut lines).await["error"]["message"], "Session busy");

        // Finish ghost teardown -> g1 now returns cancelled with zero launches and zero steps.
        tr_tx.send(()).unwrap();
        let resp = read(&mut lines).await;
        assert_eq!(resp["id"], "g1");
        assert_eq!(resp["result"]["isError"], true);
        let data = &resp["result"]["structuredContent"];
        assert_eq!(data["outcome"], "cancelled");
        assert_eq!(data["executed_steps"], 0);
        assert_eq!(launched.load(Ordering::SeqCst), 0, "cancelled ghost startup must not run --launch commands");

        // Active slot is now free; a follow-up control call succeeds.
        send(
            &mut client,
            json!({"id": "g2", "method": "tools/call", "params": {"name": "control", "arguments": {"steps": [{"kind": "wait", "ms": 1}]}}}),
        )
        .await;
        let ok = read(&mut lines).await;
        assert_eq!(ok["id"], "g2");
        assert_eq!(ok["result"]["isError"], false, "{ok}");
        assert_eq!(ok["result"]["structuredContent"]["outcome"], "finished");
        drop(client);
    };
    let (served, ()) = timeout(WAIT, async { tokio::join!(run, drive) }).await.unwrap();
    served.unwrap();
}
