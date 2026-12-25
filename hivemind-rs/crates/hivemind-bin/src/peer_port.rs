//! Ports of this Worker that the network's other machines connect to directly.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hivemind_client_runtime as client_runtime;

/// How often the overlay session is checked. A Worker can sign in, or sign in again, at any time.
const SESSION_CHECK: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// The first check has not finished, or the session does not forward the port yet.
    Unknown,
    /// There is no overlay session: peers use the Worker's own address and the local port.
    Direct,
    /// The overlay session forwards the overlay port to the local one.
    Overlay(IpAddr),
}

/// A local listener that peers reach at `overlay_port` while this Worker is on the overlay.
#[derive(Clone)]
pub struct PeerPort {
    overlay_port: u16,
    local_port: u16,
    reach: Arc<Mutex<Reach>>,
    worker_addr: Arc<Mutex<String>>,
}

impl PeerPort {
    /// Keeps `local_port` reachable on every overlay session this Worker opens from now on.
    pub fn open(overlay_port: u16, local_port: u16, worker_addr: Arc<Mutex<String>>) -> Self {
        let port = Self {
            overlay_port,
            local_port,
            reach: Arc::new(Mutex::new(Reach::Unknown)),
            worker_addr,
        };
        tokio::spawn(port.clone().follow_session());
        port
    }

    async fn follow_session(self) {
        let role = client_runtime::ClientRole::Worker;
        // Holding the session keeps its address from being reused, so pointer equality means the same session.
        let mut exposed = None;
        let mut warned = false;
        loop {
            match client_runtime::current_vpn_session(role).await {
                None => {
                    exposed = None;
                    self.set(Reach::Direct);
                }
                Some(session) => {
                    let known = exposed.as_ref().is_some_and(|known: &std::sync::Weak<_>| {
                        known
                            .upgrade()
                            .is_some_and(|known| Arc::ptr_eq(&known, &session))
                    });
                    let ip = session
                        .overlay_ip
                        .as_deref()
                        .and_then(|ip| ip.parse::<IpAddr>().ok());
                    if let (false, Some(ip)) = (known, ip) {
                        self.set(Reach::Unknown);
                        match client_runtime::expose_overlay_tcp_port(
                            role,
                            self.overlay_port,
                            self.local_port,
                        )
                        .await
                        {
                            Ok(()) => {
                                exposed = Some(Arc::downgrade(&session));
                                warned = false;
                                self.set(Reach::Overlay(ip));
                            }
                            Err(error) if !warned => {
                                warned = true;
                                tracing::warn!(%error, port = self.overlay_port, "a peer port is not reachable on the overlay yet");
                            }
                            Err(_) => {}
                        }
                    }
                }
            }
            tokio::time::sleep(SESSION_CHECK).await;
        }
    }

    fn set(&self, reach: Reach) {
        *self.reach.lock().unwrap_or_else(PoisonError::into_inner) = reach;
    }

    /// Where peers connect, or `None` while that is not known.
    pub fn address(&self) -> Option<SocketAddr> {
        let reach = *self.reach.lock().unwrap_or_else(PoisonError::into_inner);
        match reach {
            Reach::Unknown => None,
            Reach::Overlay(ip) => Some(SocketAddr::new(ip, self.overlay_port)),
            Reach::Direct => {
                let addr = self
                    .worker_addr
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                direct_address(&addr, self.local_port)
            }
        }
    }
}

/// `port` on the host of the Worker's advertised address, when that is an address peers can dial.
fn direct_address(worker_addr: &str, port: u16) -> Option<SocketAddr> {
    let host = worker_addr.parse::<SocketAddr>().ok()?.ip();
    (!host.is_unspecified()).then(|| SocketAddr::new(host, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(reach: Reach) -> PeerPort {
        PeerPort {
            overlay_port: 50055,
            local_port: 41000,
            reach: Arc::new(Mutex::new(reach)),
            worker_addr: Arc::new(Mutex::new("192.0.2.4:50053".to_owned())),
        }
    }

    #[test]
    fn peers_get_the_overlay_port_on_the_overlay_and_the_local_port_without_it() {
        let overlay = port(Reach::Overlay("100.64.0.7".parse().expect("address")));
        assert_eq!(
            overlay.address().map(|a| a.to_string()).as_deref(),
            Some("100.64.0.7:50055")
        );
        assert_eq!(
            port(Reach::Direct)
                .address()
                .map(|a| a.to_string())
                .as_deref(),
            Some("192.0.2.4:41000")
        );
        assert_eq!(port(Reach::Unknown).address(), None);
    }

    #[test]
    fn an_address_nobody_can_dial_is_not_offered() {
        for addr in ["", "0.0.0.0:50053", "worker.internal:50053"] {
            assert_eq!(direct_address(addr, 50055), None, "{addr}");
        }
    }
}
