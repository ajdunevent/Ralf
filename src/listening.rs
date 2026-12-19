//! Private Listening (Roku's headphone/audio-streaming mode).
//!
//! ## Origin
//!
//! The protocol is undocumented. This is a port of a working open-source client,
//! [alin23/roku-audio-receiver] (Python + GStreamer).
//!
//! The ECP-2 websocket handshake and Roku's RTCP APP packets (VDLY/CVER/XDLY/NCLI,
//! below) are hand-rolled: GStreamer's `rtpbin` has no equivalent for the
//! Roku-specific `VDLY` packet. The RTP audio path (receive, jitter-buffer, Opus
//! decode, playback) is GStreamer (`rtpjitterbuffer` + `rtpopusdepay` + `opusdec` +
//! an audio sink, fed via `appsrc`, see `build_audio_pipeline`).
//!
//! [alin23/roku-audio-receiver]: https://github.com/alin23/roku-audio-receiver
//!
//! ## The protocol, end to end
//!
//! 1. **ECP-2 websocket session setup** (`ecp2_setup`). Nothing streams until an
//!    authenticated websocket tells the Roku where to send audio.
//!      - Connect to `ws://{roku_ip}:8060/ecp-session`, subprotocol `ecp-2`,
//!        `Origin: Android` header.
//!      - Roku sends `{"notify":"authenticate","param-challenge":"..."}`.
//!      - Respond with `base64(SHA1(challenge + AUTH_KEY))` as `param-response`.
//!        `AUTH_KEY` is a fixed constant obfuscated with a substitution cipher over
//!        a hardcoded UUID-shaped string (see `auth_key_bytes`); it is the same in
//!        every client and is not a security mechanism.
//!      - Once Roku responds `{"response":"authenticate","status":"200"}`, send
//!        `set-audio-output` with `param-devname` =
//!        `"{our_ip}:{RTP_PORT}:{DEVNAME_LATENCY_MS}:{SAMPLES_PER_PACKET}"` and
//!        `param-audio-output: "datagram"`. This starts the stream.
//!      - The websocket must stay open for the session to continue.
//!
//! 2. **RTP audio** (`rtp_receive_loop`): arrives at `RTP_PORT` as soon as
//!    `set-audio-output` succeeds, independent of the RTCP handshake. Raw packets go
//!    byte for byte to a GStreamer pipeline via `appsrc` (`build_audio_pipeline`).
//!    The pipeline is built on the first received packet, since the caps need its
//!    RTP payload type (`rtp_payload_type`); Roku's ECP-2 protocol does not
//!    document one.
//!
//! 3. **RTCP handshake** (`rtcp_loop`), on a 200ms send tick as in the reference
//!    client:
//!      - Send an RTCP APP packet named `VDLY` ("Audio/Video sync DeLaY"), 4 bytes
//!        of big-endian **microseconds** (desired delay in ms × 1000), to
//!        `{roku_ip}:RTCP_SEND_PORT`.
//!      - Roku replies with an APP packet `XDLY` ("cross sync delay"), same
//!        encoding, echoing the delay it will use, which may differ from the
//!        request. On a mismatch the target is updated and `VDLY` resent (converges
//!        quickly).
//!      - Once `XDLY` matches, send an APP packet `CVER` (client version), 4 raw
//!        ASCII bytes `"0002"`.
//!      - Roku also sends an APP packet `NCLI` ("new client"), an ack with no
//!        payload to interpret.
//!      - Once `VDLY` is sent, `XDLY` received, `CVER` sent, and `NCLI` received,
//!        plain RTCP Receiver Reports go out every 200ms as a keepalive.
//!
//!    RTCP APP packet wire format (RFC3550 §6.7): 4-byte header (V/P/subtype,
//!    PT=204, length), 4-byte SSRC (0 here, as in the reference client), 4-byte
//!    ASCII name, 4 bytes of data.
//!
//! ## Known simplifications and constraints
//!
//! - The keepalive's RR half has `RC=0` (no loss/jitter statistics); the reference
//!   client sends one computed by `rtpbin`. This only affects the Roku's internal
//!   QoS decisions. A bare RR with no SDES mattered a lot; see `build_sdes_packet`.
//! - Some Roku firmware never sends `XDLY` (packet capture) while streaming RTP
//!   normally. `rtcp_loop` times out waiting (`XDLY_TIMEOUT`) and proceeds to
//!   `CVER`/keepalive: waiting indefinitely caused "plays briefly then the Roku
//!   shows disconnected".
//! - The Roku also stopped RTP within a couple of seconds with continuous RR+SDES
//!   flowing, and no RTCP-side change affected that. Roku sends WebSocket Pings on
//!   the ECP-2 connection; `tungstenite` does not auto-reply, and a catch-all match
//!   arm dropped them unanswered. `ecp2_keepalive` replies with `Pong` and pings
//!   every `WS_PING_INTERVAL`, as Roam does (its developer keeps that connection in
//!   use for the whole session).

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_tungstenite::{tungstenite::Message, MaybeTlsStream, WebSocketStream};
use tracing::{debug, info, warn};

use gstreamer as gst;
use gstreamer_app as gst_app;
use gstreamer::prelude::*;

pub const RTP_PORT: u16 = 6970;
/// Requested kernel receive queue for the RTP socket.
const RTP_RECV_BUFFER_BYTES: usize = 4 * 1024 * 1024;
/// Roku's fixed listening port for our outgoing RTCP (APP handshake packets, then
/// Receiver Reports).
const RTCP_SEND_PORT: u16 = 5150;
/// Port the Roku sends its RTCP to (the APP packets it initiates: `XDLY`, `NCLI`).
const RTCP_RECV_PORT: u16 = 6971;

const CLOCK_RATE: u32 = 48_000;
const OPUS_CHANNELS: usize = 2;
/// 20ms frames at 48kHz, sent to the Roku as part of `param-devname`.
const SAMPLES_PER_PACKET: u32 = CLOCK_RATE / 50;
/// The 4th `param-devname` field. A jitter-buffer-latency parameter in the
/// reference client (a `rtpbin` setting) that is also sent to the Roku, so the same
/// value (97) is used.
const DEVNAME_LATENCY_MS: u32 = 97;

const RTCP_TICK: std::time::Duration = std::time::Duration::from_millis(200);

/// `rtpjitterbuffer`'s configured latency (see `build_audio_pipeline`).
///
/// | latency (ms) | lag       | jitter |
/// |---------------|-----------|--------|
/// | 200           | 200-400ms | none   |
/// | 100           | ?         | infrequent, jarring skips: an audible jump forward mid-word (not a dropout, click, or pop), imperceptible during silence. `rtpjitterbuffer` skips ahead on a packet too late to be useful, and ordinary home WiFi jitter occasionally exceeds 100ms. |
///
/// 1500 was tried and reverted: `num-late` and `num-lost` stayed at zero at both 200
/// and 1500, and the one session at 1500 had frequent, mechanically regular ~200ms
/// timestamp jumps that sounded worse than the occasional larger jumps of other
/// sessions, with no underflow warnings.
///
/// A starting value: `ratchet_jitter_latency` (in `rtp_receive_loop`) watches
/// `rtpjitterbuffer`'s stats each session and raises this live if lateness appears,
/// up to `JITTER_RATCHET_MAX_MS` (2000). A constant generous enough for a bad
/// network would waste latency on a good one.
const RTP_JITTER_BUFFER_LATENCY_MS: u32 = 200;

/// How often `ratchet_jitter_latency` checks `rtpjitterbuffer`'s stats for a latency
/// bump.
const JITTER_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// Added to `rtpjitterbuffer`'s `latency` each time the ratchet detects new late
/// packets since the last check.
const JITTER_RATCHET_STEP_MS: u32 = 100;

/// Generous because a tighter cap cannot be validated without degrading a network on
/// purpose. Too high costs lag only on a network bad enough to need it; too low
/// makes the ratchet fail at its job. The ratchet grows only on observed lateness.
const JITTER_RATCHET_MAX_MS: u32 = 2000;

/// Allowance for latency not independently controlled: decode (`opusdec`), format
/// conversion (`audioconvert`/`audioresample`) and sink buffering. A starting guess
/// for `DEFAULT_SYNC_DELAY_MS`, a fallback until `build_audio_pipeline` queries
/// GStreamer for the real negotiated latency (see that function and the
/// `sync_delay_tx`/`sync_delay_rx` channel in `start`). Correct VDLY keeps audio
/// and video in sync with each other at any total latency; it does not reduce that
/// latency.
const ESTIMATED_PIPELINE_OVERHEAD_MS: u32 = 50;

/// Fallback starting point for the sync delay negotiation, used until
/// `build_audio_pipeline` reports a measured value on `sync_delay_tx` (see `start`).
/// XDLY has never arrived on this firmware, so if the measurement failed silently
/// this would be the only value used for the session.
const DEFAULT_SYNC_DELAY_MS: u32 = RTP_JITTER_BUFFER_LATENCY_MS + ESTIMATED_PIPELINE_OVERHEAD_MS;

const CLIENT_VERSION: &[u8; 4] = b"0002";
const AUTH_KEY_SEED: &str = "95E610D0-7C29-44EF-FB0F-97F1FCE4C297";

pub type EcpWs = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// A running Private Listening session. Dropping it (or calling `stop`) tears down
/// the RTP/RTCP sockets, closes the ECP-2 websocket, and stops the audio pipeline:
/// background tasks observe a shared stop signal and wind down, including the
/// GStreamer pipeline (owned by `rtp_receive_loop`'s task).
pub struct ListeningHandle {
    stop_tx: watch::Sender<bool>,
    _tasks: Vec<tokio::task::JoinHandle<()>>,
    /// The RTP reader thread's handle. A plain OS thread rather than a tokio task (see
    /// `spawn_rtp_reader_thread`), so it cannot share `_tasks`'s `JoinHandle` type.
    _reader_thread: std::thread::JoinHandle<()>,
    /// Fires once, only if `ecp2_keepalive` hits one of its three "device is gone" exits
    /// (failed ping send, websocket error, Roku closing the connection); never on a
    /// requested stop (its `stop_rx` branch returns without touching this sender).
    /// Without it nothing outside `ecp2_keepalive` noticed the device was gone. The
    /// caller awaits this alongside `stop()` and calls `stop()` in response; this does
    /// not stop anything itself.
    pub device_lost_rx: async_channel::Receiver<()>,
}

impl ListeningHandle {
    /// Signals every background task to stop without waiting for them. The RTCP task
    /// sends a BYE packet asynchronously after this returns.
    pub fn stop(&self) {
        let _ = self.stop_tx.send(true);
    }
}

/// Reads and sums utime+stime from a `/proc/<pid>/stat`-formatted line. `comm`
/// (field 2) is wrapped in parentheses but can contain spaces and parentheses (a
/// process named `mk)sh` gives `(mk)sh)`; kernel behavior, per a Debian bug
/// report), so splitting on whitespace mis-numbers every later field. The tail is
/// sliced from after the last `)`; the remaining fields are fixed-position,
/// starting at field 3 (state), so utime/stime are the 12th/13th tokens.
fn parse_proc_stat_cpu_ticks(line: &str) -> Option<u64> {
    let last_paren = line.rfind(')')?;
    let tail = &line[last_paren + 1..];
    let fields: Vec<&str> = tail.split_whitespace().collect();
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some(utime + stime)
}

/// The `comm` field, via the same last-parenthesis approach as
/// `parse_proc_stat_cpu_ticks`.
fn parse_proc_stat_comm(line: &str) -> Option<String> {
    let first_paren = line.find('(')?;
    let last_paren = line.rfind(')')?;
    (last_paren > first_paren).then(|| line[first_paren + 1..last_paren].to_string())
}

/// One sample: system load average, this process's CPU-tick delta since the last
/// sample, and the top few other processes by CPU-tick delta over that window (what
/// else competed for the CPU).
struct SystemSnapshot {
    load_1min: f64,
    self_cpu_ticks_delta: u64,
    top_others: Vec<(String, u64)>,
}

/// The `/proc` scan: blocking filesystem I/O across all running processes, so always
/// called via `tokio::task::spawn_blocking` (see `spawn_system_monitor`).
///
/// Takes and returns `prev_ticks` by value so it can move into and out of the
/// `spawn_blocking` closure across await points; a `&mut` borrow cannot cross a
/// `'static`-bounded closure.
fn take_system_snapshot(
    self_pid: u32,
    prev_ticks: std::collections::HashMap<u32, u64>,
) -> (Option<SystemSnapshot>, std::collections::HashMap<u32, u64>) {
    let Ok(loadavg) = std::fs::read_to_string("/proc/loadavg") else {
        return (None, prev_ticks);
    };
    let Some(load_1min) = loadavg.split_whitespace().next().and_then(|s| s.parse().ok()) else {
        return (None, prev_ticks);
    };

    let mut current: std::collections::HashMap<u32, (String, u64)> = std::collections::HashMap::new();
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            let Ok(line) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                continue;
            };
            let Some(ticks) = parse_proc_stat_cpu_ticks(&line) else {
                continue;
            };
            let comm = parse_proc_stat_comm(&line).unwrap_or_else(|| "?".to_string());
            current.insert(pid, (comm, ticks));
        }
    }

    let self_ticks = current.get(&self_pid).map_or(0, |(_, t)| *t);
    let self_prev = prev_ticks.get(&self_pid).copied().unwrap_or(self_ticks);
    let self_cpu_ticks_delta = self_ticks.saturating_sub(self_prev);

    let mut top_others: Vec<(String, u64)> = current
        .iter()
        .filter(|(pid, _)| **pid != self_pid)
        .filter_map(|(pid, (comm, ticks))| {
            let prev = prev_ticks.get(pid).copied().unwrap_or(*ticks);
            let delta = ticks.saturating_sub(prev);
            (delta > 0).then(|| (comm.clone(), delta))
        })
        .collect();
    top_others.sort_by(|a, b| b.1.cmp(&a.1));
    top_others.truncate(5);

    let new_prev_ticks = current.into_iter().map(|(pid, (_, ticks))| (pid, ticks)).collect();

    (Some(SystemSnapshot { load_1min, self_cpu_ticks_delta, top_others }), new_prev_ticks)
}

