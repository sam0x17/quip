//! The test egress guard.
//!
//! Tests must never reach the network. When the guard is on, either through
//! [`deny_non_loopback`] (the provider fakes call it) or with
//! `QUIP_TEST_DENY_EGRESS=1` in the environment, every destination the
//! external HTTP layer would contact must be a loopback address:
//!
//! - [`check_url`] and [`check_request`] refuse a non-loopback URL before a
//!   request is sent. They are the only check for IP-literal hosts, which
//!   never reach a resolver.
//! - [`guard`] gives a client builder a resolver that answers only
//!   `localhost` names, with loopback addresses and without a DNS query,
//!   turns off proxies, and refuses redirects to non-loopback URLs. Other
//!   redirects follow the client's own policy, so a client that follows
//!   none follows none under the guard either.
//!
//! With the guard off, all of these leave requests unchanged, and [`guard`]
//! only sets the client's redirect policy.

use reqwest::{
    ClientBuilder, Request, Url,
    dns::{Addrs, Name, Resolve, Resolving},
    redirect::Policy,
};
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

/// Setting this variable to `1` turns the guard on for the process.
pub const DENY_EGRESS_VARIABLE: &str = "QUIP_TEST_DENY_EGRESS";

static DENIED: AtomicBool = AtomicBool::new(false);

/// Turns the guard on for the rest of the process. It cannot be turned off.
pub fn deny_non_loopback() {
    DENIED.store(true, Ordering::SeqCst);
}

/// Whether non-loopback destinations are refused.
pub fn non_loopback_denied() -> bool {
    DENIED.load(Ordering::SeqCst)
        || std::env::var_os(DENY_EGRESS_VARIABLE).is_some_and(|value| value == "1")
}

/// A destination the guard refused. It names no host, so it can't carry a
/// value from the URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the test egress guard refused a non-loopback destination")]
pub struct EgressDenied;

/// Refuses `url` when the guard is on and its host is not a loopback IP
/// address or a `localhost` name.
pub fn check_url(url: &Url) -> Result<(), EgressDenied> {
    if !non_loopback_denied() || url.host_str().is_some_and(is_loopback_host) {
        Ok(())
    } else {
        Err(EgressDenied)
    }
}

/// [`check_url`] for a built request.
pub fn check_request(request: &Request) -> Result<(), EgressDenied> {
    check_url(request.url())
}

/// Sets the client's redirect policy, `redirects`, and adds the guard when
/// it is on. Call it after the builder's own proxy settings, which the guard
/// replaces: proxies are turned off, and a redirect to a non-loopback URL
/// fails before `redirects` is asked about it.
pub fn guard(builder: ClientBuilder, redirects: Policy) -> ClientBuilder {
    if !non_loopback_denied() {
        return builder.redirect(redirects);
    }
    builder
        .no_proxy()
        .dns_resolver(Arc::new(LoopbackResolver))
        .redirect(Policy::custom(move |attempt| {
            if check_url(attempt.url()).is_err() {
                attempt.error(EgressDenied)
            } else {
                redirects.redirect(attempt)
            }
        }))
}

fn is_loopback_host(host: &str) -> bool {
    let bare = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    match bare.parse::<IpAddr>() {
        Ok(address) => address.is_loopback(),
        Err(_) => is_localhost_name(bare),
    }
}

fn is_localhost_name(name: &str) -> bool {
    let name = name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase();
    name == "localhost" || name.ends_with(".localhost")
}

/// Answers `localhost` names with the loopback addresses and refuses every
/// other name without a lookup, so the guard never sends a DNS query.
struct LoopbackResolver;

impl Resolve for LoopbackResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let allowed = is_localhost_name(name.as_str());
        Box::pin(async move {
            if !allowed {
                return Err(Box::new(EgressDenied) as Box<dyn std::error::Error + Send + Sync>);
            }
            let addresses: Addrs = Box::new(
                [
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                    SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0),
                ]
                .into_iter(),
            );
            Ok(addresses)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_hosts_are_recognized() {
        for host in [
            "127.0.0.1",
            "127.3.4.5",
            "[::1]",
            "localhost",
            "LOCALHOST.",
            "api.localhost",
        ] {
            assert!(is_loopback_host(host), "{host}");
        }
        for host in [
            "api.anthropic.com",
            "10.0.0.1",
            "192.0.2.1",
            "[2001:db8::1]",
            "localhost.example.com",
            "0.0.0.0",
            "[::]",
        ] {
            assert!(!is_loopback_host(host), "{host}");
        }
    }
}
