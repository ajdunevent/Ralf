//! Client for Roku's documented External Control Protocol (ECP), served over HTTP on
//! port 8060. No auth handshake: GET/POST against well-known paths.
//!
//! Reference: https://developer.roku.com/docs/developer-program/dev-tools/external-control-api.md

use anyhow::{Context, Result};
use serde::Deserialize;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct EcpClient {
    http: reqwest::Client,
    base_url: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename = "device-info")]
pub struct DeviceInfo {
    #[serde(rename = "udn")]
    #[allow(dead_code)] // serial_number builds the USN; see below
    pub udn: String,
    /// SSDP's USN header is built from this (`uuid:roku:ecp:<serial_number>`), not from
    /// `udn`: a sample showed a device's SSDP usn built from its serial number while its
    /// device-info udn was a different UUID. `subnet_scan.rs` and the "Add by IP" dialog
    /// need this field to construct a USN matching SSDP-discovered devices.
    #[serde(rename = "serial-number")]
    pub serial_number: String,
    #[serde(rename = "friendly-device-name")]
    pub friendly_name: String,
    /// Final fallback in `name()`'s chain, behind `friendly_name`. Was "Roku Ultra" in a
    /// sample, matching `friendly_name`, but is not guaranteed to match on every device.
    #[serde(rename = "friendly-model-name", default)]
    pub friendly_model_name: String,
    /// The name the person set for the device. It defaults to `model_name` unless renamed,
    /// so it does not usually hold a location like "Bedroom" (see
    /// `user_device_location`, which held "Bedroom" in a sample). Empty, not absent (Roku
    /// sends a self-closing tag), if never customized.
    #[serde(rename = "user-device-name", default)]
    pub user_device_name: String,
    /// Usually the location field: held "Bedroom" in a sample where `user_device_name`
    /// matched the model name.
    #[serde(rename = "user-device-location", default)]
    pub user_device_location: String,
    #[serde(rename = "model-name")]
    pub model_name: String,
    #[serde(rename = "power-mode")]
    pub power_mode: String,
    /// The official Roku app shows a Power button only for devices whose power software
    /// can toggle: TVs, not streaming sticks/boxes (a stick's "power" is display
    /// standby). Multiple device-info samples show this field distinguishes them.
    #[serde(rename = "is-tv", default)]
    pub is_tv: bool,
    /// A non-TV streaming player can support power control when connected to a TV with
    /// HDMI-CEC. Roku's developer docs: "As of Roku OS 15.0, [device-info] returns ...
    /// supports-tv-power-control ... that indicate whether TV power ... have been enabled
    /// on a Roku streaming player." `power_button_supported()` checks this alongside
    /// `is_tv`.
    #[serde(rename = "supports-tv-power-control", default)]
    pub supports_tv_power_control: bool,
    /// Sibling of `supports_tv_power_control` (same Roku OS 15.0 release note), for
    /// CEC-controlled external TV volume. Not confirmed against a real sample: a TV does
    /// not emit this field (it controls its own volume), and the one non-TV sample
    /// checked was never CEC-paired. `volume_control_supported()` rests on Roku's
    /// documentation.
    #[serde(rename = "supports-audio-volume-control", default)]
    pub supports_audio_volume_control: bool,
    /// Free diagnostic info, not displayed (like `model_name`).
    #[serde(rename = "wifi-mac", default)]
    #[allow(dead_code)]
    pub wifi_mac: Option<String>,
    #[serde(rename = "ethernet-mac", default)]
    #[allow(dead_code)]
    pub ethernet_mac: Option<String>,
    #[serde(rename = "supports-private-listening", default)]
    pub supports_private_listening: bool,
    /// Distinct from `supports_private_listening`, a fixed capability: this is current,
    /// transient availability. Disables the toggle rather than hiding it (see
    /// `saved_devices_page`'s row-activated handler), since the device has the capability
    /// but it is not usable now.
    #[serde(rename = "private-listening-blocked", default)]
    pub private_listening_blocked: bool,
    /// Gates the keyboard toggle's visibility. "ecs" is Roku's naming.
    #[serde(rename = "supports-ecs-textedit", default)]
    pub supports_ecs_textedit: bool,
    /// Gates the microphone button's visibility; see `supports_ecs_textedit` for the
    /// "ecs" naming.
    #[serde(rename = "supports-ecs-microphone", default)]
    pub supports_ecs_microphone: bool,
    /// Not read. The Private Listening toggle does not distinguish already-connected
    /// Bluetooth headphones from any other state.
    #[serde(rename = "headphones-connected", default)]
    #[allow(dead_code)]
    pub headphones_connected: bool,
}