/// System-state observation alongside a session. `boost_streaming_thread_priority`
/// (real-time priority) mitigates a hypothesis, CPU contention preempting this
/// pipeline's threads, that was previously inferred only from `rtpjitterbuffer`
/// stats.
///
/// Reads `/proc` instead of shelling out to `top`/`pidstat`: an external process on
/// an interval would add scheduling noise to a measurement of scheduling behavior,
/// and the data lands in the same file log.
///
/// Stops through the same `stop_rx`/`watch::channel` as the other session tasks (set
/// up in `start`).
async fn spawn_system_monitor(mut stop_rx: watch::Receiver<bool>) {
    let self_pid = std::process::id();
    let mut prev_ticks: std::collections::HashMap<u32, u64> = std::collections::HashMap::new();
    let mut prev_task_stats: std::collections::HashMap<&'static str, (u64, u64)> =
        std::collections::HashMap::new();
    // Standard Linux value (sysconf(_SC_CLK_TCK)); not queried dynamically.
    const CLK_TCK: f64 = 100.0;
    const SAMPLE_INTERVAL_SECS: u64 = 2;

    loop {
        tokio::select! {
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() {
                    return;
                }
            }
            _ = tokio::time::sleep(std::time::Duration::from_secs(SAMPLE_INTERVAL_SECS)) => {
                let (snapshot, returned_ticks) =
                    tokio::task::spawn_blocking(move || take_system_snapshot(self_pid, prev_ticks))
                        .await
                        .unwrap_or((None, std::collections::HashMap::new()));
                prev_ticks = returned_ticks;

                if let Some(snap) = snapshot {
                    let self_cpu_pct =
                        (snap.self_cpu_ticks_delta as f64 / CLK_TCK / SAMPLE_INTERVAL_SECS as f64) * 100.0;
                    let top_other_processes = snap
                        .top_others
                        .iter()
                        .map(|(comm, ticks)| {
                            let pct = (*ticks as f64 / CLK_TCK / SAMPLE_INTERVAL_SECS as f64) * 100.0;
                            format!("{comm}={pct:.0}%")
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    debug!(
                        load_1min = snap.load_1min,
                        ralf_cpu_pct = format!("{self_cpu_pct:.0}%"),
                        top_other_processes,
                        "system snapshot"
                    );
                }
                log_task_poll_stats(&mut prev_task_stats);
            }
        }
    }
}

/// Poll count and time spent inside `poll` for one named async task, summed
/// across every task spawned under that name.
struct TaskPollStats {
    name: &'static str,
    polls: std::sync::atomic::AtomicU64,
    busy_ns: std::sync::atomic::AtomicU64,
}

static TASK_POLL_STATS: std::sync::Mutex<Vec<Arc<TaskPollStats>>> =
    std::sync::Mutex::new(Vec::new());

/// Wraps `fut` so each `poll` is counted and timed under `name`. A task that
/// spins shows up in `log_task_poll_stats` as a huge poll count with busy time
/// near the full interval.
fn counted<F>(
    name: &'static str,
    fut: F,
) -> impl std::future::Future<Output = F::Output> + Send + 'static
where
    F: std::future::Future + Send + 'static,
{
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    let stats = {
        let mut all = TASK_POLL_STATS.lock().unwrap_or_else(|e| e.into_inner());
        match all.iter().find(|s| s.name == name) {
            Some(existing) => existing.clone(),
            None => {
                let created = Arc::new(TaskPollStats {
                    name,
                    polls: AtomicU64::new(0),
                    busy_ns: AtomicU64::new(0),
                });
                all.push(created.clone());
                created
            }
        }
    };
    let mut fut = Box::pin(fut);
    std::future::poll_fn(move |cx| {
        let started = std::time::Instant::now();
        let result = fut.as_mut().poll(cx);
        stats.polls.fetch_add(1, Relaxed);
        stats
            .busy_ns
            .fetch_add(started.elapsed().as_nanos() as u64, Relaxed);
        result
    })
}

/// Logs, per named task, the polls and poll time since the previous call.
fn log_task_poll_stats(prev: &mut std::collections::HashMap<&'static str, (u64, u64)>) {
    use std::sync::atomic::Ordering::Relaxed;
    let all = TASK_POLL_STATS.lock().unwrap_or_else(|e| e.into_inner());
    let mut parts = Vec::new();
    for stats in all.iter() {
        let polls = stats.polls.load(Relaxed);
        let busy_ns = stats.busy_ns.load(Relaxed);
        let (prev_polls, prev_busy_ns) =
            prev.insert(stats.name, (polls, busy_ns)).unwrap_or((0, 0));
        if polls > prev_polls {
            parts.push(format!(
                "{}={} polls/{}ms",
                stats.name,
                polls - prev_polls,
                busy_ns.saturating_sub(prev_busy_ns) / 1_000_000
            ));
        }
    }
    if !parts.is_empty() {
        debug!(tasks = parts.join(", "), "task poll stats");
    }
}

/// Starts a Private Listening session against `roku_ip`. On success the ECP-2
/// handshake is complete and Roku has been told to stream; audio flows once the first
/// RTP packet arrives and `rtp_receive_loop` builds the pipeline (see
/// `build_audio_pipeline`). The returned `ListeningHandle` must be kept alive for
/// playback to continue.
pub async fn start(roku_ip: String, friendly_name: String) -> Result<ListeningHandle> {
    let local_ip = local_ip_for(&roku_ip).await?;
    debug!(local_ip, roku_ip, "resolved local IP for param-devname");

    // Sockets are bound before telling the Roku where to send, so a stream cannot start
    // before they listen.
    //
    // rtp_socket also sends the outgoing RTCP (VDLY/CVER/RR): the reference client's
    // GStreamer pipeline sets `bind-port={RTP_PORT}` on its RTCP sink, so RTCP is
    // sourced from the RTP port. GStreamer's `udpsrc` cannot bind RTP_PORT itself for
    // the same reason: this socket has to stay ours (see `rtp_receive_loop`).
    let rtp_socket = UdpSocket::bind(("0.0.0.0", RTP_PORT))
        .await
        .with_context(|| format!("binding RTP socket on port {RTP_PORT} (already in use by another private-listening session?)"))?;
    // Two independent handles on the same socket (same local port, so RTCP is still
    // sourced from the RTP port). `rtp_receive_loop`'s recv runs on a dedicated
    // blocking OS thread (see `spawn_rtp_reader_thread`) that needs its own
    // `std::net::UdpSocket` handle instead of coordinating with `rtcp_loop`'s
    // concurrent sends through one Arc<UdpSocket>.
    let rtp_std_socket = rtp_socket.into_std().context("converting RTP socket to std for the dedicated reader thread")?;
    // The default queue (about 200 KB) overflowed during reader stalls of a
    // second or more, and the kernel silently dropped datagrams. The kernel
    // clamps the request to net.core.rmem_max, so the effective size is
    // read back.
    {
        let sock = socket2::SockRef::from(&rtp_std_socket);
        if let Err(e) = sock.set_recv_buffer_size(RTP_RECV_BUFFER_BYTES) {
            warn!(error = %e, "could not enlarge the RTP receive buffer");
        }
        info!(
            requested = RTP_RECV_BUFFER_BYTES,
            effective = sock.recv_buffer_size().unwrap_or(0),
            "RTP receive buffer"
        );
    }
    rtp_std_socket.set_nonblocking(false).context("setting RTP socket to blocking mode")?;
    let rtp_reader_socket = rtp_std_socket.try_clone().context("cloning RTP socket for the reader thread")?;
    let rtp_send_std_socket = rtp_std_socket;
    rtp_send_std_socket.set_nonblocking(true).context("restoring RTP socket to non-blocking mode")?;
    let rtp_send_socket = UdpSocket::from_std(rtp_send_std_socket).context("converting RTP socket back to async for RTCP sends")?;
    let rtcp_recv_socket = UdpSocket::bind(("0.0.0.0", RTCP_RECV_PORT))
        .await
        .context("binding RTCP receive socket")?;
    let roku_rtcp_addr: SocketAddr = format!("{roku_ip}:{RTCP_SEND_PORT}")
        .parse()
        .context("parsing Roku RTCP address")?;

    // Awaited, not spawned, so setup failures (bad auth, connection refused) reach the
    // caller instead of dying in a detached task.
    let (ws, devname) = ecp2_setup(&roku_ip, &friendly_name, &local_ip).await?;

    let (stop_tx, stop_rx) = watch::channel(false);
    let own_buffer = OwnBufferConfig::from_env();
    let initial_sync_delay_ms = match own_buffer {
        Some(cfg) => {
            info!(?cfg, vdly_ms = cfg.sync_delay_ms(), "own audio buffer enabled");
            cfg.sync_delay_ms()
        }
        None => DEFAULT_SYNC_DELAY_MS,
    };
    // Carries the GStreamer-measured pipeline latency from rtp_receive_loop (which
    // builds and queries the pipeline) to rtcp_loop (which needs it for VDLY, and
    // may send an initial VDLY before the pipeline exists, since RTCP and RTP are
    // independent tasks). rtcp_loop resends VDLY if it already sent the initial
    // value when a measurement arrives, the same path used when Roku's XDLY asks
    // for a different value.
    let (sync_delay_tx, sync_delay_rx) = watch::channel(initial_sync_delay_ms);
    // See `ListeningHandle::device_lost_rx`: bounded(1) suffices since it fires at most
    // once per session.
    let (device_lost_tx, device_lost_rx) = async_channel::bounded(1);

    // Bridges stop_rx (async, watch-based) into a flag the plain OS thread of
    // `spawn_rtp_reader_thread` polls after each timed-out recv_from (see that function
    // for why `Arc<AtomicBool>` rather than `watch::Receiver`).
    let reader_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let reader_stop = reader_stop.clone();
        let mut stop_rx = stop_rx.clone();
        crate::rt::handle().spawn(async move {
            let _ = stop_rx.changed().await;
            reader_stop.store(true, std::sync::atomic::Ordering::Relaxed);
        });
    }
    let (packet_tx, packet_rx) = async_channel::bounded(RTP_READER_CHANNEL_CAPACITY);
    let reader_handle = spawn_rtp_reader_thread(rtp_reader_socket, packet_tx, reader_stop);

    let ecp_task = crate::rt::handle().spawn(counted(
        "ecp2_keepalive",
        ecp2_keepalive(ws, devname, stop_rx.clone(), device_lost_tx),
    ));
    let system_monitor_task = crate::rt::handle().spawn(counted(
        "system_monitor",
        spawn_system_monitor(stop_rx.clone()),
    ));
    let rtp_task = crate::rt::handle().spawn(counted(
        "rtp_receive_loop",
        rtp_receive_loop(packet_rx, stop_rx.clone(), sync_delay_tx, own_buffer),
    ));
    let rtcp_task = crate::rt::handle().spawn(counted(
        "rtcp_loop",
        rtcp_loop(
            rtp_send_socket,
            rtcp_recv_socket,
            roku_rtcp_addr,
            stop_rx,
            sync_delay_rx,
        ),
    ));

    info!(roku_ip, "private listening started");

    Ok(ListeningHandle {
        stop_tx,
        _tasks: vec![ecp_task, system_monitor_task, rtp_task, rtcp_task],
        _reader_thread: reader_handle,
        device_lost_rx,
    })
}

/// Our IP as seen when routing to `roku_ip`, the address the Roku is told to stream
/// to. Uses UDP `connect()` to resolve the local route; no packets are sent.
async fn local_ip_for(roku_ip: &str) -> Result<String> {
    let socket = UdpSocket::bind("0.0.0.0:0")
        .await
        .context("binding local-address probe socket")?;
    socket
        .connect((roku_ip, 80))
        .await
        .context("connecting probe socket (for local address discovery only, no data is sent)")?;
    Ok(socket.local_addr().context("reading local address")?.ip().to_string())
}


/// Roku's ECP-2 auth "key" is a fixed constant run through a hex-digit substitution
/// (each hex digit `d` maps to `(15 - d + offset) & 15`; non-hex characters pass
/// through). Reproduced from the reference implementation; not derived from a
/// documented algorithm.
fn char_transform(c: u8, offset: u8) -> u8 {
    let digit: i32 = match c {
        b'0'..=b'9' => (c - b'0') as i32,
        b'A'..=b'F' => (c - b'A' + 10) as i32,
        _ => return c,
    };
    let v = (15 - digit + offset as i32) & 15;
    if v < 10 {
        v as u8 + b'0'
    } else {
        v as u8 + b'A' - 10
    }
}

fn auth_key_bytes() -> Vec<u8> {
    AUTH_KEY_SEED.bytes().map(|c| char_transform(c, 9)).collect()
}

fn auth_response(challenge: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(challenge.as_bytes());
    hasher.update(auth_key_bytes());
    BASE64.encode(hasher.finalize())
}

