//! What the window and the tray menu show, made from the engine's status.

use core_app::engine::{DeviceState, PairingState, Phase, Status};
use serde::Serialize;

/// One device line for the window.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct DeviceDto {
    pub id: String,
    pub name: String,
    pub state: &'static str,
    /// Paired (can be forgotten), as opposed to merely seen nearby.
    pub paired: bool,
}

/// The status as the window gets it (event `status`, command `status`).
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct StatusDto {
    pub connected: Option<String>,
    pub devices: Vec<DeviceDto>,
    pub paused: bool,
    pub passwords: bool,
    /// One line for the top of the window and the menu.
    pub headline: String,
    /// "idle", "waiting", "joining", "paired" or "failed".
    pub pairing: &'static str,
    /// Name of the paired device, or why pairing failed.
    pub pairing_detail: Option<String>,
}

/// The words for a device state, as the menu and window show them.
pub fn state_label(state: DeviceState) -> &'static str {
    match state {
        DeviceState::Connected => "connected",
        DeviceState::Nearby => "nearby",
        DeviceState::NotNearby => "not nearby",
        DeviceState::NearbyUnpaired => "nearby, not paired",
    }
}

/// The headline: what the user most needs to know right now.
pub fn headline(s: &Status, start_error: Option<&str>) -> String {
    if let Some(e) = start_error {
        return format!("Not running: {e}");
    }
    match &s.phase {
        Phase::Failed(e) => return format!("Stopped: {e}"),
        Phase::Stopped => return "Stopped".to_owned(),
        Phase::Starting => return "Starting...".to_owned(),
        _ => {}
    }
    if s.paused {
        return "Paused".to_owned();
    }
    match &s.connected {
        Some(name) => format!("Syncing with {name}"),
        None if s
            .devices
            .iter()
            .any(|d| d.state != DeviceState::NearbyUnpaired) =>
        {
            "Waiting for your devices".to_owned()
        }
        None => "No devices paired yet".to_owned(),
    }
}

impl StatusDto {
    pub fn new(s: &Status, start_error: Option<&str>) -> Self {
        let (pairing, pairing_detail) = match &s.pairing {
            PairingState::Idle => ("idle", None),
            PairingState::Waiting => ("waiting", None),
            PairingState::Joining => ("joining", None),
            PairingState::Paired(name) => ("paired", Some(name.clone())),
            PairingState::Failed(why) => ("failed", Some(why.clone())),
        };
        Self {
            connected: s.connected.clone(),
            devices: s
                .devices
                .iter()
                .map(|d| DeviceDto {
                    id: d.id.to_string(),
                    name: d.name.clone(),
                    state: state_label(d.state),
                    paired: d.state != DeviceState::NearbyUnpaired,
                })
                .collect(),
            paused: s.paused,
            passwords: s.passwords,
            headline: headline(s, start_error),
            pairing,
            pairing_detail,
        }
    }
}

/// Menu text is not markup, but on Windows `&` marks a keyboard shortcut, and
/// device names come from other devices: shown literally, on one line.
pub fn menu_text(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .replace('&', "&&")
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_app::engine::DeviceStatus;

    fn id(n: u8) -> iroh::EndpointId {
        iroh::SecretKey::from_bytes(&[n; 32]).public()
    }

    fn running() -> Status {
        Status {
            phase: Phase::Online,
            ..Status::default()
        }
    }

    #[test]
    fn headline_says_what_matters_most() {
        let mut s = running();
        assert_eq!(headline(&s, None), "No devices paired yet");
        s.devices.push(DeviceStatus {
            id: id(1),
            name: "Mac".into(),
            state: DeviceState::NotNearby,
        });
        assert_eq!(headline(&s, None), "Waiting for your devices");
        s.connected = Some("Mac".into());
        assert_eq!(headline(&s, None), "Syncing with Mac");
        s.paused = true;
        assert_eq!(headline(&s, None), "Paused");
        assert!(headline(&s, Some("already running")).contains("already running"));
        s.phase = Phase::Failed("boom".into());
        assert_eq!(headline(&s, None), "Stopped: boom");
    }

    #[test]
    fn only_paired_devices_can_be_forgotten() {
        let mut s = running();
        s.devices = vec![
            DeviceStatus {
                id: id(1),
                name: "Mac".into(),
                state: DeviceState::Connected,
            },
            DeviceStatus {
                id: id(2),
                name: "device 1a2b3c".into(),
                state: DeviceState::NearbyUnpaired,
            },
        ];
        s.pairing = PairingState::Paired("Mac".into());
        let dto = StatusDto::new(&s, None);
        assert!(dto.devices[0].paired);
        assert!(!dto.devices[1].paired);
        assert_eq!(dto.devices[1].state, "nearby, not paired");
        assert_eq!(dto.pairing, "paired");
        assert_eq!(dto.pairing_detail.as_deref(), Some("Mac"));
    }

    #[test]
    fn menu_text_is_literal() {
        assert_eq!(menu_text("Tom & Jerry\u{1b}[2J\n"), "Tom && Jerry[2J");
    }
}
