//! MPRIS player so headphone buttons (play/pause/next/previous) reach the
//! Roku. Bluetooth media keys arrive at the desktop as media-key events,
//! which the shell forwards to whichever MPRIS player is active.
//!
//! The player is on the bus only while Private Listening is on. Owning it
//! permanently would make Ralf compete with music players for the headphone
//! buttons whenever the Roku is playing.
//!
//! Everything here runs on the GTK thread: GDBus delivers method calls to
//! the main context that called `enable`.

use crate::ecp::Key;
use gio::prelude::*;
use std::cell::RefCell;
use std::rc::Rc;
use tracing::{debug, warn};

const BUS_NAME: &str = "org.mpris.MediaPlayer2.net.dunevent.Ralf";
const OBJECT_PATH: &str = "/org/mpris/MediaPlayer2";
const ROOT_IFACE: &str = "org.mpris.MediaPlayer2";
const PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";
const TRACK_ID: &str = "/net/dunevent/Ralf/track/0";

const INTROSPECTION: &str = r#"
<node>
  <interface name="org.mpris.MediaPlayer2">
    <method name="Raise"/>
    <method name="Quit"/>
    <property name="CanQuit" type="b" access="read"/>
    <property name="CanRaise" type="b" access="read"/>
    <property name="HasTrackList" type="b" access="read"/>
    <property name="Identity" type="s" access="read"/>
    <property name="DesktopEntry" type="s" access="read"/>
    <property name="SupportedUriSchemes" type="as" access="read"/>
    <property name="SupportedMimeTypes" type="as" access="read"/>
  </interface>
  <interface name="org.mpris.MediaPlayer2.Player">
    <method name="Next"/>
    <method name="Previous"/>
    <method name="Pause"/>
    <method name="PlayPause"/>
    <method name="Stop"/>
    <method name="Play"/>
    <method name="Seek"><arg direction="in" name="Offset" type="x"/></method>
    <method name="SetPosition">
      <arg direction="in" name="TrackId" type="o"/>
      <arg direction="in" name="Position" type="x"/>
    </method>
    <method name="OpenUri"><arg direction="in" name="Uri" type="s"/></method>
    <signal name="Seeked"><arg name="Position" type="x"/></signal>
    <property name="PlaybackStatus" type="s" access="read"/>
    <property name="Rate" type="d" access="read"/>
    <property name="MinimumRate" type="d" access="read"/>
    <property name="MaximumRate" type="d" access="read"/>
    <property name="Metadata" type="a{sv}" access="read"/>
    <property name="Volume" type="d" access="read"/>
    <property name="Position" type="x" access="read"/>
    <property name="CanGoNext" type="b" access="read"/>
    <property name="CanGoPrevious" type="b" access="read"/>
    <property name="CanPlay" type="b" access="read"/>
    <property name="CanPause" type="b" access="read"/>
    <property name="CanSeek" type="b" access="read"/>
    <property name="CanControl" type="b" access="read"/>
  </interface>
</node>
"#;

struct Active {
    owner: gio::OwnerId,
    connection: Rc<RefCell<Option<(gio::DBusConnection, Vec<gio::RegistrationId>)>>>,
}

thread_local! {
    static ACTIVE: RefCell<Option<Active>> = const { RefCell::new(None) };
    /// Last Roku state seen, kept while disabled so `enable` starts
    /// with the right status.
    static ROKU_STATE: RefCell<String> = const { RefCell::new(String::new()) };
    /// Channel (app) name, shown as the track title.
    static CHANNEL_TITLE: RefCell<String> = const { RefCell::new(String::new()) };
}

/// Buffering and startup are transitions inside playback, so they report
/// as playing; only a closed player is stopped.
fn playback_status(roku_state: &str) -> &'static str {
    match roku_state {
        "pause" => "Paused",
        "play" | "buffer" | "startup" => "Playing",
        _ => "Stopped",
    }
}

/// Roku has one play/pause toggle key, so Play and Pause only send it
/// when it would change the state they ask for.
fn key_for_method(method: &str, status: &str) -> Option<Key> {
    match method {
        "PlayPause" => Some(Key::Play),
        "Play" if status != "Playing" => Some(Key::Play),
        "Pause" | "Stop" if status == "Playing" => Some(Key::Play),
        "Next" => Some(Key::Fwd),
        "Previous" => Some(Key::Rev),
        _ => None,
    }
}

fn metadata() -> glib::Variant {
    let metadata = glib::VariantDict::new(None);
    metadata.insert_value(
        "mpris:trackid",
        &glib::variant::ObjectPath::try_from(TRACK_ID).unwrap().to_variant(),
    );
    let title = CHANNEL_TITLE.with(|t| {
        let t = t.borrow();
        if t.is_empty() { "Roku".to_string() } else { format!("Roku \u{b7} {t}") }
    });
    metadata.insert_value("xesam:title", &title.to_variant());
    metadata.end()
}