/// Connects to the ecp-2 websocket and completes the SHA1 challenge/response
/// handshake, shared by every ecp-2 use. Separate from `ecp2_setup` (which adds
/// `set-audio-output`) so `notifications.rs` can reuse it without audio-specific
/// code.
pub async fn ecp2_authenticate(roku_ip: &str, friendly_name: &str) -> Result<EcpWs> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::http::HeaderValue;

    let url = format!("ws://{roku_ip}:8060/ecp-session");
    let mut request = url.into_client_request().context("building ecp-2 request")?;
    request
        .headers_mut()
        .insert("Origin", HeaderValue::from_static("Android"));
    request
        .headers_mut()
        .insert("Sec-WebSocket-Protocol", HeaderValue::from_static("ecp-2"));

    let (mut ws, _response) = tokio_tungstenite::connect_async(request)
        .await
        .context("connecting to Roku's ecp-2 websocket (port 8060)")?;

    let mut request_id: u64 = 0;

    loop {
        let msg = ws
            .next()
            .await
            .context("ecp-2 websocket closed before authentication completed")?
            .context("ecp-2 websocket error during authentication")?;
        let Message::Text(text) = msg else { continue };
        debug!(message = %text, "ecp-2 received");
        let parsed: Value = serde_json::from_str(&text).context("parsing ecp-2 message")?;

        if let Some(challenge) = parsed.get("param-challenge").and_then(Value::as_str) {
            request_id += 1;
            let response = json!({
                "param-microphone-sample-rates": "1600",
                "param-response": auth_response(challenge),
                "request-id": request_id.to_string(),
                "param-client-friendly-name": friendly_name,
                "request": "authenticate",
                "param-has-microphone": "false",
            });
            ws.send(Message::Text(response.to_string().into()))
                .await
                .context("sending ecp-2 auth response")?;
            continue;
        }

        if parsed.get("response").and_then(Value::as_str) == Some("authenticate") {
            let status = parsed.get("status").and_then(Value::as_str);
            if status != Some("200") {
                bail!("ecp-2 authentication failed: {parsed}");
            }
            return Ok(ws);
        }
    }
}

/// Connects, authenticates, and sends `set-audio-output`. Returns the open websocket,
/// which must stay open for streaming to continue (see `ecp2_keepalive`).
async fn ecp2_setup(roku_ip: &str, friendly_name: &str, local_ip: &str) -> Result<(EcpWs, String)> {
    let mut ws = ecp2_authenticate(roku_ip, friendly_name).await?;

    let devname = format!("{local_ip}:{RTP_PORT}:{DEVNAME_LATENCY_MS}:{SAMPLES_PER_PACKET}");
    let set_audio = json!({
        "param-devname": devname,
        "param-audio-output": "datagram",
        "request": "set-audio-output",
        "request-id": "1",
    });
    ws.send(Message::Text(set_audio.to_string().into()))
        .await
        .context("sending set-audio-output")?;
    info!("private listening: audio output configured on Roku");
    Ok((ws, devname))
}

/// Development tool: opens the ecp-2 websocket and authenticates (as `ecp2_setup`
/// does), skips `set-audio-output` (no audio routing), and logs every message
/// received at `info` level, visible without `RUST_LOG=ralf=debug`, while the Roku
/// is operated through its remote, on-screen keyboard, or the official app. Showed
/// that text-field focus and contents are not broadcast over this channel (see
/// `EcpClient::probe_endpoints`). Enabled by the `RALF_SNIFF_ECP2` environment
/// variable (unset by default); see its call site in `ui/window.rs`.
pub async fn sniff_ecp2(roku_ip: String, friendly_name: String) {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::http::HeaderValue;

    let url = format!("ws://{roku_ip}:8060/ecp-session");
    let request = match url.into_client_request() {
        Ok(mut req) => {
            req.headers_mut().insert("Origin", HeaderValue::from_static("Android"));
            req.headers_mut()
                .insert("Sec-WebSocket-Protocol", HeaderValue::from_static("ecp-2"));
            req
        }
        Err(err) => {
            warn!(%err, "sniff: building ecp-2 request failed");
            return;
        }
    };

    let mut ws = match tokio_tungstenite::connect_async(request).await {
        Ok((ws, _)) => ws,
        Err(err) => {
            warn!(%err, "sniff: connecting to ecp-2 websocket failed");
            return;
        }
    };

    info!("sniff: connected, authenticating");
    let mut request_id: u64 = 0;
    let mut authenticated = false;

    loop {
        let msg = match ws.next().await {
            Some(Ok(msg)) => msg,
            Some(Err(err)) => {
                warn!(%err, "sniff: ecp-2 websocket error");
                return;
            }
            None => {
                info!("sniff: ecp-2 websocket closed");
                return;
            }
        };

        match msg {
            Message::Text(text) => {
                info!(message = %text, "sniff: ecp-2 message");
                let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };

                if !authenticated {
                    if let Some(challenge) = parsed.get("param-challenge").and_then(Value::as_str) {
                        request_id += 1;
                        let response = json!({
                            "param-microphone-sample-rates": "1600",
                            "param-response": auth_response(challenge),
                            "request-id": request_id.to_string(),
                            "param-client-friendly-name": friendly_name,
                            "request": "authenticate",
                            "param-has-microphone": "false",
                        });
                        if let Err(err) = ws.send(Message::Text(response.to_string().into())).await {
                            warn!(%err, "sniff: sending auth response failed");
                            return;
                        }
                    } else if parsed.get("response").and_then(Value::as_str) == Some("authenticate") {
                        if parsed.get("status").and_then(Value::as_str) == Some("200") {
                            authenticated = true;
                            info!("sniff: authenticated, now dumping every message received");
                        } else {
                            warn!(?parsed, "sniff: authentication failed");
                            return;
                        }
                    }
                }
                // No `set-audio-output` here: unlike `ecp2_setup`, this never asks Roku to stream,
                // to observe ordinary remote-control use undisturbed.
            }
            Message::Ping(data) => {
                if let Err(err) = ws.send(Message::Pong(data)).await {
                    warn!(%err, "sniff: pong reply failed");
                    return;
                }
            }
            Message::Close(frame) => {
                info!(?frame, "sniff: ecp-2 websocket closed by Roku");
                return;
            }
            _ => {}
        }
    }
}

/// Interval for pinging the ECP-2 websocket. After setup this app otherwise only
/// reads from it, while Roam's developer keeps the connection in use for the whole
/// session (every button press goes over it). Well under the ~2-3s window at which
/// the RTP stop was observed.
const WS_PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// Keeps the ECP-2 websocket open (required for streaming to continue) and drains
/// further messages until told to stop. Also pings it every `WS_PING_INTERVAL`.
///
/// `devname` is the identifier `ecp2_setup` sent as `param-devname` in
/// `set-audio-output`; it is needed again for `mobile-sas-disconnect` on the way
/// out. The official Roku Android app sends that request
/// (`x18.MOBILE_SAS_DISCONNECT`, wire value `"mobile-sas-disconnect"`, same
/// `param-devname`) when ending a Private Listening session (decompiled bytecode).
/// Best-effort (`let _ =`): the websocket is about to close, and Roku's connection
/// timeout reaches the same state.
async fn ecp2_keepalive(
    mut ws: EcpWs,
    devname: String,
    mut stop_rx: watch::Receiver<bool>,
    device_lost_tx: async_channel::Sender<()>,
) {
    let mut ping_ticker = tokio::time::interval(WS_PING_INTERVAL);
    loop {
        tokio::select! {
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() {
                    let disconnect = json!({
                        "request": "mobile-sas-disconnect",
                        "request-id": "2",
                        "param-devname": devname,
                    });
                    let _ = ws.send(Message::Text(disconnect.to_string().into())).await;
                    let _ = ws.close(None).await;
                    return;
                }
            }
            _ = ping_ticker.tick() => {
                if let Err(err) = ws.send(Message::Ping(Vec::new().into())).await {
                    warn!(%err, "failed to send ecp-2 websocket ping");
                    let _ = device_lost_tx.try_send(());
                    return;
                }
            }
            msg = ws.next() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        debug!(message = %text, "ecp-2 received (post-setup)");
                    }
                    Some(Ok(Message::Pong(_))) => {
                        debug!("ecp-2 pong received");
                    }
                    Some(Ok(Message::Ping(data))) => {
                        // tungstenite does not auto-reply to pings. They previously fell into the catch-all
                        // below and went unanswered.
                        debug!("ecp-2 ping received; replying with pong");
                        if let Err(err) = ws.send(Message::Pong(data)).await {
                            warn!(%err, "failed to send ecp-2 pong reply");
                            return;
                        }
                    }
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        warn!(%err, "ecp-2 websocket error");
                        let _ = device_lost_tx.try_send(());
                        return;
                    }
                    None => {
                        warn!("ecp-2 websocket closed by Roku");
                        let _ = device_lost_tx.try_send(());
                        return;
                    }
                }
            }
        }
    }
}


/// Packets `spawn_rtp_reader_thread` can queue before `send_blocking` blocks (moving
/// backpressure into its recv loop). About 10 seconds of audio at ~20ms packets: the
/// split lets the reader keep absorbing packets through a consumer stall that would
/// otherwise show as a gap in `rtp_receive_loop`'s timing. A few hundred small
/// packets cost little.
const RTP_READER_CHANNEL_CAPACITY: usize = 500;

/// Reads raw datagrams off `socket` on a dedicated OS thread and hands each to
/// `rtp_receive_loop` over `packet_tx`. Split out because ~200ms gaps in
/// `rtp_receive_loop`'s timing warning could be tokio worker-pool contention or
/// OS-level scheduling (or WiFi driver interrupt handling); a plain OS thread
/// separates the two. `rtpjitterbuffer`'s stats, which follow RTP timestamps, stayed
/// clean in every session.
///
/// `stop` is an `Arc<AtomicBool>`, not the usual `watch::Receiver<bool>`, because
/// this thread blocks in `recv_from` between packets, with a short read timeout
/// (`READER_STOP_POLL_INTERVAL`) so it checks `stop` during a lull. `start` bridges
/// the `watch::Receiver<bool>` into this flag with a small tokio task.
///
/// `packet_tx` is a bounded `async_channel::Sender` used via `send_blocking` (the
/// non-async entry point, safe from a plain thread): if `rtp_receive_loop` falls
/// behind, packets queue up to `RTP_READER_CHANNEL_CAPACITY` rather than being
/// dropped. `send_blocking` failing means the receiver was dropped and
/// `rtp_receive_loop` has exited.
fn spawn_rtp_reader_thread(
    socket: std::net::UdpSocket,
    packet_tx: async_channel::Sender<Vec<u8>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<()> {
    const READER_STOP_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);
    spawn_scheduling_canary(stop.clone());
    std::thread::spawn(move || {
        if let Err(err) = socket.set_read_timeout(Some(READER_STOP_POLL_INTERVAL)) {
            warn!(%err, "RTP reader thread: couldn't set read timeout, stop signal may be delayed");
        }
        let mut buf = [0u8; 2048];
        let sched_stat = ThreadSchedStat::open();
        if sched_stat.is_none() {
            warn!("RTP reader thread: /proc/thread-self/schedstat unavailable, gaps will be logged without a CPU breakdown");
        }
        let mut last_packet_at: Option<std::time::Instant> = None;
        let mut last_sched: Option<SchedSample> = None;
        loop {
            if stop.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            match socket.recv(&mut buf) {
                Ok(len) => {
                    let now = std::time::Instant::now();
                    let sched = sched_stat.as_ref().and_then(ThreadSchedStat::read);
                    if let Some(last) = last_packet_at {
                        let gap = now.duration_since(last);
                        if gap > std::time::Duration::from_millis(100) {
                            match stall_breakdown(gap, last_sched, sched) {
                                Some(b) => warn!(
                                    gap_ms = gap.as_millis(),
                                    on_cpu_ms = b.on_cpu_ms,
                                    run_queue_wait_ms = b.run_queue_wait_ms,
                                    blocked_ms = b.blocked_ms,
                                    user_ms = b.user_ms,
                                    system_ms = b.system_ms,
                                    cpu_before = b.cpu_before,
                                    cpu_after = b.cpu_after,
                                    freq_khz = b.freq_khz,
                                    "RTP reader thread: unusually long gap since the previous packet was read from the socket"
                                ),
                                None => warn!(
                                    gap_ms = gap.as_millis(),
                                    "RTP reader thread: unusually long gap since the previous packet was read from the socket"
                                ),
                            }
                        }
                    }
                    last_packet_at = Some(now);
                    last_sched = sched;
                    if packet_tx.send_blocking(buf[..len].to_vec()).is_err() {
                        return; // rtp_receive_loop has already exited
                    }
                }
                Err(err)
                    if err.kind() == std::io::ErrorKind::WouldBlock
                        || err.kind() == std::io::ErrorKind::TimedOut =>
                {
                    continue; // periodic stop-check wakeup
                }
                Err(err) => {
                    warn!(%err, "RTP reader thread: recv error");
                    continue;
                }
            }
        }
    })
}

/// Sleeps in 10ms steps on its own plain thread and logs any wake-up more
/// than 100ms late. Independent of the socket, so a late wake-up here at the
/// same moment as a reader-thread gap means the stall is not specific to the
/// reader. The logged CPU numbers show whether the two shared a core.
fn spawn_scheduling_canary(stop: Arc<std::sync::atomic::AtomicBool>) {
    const TICK: std::time::Duration = std::time::Duration::from_millis(10);
    const LATE_THRESHOLD: std::time::Duration = std::time::Duration::from_millis(100);
    std::thread::spawn(move || {
        let sched_stat = ThreadSchedStat::open();
        let mut last_tick_at = std::time::Instant::now();
        let mut last_sched = sched_stat.as_ref().and_then(ThreadSchedStat::read);
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            std::thread::sleep(TICK);
            let now = std::time::Instant::now();
            let sched = sched_stat.as_ref().and_then(ThreadSchedStat::read);
            let elapsed = now.duration_since(last_tick_at);
            if elapsed.saturating_sub(TICK) > LATE_THRESHOLD {
                match stall_breakdown(elapsed, last_sched, sched) {
                    Some(b) => warn!(
                        late_ms = elapsed.saturating_sub(TICK).as_millis(),
                        on_cpu_ms = b.on_cpu_ms,
                        run_queue_wait_ms = b.run_queue_wait_ms,
                        blocked_ms = b.blocked_ms,
                        user_ms = b.user_ms,
                        system_ms = b.system_ms,
                        cpu_before = b.cpu_before,
                        cpu_after = b.cpu_after,
                        freq_khz = b.freq_khz,
                        "scheduling canary: wake-up was late"
                    ),
                    None => warn!(
                        late_ms = elapsed.saturating_sub(TICK).as_millis(),
                        "scheduling canary: wake-up was late"
                    ),
                }
            }
            last_tick_at = now;
            last_sched = sched;
        }
    });
}

