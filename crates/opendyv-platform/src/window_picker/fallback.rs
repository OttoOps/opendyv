use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::DisplayServer;
use crate::privacy::AppMatch;

const MAX_DESKTOP_FILE_BYTES: u64 = 64 * 1024;
const MAX_DESKTOP_FILES_SCANNED: usize = 4096;
const MAX_DESKTOP_WALK_DEPTH: usize = 4;
const MAX_FALLBACK_ENTRIES: usize = 512;
const PORTAL_LENS_COMMAND: &str = "opendyv run --app-lens portal";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackAppSource {
    RunningProcess,
    InstalledDesktop,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FallbackAppEntry {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wm_class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executable: Option<String>,
    pub sources: Vec<FallbackAppSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid_count: Option<usize>,
}

impl FallbackAppEntry {
    /// Returns the preferred single-field `AppMatch` for persisting a rule from this entry.
    pub fn primary_app_match(&self) -> Option<AppMatch> {
        let valid = |value: &Option<String>| {
            value
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty() && !value.chars().any(is_disallowed_identity_char))
                .map(str::to_owned)
        };
        if let Some(app_id) = valid(&self.app_id) {
            return Some(AppMatch { app_id: Some(app_id), ..AppMatch::default() });
        }
        if let Some(wm_class) = valid(&self.wm_class) {
            return Some(AppMatch { wm_class: Some(wm_class), ..AppMatch::default() });
        }
        if let Some(executable) = valid(&self.executable).filter(|value| !value.contains(['/', '\\'])) {
            return Some(AppMatch { executable: Some(executable), ..AppMatch::default() });
        }
        None
    }

    /// Returns the `FIELD=ID` specification suitable for `opendyv privacy block-app` / `allow-app`.
    pub fn primary_cli_spec(&self) -> Option<String> {
        let matcher = self.primary_app_match()?;
        if let Some(app_id) = matcher.app_id {
            Some(format!("app_id={app_id}"))
        } else if let Some(wm_class) = matcher.wm_class {
            Some(format!("wm_class={wm_class}"))
        } else {
            matcher.executable.map(|executable| format!("executable={executable}"))
        }
    }

    pub fn is_running(&self) -> bool {
        self.sources.contains(&FallbackAppSource::RunningProcess)
    }

    pub fn is_desktop(&self) -> bool {
        self.sources.contains(&FallbackAppSource::InstalledDesktop)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PortalWindowLensFallback {
    pub available: bool,
    pub activatable: bool,
    pub command: String,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PickerFallback {
    pub reason: String,
    pub portal_window_lens: PortalWindowLensFallback,
    pub apps: Vec<FallbackAppEntry>,
}

/// Collects the unsupported-compositor fallback state without hanging or activating D-Bus services.
pub fn collect_picker_fallback(reason: impl Into<String>) -> PickerFallback {
    PickerFallback {
        reason: reason.into(),
        portal_window_lens: probe_portal_fallback(),
        apps: discover_fallback_apps(),
    }
}

/// Discovers installed XDG `.desktop` applications without scanning host `/proc` processes.
pub fn discover_installed_desktop_apps() -> Vec<FallbackAppEntry> {
    #[cfg(target_os = "linux")]
    {
        let app_dirs = default_xdg_application_dirs();
        discover_fallback_apps_from(None, &app_dirs, None, None)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

/// Discovers local running applications (current user only, executable basename only, never cmdline)
/// and installed XDG `.desktop` applications for use when global click-to-target is unavailable.
pub fn discover_fallback_apps() -> Vec<FallbackAppEntry> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `geteuid` takes no pointers and always succeeds on Unix.
        let uid = unsafe { libc::geteuid() };
        let app_dirs = default_xdg_application_dirs();
        discover_fallback_apps_from(Some(Path::new("/proc")), &app_dirs, Some(uid), Some(std::process::id()))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

/// Testable core for discovering running processes and `.desktop` entries from explicit directories.
pub fn discover_fallback_apps_from(
    proc_root: Option<&Path>,
    desktop_dirs: &[PathBuf],
    owner_uid: Option<u32>,
    exclude_pid: Option<u32>,
) -> Vec<FallbackAppEntry> {
    let running = proc_root.map(|root| scan_running_executables(root, owner_uid, exclude_pid)).unwrap_or_default();
    let desktop_entries = scan_desktop_entries(desktop_dirs);
    merge_fallback_apps(running, desktop_entries)
}

fn probe_portal_fallback() -> PortalWindowLensFallback {
    let display_server = crate::detect_display_server();
    if display_server != DisplayServer::Wayland {
        return PortalWindowLensFallback {
            available: false,
            activatable: false,
            command: PORTAL_LENS_COMMAND.into(),
            note: "the XDG ScreenCast window portal is only used in Wayland sessions".into(),
        };
    }
    #[cfg(target_os = "linux")]
    {
        let portal = crate::linux_probe::probe_portal_passive();
        let available = crate::portal_window_lens_available(display_server, &portal);
        let activatable = !available && portal.is_activatable_idle();
        let note = if available {
            "XDG ScreenCast window portal is ready; run with `--app-lens portal` (watch-only) to pick a single window in the desktop portal".into()
        } else if activatable {
            "XDG Desktop Portal is D-Bus-activatable (currently idle); running `--app-lens portal` activates it to pick a single window watch-only".into()
        } else if !portal.session_bus_available {
            "no session D-Bus was found, so the XDG ScreenCast window portal cannot be reached".into()
        } else if portal.portal_service_running
            && portal.screencast.present
            && portal.screencast.supports_window_source == Some(false)
        {
            "the running XDG ScreenCast portal does not advertise window capture (`SOURCE_TYPE_WINDOW`)".into()
        } else {
            "no running XDG ScreenCast portal advertising window capture was detected".into()
        };
        PortalWindowLensFallback { available, activatable, command: PORTAL_LENS_COMMAND.into(), note }
    }
    #[cfg(not(target_os = "linux"))]
    {
        PortalWindowLensFallback {
            available: false,
            activatable: false,
            command: PORTAL_LENS_COMMAND.into(),
            note: "the XDG ScreenCast window portal requires Linux Wayland".into(),
        }
    }
}

#[cfg(target_os = "linux")]
fn default_xdg_application_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push_unique = |path: PathBuf| {
        if !dirs.contains(&path) {
            dirs.push(path);
        }
    };

    if let Some(data_home) = std::env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
        push_unique(PathBuf::from(data_home).join("applications"));
    } else if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
        push_unique(PathBuf::from(&home).join(".local/share/applications"));
    }

    let data_dirs = std::env::var_os("XDG_DATA_DIRS")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    for entry in std::env::split_paths(&data_dirs) {
        if !entry.as_os_str().is_empty() {
            push_unique(entry.join("applications"));
        }
    }

    if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
        push_unique(PathBuf::from(home).join(".local/share/flatpak/exports/share/applications"));
    }
    push_unique(PathBuf::from("/var/lib/flatpak/exports/share/applications"));
    dirs
}

fn scan_running_executables(
    proc_root: &Path,
    owner_uid: Option<u32>,
    exclude_pid: Option<u32>,
) -> BTreeMap<String, (String, usize)> {
    let mut counts: BTreeMap<String, (String, usize)> = BTreeMap::new();
    let Ok(entries) = fs::read_dir(proc_root) else {
        return counts;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Ok(pid) = name.parse::<u32>() else { continue };
        if exclude_pid == Some(pid) {
            continue;
        }
        let pid_dir = entry.path();
        #[cfg(unix)]
        if let Some(expected_uid) = owner_uid {
            use std::os::unix::fs::MetadataExt as _;
            let Ok(meta) = fs::symlink_metadata(&pid_dir) else { continue };
            if !meta.is_dir() || meta.uid() != expected_uid {
                continue;
            }
        }
        #[cfg(not(unix))]
        let _ = owner_uid;

        let Some(exe) = read_proc_executable_basename(&pid_dir) else { continue };
        let key = exe.to_ascii_lowercase();
        counts.entry(key).and_modify(|(_, count)| *count = count.saturating_add(1)).or_insert((exe, 1));
    }
    counts
}

fn read_proc_executable_basename(pid_dir: &Path) -> Option<String> {
    let target = fs::read_link(pid_dir.join("exe")).ok()?;
    let file_name = target.file_name()?.to_str()?;
    let cleaned = file_name.strip_suffix(" (deleted)").unwrap_or(file_name).trim();
    if cleaned.is_empty() || cleaned.contains(['/', '\\']) || cleaned.chars().any(is_disallowed_identity_char) {
        return None;
    }
    Some(cleaned.to_owned())
}

#[derive(Debug, Clone)]
struct DesktopApp {
    desktop_id: String,
    name: String,
    app_id: Option<String>,
    wm_class: Option<String>,
    executable: Option<String>,
}

fn scan_desktop_entries(desktop_dirs: &[PathBuf]) -> Vec<DesktopApp> {
    let mut seen_ids = BTreeSet::new();
    let mut apps = Vec::new();
    let mut scanned = 0usize;
    for dir in desktop_dirs {
        if scanned >= MAX_DESKTOP_FILES_SCANNED {
            break;
        }
        walk_desktop_dir(dir, dir, 0, &mut scanned, &mut seen_ids, &mut apps);
    }
    apps
}

fn walk_desktop_dir(
    root: &Path,
    current: &Path,
    depth: usize,
    scanned: &mut usize,
    seen_ids: &mut BTreeSet<String>,
    out: &mut Vec<DesktopApp>,
) {
    if depth > MAX_DESKTOP_WALK_DEPTH || *scanned >= MAX_DESKTOP_FILES_SCANNED {
        return;
    }
    let Ok(read_dir) = fs::read_dir(current) else {
        return;
    };
    let mut entries: Vec<_> = read_dir.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if *scanned >= MAX_DESKTOP_FILES_SCANNED {
            break;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else { continue };
        if meta.file_type().is_dir() {
            walk_desktop_dir(root, &path, depth + 1, scanned, seen_ids, out);
            continue;
        }
        // Allow regular files and symlinks to regular files (Flatpak exports use symlinks),
        // while rejecting directories behind symlinks and oversized files.
        let Ok(target_meta) = fs::metadata(&path) else { continue };
        if !target_meta.is_file() || target_meta.len() > MAX_DESKTOP_FILE_BYTES {
            continue;
        }
        if path.extension().and_then(|ext| ext.to_str()) != Some("desktop") {
            continue;
        }
        *scanned += 1;
        let Some(desktop_id) = desktop_id_from_path(root, &path) else { continue };
        if !seen_ids.insert(desktop_id.to_ascii_lowercase()) {
            continue;
        }
        let Some(content) = read_bounded_utf8(&path, MAX_DESKTOP_FILE_BYTES) else { continue };
        if let Some(app) = parse_desktop_entry(&desktop_id, &content) {
            out.push(app);
        }
    }
}

fn desktop_id_from_path(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for component in rel.components() {
        let part = component.as_os_str().to_str()?;
        parts.push(part);
    }
    let joined = parts.join("-");
    let id = joined.strip_suffix(".desktop")?.trim();
    if id.is_empty() || id.chars().any(is_disallowed_identity_char) {
        return None;
    }
    Some(id.to_owned())
}

fn read_bounded_utf8(path: &Path, limit: u64) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut content = String::new();
    file.take(limit.saturating_add(1)).read_to_string(&mut content).ok()?;
    if content.len() as u64 > limit {
        return None;
    }
    Some(content)
}

