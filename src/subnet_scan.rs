//! Fallback discovery: local-subnet TCP scan on Roku's ECP port (8060), used when
//! SSDP finds nothing.
//!
//! Against a default-deny stateful firewall (see `discovery.rs`'s module doc), SSDP
//! replies arrive from each device's unicast address, not the multicast address the
//! query was sent to, so connection tracking never marks them ESTABLISHED/RELATED
//! and they are dropped. Not fixable from inside the app.
//!
//! An outbound TCP connection is matched as ESTABLISHED/RELATED: the SYN-ACK returns
//! from the address and port connected to. When SSDP comes back empty, this scans
//! every host address in the local subnet(s), attempts a fast TCP connect to port
//! 8060 on each, and confirms Rokus among the responders via `/query/device-info`.
//! Slower than SSDP, independent of multicast and firewall state. Roam uses the same
//! fallback.

use crate::discovery::DiscoveredDevice;
use crate::ecp::EcpClient;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::debug;

const ECP_PORT: u16 = 8060;
const CONNECT_TIMEOUT: Duration = Duration::from_millis(800);
const MAX_CONCURRENT: usize = 64;
/// Cap on addresses probed, for very large subnets (Roam uses a similar cap).
const MAX_HOSTS: usize = 1024;

/// Every usable host address in `ip`'s subnet (per `netmask`), excluding network and
/// broadcast, capped at `MAX_HOSTS`. For larger subnets (some office/ISP networks),
/// scans a window centered on `ip`: devices sharing the DHCP pool tend to cluster
/// near the scanner's address.
fn subnet_hosts(ip: Ipv4Addr, netmask: Ipv4Addr) -> Vec<Ipv4Addr> {
    let ip_bits = u32::from(ip);
    let mask_bits = u32::from(netmask);
    let network = ip_bits & mask_bits;
    let broadcast = network | !mask_bits;

    let first_host = network.saturating_add(1);
    let last_host = broadcast.saturating_sub(1);
    if last_host < first_host {
        return Vec::new(); // degenerate mask (e.g. /31 or /32)
    }

    let total = (last_host - first_host + 1) as usize;
    let (start, end) = if total <= MAX_HOSTS {
        (first_host, last_host)
    } else {
        let half = (MAX_HOSTS / 2) as u32;
        let start = ip_bits.saturating_sub(half).max(first_host);
        let end = (start + MAX_HOSTS as u32 - 1).min(last_host);
        (start, end)
    };

    (start..=end).map(Ipv4Addr::from).collect()
}

/// Scans the local subnet(s) for devices answering on Roku's ECP port, streaming
/// each confirmed device to `found_tx` as found. The scan can take several seconds.
pub async fn scan(found_tx: async_channel::Sender<DiscoveredDevice>) {
    let mut candidates = Vec::new();
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            if iface.is_loopback() {
                continue;
            }
            if let if_addrs::IfAddr::V4(v4) = iface.addr {
                candidates.extend(subnet_hosts(v4.ip, v4.netmask));
            }
        }
    }
    candidates.sort_unstable();
    candidates.dedup();
    debug!(count = candidates.len(), "scanning subnet for Roku devices");

    let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT));
    let mut tasks = JoinSet::new();

    for ip in candidates {
        let permit = Arc::clone(&semaphore);
        tasks.spawn(async move {
            let _permit = permit.acquire_owned().await.ok()?;

            let addr = format!("{ip}:{ECP_PORT}");
            match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(&addr)).await {
                Ok(Ok(_stream)) => {}
                _ => return None, // timed out, refused, or unreachable
            }

            // Something answered on 8060. Confirms it is a Roku rather than another device on
            // that port.
            let client = EcpClient::new(ip.to_string());
            match client.device_info().await {
                Ok(info) => Some(DiscoveredDevice {
                    location: format!("http://{ip}:8060/"),
                    usn: format!("uuid:roku:ecp:{}", info.serial_number),
                    friendly_name: (!info.name().trim().is_empty()).then(|| info.name().to_string()),
                    user_location: info.location().map(str::to_string),
                    model_name: (!info.model_name.trim().is_empty()).then(|| info.model_name.clone()),
                }),
                Err(_) => None,
            }
        });
    }

    let mut count = 0;
    while let Some(result) = tasks.join_next().await {
        if let Ok(Some(device)) = result {
            debug!(location = %device.location, "found Roku via subnet scan");
            count += 1;
            let _ = found_tx.send(device).await;
        }
    }

    debug!(count, "subnet scan finished");
}
