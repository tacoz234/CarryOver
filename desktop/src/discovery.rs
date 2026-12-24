//! Finds other devices in the group on the local network with mDNS.
use crate::hub::Hub;
use crate::protocol::{GroupKey, group_tag};
use anyhow::{Context, Result};
use mdns_sd::{
    DaemonEvent, RecvTimeoutError, ResolvedService, ScopedIp, ServiceDaemon, ServiceEvent,
    ServiceInfo,
};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV6};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

const SERVICE_TYPE: &str = "_copyblip._tcp.local.";

const MAX_TARGETS: usize = 64;
const MAX_ADDRESSES_PER_TARGET: usize = 16;
const POLL_INTERVAL: Duration = Duration::from_secs(5);
const ISOLATED_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

type Addresses = Arc<Mutex<Vec<String>>>;

fn is_shared_range_v4(ip: Ipv4Addr) -> bool {
    let [first, second, ..] = ip.octets();
    first == 100 && second & 0xc0 == 64
}

fn local_endpoint(ip: IpAddr, port: u16, scope: u32) -> Option<SocketAddr> {
    if port == 0 {
        return None;
    }
    match ip {
        IpAddr::V4(ip)
            if ip.is_private()
                || ip.is_link_local()
                || ip.is_loopback()
                || is_shared_range_v4(ip) =>
        {
            Some(SocketAddr::from((ip, port)))
        }
        IpAddr::V6(ip) if ip.is_unique_local() => Some(SocketAddr::from((ip, port))),
        IpAddr::V6(ip) if ip.is_unicast_link_local() && scope != 0 => {
            Some(SocketAddrV6::new(ip, port, 0, scope).into())
        }
        _ => None,
    }
}

/// Prefer LAN RFC1918 IPv4 ahead of mesh-VPN (`100.64/10`), then link-local/
/// loopback IPv4, then IPv6, matching the desktop agent's IPv4 listener so
/// unreachable VPN/IPv6 addresses never shadow a working LAN IPv4 endpoint.
fn endpoint_priority(addr: &SocketAddr) -> u8 {
    match addr {
        SocketAddr::V4(v4) if v4.ip().is_private() => 0,
        SocketAddr::V4(v4) if is_shared_range_v4(*v4.ip()) => 1,
        SocketAddr::V4(_) => 2,
        SocketAddr::V6(v6) if v6.ip().is_unique_local() => 3,
        SocketAddr::V6(_) => 4,
    }
}

#[derive(Default)]
struct Targets {
    by_fullname: HashMap<String, Addresses>,
    // A removed dialer can still be connecting, sleeping, or serving a peer.
    // Count its slot until Hub::dial actually drops the address list.
    dialers: Vec<Weak<Mutex<Vec<String>>>>,
}

enum Resolution {
    Dial(String, Addresses),
    AtCapacity,
    NoDial,
}

impl Targets {
    fn resolved(&mut self, service: &ResolvedService, group: &str, device: &str) -> Resolution {
        let fullname = service.get_fullname().to_ascii_lowercase();
        let peer = service.get_property_val_str("device");
        let Some(peer_id) = peer.filter(|id| {
            service.get_property_val_str("group") == Some(group)
                // Anyone on the network can advertise anything, and this goes
                // in the log.
                && crate::config::is_valid_device_id(id)
                && *id != device
        }) else {
            self.removed(&fullname);
            return Resolution::NoDial;
        };

        let mut endpoints: Vec<SocketAddr> = service
            .get_addresses()
            .iter()
            .filter_map(|ip| {
                let scope = match ip {
                    ScopedIp::V6(v6) => v6.scope_id().index,
                    _ => 0,
                };
                local_endpoint(ip.to_ip_addr(), service.get_port(), scope)
            })
            .collect();
        endpoints.sort_by(|a, b| {
            endpoint_priority(a)
                .cmp(&endpoint_priority(b))
                .then_with(|| a.to_string().cmp(&b.to_string()))
        });
        endpoints.dedup();
        let addresses: Vec<String> = endpoints
            .into_iter()
            .take(MAX_ADDRESSES_PER_TARGET)
            .map(|addr| addr.to_string())
            .collect();

        if addresses.is_empty() {
            self.removed(&fullname);
            return Resolution::NoDial;
        }
        if let Some(shared) = self.by_fullname.get(&fullname) {
            *shared.lock().unwrap() = addresses;
            return Resolution::NoDial;
        }

        self.dialers.retain(|dialer| dialer.strong_count() > 0);
        if self.dialers.len() >= MAX_TARGETS {
            return Resolution::AtCapacity;
        }
        let shared = Arc::new(Mutex::new(addresses));
        self.dialers.push(Arc::downgrade(&shared));
        self.by_fullname.insert(fullname, shared.clone());
        Resolution::Dial(peer_id.to_owned(), shared)
    }