fn parse_desktop_entry(desktop_id: &str, content: &str) -> Option<DesktopApp> {
    let mut in_desktop_entry = false;
    let mut entry_type: Option<&str> = None;
    let mut name: Option<String> = None;
    let mut localized_name: Option<String> = None;
    let mut wm_class: Option<String> = None;
    let mut x_flatpak: Option<String> = None;
    let mut exec_raw: Option<&str> = None;
    let mut no_display = false;
    let mut hidden = false;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_desktop_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_desktop_entry {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let key = key.trim();
        let value = value.trim();
        match key {
            "Type" => entry_type = Some(value),
            "NoDisplay" => no_display = value.eq_ignore_ascii_case("true"),
            "Hidden" => hidden = value.eq_ignore_ascii_case("true"),
            "Name" => name = clean_field(value),
            "StartupWMClass" => wm_class = clean_identity(value),
            "X-Flatpak" => x_flatpak = clean_flatpak_app_id(value),
            "Exec" => exec_raw = Some(value),
            _ if key.starts_with("Name[") && key.ends_with(']') && localized_name.is_none() => {
                localized_name = clean_field(value);
            }
            _ => {}
        }
    }

    if entry_type != Some("Application") || no_display || hidden {
        return None;
    }
    let name = name.or(localized_name)?;
    let (executable, flatpak_app_id) = exec_raw.map(parse_exec_target).unwrap_or((None, None));
    let app_id = x_flatpak.or(flatpak_app_id).or_else(|| clean_identity(desktop_id));

    if app_id.is_none() && wm_class.is_none() && executable.is_none() {
        return None;
    }

    Some(DesktopApp { desktop_id: desktop_id.to_owned(), name, app_id, wm_class, executable })
}

