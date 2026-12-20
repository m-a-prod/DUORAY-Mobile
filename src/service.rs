//! The connection, apart from the UI: Android keeps the VPN service (and
//! this process) when the window is closed, and the connection still has to
//! follow network changes with no window at all.
//!
//! Flow: [`connect`] writes xray's config, asks the platform for the VPN,
//! the platform opens the TUN and reports it with [`on_tun_up`], and xray
//! starts on that descriptor. Switching servers (by hand or because the
//! network changed) restarts xray on the same TUN.

use std::net::SocketAddr;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use duoray_core::balancer::{self, Balancer};
use duoray_core::device::Device;
use duoray_core::geo::GeoDir;
use duoray_core::routing::{self, GeoData};
use duoray_core::runtime;
use duoray_core::store::Store;
use serde_json::{Value, json};

use crate::netpolicy::{NetKind, NetworkEnv, NetworkPolicy};
use crate::platform::Platform;
use crate::servers;
use crate::settings::{AppRules, MobileSettings};
use crate::tunnel::{self, Xray};

/// What the platform hands over instead of a TUN in «Прокси»: the service
/// runs, xray only listens on its proxy ports.
pub const NO_TUN: RawFd = -2;

/// What the platform shell knows about the app and the device.
#[derive(Debug, Clone)]
pub struct Host {
    /// App-private storage.
    pub data: PathBuf,
    /// The xray executable.
    pub xray: PathBuf,
    /// geoip.dat / geosite.dat.
    pub assets: PathBuf,
    /// Stable per install (Android's ANDROID_ID); hashed before it is sent.
    pub device_id: String,
    pub os: &'static str,
    pub os_version: String,
    pub model: String,
}

impl Host {
    pub fn store(&self) -> PathBuf {
        self.data.join("store.json")
    }

    pub fn settings(&self) -> PathBuf {
        self.data.join("mobile.json")
    }

    pub fn xray_log(&self) -> PathBuf {
        self.run_dir().join("xray.log")
    }

    pub fn run_dir(&self) -> PathBuf {
        self.data.join("run")
    }

    /// Routing databases kept fresh in `<data>/geo` (as on the desktop).
    pub fn geo(&self) -> GeoDir {
        GeoDir::new(&self.data)
    }

    /// geoip/geosite for xray: the updated ones once they exist, else the
    /// ones shipped in the APK.
    pub fn geo_assets(&self) -> PathBuf {
        self.geo().assets().map_or_else(|| self.assets.clone(), Path::to_path_buf)
    }

    fn paths(&self) -> tunnel::Paths {
        let run = self.run_dir();
        tunnel::Paths {
            xray: self.xray.clone(),
            assets: self.geo_assets(),
            config: run.join("xray.json"),
            log: run.join("xray.log"),
            pid: run.join("xray.pid"),
        }
    }

    /// Who the app says it is to subscription panels (x-hwid & co.).
    pub fn device(&self) -> Device {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let half = |salt: &str| {
            let mut h = DefaultHasher::new();
            ("duoray-hwid", salt, &self.device_id).hash(&mut h);
            h.finish()
        };
        let (a, b) = (half("a"), half("b"));
        Device {
            hwid: format!(
                "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
                a >> 32,
                (a >> 16) & 0xffff,
                a & 0xffff,
                b >> 48,
                b & 0xffff_ffff_ffff
            ),
            os: self.os,
            os_version: Some(self.os_version.clone()).filter(|v| !v.is_empty()),
            model: Some(self.model.clone()).filter(|v| !v.is_empty()),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    Off,
    Connecting,
    On,
    Failed(String),
}

/// How the app itself reaches a running xray: its SOCKS inbound (the app is
/// outside its own VPN) and its API.
#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    /// MTU written to xray.json when preparing this connection.
    mtu: u16,
    pub socks: SocketAddr,
    pub user: String,
    pub pass: String,
    /// `xray api --server`: a socket file in the app's run directory.
    pub api: String,
    /// The balancer that carries the traffic, if the config has one.
    pub balancer: Option<Balancer>,
}

impl Link {
    /// For ureq: socks5h, so names resolve on the far side.
    pub fn proxy_url(&self) -> String {
        format!("socks5h://{}:{}@{}", self.user, self.pass, self.socks)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub status: Status,
    /// Key of the server in use (or being connected to).
    pub server: Option<String>,
    pub net: NetworkEnv,
    pub network_epoch: u64,
    /// Set while connected.
    pub link: Option<Link>,
    /// The TUN is open: with the kill switch, also after a failure.
    pub tun: bool,
}

pub type Listener = Box<dyn Fn(Snapshot) + Send>;

#[derive(Default)]
struct Service {
    host: Option<Arc<Host>>,
    platform: Option<Arc<dyn Platform>>,
    listener: Option<Listener>,
    policy: NetworkPolicy,
    apps: AppRules,
    /// The running (or starting) xray's link.
    link: Option<Link>,
    status: Status,
    server: Option<String>,
    net: NetworkEnv,
    tun: Option<RawFd>,
    /// Actual MTU of this descriptor, including while a replacement is pending.
    tun_mtu: u16,
    xray: Option<Xray>,
    /// The attempt and TUN the running xray was launched for.
    launched: Option<(u64, RawFd)>,
    /// When xray was started again after dying mid-connection.
    restarts: Vec<Instant>,
    /// A server picked by hand on this network: it beats the network rule
    /// until the network changes, as in MaterialXray.
    manual: Option<String>,
    /// The attempt whose xray was started again after dying at once.
    retried: u64,
    /// The last network that was not "offline": what a rule switch compares with.
    online: NetworkEnv,
    /// Android's handle of the physical network now (0: none) and of the
    /// last one that was not "offline": another handle is another network,
    /// even of the same kind, and the connection's sockets on the old one are dead.
    net_handle: i64,
    network_epoch: u64,
    online_handle: i64,
    recovery: RecoveryQueue,
    /// When the TUN was last opened again for IPv6 (it is not, more than once a minute).
    ipv6_rebuilt: Option<Instant>,
    /// The network the connection was turned on in (by hand or by «Подключаться
    /// без Wi-Fi»); switches between servers keep it. One made on mobile
    /// data ends back on Wi-Fi with «Отключать на Wi-Fi».
    connected_on: Option<NetKind>,
    /// Bumped by every connect and disconnect: late results of an older
    /// attempt are dropped.
    attempt: u64,
}

static SERVICE: LazyLock<Mutex<Service>> = LazyLock::new(Default::default);

fn lock() -> MutexGuard<'static, Service> {
    SERVICE.lock().unwrap_or_else(|e| e.into_inner())
}

impl Service {
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            status: self.status.clone(),
            server: self.server.clone(),
            net: self.net.clone(),
            network_epoch: self.network_epoch,
            link: (self.status == Status::On).then(|| self.link.clone()).flatten(),
            tun: self.tun.is_some_and(|fd| fd != NO_TUN),
        }
    }

    fn notify(&self) {
        crate::status::track(&self.status);
        if let Some(listener) = &self.listener {
            listener(self.snapshot());
        }
        // No window to publish the full line: the shade gets a plain one.
        if !crate::status::window_open() {
            crate::status::background(self.snapshot(), self.host.clone());
        } else if self.status == Status::On {
            // Even with the window open, run the local health watchdog per active link.
            crate::status::ensure_watcher(self.snapshot());
        }
    }

    fn active(&self) -> bool {
        matches!(self.status, Status::On | Status::Connecting)
    }

    /// The server for this network: one picked by hand here, else the rule's.
    fn target(&self) -> Option<&str> {
        self.manual.as_deref().or_else(|| self.policy.server_for(&self.net))
    }

    /// [`Self::target`] if `alive` still knows it. A rule or a hand pick
    /// outlives its server when the panel takes it out of the subscription:
    /// then the network asks for nothing (and the dead pick is dropped),
    /// instead of «Сервер больше не найден в подписках» at every connect
    /// and every change of network.
    fn living_target(&mut self, alive: impl Fn(&str) -> bool) -> Option<String> {
        if self.manual.as_deref().is_some_and(|k| !alive(k)) {
            self.manual = None;
        }
        self.target().filter(|k| alive(k)).map(String::from)
    }
}

