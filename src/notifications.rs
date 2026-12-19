//! Persistent ecp-2 notification session, one per selected device. Started when a
//! device is selected and stopped when a different one is (or none is); independent
//! of any feature's on/off state (e.g. the keyboard toggle). Subscribes to
//! Roku-pushed notifications via `request-events` and dispatches them as typed
//! [`Event`]s, so keyboard-mode auto-enable and live Play/Pause status share one
//! ecp-2 connection.
//!
//! ## Protocol evidence
//!
//! `query-textedit-state` and `set-textedit-text` came from decompiling the official
//! Roku Android app. That bytecode did not show whether
//! `textedit-opened`/`-changed`/`-closed` need a `request-events` subscription or
//! what the event names are; listening with no subscription produced nothing. A
//! router capture of the official app's traffic (`tcpdump`, Roku IP and port 8060;
//! ecp-2 runs over plain `ws://`) showed its `request-events` request verbatim,
//! including the event names used below. It also showed that
//! `query-textedit-state`'s response wraps its payload as base64-encoded JSON in
//! `content-data`, while pushed `notify` events arrive as flat JSON in the outer
//! envelope.

use crate::listening::ecp2_authenticate;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, warn};

/// Sent from the UI into a running session (see `start`).
pub enum Command {
    /// Overwrite the whole open text field with this text. `text_entry`'s local buffer
    /// is the source of truth; each send is the complete current value, as
    /// `set-textedit-text` expects.
    SetText(String),
}

/// Dispatched to the UI as confirmed, in the order Roku sends them.
#[derive(Debug, Clone)]
pub enum Event {
    /// A text field became focused on Roku's screen. `text` is its existing content,
    /// often empty. Also emitted for the first `query-textedit-state` response if a field
    /// was focused before this session connected, so reconnecting mid-edit doesn't miss
    /// it.
    TextEditOpened {
        /// Not read by the UI dispatcher, which uses `text`/`masked`.
        #[allow(dead_code)]
        textedit_id: String,
        text: String,
        /// `param-masked`: a protocol-level distinction Roku makes (captured from a password
        /// field: `"param-masked":"true"`). A masked field's `text` on open is readable:
        /// Roku reports the pre-existing value in the clear. Masking affects only what
        /// `TextEditChanged` echoes back (see that variant).
        masked: bool,
    },
    /// The focused text field's content changed from any source: typing here, Roku's
    /// remote, or another app.
    TextEditChanged {
        #[allow(dead_code)]
        textedit_id: String,
        text: String,
        /// See `TextEditOpened::masked`. Once a field is masked, every `text` value here is
        /// Roku's masked display string (bullet characters; no exceptions across dozens of
        /// captured events), not the real content. Applying it to the local text buffer
        /// corrupts it: the next keystroke appends to a string of dots. This flag lets the
        /// caller tell that apart from cases where `text` is the field's current value.
        masked: bool,
    },
    /// The focused text field lost focus/closed.
    TextEditClosed,
    /// Roku's playback state: "play", "pause", "close", "startup", or "buffer" per
    /// Roku's ECP docs (matches `ecp::MediaPlayerInfo`). The notify event carries it flat
    /// as `param-media-player-state` (capture), not `param-state` and not the
    /// `content-data`-wrapped XML that `query-media-player`'s response uses (handled
    /// separately below).
    MediaPlayerStateChanged(String),
    /// Name of the channel (app) playing, such as "Pandora". Empty when
    /// none. Sent before the state event it accompanies.
    MediaChannelChanged(String),
}

/// Starts a session for `roku_ip`. Returns a command sender (send `Command::SetText`
/// to push edits; dropping it ends the session, since the run loop treats channel
/// closure as shutdown, e.g. when a different device is selected) and a receiver of
/// events, starting with the initial state queries (`query-textedit-state`,
/// `query-media-player`) once authenticated.
pub fn start(roku_ip: String, friendly_name: String) -> (mpsc::UnboundedSender<Command>, async_channel::Receiver<Event>) {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = async_channel::unbounded();

    crate::rt::handle().spawn(run(roku_ip, friendly_name, cmd_rx, event_tx));

    (cmd_tx, event_rx)
}

