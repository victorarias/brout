//! NO_PROXY as Go reads it.

use std::net::IpAddr;

use reqwest::Url;

use crate::server::split_host_port;

/// The hosts that are called without a proxy: this machine, and those NO_PROXY
/// names.
pub struct NoProxy {
    all: bool,
    entries: Vec<(Hosts, Option<String>)>,
}

/// The hosts of one entry. The entry can also name their port.
enum Hosts {
    Net(IpAddr, u8),
    Ip(IpAddr),
    /// The names that end in this text, which starts with a dot; and with true, the
    /// name after the dot.
    Domain(String, bool),
}

impl NoProxy {
    /// Reads a list such as "corp.test, .lan:8080, 10.0.0.0/8". Text that names no
    /// host is ignored.
    pub fn parse(list: &str) -> NoProxy {
        let list = list.to_lowercase();
        let entries: Vec<&str> = list.split(',').map(str::trim).filter(|entry| !entry.is_empty()).collect();
        NoProxy { all: entries.contains(&"*"), entries: entries.into_iter().filter_map(entry).collect() }
    }

    /// Whether a call to url goes to it directly.
    pub fn matches(&self, url: &Url) -> bool {
        let host = url.host_str().unwrap_or_default();
        let ip = address(host.trim_start_matches('[').trim_end_matches(']'));
        if host == "localhost" || ip.is_some_and(|ip| ip.is_loopback()) || self.all {
            return true;
        }
        let port = url.port_or_known_default().map(|port| port.to_string());
        self.entries.iter().any(|(hosts, only)| {
            let named = match (hosts, ip) {
                (Hosts::Net(net, bits), Some(ip)) => within(ip, *net, *bits),
                (Hosts::Ip(one), Some(ip)) => ip == *one,
                (Hosts::Domain(end, bare), None) => host.ends_with(end) || *bare && host == &end[1..],
                _ => false,
            };
            named && (only.is_none() || *only == port)
        })
    }
}

fn entry(text: &str) -> Option<(Hosts, Option<String>)> {
    if let Some((ip, bits)) = text.split_once('/')
        && let (Some(ip), Ok(bits)) = (address(ip), bits.parse::<u8>())
        && bits <= if ip.is_ipv4() { 32 } else { 128 }
    {
        return Some((Hosts::Net(ip, bits), None));
    }
    let (host, port) = match split_host_port(text) {
        Some((host, port)) => (host, Some(port.to_string()).filter(|port| !port.is_empty())),
        None => (text, None),
    };
    if let Some(ip) = address(host) {
        return Some((Hosts::Ip(ip), port));
    }
    let host = if host.starts_with("*.") { &host[1..] } else { host };
    match host.strip_prefix('.') {
        _ if host.is_empty() => None,
        Some(_) => Some((Hosts::Domain(host.into(), false), port)),
        None => Some((Hosts::Domain(format!(".{host}"), true), port)),
    }
}

/// An address, with an IPv4 address written as IPv6 read as IPv4.
fn address(text: &str) -> Option<IpAddr> {
    text.parse::<IpAddr>().ok().map(|ip| ip.to_canonical())
}

fn within(ip: IpAddr, net: IpAddr, bits: u8) -> bool {
    match (ip, net) {
        (IpAddr::V4(ip), IpAddr::V4(net)) => (ip.to_bits() ^ net.to_bits()).checked_shr(32 - u32::from(bits)).unwrap_or(0) == 0,
        (IpAddr::V6(ip), IpAddr::V6(net)) => (ip.to_bits() ^ net.to_bits()).checked_shr(128 - u32::from(bits)).unwrap_or(0) == 0,
        _ => false,
    }
}
