//! SSDP discovery of Roku devices on the LAN. Roku responds to an M-SEARCH
//! multicast with an ECP-specific search target, returning a `LOCATION` header with
//! its ECP base URL.
//!
//! ## Why this binds per-interface instead of `0.0.0.0`
//!
//! With more than one active interface (VPNs, Docker bridges, Tailscale), a UDP
//! socket bound to `0.0.0.0` does not guarantee outgoing multicast leaves via the
//! LAN interface. Multicast egress is set by the `IP_MULTICAST_IF` socket option,
//! which the kernel otherwise picks from routing metrics that can point at the wrong
//! interface. tokio's `UdpSocket` does not expose that option, so the socket is
//! built with `socket2` and converted.
//!
//! This module enumerates every non-loopback local IPv4 interface, binds one socket
//! per interface with `IP_MULTICAST_IF` pinned to it, and sends and listens on all
//! of them concurrently. Binding to `0.0.0.0` can silently find nothing on a
//! multi-homed machine.

use anyhow::{Context, Result};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tracing::debug;

const SSDP_MULTICAST_IP: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
const SSDP_PORT: u16 = 1900;
const SEARCH_TARGET: &str = "roku:ecp";

/// Seconds devices are told they have to reply (the SSDP `MX` value). Devices
/// randomize their reply delay in [0, MX], so the caller's collection window needs
/// headroom past this.
const SSDP_MX_SECS: u32 = 3;

/// UDP has no delivery guarantee, so the M-SEARCH is sent more than once per
/// interface, spaced out.
const SEARCH_ATTEMPTS: u32 = 3;
const SEARCH_ATTEMPT_SPACING: Duration = Duration::from_millis(400);

/// Above the SSDP-conventional TTL of 1, for mesh wifi systems or routed VLANs
/// between this machine and the Roku.
const MULTICAST_TTL: u32 = 4;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DiscoveredDevice {
    /// SSDP LOCATION header URL, e.g. "http://192.168.1.42:8060/". Distinct from
    /// `user_location`.
    pub location: String,
    /// e.g. "uuid:roku:ecp:XXXXXXXXXXXX"
    pub usn: String,
    /// The device's name: `device-info`'s `user-device-name` if customized, else
    /// `friendly-device-name`, else `friendly-model-name` (mirrors
    /// `ecp::DeviceInfo::name()`). Excludes the user-set location, which is shown on a
    /// separate line (`user_location`). `None` until `enrich_one`/`quick_reverify` fills
    /// it via an ECP device-info query, or if that failed or timed out.
    pub friendly_name: Option<String>,
    /// `device-info`'s `user-device-location` (e.g. "Bedroom"), separate from
    /// `user-device-name`, which defaults to the model name. `None` if never set
    /// (optional during Roku account setup); the UI then falls back to `friendly_name`.
    #[serde(default)]
    pub user_location: Option<String>,
    /// `device-info`'s `model-name` (e.g. "50S421", not `friendly-model-name`). Not
    /// currently shown anywhere.
    #[serde(default)]
    #[allow(dead_code)]
    pub model_name: Option<String>,
}

impl DiscoveredDevice {
    /// Extracts the IP from the LOCATION header for use with EcpClient.
    pub fn ip(&self) -> Option<String> {
        let stripped = self.location.strip_prefix("http://")?;
        let host_port = stripped.split('/').next()?;
        let host = host_port.split(':').next()?;
        Some(host.to_string())
    }
}