/// [`Service::living_target`] by the subscriptions on disk.
fn living_target(s: &mut Service) -> Option<String> {
    s.target()?;
    let store = s.host.as_ref().and_then(|h| Store::load(&h.store()).ok())?;
    let target = s.living_target(|k| servers::find(&store, k).is_some());
    if target.is_none() {
        crate::diag::log("the network's server is no longer in a subscription: ignored");
    }
    target
}

/// The server the current network asks for, when that is not the one in use.
fn wanted_switch(s: &mut Service) -> Option<String> {
    if !(s.active() && s.tun.is_some()) {
        return None;
    }
    let target = living_target(s)?;
    (s.server.as_deref() != Some(target.as_str())).then_some(target)
}

impl Service {
    /// Records the failure, reports it (`kind`, with consent) and stops
    /// xray; the caller then closes the VPN.
    fn fail(&mut self, kind: &str, message: String) -> Option<Arc<dyn Platform>> {
        log::warn!("connection failed: {}", crate::diag::sanitize(&message));
        crate::diag::auto(kind, &message);
        self.stop_failed(message)
    }

    fn stop_failed(&mut self, message: String) -> Option<Arc<dyn Platform>> {
        self.attempt += 1;
        self.status = Status::Failed(message);
        if let Some(x) = self.xray.take() {
            x.stop();
        }
        self.notify();
        // Kill switch: the TUN stays, nothing reads it, so apps get no
        // network instead of going around the VPN. Only «Отключить» ends it.
        if KILL_SWITCH.load(Ordering::Relaxed) && self.tun.is_some_and(|fd| fd != NO_TUN) {
            // Tries again every few seconds until it works or «Отключить».
            let attempt = self.attempt;
            let key = self.server.clone()?;
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(5));
                let again = {
                    let s = lock();
                    s.attempt == attempt && matches!(s.status, Status::Failed(_)) && s.tun.is_some()
                };
                if again {
                    start(key, "kill switch retry");
                }
            });
            return None;
        }
        self.tun.is_some().then(|| self.platform.clone()).flatten()
    }
}

/// MobileSettings::kill_switch.
static KILL_SWITCH: AtomicBool = AtomicBool::new(false);

/// MobileSettings::connect_off_wifi and ::disconnect_on_wifi.
static CONNECT_OFF_WIFI: AtomicBool = AtomicBool::new(false);
static DISCONNECT_ON_WIFI: AtomicBool = AtomicBool::new(false);
static HEALTH_WATCHDOG: AtomicBool = AtomicBool::new(true);
static XRAY_RAM_LIMIT_MB: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub fn set_health_watchdog(on: bool, ram_limit_mb: u32) {
    HEALTH_WATCHDOG.store(on, Ordering::Relaxed);
    XRAY_RAM_LIMIT_MB.store(ram_limit_mb, Ordering::Relaxed);
}

pub fn health_watchdog_config() -> (bool, u32) {
    (HEALTH_WATCHDOG.load(Ordering::Relaxed), XRAY_RAM_LIMIT_MB.load(Ordering::Relaxed))
}

/// Resident memory (MB) of the currently running xray child process.
pub fn xray_rss_mb() -> Option<u64> {
    let pid = lock().xray.as_ref().map(Xray::pid)?;
    tunnel::rss_mb(pid)
}

/// Softly restarts xray on the existing TUN when the local health watchdog
/// detects an unresponsive gRPC API or RSS exceeding the configured threshold.
pub fn watchdog_restart(why: &str) {
    let attempt = {
        let mut s = lock();
        if s.status != Status::On || s.tun.is_none() {
            return;
        }
        s.restarts.retain(|t| t.elapsed() < Duration::from_secs(600));
        if s.restarts.len() >= 3 {
            crate::diag::log(format!("watchdog restart skipped (limit reached): {why}"));
            return;
        }
        s.restarts.push(Instant::now());
        s.launched = None;
        s.attempt
    };
    log::warn!("xray watchdog restart: {why}");
    crate::diag::log(format!("xray watchdog restart: {why}"));
    crate::diag::auto("xray_watchdog", why);
    std::thread::spawn(move || launch(attempt));
}

pub fn set_connect_off_wifi(on: bool, disconnect_on_wifi: bool) {
    CONNECT_OFF_WIFI.store(on, Ordering::Relaxed);
    DISCONNECT_ON_WIFI.store(disconnect_on_wifi, Ordering::Relaxed);
}

pub fn set_kill_switch(on: bool) {
    KILL_SWITCH.store(on, Ordering::Relaxed);
}

/// Marks a connection turned on in mobile data. A file: when Android
/// restarts the app the VPN stays but memory goes, and «Отключать на Wi-Fi»
/// then left a connection made on mobile data running at home.
const CONNECTED_ON_MOBILE: &str = "connected-on-mobile";

fn set_connected_on(s: &mut Service, kind: Option<NetKind>) {
    s.connected_on = kind;
    if let Some(host) = &s.host {
        let mark = host.run_dir().join(CONNECTED_ON_MOBILE);
        let _ = if kind == Some(NetKind::Mobile) { std::fs::write(&mark, "") } else { std::fs::remove_file(&mark) };
    }
}

