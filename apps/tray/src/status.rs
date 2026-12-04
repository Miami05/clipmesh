//! What the window and the tray menu show, made from the engine's status.

use std::time::{Duration, Instant};

use core_app::engine::{DeviceState, PairingState, Phase, Status};
use serde::Serialize;

/// Asked once before "Also sync passwords" is switched on.
pub const CONFIRM_TITLE: &str = "Also sync passwords?";
pub const CONFIRM_TEXT: &str = "Passwords you copy from a password manager will be sent to \
your paired devices that also have \"Also sync passwords\" turned on. There they are \
kept out of clipboard history and cleared from the clipboard after 30 seconds.";

/// The shortest gap between two "password not sent" notifications.
pub const NOTICE_GAP: Duration = Duration::from_secs(60);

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
    /// Whether the connected device accepts passwords; `None`: nobody
    /// connected.
    pub peer_passwords: Option<bool>,
    /// The password state in words (`None` while the setting is off here).
    pub passwords_line: Option<String>,
    /// The line is a warning: on here, off on the other device.
    pub passwords_warn: bool,
    /// One line for the top of the window and the menu.
    pub headline: String,
    /// "idle", "waiting", "joining", "paired" or "failed".
    pub pairing: &'static str,
    /// Name of the paired device, or why pairing failed.
    pub pairing_detail: Option<String>,
    /// Things the user should see until they are over (see [`notices`]).
    pub notices: Vec<String>,
    /// Grows with every view built: the window drops a view older than the
    /// one it shows (an event and a command reply can arrive out of order).
    pub seq: u64,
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

/// The password state in words, and whether it is a warning. `None` while
/// "Also sync passwords" is off here (the unticked checkbox says it all).
pub fn passwords_line(s: &Status) -> Option<(String, bool)> {
    if !s.passwords {
        return None;
    }
    Some(match (&s.connected, s.peer_passwords) {
        (Some(name), Some(true)) => (format!("Passwords: syncing with {name}"), false),
        (Some(name), Some(false)) => (
            format!("Passwords: on here, off on {name} - turn it on there too"),
            true,
        ),
        _ => ("Passwords: on here, no device connected".to_owned(), false),
    })
}

/// The notification for a password that was held back.
pub fn held_back_text(device: Option<&str>) -> String {
    let device = device.unwrap_or("the other device");
    format!("Password not sent: {device} does not accept passwords")
}

/// "<device> does not know this device any more - pair again".
pub fn refused_text(device: &str) -> String {
    format!("{device} does not know this device any more - pair again")
}

/// What the app tells the user besides the status, most urgent first: a
/// setting that could not be saved, a device that forgot this one, a
/// password that was held back (also kept here because the OS notification
/// can be missed or not shown).
pub fn notices(s: &Status, save_error: Option<&str>, held_back: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(e) = save_error {
        out.push(format!("Not saved: {e}"));
    }
    if let Some(device) = &s.refused_by {
        out.push(refused_text(device));
    }
    if let Some(h) = held_back {
        out.push(h.to_owned());
    }
    out
}

/// Whether a held-back notice still holds: passwords on here and the
/// device not (yet) known to accept them.
pub fn held_back_holds(s: &Status) -> bool {
    s.passwords && s.peer_passwords != Some(true)
}

/// Lets a notification through at most once per `gap`.
#[derive(Debug)]
pub struct RateLimit {
    gap: Duration,
    last: Option<Instant>,
}

impl RateLimit {
    pub const fn new(gap: Duration) -> Self {
        Self { gap, last: None }
    }

    /// True (and counted) if the last allowed one was at least `gap` ago.
    pub fn allow(&mut self, now: Instant) -> bool {
        if self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) < self.gap)
        {
            return false;
        }
        self.last = Some(now);
        true
    }
}