/// Every non-loopback local IPv4 address, one per interface. Falls back to
/// `[UNSPECIFIED]` (OS picks) if enumeration fails or finds nothing.
fn local_ipv4_addresses() -> Vec<Ipv4Addr> {
    let addrs: Vec<Ipv4Addr> = if_addrs::get_if_addrs()
        .map(|ifaces| {
            ifaces
                .into_iter()
                .filter(|iface| !iface.is_loopback())
                .filter_map(|iface| match iface.addr {
                    if_addrs::IfAddr::V4(v4) => Some(v4.ip),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();

    if addrs.is_empty() {
        debug!("no non-loopback IPv4 interfaces found; falling back to unspecified");
        vec![Ipv4Addr::UNSPECIFIED]
    } else {
        addrs
    }
}

/// Builds a UDP socket bound to `bind_addr` with `IP_MULTICAST_IF` pinned to the
/// same address, so outgoing multicast leaves via this interface regardless of the
/// default route.
fn make_interface_socket(bind_addr: Ipv4Addr) -> Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))
        .context("creating socket")?;
    socket.set_reuse_address(true).ok();
    socket
        .set_multicast_if_v4(&bind_addr)
        .context("setting IP_MULTICAST_IF")?;
    socket.set_multicast_ttl_v4(MULTICAST_TTL).ok();
    socket.set_nonblocking(true).context("setting nonblocking")?;

    let sock_addr = SockAddr::from(SocketAddr::V4(SocketAddrV4::new(bind_addr, 0)));
    socket.bind(&sock_addr).context("binding to interface")?;

    let std_socket: std::net::UdpSocket = socket.into();
    UdpSocket::from_std(std_socket).context("wrapping in tokio UdpSocket")
}

/// Sends an SSDP M-SEARCH for `roku:ecp` on every local interface and streams
/// confirmed devices to `found_tx` as found, each enriched with its friendly name
/// before being sent. Returns the count found, so `discover_with_fallback` knows
/// whether to fall back to a subnet scan.
///
/// SSDP is multicast UDP without guaranteed delivery, and some networks (client/AP
/// isolation on guest wifi, restrictive firewalls) block multicast between devices
/// on any interface. Callers should offer a manual "add by IP" alongside this.
///
/// `window` should be longer than `SSDP_MX_SECS` (5s or more); devices may wait up
/// to MX seconds before replying.
pub async fn discover(window: Duration, found_tx: async_channel::Sender<DiscoveredDevice>) -> Result<usize> {
    let interfaces = local_ipv4_addresses();
    debug!(?interfaces, "attempting discovery on interfaces");

    let mut sockets: Vec<(Ipv4Addr, Arc<UdpSocket>)> = Vec::new();
    for addr in interfaces {
        match make_interface_socket(addr) {
            Ok(socket) => sockets.push((addr, Arc::new(socket))),
            Err(err) => debug!(%addr, %err, "failed to set up discovery socket on interface"),
        }
    }

    if sockets.is_empty() {
        anyhow::bail!("could not bind a discovery socket on any interface");
    }

    let request = format!(
        "M-SEARCH * HTTP/1.1\r\n\
         Host: {ip}:{port}\r\n\
         Man: \"ssdp:discover\"\r\n\
         ST: {st}\r\n\
         MX: {mx}\r\n\r\n",
        ip = SSDP_MULTICAST_IP,
        port = SSDP_PORT,
        st = SEARCH_TARGET,
        mx = SSDP_MX_SECS,
    );
    let multicast_target = SocketAddr::V4(SocketAddrV4::new(SSDP_MULTICAST_IP, SSDP_PORT));

    for attempt in 0..SEARCH_ATTEMPTS {
        for (addr, socket) in &sockets {
            match socket.send_to(request.as_bytes(), multicast_target).await {
                Ok(_) => debug!(attempt, %addr, "sent SSDP M-SEARCH"),
                Err(err) => debug!(attempt, %addr, %err, "failed to send SSDP M-SEARCH"),
            }
        }
        if attempt + 1 < SEARCH_ATTEMPTS {
            tokio::time::sleep(SEARCH_ATTEMPT_SPACING).await;
        }
    }

    // One reader task per interface, feeding a shared channel.
    let (tx, mut rx) = mpsc::channel::<(Ipv4Addr, SocketAddr, Vec<u8>)>(64);
    let mut reader_handles = Vec::new();
    for (addr, socket) in &sockets {
        let addr = *addr;
        let tx = tx.clone();
        let socket = Arc::clone(socket);
        reader_handles.push(tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            loop {
                match socket.recv_from(&mut buf).await {
                    Ok((len, from)) => {
                        if tx.send((addr, from, buf[..len].to_vec())).await.is_err() {
                            break; // receiver dropped, collection loop ended
                        }
                    }
                    Err(_) => break,
                }
            }
        }));
    }
    drop(tx); // collection loop's rx.recv() returns None once all readers exit

    let mut seen_usns: HashSet<String> = HashSet::new();
    let sleep = tokio::time::sleep(window);
    tokio::pin!(sleep);

    // Enrichment (an ECP device-info query per device) runs in concurrent tasks joined
    // at the end, so a slow device doesn't block others.
    let mut enrich_tasks = tokio::task::JoinSet::new();
    let mut count = 0;

    loop {
        tokio::select! {
            _ = &mut sleep => break,
            maybe_msg = rx.recv() => {
                match maybe_msg {
                    Some((iface, from, data)) => {
                        debug!(%iface, %from, bytes = data.len(), "received SSDP datagram");
                        match parse_ssdp_response(&data) {
                            Some(device) => {
                                if seen_usns.insert(device.usn.clone()) {
                                    count += 1;
                                    let found_tx = found_tx.clone();
                                    enrich_tasks.spawn(async move {
                                        let device = enrich_one(device).await;
                                        let _ = found_tx.send(device).await;
                                    });
                                }
                            }
                            None => debug!(
                                raw = %String::from_utf8_lossy(&data),
                                "SSDP datagram didn't parse as a device response"
                            ),
                        }
                    }
                    None => break,
                }
            }
        }
    }

    for handle in reader_handles {
        handle.abort();
    }
    // Waits for in-flight enrichment lookups so `discover` returning means no more
    // sends are coming; `discover_with_fallback` and the UI use that as their
    // completion signal.
    while enrich_tasks.join_next().await.is_some() {}

    debug!(count, "SSDP discovery finished");
    Ok(count)
}