/// One reading of the calling thread's cumulative scheduler time, user and
/// system CPU time in clock ticks, and the core it last ran on.
#[derive(Clone, Copy)]
struct SchedSample {
    on_cpu_ns: u64,
    run_queue_wait_ns: u64,
    stat: Option<StatSample>,
}

#[derive(Clone, Copy)]
struct StatSample {
    user_ticks: u64,
    system_ticks: u64,
    cpu: u32,
}

/// How a wall-clock interval divides: running, ready but not scheduled, and
/// asleep. `user_ms` and `system_ms` split the running part into user-space
/// and kernel time at 10ms resolution. All of `user_ms`, `system_ms`,
/// `cpu_before`, `cpu_after`, and `freq_khz` are -1 when unknown.
struct StallBreakdown {
    on_cpu_ms: u64,
    run_queue_wait_ms: u64,
    blocked_ms: u64,
    user_ms: i64,
    system_ms: i64,
    cpu_before: i64,
    cpu_after: i64,
    /// Clock of `cpu_after` when the stall ended, not during it.
    freq_khz: i64,
}

fn cpu_freq_khz(cpu: impl std::fmt::Display) -> i64 {
    std::fs::read_to_string(format!(
        "/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_cur_freq"
    ))
    .ok()
    .and_then(|s| s.trim().parse().ok())
    .unwrap_or(-1)
}

/// Milliseconds per clock tick, assuming the near-universal 100 Hz `USER_HZ`.
const TICK_MS: u64 = 10;

fn stall_breakdown(
    interval: std::time::Duration,
    before: Option<SchedSample>,
    after: Option<SchedSample>,
) -> Option<StallBreakdown> {
    let (before, after) = (before?, after?);
    let on_cpu_ms = after.on_cpu_ns.saturating_sub(before.on_cpu_ns) / 1_000_000;
    let run_queue_wait_ms = after
        .run_queue_wait_ns
        .saturating_sub(before.run_queue_wait_ns)
        / 1_000_000;
    Some(StallBreakdown {
        on_cpu_ms,
        run_queue_wait_ms,
        blocked_ms: (interval.as_millis() as u64).saturating_sub(on_cpu_ms + run_queue_wait_ms),
        user_ms: match (before.stat, after.stat) {
            (Some(b), Some(a)) => (a.user_ticks.saturating_sub(b.user_ticks) * TICK_MS) as i64,
            _ => -1,
        },
        system_ms: match (before.stat, after.stat) {
            (Some(b), Some(a)) => (a.system_ticks.saturating_sub(b.system_ticks) * TICK_MS) as i64,
            _ => -1,
        },
        cpu_before: before.stat.map_or(-1, |s| i64::from(s.cpu)),
        cpu_after: after.stat.map_or(-1, |s| i64::from(s.cpu)),
        freq_khz: after.stat.map_or(-1, |s| cpu_freq_khz(s.cpu)),
    })
}

/// Scheduler statistics of the thread that opened it, from
/// `/proc/thread-self/schedstat` and `/proc/thread-self/stat`. The files are
/// opened once and re-read with `pread`, since `/proc/thread-self` resolves
/// to the opening thread only.
struct ThreadSchedStat {
    schedstat: std::fs::File,
    stat: Option<std::fs::File>,
}

impl ThreadSchedStat {
    fn open() -> Option<Self> {
        Some(Self {
            schedstat: std::fs::File::open("/proc/thread-self/schedstat").ok()?,
            stat: std::fs::File::open("/proc/thread-self/stat").ok(),
        })
    }

    fn read(&self) -> Option<SchedSample> {
        use std::os::unix::fs::FileExt;
        let mut buf = [0u8; 96];
        let len = self.schedstat.read_at(&mut buf, 0).ok()?;
        let mut fields = std::str::from_utf8(&buf[..len]).ok()?.split_whitespace();
        let on_cpu_ns = fields.next()?.parse().ok()?;
        let run_queue_wait_ns = fields.next()?.parse().ok()?;
        Some(SchedSample {
            on_cpu_ns,
            run_queue_wait_ns,
            stat: self.stat.as_ref().and_then(Self::read_stat),
        })
    }

    /// Fields 14 (utime), 15 (stime) and 39 (processor, the core last run
    /// on) of `stat`. The command name in field 2 can contain spaces, so
    /// parsing starts after the last ')'.
    fn read_stat(stat: &std::fs::File) -> Option<StatSample> {
        use std::os::unix::fs::FileExt;
        let mut buf = [0u8; 512];
        let len = stat.read_at(&mut buf, 0).ok()?;
        let text = std::str::from_utf8(&buf[..len]).ok()?;
        let mut fields = text[text.rfind(')')? + 1..].split_whitespace();
        let user_ticks = fields.nth(11)?.parse().ok()?;
        let system_ticks = fields.next()?.parse().ok()?;
        let cpu = fields.nth(23)?.parse().ok()?;
        Some(StatSample {
            user_ticks,
            system_ticks,
            cpu,
        })
    }
}

/// Receives raw RTP packets from `packet_rx` (see `spawn_rtp_reader_thread`) and
/// feeds them byte for byte into a GStreamer pipeline via `appsrc`; header parsing,
/// jitter buffering, Opus depay/decode with PLC, and playback are GStreamer's job (see
/// `build_audio_pipeline`).
///
/// The pipeline is built on the first received packet, since the caps need its RTP
/// payload type (`rtp_payload_type`). Its measured latency is then sent on
/// `sync_delay_tx` for `rtcp_loop` to use for VDLY.
async fn rtp_receive_loop(
    packet_rx: async_channel::Receiver<Vec<u8>>,
    mut stop_rx: watch::Receiver<bool>,
    sync_delay_tx: watch::Sender<u32>,
    own: Option<OwnBufferConfig>,
) {
    let mut pipeline: Option<(gst::Pipeline, gst_app::AppSrc, Option<Playout>)> = None;
    let mut latency_measured = false;
    let mut measurement_attempts: u32 = 0;
    let mut warned_about_measurement_stall = false;
    // Ratchet state; see `ratchet_jitter_latency`. `last_num_late`/`last_num_lost` start
    // at 0, matching `rtpjitterbuffer`'s stats counters, which are cumulative from
    // pipeline creation.
    let mut last_num_late: u64 = 0;
    let mut last_num_lost: u64 = 0;
    // Timing instrumentation; see the warning below. Neither `rtpjitterbuffer`'s stats
    // nor the 2-second system snapshot can see a stall at ~20ms packet resolution: the
    // stats reflect only what was handed to it after this loop forwarded it.
    let mut last_recv_at: Option<std::time::Instant> = None;
    let mut current_jitter_latency_ms: u32 = RTP_JITTER_BUFFER_LATENCY_MS;
    let mut jitter_check_ticker = tokio::time::interval(JITTER_CHECK_INTERVAL);
    jitter_check_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    // Cap on measurement attempts per burst (one per received packet, about 20ms).
    // Querying at pipeline construction, before any buffer was pushed, returns a
    // degenerate answer (live=false, latency_ms=0): GstBaseSrc's latency calculation
    // needs its first produced buffer. Retrying after every packet finds that moment;
    // ~25 attempts is about 500ms at a 20ms packet rate, enough for a sustained stream.
    //
    // Private Listening can start well before anything plays, and Roku sends something
    // over RTP on `set-audio-output` regardless: 25 packets arrived without a valid
    // measurement within 280ms of setup. Hitting the cap pauses and resets the counter
    // rather than latching the fallback, so measurement is retried (about every 25
    // packets) for the session until it succeeds.
    const MEASUREMENT_ATTEMPTS_PER_BURST: u32 = 25;

    loop {
        tokio::select! {
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() {
                    if let Some((pipeline, _, playout)) = pipeline.take() {
                        // Explicit transition to Null: GStreamer's convention for prompt release of
                        // audio-device resources, rather than waiting for refcounting.
                        let _ = pipeline.set_state(gst::State::Null);
                        drop(playout);
                    }
                    return;
                }
            }
            result = packet_rx.recv() => {
                let data = match result {
                    Ok(data) => data,
                    Err(_) => {
                        // The reader thread's sender was dropped, so that thread has exited and nothing more
                        // will arrive. Expected only after a stop request (the stop_rx branch above should
                        // already be returning); otherwise the reader thread was lost.
                        warn!("RTP receive loop: reader thread's channel closed unexpectedly");
                        return;
                    }
                };

                // Times the gap between this loop receiving one packet from the reader thread's
                // channel and the next, at ~20ms resolution (threshold 100ms, above ordinary
                // packet-to-packet jitter). A gap here while `rtpjitterbuffer`'s stats (which follow
                // each packet's RTP timestamp, not wall-clock arrival) stay clean means the delay is
                // between the OS handing this task data and the task processing it, not the
                // network. It cannot distinguish a late packet from one already waiting in the
                // socket buffer. Measuring from the channel isolates this task (GStreamer and
                // latency-measurement work) from whether the reader thread keeps up with the
                // socket; a failing channel send (above) would surface that separately.
                let recv_completed_at = std::time::Instant::now();
                if let Some(last) = last_recv_at {
                    let gap = recv_completed_at.duration_since(last);
                    if gap > std::time::Duration::from_millis(100) {
                        warn!(
                            gap_ms = gap.as_millis(),
                            "RTP receive loop: unusually long gap since the previous packet was received"
                        );
                    }
                }
                last_recv_at = Some(recv_completed_at);

                if pipeline.is_none() {
                    let Some(payload_type) = rtp_payload_type(&data) else {
                        continue; // not a valid-looking RTP packet; skip
                    };
                    match build_audio_pipeline(payload_type, own, sync_delay_tx.clone()) {
                        Ok(built) => pipeline = Some(built),
                        Err(err) => {
                            warn!(%err, "failed to build GStreamer audio pipeline");
                            return;
                        }
                    }
                }
                // Built above if missing, so always Some here.
                let (gst_pipeline, appsrc, _) = pipeline.as_ref().unwrap();

                let buffer = gst::Buffer::from_slice(data);
                // Should be near-instant (enqueuing a buffer); timed like the recv gap above, as the
                // other place a stall in this app's code could hide.
                let push_started_at = std::time::Instant::now();
                let push_result = appsrc.push_buffer(buffer);
                let push_duration = push_started_at.elapsed();
                if push_duration > std::time::Duration::from_millis(20) {
                    warn!(
                        duration_ms = push_duration.as_millis(),
                        "RTP receive loop: appsrc.push_buffer took unusually long"
                    );
                }
                if let Err(err) = push_result {
                    warn!(?err, "appsrc push_buffer failed");
                }

                // Own-buffer mode fixes VDLY from config instead.
                if !latency_measured && own.is_none() {
                    measurement_attempts += 1;
                    match measure_pipeline_latency(gst_pipeline) {
                        Some((live, measured_ms)) if live && measured_ms > 0 => {
                            latency_measured = true;
                            debug!(
                                live, latency_ms = measured_ms, attempts = measurement_attempts,
                                "measured real GStreamer pipeline latency"
                            );
                            let current = *sync_delay_tx.borrow();
                            crate::rt::handle().spawn(counted(
                                "ramp_sync_delay",
                                ramp_sync_delay(current, measured_ms, sync_delay_tx.clone()),
                            ));
                        }
                        _ if measurement_attempts >= MEASUREMENT_ATTEMPTS_PER_BURST => {
                            // Pauses this burst, not the session. Logged once per session to avoid spam while a
                            // session idles before real playback.
                            if !warned_about_measurement_stall {
                                warned_about_measurement_stall = true;
                                warn!(
                                    attempts = measurement_attempts,
                                    "GStreamer latency measurement hasn't become valid yet; \
                                     will keep retrying periodically rather than giving up \
                                     for the rest of the session"
                                );
                            }
                            measurement_attempts = 0;
                        }
                        _ => {} // not valid yet, try again on the next packet
                    }
                }
            }
            _ = jitter_check_ticker.tick() => {
                if let (Some((gst_pipeline, _, _)), None) = (pipeline.as_ref(), own) {
                    if let Some(jitterbuffer) = gst_pipeline.by_name("jitterbuffer") {
                        ratchet_jitter_latency(
                            &jitterbuffer,
                            gst_pipeline,
                            &mut last_num_late,
                            &mut last_num_lost,
                            &mut current_jitter_latency_ms,
                            &sync_delay_tx,
                        );
                    }
                }
            }
        }
    }
}

/// Forces latency renegotiation and returns the pipeline's reported `(live,
/// latency_ms)`. `recalculate_latency` is called directly because it is normally
/// triggered by the pipeline's bus-message handling of `GST_MESSAGE_LATENCY`, and
/// this app runs no bus-message loop. Returns `None` if either step fails; a
/// not-yet-valid answer is reported through `live`/`latency_ms`.
fn measure_pipeline_latency(pipeline: &gst::Pipeline) -> Option<(bool, u32)> {
    if let Err(err) = pipeline.recalculate_latency() {
        warn!(%err, "GStreamer latency recalculation failed");
        return None;
    }

    let mut latency_query = gst::query::Latency::new();
    if !pipeline.query(&mut latency_query) {
        return None;
    }

    let (live, min, _max) = latency_query.result();
    // Taken as-is: rtpjitterbuffer's LATENCY query handler does `min_latency +=
    // our_latency` before answering (from its source), so its contribution is included.
    Some((live, min.mseconds() as u32))
}

