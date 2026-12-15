use cpal::traits::{DeviceTrait, HostTrait};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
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

/// Parses Linux `/proc/asound/pcm` lines (`CC-DD: id : name : playback N : capture M`) into
/// passive audio inventory without opening any ALSA PCM or connecting to PipeWire/PulseAudio.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_proc_asound_pcm(contents: &str) -> Vec<AudioDeviceSummary> {
    let mut out = Vec::new();
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((dev_id, rest)) = trimmed.split_once(':') else {
            continue;
        };
        let parts: Vec<&str> = rest.split(':').map(str::trim).collect();
        if parts.is_empty() {
            continue;
        }
        let label = parts.first().copied().filter(|s| !s.is_empty()).unwrap_or(dev_id.trim());
        let name = format!("{} ({})", label, dev_id.trim());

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
            out.push(AudioDeviceSummary { name: name.clone(), is_input: true, is_default: false });
        }
        if has_playback {
            out.push(AudioDeviceSummary { name, is_input: false, is_default: false });
        }
    }
    out
}

/// Passive, non-mutating audio device inventory for `opendyv doctor` on Linux.
///
/// Reads `/proc/asound/pcm` directly instead of calling CPAL (`snd_pcm_open`), which avoids
/// opening ALSA's `pipewire` plugin and triggering systemd `pipewire.socket` activation.
#[cfg(target_os = "linux")]
pub(crate) fn probe_audio_devices_passive() -> Vec<AudioDeviceSummary> {
    match std::fs::read_to_string("/proc/asound/pcm") {
        Ok(contents) => parse_proc_asound_pcm(&contents),
        Err(_) => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_proc_asound_pcm_extracts_capture_and_playback_entries() {
        let sample = "\
00-03: HDMI 0 : HDMI 0 : playback 1
01-00: USB Audio : USB Audio : playback 1 : capture 1
02-00: Mic Only : Mic Only : capture 1
";
        let devices = parse_proc_asound_pcm(sample);
        assert_eq!(devices.len(), 4);
        assert_eq!(devices.iter().filter(|d| d.is_input).count(), 2);
        assert_eq!(devices.iter().filter(|d| !d.is_input).count(), 2);
        assert!(devices.iter().any(|d| d.name == "USB Audio (01-00)" && d.is_input));
        assert!(devices.iter().any(|d| d.name == "USB Audio (01-00)" && !d.is_input));
        assert!(devices.iter().any(|d| d.name == "HDMI 0 (00-03)" && !d.is_input));
        assert!(devices.iter().any(|d| d.name == "Mic Only (02-00)" && d.is_input));
    }
}