/// Tries SSDP first and falls back to a local-subnet TCP scan (`subnet_scan`) if
/// SSDP finds nothing or errors (e.g. no socket could be bound). Callers should use
/// this instead of `discover`; see `subnet_scan`'s module doc for why the fallback
/// exists.
///
/// Devices stream to `found_tx` as found (see `discover` and `subnet_scan::scan`) so
/// callers can render each as it arrives; the subnet scan can take several seconds.
pub async fn discover_with_fallback(ssdp_window: Duration, found_tx: async_channel::Sender<DiscoveredDevice>) {
    let ssdp_count = match discover(ssdp_window, found_tx.clone()).await {
        Ok(count) => count,
        Err(err) => {
            debug!(%err, "SSDP failed outright; falling back to subnet scan");
            0
        }
    };
    if ssdp_count == 0 {
        debug!("SSDP found nothing; falling back to subnet scan");
        crate::subnet_scan::scan(found_tx).await;
    }
}

/// Re-checks previously seen devices (see `ui/window.rs`'s saved-devices launch
/// check) and streams those that still respond to `found_tx`. One concurrent ECP
/// device-info query per device with a short timeout, instead of a full
/// SSDP/subnet-scan pass. Also refreshes `friendly_name` from the live response.
pub async fn quick_reverify(cached: Vec<DiscoveredDevice>, found_tx: async_channel::Sender<DiscoveredDevice>) {
    let mut tasks = tokio::task::JoinSet::new();
    for device in cached {
        let found_tx = found_tx.clone();
        tasks.spawn(async move {
            let Some(ip) = device.ip() else { return };
            let client = crate::ecp::EcpClient::new(ip);
            let lookup = tokio::time::timeout(Duration::from_millis(800), client.device_info()).await;
            if let Ok(Ok(info)) = lookup {
                let name = info.name();
                let refreshed = DiscoveredDevice {
                    friendly_name: (!name.trim().is_empty())
                        .then(|| name.to_string())
                        .or(device.friendly_name.clone()),
                    user_location: info.location().map(str::to_string).or(device.user_location.clone()),
                    model_name: (!info.model_name.trim().is_empty())
                        .then(|| info.model_name.clone())
                        .or(device.model_name.clone()),
                    ..device
                };
                let _ = found_tx.send(refreshed).await;
            }
        });
    }
    while tasks.join_next().await.is_some() {}
}

/// Single-device reachability check: the same ECP call as `quick_reverify`, for one
/// device with no channel/streaming, for the device-loading page and the startup
/// last-device restore. Its timeout is longer than `quick_reverify`'s 800ms: that
/// one refreshes a list in the background, while this is a foreground wait.
pub async fn is_reachable(ip: &str) -> bool {
    let client = crate::ecp::EcpClient::new(ip);
    matches!(tokio::time::timeout(Duration::from_secs(2), client.device_info()).await, Ok(Ok(_)))
}

/// Fills in `friendly_name` if missing, via an ECP device-info query (2s timeout).
/// Returns the device unchanged if the query fails or times out; the UI shows the IP
/// for those.
async fn enrich_one(device: DiscoveredDevice) -> DiscoveredDevice {
    if device.friendly_name.is_some() {
        return device;
    }
    let Some(ip) = device.ip() else {
        return device;
    };
    let client = crate::ecp::EcpClient::new(ip);
    let lookup = tokio::time::timeout(Duration::from_secs(2), client.device_info()).await;
    match lookup {
        Ok(Ok(info)) if !info.name().trim().is_empty() => DiscoveredDevice {
            friendly_name: Some(info.name().to_string()),
            user_location: info.location().map(str::to_string),
            model_name: (!info.model_name.trim().is_empty()).then(|| info.model_name.clone()),
            ..device
        },
        _ => device,
    }
}

fn parse_ssdp_response(bytes: &[u8]) -> Option<DiscoveredDevice> {
    let text = String::from_utf8_lossy(bytes);
    let mut location = None;
    let mut usn = None;

    for line in text.lines() {
        let mut parts = line.splitn(2, ':');
        let key = parts.next()?.trim().to_ascii_lowercase();
        let value = parts.next().unwrap_or("").trim().to_string();
        match key.as_str() {
            "location" => location = Some(value),
            "usn" => usn = Some(value),
            _ => {}
        }
    }

    Some(DiscoveredDevice {
        location: location?,
        usn: usn.unwrap_or_default(),
        friendly_name: None,
        user_location: None,
        model_name: None,
    })
}
