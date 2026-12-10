//! Name resolution that marks its failures, so a DNS failure can be told apart
//! from other connection failures in a transport error's source chain.

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::{error::Error, fmt, io, net::SocketAddr, sync::Arc};

/// The marker a failed lookup carries through reqwest and hyper.
#[derive(Debug)]
pub(crate) struct DnsFailure(Box<dyn Error + Send + Sync>);

impl fmt::Display for DnsFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DNS lookup failed")
    }
}

impl Error for DnsFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.0.as_ref())
    }
}

/// Wraps another resolver and turns each of its failures into a [`DnsFailure`].
pub(crate) struct ClassifyingResolver {
    inner: Arc<dyn Resolve>,
}

impl ClassifyingResolver {
    pub(crate) fn system() -> Arc<Self> {
        Self::wrapping(Arc::new(SystemResolver))
    }

    pub(crate) fn wrapping(inner: Arc<dyn Resolve>) -> Arc<Self> {
        Arc::new(Self { inner })
    }
}

impl Resolve for ClassifyingResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let lookup = self.inner.resolve(name);
        Box::pin(async move {
            lookup
                .await
                .map_err(|source| Box::new(DnsFailure(source)) as Box<dyn Error + Send + Sync>)
        })
    }
}

/// The operating system's resolver (`getaddrinfo` on a blocking thread), as
/// reqwest uses by default.
struct SystemResolver;

impl Resolve for SystemResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addresses: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            if addresses.is_empty() {
                return Err(io::Error::new(io::ErrorKind::NotFound, "no addresses").into());
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

/// True when `error` or anything it wraps satisfies `test`. Unlike
/// [`Error::source`] alone, the walk also enters the error an [`io::Error`]
/// wraps, which `io::Error::source` skips; TLS failures arrive that way.
pub(crate) fn chain_contains(
    error: &(dyn Error + 'static),
    test: &dyn Fn(&(dyn Error + 'static)) -> bool,
) -> bool {
    let mut pending: Vec<&(dyn Error + 'static)> = vec![error];
    let mut visited = 0;
    while let Some(current) = pending.pop() {
        visited += 1;
        if visited > 64 {
            return false;
        }
        if test(current) {
            return true;
        }
        if let Some(io) = current.downcast_ref::<io::Error>()
            && let Some(inner) = io.get_ref()
        {
            pending.push(inner);
        }
        if let Some(source) = current.source() {
            pending.push(source);
        }
    }
    false
}

#[cfg(test)]
pub(crate) mod scripted {
    //! A resolver for tests, so a DNS failure never depends on the machine's network.

    use super::*;
    use std::{
        collections::VecDeque,
        net::{IpAddr, Ipv4Addr},
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    /// Answers each lookup from a script, then with loopback once the script is used up.
    #[derive(Default)]
    pub(crate) struct ScriptedResolver {
        script: Mutex<VecDeque<bool>>,
        calls: AtomicUsize,
        always_fail: bool,
    }

    impl ScriptedResolver {
        /// `true` resolves to 127.0.0.1, `false` fails.
        pub(crate) fn new(script: impl IntoIterator<Item = bool>) -> Arc<Self> {
            Arc::new(Self {
                script: Mutex::new(script.into_iter().collect()),
                ..Self::default()
            })
        }

        pub(crate) fn failing() -> Arc<Self> {
            Arc::new(Self {
                always_fail: true,
                ..Self::default()
            })
        }

        pub(crate) fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl Resolve for ScriptedResolver {
        fn resolve(&self, _name: Name) -> Resolving {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let resolves = !self.always_fail
                && self
                    .script
                    .lock()
                    .expect("resolver script")
                    .pop_front()
                    .unwrap_or(true);
            Box::pin(async move {
                if resolves {
                    let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
                    Ok(Box::new(std::iter::once(address)) as Addrs)
                } else {
                    Err(io::Error::new(io::ErrorKind::NotFound, "scripted lookup failure").into())
                }
            })
        }
    }
}
