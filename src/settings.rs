//! Phone-only settings, in mobile.json next to the shared store.json: the
//! core's Store drops fields it does not know when it saves.

use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::ipv6::Ipv6Mode;
use crate::netpolicy::NetworkPolicy;

/// One range for IPv4 and IPv6, including the IPv6 minimum link MTU.
pub const DEFAULT_MTU: u16 = 1500;
const MTU_RANGE: std::ops::RangeInclusive<u16> = 1280..=1500;

pub fn parse_mtu(text: &str) -> Option<u16> {
    // Every valid MTU here has four digits. Reject signs and extra zeros.
    (text.len() == 4).then(|| text.parse::<u16>().ok()).flatten().filter(|n| MTU_RANGE.contains(n))
}

fn read_mtu<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u16, D::Error> {
    // A bad value must not reset unrelated settings such as the kill switch.
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value.as_u64().and_then(|n| u16::try_from(n).ok()).filter(|n| MTU_RANGE.contains(n)).unwrap_or(DEFAULT_MTU))
}

/// Provider-declared compatible Xray-core version bounds (`mxray-min/max-core-version`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CoreBounds {
    pub min: Option<String>,
    pub max: Option<String>,
}

impl CoreBounds {
    pub fn is_empty(&self) -> bool {
        self.min.is_none() && self.max.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MobileSettings {
    /// Missing entry uses the panel interval; zero disables automatic refresh.
    pub subscription_hours: std::collections::HashMap<String, u32>,
    /// Per-subscription Xray-core version bounds advertised by the panel.
    pub subscription_core_bounds: std::collections::HashMap<String, CoreBounds>,
    /// Follow `mxray-min/max-core-version` headers when connecting.
    pub follow_core_requirements: bool,
    /// Exclude Android's captive portal login app so public Wi-Fi sign-in pages open.
    pub bypass_captive_portal: bool,
    /// Local Xray API health watchdog (no external probes).
    pub health_watchdog: bool,
    /// Restart Xray if its RSS exceeds this threshold in MB (0 disables).
    pub xray_ram_limit_mb: u32,
    /// IPv6 handling for the VPN TUN: Off (IPv4 only), Auto (probe-gated), or On.
    /// A new key: 0.1.15 saved its default Auto as "ipv6", and with IPv6
    /// through servers that have none sites broke; everyone starts from Off.
    #[serde(rename = "ipv6_mode")]
    pub ipv6: Ipv6Mode,
    #[serde(deserialize_with = "read_mtu")]
    pub mtu: u16,
    pub sort_by_ping: bool,
    pub policy: NetworkPolicy,
    pub network_history: crate::netpolicy::NetworkHistory,
    pub apps: AppRules,
    pub show_hidden_apps: bool,
    /// Speeds and the exit country in the notification while the app is
    /// closed: xray's counters are read every few seconds (src/status.rs).
    pub background_stats: bool,
    /// Ping threads on mobile data (store.json's count is for Wi-Fi):
    /// operators throttle bursts of new connections.
    pub mobile_ping_threads: u32,
    /// Ping threads on Wi-Fi. Each runs its own xray (~36 MB): the desktop's
    /// 8 at once pushed phones short of memory into stutter.
    pub wifi_ping_threads: u32,
    /// The connection as a Live Update (Android 16+): pinned on top of the
    /// shade with a chip in the status bar. Off: a plain quiet notification.
    pub live_update: bool,
    /// The xray core picked in «Ядро Xray» (a release tag); None: the bundled one.
    pub core: Option<String>,
    /// «Свернуть уведомление»: the minimal channel, folded, no status bar icon.
    pub quiet_notification: bool,
    /// «Живой пинг»: the connected server's delay every 5 s while the window
    /// is open. Off: no pings at all (some operators throttle them), and
    /// «Держать подключение» has nothing to go by.
    pub live_ping: bool,
    /// «Держать подключение» (off by default: on a shaky Wi-Fi it moved
    /// people between servers they had not asked for).
    pub keep_connected: bool,
    /// Kill switch: when the connection breaks the VPN stays up with nothing
    /// behind it, so apps lose the network instead of going around it.
    pub kill_switch: bool,
    /// «Держать подключение»: how long the server may stay silent before
    /// the connection moves to another one.
    pub failover_secs: u32,
    /// «Резерв»: servers (by key) a silent one is replaced with, the fastest
    /// by the last ping. Empty: any server of its subscription.
    pub reserve: Vec<String>,
    /// «Исключить из переключения»: servers (by key) «Держать подключение»
    /// never moves to.
    pub no_failover: Vec<String>,
    /// «Подключаться без Wi-Fi»: leaving Wi-Fi for mobile data connects.
    pub connect_off_wifi: bool,
    /// «Отключать на Wi-Fi» (with connect_off_wifi): back on Wi-Fi, a
    /// connection made on mobile data ends. Off by default; saved under a
    /// new name because 0.1.5 had it on and wrote that into mobile.json.
    #[serde(rename = "disconnect_on_wifi_v2")]
    pub disconnect_on_wifi: bool,
    /// «Режим работы»: VPN, VPN with a proxy next to it, or the proxy alone.
    pub tunnel: TunnelMode,
    /// The proxy of «VPN + прокси» and «Прокси»; «Доступ через хотспот»
    /// opens it to the Wi-Fi or hotspot.
    pub share: ShareProxy,
    /// «Скачивать и по мобильной сети»: a new version downloads by itself
    /// without Wi-Fi too. Off: on mobile data the banner offers it and the
    /// download waits for a tap.
    pub update_on_mobile: bool,
}

/// What the connection gives the phone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TunnelMode {
    /// Every app's traffic through the VPN.
    #[default]
    Vpn,
    /// The VPN, plus SOCKS5/HTTP for apps that want a proxy and, with
    /// «Доступ через хотспот», for other devices.
    VpnProxy,
    /// SOCKS5/HTTP only, no VPN: it runs next to another VPN (Tailscale, a
    /// work one), and only the apps set to the proxy use it.
    Proxy,
}

impl TunnelMode {
    pub fn code(self) -> i32 {
        match self {
            Self::Vpn => 0,
            Self::VpnProxy => 1,
            Self::Proxy => 2,
        }
    }