/// Checks `jitterbuffer`'s `num-late` stat (packets that arrived too late to use,
/// GStreamer's documented cause of the audible "skip forward mid-word") and raises
/// its `latency` by `JITTER_RATCHET_STEP_MS` if new lateness appeared since the last
/// check, up to `JITTER_RATCHET_MAX_MS`. See `RTP_JITTER_BUFFER_LATENCY_MS` for why
/// this exists.
///
/// Monotonic within a session: a brief WiFi hiccup is not forgiven mid-session, which
/// would risk the same skip a minute later. Each session starts at
/// `RTP_JITTER_BUFFER_LATENCY_MS`, so one bad session does not penalize later ones.
///
/// `latency` is documented as writable on a running pipeline; whether a live change
/// glitches audibly has not been tested on a device.
///
/// After a bump, latency measurement and VDLY renegotiation re-run
/// (`measure_pipeline_latency`, `ramp_sync_delay`): total latency changed, so the
/// delay Roku holds video by is stale.
fn ratchet_jitter_latency(
    jitterbuffer: &gst::Element,
    pipeline: &gst::Pipeline,
    last_num_late: &mut u64,
    last_num_lost: &mut u64,
    current_latency_ms: &mut u32,
    sync_delay_tx: &watch::Sender<u32>,
) {
    let stats = jitterbuffer.property::<gst::Structure>("stats");

    // Logged separately from the late-packet ratchet: "late" (arrived tardy) and "lost"
    // (sequence gap, never arrived within the buffer's window) are different failure
    // modes, and raising latency is not established as the right response to the
    // second.
    //
    // `num-late` stayed at zero across captured sessions even with audible
    // underflows/discontinuities. rtpjitterbuffer's waiting/timeout mechanism was
    // rewritten for GStreamer 1.0, and per that commit message "the ['late'] variable no
    // longer reflects anything meaningful". In current GStreamer a packet that misses
    // the buffer's latency window is counted as lost; there is no late-but-usable
    // state. `num-lost` is the metric that matters.
    if let Ok(num_lost) = stats.get::<u64>("num-lost") {
        if num_lost > *last_num_lost {
            warn!(
                new_lost_count = num_lost - *last_num_lost,
                total_lost = num_lost,
                "jitter buffer: packets never arrived within the buffer's own window (lost, not just late)"
            );
            *last_num_lost = num_lost;
        }
    }

    // Kept so the ratchet's behavior does not change; this half is not expected to fire,
    // and `num-lost` is where a signal would appear.
    let Ok(num_late) = stats.get::<u64>("num-late") else {
        return;
    };

    if num_late <= *last_num_late {
        *last_num_late = num_late;
        return;
    }
    let new_late_count = num_late - *last_num_late;
    *last_num_late = num_late;

    if *current_latency_ms >= JITTER_RATCHET_MAX_MS {
        warn!(
            new_late_count,
            latency_ms = *current_latency_ms,
            "jitter buffer: more late packets observed, but already at this app's own ratchet maximum"
        );
        return;
    }

    let previous_latency_ms = *current_latency_ms;
    *current_latency_ms = (*current_latency_ms + JITTER_RATCHET_STEP_MS).min(JITTER_RATCHET_MAX_MS);
    info!(
        new_late_count,
        new_latency_ms = *current_latency_ms,
        "jitter buffer: late packets observed, ratcheting latency up"
    );

    // One combined task: the VDLY renegotiation has to run after the jitter-latency ramp
    // settles, or `measure_pipeline_latency` would measure a mid-ramp latency.
    crate::rt::handle().spawn(ramp_jitter_latency_then_renegotiate(
        jitterbuffer.clone(),
        pipeline.clone(),
        previous_latency_ms,
        *current_latency_ms,
        sync_delay_tx.clone(),
    ));
}

/// Moves `jitterbuffer`'s `latency` from `from_ms` to `to_ms` in several small steps,
/// then measures the pipeline's resulting latency and ramps the VDLY sync delay to
/// match. Same step count and interval as `ramp_sync_delay`: an instant jump of that
/// timing value caused a perceptible one-time A/V hiccup in testing. The gradual
/// treatment of `rtpjitterbuffer`'s `latency` itself is inferred from that VDLY
/// result and has not been tested on a device.
async fn ramp_jitter_latency_then_renegotiate(
    jitterbuffer: gst::Element,
    pipeline: gst::Pipeline,
    from_ms: u32,
    to_ms: u32,
    sync_delay_tx: watch::Sender<u32>,
) {
    const STEPS: i64 = 6;
    const STEP_INTERVAL: std::time::Duration = std::time::Duration::from_millis(400);

    if from_ms != to_ms {
        let diff = to_ms as i64 - from_ms as i64;
        for step in 1..=STEPS {
            tokio::time::sleep(STEP_INTERVAL).await;
            let intermediate = (from_ms as i64 + diff * step / STEPS) as u32;
            jitterbuffer.set_property("latency", intermediate);
        }
    }

    if let Some((live, measured_ms)) = measure_pipeline_latency(&pipeline) {
        if live && measured_ms > 0 {
            let current = *sync_delay_tx.borrow();
            crate::rt::handle().spawn(counted(
                "ramp_sync_delay",
                ramp_sync_delay(current, measured_ms, sync_delay_tx),
            ));
        }
    }
}

/// Moves the reported sync delay from `from_ms` to `to_ms` in several small steps
/// over a few seconds. An instant jump causes a perceptible one-time A/V hiccup as
/// the Roku re-syncs its video timing abruptly (real-world testing).
///
/// Each intermediate value goes on `sync_delay_tx`, which `rtcp_loop` handles like
/// any other update: resending VDLY if it had sent a different value. The 400ms step
/// interval is longer than the 200ms RTCP send tick so each value gets its own
/// send-and-acknowledge cycle instead of several piling up.
async fn ramp_sync_delay(from_ms: u32, to_ms: u32, sync_delay_tx: watch::Sender<u32>) {
    const STEPS: i64 = 6;
    const STEP_INTERVAL: std::time::Duration = std::time::Duration::from_millis(400);

    if from_ms == to_ms {
        return;
    }
    let diff = to_ms as i64 - from_ms as i64;
    for step in 1..=STEPS {
        tokio::time::sleep(STEP_INTERVAL).await;
        let intermediate = (from_ms as i64 + diff * step / STEPS) as u32;
        if sync_delay_tx.send(intermediate).is_err() {
            return; // receiver (rtcp_loop) gone; session must be ending
        }
    }
}

/// Extracts the RTP payload type (bits 1-7 of the second header byte, RFC3550
/// §5.1), needed for GStreamer's caps. Roku's ECP-2 protocol does not document the
/// payload type it sends. Wrong caps make `rtpopusdepay` silently drop every packet
/// instead of erroring.
fn rtp_payload_type(packet: &[u8]) -> Option<u8> {
    if packet.len() < 12 || packet[0] >> 6 != 2 {
        return None; // too short, or not RTP version 2
    }
    Some(packet[1] & 0b0111_1111)
}

/// Elevates the audio pipeline's streaming threads (created by elements that need
/// their own thread, such as the `queue`) to SCHED_FIFO real-time priority, using
/// GStreamer's documented mechanism: a synchronous handler for `StreamStatus` bus
/// messages, which runs on the posting (streaming) thread as it is created. Matches
/// GStreamer's official worked example ("boost the priority of the udp receiver
/// streaming thread").
///
/// This tries to prevent a stall, unlike the queue and jitter-buffer sizing, which
/// survive one: it makes the pipeline's critical threads less likely to be preempted
/// by other CPU load. It is a hypothesis: RTP-level lateness/loss (`rtpjitterbuffer`
/// stats, clean in every session) and the Roku/network (the same stream plays
/// flawlessly in the official Android app on the same network) were ruled out.
/// `spawn_system_monitor` logs system CPU state alongside sessions.
///
/// `pthread_setschedparam` requires root or an elevated `RLIMIT_RTPRIO` (commonly
/// granted to an "audio" group via /etc/security/limits.d/ on desktop distros) to
/// succeed. The result is logged either way, so a session log shows whether it took
/// effect.
fn boost_streaming_thread_priority(pipeline: &gst::Pipeline) {
    let Some(bus) = pipeline.bus() else {
        warn!("no pipeline bus available, can't set up real-time thread priority");
        return;
    };
    bus.set_sync_handler(move |_bus, message| {
        if let gst::MessageView::StreamStatus(status) = message.view() {
            if status.type_() == gst::StreamStatusType::Enter {
                // Safety: `sched_param` is a plain C struct (one `c_int`) with no invalid bit
                // pattern, so zero-initializing is sound; `pthread_self()` returns the calling
                // thread's handle, valid for the `pthread_setschedparam` call below on the same
                // thread.
                unsafe {
                    let mut param: libc::sched_param = std::mem::zeroed();
                    // Half the SCHED_FIFO priority range: the maximum could starve critical
                    // kernel/system threads (including touch input on a phone), while half still
                    // outranks every normal-priority thread.
                    let max = libc::sched_get_priority_max(libc::SCHED_FIFO);
                    param.sched_priority = if max > 0 { max / 2 } else { 1 };
                    let result =
                        libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_FIFO, &param);
                    if result == 0 {
                        info!(
                            priority = param.sched_priority,
                            "audio pipeline streaming thread: real-time priority set"
                        );
                    } else {
                        warn!(
                            errno = result,
                            "audio pipeline streaming thread: could not set real-time priority \
                             (likely needs root or an elevated RLIMIT_RTPRIO), falling back to \
                             normal scheduling"
                        );
                    }
                }
            }
        }
        gst::BusSyncReply::Pass
    });
}