impl DeviceInfo {
    /// The name to show, without location (see `location()`). `user_device_name` if
    /// customized, then `friendly_name`, then `friendly_model_name`.
    /// `friendly_model_name` is not guaranteed to differ from `friendly_name` (both were
    /// "Roku Ultra" in the sample that led to this chain) and covers a device where
    /// `friendly_name` is empty.
    pub fn name(&self) -> &str {
        let user_name = self.user_device_name.trim();
        if !user_name.is_empty() {
            return user_name;
        }
        let friendly = self.friendly_name.trim();
        if !friendly.is_empty() {
            return friendly;
        }
        &self.friendly_model_name
    }

    /// `user_device_location` (e.g. "Bedroom") if set, `None` otherwise. Unlike `name()`,
    /// not folded into an always-non-empty string: callers need to know whether a
    /// location exists, to decide whether to show it as its own line or fall back to
    /// `name()`.
    pub fn location(&self) -> Option<&str> {
        let trimmed = self.user_device_location.trim();
        (!trimmed.is_empty()).then_some(trimmed)
    }

    /// Whether to show the Power button: `is_tv` or `supports_tv_power_control` (see that
    /// field for why a non-TV streaming player can need this).
    pub fn power_button_supported(&self) -> bool {
        self.is_tv || self.supports_tv_power_control
    }

    /// Whether to show the volume controls. Mirrors `power_button_supported()` (`is_tv` or
    /// the CEC flag), assuming a device with software power control also has software
    /// volume control. See `supports_audio_volume_control` for the caveat: that flag
    /// comes from Roku's documentation, not an observed sample.
    pub fn volume_control_supported(&self) -> bool {
        self.is_tv || self.supports_audio_volume_control
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename = "player")]
pub struct MediaPlayerInfo {
    /// "play", "pause", "close", "startup", or "buffer" per Roku's ECP
    /// docs: https://developer.roku.com/docs/developer-program/dev-tools/external-control-api.md
    #[serde(rename = "@state")]
    pub state: String,
    /// The channel playing, when the player reports one.
    #[serde(rename = "plugin", default)]
    pub plugin: Option<MediaPlayerPlugin>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MediaPlayerPlugin {
    #[serde(rename = "@name", default)]
    pub name: String,
}

/// One entry from `/query/apps`. id is an XML attribute, the display name is the
/// element's text content (quick-xml's `$text` serde convention captures both).
#[derive(Debug, Clone, Deserialize)]
pub struct InstalledApp {
    #[serde(rename = "@id")]
    pub id: String,
    #[serde(rename = "$text", default)]
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename = "apps")]
struct AppsXml {
    #[serde(rename = "app", default)]
    app: Vec<InstalledApp>,
}