/// Called by the shell before anything else. Only the first call in a
/// process cleans up after a previous one; later calls (a re-created
/// window) just refresh what the shell reports.
pub fn init(host: Host) {
    let mut s = lock();
    if s.host.is_none() {
        crate::diag::init(&host.data, &format!("{} {}", host.os, host.os_version), &host.model);
        let paths = host.paths();
        let _ = std::fs::create_dir_all(host.run_dir());
        s.connected_on = host.run_dir().join(CONNECTED_ON_MOBILE).exists().then_some(NetKind::Mobile);
        tunnel::kill_orphan(&paths.pid);
        tunnel::kill_orphan_pings(&host.run_dir());
        let settings = MobileSettings::load(&host.settings());
        crate::status::set_background_stats(settings.background_stats);
        crate::status::set_live_update(settings.live_update);
        crate::status::set_quiet(settings.quiet_notification);
        set_kill_switch(settings.kill_switch);
        set_connect_off_wifi(settings.connect_off_wifi, settings.disconnect_on_wifi);
        set_health_watchdog(settings.health_watchdog, settings.xray_ram_limit_mb);
        crate::ipv6::set_mode(settings.ipv6);
        tunnel::select_core(settings.core.as_deref().map(|tag| crate::core::executable(&host.data, tag)));
        s.policy = settings.policy;
        s.apps = settings.apps;
        // Daily geoip (ru, ru-whitelist), weekly whitelist and game lists.
        let background = host.clone();
        std::thread::spawn(move || {
            if let Err(e) = crate::geo::update(&background, false) {
                log::warn!("geo update: {e:#}");
            }
        });
    }
    s.host = Some(Arc::new(host));
}

pub fn host() -> Option<Arc<Host>> {
    lock().host.clone()
}

pub fn set_platform(platform: Arc<dyn Platform>) {
    lock().platform = Some(platform);
}

pub fn platform() -> Option<Arc<dyn Platform>> {
    lock().platform.clone()
}

/// The UI's view of the connection; `None` when the window goes away.
pub fn set_listener(listener: Option<Listener>) {
    let mut s = lock();
    s.listener = listener;
    s.notify();
}

pub fn snapshot() -> Snapshot {
    lock().snapshot()
}

pub fn set_policy(policy: NetworkPolicy) {
    let switch = {
        let mut s = lock();
        s.policy = policy;
        wanted_switch(&mut s)
    };
    if let Some(key) = switch {
        start(key, "app rules");
    }
}

/// New per-app rules; an open VPN is rebuilt so they apply now.
pub fn set_apps(apps: AppRules) {
    let platform = {
        let mut s = lock();
        if s.apps == apps {
            return;
        }
        s.apps = apps;
        s.tun.is_some().then(|| s.platform.clone()).flatten()
    };
    if let Some(p) = platform {
        crate::diag::log("tun rebuild: app rules");
        p.rebuild_vpn();
    }
}

/// Re-opens the TUN (its routes follow «Локальная сеть» and the hotspot
/// proxy) when there is one.
pub fn rebuild_tun(reason: &'static str) {
    let platform = {
        let s = lock();
        s.tun.is_some().then(|| s.platform.clone()).flatten()
    };
    if let Some(p) = platform {
        crate::diag::log(format!("tun rebuild: {reason}"));
        p.rebuild_vpn();
    }
}

/// Connects to the server the current network asks for, else to `chosen`.
pub fn connect(chosen: Option<String>) {
    let key = {
        let mut s = lock();
        let kind = s.online.kind;
        set_connected_on(&mut s, Some(kind));
        living_target(&mut s).or(chosen)
    };
    match key {
        Some(key) => start(key, "connect"),
        None => {
            let mut s = lock();
            s.status = Status::Failed("Выберите сервер".into());
            s.notify();
        }
    }
}

/// A server picked by hand: it beats the network rule until the network
/// changes. Returns whether a rule was set aside.
pub fn pick(key: &str) -> bool {
    let mut s = lock();
    let ruled = s.policy.server_for(&s.net).is_some_and(|k| k != key);
    s.manual = ruled.then(|| key.to_string());
    ruled
}

/// A subscription update gave servers new keys (old → new): the one in use
/// and the hand pick follow them without reconnecting.
pub fn rename(moved: &std::collections::HashMap<String, String>) {
    let mut s = lock();
    let mut changed = false;
    let Service { server, manual, .. } = &mut *s;
    for key in server.iter_mut().chain(manual.iter_mut()) {
        if let Some(new) = moved.get(key) {
            key.clone_from(new);
            changed = true;
        }
    }
    if changed {
        s.notify();
    }
}

/// The server the current network uses when connecting: a hand pick here,
/// else the rule's (None: the one chosen in the list).
pub fn network_target() -> Option<String> {
    lock().target().map(String::from)
}

/// A server picked by hand while connected: move there.
pub fn switch_if_connected(key: &str) {
    let go = {
        let s = lock();
        s.active() && s.server.as_deref() != Some(key)
    };
    if go {
        start(key.to_string(), "server picked");
    }
}

/// Restarts an active connection with a fresh config (the routing changed).
pub fn reconnect() {
    let key = {
        let s = lock();
        if !s.active() {
            return;
        }
        s.server.clone()
    };
    if let Some(key) = key {
        start(key, "reconnect");
    }
}

/// Moves an active connection to `key`, whatever the network rule says
/// ("Держать подключение" leaving a silent server).
pub fn switch_to(key: &str) {
    let go = {
        let s = lock();
        s.active() && s.server.as_deref() != Some(key)
    };
    if go {
        start(key.to_string(), "switch (failover or hand pick)");
    }
}

/// «Режим работы» changed. Between VPN and the proxy alone the service
/// starts again (a TUN comes or goes); otherwise xray restarts with the new
/// listeners, and the TUN's routes follow the hotspot proxy.
pub fn set_tunnel_mode(vpn_changed: bool) {
    let key = {
        let s = lock();
        if !s.active() {
            return;
        }
        s.server.clone()
    };
    let Some(key) = key else { return };
    if !vpn_changed {
        rebuild_tun("tunnel mode");
        return start(key, "mode changed");
    }
    disconnect();
    std::thread::spawn(move || {
        // The old service lets go of its TUN first.
        let deadline = Instant::now() + Duration::from_secs(3);
        while lock().tun.is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        start(key, "mode changed");
    });
}

pub fn disconnect() {
    let platform = {
        let mut s = lock();
        set_connected_on(&mut s, None);
        s.attempt += 1;
        s.status = Status::Off;
        if let Some(x) = s.xray.take() {
            x.stop();
        }
        kill_strays(&s);
        s.notify();
        s.platform.clone()
    };
    if let Some(p) = platform {
        p.stop_vpn();
    }
}