fn parse_exec_target(exec: &str) -> (Option<String>, Option<String>) {
    let tokens = split_exec_tokens(exec);
    let mut idx = 0usize;
    while idx < tokens.len() {
        let token = tokens[idx].as_str();
        let base = basename_only(token);
        if base == "env" {
            idx += 1;
            while idx < tokens.len()
                && (tokens[idx].starts_with('-') || (tokens[idx].contains('=') && !tokens[idx].starts_with('=')))
            {
                idx += 1;
            }
            continue;
        }
        if token.contains('=') && !token.starts_with('/') && !token.starts_with('.') {
            idx += 1;
            continue;
        }
        if base == "flatpak" {
            let mut app_id = None;
            let mut cursor = idx + 1;
            while cursor < tokens.len() {
                let arg = tokens[cursor].as_str();
                if arg == "run" {
                    cursor += 1;
                    while cursor < tokens.len() {
                        let next = tokens[cursor].as_str();
                        if next == "--" {
                            cursor += 1;
                            if let Some(candidate) = tokens.get(cursor) {
                                app_id = clean_flatpak_app_id(candidate);
                            }
                            break;
                        }
                        if next.starts_with('-') {
                            cursor += 1;
                            continue;
                        }
                        app_id = clean_flatpak_app_id(next);
                        break;
                    }
                    break;
                }
                cursor += 1;
            }
            return (None, app_id);
        }
        return (clean_executable_basename(base), None);
    }
    (None, None)
}

