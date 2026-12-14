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