fn start(key: String, why: &str) {
    crate::diag::log(format!("start: {why}"));
    let (attempt, host) = {
        let mut s = lock();
        let Some(host) = s.host.clone() else { return };
        s.attempt += 1;
        s.status = Status::Connecting;
        s.server = Some(key.clone());
        s.notify();
        (s.attempt, host)
    };
    std::thread::spawn(move || {
        let prepared = write_config(&host, &key);
        let mut s = lock();
        if s.attempt != attempt {
            return;
        }
        let platform = match prepared {
            Ok(Some((key, link))) => {
                s.server = Some(key);
                s.link = Some(link);
                None
            }
            Ok(None) => {
                s.server = None;
                s.link = None;
                Some(s.stop_failed("Выберите сервер: прежнего больше нет в подписке".into()))
            }
            Err(e) => Some(s.fail("connect_failed", format!("{e:#}"))),
        };
        if let Some(platform) = platform {
            drop(s);
            if let Some(p) = platform {
                p.stop_vpn();
            }
            return;
        }
        if s.tun.is_some() {
            drop(s);
            launch(attempt);
        } else {
            let platform = s.platform.clone();
            drop(s);
            if let Some(p) = platform {
                p.start_vpn();
            }
        }
    });
}

/// One launch at a time: a reconnect and the TUN it rebuilt both launched
/// for the same attempt, each started an xray, and the one overwritten kept
/// running with the proxy's port after «Отключить».
static LAUNCHING: Mutex<()> = Mutex::new(());

/// (Re)starts xray on the open TUN. Runs on a worker thread: stopping the
/// old xray waits for it to let go of the TUN.
fn launch(attempt: u64) {
    let _one = LAUNCHING.lock().unwrap_or_else(|e| e.into_inner());
    let (old, host, tun, mtu, update_mtu) = {
        let mut s = lock();
        if s.attempt != attempt {
            return;
        }
        // Already running for this attempt on this TUN.
        if s.xray.is_some() && s.tun.is_some_and(|fd| s.launched == Some((attempt, fd))) {
            return;
        }
        s.launched = None;
        let update_mtu = s.link.as_ref().is_none_or(|link| link.mtu != s.tun_mtu);
        (s.xray.take(), s.host.clone(), s.tun, s.tun_mtu, update_mtu)
    };
    if let Some(old) = old {
        old.stop_wait(Duration::from_millis(1500));
    }
    let (Some(host), Some(fd)) = (host, tun) else { return };
    let on_exit = move |exit| on_xray_exit(attempt, exit);
    let result = match fd {
        NO_TUN => tunnel::spawn(&host.paths(), None, on_exit).map(Some),
        // The desktop preview has no TUN: it only pretends to connect.
        fd if fd < 0 => Ok(None),
        fd => {
            let paths = host.paths();
            let ready = if update_mtu { sync_mtu(&paths.config, mtu) } else { Ok(()) };
            ready.and_then(|()| tunnel::spawn(&paths, Some(fd), on_exit)).map(Some)
        }
    };
    let mut s = lock();
    if s.attempt != attempt {
        if let Ok(Some(x)) = result {
            x.stop();
        }
        return;
    }
    match result {
        Ok(x) => {
            crate::diag::log("connected");
            if let Some(stray) = std::mem::replace(&mut s.xray, x) {
                stray.stop();
            }
            s.launched = Some((attempt, fd));
            if fd >= 0 && let Some(link) = &mut s.link {
                link.mtu = mtu;
            }
            s.status = Status::On;
            s.notify();
        }
        // The TUN was replaced while this one was being handed over (its old
        // descriptor may be closed already): the new one's launch follows.
        Err(e) if s.tun != Some(fd) => log::info!("launch on a replaced TUN: {e:#}"),
        Err(e) => {
            let platform = s.fail("connect_failed", format!("{e:#}"));
            drop(s);
            if let Some(p) = platform {
                p.stop_vpn();
            }
        }
    }
}

fn on_xray_exit(attempt: u64, exit: tunnel::Exit) {
    let platform = {
        let mut s = lock();
        if s.attempt != attempt {
            return;
        }
        s.xray = None;
        // Dead at start (a port the xray before it had not let go of yet,
        // after Android restarted the app): one more try.
        if exit.ran_for < Duration::from_secs(3) && s.retried != attempt && s.tun.is_some() {
            s.retried = attempt;
            log::warn!("xray stopped at start, starting it again");
            crate::diag::log("xray stopped at start, retrying");
            drop(s);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(1500));
                launch(attempt);
            });
            return;
        }
        let mut message = format!("xray остановился через {} с ({})", exit.ran_for.as_secs(), exit.status);
        // The line that says why, not xray's banner.
        let reason = exit.log_tail.lines().rev().find(|l| l.contains("Failed to start") || l.contains("[Error]"));
        match reason {
            // The proxy's port, taken by another app (another xray client).
            Some(line) if let Some(port) = busy_port(line) => {
                message = format!(
                    "Порт {port} занят другим приложением. Отключите в нём прокси или выберите другой порт в разделе «Настройки → Подключение → Порт»."
                );
            }
            Some(line) => {
                message.push_str(": ");
                message.push_str(line.split_once("Failed to start: ").map_or(line, |(_, r)| r).trim());
            }
            None if !exit.log_tail.is_empty() => {
                message.push_str(":\n");
                message.push_str(&exit.log_tail);
            }
            None => {}
        }
        // Killed mid-connection (a HONOR phone's manager ended it after
        // eight minutes, nothing in its log): started again and the VPN
        // stays, as on the desktop. One that keeps dying gives up after
        // three restarts in ten minutes.
        s.restarts.retain(|t| t.elapsed() < Duration::from_secs(600));
        if exit.ran_for >= Duration::from_secs(3) && s.tun.is_some() && s.restarts.len() < 3 {
            s.restarts.push(Instant::now());
            crate::diag::log("xray stopped, starting it again");
            crate::diag::auto("xray_restarted", &message);
            drop(s);
            std::thread::spawn(move || launch(attempt));
            return;
        }
        s.fail("tunnel_stopped", message)
    };
    if let Some(p) = platform {
        p.stop_vpn();
    }
}

/// The port of "listen tcp 127.0.0.1:10818: bind: address already in use".
fn busy_port(line: &str) -> Option<u16> {
    let at = line.find("address already in use")?;
    let before = line[..at].trim_end_matches([' ', ':']).trim_end_matches("bind").trim_end_matches([' ', ':']);
    before[before.rfind(':')? + 1..].parse().ok()
}

/// Nothing of ours may keep running the connection's config (and its proxy
/// port) once it ends, whatever lost track of it.
fn kill_strays(s: &Service) {
    if let Some(host) = &s.host {
        let killed = tunnel::kill_strays(&host.paths().config);
        if killed > 0 {
            log::warn!("killed {killed} stray xray");
            crate::diag::log(format!("killed {killed} stray xray"));
        }
    }
}