/// Tries `content-data` as base64-encoded JSON first (`query-textedit-state`'s
/// response), then as base64-encoded XML wrapped in a `_raw_xml` key so XML handling
/// elsewhere finds it the same way (`query-device-info`, `query-apps` and
/// `query-media-player` responses). Falls back to the outer envelope unchanged when
/// there is no `content-data`, e.g. flat `notify` events.
fn unwrap_content_data(parsed: &Value) -> Value {
    let Some(encoded) = parsed.get("content-data").and_then(Value::as_str) else {
        return parsed.clone();
    };
    let Ok(decoded_bytes) = BASE64.decode(encoded) else {
        return parsed.clone();
    };
    if let Ok(as_json) = serde_json::from_slice::<Value>(&decoded_bytes) {
        return as_json;
    }
    match String::from_utf8(decoded_bytes) {
        Ok(xml) => json!({ "_raw_xml": xml }),
        Err(_) => parsed.clone(),
    }
}

async fn run(
    roku_ip: String,
    friendly_name: String,
    mut cmd_rx: mpsc::UnboundedReceiver<Command>,
    event_tx: async_channel::Sender<Event>,
) {
    let mut ws = match ecp2_authenticate(&roku_ip, &friendly_name).await {
        Ok(ws) => ws,
        Err(err) => {
            warn!(%err, "notifications: ecp-2 authentication failed");
            return;
        }
    };

    let mut request_id: u64 = 0;

    // Notify pushes do not happen unprompted (capture of the official app); this
    // subscription is required first. The list beyond the three textedit events and
    // media-player-state-changed matches the official app's captured request; nothing
    // consumes those yet.
    request_id += 1;
    let subscribe = json!({
        "request": "request-events",
        "request-id": request_id.to_string(),
        "param-events": "+textedit-opened,+textedit-closed,+textedit-changed,+media-player-state-changed,\
                          +power-mode-changed,+volume-changed,+device-name-changed,\
                          +device-location-changed",
    });
    if let Err(err) = ws.send(Message::Text(subscribe.to_string().into())).await {
        warn!(%err, "notifications: sending request-events subscription failed");
        return;
    }

    // Queries current state at once for the two pull-style requests, so state active
    // before connecting (a field already open, media playing) shows immediately.
    request_id += 1;
    let query_textedit = json!({"request": "query-textedit-state", "request-id": request_id.to_string()});
    if let Err(err) = ws.send(Message::Text(query_textedit.to_string().into())).await {
        warn!(%err, "notifications: sending initial query-textedit-state failed");
        return;
    }

    request_id += 1;
    let query_media = json!({"request": "query-media-player", "request-id": request_id.to_string()});
    if let Err(err) = ws.send(Message::Text(query_media.to_string().into())).await {
        warn!(%err, "notifications: sending initial query-media-player failed");
        return;
    }

    // textedit-id from the most recent state seen; required by set-textedit-text (the
    // official app always includes param-textedit-id). `None` until a response with one
    // arrives.
    let mut textedit_id: Option<String> = None;
    // The last text this session sent via set-textedit-text. Incoming updates matching
    // it are dropped so Roku's echo of this session's own edits isn't reported to the
    // UI as an external change (a feedback loop risk).
    let mut last_sent: Option<String> = None;

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(Command::SetText(text)) => {
                        let Some(id) = textedit_id.clone() else {
                            warn!("notifications: SetText requested before any textedit-id is known yet; dropping");
                            continue;
                        };
                        request_id += 1;
                        let len = text.chars().count().to_string();
                        let set = json!({
                            "request": "set-textedit-text",
                            "request-id": request_id.to_string(),
                            "param-textedit-id": id,
                            "param-text": text,
                            "param-selection-start": len,
                            "param-selection-end": len,
                        });
                        last_sent = Some(text);
                        if let Err(err) = ws.send(Message::Text(set.to_string().into())).await {
                            warn!(%err, "notifications: sending set-textedit-text failed");
                            return;
                        }
                    }
                    None => {
                        // Command sender dropped: the shutdown path (see `start`), when a different device
                        // is selected or none is.
                        let _ = ws.close(None).await;
                        debug!("notifications: session ending (command channel closed)");
                        return;
                    }
                }
            }
            msg = ws.next() => {
                let msg = match msg {
                    Some(Ok(msg)) => msg,
                    Some(Err(err)) => {
                        warn!(%err, "notifications: ecp-2 websocket error");
                        return;
                    }
                    None => {
                        debug!("notifications: ecp-2 websocket closed");
                        return;
                    }
                };

                match msg {
                    Message::Text(text) => {
                        debug!(message = %text, "notifications: ecp-2 message");
                        let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
                            continue;
                        };
                        let effective = unwrap_content_data(&parsed);

                        let notify = effective.get("notify").and_then(Value::as_str);
                        let response = parsed.get("response").and_then(Value::as_str);

                        // query-textedit-state's response uses the string "none" for textedit-id when no
                        // field is focused (capture), not an absent key or JSON null. It must be filtered
                        // out: a caller would treat it as a usable ID and send set-textedit-text with it.
                        fn real_id(id: Option<String>) -> Option<String> {
                            id.filter(|id| id != "none")
                        }

                        if notify == Some("textedit-opened") || notify == Some("textedit-changed") {
                            let new_text = effective.get("param-text").and_then(Value::as_str).map(str::to_string);
                            let new_id = real_id(effective.get("param-textedit-id").and_then(Value::as_str).map(str::to_string));
                            // Sent as the string "true"/"false" (capture of a password field), like other
                            // boolean-ish values in this protocol. Defaults to false (unmasked) if absent.
                            let masked = effective
                                .get("param-masked")
                                .and_then(Value::as_str)
                                .map(|s| s == "true")
                                .unwrap_or(false);
                            if let Some(id) = &new_id {
                                textedit_id = Some(id.clone());
                            }
                            if let (Some(id), Some(txt)) = (new_id, new_text) {
                                if last_sent.as_deref() != Some(txt.as_str()) {
                                    let event = if notify == Some("textedit-opened") {
                                        Event::TextEditOpened { textedit_id: id, text: txt, masked }
                                    } else {
                                        Event::TextEditChanged { textedit_id: id, text: txt, masked }
                                    };
                                    let _ = event_tx.send(event).await;
                                }
                            }
                        } else if notify == Some("textedit-closed") {
                            textedit_id = None;
                            last_sent = None;
                            let _ = event_tx.send(Event::TextEditClosed).await;
                        } else if response == Some("query-textedit-state") {
                            // Direct response to this session's initial query; treated as "opened" if a field
                            // was focused before connecting.
                            if let Some(state) = effective.get("textedit-state") {
                                let new_text = state.get("text").and_then(Value::as_str).map(str::to_string);
                                let new_id = real_id(state.get("textedit-id").and_then(Value::as_str).map(str::to_string));
                                // Same boolean-as-string convention as param-masked on the flat notify shape, under
                                // the key "masked" in this response's nested textedit-state object.
                                let masked = state
                                    .get("masked")
                                    .and_then(Value::as_str)
                                    .map(|s| s == "true")
                                    .unwrap_or(false);
                                if let Some(id) = &new_id {
                                    textedit_id = Some(id.clone());
                                }
                                if let (Some(id), Some(txt)) = (new_id, new_text) {
                                    let _ = event_tx.send(Event::TextEditOpened { textedit_id: id, text: txt, masked }).await;
                                }
                            }
                        } else if notify == Some("media-player-state-changed") {
                            // The flat field is "param-media-player-state", not "param-state" (capture). A
                            // mismatch here is silent: the branch is reached and finds nothing, so the
                            // "unhandled shape" debug log below does not fire.
                            if let Some(state) =
                                effective.get("param-media-player-state").and_then(Value::as_str)
                            {
                                if let Some(title) =
                                    effective.get("param-channel-title").and_then(Value::as_str)
                                {
                                    let _ = event_tx.send(Event::MediaChannelChanged(title.to_string())).await;
                                }
                                let _ = event_tx.send(Event::MediaPlayerStateChanged(state.to_string())).await;
                            } else if let Some(raw_xml) = effective.get("_raw_xml").and_then(Value::as_str) {
                                if let Ok(info) = quick_xml::de::from_str::<crate::ecp::MediaPlayerInfo>(raw_xml) {
                                    if let Some(plugin) = &info.plugin {
                                        let _ = event_tx.send(Event::MediaChannelChanged(plugin.name.clone())).await;
                                    }
                                    let _ = event_tx.send(Event::MediaPlayerStateChanged(info.state)).await;
                                }
                            }
                        } else if response == Some("query-media-player") {
                            if let Some(raw_xml) = effective.get("_raw_xml").and_then(Value::as_str) {
                                if let Ok(info) = quick_xml::de::from_str::<crate::ecp::MediaPlayerInfo>(raw_xml) {
                                    if let Some(plugin) = &info.plugin {
                                        let _ = event_tx.send(Event::MediaChannelChanged(plugin.name.clone())).await;
                                    }
                                    let _ = event_tx.send(Event::MediaPlayerStateChanged(info.state)).await;
                                }
                            }
                        } else {
                            debug!(message = %text, "notifications: message matched no handled shape, likely an unrelated ecp-2 message, ignored");
                        }
                    }
                    Message::Ping(data) => {
                        if let Err(err) = ws.send(Message::Pong(data)).await {
                            warn!(%err, "notifications: pong reply failed");
                            return;
                        }
                    }
                    Message::Close(frame) => {
                        debug!(?frame, "notifications: ecp-2 websocket closed by Roku");
                        return;
                    }
                    _ => {}
                }
            }
        }
    }
}
