# Developing Ralf

Building, running, and the technical notes behind Ralf. For what the app does, see the [README](../README.md).

Ralf is an adaptive GTK 4 and libadwaita Roku remote written in Rust. It controls a Roku through ECP, Roku's external control protocol, and plays the Roku's Private Listening audio on the local device.

## Layout

- `src/ecp.rs`: the ECP HTTP API. Device info, media player state, keypresses (including press and release for hold-to-talk), text entry, app launch, app list and icons, and the active app.
- `src/notifications.rs`: one ECP-2 websocket session per selected device. It subscribes to Roku's pushed notifications: the play state, which drives the play button's icon and MPRIS, and text field open, change, and close, which drive the keyboard.
- `src/discovery.rs`, `src/subnet_scan.rs`: finding Rokus. See Discovery.
- `src/saved_devices.rs`, `src/last_device.rs`, `src/favorite_apps.rs`, `src/icon_cache.rs`: small JSON files and a cache. Saved devices and favorite apps are keyed by USN, since a device's IP changes with DHCP renewals.
- `src/listening.rs`: Private Listening. See Private Listening.
- `src/mpris.rs`: the MPRIS player shown while Private Listening is on, as `org.mpris.MediaPlayer2.net.dunevent.Ralf`. Play and Pause send Roku's single play/pause key only when it changes the state asked for. Next and Previous send Fwd and Rev. Status and the channel name follow Roku's notifications.
- `src/ui/window.rs`: the window. An `AdwNavigationSplitView` with the device list in the sidebar and the remote as the content page. It collapses to one pane below 720 px. The split view needs about 626 px uncollapsed (measured with the older, narrower d-pad); a threshold below its true minimum logs `AdwNavigationSplitView exceeds AdwApplicationWindow width` on every resize through the gap.
- `data/`: the desktop file, the app icon, and three bundled symbolic icons (`arrow4-left-symbolic`, `headphones-muted-symbolic`, `emergency-number-symbolic`). `build.rs` compiles `data/resources.gresource.xml` and `main.rs` registers it. To add an icon, put the SVG in `data/icons/scalable/actions/`, add a `<file>` line to the gresource XML, and reference it by file name without `.svg`.

## Building

```sh
cargo build --release
```

Needs libadwaita 1.6 (the Discover Devices sheet is an `AdwBottomSheet`) with the GTK 4 version it requires, and GStreamer 1.x with the base and good plugin sets (RTP, Opus, PulseAudio).

### Flatpak

```sh
build-aux/dev.sh
```

`dev.sh` builds for this machine's architecture, the other one (x86_64 or aarch64, under QEMU user emulation), or both, and writes bundles to `dist/` and/or installs the build. Cargo runs inside the GNOME 51 SDK, so only changed code is rebuilt. The manifest, `build-aux/net.dunevent.Ralf.json`, compiles with network access and does not vendor crates.

The manifest holds the permissions Ralf needs: network, PulseAudio, and `--own-name=org.mpris.MediaPlayer2.net.dunevent.Ralf` for MPRIS.

## Running

```sh
RUST_LOG=ralf=debug target/release/ralf
```

Logs go to stderr. Debug level shows discovery, the ECP-2 session, the RTCP exchange, and a Private Listening statistics line every 5 seconds.

Private Listening reads these environment variables:

| Variable | Default | Meaning |
| --- | --- | --- |
| `RALF_AUDIO_BUFFER_MS` | 1350 | Starting size of the playout ring. `0` selects the plain GStreamer sink path. |
| `RALF_AUDIO_BUFFER_STEP_MS` | 100 | Growth after each underrun. `0` turns growth off. |
| `RALF_AUDIO_BUFFER_MAX_MS` | 2850 | Ceiling for the ring. |
| `RALF_INGEST_JITTER_MS` | 100 | Latency of the ingest jitter buffer. |
| `RALF_PLAYOUT_QUEUE_MS` | 200 | Audio queued in front of the sink. |
| `RALF_SINK_BUFFER_MS` | 300 | Buffer of the PulseAudio sink. |
| `RALF_SNIFF_ECP2` | unset | Logs the ECP-2 notification stream, to find what a device broadcasts. |
| `RALF_PROBE_ENDPOINTS` | unset | Probes candidate ECP endpoints on the selected device and logs the responses (`EcpClient::probe_endpoints`). |

## Private Listening

### Protocol

Nothing streams until an authenticated ECP-2 websocket session (`ws://{ip}:8060/ecp-session`, SHA-1 challenge and response) sends a `set-audio-output` message naming where the Roku should send audio. RTP with Opus then arrives. In parallel, a hand-written RTCP exchange of APP packets (`VDLY`, `CVER`, `XDLY`, `NCLI`) negotiates the audio and video sync delay, then settles into a keepalive. The RTCP is a Roku extension that GStreamer's `rtpbin` does not know. It shares one socket with the RTP, since the Roku expects RTCP from the RTP port. The wire format is in the module comment of `listening.rs`.

