use super::*;
use std::sync::{LazyLock, Mutex, MutexGuard};

use duoray_core::server::Source;

use crate::settings::CoreBounds;

pub(super) struct FetchOutcome {
    pub fetched: subscription::Fetched,
    pub core_bounds: Option<CoreBounds>,
}

/// Fetches a subscription (proxy first when connected, then direct).
/// If `existing_had_json` is true and the panel degraded to a smaller share-link
/// list (e.g. flaky `/json` endpoint), rejects the downgrade so JSON profiles
/// (balancers, routing, bridges) are never wiped out.
pub(super) fn fetch_checked(
    url: &str,
    fallback: Option<&str>,
    headers: &[(String, String)],
    proxy: Option<&str>,
    existing_had_json: bool,
    existing_count: usize,
) -> Result<FetchOutcome, String> {
    let direct = || subscription::fetch(url, fallback, headers);
    let fetched = match proxy {
        Some(proxy) => subscription::fetch_with_proxy(url, fallback, headers, Some(proxy)).or_else(|_| direct()),
        None => direct(),
    }
    .map_err(|e| format!("{e:#}"))?;
    if existing_had_json && !fetched.json && fetched.servers.len() < existing_count {
        return Err("Защита JSON-профилей: сервер временно вернул неполный список ссылок вместо JSON".into());
    }
    let core_bounds = probe_core_bounds(url, headers, proxy);
    Ok(FetchOutcome { fetched, core_bounds })
}

pub(super) fn has_json_profiles(sub: &duoray_core::store::Subscription) -> bool {
    sub.servers.iter().any(|s| matches!(s.source, Source::Json(_)))
}

/// Lightweight best-effort HEAD probe for `mxray-min-core-version` and
/// `mxray-max-core-version` headers without slowing down or failing a refresh.
fn probe_core_bounds(url: &str, headers: &[(String, String)], proxy: Option<&str>) -> Option<CoreBounds> {
    let mut cfg = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(4)));
    if let Some(p) = proxy
        && let Ok(parsed) = ureq::Proxy::new(p)
    {
        cfg = cfg.proxy(Some(parsed));
    }
    let agent: ureq::Agent = cfg.build().into();
    let mut req = agent.head(url);
    for (k, v) in headers {
        req = req.header(k, v);
    }
    let resp = req.call().ok()?;
    let read = |name: &str| {
        resp.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("null") && crate::core::parse_version_parts(s).is_some())
    };
    let bounds = CoreBounds {
        min: read("mxray-min-core-version"),
        max: read("mxray-max-core-version"),
    };
    (!bounds.is_empty()).then_some(bounds)
}

// The Android job commits to disk even with the activity suspended. Replay the
// same update on the UI store before it can save an older list over that commit.
pub(crate) struct Update {
    id: String,
    url: String,
    previous: Option<u64>,
    updated: Option<u64>,
    result: subscription::Fetched,
    core_bounds: Option<CoreBounds>,
}

static UPDATES: Mutex<Vec<Update>> = Mutex::new(Vec::new());
static BG_TRIED: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(Default::default);
static BG_RUNNING: Mutex<()> = Mutex::new(());

pub(crate) fn pending() -> MutexGuard<'static, Vec<Update>> {
    UPDATES.lock().unwrap_or_else(|e| e.into_inner())
}

pub(super) fn merge(store: &mut Store, settings: &mut MobileSettings, pending: &mut Vec<Update>) -> bool {
    let mut changed = false;
    for update in pending.drain(..) {
        if store.get(&update.id).is_some_and(|s| s.url == update.url && s.updated_at == update.previous) {
            store.apply(&update.id, Ok(update.result));
            if let Some(sub) = store.subscriptions.iter_mut().find(|s| s.id == update.id) {
                sub.updated_at = update.updated;
            }
            if let Some(bounds) = update.core_bounds {
                settings.subscription_core_bounds.insert(update.id, bounds);
            }
            changed = true;
        }
    }
    changed
}