    pub fn from_code(code: i32) -> Self {
        match code {
            1 => Self::VpnProxy,
            2 => Self::Proxy,
            _ => Self::Vpn,
        }
    }

    /// SOCKS5/HTTP listeners in the config.
    pub fn proxy(self) -> bool {
        self != Self::Vpn
    }

    /// A VpnService TUN.
    pub fn vpn(self) -> bool {
        self != Self::Proxy
    }
}

/// SOCKS5 here, HTTP on the next port.
pub const DEFAULT_PROXY_PORT: u16 = 10818;

/// «Переключать через»: no less than two missed pings, 5 s apart. With one,
/// a single lost request moved people between servers all day.
pub const MIN_FAILOVER_SECS: u32 = 10;

/// SOCKS5 on `port` and HTTP on `port + 1`: on 127.0.0.1 for the phone's
/// apps, or on every interface so devices on the same Wi-Fi or on the
/// phone's hotspot can go through its tunnel too.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShareProxy {
    /// «Доступ через хотспот»: every interface, not only 127.0.0.1.
    pub enabled: bool,
    /// Login and password asked from the devices.
    pub auth: bool,
    pub user: String,
    pub pass: String,
    pub port: u16,
}

impl Default for ShareProxy {
    fn default() -> Self {
        // The password is made when sharing is first turned on. Not 10808:
        // v2rayNG, INCY and other xray clients take 10808 and 10809 by
        // default, and two proxies on one port cannot both run. Files that
        // have 10808 keep it (apps were set up with it).
        Self { enabled: false, auth: true, user: "duoray".into(), pass: String::new(), port: DEFAULT_PROXY_PORT }
    }
}

