use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "capability", rename_all = "snake_case")]
pub enum WindowTrackingCapability {
    Full,
    IdentityOnly,
    Unavailable { reason: String },
}

pub fn probe_window_tracking() -> WindowTrackingCapability {
    WindowTrackingCapability::Unavailable { reason: "window tracking is not implemented in this build".into() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_serializes_with_its_reason() {
        let json = serde_json::to_value(probe_window_tracking()).unwrap();
        assert_eq!(json["capability"], "unavailable");
        assert!(json["reason"].as_str().is_some_and(|reason| !reason.is_empty()));
        assert_eq!(
            serde_json::to_value(WindowTrackingCapability::IdentityOnly).unwrap()["capability"],
            "identity_only"
        );
    }
}