    fn removed(&mut self, fullname: &str) {
        if let Some(shared) = self.by_fullname.remove(&fullname.to_ascii_lowercase()) {
            shared.lock().unwrap().clear();
        }
    }

    /// Retires all currently tracked services (for example after rebuilding
    /// the mDNS daemon) while retaining weak handles so still-exiting dialers
    /// continue counting toward `MAX_TARGETS`.
    fn clear_active(&mut self) {
        for shared in self.by_fullname.drain().map(|(_, shared)| shared) {
            shared.lock().unwrap().clear();
        }
    }
}

impl Drop for Targets {
    fn drop(&mut self) {
        for shared in self.by_fullname.values() {
            shared.lock().unwrap().clear();
        }
    }
}

fn active_interface_ips() -> Vec<IpAddr> {
    let mut ips: Vec<IpAddr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .map(|iface| iface.ip())
        .filter(|ip| !ip.is_loopback())
        .collect();
    ips.sort();
    ips.dedup();
    ips
}

fn build_service_info(device: &str, tag: &str, port: u16) -> Result<ServiceInfo> {
    let properties = [("group", tag), ("device", device)];
    let host = format!("copyblip-{device}.local.");
    Ok(
        ServiceInfo::new(SERVICE_TYPE, device, &host, "", port, &properties[..])?
            .enable_addr_auto(),
    )
}

fn start_daemon(
    device: &str,
    tag: &str,
    port: u16,
) -> Result<(
    ServiceDaemon,
    mdns_sd::Receiver<ServiceEvent>,
    mdns_sd::Receiver<DaemonEvent>,
)> {
    let daemon = ServiceDaemon::new().context("starting mDNS")?;
    let monitor = daemon.monitor()?;
    daemon.register(build_service_info(device, tag, port)?)?;
    let events = daemon.browse(SERVICE_TYPE)?;
    Ok((daemon, events, monitor))
}

