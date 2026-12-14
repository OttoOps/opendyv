use serde::{Deserialize, Serialize};
use xcap::Monitor;

use crate::PlatformError;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub id: u32,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f32,
    pub is_primary: bool,
}

impl DisplayInfo {
    /// Maps a Skydive coordinate into absolute desktop pixel coordinates.
    /// Supports both normalized `[0.0, 1.0]` coordinates and logical pixel coordinates.
    pub fn resolve_point(&self, raw_x: f64, raw_y: f64, normalized_hint: Option<bool>) -> (i32, i32) {
        let is_norm = normalized_hint.unwrap_or((0.0..=1.0).contains(&raw_x) && (0.0..=1.0).contains(&raw_y));
        let (dx, dy) = if is_norm {
            (
                (raw_x.clamp(0.0, 1.0) * self.width as f64).round() as i32,
                (raw_y.clamp(0.0, 1.0) * self.height as f64).round() as i32,
            )
        } else {
            (
                raw_x.round().clamp(0.0, self.width.saturating_sub(1) as f64) as i32,
                raw_y.round().clamp(0.0, self.height.saturating_sub(1) as f64) as i32,
            )
        };
        (self.x + dx, self.y + dy)
    }
}

pub fn list_displays() -> Result<Vec<DisplayInfo>, PlatformError> {
    let monitors = Monitor::all().map_err(|e| PlatformError::Capture(e.to_string()))?;
    let mut out = Vec::with_capacity(monitors.len());
    for (idx, m) in monitors.into_iter().enumerate() {
        let id = m.id().unwrap_or(idx as u32);
        let name = m.name().unwrap_or_else(|_| format!("Display {idx}"));
        let x = m.x().unwrap_or(0);
        let y = m.y().unwrap_or(0);
        let width = m.width().unwrap_or(0);
        let height = m.height().unwrap_or(0);
        let scale_factor = m.scale_factor().unwrap_or(1.0);
        let is_primary = m.is_primary().unwrap_or(idx == 0);
        out.push(DisplayInfo { id, name, x, y, width, height, scale_factor, is_primary });
    }
    Ok(out)
}

pub fn primary_display() -> Result<DisplayInfo, PlatformError> {
    let displays = list_displays()?;
    displays
        .iter()
        .find(|d| d.is_primary)
        .cloned()
        .or_else(|| displays.into_iter().next())
        .ok_or(PlatformError::NoDisplay)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_pixel_and_normalized_coords() {
        let d = DisplayInfo {
            id: 0,
            name: "Main".into(),
            x: 100,
            y: 50,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
            is_primary: true,
        };
        assert_eq!(d.resolve_point(0.5, 0.5, Some(true)), (1060, 590));
        assert_eq!(d.resolve_point(200.0, 300.0, Some(false)), (300, 350));
    }
}
