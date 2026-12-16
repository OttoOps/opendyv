use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use serde_json::Value;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt;

type HitTest = Box<dyn Fn(u32, u32) -> bool>;

pub fn hit_test(window: &Window) -> Result<HitTest> {
    match window.window_handle()?.as_raw() {
        RawWindowHandle::Xlib(handle) => {
            let id = handle.window as u32;
            let (conn, screen) = x11rb::connect(None)?;
            let root = conn.setup().roots[screen].root;
            let origin = conn.translate_coordinates(id, root, 0, 0)?.reply()?;
            ensure!((origin.dst_x, origin.dst_y) == (0, 0), "unexpected X11 origin");
            Ok(Box::new(move |x, y| {
                let mut parent = root;
                loop {
                    let Some(hit) =
                        conn.translate_coordinates(root, parent, x as i16, y as i16).ok().and_then(|q| q.reply().ok())
                    else {
                        return false;
                    };
                    if hit.child == 0 {
                        return parent == id;
                    }
                    parent = hit.child;
                }
            }))
        }
        RawWindowHandle::Wayland(_) => {
            let tree = sway_tree()?;
            Ok(Box::new(move |x, y| sway_owns(&tree, x, y)))
        }
        _ => bail!("unsupported lab display"),
    }
}

fn sway_tree() -> Result<Value> {
    let mut socket =
        UnixStream::connect(std::env::var_os("SWAYSOCK").ok_or_else(|| anyhow::anyhow!("missing sway IPC"))?)?;
    socket.set_read_timeout(Some(Duration::from_millis(250)))?;
    socket.write_all(b"i3-ipc\0\0\0\0\x04\0\0\0")?;
    let mut header = [0; 14];
    socket.read_exact(&mut header)?;
    let len = u32::from_le_bytes(header[6..10].try_into().unwrap());
    ensure!(&header[..6] == b"i3-ipc" && len <= 1024 * 1024, "invalid sway reply");
    let mut bytes = vec![0; len as usize];
    socket.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn sway_owns(tree: &Value, x: u32, y: u32) -> bool {
    let mut nodes = vec![tree];
    let mut found = false;
    while let Some(node) = nodes.pop() {
        for key in ["nodes", "floating_nodes"] {
            if let Some(children) = node[key].as_array() {
                nodes.extend(children);
            }
        }
        if node["pid"].is_null() || node["visible"] == false {
            continue;
        }
        let rect = &node["rect"];
        let inside = |origin: &str, size: &str, value: u32| {
            let start = rect[origin].as_i64()?;
            Some((start..start.checked_add(rect[size].as_i64()?)?).contains(&i64::from(value)))
        };
        if inside("x", "width", x) == Some(false) || inside("y", "height", y) == Some(false) {
            continue;
        }
        if found
            || node["pid"] != std::process::id()
            || node["focused"] != true
            || node["fullscreen_mode"] != 1
            || rect != &serde_json::json!({"x":0,"y":0,"width":1280,"height":720})
        {
            return false;
        }
        found = true;
    }
    found
}

#[test]
fn sway_rejects_an_overlapping_floating_window_even_with_keyboard_focus() {
    let table = serde_json::json!({"pid":std::process::id(),"focused":true,"fullscreen_mode":1,
        "rect":{"x":0,"y":0,"width":1280,"height":720}});
    let other = serde_json::json!({"pid":std::process::id()+1,"visible":true,
        "rect":{"x":900,"y":610,"width":260,"height":48}});
    let mut tree = serde_json::json!({"nodes":[table],"floating_nodes":[other]});
    assert!(sway_owns(&tree, 184, 634));
    assert!(!sway_owns(&tree, 1038, 634));
    tree["nodes"][0]["focused"] = false.into();
    assert!(!sway_owns(&tree, 184, 634));
}