impl StatusDto {
    pub fn new(s: &Status, start_error: Option<&str>, notices: Vec<String>) -> Self {
        let (pairing, pairing_detail) = match &s.pairing {
            PairingState::Idle => ("idle", None),
            PairingState::Waiting => ("waiting", None),
            PairingState::Joining => ("joining", None),
            PairingState::Paired(name) => ("paired", Some(name.clone())),
            PairingState::Failed(why) => ("failed", Some(why.clone())),
        };
        let line = passwords_line(s);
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
            peer_passwords: s.peer_passwords,
            passwords_line: line.as_ref().map(|(t, _)| t.clone()),
            passwords_warn: line.as_ref().is_some_and(|(_, w)| *w),
            headline: headline(s, start_error),
            pairing,
            pairing_detail,
            notices,
            seq: 0,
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
            peer_passwords: None,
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
                peer_passwords: Some(false),
            },
            DeviceStatus {
                id: id(2),
                name: "device 1a2b3c".into(),
                state: DeviceState::NearbyUnpaired,
                peer_passwords: None,
            },
        ];
        s.pairing = PairingState::Paired("Mac".into());
        let dto = StatusDto::new(&s, None, Vec::new());
        assert!(dto.devices[0].paired);
        assert!(!dto.devices[1].paired);
        assert_eq!(dto.devices[1].state, "nearby, not paired");
        assert_eq!(dto.pairing, "paired");
        assert_eq!(dto.pairing_detail.as_deref(), Some("Mac"));
    }

    #[test]
    fn password_line_follows_both_sides() {
        let mut s = running();
        // Off here: no line, whatever the other side says.
        s.connected = Some("Mac".into());
        s.peer_passwords = Some(true);
        assert_eq!(passwords_line(&s), None);
        let dto = StatusDto::new(&s, None, Vec::new());
        assert!(!dto.passwords && dto.passwords_line.is_none() && !dto.passwords_warn);
        // On on both.
        s.passwords = true;
        assert_eq!(
            passwords_line(&s),
            Some(("Passwords: syncing with Mac".to_owned(), false))
        );
        // On here, off there: a warning naming the device.
        s.peer_passwords = Some(false);
        let dto = StatusDto::new(&s, None, Vec::new());
        assert_eq!(
            dto.passwords_line.as_deref(),
            Some("Passwords: on here, off on Mac - turn it on there too")
        );
        assert!(dto.passwords_warn);
        assert_eq!(dto.peer_passwords, Some(false));
        // Nobody connected: unknown, no warning.
        s.connected = None;
        s.peer_passwords = None;
        let (text, warn) = passwords_line(&s).unwrap();
        assert!(text.contains("no device connected") && !warn);
    }

    #[test]
    fn held_back_notice_names_the_device_and_is_rate_limited() {
        assert_eq!(
            held_back_text(Some("Mac")),
            "Password not sent: Mac does not accept passwords"
        );
        assert!(held_back_text(None).contains("the other device"));
        let mut limit = RateLimit::new(NOTICE_GAP);
        let t0 = Instant::now();
        assert!(limit.allow(t0));
        assert!(!limit.allow(t0 + Duration::from_secs(5)));
        assert!(!limit.allow(t0 + NOTICE_GAP - Duration::from_millis(1)));
        assert!(limit.allow(t0 + NOTICE_GAP));
        assert!(!limit.allow(t0 + NOTICE_GAP + Duration::from_secs(1)));
    }

    #[test]
    fn notices_say_what_went_wrong_most_urgent_first() {
        let mut s = running();
        assert!(notices(&s, None, None).is_empty());
        s.refused_by = Some("Mac".into());
        let held = held_back_text(Some("Mac"));
        let n = notices(
            &s,
            Some("passwords are off now, but the setting could not be saved"),
            Some(&held),
        );
        assert_eq!(n.len(), 3);
        assert!(n[0].starts_with("Not saved: passwords are off now"));
        assert_eq!(n[1], "Mac does not know this device any more - pair again");
        assert_eq!(n[2], "Password not sent: Mac does not accept passwords");
        let dto = StatusDto::new(&s, None, n.clone());
        assert_eq!(dto.notices, n);
        // A held-back notice ends once passwords are off here or on there.
        s.passwords = true;
        s.peer_passwords = Some(false);
        assert!(held_back_holds(&s));
        s.peer_passwords = None;
        assert!(held_back_holds(&s), "nobody connected: still not sent");
        s.peer_passwords = Some(true);
        assert!(!held_back_holds(&s));
        s.passwords = false;
        assert!(!held_back_holds(&s));
    }

    #[test]
    fn menu_text_is_literal() {
        assert_eq!(menu_text("Tom & Jerry\u{1b}[2J\n"), "Tom && Jerry[2J");
    }
}
