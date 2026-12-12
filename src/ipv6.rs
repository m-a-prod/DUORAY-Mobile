//! IPv6 inside the tunnel: Off (the default), Auto or On.
//!
//! Off: the TUN has no IPv6 address or route, so Android blocks IPv6 for the
//! apps in the VPN and they use IPv4 at once (as before 0.1.15, and as Happ
//! does). Auto: IPv6 goes into the TUN when the physical network has a
//! global IPv6 address and default route and a direct IPv6 connection works
//! (checked once per network, remembered for 10 minutes), as in MaterialXray.
//!
//! The answer is taken when a TUN opens ([`for_new_tun`]). The TUN is opened
//! again for IPv6 only when a network that really is new settles with
//! another answer, and not more than once a minute: 0.1.15 rebuilt it at
//! every blink of the VPN's own network, which rebuilt it again, several
//! times a second (DR-TVT3DY). A network that goes away changes nothing:
//! the next one brings its own answer.

use std::collections::HashMap;
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ipv6Mode {
    /// IPv4 only: what 0.1.14 did. IPv6 through a server without IPv6 broke
    /// sites for the apps that prefer it.
    #[default]
    Off,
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
            1 => Self::Auto,
            2 => Self::On,
            _ => Self::Off,
        }
    }
}

const VERDICT_TTL: Duration = Duration::from_secs(10 * 60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

static MODE: AtomicU8 = AtomicU8::new(0); // Off
static NETWORK_HAS_V6: AtomicBool = AtomicBool::new(false);
static EFFECTIVE: AtomicBool = AtomicBool::new(false);

/// What the open TUN was built with: 0 none, 1 IPv4 only, 2 with IPv6.
static TUN: AtomicU8 = AtomicU8::new(0);

#[derive(Default)]
struct Cache {
    net_key: String,
    verdicts: HashMap<String, (bool, Instant)>,
    probe_id: u64,
    probing: Option<u64>,
}

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(|| Mutex::new(Cache::default()));

impl Cache {
    fn select(&mut self, key: String) {
        if self.net_key != key {
            self.probing = None;
            self.net_key = key;
        }
    }

    fn begin_probe(&mut self) -> u64 {
        self.probe_id = self.probe_id.wrapping_add(1);
        self.probing = Some(self.probe_id);
        self.probe_id
    }

    fn finish_probe(&mut self, id: u64, ok: bool) -> bool {
        if self.probing != Some(id) {
            return false;
        }
        self.probing = None;
        self.verdicts.insert(self.net_key.clone(), (ok, Instant::now()));
        true
    }
}

pub fn mode() -> Ipv6Mode {
    Ipv6Mode::from_code(MODE.load(Ordering::Relaxed) as i32)
}

/// Whether a TUN opened now should include IPv6 addresses and routes.
pub fn effective_enabled() -> bool {
    match mode() {
        Ipv6Mode::Off => false,
        Ipv6Mode::On => true,
        Ipv6Mode::Auto => NETWORK_HAS_V6.load(Ordering::Relaxed) && EFFECTIVE.load(Ordering::Relaxed),
    }
}

/// Asked by the platform while it opens a TUN: the answer is remembered as
/// what that TUN has.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn for_new_tun() -> bool {
    let on = effective_enabled();
    TUN.store(if on { 2 } else { 1 }, Ordering::Relaxed);
    on
}

/// The TUN closed: nothing to compare with until the next one opens.
pub fn tun_closed() {
    TUN.store(0, Ordering::Relaxed);
}

/// Whether the open TUN has IPv6 where it should not, or lacks it where it should.
pub fn tun_mismatch() -> bool {
    match TUN.load(Ordering::Relaxed) {
        0 => false,
        built => (built == 2) != effective_enabled(),
    }
}

/// Applies the user's IPv6 mode; returns whether the open TUN should be
/// opened again for it.
pub fn set_mode(new_mode: Ipv6Mode) -> bool {
    MODE.store(new_mode.code() as u8, Ordering::Relaxed);
    if new_mode == Ipv6Mode::Auto {
        let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if NETWORK_HAS_V6.load(Ordering::Relaxed) && !c.net_key.is_empty() {
            refresh(&mut c);
        }
    }
    tun_mismatch()
}

