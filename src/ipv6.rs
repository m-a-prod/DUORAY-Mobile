//! IPv6 mode (Off / Auto / On) and fast reachability detection, inspired by MaterialXray.
//!
//! In `Auto` mode, IPv6 is enabled for the TUN only when:
//! 1. The active physical network has a global IPv6 address and default route (instant check
//!    reported by Android's `ConnectivityManager.getLinkProperties`).
//! 2. A fast direct IPv6 TCP probe to well-known public endpoints succeeds (cached per network
//!    for 10 minutes so broken carrier IPv6 does not cause connection stalls).

use std::collections::HashMap;
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ipv6Mode {
    Off,
    #[default]
    Auto,
    On,
}

impl Ipv6Mode {
    pub fn code(self) -> i32 {
        match self {
            Self::Off => 0,
            Self::Auto => 1,
            Self::On => 2,
        }
    }

    pub fn from_code(code: i32) -> Self {
        match code {
            0 => Self::Off,
            2 => Self::On,
            _ => Self::Auto,
        }
    }
}

const VERDICT_TTL: Duration = Duration::from_secs(10 * 60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

static MODE: AtomicU8 = AtomicU8::new(1); // Auto
static NETWORK_HAS_V6: AtomicBool = AtomicBool::new(false);
static EFFECTIVE: AtomicBool = AtomicBool::new(false);

struct Cache {
    net_key: String,
    verdicts: HashMap<String, (bool, Instant)>,
    probing: Option<String>,
}

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(|| {
    Mutex::new(Cache { net_key: String::new(), verdicts: HashMap::new(), probing: None })
});

pub fn mode() -> Ipv6Mode {
    Ipv6Mode::from_code(MODE.load(Ordering::Relaxed) as i32)
}

/// Whether the VPN TUN should currently include IPv6 addresses and routes.
pub fn effective_enabled() -> bool {
    match mode() {
        Ipv6Mode::Off => false,
        Ipv6Mode::On => true,
        Ipv6Mode::Auto => NETWORK_HAS_V6.load(Ordering::Relaxed) && EFFECTIVE.load(Ordering::Relaxed),
    }
}

/// Applies the user's IPv6 mode; returns whether `effective_enabled()` changed.
pub fn set_mode(new_mode: Ipv6Mode) -> bool {
    let before = effective_enabled();
    MODE.store(new_mode.code() as u8, Ordering::Relaxed);
    if new_mode == Ipv6Mode::Auto && NETWORK_HAS_V6.load(Ordering::Relaxed) {
        let (key, cached) = {
            let c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
            let key = c.net_key.clone();
            let cached = c.verdicts.get(&key).filter(|(_, at)| at.elapsed() < VERDICT_TTL).map(|(ok, _)| *ok);
            (key, cached)
        };
        if let Some(ok) = cached {
            EFFECTIVE.store(ok, Ordering::Relaxed);
        } else {
            EFFECTIVE.store(false, Ordering::Relaxed);
            if !key.is_empty() {
                maybe_probe(key);
            }
        }
    }
    effective_enabled() != before
}

/// Called when Android reports the active network's global IPv6 availability.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn set_network(has_global_ipv6: bool, net_key: String) {
    let before = effective_enabled();
    NETWORK_HAS_V6.store(has_global_ipv6, Ordering::Relaxed);
    let cached = {
        let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        c.net_key = net_key.clone();
        c.verdicts.retain(|_, (_, at)| at.elapsed() < VERDICT_TTL);
        c.verdicts.get(&net_key).map(|(ok, _)| *ok)
    };
    if !has_global_ipv6 {
        EFFECTIVE.store(false, Ordering::Relaxed);
    } else if let Some(ok) = cached {
        EFFECTIVE.store(ok, Ordering::Relaxed);
    } else if mode() == Ipv6Mode::Auto {
        // Stay conservative (IPv4) until the fast probe confirms IPv6 works.
        EFFECTIVE.store(false, Ordering::Relaxed);
        maybe_probe(net_key);
    }
    if effective_enabled() != before {
        crate::service::rebuild_tun();
    }
}

fn maybe_probe(net_key: String) {
    {
        let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if c.verdicts.get(&net_key).is_some_and(|(_, at)| at.elapsed() < VERDICT_TTL) {
            return;
        }
        if c.probing.as_deref() == Some(net_key.as_str()) {
            return;
        }
        c.probing = Some(net_key.clone());
    }
    std::thread::Builder::new()
        .name("ipv6-probe".into())
        .spawn(move || {
            let ok = probe_direct_ipv6();
            let before = effective_enabled();
            let current_matches = {
                let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
                c.verdicts.insert(net_key.clone(), (ok, Instant::now()));
                if c.probing.as_deref() == Some(net_key.as_str()) {
                    c.probing = None;
                }
                c.net_key == net_key
            };
            if current_matches {
                EFFECTIVE.store(ok, Ordering::Relaxed);
                log::info!("ipv6 probe ({net_key}): {}", if ok { "ok" } else { "unavailable" });
                if effective_enabled() != before {
                    crate::service::rebuild_tun();
                }
            }
        })
        .ok();
}

/// Fast direct IPv6 TCP reachability check outside the VPN (app is excluded from VPN).
fn probe_direct_ipv6() -> bool {
    const TARGETS: [&str; 3] = [
        "[2606:4700:4700::1111]:443",
        "[2001:4860:4860::8888]:443",
        "[2a02:6b8::feed:0ff]:443",
    ];
    let handles: Vec<_> = TARGETS
        .into_iter()
        .filter_map(|t| t.parse::<SocketAddr>().ok())
        .map(|addr| std::thread::spawn(move || TcpStream::connect_timeout(&addr, PROBE_TIMEOUT).is_ok()))
        .collect();
    handles.into_iter().any(|h| h.join().unwrap_or(false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_codes_round_trip() {
        for m in [Ipv6Mode::Off, Ipv6Mode::Auto, Ipv6Mode::On] {
            assert_eq!(Ipv6Mode::from_code(m.code()), m);
        }
    }

    #[test]
    fn off_on_and_cached_auto_override_network() {
        NETWORK_HAS_V6.store(false, Ordering::Relaxed);
        EFFECTIVE.store(false, Ordering::Relaxed);
        set_mode(Ipv6Mode::Off);
        assert!(!effective_enabled());
        set_mode(Ipv6Mode::On);
        assert!(effective_enabled());
        set_mode(Ipv6Mode::Auto);
        assert!(!effective_enabled());

        {
            let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
            cache.net_key = "cached-net".into();
            cache.verdicts.insert("cached-net".into(), (true, Instant::now()));
            cache.probing = None;
        }
        NETWORK_HAS_V6.store(true, Ordering::Relaxed);
        set_mode(Ipv6Mode::Off);
        assert!(set_mode(Ipv6Mode::Auto));
        assert!(effective_enabled());
        CACHE.lock().unwrap_or_else(|e| e.into_inner()).verdicts.clear();
    }
}