pub fn start(hub: Arc<Hub>, key: &GroupKey, device: &str, port: u16) -> Result<()> {
    let tag = group_tag(key);
    let (mut daemon, mut events, mut monitor) = start_daemon(device, &tag, port)?;
    let device = device.to_owned();

    thread::spawn(move || {
        let mut targets = Targets::default();
        let mut reported_capacity = false;
        let mut last_ips = active_interface_ips();
        let mut last_refresh = Instant::now();
        let mut last_error_log: Option<Instant> = None;
        loop {
            let mut needs_rebuild = false;
            match events.recv_timeout(POLL_INTERVAL) {
                Ok(ServiceEvent::ServiceResolved(service)) => {
                    match targets.resolved(&service, &tag, &device) {
                        Resolution::Dial(peer_id, shared) => {
                            eprintln!(
                                "found {} at {}",
                                peer_id,
                                shared.lock().unwrap().join(", ")
                            );
                            hub.dial_device(peer_id, shared)
                        }
                        Resolution::AtCapacity if !reported_capacity => {
                            eprintln!("mDNS discovery reached its limit of {MAX_TARGETS} dialers");
                            reported_capacity = true;
                        }
                        _ => {}
                    }
                }
                Ok(ServiceEvent::ServiceRemoved(_, fullname)) => {
                    if targets.by_fullname.contains_key(&fullname.to_ascii_lowercase()) {
                        eprintln!("lost {fullname:?}");
                    }
                    targets.removed(&fullname)
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    needs_rebuild = true;
                }
            }

            while let Ok(event) = monitor.try_recv() {
                if let DaemonEvent::Error(error) = event {
                    // Don't tear down the daemon on transient per-interface
                    // errors (e.g., multicast failing on a VPN interface):
                    // rebuilding sends goodbye packets to working LAN peers.
                    if last_error_log
                        .is_none_or(|at| at.elapsed() >= Duration::from_secs(60))
                    {
                        eprintln!("mDNS daemon error: {error}");
                        last_error_log = Some(Instant::now());
                    }
                }
            }

            let current_ips = active_interface_ips();
            let ips_changed = current_ips != last_ips;
            if ips_changed {
                last_ips = current_ips;
                hub.local_addresses_changed();
            }
            let isolated_refresh =
                hub.peer_count() == 0 && last_refresh.elapsed() >= ISOLATED_REFRESH_INTERVAL;

            if needs_rebuild {
                targets.clear_active();
                let _ = daemon.shutdown();
                match start_daemon(&device, &tag, port) {
                    Ok((new_daemon, new_events, new_monitor)) => {
                        daemon = new_daemon;
                        events = new_events;
                        monitor = new_monitor;
                        last_refresh = Instant::now();
                    }
                    Err(error) => {
                        eprintln!("couldn't restart mDNS: {error:#}");
                        thread::sleep(POLL_INTERVAL);
                    }
                }
            } else if ips_changed || isolated_refresh {
                last_refresh = Instant::now();
                let refreshed = build_service_info(&device, &tag, port).and_then(|info| {
                    daemon.register(info)?;
                    let _ = daemon.stop_browse(SERVICE_TYPE);
                    Ok(daemon.browse(SERVICE_TYPE)?)
                });
                match refreshed {
                    Ok(new_events) => events = new_events,
                    Err(error) => {
                        eprintln!("couldn't refresh mDNS: {error:#}");
                    }
                }
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::ToSocketAddrs;

    fn service(instance: &str, txt: &[(&str, &str)]) -> ResolvedService {
        ServiceInfo::new(
            SERVICE_TYPE,
            instance,
            "peer.local.",
            "192.168.1.5",
            4321,
            txt,
        )
        .unwrap()
        .as_resolved_service()
    }

    #[test]
    fn local_addresses_have_dialable_ports_and_scopes() {
        for (ip, scope, endpoint) in [
            ("10.0.0.2", 0, "10.0.0.2:4321"),
            ("100.64.0.5", 0, "100.64.0.5:4321"),
            ("169.254.1.2", 0, "169.254.1.2:4321"),
            ("127.0.0.1", 0, "127.0.0.1:4321"),
            ("fc00::1", 5, "[fc00::1]:4321"),
            ("fd00::1", 0, "[fd00::1]:4321"),
            ("fe80::1", 5, "[fe80::1%5]:4321"),
            ("febf::1", 8, "[febf::1%8]:4321"),
        ] {
            let ip = ip.parse().unwrap();
            let address = local_endpoint(ip, 4321, scope).unwrap();
            assert_eq!(address.to_string(), endpoint);
            assert_eq!(endpoint.to_socket_addrs().unwrap().next(), Some(address));
            assert_eq!(local_endpoint(ip, 0, scope), None);
        }
        for (ip, scope) in [
            ("8.8.8.8", 0),
            ("100.63.255.255", 0),
            ("100.128.0.0", 0),
            ("0.0.0.0", 0),
            ("224.0.0.251", 0),
            ("fe80::1", 0),
            ("fec0::1", 5),
            ("ff02::1", 5),
            ("2001:db8::1", 5),
            ("::ffff:127.0.0.1", 0),
        ] {
            assert_eq!(local_endpoint(ip.parse().unwrap(), 4321, scope), None);
        }
    }

    #[test]
    fn updates_and_removals_use_the_full_service_name() {
        let mut targets = Targets::default();
        let mut svc = service("Office (2)", &[("device", "laptop"), ("group", "g")]);
        let Resolution::Dial(peer_id, shared) = targets.resolved(&svc, "g", "self") else {
            panic!("expected a new dialer")
        };
        assert_eq!(peer_id, "laptop");
        targets.removed("laptop._copyblip._tcp.local.");
        assert_eq!(*shared.lock().unwrap(), ["192.168.1.5:4321"]);
        svc.port = 5432;
        assert!(matches!(
            targets.resolved(&svc, "g", "self"),
            Resolution::NoDial
        ));
        assert_eq!(*shared.lock().unwrap(), ["192.168.1.5:5432"]);
        targets.removed(&svc.get_fullname().to_ascii_uppercase());
        assert!(shared.lock().unwrap().is_empty());
    }

    #[test]
    fn ignores_ineligible_peers_and_retires_their_existing_dialers() {
        let mut targets = Targets::default();
        let valid = service("office", &[("device", "laptop"), ("group", "g")]);
        for txt in [
            vec![("device", "laptop"), ("group", "other")],
            vec![("device", "self"), ("group", "g")],
            vec![("device", "laptop")],
            vec![("group", "g")],
            vec![("device", ""), ("group", "g")],
            vec![("device", "laptop\nfake log line"), ("group", "g")],
        ] {
            let Resolution::Dial(_, shared) = targets.resolved(&valid, "g", "self") else {
                panic!("expected a new dialer")
            };
            assert!(matches!(
                targets.resolved(&service("office", &txt), "g", "self"),
                Resolution::NoDial
            ));
            assert!(shared.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn limits_addresses_and_retires_targets_without_a_local_endpoint() {
        let mut targets = Targets::default();
        let mut svc = service("office", &[("device", "laptop"), ("group", "g")]);
        svc.addresses = (1..=32)
            .map(|n| IpAddr::from([10, 0, 0, n]).into())
            .collect();
        let Resolution::Dial(_, shared) = targets.resolved(&svc, "g", "self") else {
            panic!("expected a new dialer")
        };
        assert_eq!(shared.lock().unwrap().len(), MAX_ADDRESSES_PER_TARGET);
        svc.addresses = [IpAddr::from([8, 8, 8, 8]).into()].into();
        assert!(matches!(
            targets.resolved(&svc, "g", "self"),
            Resolution::NoDial
        ));
        assert!(shared.lock().unwrap().is_empty());
    }

    #[test]
    fn counts_active_and_retiring_dialers_against_the_cap() {
        let mut targets = Targets::default();
        let make_service = |i: usize| {
            let id = format!("peer{i}");
            service(&id, &[("device", &id), ("group", "g")])
        };
        let mut dialers = Vec::new();
        for i in 0..MAX_TARGETS {
            let Resolution::Dial(_, shared) = targets.resolved(&make_service(i), "g", "self")
            else {
                panic!("expected a new dialer")
            };
            dialers.push(shared);
        }
        let next = make_service(MAX_TARGETS);
        assert!(matches!(
            targets.resolved(&next, "g", "self"),
            Resolution::AtCapacity
        ));
        let mut last = make_service(MAX_TARGETS - 1);
        last.port = 42;
        assert!(matches!(
            targets.resolved(&last, "g", "self"),
            Resolution::NoDial
        ));
        let retiring = dialers.pop().unwrap();
        assert_eq!(*retiring.lock().unwrap(), ["192.168.1.5:42"]);
        targets.removed(last.get_fullname());
        assert!(retiring.lock().unwrap().is_empty());
        assert!(matches!(
            targets.resolved(&next, "g", "self"),
            Resolution::AtCapacity
        ));
        drop(retiring);
        assert!(matches!(
            targets.resolved(&next, "g", "self"),
            Resolution::Dial(_, _)
        ));
    }

    #[test]
    fn prefers_ipv4_endpoints_ahead_of_ipv6() {
        let mut targets = Targets::default();
        let mut svc = service("office", &[("device", "laptop"), ("group", "g")]);
        svc.addresses = [
            IpAddr::from([0xfd00, 0, 0, 0, 0, 0, 0, 1]).into(),
            IpAddr::from([127, 0, 0, 1]).into(),
            IpAddr::from([192, 168, 50, 44]).into(),
            IpAddr::from([100, 64, 0, 5]).into(),
        ]
        .into();
        let Resolution::Dial(_, shared) = targets.resolved(&svc, "g", "self") else {
            panic!("expected a new dialer")
        };
        let list = shared.lock().unwrap().clone();
        assert_eq!(
            list,
            vec![
                "192.168.50.44:4321",
                "100.64.0.5:4321",
                "127.0.0.1:4321",
                "[fd00::1]:4321",
            ]
        );
    }
}