/// Invalidate outstanding probes even if Android reuses the handle on return.
/// Keep the open tunnel's IPv6 configuration while offline.
pub fn offline() {
    CACHE.lock().unwrap_or_else(|e| e.into_inner()).select(String::new());
}

pub fn set_network(has_global_ipv6: bool, net_key: String) {
    let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    c.select(if has_global_ipv6 { net_key } else { String::new() });
    NETWORK_HAS_V6.store(has_global_ipv6, Ordering::Relaxed);
    if has_global_ipv6 && !c.net_key.is_empty() {
        refresh(&mut c);
    } else {
        EFFECTIVE.store(false, Ordering::Relaxed);
    }
}

// Selection, probe completion and publication share the same lock. A late
// result must never overwrite the verdict of a newer physical network.
fn refresh(c: &mut Cache) {
    c.verdicts.retain(|_, (_, at)| at.elapsed() < VERDICT_TTL);
    if let Some(&(ok, _)) = c.verdicts.get(&c.net_key) {
        EFFECTIVE.store(ok, Ordering::Relaxed);
        return;
    }
    EFFECTIVE.store(false, Ordering::Relaxed);
    if mode() != Ipv6Mode::Auto || c.probing.is_some() {
        return;
    }
    let id = c.begin_probe();
    let spawned = std::thread::Builder::new()
        .name("ipv6-probe".into())
        .spawn(move || {
            let ok = probe_direct_ipv6();
            {
                let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
                if !c.finish_probe(id, ok) {
                    return;
                }
                EFFECTIVE.store(ok, Ordering::Relaxed);
            }
            log::info!("ipv6 probe: {}", if ok { "ok" } else { "unavailable" });
            if tun_mismatch() {
                crate::service::follow_ipv6();
            }
        });
    if spawned.is_err() {
        c.probing = None;
    }
}

/// Fast direct IPv6 TCP reachability check outside the VPN (the app is excluded from it).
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
        assert_eq!(Ipv6Mode::default(), Ipv6Mode::Off);
    }

    #[test]
    fn late_probes_cannot_change_the_network_after_reconnect() {
        let mut c = Cache::default();
        c.select("mobile".into());
        let mut late = Vec::new();
        for _ in 0..95 {
            let id = c.begin_probe();
            c.select(String::new());
            assert!(!c.finish_probe(id, false));
            late.push(id);
            c.select("mobile".into());
        }
        let current = c.begin_probe();
        for id in late {
            assert!(!c.finish_probe(id, false));
        }
        assert!(c.verdicts.is_empty());
        assert!(c.finish_probe(current, true));
        assert!(c.verdicts["mobile"].0);
    }

    // One test for the shared statics: tests run in parallel.
    #[test]
    fn the_tun_follows_the_mode_and_a_lost_network_changes_nothing() {
        NETWORK_HAS_V6.store(false, Ordering::Relaxed);
        EFFECTIVE.store(false, Ordering::Relaxed);
        tun_closed();
        set_mode(Ipv6Mode::Off);
        assert!(!effective_enabled());
        set_mode(Ipv6Mode::On);
        assert!(effective_enabled());
        set_mode(Ipv6Mode::Auto);
        assert!(!effective_enabled());

        // A remembered answer for this network.
        {
            let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
            cache.net_key = "cached-net".into();
            cache.verdicts.insert("cached-net".into(), (true, Instant::now()));
            cache.probing = None;
        }
        NETWORK_HAS_V6.store(true, Ordering::Relaxed);
        set_mode(Ipv6Mode::Off);
        // No TUN open: nothing to rebuild.
        assert!(!set_mode(Ipv6Mode::Auto));
        assert!(effective_enabled());

        // A TUN opened with IPv6 matches; switching IPv6 off asks for a new one.
        assert!(for_new_tun());
        assert!(!tun_mismatch());
        assert!(set_mode(Ipv6Mode::Off));
        assert!(!set_mode(Ipv6Mode::Auto));

        // The same network reported again (the VPN coming up, a prefix
        // checked before) keeps the TUN as it is.
        set_network(true, "cached-net".into());
        assert!(!tun_mismatch());

        // A network without IPv6: the open TUN no longer fits.
        set_network(false, "other-net".into());
        assert!(tun_mismatch());
        tun_closed();
        assert!(!tun_mismatch());
        CACHE.lock().unwrap_or_else(|e| e.into_inner()).verdicts.clear();
        set_mode(Ipv6Mode::Off);
    }
}
