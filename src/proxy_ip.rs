use std::{
    env,
    net::{IpAddr, SocketAddr},
};

use axum::http::HeaderMap;
use ipnet::IpNet;

use crate::transport::TransportConnectInfo;

const DEFAULT_TRUSTED_PROXY_CIDRS: &str = "127.0.0.1/32,::1/128,172.16.0.0/12";

pub fn trusted_source_networks() -> Vec<IpNet> {
    let mut networks = vec![
        IpNet::from(IpAddr::from([127, 0, 0, 1])),
        IpNet::from(IpAddr::from(std::net::Ipv6Addr::LOCALHOST)),
    ];
    let configured = env::var("TEAMVIEWER_TRUSTED_SOURCE_CIDRS").unwrap_or_default();
    if configured.trim().is_empty() {
        let docker = std::path::Path::new("/.dockerenv").exists();
        if let Ok(routes) = std::fs::read_to_string("/proc/net/route") {
            networks.extend(
                routes
                    .lines()
                    .filter_map(|line| docker_network(line, docker)),
            );
        }
    } else {
        for entry in configured.split(',').map(str::trim) {
            match entry
                .parse::<IpNet>()
                .or_else(|_| entry.parse::<IpAddr>().map(IpNet::from))
            {
                Ok(net) => networks.push(net),
                Err(_) => tracing::warn!(entry, "ignoring invalid trusted source IP/CIDR"),
            }
        }
    }
    networks
}

// Only directly connected private Docker bridges, never the entire RFC1918 space.
fn docker_network(line: &str, docker: bool) -> Option<IpNet> {
    let mut fields = line.split_whitespace();
    let iface = fields.next()?;
    if !(iface == "docker0" || iface.starts_with("br-") || docker && iface.starts_with("eth")) {
        return None;
    }
    let ipv4 = |hex: &str| {
        Some(std::net::Ipv4Addr::from(
            u32::from_str_radix(hex, 16).ok()?.to_ne_bytes(),
        ))
    };
    let addr = ipv4(fields.next()?)?;
    if !addr.is_private() || fields.next()? != "00000000" {
        return None;
    }
    let mask = ipv4(fields.nth(4)?)?;
    let net = ipnet::Ipv4Net::with_netmask(addr, mask).ok()?;
    (net.prefix_len() >= 8).then_some(net.into())
}

pub fn trusted_source_peer(networks: &[IpNet], remote: IpAddr, headers: &HeaderMap) -> bool {
    // Forwarding headers are for audit only, not evidence of source privileges.
    ![
        "forwarded",
        "x-forwarded-for",
        "x-real-ip",
        "cf-connecting-ip",
        "x-forwarded-proto",
    ]
    .iter()
    .any(|key| headers.contains_key(*key))
        && networks
            .iter()
            .any(|net| net.contains(&remote.to_canonical()))
}

pub fn effective_remote_addr(headers: &HeaderMap, transport: &TransportConnectInfo) -> String {
    let direct_ip = transport.remote_addr.ip();
    effective_remote_ip(headers, direct_ip, trusted_proxy(direct_ip)).to_string()
}

pub fn request_is_secure(headers: &HeaderMap, transport: &TransportConnectInfo) -> bool {
    trusted_proxy(transport.remote_addr.ip())
        && headers
            .get("x-forwarded-proto")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(',').next())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("https"))
}

fn trusted_proxy(remote: IpAddr) -> bool {
    if !env_bool("TEAMVIEWER_TRUST_PROXY_HEADERS") {
        return false;
    }
    env::var("TEAMVIEWER_TRUSTED_PROXY_CIDRS")
        .unwrap_or_else(|_| DEFAULT_TRUSTED_PROXY_CIDRS.to_owned())
        .split(',')
        .filter_map(|value| value.trim().parse::<IpNet>().ok())
        .any(|network| network.contains(&remote))
}

fn env_bool(name: &str) -> bool {
    env::var(name).ok().is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn effective_remote_ip(headers: &HeaderMap, direct_ip: IpAddr, trust_headers: bool) -> IpAddr {
    if !trust_headers {
        return direct_ip;
    }

    ["cf-connecting-ip", "x-real-ip", "x-forwarded-for"]
        .into_iter()
        .find_map(|name| first_header_ip(headers, name))
        .unwrap_or(direct_ip)
}

fn first_header_ip(headers: &HeaderMap, name: &str) -> Option<IpAddr> {
    headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .find_map(parse_ip)
}

fn parse_ip(value: &str) -> Option<IpAddr> {
    let value = value.trim().trim_matches('"');
    if value.is_empty() {
        return None;
    }
    value
        .parse::<IpAddr>()
        .ok()
        .or_else(|| value.parse::<SocketAddr>().ok().map(|address| address.ip()))
        .or_else(|| {
            value
                .strip_prefix('[')
                .and_then(|value| value.strip_suffix(']'))
                .and_then(|value| value.parse::<IpAddr>().ok())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn only_direct_source_peers_on_trusted_networks_qualify() {
        let route = "eth0 000013AC 00000000 0001 0 0 0 0000FFFF";
        assert_eq!(docker_network(route, false), None);
        let net = docker_network(route, true).unwrap();
        assert_eq!(net.to_string(), "172.19.0.0/16");
        let mut headers = HeaderMap::new();
        let local = "::ffff:172.19.0.5".parse().unwrap();
        assert!(trusted_source_peer(&[net], local, &headers));
        assert!(!trusted_source_peer(
            &[net],
            "172.20.0.5".parse().unwrap(),
            &headers
        ));
        headers.insert("x-real-ip", HeaderValue::from_static("127.0.0.1"));
        assert!(!trusted_source_peer(&[net], local, &headers));
    }

    #[test]
    fn untrusted_peer_ignores_forwarded_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("cf-connecting-ip", HeaderValue::from_static("203.0.113.10"));

        assert_eq!(
            effective_remote_ip(&headers, "192.0.2.20".parse().unwrap(), false),
            "192.0.2.20".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn trusted_peer_uses_supported_header_priority() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("203.0.113.30, 172.20.0.1"),
        );
        headers.insert("x-real-ip", HeaderValue::from_static("203.0.113.20"));
        headers.insert("cf-connecting-ip", HeaderValue::from_static("203.0.113.10"));

        assert_eq!(
            effective_remote_ip(&headers, "172.20.0.1".parse().unwrap(), true),
            "203.0.113.10".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn invalid_headers_are_skipped_and_addresses_are_normalized() {
        let mut headers = HeaderMap::new();
        headers.insert("cf-connecting-ip", HeaderValue::from_static("unknown"));
        headers.insert("x-real-ip", HeaderValue::from_static("[2001:db8::5]"));
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("invalid, 198.51.100.12"),
        );

        assert_eq!(
            effective_remote_ip(&headers, "172.20.0.1".parse().unwrap(), true),
            "2001:db8::5".parse::<IpAddr>().unwrap()
        );

        headers.remove("x-real-ip");
        assert_eq!(
            effective_remote_ip(&headers, "172.20.0.1".parse().unwrap(), true),
            "198.51.100.12".parse::<IpAddr>().unwrap()
        );
    }
}