/// Earliest Unix timestamp in milliseconds for Android's AlarmManager (0 = cancel).
pub fn next_refresh_at_ms() -> i64 {
    let Some(host) = service::host() else { return 0 };
    if !host.store().exists() {
        return 0;
    }
    let Ok(store) = Store::load(&host.store()) else { return 0 };
    let settings = MobileSettings::load(&host.settings());
    let tried = BG_TRIED.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let now = store::now();
    servers::next_refresh_at(&store.subscriptions, &tried, &settings.subscription_hours, now)
        .map_or(0, |secs| secs.saturating_mul(1000) as i64)
}

/// Recomputes and updates Android's next AlarmManager wake-up time.
pub fn reschedule(subs: &[duoray_core::store::Subscription], tried: &HashMap<String, u64>, hours: &HashMap<String, u32>) {
    let next_ms = servers::next_refresh_at(subs, tried, hours, store::now())
        .map_or(0, |secs| secs.saturating_mul(1000) as i64);
    if let Some(p) = service::platform() {
        p.schedule_refresh(next_ms);
    }
}

/// Recomputes and updates Android's AlarmManager schedule from disk.
pub fn reschedule_from_disk() {
    let next_ms = next_refresh_at_ms();
    if let Some(p) = service::platform() {
        p.schedule_refresh(next_ms);
    }
}

/// A widget or Quick Settings can bring up the VPN without opening the UI.
/// Give overdue subscriptions one chance through the new route, even if
/// their most recent direct request just timed out.
pub fn retry_after_connect() {
    if !crate::status::window_open() {
        BG_TRIED.lock().unwrap_or_else(|e| e.into_inner()).clear();
        maybe_refresh_in_background();
    }
}

/// Runs a non-blocking background refresh check if one is not already running.
/// Called from the live foreground VPN poller and when the network comes back online.
pub fn maybe_refresh_in_background() {
    if crate::status::window_open() {
        return;
    }
    std::thread::Builder::new()
        .name("sub-bg-refresh".into())
        .spawn(|| {
            let _ = background_refresh(|| !crate::status::window_open());
        })
        .ok();
}