/// Twelve letters and digits for the shared proxy.
pub fn new_password() -> String {
    const CHARS: &[u8] = b"abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    (0..12).map(|_| CHARS[fastrand::usize(..CHARS.len())] as char).collect()
}

impl Default for MobileSettings {
    fn default() -> Self {
        Self { network_history: Default::default(), policy: NetworkPolicy::default(), apps: AppRules::default(), show_hidden_apps: false, background_stats: true, mobile_ping_threads: 1,
            wifi_ping_threads: 4,
            live_update: true,
            core: None,
            quiet_notification: false,
            failover_secs: 15,
            reserve: Vec::new(),
            no_failover: Vec::new(),
            connect_off_wifi: false,
            disconnect_on_wifi: false,
            keep_connected: false,
            subscription_hours: Default::default(),
            subscription_core_bounds: Default::default(),
            follow_core_requirements: true,
            bypass_captive_portal: true,
            health_watchdog: true,
            xray_ram_limit_mb: 0,
            ipv6: Ipv6Mode::Off,
            mtu: DEFAULT_MTU,
            sort_by_ping: false,
            live_ping: true,
            kill_switch: false,
            tunnel: TunnelMode::Vpn,
            share: ShareProxy::default(),
            update_on_mobile: false,
        }
    }
}

/// Which apps the VPN carries, the way Android's VpnService can split it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AppMode {
    /// Every app.
    #[default]
    All,
    /// Every app but the listed ones.
    Bypass,
    /// Only the listed apps.
    Only,
}

impl AppMode {
    pub fn code(self) -> i32 {
        match self {
            Self::All => 0,
            Self::Bypass => 1,
            Self::Only => 2,
        }
    }

    pub fn from_code(code: i32) -> Self {
        match code {
            1 => Self::Bypass,
            2 => Self::Only,
            _ => Self::All,
        }
    }
}

/// Each mode keeps its own list: switching "Кроме выбранных" and "Только
/// выбранные" back and forth does not lose either.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppRules {
    pub mode: AppMode,
    /// Apps that go around the VPN ("Кроме выбранных"; shown with "Все" too).
    pub bypass: Vec<String>,
    /// The only apps the VPN carries ("Только выбранные").
    pub only: Vec<String>,
    /// The one shared list of 0.1.0, read once into the list of its mode.
    #[serde(skip_serializing)]
    pub packages: Vec<String>,
}

impl AppRules {
    /// The list the current mode uses.
    pub fn list(&self) -> &Vec<String> {
        if self.mode == AppMode::Only { &self.only } else { &self.bypass }
    }

    pub fn list_mut(&mut self) -> &mut Vec<String> {
        if self.mode == AppMode::Only { &mut self.only } else { &mut self.bypass }
    }

    fn migrate(&mut self) {
        let old = std::mem::take(&mut self.packages);
        if !old.is_empty() && self.bypass.is_empty() && self.only.is_empty() {
            *self.list_mut() = old;
        }
    }
}