/// The platform opened the TUN. Returns false when there is nothing to run
/// on it (an always-on VPN started before any connection was made).
pub fn on_tun_up(fd: RawFd, mtu: u16) -> bool {
    let attempt = {
        let mut s = lock();
        let Some(host) = s.host.clone() else { return false };
        if (fd >= 0 || fd == NO_TUN) && s.link.is_none() {
            // Started by the system with nothing connected in this process:
            // always-on VPN, or Android restarting the app (a permission
            // changed). A fresh config for the server it was on (or the
            // network's, or the last chosen), so the link — stats, exit
            // country — is known again.
            let key = s
                .server
                .clone()
                .or_else(|| living_target(&mut s))
                .or_else(|| Store::load(&host.store()).ok().and_then(|st| st.settings.last_server));
            match key.map(|key| write_config(&host, &key)) {
                Some(Ok(Some((key, link)))) => {
                    s.link = Some(link);
                    s.server = Some(key);
                }
                Some(Ok(None)) => return false,
                Some(Err(e)) if e.is::<crate::route_ip::InvalidRule>() => {
                    s.status = Status::Failed(e.to_string());
                    s.notify();
                    return false;
                }
                // A previous app version may have cached invalid IP rules.
                _ if valid_cached_config(&host) => {}
                _ => return false,
            }
        }
        // Android hands the same TUN again when the service is started while
        // it is up: the xray already on it stays.
        if s.tun == Some(fd) && s.xray.is_some() && s.status == Status::On {
            crate::diag::log("tun up again, xray kept");
            return true;
        }
        crate::diag::log(if s.tun.is_some() { "tun up: replaced" } else { "tun up" });
        s.tun = Some(fd);
        s.tun_mtu = mtu;
        if !s.active() {
            // Started by the system (always-on VPN): run the last config.
            s.attempt += 1;
            s.status = Status::Connecting;
            s.notify();
        }
        s.attempt
    };
    std::thread::spawn(move || launch(attempt));
    true
}

/// The platform closed the TUN (disconnect, another VPN took over, ...).
pub fn on_tun_down() {
    crate::ipv6::tun_closed();
    let mut s = lock();
    s.tun = None;
    s.attempt += 1;
    if let Some(x) = s.xray.take() {
        x.stop();
    }
    kill_strays(&s);
    if !matches!(s.status, Status::Failed(_)) {
        s.status = Status::Off;
    }
    s.notify();
}

/// What lets the app read Wi-Fi names (Android): 0 no location access,
/// 1 approximate only, 2 precise but location off, 3 readable.
static WIFI_ACCESS: AtomicU8 = AtomicU8::new(3);