`VDLY` asks the Roku to delay the video by the total audio delay. It is sent once at session start and again when an underrun grows the buffer; the Roku does not always acknowledge a mid-session change with `XDLY`. If the Roku answers with a different `XDLY`, that value is adopted and sent back.

### Audio path

Raw packets are received on Ralf's socket and pushed into a GStreamer ingest pipeline:

```
appsrc ! rtpjitterbuffer do-lost=true ! rtpopusdepay ! opusdec plc=true ! audioconvert ! audioresample ! appsink
```

Decoded audio goes into a ring buffer that Ralf owns. The thread `ralf-playout` takes 20 ms chunks from it into `appsrc ! pulsesink`. The ring hides scheduling stalls of the receiving thread, which run at about 55 a minute on the development phone, last 100 to 400 ms, and are mostly time in the kernel. Their cause is not known.

- The kernel queue of the RTP socket is requested at 4 MiB, since the default dropped datagrams during long stalls.
- `do-lost=true` with `plc=true` fills lost packets with Opus concealment.
- While the ring fills, silence plays. After an underrun the ring waits for its target before playing again and grows by the step.
- The audio delay is the ingest jitter, the ring, the queue, the sink buffer, and a 50 ms allowance. Defaults give 2000 ms.
- After a stall the sink clock can run ahead of the buffers' timestamps and the sink discards them as late. Timestamps are shifted to stay about one sink buffer ahead of the clock. This runs only while the pipeline is Playing, since the base time is stale until then.

### Staying in sync

The level of ring plus queue is averaged over about 3 seconds, because the stalls swing the raw level by 100 to 200 ms without moving the audible delay. When the average is 80 ms off target, a correction runs until it is within 20 ms: every 200 ms it drops (too much buffered) or repeats (too little) about 10 ms, so playback runs about 5% fast or slow. Each splice is placed where the waveform matches best, searched over 5 to 15 ms and blended over 5 ms. Fixed-length splices produced a low tap in voices. A backlog more than 3 seconds over target is cut at once.

### Pause, resume, and the shell

Pausing mutes at once and holds the unplayed audio, so resuming plays it. Leaving the content while paused discards it.

### Statistics line

The debug line has the state, `ring_ms`, `queue_ms`, `target_ms`, `underruns`, `trimmed_ms`, `caught_up_ms` and `refilled_ms` (audio dropped and repeated by corrections), `rebases`, `peak`, `rx_ms` (audio received), `num_late` and `num_lost` (from the jitter buffer), `udp_drops` (kernel drops on the RTP socket), and `lead_ms` (how far ahead of the sink clock the audio is queued).

### Limits

- The ring grows after underruns and never shrinks within a session.
- Behavior with delays above about 2270 ms is not verified with a Roku.
- The RTCP keepalive carries no loss or jitter statistics.

## Discovery

SSDP `M-SEARCH` for `roku:ecp` goes out on each local non-loopback IPv4 interface separately, with `IP_MULTICAST_IF` set per interface through `socket2`, so multicast does not leave through the wrong network card on multi-homed machines.

Behind a default-deny stateful firewall the Rokus' unicast replies never match the multicast query in connection tracking and are dropped. When SSDP finds nothing, `discover_with_fallback` scans the local subnet for TCP connections to port 8060 and confirms Rokus with `/query/device-info`. Ordinary outbound TCP is not affected. The scan covers at most 1024 addresses, centered on the machine's own address when the subnet is larger.

Results stream into the Discover sheet as each device is confirmed. Saved devices are filtered out. Selecting a result saves it at once. "Add by IP address" checks the address with a device-info query before saving.

If devices are not found, run with `RUST_LOG=ralf=debug` and open Discover Devices. The `interfaces=[...]` line shows what SSDP used. `scanning subnet for Roku devices count=N` shows the fallback ran, and `subnet scan finished count=0` means nothing answered on port 8060. To see the SSDP replies and the firewall's counters:

```sh
sudo tcpdump -i any -n port 1900
sudo iptables -L -n -v
```

## Async and GTK

`rt.rs` holds one tokio runtime for the app's lifetime. Async work from a GTK callback follows this shape:

```rust
let (tx, rx) = async_channel::bounded(1);
crate::rt::handle().spawn(async move {
    let result = something_async().await;
    let _ = tx.send(result).await;
});
glib::spawn_future_local(async move {
    if let Ok(result) = rx.recv().await {
        // update widgets, on the GTK thread
    }
});
```

`ui/window.rs::spawn_discovery` is a working example.

## Not done

- No automated tests. The RTCP and RTP packet builders and the discovery fallback are hand-written binary logic with no regression coverage.
- Voice search with the device's own microphone. The Roku mobile app streams phone audio to the Roku by a protocol that is not documented and not implemented. The voice button sends the Search key press and release, which starts the Roku's own listening.

## Licensing and releases

Ralf is GPL-3.0-or-later (`LICENSE`). Releases follow the newest `<release>` in `data/net.dunevent.Ralf.metainfo.xml`, whose version must match `Cargo.toml`. The Forgejo workflow tags it on pushes to main.