/// The subset of remote buttons exposed in the UI. ECP accepts many more; see the
/// developer docs for the keypress vocabulary (Lit_<char> for literal text entry,
/// etc).
#[derive(Debug, Clone, Copy)]
pub enum Key {
    Home,
    Back,
    Select,
    Up,
    Down,
    Left,
    Right,
    Play,
    Rev,
    Fwd,
    /// Gated on `DeviceInfo::volume_control_supported()` (secondary_row's volume
    /// cluster). Real ECP keys per Roku's docs.
    VolumeUp,
    VolumeDown,
    VolumeMute,
    PowerOn,
    PowerOff,
    /// The older headphone-jack-based Private Listening mechanism (a single keypress).
    /// Unused: `listening.rs` implements the ECP-2/RTP protocol directly.
    #[allow(dead_code)]
    Headphones,
    /// The circular-arrow "jump back a few seconds" button on Roku remotes.
    InstantReplay,
    /// The "*" / Options button on physical Roku remotes.
    Info,
    /// Completes a keyboard-entry field (e.g. search). Distinct from `Select`; not on any
    /// physical remote, per Roku's ECP docs.
    Enter,
    /// Press-and-hold. Roku's ECP docs: "used for pressing and holding down the
    /// microphone/magnifying glass button, which causes the Roku Voice heads-up display
    /// to listen for a voice command." Sent via `keydown`/`keyup` (`EcpClient`), not
    /// `keypress`. This triggers only Roku's on-device voice listening (the device's or a
    /// paired remote's microphone), not the official mobile app's "speak into your
    /// phone" feature, which streams the phone's mic to Roku via a separate,
    /// undocumented protocol this app does not implement.
    Search,
}

impl Key {
    fn ecp_name(self) -> &'static str {
        match self {
            Key::Home => "Home",
            Key::Back => "Back",
            Key::Select => "Select",
            Key::Up => "Up",
            Key::Down => "Down",
            Key::Left => "Left",
            Key::Right => "Right",
            Key::Play => "Play",
            Key::Rev => "Rev",
            Key::Fwd => "Fwd",
            Key::VolumeUp => "VolumeUp",
            Key::VolumeDown => "VolumeDown",
            Key::VolumeMute => "VolumeMute",
            Key::PowerOn => "PowerOn",
            Key::PowerOff => "PowerOff",
            Key::Headphones => "Headphones",
            Key::InstantReplay => "InstantReplay",
            Key::Info => "Info",
            Key::Enter => "Enter",
            Key::Search => "Search",
        }
    }
}

