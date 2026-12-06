//! Finds other devices in the group on the local network with mDNS.
use crate::hub::Hub;
use crate::protocol::{GroupKey, group_tag};
use anyhow::{Context, Result};
use mdns_sd::{ResolvedService, ScopedIp, ServiceDaemon, ServiceEvent, ServiceInfo};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, SocketAddrV6};
use std::sync::{Arc, Mutex, Weak};
use std::thread;

const SERVICE_TYPE: &str = "_copyblip._tcp.local.";

const MAX_TARGETS: usize = 64;
const MAX_ADDRESSES_PER_TARGET: usize = 16;

type Addresses = Arc<Mutex<Vec<String>>>;

fn local_endpoint(ip: IpAddr, port: u16, scope: u32) -> Option<SocketAddr> {
    if port == 0 {
        return None;
    }
    match ip {
        IpAddr::V4(ip) if ip.is_private() || ip.is_link_local() || ip.is_loopback() => {
            Some(SocketAddr::from((ip, port)))
        }
        IpAddr::V6(ip) if ip.is_unique_local() => Some(SocketAddr::from((ip, port))),
        IpAddr::V6(ip) if ip.is_unicast_link_local() && scope != 0 => {
            Some(SocketAddrV6::new(ip, port, 0, scope).into())
        }
        _ => None,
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
    Dial(Addresses),
    AtCapacity,
    NoDial,
}

impl Targets {
    fn resolved(&mut self, service: &ResolvedService, group: &str, device: &str) -> Resolution {
        let fullname = service.get_fullname().to_ascii_lowercase();
        let peer = service.get_property_val_str("device");
        if service.get_property_val_str("group") != Some(group)
            || !peer.is_some_and(|id| !id.is_empty() && id != device)
        {
            self.removed(&fullname);
            return Resolution::NoDial;
        }

        let addresses: Vec<_> = service
            .get_addresses()
            .iter()
            .filter_map(|ip| {
                let scope = match ip {
                    ScopedIp::V6(v6) => v6.scope_id().index,
                    _ => 0,
                };
                local_endpoint(ip.to_ip_addr(), service.get_port(), scope)
            })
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
        Resolution::Dial(shared)
    }

    fn removed(&mut self, fullname: &str) {
        if let Some(shared) = self.by_fullname.remove(&fullname.to_ascii_lowercase()) {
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

pub fn start(hub: Arc<Hub>, key: &GroupKey, device: &str, port: u16) -> Result<()> {
    let daemon = ServiceDaemon::new().context("starting mDNS")?;
    let tag = group_tag(key);
    let properties = [("group", tag.as_str()), ("device", device)];
    let host = format!("copyblip-{device}.local.");
    let info = ServiceInfo::new(SERVICE_TYPE, device, &host, "", port, &properties[..])?
        .enable_addr_auto();
    daemon.register(info)?;
    let events = daemon.browse(SERVICE_TYPE)?;
    let device = device.to_owned();

    thread::spawn(move || {
        // Keeps the daemon's handle alive for as long as we browse.
        let _daemon = daemon;
        let mut targets = Targets::default();
        let mut reported_capacity = false;
        while let Ok(event) = events.recv() {
            match event {
                ServiceEvent::ServiceResolved(service) => {
                    match targets.resolved(&service, &tag, &device) {
                        Resolution::Dial(shared) => hub.dial(shared),
                        Resolution::AtCapacity if !reported_capacity => {
                            eprintln!("mDNS discovery reached its limit of {MAX_TARGETS} dialers");
                            reported_capacity = true;
                        }
                        _ => {}
                    }
                }
                ServiceEvent::ServiceRemoved(_, fullname) => targets.removed(&fullname),
                _ => {}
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
        let Resolution::Dial(shared) = targets.resolved(&svc, "g", "self") else {
            panic!("expected a new dialer")
        };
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
        ] {
            let Resolution::Dial(shared) = targets.resolved(&valid, "g", "self") else {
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
        let Resolution::Dial(shared) = targets.resolved(&svc, "g", "self") else {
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
            let Resolution::Dial(shared) = targets.resolved(&make_service(i), "g", "self") else {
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
            Resolution::Dial(_)
        ));
    }
}