/// Refreshes all due subscriptions in the background.
/// Returns `Ok(true)` if all due subscriptions succeeded (or none were due),
/// and `Ok(false)` if any fetch failed so Android schedules a retry with backoff.
pub fn background_refresh(active: impl Fn() -> bool) -> anyhow::Result<bool> {
    // The VPN poller, network callback and Android jobs can fire together.
    // Keep the Android job alive for a retry if another worker is busy.
    let _guard = match BG_RUNNING.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::WouldBlock) => return Ok(false),
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
    };
    let Some(host) = service::host() else { return Ok(false) };
    if crate::status::window_open() || !host.store().exists() {
        return Ok(true);
    }
    let store = Store::load(&host.store())?;
    let settings = MobileSettings::load(&host.settings());
    let now = store::now();
    let tried_snapshot = BG_TRIED.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let due = servers::due_for_update(&store.subscriptions, &tried_snapshot, &settings.subscription_hours, now);
    let mut had_failure = false;
    let mut need_reconnect = false;
    for id in due {
        if !active() {
            break;
        }
        let Some(sub) = store.get(&id) else { continue };
        let core_ver = crate::core::active_version(&host.xray, &host.data, settings.core.as_deref());
        let headers = mobile_headers(
            identity::subscription_headers(&store.settings.happ, &host.device(), store.settings.send_device_info, &sub.identity),
            core_ver.as_deref(),
        );
        let snap = service::snapshot();
        let proxy = snap.link.as_ref().map(service::Link::proxy_url);
        let outcome = match fetch_checked(
            &sub.url,
            sub.info.fallback_url.as_deref(),
            &headers,
            proxy.as_deref(),
            has_json_profiles(sub),
            sub.servers.len(),
        ) {
            Ok(o) => o,
            Err(e) => {
                log::warn!("background refresh failed: {}", crate::diag::sanitize(&e));
                BG_TRIED.lock().unwrap_or_else(|e| e.into_inner()).insert(id.clone(), store::now());
                had_failure = true;
                continue;
            }
        };
        BG_TRIED.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        let mut pending = pending();
        if !active() {
            break;
        }
        let mut current = Store::load(&host.store())?;
        if !current.get(&id).is_some_and(|s| s.updated_at == sub.updated_at && s.url == sub.url && s.identity == sub.identity) {
            continue;
        }
        let mut cur_settings = MobileSettings::load(&host.settings());
        if !servers::due_for_update(std::slice::from_ref(sub), &HashMap::new(), &cur_settings.subscription_hours, store::now()).contains(&id) {
            continue;
        }
        let active_key = snap.server.clone();
        let before_server = active_key.as_deref().and_then(|k| servers::find(&current, k)).map(|(_, s)| s.clone());

        let fetched = outcome.fetched;
        let copy = subscription::Fetched {
            info: fetched.info.clone(),
            servers: fetched.servers.clone(),
            skipped: fetched.skipped.clone(),
            json: fetched.json,
        };
        current.apply(&id, Ok(fetched));

        // Follow moved server keys immediately on disk so the VPN and widgets stay in sync.
        let mut keys: Vec<String> = Vec::new();
        if let Some(k) = &current.settings.last_server {
            keys.push(k.clone());
        }
        if let Some(k) = &active_key {
            keys.push(k.clone());
        }
        if let Some(k) = &cur_settings.policy.wifi {
            keys.push(k.clone());
        }
        if let Some(k) = &cur_settings.policy.mobile {
            keys.push(k.clone());
        }
        keys.extend(cur_settings.policy.ssids.iter().map(|r| r.server.clone()));
        keys.extend(cur_settings.network_history.wifi.iter().cloned());
        keys.extend(cur_settings.network_history.mobile.iter().cloned());
        keys.extend(cur_settings.reserve.iter().cloned());
        keys.extend(cur_settings.no_failover.iter().cloned());
        let moved = servers::moved_keys(&current, &keys);
        let mut settings_changed = cur_settings.network_history.reconcile(&moved, |k| servers::find(&current, k).is_some());
        if let Some(bounds) = &outcome.core_bounds {
            if cur_settings.subscription_core_bounds.get(&id) != Some(bounds) {
                cur_settings.subscription_core_bounds.insert(id.clone(), bounds.clone());
                settings_changed = true;
            }
        }
        if !moved.is_empty() {
            if let Some(k) = current.settings.last_server.as_mut()
                && let Some(new) = moved.get(k)
            {
                k.clone_from(new);
            }
            let remap = |slot: &mut Option<String>| {
                if let Some(k) = slot.as_mut()
                    && let Some(new) = moved.get(k)
                {
                    k.clone_from(new);
                    true
                } else {
                    false
                }
            };
            settings_changed |= remap(&mut cur_settings.policy.wifi);
            settings_changed |= remap(&mut cur_settings.policy.mobile);
            for r in &mut cur_settings.policy.ssids {
                if let Some(new) = moved.get(&r.server) {
                    r.server.clone_from(new);
                    settings_changed = true;
                }
            }
            for list in [&mut cur_settings.reserve, &mut cur_settings.no_failover] {
                for k in list.iter_mut() {
                    if let Some(new) = moved.get(k) {
                        k.clone_from(new);
                        settings_changed = true;
                    }
                }
            }
            service::rename(&moved);
            service::set_policy(cur_settings.policy.clone());
        }
        if settings_changed {
            let _ = cur_settings.save(&host.settings());
        }
        current.save(&host.store())?;
        crate::widgets::write(&host.data, &current);
        if let Some(p) = service::platform() {
            p.refresh_widgets();
        }

        // If the active connected server's config changed (e.g. rotated keys/SNI), reconnect.
        if snap.status == service::Status::On
            && let Some(before) = before_server
            && let Some(key) = active_key.as_deref()
        {
            let mapped = moved.get(key).map(String::as_str).unwrap_or(key);
            if let Some((_, after)) = servers::find(&current, mapped)
                && after != &before
            {
                need_reconnect = true;
            }
        }

        let updated = current.get(&id).and_then(|s| s.updated_at);
        // Keep at most the latest result per subscription while the UI sleeps.
        let older = pending.iter().position(|u| u.id == id).map(|i| pending.swap_remove(i));
        let (url, previous) = older.map_or_else(|| (sub.url.clone(), sub.updated_at), |u| (u.url, u.previous));
        pending.push(Update { id, url, previous, updated, result: copy, core_bounds: outcome.core_bounds });
    }
    reschedule_from_disk();
    if need_reconnect {
        crate::diag::log("background refresh updated active server config: reconnecting");
        service::reconnect();
    }
    Ok(!had_failure)
}