pub fn wifi_access() -> u8 {
    WIFI_ACCESS.load(Ordering::Relaxed)
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn set_wifi_access(code: u8) {
    if WIFI_ACCESS.swap(code, Ordering::Relaxed) != code {
        lock().notify();
    }
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn on_vpn_denied() {
    let mut s = lock();
    s.attempt += 1;
    s.status = Status::Failed("Нет разрешения на VPN".into());
    s.notify();
}

/// The physical network changed (the platform reports it once it settles,
/// and never the VPN itself). `handle` tells one network from another of
/// the same kind; 0 with no network.
pub fn on_network(net: NetworkEnv, handle: i64, has_ipv6: bool, ipv6_key: String) {
    enum Next {
        Start(String, &'static str),
        Stop,
        Follow,
    }
    let next = {
        let mut s = lock();
        if net.kind == NetKind::Offline {
            crate::ipv6::offline();
        } else {
            crate::ipv6::set_network(has_ipv6, ipv6_key);
        }
        if s.net == net && s.net_handle == handle {
            // Android can add or remove an IPv6 route on the same handle.
            drop(s);
            follow_ipv6();
            return;
        }
        log::info!("network: {:?}", net.kind);
        // The kind only: a Wi-Fi name says where the user is.
        crate::diag::log(format!("network: {:?}", net.kind));
        let blip = net.kind == NetKind::Offline;
        let same = net.kind == s.online.kind && (net.ssid.is_none() || net.ssid == s.online.ssid);
        let came_online = s.net.kind == NetKind::Offline && net.kind != NetKind::Offline;
        // Another network under the connection, not the one that blinked.
        // A return after a confirmed offline also needs fresh sockets, even
        // when Android kept the same network handle.
        let moved = !blip && s.online_handle != 0 && (handle != s.online_handle || came_online);
        if handle != s.net_handle || net.kind != s.net.kind {
            s.network_epoch = s.network_epoch.wrapping_add(1);
            s.recovery.pending = None;
            WAKE.notify_one();
        }
        s.net = net.clone();
        s.net_handle = handle;
        if !blip {
            s.online_handle = handle;
        }
        s.notify();
        if came_online && !crate::status::window_open() {
            crate::app::subscriptions::maybe_refresh_in_background();
        }
        // A moment offline (switching networks, a VPN coming up) changes
        // nothing; nor does the same Wi-Fi coming back, with or without its
        // name (Android hides it in some reports).
        let action = if blip || same {
            if !blip && net.ssid.is_some() {
                s.online = net;
            }
            // The same kind of network, but another one (a new cell
            // session, another access point): the rules stay, the sockets
            // do not.
            if !moved {
                return;
            }
            Some(Next::Follow)
        } else {
            // Off Wi-Fi onto mobile data with nothing connected: «Подключаться
            // без Wi-Fi» connects (to the network's server, else the last one).
            let left_wifi = s.online.kind == NetKind::Wifi && net.kind == NetKind::Mobile;
            // Back on Wi-Fi: a connection made on mobile data ends («Отключать на
            // Wi-Fi»); one turned on by hand on Wi-Fi stays.
            // (From nothing known yet too: Android restarted the app at home.)
            let back_on_wifi = s.online.kind != NetKind::Wifi && net.kind == NetKind::Wifi;
            let auto = CONNECT_OFF_WIFI.load(Ordering::Relaxed);
            s.online = net;
            // A new network: its rule counts again.
            s.manual = None;
            let on = s.active() || (matches!(s.status, Status::Failed(_)) && s.tun.is_some());
            if left_wifi && auto && s.status == Status::Off {
                set_connected_on(&mut s, Some(NetKind::Mobile));
                let last = s.host.as_ref().and_then(|h| {
                    let store = Store::load(&h.store()).ok()?;
                    let settings = MobileSettings::load(&h.settings());
                    settings.network_history.mobile
                        .filter(|k| !settings.no_failover.contains(k) && servers::find(&store, k).is_some())
                        .or(store.settings.last_server)
                });
                living_target(&mut s).or(last).map(|key| Next::Start(key, "left Wi-Fi"))
            } else if back_on_wifi && auto && DISCONNECT_ON_WIFI.load(Ordering::Relaxed) && on && s.connected_on == Some(NetKind::Mobile) {
                Some(Next::Stop)
            } else {
                wanted_switch(&mut s).map(|key| Next::Start(key, "network rule")).or(moved.then_some(Next::Follow))
            }
        };
        if matches!(action, Some(Next::Follow)) {
            schedule_recovery(&mut s, true, Duration::from_secs(1));
        }
        action
    };
    match next {
        Some(Next::Start(key, why)) => {
            start(key, why);
            // Switching by rule already refreshes sockets, but a cached IPv6
            // verdict may also require different routes on the existing TUN.
            follow_ipv6();
        }
        Some(Next::Stop) => {
            crate::diag::log("disconnect: back on Wi-Fi");
            disconnect();
        }
        Some(Next::Follow) => {}
        None => follow_ipv6(),
    }
}

/// Only the newest physical network matters. A probe may join a pending
/// handover, but must never replace it with a weaker IPv6-only action.
#[derive(Default)]
struct RecoveryQueue {
    pending: Option<Recovery>,
}

#[derive(Clone, Copy)]
struct Recovery {
    due: Instant,
    handover: bool,
    epoch: u64,
    attempt: u64,
}

impl RecoveryQueue {
    fn push(&mut self, job: Recovery) {
        if let Some(old) = self.pending
            && old.epoch == job.epoch && old.attempt == job.attempt
            && !job.handover && (old.handover || old.due <= job.due)
        {
            return;
        }
        self.pending = Some(job);
    }
}

static WAKE: std::sync::Condvar = std::sync::Condvar::new();

fn schedule_recovery(s: &mut Service, handover: bool, delay: Duration) {
    static WORKER: std::sync::Once = std::sync::Once::new();
    WORKER.call_once(|| {
        std::thread::spawn(recovery_worker);
    });
    s.recovery.push(Recovery {
        due: Instant::now() + delay,
        handover,
        epoch: s.network_epoch,
        attempt: s.attempt,
    });
    WAKE.notify_one();
}

fn recovery_worker() {
    let mut s = lock();
    loop {
        let Some(job) = s.recovery.pending else {
            s = WAKE.wait(s).unwrap_or_else(|e| e.into_inner());
            continue;
        };
        let remaining = job.due.saturating_duration_since(Instant::now());
        if !remaining.is_zero() {
            s = WAKE.wait_timeout(s, remaining).unwrap_or_else(|e| e.into_inner()).0;
            continue;
        }
        s.recovery.pending = None;
        if job.epoch != s.network_epoch || job.attempt != s.attempt || s.net.kind == NetKind::Offline || !s.active() {
            continue;
        }
        if s.tun.is_some_and(|fd| fd >= 0) && crate::ipv6::tun_mismatch() {
            let wait = reserve_ipv6_rebuild(&mut s.ipv6_rebuilt, Instant::now());
            if wait.is_zero() {
                drop(s);
                rebuild_tun(if job.handover { "network IPv6" } else { "IPv6 probe or route" });
                s = lock();
                continue;
            }
            schedule_recovery(&mut s, false, wait);
        }
        if job.handover && s.status == Status::On && s.xray.is_some() && matches!(s.tun, Some(fd) if fd >= 0 || fd == NO_TUN) {
            s.launched = None;
            drop(s);
            crate::diag::log("network changed: xray restarted");
            launch(job.attempt);
            s = lock();
        }
    }
}

pub fn follow_ipv6() {
    let mut s = lock();
    if s.net.kind != NetKind::Offline && s.active() && s.tun.is_some_and(|fd| fd >= 0) && crate::ipv6::tun_mismatch() {
        schedule_recovery(&mut s, false, Duration::ZERO);
    }
}

// Called under the service lock by both the probe and the network callback.
fn reserve_ipv6_rebuild(last: &mut Option<Instant>, now: Instant) -> Duration {
    let wait = last.map_or(Duration::ZERO, |at| Duration::from_secs(60).saturating_sub(now.duration_since(at)));
    if wait.is_zero() {
        *last = Some(now);
    }
    wait
}

fn valid_cached_config(host: &Host) -> bool {
    let paths = host.paths();
    let Ok(data) = std::fs::read(paths.config) else { return false };
    let Ok(config) = serde_json::from_slice::<Value>(&data) else { return false };
    crate::route_ip::config(&config, Some(&crate::geo::ip_tags(&paths.assets))).is_ok()
}

// A TUN rebuild can overlap preparation of a server switch.
static CONFIG_IO: Mutex<()> = Mutex::new(());

fn save_config(path: &Path, config: &Value) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(config)?)?;
    std::fs::rename(tmp, path).context("xray.json")
}

/// A TUN rebuild normally reuses xray.json. Update just the MTU, keeping
/// the same SOCKS credentials, port and API socket without another DNS lookup.
fn sync_mtu(path: &Path, mtu: u16) -> Result<()> {
    let _guard = CONFIG_IO.lock().unwrap_or_else(|e| e.into_inner());
    let mut config: Value = serde_json::from_slice(&std::fs::read(path)?)?;
    let tun = config["inbounds"].as_array_mut()
        .and_then(|inbounds| inbounds.iter_mut().find(|i| i["protocol"] == "tun"))
        .context("В конфигурации Xray нет TUN")?;
    let settings = tun["settings"].as_object_mut().context("В конфигурации Xray нет настроек TUN")?;
    settings.insert("MTU".into(), json!(mtu));
    save_config(path, &config)
}

fn write_config(host: &Host, key: &str) -> Result<Option<(String, Link)>> {
    let mut store = Store::load(&host.store()).context("store.json")?;
    // Ignore desktop game bypasses on Android without changing saved profiles.
    store.settings.routing.simple.games.clear();
    let Some((sub, server)) = servers::for_connection(&store, key) else {
        return Ok(None);
    };
    let geo = GeoData::load(Some(&host.geo_assets()), Some(&host.geo().lists()));
    crate::route_ip::profile(&store.settings.routing, &geo.geoip)?;
    let routing = runtime::Routing { settings: &store.settings.routing, geo: &geo };
    let rt = runtime::build(server, "", Some(routing))?;
    for warning in &rt.warnings {
        log::warn!("routing: {warning}");
    }
    let mobile = MobileSettings::load(&host.settings());
    let mut config = mobile_config(rt.config, mobile.mtu);
    crate::share::add_inbounds(&mut config, &mobile.share, mobile.tunnel);
    let run = host.run_dir();
    let socket = run.join(format!("api-{:08x}.sock", fastrand::u32(..)));
    add_api_socket(&mut config, &socket);
    crate::route_ip::config(&config, Some(&geo.geoip))?;
    std::fs::create_dir_all(&run)?;
    // A new name each time: the xray being replaced removes its own socket
    // when it stops, which must not be the new one's. Old ones go now.
    if let Ok(entries) = std::fs::read_dir(&run) {
        for e in entries.flatten() {
            let name = e.file_name();
            if name.to_string_lossy().starts_with("api-") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let api = format!("unix://{}", socket.display());
    let link = Link { mtu: mobile.mtu, socks: rt.socks, user: rt.user, pass: rt.pass, api, balancer: balancer::main_balancer(&config) };
    let paths = host.paths();
    let _guard = CONFIG_IO.lock().unwrap_or_else(|e| e.into_inner());
    save_config(&paths.config, &config)?;
    Ok(Some((servers::key_of(sub, server), link)))
}

/// Inbound the app's own requests (subscription updates, exit check) use.
pub const APP_INBOUND: &str = "duoray-app";

const API_TAG: &str = "duoray-api";

/// xray's API (stats, routing) on a socket file in the app's own directory,
/// where SELinux keeps other apps out, instead of a TCP port on 127.0.0.1
/// that any app could find (VPN detectors scan for them) and talk to.
pub fn add_api_socket(config: &mut Value, socket: &Path) {
    config["api"] = json!({ "tag": API_TAG, "services": ["RoutingService", "StatsService"] });
    if !config["stats"].is_object() {
        config["stats"] = json!({});
    }
    if !config["policy"]["system"].is_object() {
        if !config["policy"].is_object() {
            config["policy"] = json!({});
        }
        config["policy"]["system"] = json!({});
    }
    config["policy"]["system"]["statsInboundUplink"] = json!(true);
    config["policy"]["system"]["statsInboundDownlink"] = json!(true);
    let inbound = json!({
        "tag": API_TAG,
        "listen": socket.to_string_lossy(),
        "port": 0,
        "protocol": "dokodemo-door",
        "settings": { "address": "127.0.0.1" }
    });
    match config["inbounds"].as_array_mut() {
        Some(inbounds) => inbounds.push(inbound),
        None => config["inbounds"] = json!([inbound]),
    }
    if !config["routing"]["rules"].is_array() {
        if !config["routing"].is_object() {
            config["routing"] = json!({});
        }
        config["routing"]["rules"] = json!([]);
    }
    if let Some(rules) = config["routing"]["rules"].as_array_mut() {
        rules.insert(0, json!({ "type": "field", "inboundTag": [API_TAG], "outboundTag": API_TAG }));
    }
}

/// Drops the empty interface binding `runtime::build` puts on outbounds:
/// the app is outside its own VPN, its sockets need no binding.
pub fn strip_interface(config: &mut Value) {
    if let Some(outbounds) = config["outbounds"].as_array_mut() {
        for ob in outbounds {
            if let Some(sockopt) = ob.pointer_mut("/streamSettings/sockopt").and_then(Value::as_object_mut)
                && sockopt.get("interface").is_some_and(|i| i == "")
            {
                sockopt.remove("interface");
            }
        }
    }
}

/// The desktop runtime config made for the phone: xray reads packets from
/// the TUN itself, tagged like the panel's own inbound so its rules apply;
/// the runtime's password SOCKS inbound stays for the app's own requests.
pub fn mobile_config(mut config: Value, mtu: u16) -> Value {
    let mut app = config["inbounds"][0].clone();
    let sniffing = app
        .get("sniffing")
        .cloned()
        .unwrap_or_else(|| json!({ "enabled": true, "destOverride": ["http", "tls", "quic"], "routeOnly": false }));
    app["tag"] = json!(APP_INBOUND);
    config["inbounds"] = json!([{
        "tag": "socks",
        "port": 0,
        "protocol": "tun",
        "settings": { "name": "tun0", "MTU": mtu },
        "sniffing": sniffing
    }, app]);
    // DNS from the phone goes through the tunnel as plain UDP, like any
    // app's traffic, ahead of a panel's port-53 rule: its DoH servers behind
    // a balancer timed out on mobile whitelists, leaving nothing resolving.
    let target = routing::proxy_target(&config, config["routing"]["rules"].as_array().map(Vec::as_slice).unwrap_or_default());
    let mut dns_rule = json!({ "type": "field", "inboundTag": ["socks"], "port": "53", "network": "udp" });
    match target {
        routing::Target::Outbound(tag) => dns_rule["outboundTag"] = json!(tag),
        routing::Target::Balancer(tag) => dns_rule["balancerTag"] = json!(tag),
    }
    if let Some(rules) = config["routing"]["rules"].as_array_mut() {
        // The local SOCKS port is separate from the TUN, but a panel may
        // select its balancer only for traffic tagged "socks".
        for rule in rules.iter_mut() {
            if let Some(tags) = rule.get_mut("inboundTag").and_then(Value::as_array_mut)
                && tags.iter().any(|t| t == "socks")
                && !tags.iter().any(|t| t == APP_INBOUND)
            {
                tags.push(json!(APP_INBOUND));
            }
        }
        rules.insert(0, dns_rule);
    } else {
        config["routing"]["rules"] = json!([dns_rule]);
    }
    strip_interface(&mut config);
    config
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_ip_rules_never_replace_a_working_config() {
        let host = Host {
            data: std::env::temp_dir().join(format!("duoray-routes-{}", fastrand::u64(..))),
            xray: "xray".into(),
            assets: "missing".into(),
            device_id: String::new(),
            os: "Android",
            os_version: String::new(),
            model: String::new(),
        };
        let mut store = Store::default();
        store.add_links("vless://id@192.0.2.1:443#Test").unwrap();
        let sub = &mut store.subscriptions[0];
        let key = servers::key_of(sub, &sub.servers[0]);
        sub.servers[0].source = duoray_core::server::Source::Json(json!({
            "outbounds": [{"tag":"proxy", "protocol":"vless", "settings":{"address":"192.0.2.1","port":443}}],
            "routing": {"rules":[{"ip":["192.0.2.0/33"],"port":"443","outboundTag":"proxy"}]}
        }));
        store.settings.routing.advanced = true;
        store.settings.routing.profiles[0].keep_panel_rules = false;
        store.save(&host.store()).unwrap();
        assert!(write_config(&host, &key).unwrap().is_some());
        let path = host.paths().config;
        let before = std::fs::read(&path).unwrap();
        assert!(valid_cached_config(&host));

        store.settings.routing.profiles[0].keep_panel_rules = true;
        store.save(&host.store()).unwrap();
        let err = write_config(&host, &key).unwrap_err();
        assert!(err.is::<crate::route_ip::InvalidRule>());
        assert!(err.to_string().contains("CIDR"));
        assert_eq!(std::fs::read(&path).unwrap(), before);

        store.settings.routing.profiles[0].rules.push(routing::RouteRule {
            ips: "192.168.".into(), ports: "80".into(), ..Default::default()
        });
        store.save(&host.store()).unwrap();
        assert!(write_config(&host, &key).unwrap_err().to_string().contains("Маршрутизация"));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::write(&path, br#"{"routing":{"rules":[{"ip":["192.168."]}]}}"#).unwrap();
        assert!(!valid_cached_config(&host));
        std::fs::remove_dir_all(&host.data).unwrap();
    }

    #[test]
    fn burst_keeps_only_latest_handover_and_absorbs_probes() {
        let mut queue = RecoveryQueue::default();
        let now = Instant::now();
        for epoch in 1..=95 {
            let job = Recovery { due: now + Duration::from_secs(1), handover: true, epoch, attempt: 2 };
            queue.push(job);
            queue.push(Recovery { due: now, handover: false, ..job });
        }
        let job = queue.pending.take().unwrap();
        assert_eq!(job.epoch, 95);
        assert!(job.handover);
        assert_eq!(job.due, now + Duration::from_secs(1));
        assert!(queue.pending.is_none());
    }

    #[test]
    fn network_and_probe_share_the_ipv6_cooldown() {
        let mut last = None;
        let now = Instant::now();
        assert_eq!(reserve_ipv6_rebuild(&mut last, now), Duration::ZERO);
        assert_eq!(reserve_ipv6_rebuild(&mut last, now + Duration::from_secs(1)), Duration::from_secs(59));
        assert_eq!(reserve_ipv6_rebuild(&mut last, now + Duration::from_secs(60)), Duration::ZERO);
    }

    #[test]
    fn a_rule_for_a_server_that_left_the_subscription_asks_for_nothing() {
        let alive = |k: &str| k == "here";
        let mut s = Service {
            net: NetworkEnv { kind: NetKind::Wifi, ssid: None },
            policy: NetworkPolicy { enabled: true, wifi: Some("gone".into()), ..Default::default() },
            ..Default::default()
        };
        assert_eq!(s.living_target(alive), None);
        // A hand pick that is gone is dropped: the rule behind it counts again.
        s.policy.wifi = Some("here".into());
        s.manual = Some("gone".into());
        assert_eq!(s.living_target(alive).as_deref(), Some("here"));
        assert_eq!(s.manual, None);
        // A living hand pick still beats the rule.
        s.manual = Some("here".into());
        s.policy.wifi = Some("gone".into());
        assert_eq!(s.living_target(alive).as_deref(), Some("here"));
    }

    #[test]
    fn a_busy_proxy_port_is_named() {
        let line = "Failed to start: main: failed to start: app/proxyman/inbound: failed to listen TCP on 10818 > transport/internet: failed to listen on address: 127.0.0.1:10818 > listen tcp 127.0.0.1:10818: bind: address already in use";
        assert_eq!(busy_port(line), Some(10818));
        assert_eq!(busy_port("[Error] something else"), None);
    }

    #[test]
    fn api_listens_on_a_socket_file_not_a_port() {
        let mut c = json!({ "inbounds": [{ "tag": "socks" }], "routing": { "rules": [{ "type": "field", "port": "53" }] } });
        add_api_socket(&mut c, Path::new("/data/run/api-1.sock"));
        assert!(c["api"].get("listen").is_none());
        assert_eq!(c["inbounds"][1]["listen"], "/data/run/api-1.sock");
        assert_eq!(c["inbounds"][1]["protocol"], "dokodemo-door");
        assert_eq!(c["routing"]["rules"][0]["outboundTag"], API_TAG);
        assert_eq!(c["routing"]["rules"][1]["port"], "53");
        assert_eq!(c["policy"]["system"]["statsInboundUplink"], true);
    }

    #[test]
    fn app_requests_follow_the_panel_socks_balancer() {
        let c = mobile_config(json!({
            "inbounds": [{"tag": "socks"}],
            "routing": {"rules": [
                {"inboundTag": ["dns-internal"], "outboundTag": "dns"},
                {"inboundTag": ["socks"], "balancerTag": "pool"},
                {"outboundTag": "direct"}
            ]}
        }), crate::settings::DEFAULT_MTU);
        let rules = &c["routing"]["rules"];
        assert_eq!(rules[0]["inboundTag"], json!(["socks"]));
        assert_eq!(rules[1]["inboundTag"], json!(["dns-internal"]));
        assert_eq!(rules[2]["inboundTag"], json!(["socks", APP_INBOUND]));
        assert_eq!(rules[2]["balancerTag"], "pool");
        assert!(rules[3].get("inboundTag").is_none());
    }

    #[test]
    fn mtu_rebuild_preserves_the_active_connection_config() {
        let path = std::env::temp_dir().join(format!("duoray-mtu-{}.json", fastrand::u64(..)));
        let mut config = json!({
            "inbounds": [
                {"protocol":"socks", "settings":{"accounts":[{"user":"u", "pass":"p"}]}},
                {"protocol":"tun", "settings":{"name":"tun0", "MTU":1500}}
            ],
            "routing":{"rules":[{"network":"tcp", "outboundTag":"proxy"}]}
        });
        save_config(&path, &config).unwrap();
        for mtu in [1280, 1420, 1500] {
            sync_mtu(&path, mtu).unwrap();
            config["inbounds"][1]["settings"]["MTU"] = json!(mtu);
            assert_eq!(serde_json::from_slice::<Value>(&std::fs::read(&path).unwrap()).unwrap(), config);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn tun_inbound_replaces_socks_and_keeps_sniffing() {
        let config = json!({
            "inbounds": [
                { "tag": "socks", "protocol": "socks", "port": 4242, "sniffing": { "enabled": true, "destOverride": ["tls"] } },
                { "tag": "direct-in", "protocol": "socks", "port": 4343 }
            ],
            "outbounds": [
                { "tag": "proxy", "protocol": "vless", "streamSettings": { "sockopt": { "interface": "", "mark": 1 } } },
                { "tag": "direct", "protocol": "freedom", "streamSettings": { "sockopt": { "interface": "" } } },
                { "tag": "block", "protocol": "blackhole" }
            ]
        });
        let c = mobile_config(config, 1380);
        let inbounds = c["inbounds"].as_array().unwrap();
        assert_eq!(inbounds.len(), 2);
        assert_eq!(inbounds[1]["tag"], APP_INBOUND);
        assert_eq!(inbounds[1]["port"], 4242);
        assert_eq!(inbounds[0]["protocol"], "tun");
        assert_eq!(inbounds[0]["tag"], "socks");
        assert_eq!(inbounds[0]["settings"]["MTU"], 1380);
        assert_eq!(inbounds[0]["sniffing"]["destOverride"], json!(["tls"]));
        assert_eq!(c["outbounds"][0]["streamSettings"]["sockopt"], json!({ "mark": 1 }));
        assert_eq!(c["outbounds"][1]["streamSettings"]["sockopt"], json!({}));
        assert!(c["outbounds"][2].get("streamSettings").is_none());
        // DNS from the TUN goes where the panel sends traffic by default.
        assert_eq!(c["routing"]["rules"][0]["port"], "53");
        assert_eq!(c["routing"]["rules"][0]["outboundTag"], "proxy");
    }

    #[test]
    fn hwid_is_stable_and_shaped_like_desktop() {
        let host = Host {
            data: "/x".into(),
            xray: "/x/xray".into(),
            assets: "/x".into(),
            device_id: "abc".into(),
            os: "Android",
            os_version: "16".into(),
            model: "Pixel".into(),
        };
        let (a, b) = (host.device(), host.device());
        assert_eq!(a.hwid, b.hwid);
        assert_eq!(a.hwid.len(), 36);
        assert_eq!(a.os, "Android");
        assert_eq!(a.model.as_deref(), Some("Pixel"));
    }
}