impl EcpClient {
    pub fn new(ip: impl AsRef<str>) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()
            .expect("reqwest client build");
        Self {
            http,
            base_url: format!("http://{}:8060", ip.as_ref()),
        }
    }

    pub async fn device_info(&self) -> Result<DeviceInfo> {
        let url = format!("{}/query/device-info", self.base_url);
        let body = self
            .http
            .get(&url)
            .send()
            .await
            .context("device-info request failed")?
            .text()
            .await?;
        quick_xml::de::from_str(&body).context("parsing device-info XML")
    }

    /// Current playback state ("play", "pause", "close", etc.), used for the live
    /// Play/Pause icon.
    pub async fn media_player_state(&self) -> Result<String> {
        let url = format!("{}/query/media-player", self.base_url);
        let body = self
            .http
            .get(&url)
            .send()
            .await
            .context("media-player query failed")?
            .text()
            .await?;
        let info: MediaPlayerInfo =
            quick_xml::de::from_str(&body).context("parsing media-player XML")?;
        Ok(info.state)
    }

    pub async fn keypress(&self, key: Key) -> Result<()> {
        let url = format!("{}/keypress/{}", self.base_url, key.ecp_name());
        self.http
            .post(&url)
            .send()
            .await
            .with_context(|| format!("keypress {:?} failed", key))?
            .error_for_status()?;
        Ok(())
    }

    /// For press-and-hold keys, currently `Search`, which Roku's ECP docs describe as held
    /// down to trigger on-device voice listening. Every other key uses `keypress`
    /// (press+release combined).
    pub async fn keydown(&self, key: Key) -> Result<()> {
        let url = format!("{}/keydown/{}", self.base_url, key.ecp_name());
        self.http
            .post(&url)
            .send()
            .await
            .with_context(|| format!("keydown {:?} failed", key))?
            .error_for_status()?;
        Ok(())
    }

    /// Pairs with `keydown`.
    pub async fn keyup(&self, key: Key) -> Result<()> {
        let url = format!("{}/keyup/{}", self.base_url, key.ecp_name());
        self.http
            .post(&url)
            .send()
            .await
            .with_context(|| format!("keyup {:?} failed", key))?
            .error_for_status()?;
        Ok(())
    }

    pub async fn launch_app(&self, app_id: &str) -> Result<()> {
        let url = format!("{}/launch/{}", self.base_url, app_id);
        self.http
            .post(&url)
            .send()
            .await
            .context("launch request failed")?
            .error_for_status()?;
        Ok(())
    }

    /// All apps installed on the device, used by the Fave-button app
    /// picker (`ui/window.rs`).
    pub async fn apps(&self) -> Result<Vec<InstalledApp>> {
        let url = format!("{}/query/apps", self.base_url);
        let body = self
            .http
            .get(&url)
            .send()
            .await
            .context("apps query failed")?
            .text()
            .await?;
        let parsed: AppsXml = quick_xml::de::from_str(&body).context("parsing apps XML")?;
        Ok(parsed.app)
    }

    /// Raw image bytes (JPEG or PNG, per Content-Type) for an app's icon/banner. Callers
    /// should cache to disk (`icon_cache.rs`) rather than re-fetch on every render.
    pub async fn icon_bytes(&self, app_id: &str) -> Result<Vec<u8>> {
        let url = format!("{}/query/icon/{}", self.base_url, app_id);
        let response = self
            .http
            .get(&url)
            .send()
            .await
            .context("icon request failed")?
            .error_for_status()?;
        Ok(response.bytes().await?.to_vec())
    }

    /// Development tool. GETs candidate paths against this device and logs `(path,
    /// status, body)` for each at `info` level, visible without `RUST_LOG=ralf=debug`.
    /// Most of `PROBE_PATHS` are documented ECP query endpoints the app does not
    /// otherwise call; a few are guesses, marked in that constant. Looks for a pull-style
    /// way to read a focused text field's live contents: `listening::sniff_ecp2` showed
    /// that state is not pushed over the ecp-2 websocket (neither this app's keypresses
    /// nor typing on Roku's remote produced a message on that channel).
    pub async fn probe_endpoints(&self) {
        for path in PROBE_PATHS {
            let url = format!("{}/{path}", self.base_url);
            match self.http.get(&url).send().await {
                Ok(response) => {
                    let status = response.status();
                    let body = response.text().await.unwrap_or_default();
                    // Truncated: some paths (query/sgnodes especially) can return large payloads, and
                    // the full body is rarely needed to judge whether a path merits investigation.
                    let truncated: String = body.chars().take(500).collect();
                    tracing::info!(path, %status, body = %truncated, "probe: endpoint response");
                }
                Err(err) => {
                    tracing::info!(path, %err, "probe: request failed");
                }
            }
        }
    }
}

/// Candidate paths for `EcpClient::probe_endpoints`. The first group is documented
/// ECP query commands, in the tiers needing "Control by mobile apps" and
/// additionally Developer Mode; the latter are expected to 401/403/404 on a
/// non-dev-mode device. The second group is undocumented guesses at names for a
/// focused text field's live state.
const PROBE_PATHS: &[&str] = &[
    // Documented, not dev-mode-gated.
    "query/active-app",
    "query/tv-channels",
    "query/tv-active-channel",
    // Documented, dev-mode-gated, expected to fail on most devices.
    "query/chanperf",
    "query/r2d2-bitmaps",
    "query/sgnodes/all",
    "query/sgnodes/root",
    "query/sgrendezvous",
    "query/registry",
    "query/graphics-frame-rate",
    "query/fwbeacons",
    "query/app-object-counts",
    "query/app-state",
    // Undocumented guesses.
    "query/keyboard",
    "query/textedit",
    "query/text-editor",
    "query/focused-node",
    "query/ecs-textedit",
    "query/screen",
    "query/ui-state",
    "query/input",
    "query/focus",
];

