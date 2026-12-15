use cpal::traits::{DeviceTrait, HostTrait};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDeviceSummary {
    pub name: String,
    pub is_input: bool,
    pub is_default: bool,
}

/// Probes available audio input/output devices across Linux (ALSA/PipeWire/PulseAudio),
/// Windows (WASAPI), and macOS (CoreAudio).
pub fn probe_audio_devices() -> Vec<AudioDeviceSummary> {
    let host = cpal::default_host();
    let mut out = Vec::new();

    let default_in = host.default_input_device().and_then(|d| d.name().ok());
    let default_out = host.default_output_device().and_then(|d| d.name().ok());

    if let Ok(devs) = host.input_devices() {
        for d in devs {
            if let Ok(name) = d.name() {
                let is_default = default_in.as_deref() == Some(name.as_str());
                out.push(AudioDeviceSummary { name, is_input: true, is_default });
            }
        }
    }
    if let Ok(devs) = host.output_devices() {
        for d in devs {
            if let Ok(name) = d.name() {
                let is_default = default_out.as_deref() == Some(name.as_str());
                out.push(AudioDeviceSummary { name, is_input: false, is_default });
            }
        }
    }
    out
}

/// Passive Linux audio inventory parsed from `/proc/asound/pcm` paired with non-opening
/// `/dev/snd/pcmC*D*<c|p>` node accessibility counts.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PassiveLinuxAudioInventory {
    pub devices: Vec<AudioDeviceSummary>,
    pub accessible_input_nodes: usize,
    pub accessible_output_nodes: usize,
}

#[cfg(target_os = "linux")]
const ALSA_CHAR_MAJOR: u32 = 116;

#[cfg(target_os = "linux")]
fn snd_node_is_accessible(path: &std::path::Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.file_type().is_char_device() || libc::major(meta.rdev()) != ALSA_CHAR_MAJOR {
        return false;
    }
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c_path` is a valid NUL-terminated path; `faccessat` checks effective R/W permissions
    // without opening the character device node.
    unsafe { libc::faccessat(libc::AT_FDCWD, c_path.as_ptr(), libc::R_OK | libc::W_OK, libc::AT_EACCESS) == 0 }
}

/// Parses Linux `/proc/asound/pcm` lines (`CC-DD: id : name : playback N : capture M`) into
/// passive audio inventory without opening any ALSA PCM or connecting to PipeWire/PulseAudio.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_proc_asound_pcm_with_access(
    contents: &str,
    mut is_node_accessible: impl FnMut(&std::path::Path) -> bool,
) -> PassiveLinuxAudioInventory {
    let mut out = PassiveLinuxAudioInventory::default();
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((dev_id, rest)) = trimmed.split_once(':') else {
            continue;
        };
        let dev_id = dev_id.trim();
        let card_dev = dev_id
            .split_once('-')
            .and_then(|(c, d)| Some((c.trim().parse::<u32>().ok()?, d.trim().parse::<u32>().ok()?)));
        let parts: Vec<&str> = rest.split(':').map(str::trim).collect();
        if parts.is_empty() {
            continue;
        }
        let label = parts.first().copied().filter(|s| !s.is_empty()).unwrap_or(dev_id);
        let name = format!("{label} ({dev_id})");

        let mut has_capture = false;
        let mut has_playback = false;
        for field in parts.iter().skip(1) {
            if let Some(count) = field.strip_prefix("capture").and_then(|s| s.trim().parse::<u32>().ok())
                && count > 0
            {
                has_capture = true;
            }
            if let Some(count) = field.strip_prefix("playback").and_then(|s| s.trim().parse::<u32>().ok())
                && count > 0
            {
                has_playback = true;
            }
        }

        if has_capture {
            out.devices.push(AudioDeviceSummary { name: name.clone(), is_input: true, is_default: false });
            if let Some((card, dev)) = card_dev
                && is_node_accessible(&std::path::PathBuf::from(format!("/dev/snd/pcmC{card}D{dev}c")))
            {
                out.accessible_input_nodes += 1;
            }
        }
        if has_playback {
            out.devices.push(AudioDeviceSummary { name, is_input: false, is_default: false });
            if let Some((card, dev)) = card_dev
                && is_node_accessible(&std::path::PathBuf::from(format!("/dev/snd/pcmC{card}D{dev}p")))
            {
                out.accessible_output_nodes += 1;
            }
        }
    }
    out
}

/// Passive, non-mutating audio device inventory for `opendyv doctor` on Linux.
///
/// Reads `/proc/asound/pcm` and checks `/dev/snd/pcmC*D*<c|p>` permissions via `faccessat`
/// instead of calling CPAL (`snd_pcm_open`), avoiding ALSA's `pipewire` plugin and preventing
/// systemd `pipewire.socket` activation.
#[cfg(target_os = "linux")]
pub(crate) fn probe_audio_devices_passive() -> PassiveLinuxAudioInventory {
    match std::fs::read_to_string("/proc/asound/pcm") {
        Ok(contents) => parse_proc_asound_pcm_with_access(&contents, snd_node_is_accessible),
        Err(_) => PassiveLinuxAudioInventory::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_proc_asound_pcm_extracts_capture_and_playback_entries_and_node_access() {
        let sample = "\
00-03: HDMI 0 : HDMI 0 : playback 1
01-00: USB Audio : USB Audio : playback 1 : capture 1
02-00: Mic Only : Mic Only : capture 1
";
        let inv = parse_proc_asound_pcm_with_access(sample, |p| {
            p == std::path::Path::new("/dev/snd/pcmC1D0c") || p == std::path::Path::new("/dev/snd/pcmC1D0p")
        });
        assert_eq!(inv.devices.len(), 4);
        assert_eq!(inv.devices.iter().filter(|d| d.is_input).count(), 2);
        assert_eq!(inv.devices.iter().filter(|d| !d.is_input).count(), 2);
        assert_eq!(inv.accessible_input_nodes, 1);
        assert_eq!(inv.accessible_output_nodes, 1);
        assert!(inv.devices.iter().any(|d| d.name == "USB Audio (01-00)" && d.is_input));
        assert!(inv.devices.iter().any(|d| d.name == "USB Audio (01-00)" && !d.is_input));
        assert!(inv.devices.iter().any(|d| d.name == "HDMI 0 (00-03)" && !d.is_input));
        assert!(inv.devices.iter().any(|d| d.name == "Mic Only (02-00)" && d.is_input));

        // Container case: /proc/asound/pcm visible, but /dev/snd nodes absent/inaccessible.
        let container_inv = parse_proc_asound_pcm_with_access(sample, |_| false);
        assert_eq!(container_inv.devices.len(), 4);
        assert_eq!(container_inv.accessible_input_nodes, 0);
        assert_eq!(container_inv.accessible_output_nodes, 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn snd_node_is_accessible_rejects_regular_files_and_non_alsa_char_devices() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "opendyv-snd-node-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let fake_pcm = dir.join("pcmC0D0p");
        std::fs::write(&fake_pcm, b"").unwrap();
        std::fs::set_permissions(&fake_pcm, std::fs::Permissions::from_mode(0o666)).unwrap();

        assert!(!snd_node_is_accessible(&fake_pcm), "regular placeholder file must not count as ALSA PCM device");
        assert!(
            !snd_node_is_accessible(std::path::Path::new("/dev/null")),
            "non-ALSA character device (/dev/null, major 1) must not count as ALSA PCM device"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