impl MobileSettings {
    pub fn load(path: &Path) -> Self {
        let raw: Option<serde_json::Value> = std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok());
        let mut s: Self = raw.as_ref().and_then(|v| Self::deserialize(v).ok()).unwrap_or_default();
        s.apps.migrate();
        s.failover_secs = s.failover_secs.max(MIN_FAILOVER_SECS);
        // Before «Режим работы» the hotspot proxy ran next to the VPN.
        if s.share.enabled && raw.is_some_and(|v| v.get("tunnel").is_none()) {
            s.tunnel = TunnelMode::VpnProxy;
        }
        s
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?).context("mobile.json")?;
        std::fs::rename(&tmp, path).context("mobile.json")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_missing_file() {
        let dir = std::env::temp_dir().join(format!("duoray-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mobile.json");
        assert_eq!(MobileSettings::load(&path), MobileSettings::default());
        let mut s = MobileSettings::default();
        s.apps = AppRules { mode: AppMode::Only, only: vec!["org.telegram.messenger".into()], ..Default::default() };
        s.sort_by_ping = true;
        s.mtu = 1380;
        s.policy.enabled = true;
        s.policy.set_ssid("Home", "k".into());
        s.save(&path).unwrap();
        assert_eq!(MobileSettings::load(&path), s);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn mtu_defaults_and_invalid_values_preserve_other_settings() {
        assert_eq!(serde_json::from_str::<MobileSettings>("{}").unwrap().mtu, 1500);
        for value in ["1279", "1501", "65536", "-1", "null", "\"bad\"", "1280.5"] {
            let settings: MobileSettings = serde_json::from_str(&format!(r#"{{"mtu":{value},"kill_switch":true}}"#)).unwrap();
            assert!(settings.kill_switch);
            assert_eq!(settings.mtu, DEFAULT_MTU);
        }
        for mtu in [1280, 1420, 1500] {
            assert_eq!(parse_mtu(&mtu.to_string()), Some(mtu));
            let settings: MobileSettings = serde_json::from_value(serde_json::json!({"mtu":mtu})).unwrap();
            assert_eq!(settings.mtu, mtu);
        }
        for invalid in ["", "142", "1279", "1501", "01420", "+1420", "1.42", " 1500 "] {
            assert_eq!(parse_mtu(invalid), None);
        }
    }

    #[test]
    fn modes_keep_their_own_lists_and_old_files_migrate() {
        let old: MobileSettings = serde_json::from_str(r#"{"apps":{"mode":"only","packages":["a","b"]}}"#).unwrap();
        let mut rules = old.apps.clone();
        rules.migrate();
        assert_eq!((rules.only.as_slice(), rules.bypass.len()), (&["a".to_string(), "b".to_string()][..], 0));
        rules.mode = AppMode::Bypass;
        rules.list_mut().push("c".into());
        rules.mode = AppMode::Only;
        assert_eq!(rules.list().len(), 2);
        let saved = serde_json::to_value(&rules).unwrap();
        assert!(saved.get("packages").is_none());
        assert_eq!(new_password().len(), 12);
    }

    #[test]
    fn a_five_second_failover_of_old_files_becomes_ten() {
        let dir = std::env::temp_dir().join(format!("duoray-failover-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mobile.json");
        std::fs::write(&path, r#"{"failover_secs": 5}"#).unwrap();
        assert_eq!(MobileSettings::load(&path).failover_secs, MIN_FAILOVER_SECS);
        std::fs::write(&path, r#"{"failover_secs": 30}"#).unwrap();
        assert_eq!(MobileSettings::load(&path).failover_secs, 30);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn disconnect_on_wifi_is_off_unless_turned_on_again() {
        let old: MobileSettings = serde_json::from_str(r#"{"disconnect_on_wifi": true}"#).unwrap();
        assert!(!old.disconnect_on_wifi);
        let on = MobileSettings { disconnect_on_wifi: true, ..Default::default() };
        let back: MobileSettings = serde_json::from_str(&serde_json::to_string(&on).unwrap()).unwrap();
        assert!(back.disconnect_on_wifi);
    }

    #[test]
    fn hotspot_sharing_of_old_files_becomes_vpn_with_proxy() {
        let dir = std::env::temp_dir().join(format!("duoray-tunnel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mobile.json");
        std::fs::write(&path, r#"{"share":{"enabled":true}}"#).unwrap();
        assert_eq!(MobileSettings::load(&path).tunnel, TunnelMode::VpnProxy);
        std::fs::write(&path, r#"{"share":{"enabled":true},"tunnel":"vpn"}"#).unwrap();
        assert_eq!(MobileSettings::load(&path).tunnel, TunnelMode::Vpn);
        std::fs::write(&path, r#"{"tunnel":"proxy"}"#).unwrap();
        let s = MobileSettings::load(&path);
        assert!(s.tunnel.proxy() && !s.tunnel.vpn());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