fn split_exec_tokens(exec: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in exec.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && !in_single {
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if ch.is_whitespace() && !in_single && !in_double {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            continue;
        }
        current.push(ch);
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn basename_only(token: &str) -> &str {
    token.rsplit(['/', '\\']).next().unwrap_or(token)
}

fn clean_field(raw: &str) -> Option<String> {
    let cleaned: String = raw.chars().filter(|c| !c.is_control() && !is_bidi_control(*c)).collect();
    let trimmed = cleaned.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn clean_identity(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(is_disallowed_identity_char) {
        return None;
    }
    Some(trimmed.to_owned())
}

fn clean_flatpak_app_id(raw: &str) -> Option<String> {
    let app_id = raw.trim().split('/').next()?;
    clean_identity(app_id)
}

fn clean_executable_basename(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('%')
        || trimmed.contains(['/', '\\'])
        || trimmed.chars().any(is_disallowed_identity_char)
    {
        return None;
    }
    Some(trimmed.to_owned())
}

pub(crate) fn is_disallowed_identity_char(ch: char) -> bool {
    ch.is_control() || is_bidi_control(ch)
}

fn is_bidi_control(ch: char) -> bool {
    matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn merge_fallback_apps(
    mut running: BTreeMap<String, (String, usize)>,
    desktop_entries: Vec<DesktopApp>,
) -> Vec<FallbackAppEntry> {
    let mut entries = Vec::with_capacity(desktop_entries.len() + running.len());
    let mut matched_running_keys = BTreeSet::new();

    for desktop in desktop_entries {
        let mut sources = vec![FallbackAppSource::InstalledDesktop];
        let mut pid_count = None;

        let match_key = [
            desktop.executable.as_deref(),
            desktop.wm_class.as_deref(),
            desktop.app_id.as_deref(),
            desktop.app_id.as_deref().and_then(|id| id.rsplit('.').next()),
            Some(desktop.desktop_id.as_str()),
            desktop.desktop_id.rsplit('.').next(),
        ]
        .into_iter()
        .flatten()
        .map(str::to_ascii_lowercase)
        .find(|key| running.contains_key(key));

        if let Some(key) = match_key
            && let Some((_, count)) = running.get(&key)
        {
            sources.insert(0, FallbackAppSource::RunningProcess);
            pid_count = Some(*count);
            matched_running_keys.insert(key);
        }

        entries.push(FallbackAppEntry {
            name: desktop.name,
            app_id: desktop.app_id,
            wm_class: desktop.wm_class,
            executable: desktop.executable,
            sources,
            pid_count,
        });
    }

    for key in matched_running_keys {
        running.remove(&key);
    }

    for (_, (exe, count)) in running {
        entries.push(FallbackAppEntry {
            name: exe.clone(),
            app_id: None,
            wm_class: None,
            executable: Some(exe),
            sources: vec![FallbackAppSource::RunningProcess],
            pid_count: Some(count),
        });
    }

    entries.sort_by(|a, b| {
        let rank = |entry: &FallbackAppEntry| match (entry.is_running(), entry.is_desktop()) {
            (true, true) => 0u8,
            (true, false) => 1u8,
            (false, true) => 2u8,
            (false, false) => 3u8,
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
            .then_with(|| a.app_id.cmp(&b.app_id))
            .then_with(|| a.executable.cmp(&b.executable))
    });
    entries.truncate(MAX_FALLBACK_ENTRIES);
    entries
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    struct TestTempDir(PathBuf);

    impl TestTempDir {
        fn new(prefix: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn desktop_parser_extracts_app_id_wm_class_and_exec_basename_and_skips_hidden() {
        let dir = TestTempDir::new("opendyv-fallback-apps");
        let apps = dir.path().join("applications");
        fs::create_dir_all(apps.join("sub")).unwrap();

        fs::write(
            apps.join("org.keepassxc.KeePassXC.desktop"),
            "[Desktop Entry]\nType=Application\nName=KeePassXC\nExec=/usr/bin/keepassxc %f\nStartupWMClass=KeePassXC\n",
        )
        .unwrap();
        fs::write(
            apps.join("vault-launcher.desktop"),
            "[Desktop Entry]\nType=Application\nName=Flatpak Note\nExec=env FOO=1 /usr/bin/flatpak run --branch=stable org.example.FlatpakApp/x86_64/stable @@u %U @@\n",
        )
        .unwrap();
        fs::write(
            apps.join("custom-marked.desktop"),
            "[Desktop Entry]\nType=Application\nName=Marked Flatpak\nX-Flatpak=org.example.Marked\nExec=/usr/bin/flatpak run org.example.Marked\n",
        )
        .unwrap();
        fs::write(
            apps.join("hidden.desktop"),
            "[Desktop Entry]\nType=Application\nName=Hidden Helper\nExec=/usr/bin/helper\nNoDisplay=true\n",
        )
        .unwrap();
        fs::write(apps.join("link.desktop"), "[Desktop Entry]\nType=Link\nName=Website\nURL=https://example.invalid\n")
            .unwrap();
        fs::write(
            apps.join("sub/tool.desktop"),
            "[Desktop Entry]\nType=Application\nName=Sub Tool\nExec=\"/opt/my tool/bin/subtool\" --flag\n",
        )
        .unwrap();

        let proc_dir = TestTempDir::new("opendyv-fallback-proc");
        let pid1 = proc_dir.path().join("1001");
        let pid2 = proc_dir.path().join("1002");
        let pid3 = proc_dir.path().join("1003");
        fs::create_dir_all(&pid1).unwrap();
        fs::create_dir_all(&pid2).unwrap();
        fs::create_dir_all(&pid3).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/usr/bin/keepassxc", pid1.join("exe")).unwrap();
            std::os::unix::fs::symlink("/usr/bin/keepassxc (deleted)", pid2.join("exe")).unwrap();
            std::os::unix::fs::symlink("/usr/local/bin/standalone-cli", pid3.join("exe")).unwrap();
        }

        let entries = discover_fallback_apps_from(Some(proc_dir.path()), &[apps], None, None);

        let keepass = entries.iter().find(|e| e.app_id.as_deref() == Some("org.keepassxc.KeePassXC")).unwrap();
        assert_eq!(keepass.name, "KeePassXC");
        assert_eq!(keepass.wm_class.as_deref(), Some("KeePassXC"));
        assert_eq!(keepass.executable.as_deref(), Some("keepassxc"));
        assert_eq!(keepass.primary_cli_spec().as_deref(), Some("app_id=org.keepassxc.KeePassXC"));
        #[cfg(unix)]
        {
            assert_eq!(keepass.sources, vec![FallbackAppSource::RunningProcess, FallbackAppSource::InstalledDesktop]);
            assert_eq!(keepass.pid_count, Some(2));
        }

        let flatpak = entries.iter().find(|e| e.name == "Flatpak Note").unwrap();
        assert_eq!(flatpak.app_id.as_deref(), Some("org.example.FlatpakApp"));
        assert_eq!(flatpak.primary_cli_spec().as_deref(), Some("app_id=org.example.FlatpakApp"));
        assert_eq!(flatpak.executable, None);

        let marked = entries.iter().find(|e| e.name == "Marked Flatpak").unwrap();
        assert_eq!(marked.app_id.as_deref(), Some("org.example.Marked"));
        assert_eq!(marked.primary_cli_spec().as_deref(), Some("app_id=org.example.Marked"));

        let sub = entries.iter().find(|e| e.app_id.as_deref() == Some("sub-tool")).unwrap();
        assert_eq!(sub.executable.as_deref(), Some("subtool"));
        assert!(!sub.executable.as_deref().unwrap().contains('/'));

        assert!(!entries.iter().any(|e| e.name == "Hidden Helper"));
        assert!(!entries.iter().any(|e| e.name == "Website"));

        #[cfg(unix)]
        {
            let standalone = entries.iter().find(|e| e.executable.as_deref() == Some("standalone-cli")).unwrap();
            assert_eq!(standalone.sources, vec![FallbackAppSource::RunningProcess]);
            assert_eq!(standalone.pid_count, Some(1));
            assert_eq!(standalone.primary_cli_spec().as_deref(), Some("executable=standalone-cli"));
            // Running entries are sorted ahead of non-running desktop entries.
            let standalone_pos =
                entries.iter().position(|e| e.executable.as_deref() == Some("standalone-cli")).unwrap();
            let flatpak_pos =
                entries.iter().position(|e| e.app_id.as_deref() == Some("org.example.FlatpakApp")).unwrap();
            assert!(standalone_pos < flatpak_pos);
        }
    }
}