fn property_value(interface: &str, property: &str) -> glib::Variant {
    let status = ROKU_STATE.with(|s| playback_status(&s.borrow()));
    match (interface, property) {
        (ROOT_IFACE, "CanQuit" | "CanRaise" | "HasTrackList") => false.to_variant(),
        (ROOT_IFACE, "Identity") => "Ralf".to_variant(),
        (ROOT_IFACE, "DesktopEntry") => "net.dunevent.Ralf".to_variant(),
        (ROOT_IFACE, "SupportedUriSchemes" | "SupportedMimeTypes") => {
            Vec::<String>::new().to_variant()
        }
        (PLAYER_IFACE, "PlaybackStatus") => status.to_variant(),
        (PLAYER_IFACE, "Rate" | "MinimumRate" | "MaximumRate" | "Volume") => 1.0f64.to_variant(),
        (PLAYER_IFACE, "Position") => 0i64.to_variant(),
        (PLAYER_IFACE, "Metadata") => metadata(),
        (PLAYER_IFACE, "CanGoNext" | "CanGoPrevious" | "CanPlay" | "CanPause" | "CanControl") => {
            true.to_variant()
        }
        (PLAYER_IFACE, "CanSeek") => false.to_variant(),
        _ => {
            warn!(interface, property, "mpris: unknown property requested");
            false.to_variant()
        }
    }
}

fn register_objects(
    connection: &gio::DBusConnection,
    send_key: Rc<dyn Fn(Key)>,
) -> Vec<gio::RegistrationId> {
    let node = match gio::DBusNodeInfo::for_xml(INTROSPECTION) {
        Ok(node) => node,
        Err(err) => {
            warn!(%err, "mpris: introspection data rejected");
            return Vec::new();
        }
    };
    let mut registrations = Vec::new();
    for name in [ROOT_IFACE, PLAYER_IFACE] {
        let Some(interface) = node.lookup_interface(name) else {
            continue;
        };
        let send_key = send_key.clone();
        let result = connection
            .register_object(OBJECT_PATH, &interface)
            .method_call(move |_conn, _sender, _path, iface, method, _params, invocation| {
                if iface == Some(PLAYER_IFACE) {
                    let status = ROKU_STATE.with(|s| playback_status(&s.borrow()));
                    debug!(method, status, "mpris: method call");
                    if let Some(key) = key_for_method(method, status) {
                        send_key(key);
                    }
                }
                invocation.return_value(None);
            })
            .property(|_conn, _sender, _path, iface, prop| property_value(iface, prop))
            .build();
        match result {
            Ok(id) => registrations.push(id),
            Err(err) => warn!(%err, interface = name, "mpris: object registration failed"),
        }
    }
    registrations
}

/// Puts the player on the bus. `send_key` delivers a Roku key press.
pub fn enable(send_key: impl Fn(Key) + 'static) {
    if ACTIVE.with(|a| a.borrow().is_some()) {
        return;
    }
    let send_key: Rc<dyn Fn(Key)> = Rc::new(send_key);
    let connection = Rc::new(RefCell::new(None));
    let acquired = connection.clone();
    let owner = gio::bus_own_name(
        gio::BusType::Session,
        BUS_NAME,
        gio::BusNameOwnerFlags::DO_NOT_QUEUE,
        move |conn, _name| {
            let registrations = register_objects(&conn, send_key.clone());
            *acquired.borrow_mut() = Some((conn, registrations));
        },
        |_conn, name| debug!(name, "mpris: name acquired"),
        |_conn, name| warn!(name, "mpris: could not own bus name"),
    );
    ACTIVE.with(|a| *a.borrow_mut() = Some(Active { owner, connection }));
}

/// Takes the player off the bus.
pub fn disable() {
    let Some(active) = ACTIVE.with(|a| a.borrow_mut().take()) else {
        return;
    };
    // Objects live on the process-wide session connection, so releasing
    // the name alone would leave them registered and make a later
    // `enable` fail on the duplicate path.
    if let Some((connection, registrations)) = active.connection.borrow_mut().take() {
        for id in registrations {
            let _ = connection.unregister_object(id);
        }
    }
    gio::bus_unown_name(active.owner);
}

fn emit_properties_changed(changed: &glib::VariantDict) {
    let Some(connection) = ACTIVE.with(|a| {
        a.borrow()
            .as_ref()
            .and_then(|active| active.connection.borrow().as_ref().map(|(c, _)| c.clone()))
    }) else {
        return;
    };
    let payload = (PLAYER_IFACE, changed.end(), Vec::<String>::new()).to_variant();
    if let Err(err) = connection.emit_signal(
        None,
        OBJECT_PATH,
        "org.freedesktop.DBus.Properties",
        "PropertiesChanged",
        Some(&payload),
    ) {
        warn!(%err, "mpris: PropertiesChanged failed");
    }
}

/// Records the name of the channel (app) playing and announces it if the
/// player is on the bus.
pub fn set_title(title: &str) {
    let changed = CHANNEL_TITLE.with(|t| {
        let mut current = t.borrow_mut();
        let differs = *current != title;
        *current = title.to_string();
        differs
    });
    if changed {
        let props = glib::VariantDict::new(None);
        props.insert_value("Metadata", &metadata());
        emit_properties_changed(&props);
    }
}

/// Records Roku's media-player state ("play", "pause", "close", ...) and
/// announces the new status if the player is on the bus.
pub fn set_state(roku_state: &str) {
    let changed = ROKU_STATE.with(|s| {
        let mut current = s.borrow_mut();
        let before = playback_status(&current);
        *current = roku_state.to_string();
        before != playback_status(&current)
    });
    if changed {
        let status = ROKU_STATE.with(|s| playback_status(&s.borrow()));
        let props = glib::VariantDict::new(None);
        props.insert_value("PlaybackStatus", &status.to_variant());
        emit_properties_changed(&props);
    }
}
