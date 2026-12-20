//! What the app needs from the OS shell around it: Android today (a Kotlin
//! VpnService), iOS later (a packet tunnel extension), and a desktop window
//! for working on the screens.

#[cfg(target_os = "android")]
pub mod android;
#[cfg(not(target_os = "android"))]
pub mod preview;

/// Calls may come from any thread and must not block: answers come back
/// through `service::on_tun_up` and friends.
pub trait Platform: Send + Sync {
    /// Asks the user for the VPN if needed, then opens the TUN.
    fn start_vpn(&self);
    fn stop_vpn(&self);
    /// Re-opens the TUN with the current per-app rules.
    fn rebuild_vpn(&self) {}
    /// files/widgets.json changed: the home screen widgets redraw.
    fn refresh_widgets(&self) {}
    /// Asks the launcher to put a widget ("button", "status", "detail",
    /// "favorites") on the home screen.
    fn pin_widget(&self, _kind: &str) {}
    /// Asks for what lets the app read Wi-Fi names (location on Android).
    fn request_wifi_names(&self) {}
    fn open_url(&self, _url: &str) {}
    fn copy_text(&self, _text: &str) {}
    /// Opens the camera to read a subscription QR code (answer: `crate::scanned`).
    fn scan_qr(&self) {}
    /// A short tick of the vibration motor (long press feedback).
    fn haptic(&self) {}
    /// The connection's state for the notification and the Quick Settings
    /// tile: a packed `status::Notice`.
    fn show_status(&self, _packed: &str) {}
    /// Whether the window takes the system Back (a sheet or a page is open);
    /// otherwise Back leaves the app, with the system's predictive animation.
    fn set_back_enabled(&self, _on: bool) {}
    /// Android 17's local network permission (the hotspot proxy needs it).
    fn request_local_network(&self) {}
    /// Android's dialog that lets DUORAY run in the background unrestricted.
    fn request_background(&self) {}
    /// Dark status and navigation bar icons over a light theme.
    fn set_light_bars(&self, _light: bool) {}
    /// A system settings screen: "vpn", "location" or "app" (this app's).
    fn open_settings(&self, _which: &str) {}
    /// Hands a downloaded, verified APK to the system installer (the user
    /// confirms; Android checks it is signed like this app).
    fn install_apk(&self, _path: &str) {}
    /// Apps the user can route, for the per-app list. May block.
    fn list_apps(&self) -> Vec<AppInfo> {
        Vec::new()
    }
    /// Schedules the next wake-up alarm for background subscription refresh
    /// (Unix ms; 0 cancels all alarms).
    fn schedule_refresh(&self, _next_at_ms: i64) {}
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct AppInfo {
    pub package: String,
    pub label: String,
    /// Installed package without a launcher activity.
    #[serde(default)]
    pub hidden: bool,
    /// A PNG of its icon, when there is one.
    #[serde(default)]
    pub icon: String,
}

impl AppInfo {
    /// Search includes packages without launcher entries. Previously selected
    /// packages stay visible so the user can always undo an exclusion.
    pub fn matches(&self, filter: &str, show_hidden: bool, selected: bool) -> bool {
        if filter.is_empty() {
            return !self.hidden || show_hidden || selected;
        }
        self.label.to_lowercase().contains(filter) || self.package.to_lowercase().contains(filter)
            || (self.package == "com.google.android.projection.gearhead"
                && ["android auto", "android авто", "андроид авто", "androidauto", "андроидавто"].iter().any(|name| name.contains(filter)))
    }
}

#[cfg(test)]
#[test]
fn hidden_apps_are_searchable_and_selected_ones_stay_visible() {
    let app = AppInfo {
        package: "com.google.android.projection.gearhead".into(),
        label: "Android Auto".into(),
        icon: String::new(),
        hidden: true,
    };
    assert!(!app.matches("", false, false));
    assert!(app.matches("", true, false));
    assert!(app.matches("", false, true));
    assert!(app.matches("android auto", false, false));
    assert!(app.matches("android авто", false, false));
    assert!(app.matches("андроид авто", false, false));
    assert!(app.matches("андроидавто", false, false));
    assert!(app.matches("gearhead", false, false));
    assert!(!app.matches("other", true, true));
}
