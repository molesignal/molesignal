// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Whether a request comes from the server itself: a loopback connection that no proxy forwarded,
//! addressed to the machine by a loopback name. For what only someone signed in to the server may
//! do, such as setting an administrator's password without the old one.
//!
//! The connection's own address decides, never a header. A reverse proxy on the same machine also
//! connects from loopback, so a request carrying any forwarding header is refused. The `Host` and
//! `Origin` checks keep a web page that rebinds its own name to 127.0.0.1 out.

use std::{
    convert::Infallible,
    net::{IpAddr, SocketAddr},
};

use axum::{
    extract::{ConnectInfo, FromRequestParts},
    http::{
        HeaderMap,
        header::{FORWARDED, HOST, ORIGIN},
        request::Parts,
    },
};

use super::client_ip::ClientIpResolverHandle;

/// Headers a proxy adds for the client it forwards.
const FORWARDING_HEADERS: &[&str] = &[
    "x-forwarded-for",
    "x-forwarded-host",
    "x-real-ip",
    "x-client-ip",
    "x-cluster-client-ip",
    "true-client-ip",
    "cf-connecting-ip",
    "fastly-client-ip",
];

/// `true` when the request comes from the server itself.
pub(crate) struct ThisMachine(pub bool);

impl<S: Send + Sync> FromRequestParts<S> for ThisMachine {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(address)| *address);

        // A client address header configured for this instance is a forwarding header too.
        let resolved_elsewhere = parts
            .extensions
            .get::<ClientIpResolverHandle>()
            .and_then(|resolver| resolver.resolve(&parts.headers, peer))
            .is_some_and(|ip| !is_loopback(ip));

        Ok(Self(
            !resolved_elsewhere && is_from_this_machine(peer, &parts.headers),
        ))
    }
}

fn is_from_this_machine(peer: Option<SocketAddr>, headers: &HeaderMap) -> bool {
    let Some(peer) = peer else {
        return false;
    };

    if !is_loopback(peer.ip()) {
        return false;
    }

    if headers.contains_key(FORWARDED)
        || FORWARDING_HEADERS
            .iter()
            .any(|name| headers.contains_key(*name))
    {
        return false;
    }

    let host_is_local = headers
        .get(HOST)
        .is_none_or(|host| host.to_str().is_ok_and(is_loopback_authority));

    let origin_is_local = headers.get(ORIGIN).is_none_or(|origin| {
        origin
            .to_str()
            .ok()
            .and_then(|origin| origin.split_once("://"))
            .is_some_and(|(_, authority)| is_loopback_authority(authority))
    });

    host_is_local && origin_is_local
}

fn is_loopback(ip: IpAddr) -> bool {
    ip.to_canonical().is_loopback()
}

/// `localhost`, `127.0.0.1:5080`, `[::1]:5080` and the like.
fn is_loopback_authority(authority: &str) -> bool {
    let authority = authority.trim();

    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split_once(']').map_or(rest, |(host, _)| host)
    } else {
        authority
            .rsplit_once(':')
            .map_or(authority, |(host, _)| host)
    };

    host.eq_ignore_ascii_case("localhost") || host.parse::<IpAddr>().is_ok_and(is_loopback)
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();

        for (name, value) in pairs {
            headers.insert(*name, HeaderValue::from_static(value));
        }

        headers
    }

    fn peer(address: &str) -> Option<SocketAddr> {
        Some(address.parse().unwrap())
    }

    #[test]
    fn a_direct_loopback_request_is_from_this_machine() {
        for (address, host) in [
            ("127.0.0.1:50000", "127.0.0.1:5080"),
            ("127.0.0.1:50000", "localhost:5080"),
            ("[::1]:50000", "[::1]:5080"),
            ("[::ffff:127.0.0.1]:50000", "localhost"),
        ] {
            assert!(
                is_from_this_machine(peer(address), &headers(&[("host", host)])),
                "{address} {host}"
            );
        }

        assert!(is_from_this_machine(
            peer("127.0.0.1:50000"),
            &HeaderMap::new()
        ));
    }

    #[test]
    fn another_machine_is_refused() {
        assert!(!is_from_this_machine(None, &HeaderMap::new()));

        for address in ["10.0.0.5:50000", "192.168.1.2:50000", "[2001:db8::1]:50000"] {
            assert!(
                !is_from_this_machine(peer(address), &headers(&[("host", "localhost")])),
                "{address}"
            );
        }
    }

    #[test]
    fn a_proxied_request_is_refused_even_from_loopback() {
        for name in [
            "forwarded",
            "x-forwarded-for",
            "x-real-ip",
            "cf-connecting-ip",
        ] {
            assert!(
                !is_from_this_machine(peer("127.0.0.1:50000"), &headers(&[(name, "127.0.0.1")])),
                "{name}"
            );
        }
    }

    #[test]
    fn a_page_on_another_name_is_refused() {
        assert!(!is_from_this_machine(
            peer("127.0.0.1:50000"),
            &headers(&[("host", "attacker.example:5080")])
        ));
        assert!(!is_from_this_machine(
            peer("127.0.0.1:50000"),
            &headers(&[
                ("host", "localhost:5080"),
                ("origin", "https://attacker.example")
            ])
        ));
        assert!(is_from_this_machine(
            peer("127.0.0.1:50000"),
            &headers(&[
                ("host", "localhost:5080"),
                ("origin", "http://localhost:5173")
            ])
        ));
    }
}