/// Builds and starts the GStreamer pipeline for everything downstream of a raw
/// RTP/Opus packet: jitter buffering (`rtpjitterbuffer`), Opus depacketization and
/// decode (`rtpopusdepay` + `opusdec`, with PLC invoked from the jitter buffer's gap
/// detection), and playback (`audioconvert`/`audioresample` to the sink's format,
/// then a `queue` and `autoaudiosink`, which resolves to PulseAudio on FuriOS).
///
/// `payload_type` comes from a live packet (`rtp_payload_type`).
/// `RTP_JITTER_BUFFER_LATENCY_MS` sets `rtpjitterbuffer`'s buffering explicitly. Once
/// Playing, the negotiated end-to-end latency is queried via GStreamer's latency
/// query and sent on `sync_delay_tx` for `rtcp_loop` to correct VDLY with.
///
/// The `queue` before the sink: a captured session showed repeated `pulsesink`
/// underflow warnings (audible jumps) with RTP jitter buffer stats and VDLY clean.
/// That rules out network jitter and points at a local stall in the decode chain
/// reaching the sink, which had no buffering of its own. A `queue` adds a time-based
/// buffer and, per GStreamer's docs, a dedicated thread on its source side that
/// decouples upstream processing from the sink's thread. max-size-bytes/
/// max-size-buffers are 0 (disabled) so only the time limit applies.
///
/// 500ms gave ~7x fewer underflows per minute than 200ms (normalized for session
/// length). 1500ms, together with `RTP_JITTER_BUFFER_LATENCY_MS` at 1500ms, produced
/// frequent, regular ~200ms timestamp jumps (83% of that session's discontinuities
/// within 190-220ms) that sounded worse than 500ms, with no underflow warnings. Two
/// variables changed at once, so the cause is not proven.
fn build_audio_pipeline(
    payload_type: u8,
    own: Option<OwnBufferConfig>,
    vdly_tx: watch::Sender<u32>,
) -> Result<(gst::Pipeline, gst_app::AppSrc, Option<Playout>)> {
    let head = format!(
        "appsrc name=rtpsrc format=time is-live=true \
         caps=\"application/x-rtp,media=(string)audio,clock-rate=(int){CLOCK_RATE},\
         encoding-name=(string)OPUS,encoding-params=(string){OPUS_CHANNELS},\
         sprop-stereo=(string)1,payload=(int){payload_type}\""
    );
    let description = match own {
        None => format!(
            "{head} \
             ! rtpjitterbuffer name=jitterbuffer latency={RTP_JITTER_BUFFER_LATENCY_MS} \
             ! rtpopusdepay \
             ! opusdec \
             ! audioconvert \
             ! audioresample \
             ! queue max-size-time=500000000 max-size-bytes=0 max-size-buffers=0 \
             ! autoaudiosink"
        ),
        Some(cfg) => format!(
            "{head} \
             ! rtpjitterbuffer name=jitterbuffer latency={} do-lost=true \
             ! rtpopusdepay \
             ! opusdec plc=true \
             ! audioconvert \
             ! audioresample \
             ! {OWN_PCM_CAPS} \
             ! appsink name=pcmsink sync=false emit-signals=false",
            cfg.ingest_jitter_ms
        ),
    };

    let element = gst::parse::launch(&description).context("building GStreamer audio pipeline")?;
    let pipeline = element
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow::anyhow!("parsed GStreamer graph wasn't a Pipeline"))?;

    let appsrc = pipeline
        .by_name("rtpsrc")
        .context("appsrc element not found in pipeline")?
        .downcast::<gst_app::AppSrc>()
        .map_err(|_| anyhow::anyhow!("rtpsrc element wasn't an AppSrc"))?;

    let playout = match own {
        None => None,
        Some(cfg) => {
            let shared = Arc::new(OwnShared::new(cfg, vdly_tx));
            *shared.jitterbuffer.lock().unwrap() = pipeline.by_name("jitterbuffer");
            let appsink = pipeline
                .by_name("pcmsink")
                .context("appsink element not found in pipeline")?
                .downcast::<gst_app::AppSink>()
                .map_err(|_| anyhow::anyhow!("pcmsink element wasn't an AppSink"))?;
            let ingest_shared = shared.clone();
            appsink.set_callbacks(
                gst_app::AppSinkCallbacks::builder()
                    .new_sample(move |sink| {
                        let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                        let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                        let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                        ingest_shared.append(map.as_slice());
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .build(),
            );
            Some(Playout::start(shared, OWN_SINK_CANDIDATES)?)
        }
    };

    // Set up before the state change below: StreamStatus messages start posting once
    // the pipeline needs its streaming threads, which begins with that transition.
    boost_streaming_thread_priority(&pipeline);

    pipeline
        .set_state(gst::State::Playing)
        .context("starting GStreamer audio pipeline")?;

    Ok((pipeline, appsrc, playout))
}

// Own-buffer playout. On by default; `RALF_AUDIO_BUFFER_MS=0` selects the old sink
// path. Decoded PCM is held in a ring this module owns, and a feeder thread plays
// it out at a steady rate into a second pipeline. Ingest stalls shorter than the
// ring are inaudible, and the delay between Roku video and audio is fixed by VDLY
// instead of chased by measurement.

/// One interleaved S16LE stereo frame.
const OWN_FRAME_BYTES: usize = 2 * OPUS_CHANNELS;
const OWN_PCM_CAPS: &str = "audio/x-raw,format=S16LE,rate=48000,channels=2,layout=interleaved";
const OWN_CHUNK_MS: u32 = 20;
/// How far the sink clock may run ahead of the timeline before it is
/// restamped.
const OWN_LATE_TOLERANCE_MS: u64 = 60;
/// Largest lag treated as a stall rather than a bad clock reading.
const OWN_LATE_LIMIT_NS: u64 = 30_000_000_000;
/// Default audio held between the feeder and the sink, in the playout
/// `appsrc`. With the sink buffer, bounds how long the feeder thread may
/// stall before the sink starves. Counted into VDLY.
const OWN_DEFAULT_QUEUE_MS: u32 = 200;
const OWN_DEFAULT_SINK_BUFFER_MS: u32 = 300;
const OWN_DEFAULT_RING_MS: u32 = 1350;
const OWN_DEFAULT_RING_MAX_MS: u32 = 2850;
const OWN_DEFAULT_RING_STEP_MS: u32 = 100;
/// Weight of each chunk in the level that catch-up follows, a time constant
/// of about 3 s. The reader stalls about once a second and the level swings
/// 100 to 200 ms with each, which the sink never hears; judging the raw level
/// spliced the audio constantly.
const OWN_CATCHUP_SMOOTHING: f64 = 0.0067;
/// Frames blended across a splice (5 ms) and matched against when picking it.
const OWN_SPLICE_FRAMES: usize = 240;
/// A splice drops or repeats between these many frames (5 and 15 ms), the
/// exact amount being where the waveform lines up best, so the joint stays in
/// phase with low voices.
const OWN_SPLICE_MIN_FRAMES: usize = 240;
const OWN_SPLICE_MAX_FRAMES: usize = 720;
/// Level above target by this much is trimmed back to target at once. Only
/// a backlog this large is cut, since catch-up would take over a minute.
const OWN_TRIM_MARGIN_MS: u32 = 3000;
/// Level off target, either way, that starts a correction, and the level
/// that ends it.
const OWN_CATCHUP_START_MS: u32 = 80;
const OWN_CATCHUP_END_MS: u32 = 20;
/// A correction drops (too much buffered) or repeats (too little) about this
/// much every OWN_CATCHUP_EVERY chunks, about 5% faster or slower.
const OWN_CATCHUP_STEP_MS: u32 = 10;
const OWN_CATCHUP_EVERY: u32 = 10;
/// Ring contents beyond this are discarded, so a dead feeder cannot grow it forever.
const OWN_RING_HARD_CAP_MS: u32 = 12_000;
const OWN_STATS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
/// Samples at or below this magnitude count as silence when trimming the
/// silent stream Roku sends while paused.
const OWN_SILENCE_LEVEL: i32 = 32;
/// Longest silent run trimmed from the ring tail when a pause is seen.
const OWN_SILENCE_SCAN_MS: u32 = 1000;
/// Audio kept after the held mark while paused, so the first real audio
/// after a resume survives the lag between Roku resuming and the resume
/// event arriving.
const OWN_HOLD_KEEP_MS: u32 = 1000;

const MEDIA_PLAYING: u8 = 0;
const MEDIA_PAUSED: u8 = 1;
const MEDIA_OTHER: u8 = 2;
static MEDIA_STATE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(MEDIA_PLAYING);

/// Reports Roku's media-player state ("play", "pause", "close", ...) from
/// `media-player-state-changed`. In own-buffer mode a pause mutes playout
/// at once and keeps the unplayed audio for the resume. A state other than
/// "play" after a pause discards what was held.
pub fn set_media_state(state: &str) {
    let value = match state {
        "play" => MEDIA_PLAYING,
        "pause" => MEDIA_PAUSED,
        _ => MEDIA_OTHER,
    };
    MEDIA_STATE.store(value, std::sync::atomic::Ordering::Relaxed);
}
const OWN_SINK_CANDIDATES: &[&str] = &["pulsesink name=sink", "autoaudiosink name=sink"];

#[derive(Clone, Copy, Debug)]
struct OwnBufferConfig {
    /// Starting ring fill; the main delay knob.
    ring_ms: u32,
    /// Ring fill never grows past this.
    ring_max_ms: u32,
    /// Ring growth after each underrun. Zero disables growth.
    ring_step_ms: u32,
    /// `rtpjitterbuffer` latency ahead of the ring. Only reorders and
    /// conceals loss; stall tolerance comes from the ring.
    ingest_jitter_ms: u32,
    /// PulseAudio `buffer-time` for the playout sink.
    sink_buffer_ms: u32,
    /// Capacity of the playout `appsrc` queue.
    queue_ms: u32,
}

impl OwnBufferConfig {
    fn from_env() -> Option<Self> {
        let ring_ms = env_u32("RALF_AUDIO_BUFFER_MS").unwrap_or(OWN_DEFAULT_RING_MS);
        if ring_ms == 0 {
            return None;
        }
        let ring_ms = ring_ms.clamp(100, 6000);
        Some(Self {
            ring_ms,
            ring_max_ms: env_u32("RALF_AUDIO_BUFFER_MAX_MS")
                .unwrap_or(OWN_DEFAULT_RING_MAX_MS)
                .clamp(ring_ms, 6000),
            ring_step_ms: env_u32("RALF_AUDIO_BUFFER_STEP_MS")
                .unwrap_or(OWN_DEFAULT_RING_STEP_MS)
                .min(500),
            ingest_jitter_ms: env_u32("RALF_INGEST_JITTER_MS").unwrap_or(100).clamp(20, 1000),
            sink_buffer_ms: env_u32("RALF_SINK_BUFFER_MS")
                .unwrap_or(OWN_DEFAULT_SINK_BUFFER_MS)
                .clamp(40, 1000),
            queue_ms: env_u32("RALF_PLAYOUT_QUEUE_MS")
                .unwrap_or(OWN_DEFAULT_QUEUE_MS)
                .clamp(100, 2000),
        })
    }

    /// Initial VDLY: everything between the RTP arrival and the speaker.
    /// Sink fill is taken as the full `buffer-time`, so the estimate errs
    /// long rather than short.
    fn sync_delay_ms(&self) -> u32 {
        self.sync_delay_for(self.ring_ms)
    }

    fn sync_delay_for(&self, ring_ms: u32) -> u32 {
        self.ingest_jitter_ms
            + ring_ms
            + self.queue_ms
            + self.sink_buffer_ms
            + ESTIMATED_PIPELINE_OVERHEAD_MS
    }
}

fn env_u32(name: &str) -> Option<u32> {
    std::env::var(name).ok()?.trim().parse().ok()
}

fn ms_to_bytes(ms: u32) -> usize {
    (CLOCK_RATE as usize * ms as usize / 1000) * OWN_FRAME_BYTES
}

/// Fades `dst` into `src` over its length, both interleaved S16LE stereo.
fn crossfade(dst: &mut [u8], src: &[u8]) {
    let frames = dst.len() / OWN_FRAME_BYTES;
    for f in 0..frames {
        let w = (f as f32 + 0.5) / frames as f32;
        for c in 0..OPUS_CHANNELS as usize {
            let i = f * OWN_FRAME_BYTES + c * 2;
            let a = i16::from_le_bytes([dst[i], dst[i + 1]]) as f32;
            let b = i16::from_le_bytes([src[i], src[i + 1]]) as f32;
            let m = (a + (b - a) * w).round() as i16;
            dst[i..i + 2].copy_from_slice(&m.to_le_bytes());
        }
    }
}

fn mono_frame(b: &[u8], frame: usize) -> i64 {
    let i = frame * OWN_FRAME_BYTES;
    i16::from_le_bytes([b[i], b[i + 1]]) as i64 + i16::from_le_bytes([b[i + 2], b[i + 3]]) as i64
}

/// Frame count in `min..=max`, nearest `want` on ties, at which the window
/// `candidate(k, i)` of OWN_SPLICE_FRAMES frames best matches `reference`.
/// The score is correlation over the candidate's energy root, so a loud
/// window does not win on loudness alone.
fn best_splice(
    reference: &[i64],
    candidate: impl Fn(usize, usize) -> i64,
    want: usize,
    min: usize,
    max: usize,
) -> usize {
    let mut best = want;
    let mut best_score = f64::MIN;
    for d in 0..=(max - min) {
        for k in [want + d, want.saturating_sub(d)] {
            if k < min || k > max {
                continue;
            }
            let mut ab = 0i64;
            let mut bb = 1i64;
            for (i, &a) in reference.iter().enumerate() {
                let b = candidate(k, i);
                ab += a * b;
                bb += b * b;
            }
            let score = ab as f64 / (bb as f64).sqrt();
            if score > best_score {
                best_score = score;
                best = k;
            }
        }
    }
    best
}

/// Datagrams the kernel dropped from the RTP socket's receive queue, or -1 when
/// unreadable. Separates a full socket buffer from loss before the phone.
fn rtp_socket_drops() -> i64 {
    let suffix = format!(":{RTP_PORT:04X}");
    std::fs::read_to_string("/proc/net/udp")
        .ok()
        .and_then(|t| {
            t.lines()
                .skip(1)
                .find(|l| l.split_whitespace().nth(1).is_some_and(|a| a.ends_with(&suffix)))
                .and_then(|l| l.split_whitespace().last().and_then(|d| d.parse().ok()))
        })
        .unwrap_or(-1)
}

fn bytes_to_ms(bytes: usize) -> u64 {
    (bytes / OWN_FRAME_BYTES) as u64 * 1000 / CLOCK_RATE as u64
}

struct RingState {
    pcm: std::collections::VecDeque<u8>,
    /// Ring length when a pause began; everything after it is the silence
    /// Roku streams while paused.
    hold_mark: Option<usize>,
}

struct OwnShared {
    cfg: OwnBufferConfig,
    /// Carries a new VDLY to `rtcp_loop` when the ring grows.
    vdly_tx: watch::Sender<u32>,
    ring: std::sync::Mutex<RingState>,
    stop: std::sync::atomic::AtomicBool,
    /// Loudest sample appended since the last stats line, to tell a silent
    /// stream from a stopped one.
    peak: std::sync::atomic::AtomicU32,
    /// Decoded audio received so far, in bytes. Compared with wall time in
    /// the log, it separates a slow or lossy stream from a fast playback
    /// clock.
    rx_bytes: std::sync::atomic::AtomicU64,
    /// For `num-late` and `num-lost` in the stats line.
    jitterbuffer: std::sync::Mutex<Option<gst::Element>>,
}

impl OwnShared {
    fn new(cfg: OwnBufferConfig, vdly_tx: watch::Sender<u32>) -> Self {
        Self {
            cfg,
            vdly_tx,
            ring: std::sync::Mutex::new(RingState {
                pcm: std::collections::VecDeque::new(),
                hold_mark: None,
            }),
            stop: std::sync::atomic::AtomicBool::new(false),
            peak: std::sync::atomic::AtomicU32::new(0),
            rx_bytes: std::sync::atomic::AtomicU64::new(0),
            jitterbuffer: std::sync::Mutex::new(None),
        }
    }

    fn append(&self, pcm: &[u8]) {
        self.rx_bytes
            .fetch_add(pcm.len() as u64, std::sync::atomic::Ordering::Relaxed);
        let peak = pcm
            .chunks_exact(2)
            .map(|b| i32::from(i16::from_le_bytes([b[0], b[1]])).unsigned_abs())
            .max()
            .unwrap_or(0);
        self.peak
            .fetch_max(peak, std::sync::atomic::Ordering::Relaxed);
        let mut ring = self.ring.lock().unwrap();
        ring.pcm.extend(pcm.iter().copied());
        match ring.hold_mark {
            Some(mark) => {
                let keep = ms_to_bytes(OWN_HOLD_KEEP_MS);
                if ring.pcm.len() > mark + keep {
                    let excess = ring.pcm.len() - mark - keep;
                    ring.pcm.drain(mark..mark + excess);
                }
            }
            None => {
                if ring.pcm.len() > ms_to_bytes(OWN_RING_HARD_CAP_MS) {
                    ring.pcm.clear();
                }
            }
        }
    }
}

fn frame_is_quiet(pcm: &std::collections::VecDeque<u8>, frame: usize) -> bool {
    let at = frame * OWN_FRAME_BYTES;
    (0..OPUS_CHANNELS).all(|ch| {
        let sample = i16::from_le_bytes([pcm[at + ch * 2], pcm[at + ch * 2 + 1]]) as i32;
        sample.abs() <= OWN_SILENCE_LEVEL
    })
}

/// Bytes of silence at the end of `pcm`, at most `cap_bytes`.
fn trailing_silence_bytes(pcm: &std::collections::VecDeque<u8>, cap_bytes: usize) -> usize {
    let frames = pcm.len() / OWN_FRAME_BYTES;
    let cap = cap_bytes / OWN_FRAME_BYTES;
    let mut quiet = 0;
    while quiet < frames.min(cap) && frame_is_quiet(pcm, frames - 1 - quiet) {
        quiet += 1;
    }
    quiet * OWN_FRAME_BYTES
}

/// Bytes of silence starting at byte offset `start`, up to the first
/// audible frame or the end.
fn leading_silence_bytes(pcm: &std::collections::VecDeque<u8>, start: usize) -> usize {
    let frames = pcm.len() / OWN_FRAME_BYTES;
    let first = start / OWN_FRAME_BYTES;
    let mut frame = first;
    while frame < frames && frame_is_quiet(pcm, frame) {
        frame += 1;
    }
    (frame - first) * OWN_FRAME_BYTES
}

/// Owns the playout pipeline and feeder thread. Dropping stops both.
struct Playout {
    shared: Arc<OwnShared>,
    pipeline: gst::Pipeline,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Playout {
    fn start(shared: Arc<OwnShared>, sinks: &[&str]) -> Result<Self> {
        let (pipeline, appsrc) = build_playout_pipeline(shared.cfg, sinks)?;
        let feeder_shared = shared.clone();
        let feeder_pipeline = pipeline.clone();
        let thread = std::thread::Builder::new()
            .name("ralf-playout".into())
            .spawn(move || run_feeder(feeder_shared, appsrc, feeder_pipeline))
            .context("spawning playout feeder thread")?;
        Ok(Self {
            shared,
            pipeline,
            thread: Some(thread),
        })
    }
}

impl Drop for Playout {
    fn drop(&mut self) {
        self.shared.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        // The feeder may be blocked pushing into a full appsrc; flushing
        // on the way to Null is what releases it.
        let _ = self.pipeline.set_state(gst::State::Null);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn build_playout_pipeline(
    cfg: OwnBufferConfig,
    sinks: &[&str],
) -> Result<(gst::Pipeline, gst_app::AppSrc)> {
    let mut last_err = anyhow::anyhow!("no playout sink candidates");
    for sink in sinks {
        // Non-live, blocking appsrc against a clock-synced sink: the sink
        // consuming at the audio clock rate is what paces the feeder.
        let sink_props = if sink.starts_with("pulsesink") {
            format!(
                " buffer-time={} latency-time={}",
                cfg.sink_buffer_ms as u64 * 1000,
                OWN_CHUNK_MS as u64 * 1000
            )
        } else {
            String::new()
        };
        let description = format!(
            "appsrc name=playout format=time is-live=false block=true max-bytes={} \
             caps=\"{OWN_PCM_CAPS}\" ! {sink}{sink_props}",
            ms_to_bytes(cfg.queue_ms)
        );
        let attempt = (|| -> Result<(gst::Pipeline, gst_app::AppSrc)> {
            let pipeline = gst::parse::launch(&description)?
                .downcast::<gst::Pipeline>()
                .map_err(|_| anyhow::anyhow!("parsed playout graph wasn't a Pipeline"))?;
            let appsrc = pipeline
                .by_name("playout")
                .context("playout appsrc not found")?
                .downcast::<gst_app::AppSrc>()
                .map_err(|_| anyhow::anyhow!("playout element wasn't an AppSrc"))?;
            pipeline.set_state(gst::State::Playing)?;
            Ok((pipeline, appsrc))
        })();
        match attempt {
            Ok(built) => {
                debug!(sink, "playout pipeline started");
                return Ok(built);
            }
            Err(err) => {
                warn!(sink, %err, "playout sink unavailable");
                last_err = err;
            }
        }
    }
    Err(last_err).context("building playout pipeline")
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PlayState {
    Buffering,
    Playing,
}

#[derive(Default)]
struct FeederStats {
    underruns: u64,
    trimmed_ms: u64,
    caught_up_ms: u64,
    refilled_ms: u64,
    rebases: u64,
}

/// Pushes 20 ms chunks forever, silence while buffering. The timeline is
/// continuous (PTS from frames pushed) so the sink never sees a gap.
fn run_feeder(shared: Arc<OwnShared>, appsrc: gst_app::AppSrc, pipeline: gst::Pipeline) {
    use std::sync::atomic::Ordering;
    let cfg = shared.cfg;
    let chunk_bytes = ms_to_bytes(OWN_CHUNK_MS);
    let mut target_ring_ms = cfg.ring_ms;
    let mut target_bytes = ms_to_bytes(target_ring_ms);
    // Catch-up and trim act on ring plus `appsrc` queue. Judging the ring alone
    // mistakes audio the queue absorbed during a feeder stall for excess, and trimming
    // it skips audio and leaves it early against video.
    let mut total_target_bytes = target_bytes + ms_to_bytes(cfg.queue_ms);
    let mut trim_bytes = total_target_bytes + ms_to_bytes(OWN_TRIM_MARGIN_MS);

    let mut state = PlayState::Buffering;
    let mut frames_pushed: u64 = 0;
    // Added to the PTS after the sink clock overran the timeline.
    let mut pts_offset_ns: u64 = 0;
    let mut stats = FeederStats::default();
    // Catch-up state: 1 while dropping to work off a surplus, -1 while repeating to
    // refill, 0 otherwise.
    let mut catching: i8 = 0;
    let mut catchup_chunks: u32 = 0;
    let mut fast_avg: Option<f64> = None;
    let mut last_stats = std::time::Instant::now();
    let mut media_seen = MEDIA_STATE.load(Ordering::Relaxed);
    let mut holding = false;

    while !shared.stop.load(Ordering::Relaxed) {
        let media_now = MEDIA_STATE.load(Ordering::Relaxed);
        if media_now != media_seen {
            if media_now == MEDIA_PAUSED && !holding {
                // Pausing the pipeline corks the sink, so audio already
                // queued ahead of it is held rather than played out.
                let _ = pipeline.set_state(gst::State::Paused);
                let mut ring = shared.ring.lock().unwrap();
                let silent = trailing_silence_bytes(&ring.pcm, ms_to_bytes(OWN_SILENCE_SCAN_MS));
                let kept = ring.pcm.len() - silent;
                ring.pcm.truncate(kept);
                ring.hold_mark = Some(kept);
                holding = true;
                debug!(
                    held_ring_ms = bytes_to_ms(kept),
                    queue_ms = bytes_to_ms(appsrc.current_level_bytes() as usize),
                    trimmed_silence_ms = bytes_to_ms(silent),
                    "own buffer: paused, holding audio"
                );
            } else if holding && media_seen == MEDIA_PAUSED && media_now == MEDIA_PLAYING {
                {
                    let mut ring = shared.ring.lock().unwrap();
                    let mark = ring.hold_mark.take().unwrap_or(0).min(ring.pcm.len());
                    let silent = leading_silence_bytes(&ring.pcm, mark);
                    ring.pcm.drain(mark..mark + silent);
                    debug!(
                        held_ring_ms = bytes_to_ms(mark),
                        dropped_silence_ms = bytes_to_ms(silent),
                        "own buffer: resumed"
                    );
                }
                let _ = pipeline.set_state(gst::State::Playing);
                holding = false;
            } else if holding && media_seen == MEDIA_PAUSED && media_now == MEDIA_OTHER {
                // Left the content while paused; the held audio belongs
                // to something that is no longer on screen.
                {
                    let mut ring = shared.ring.lock().unwrap();
                    ring.pcm.clear();
                    ring.hold_mark = None;
                }
                let _ = pipeline.set_state(gst::State::Null);
                let _ = pipeline.set_state(gst::State::Playing);
                frames_pushed = 0;
                pts_offset_ns = 0;
                state = PlayState::Buffering;
                holding = false;
                debug!("own buffer: left content while paused, discarded held audio");
            }
            media_seen = media_now;
        }
        if holding {
            std::thread::sleep(std::time::Duration::from_millis(OWN_CHUNK_MS as u64));
            continue;
        }

        let mut data;
        {
            let mut guard = shared.ring.lock().unwrap();
            let ring = &mut guard.pcm;
            match state {
                PlayState::Buffering if ring.len() >= target_bytes => {
                    state = PlayState::Playing;
                    debug!(level_ms = bytes_to_ms(ring.len()), "own buffer: playing");
                }
                PlayState::Playing if ring.len() < chunk_bytes => {
                    state = PlayState::Buffering;
                    stats.underruns += 1;
                    warn!("own buffer: underrun, rebuffering");
                    // Rebuffering already refills silently up to the
                    // target, so a larger target costs no extra glitch on
                    // the audio side; only VDLY has to follow.
                    if cfg.ring_step_ms > 0 && target_ring_ms < cfg.ring_max_ms {
                        target_ring_ms =
                            (target_ring_ms + cfg.ring_step_ms).min(cfg.ring_max_ms);
                        target_bytes = ms_to_bytes(target_ring_ms);
                        total_target_bytes = target_bytes + ms_to_bytes(cfg.queue_ms);
                        trim_bytes = total_target_bytes + ms_to_bytes(OWN_TRIM_MARGIN_MS);
                        let vdly_ms = cfg.sync_delay_for(target_ring_ms);
                        let _ = shared.vdly_tx.send(vdly_ms);
                        info!(target_ring_ms, vdly_ms, "own buffer: grown after underrun");
                    }
                }
                _ => {}
            }

            if state == PlayState::Playing {
                let queued = appsrc.current_level_bytes() as usize;
                if ring.len() + queued > trim_bytes {
                    let excess = (ring.len() + queued - total_target_bytes).min(ring.len());
                    ring.drain(..excess);
                    stats.trimmed_ms += bytes_to_ms(excess);
                }
                let level = ring.len() + queued;
                let was_catching = catching != 0;
                let favg = fast_avg.get_or_insert(level as f64);
                *favg += (level as f64 - *favg) * OWN_CATCHUP_SMOOTHING;
                let off = *favg as i64 - total_target_bytes as i64;
                let start = ms_to_bytes(OWN_CATCHUP_START_MS) as i64;
                let end = ms_to_bytes(OWN_CATCHUP_END_MS) as i64;
                catching = match catching {
                    1 if off > end => 1,
                    -1 if off < -end => -1,
                    _ if off > start => 1,
                    _ if off < -start => -1,
                    _ => 0,
                };
                if was_catching && catching == 0 {
                    catchup_chunks = 0;
                }
                data = ring.drain(..chunk_bytes).collect::<Vec<u8>>();
                let w = OWN_SPLICE_FRAMES;
                let n = w * OWN_FRAME_BYTES;
                let want = (OWN_CATCHUP_STEP_MS as usize) * (CLOCK_RATE as usize) / 1000;
                if catching != 0 && {
                    catchup_chunks += 1;
                    catchup_chunks >= OWN_CATCHUP_EVERY
                } {
                    let len = data.len();
                    if catching > 0 && ring.len() >= (OWN_SPLICE_MAX_FRAMES + 1) * OWN_FRAME_BYTES {
                        catchup_chunks = 0;
                        // Continue the stream `k` frames further on, at the
                        // point where the waveform picks up from the end of
                        // this chunk.
                        let reference: Vec<i64> =
                            (0..w).map(|i| mono_frame(&data[len - n..], i)).collect();
                        let ahead = ring.make_contiguous();
                        let k = best_splice(
                            &reference,
                            |k, i| mono_frame(&ahead[(k - w) * OWN_FRAME_BYTES..], i),
                            want,
                            OWN_SPLICE_MIN_FRAMES,
                            OWN_SPLICE_MAX_FRAMES,
                        );
                        let dropped: Vec<u8> = ring.drain(..k * OWN_FRAME_BYTES).collect();
                        crossfade(&mut data[len - n..], &dropped[dropped.len() - n..]);
                        stats.caught_up_ms += k as u64 * 1000 / CLOCK_RATE as u64;
                        // The splice moved the level; the average follows it.
                        if let Some(a) = fast_avg.as_mut() {
                            *a -= (k * OWN_FRAME_BYTES) as f64;
                        }
                    } else if catching < 0
                        && data.len() >= (OWN_SPLICE_MAX_FRAMES + w) * OWN_FRAME_BYTES
                    {
                        catchup_chunks = 0;
                        // Replay the last `k` frames after blending the end
                        // of this chunk into the same audio `k` frames
                        // earlier, where the waveform matches it.
                        let reference: Vec<i64> =
                            (0..w).map(|i| mono_frame(&data[len - n..], i)).collect();
                        let k = best_splice(
                            &reference,
                            |k, i| mono_frame(&data[len - (k + w) * OWN_FRAME_BYTES..], i),
                            want,
                            OWN_SPLICE_MIN_FRAMES,
                            OWN_SPLICE_MAX_FRAMES,
                        );
                        let kb = k * OWN_FRAME_BYTES;
                        let before: Vec<u8> = data[len - kb - n..len - kb].to_vec();
                        let tail: Vec<u8> = data[len - kb..].to_vec();
                        crossfade(&mut data[len - n..], &before);
                        data.extend_from_slice(&tail);
                        stats.refilled_ms += k as u64 * 1000 / CLOCK_RATE as u64;
                        if let Some(a) = fast_avg.as_mut() {
                            *a += kb as f64;
                        }
                    }
                }
            } else {
                catching = 0;
                fast_avg = None;
                data = vec![0u8; chunk_bytes];
            }
        }

        let frames = (data.len() / OWN_FRAME_BYTES) as u64;
        let mut pts_ns = frames_pushed * 1_000_000_000 / CLOCK_RATE as u64 + pts_offset_ns;
        // After a stall the sink clock runs ahead of the timeline, and the
        // sink discards everything stamped in the past, which empties the
        // ring in milliseconds. Restamping into the future turns that
        // loss into a short gap.
        // Only while Playing: the base time is stale until the pipeline
        // reaches Playing again after a restart, and the running time then
        // reads as the whole age of the pipeline.
        let playing = pipeline.state(gst::ClockTime::ZERO).1 == gst::State::Playing;
        if let (true, Some(clock), Some(base)) = (playing, pipeline.clock(), pipeline.base_time())
        {
            if let Some(now) = clock.time().opt_checked_sub(Some(base)).ok().flatten() {
                let now_ns = now.nseconds();
                // A lag of tens of seconds is a bad clock reading, not a stall,
                // and restamping by it would silence the sink for that long.
                let lag_ns = now_ns.saturating_sub(pts_ns);
                if lag_ns > OWN_LATE_TOLERANCE_MS * 1_000_000 && lag_ns < OWN_LATE_LIMIT_NS {
                    let lag_ms = (now_ns - pts_ns) / 1_000_000;
                    let shift = now_ns + cfg.sink_buffer_ms as u64 * 1_000_000 - pts_ns;
                    pts_offset_ns += shift;
                    pts_ns += shift;
                    stats.rebases += 1;
                    debug!(lag_ms, "own buffer: sink clock overran timeline, restamped");
                }
            }
        }
        let mut buffer = gst::Buffer::from_mut_slice(data);
        {
            let b = buffer.get_mut().unwrap();
            b.set_pts(gst::ClockTime::from_nseconds(pts_ns));
            b.set_duration(gst::ClockTime::from_nseconds(
                frames * 1_000_000_000 / CLOCK_RATE as u64,
            ));
        }
        frames_pushed += frames;

        if appsrc.push_buffer(buffer).is_err() {
            if shared.stop.load(Ordering::Relaxed) {
                break;
            }
            warn!("own buffer: playout push failed, stopping feeder");
            break;
        }

        if last_stats.elapsed() >= OWN_STATS_INTERVAL {
            last_stats = std::time::Instant::now();
            let ring_ms = bytes_to_ms(shared.ring.lock().unwrap().pcm.len());
            let queue_ms = bytes_to_ms(appsrc.current_level_bytes() as usize);
            let peak = shared.peak.swap(0, Ordering::Relaxed);
            // How far ahead of the sink clock the stamped audio runs, and what
            // the sink reports about its own buffering. A change over a
            // session shows the output delay moving, e.g. a Bluetooth link.
            let lead_ms = match (pipeline.clock(), pipeline.base_time()) {
                (Some(clock), Some(base)) => clock
                    .time()
                    .opt_checked_sub(Some(base))
                    .ok()
                    .flatten()
                    .map_or(i64::MIN, |now| {
                        let pts = frames_pushed * 1_000_000_000 / CLOCK_RATE as u64 + pts_offset_ns;
                        (pts as i64 - now.nseconds() as i64) / 1_000_000
                    }),
                _ => i64::MIN,
            };
            let sink_us = |name: &str| {
                pipeline
                    .by_name("sink")
                    .filter(|e| e.find_property(name).is_some())
                    .map_or(-1, |e| e.property::<i64>(name))
            };
            let sink_buf_ms = sink_us("actual-buffer-time") / 1000;
            let sink_lat_ms = sink_us("actual-latency-time") / 1000;
            let pipe_lat_ms = {
                let mut q = gst::query::Latency::new();
                if pipeline.query(&mut q) {
                    q.result().1.mseconds() as i64
                } else {
                    -1
                }
            };
            let rx_ms = bytes_to_ms(shared.rx_bytes.load(Ordering::Relaxed) as usize);
            let (num_late, num_lost) = match shared.jitterbuffer.lock().unwrap().as_ref() {
                Some(jb) => {
                    let st = jb.property::<gst::Structure>("stats");
                    (
                        st.get::<u64>("num-late").unwrap_or(0),
                        st.get::<u64>("num-lost").unwrap_or(0),
                    )
                }
                None => (0, 0),
            };
            debug!(
                ?state,
                ring_ms,
                queue_ms,
                target_ms = target_ring_ms + cfg.queue_ms,
                underruns = stats.underruns,
                trimmed_ms = stats.trimmed_ms,
                caught_up_ms = stats.caught_up_ms,
                refilled_ms = stats.refilled_ms,
                rebases = stats.rebases,
                peak,
                rx_ms,
                num_late,
                num_lost,
                udp_drops = rtp_socket_drops(),
                lead_ms,
                sink_buf_ms,
                sink_lat_ms,
                pipe_lat_ms,
                "own buffer stats"
            );
        }
    }
}


struct HandshakeState {
    vdly_sent: bool,
    cver_sent: bool,
    xdly_received: bool,
    ncli_received: bool,
    sync_delay_ms: u32,
    /// When VDLY was most recently sent, used to time out waiting for XDLY. A captured
    /// session showed the Roku streaming RTP continuously and never replying with XDLY,
    /// which left the old code sending one packet and then going silent.
    vdly_sent_at: Option<Instant>,
    /// Whether the transition into keepalive mode was logged, to avoid logging every
    /// ~200ms keepalive.
    keepalive_logged: bool,
}

impl HandshakeState {
    fn done(&self) -> bool {
        self.vdly_sent && self.cver_sent && self.xdly_received && self.ncli_received
    }
}

/// How long to wait for XDLY before moving on to CVER/keepalive. Some Roku firmware
/// (packet capture against a real device) never sends XDLY, even while streaming
/// RTP. Waiting indefinitely left no RTCP after the first VDLY, which the Roku read
/// as a silent client and tore the session down after a few seconds.
const XDLY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1500);

enum RtcpAction {
    SendVdly,
    SendCver,
    KeepaliveRr,
    Wait,
}

fn decide_action(state: &HandshakeState, now: Instant) -> RtcpAction {
    if !state.vdly_sent {
        return RtcpAction::SendVdly;
    }
    if !state.cver_sent {
        let timed_out = state
            .vdly_sent_at
            .map(|sent_at| now.duration_since(sent_at) >= XDLY_TIMEOUT)
            .unwrap_or(false);
        return if state.xdly_received || timed_out {
            RtcpAction::SendCver
        } else {
            RtcpAction::Wait
        };
    }
    // Reference client's gate: once both of our packets are sent, real keepalive
    // Receiver Reports start whether or not XDLY/NCLI arrived; those are negotiation
    // acks, not preconditions.
    RtcpAction::KeepaliveRr
}

async fn rtcp_loop(
    send_socket: UdpSocket,
    recv_socket: UdpSocket,
    roku_addr: SocketAddr,
    mut stop_rx: watch::Receiver<bool>,
    mut sync_delay_rx: watch::Receiver<u32>,
) {
    let our_ssrc = random_ssrc();
    let mut state = HandshakeState {
        vdly_sent: false,
        cver_sent: false,
        xdly_received: false,
        ncli_received: false,
        sync_delay_ms: *sync_delay_rx.borrow(),
        vdly_sent_at: None,
        keepalive_logged: false,
    };

    let mut ticker = tokio::time::interval(RTCP_TICK);
    let mut recv_buf = [0u8; 2048];

    loop {
        tokio::select! {
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() {
                    let bye = build_bye_packet(our_ssrc);
                    let _ = send_socket.send_to(&bye, roku_addr).await;
                    return;
                }
            }
            result = sync_delay_rx.changed() => {
                // Errs only if the sender (rtp_receive_loop) was dropped; nothing more will arrive,
                // so the loop continues.
                if result.is_ok() {
                    let measured_ms = *sync_delay_rx.borrow();
                    debug!(
                        previous = state.sync_delay_ms,
                        measured = measured_ms,
                        "sync delay changed; updating VDLY target"
                    );
                    state.sync_delay_ms = measured_ms;
                    if state.vdly_sent {
                        // VDLY already sent using the initial value: resend with the measured value (the
                        // same path as when Roku's XDLY asks for a different one).
                        state.vdly_sent = false;
                    }
                }
            }
            _ = ticker.tick() => {
                let action = decide_action(&state, Instant::now());
                let packet = match action {
                    RtcpAction::SendVdly => {
                        build_app_packet(b"VDLY", &(state.sync_delay_ms * 1000).to_be_bytes())
                    }
                    RtcpAction::SendCver => build_app_packet(b"CVER", CLIENT_VERSION),
                    RtcpAction::KeepaliveRr => build_keepalive_packet(our_ssrc),
                    RtcpAction::Wait => continue,
                };
                match send_socket.send_to(&packet, roku_addr).await {
                    Ok(_) => match action {
                        RtcpAction::SendVdly => {
                            state.vdly_sent = true;
                            state.vdly_sent_at = Some(Instant::now());
                            debug!(delay_ms = state.sync_delay_ms, "sent VDLY");
                        }
                        RtcpAction::SendCver => {
                            state.cver_sent = true;
                            if !state.xdly_received {
                                debug!(
                                    "XDLY never arrived within {XDLY_TIMEOUT:?}; sending CVER \
                                     anyway, this Roku's firmware may just not reply to VDLY"
                                );
                            }
                            debug!("sent CVER");
                        }
                        RtcpAction::KeepaliveRr => {
                            // Only the first keepalive is logged, not all ~5/sec.
                            if !state.keepalive_logged {
                                state.keepalive_logged = true;
                                debug!("sending RR+SDES keepalive (RTCP handshake phase done)");
                            }
                        }
                        _ => {}
                    },
                    Err(err) => warn!(%err, "failed to send RTCP packet"),
                }
            }
            result = recv_socket.recv_from(&mut recv_buf) => {
                let (len, from) = match result {
                    Ok(v) => v,
                    Err(err) => {
                        warn!(%err, "RTCP recv error");
                        continue;
                    }
                };
                debug!(%from, bytes = len, "RTCP datagram received");
                for (name, data) in parse_rtcp_app_packets(&recv_buf[..len]) {
                    match &name {
                        b"XDLY" if data.len() == 4 => {
                            let received_us =
                                u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                            let received_ms = received_us / 1000;
                            if received_ms == state.sync_delay_ms {
                                state.xdly_received = true;
                                debug!(delay_ms = received_ms, "XDLY acknowledged our delay");
                            } else {
                                debug!(
                                    requested = state.sync_delay_ms,
                                    roku_wants = received_ms,
                                    "Roku requested a different sync delay; resending VDLY"
                                );
                                state.sync_delay_ms = received_ms;
                                state.vdly_sent = false;
                            }
                        }
                        b"NCLI" => {
                            state.ncli_received = true;
                            debug!("received NCLI (new client ack)");
                        }
                        _ => {}
                    }
                    if state.done() {
                        debug!("RTCP handshake fully acknowledged (VDLY+CVER+XDLY+NCLI)");
                    }
                }
            }
        }
    }
}

/// RTCP APP packet (RFC3550 §6.7): 4-byte header (V=2,P=0,subtype=0 /
/// PT=204 / length=3 words) + 4-byte SSRC (0, matching the reference
/// client) + 4-byte ASCII name + 4 bytes of data. 16 bytes total.
fn build_app_packet(name: &[u8; 4], data: &[u8; 4]) -> Vec<u8> {
    let mut packet = Vec::with_capacity(16);
    packet.push(0x80); // V=2, P=0, subtype=0
    packet.push(204); // PT = APP
    packet.extend_from_slice(&3u16.to_be_bytes()); // length = 4 words - 1
    packet.extend_from_slice(&0u32.to_be_bytes()); // SSRC = 0
    packet.extend_from_slice(name);
    packet.extend_from_slice(data);
    packet
}

/// Minimal RTCP Receiver Report: RC=0 (no report blocks). RFC3550 §6.1 requires an
/// RR/SR to be followed by an SDES packet with a CNAME in the same compound packet;
/// see `build_keepalive_packet`, which is what is sent.
fn build_rr_packet(ssrc: u32) -> Vec<u8> {
    let mut packet = Vec::with_capacity(8);
    packet.push(0x80); // V=2, P=0, RC=0
    packet.push(201); // PT = RR
    packet.extend_from_slice(&1u16.to_be_bytes()); // length = 2 words - 1
    packet.extend_from_slice(&ssrc.to_be_bytes());
    packet
}

/// RTCP SDES packet (RFC3550 §6.5) with one chunk holding a CNAME item, the minimum
/// RFC3550 §6.1 requires in every compound RTCP packet alongside its RR/SR. RR-only
/// keepalives arrived on the wire (packet capture) and the Roku still stopped
/// streaming; adding SDES mattered.
fn build_sdes_packet(ssrc: u32, cname: &str) -> Vec<u8> {
    let cname_bytes = cname.as_bytes();
    let mut chunk = Vec::new();
    chunk.extend_from_slice(&ssrc.to_be_bytes());
    chunk.push(1); // SDES item type 1 = CNAME
    chunk.push(cname_bytes.len() as u8);
    chunk.extend_from_slice(cname_bytes);
    chunk.push(0); // end-of-item-list marker
    while chunk.len() % 4 != 0 {
        chunk.push(0); // pad chunk to a 32-bit boundary
    }

    let mut packet = Vec::with_capacity(4 + chunk.len());
    packet.push(0x81); // V=2, P=0, SC=1 (one chunk)
    packet.push(202); // PT = SDES
    let length_words = ((4 + chunk.len()) / 4 - 1) as u16;
    packet.extend_from_slice(&length_words.to_be_bytes());
    packet.extend_from_slice(&chunk);
    packet
}

/// The keepalive: RR immediately followed by SDES in one UDP datagram, the compound
/// packet RFC3550 requires. See `build_sdes_packet`.
fn build_keepalive_packet(ssrc: u32) -> Vec<u8> {
    let mut packet = build_rr_packet(ssrc);
    packet.extend(build_sdes_packet(ssrc, "ralf"));
    packet
}

fn build_bye_packet(ssrc: u32) -> Vec<u8> {
    let mut packet = Vec::with_capacity(8);
    packet.push(0x81); // V=2, P=0, SC=1
    packet.push(203); // PT = BYE
    packet.extend_from_slice(&1u16.to_be_bytes());
    packet.extend_from_slice(&ssrc.to_be_bytes());
    packet
}

/// Any value unlikely to collide within a session; cryptographic randomness is not
/// needed.
fn random_ssrc() -> u32 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(1);
    nanos.wrapping_mul(2_654_435_761).max(1)
}

/// Walks a (possibly compound) RTCP packet (Roku may bundle several in one UDP
/// datagram, per RFC3550) and returns every APP packet's (name, data) pair.
fn parse_rtcp_app_packets(mut bytes: &[u8]) -> Vec<([u8; 4], Vec<u8>)> {
    let mut results = Vec::new();
    while bytes.len() >= 4 {
        let pt = bytes[1];
        let length_words = u16::from_be_bytes([bytes[2], bytes[3]]) as usize;
        let packet_len = (length_words + 1) * 4;
        if packet_len == 0 || bytes.len() < packet_len {
            break; // malformed/truncated, stop rather than misread
        }
        if pt == 204 && packet_len >= 16 {
            let mut name = [0u8; 4];
            name.copy_from_slice(&bytes[8..12]);
            results.push((name, bytes[12..packet_len].to_vec()));
        }
        bytes = &bytes[packet_len..];
    }
    results
}
