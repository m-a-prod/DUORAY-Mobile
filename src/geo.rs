//! Geo databases and plain routing lists shared with the desktop client.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Result, bail};
use duoray_core::routing::{GeoMatch, search_geoip, search_geosite, split_geo_query};

use crate::service::Host;

const SEARCH_LIMIT: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    pub source: &'static str,
    pub tag: String,
    pub value: String,
}

const HUB_LIST: &str = "whitelist-ips.txt";
const WEEK: Duration = Duration::from_secs(7 * 86400);

fn networks(body: &str) -> Result<Vec<String>> {
    let mut result = std::collections::BTreeSet::new();
    for entry in duoray_core::routing::parse_list(body) {
        let Some((addr, bits)) = entry.split_once('/') else { bail!("ожидалась IP-подсеть") };
        let addr = addr.parse::<std::net::IpAddr>()?;
        let bits = bits.parse::<u8>()?;
        if bits == 0 || bits > if addr.is_ipv4() { 32 } else { 128 } {
            bail!("некорректная длина префикса");
        }
        result.insert(format!("{addr}/{bits}"));
    }
    if result.is_empty() {
        bail!("пустой белый список");
    }
    Ok(result.into_iter().collect())
}

// On cellular networks the hub may be reachable while GitHub times out.
// Populate the desktop core's cache first, so its weekly pass skips this file.
fn fetch_hub(path: &Path) -> Result<()> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(10))).build().into();
    for hub in crate::diag::hubs() {
        let fetch = || -> Result<Vec<String>> {
            let mut response = agent.get(format!("{hub}/v1/routing/{HUB_LIST}")).call()?;
            let data = response.body_mut().with_config().limit(4 << 20).read_to_vec()?;
            networks(std::str::from_utf8(&data)?)
        };
        let Ok(items) = fetch() else { continue };
        let tmp = path.with_extension("part");
        std::fs::write(&tmp, format!("{}\n", items.join("\n")))?;
        std::fs::rename(tmp, path)?;
        log::info!("whitelist: {} prefixes from hub", items.len());
        return Ok(());
    }
    bail!("хаб не вернул белый список")
}

// Compare the rules, not timestamps. The bundled snapshot often matches
// the hub exactly and must not interrupt a working connection.
fn whitelist(lists: Option<&Path>) -> Vec<Vec<String>> {
    let mut geo = duoray_core::routing::GeoData::load(None, lists);
    ["whitelist-ips", "whitelist-domains"].into_iter().map(|name| {
        let mut items = geo.lists.remove(name).unwrap_or_default();
        items.sort_unstable();
        items.dedup();
        items
    }).collect()
}

fn apply_changes(host: &Host, before: &[Vec<String>]) {
    if crate::service::snapshot().server.is_some()
        && let Ok(store) = duoray_core::store::Store::load(&host.store())
        && !store.settings.routing.advanced && store.settings.routing.simple.whitelist_direct
        && before != whitelist(Some(&host.geo().lists()))
    {
        crate::diag::log("routing: whitelist changed");
        crate::service::reconnect();
    }
}

pub fn update(host: &Host, force: bool) -> Result<()> {
    static UPDATE: Mutex<()> = Mutex::new(());
    let _guard = UPDATE.lock().unwrap_or_else(|e| e.into_inner());
    let geo = host.geo();
    let lists = geo.lists();
    let path = lists.join(HUB_LIST);
    let before = whitelist(Some(&lists));
    if !force && std::fs::metadata(&path).and_then(|m| m.modified()).ok()
        .and_then(|t| t.elapsed().ok()).is_none_or(|age| age > WEEK)
    {
        std::fs::create_dir_all(&lists)?;
        match fetch_hub(&path) {
            Ok(()) => crate::app::geo_updated(),
            Err(e) => log::warn!("whitelist: {e}"),
        }
    }
    let result = geo.update(Some(&host.assets), force);
    // A failure of an unrelated list does not undo a successful update.
    if force && result.is_ok() {
        crate::service::reconnect();
    } else {
        apply_changes(host, &before);
    }
    if !force {
        crate::app::geo_updated();
    }
    result
}

pub fn status(host: &Host, error: Option<String>) -> String {
    let geo = host.geo();
    let when = geo.updated().map_or_else(
        || "GeoIP из приложения".to_string(),
        |at| {
            let at: chrono::DateTime<chrono::Local> = at.into();
            format!("GeoIP обновлена {}", at.format("%d.%m.%Y %H:%M"))
        },
    );
    let source = std::fs::metadata(geo.lists().join(HUB_LIST)).and_then(|m| m.modified()).map_or_else(
        |_| "Белый список IP из приложения".to_owned(),
        |at| {
            let at: chrono::DateTime<chrono::Local> = at.into();
            format!("Белый список IP с хаба от {}", at.format("%d.%m.%Y %H:%M"))
        },
    );
    let when = format!("{source}. {when}");
    match error {
        Some(error) => {
            let first = error.lines().find(|line| !line.trim().is_empty()).unwrap_or_default();
            format!("{when}. Ошибка: {}", crate::diag::sanitize(first))
        }
        None => format!("{when}. Обновление проверяется при запуске."),
    }
}

/// Searches both geo files; `geoip:` or `geosite:` limits the source.
pub fn search(assets: &Path, query: &str) -> Result<Vec<Match>> {
    let (only, needle) = split_geo_query(query);
    if needle.is_empty() {
        return Ok(Vec::new());
    }
    let mut found = Vec::new();
    let mut unread = Vec::new();
    for (source, search) in [
        ("geosite", search_geosite as fn(&[u8], &str, usize) -> Vec<GeoMatch>),
        ("geoip", search_geoip),
    ] {
        if only.is_some_and(|wanted| wanted != source) {
            continue;
        }
        match cached_read(&assets.join(format!("{source}.dat"))) {
            Ok(data) => found.push(
                search(&data, needle, SEARCH_LIMIT + 1)
                    .into_iter()
                    .map(|m| Match { source, tag: m.tag, value: m.value })
                    .collect::<Vec<_>>(),
            ),
            Err(_) => unread.push(format!("{source}.dat")),
        }
    }
    if found.is_empty() && !unread.is_empty() {
        bail!("Не удалось прочитать {}", unread.join(" и "));
    }
    Ok(share_limit(found, SEARCH_LIMIT))
}

pub fn ip_tags(assets: &Path) -> std::collections::HashSet<String> {
    cached_read(&assets.join("geoip.dat"))
        .map(|data| duoray_core::routing::dat_tags(&data))
        .unwrap_or_default()
}

/// A search per keystroke must not reread several megabytes when the file is unchanged.
fn cached_read(path: &Path) -> std::io::Result<Arc<Vec<u8>>> {
    type Files = std::collections::HashMap<PathBuf, (SystemTime, Arc<Vec<u8>>)>;
    static CACHE: Mutex<Option<Files>> = Mutex::new(None);
    let modified = std::fs::metadata(path)?.modified()?;
    if let Some((at, data)) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default().get(path)
        && *at == modified
    {
        return Ok(data.clone());
    }
    let data = Arc::new(std::fs::read(path)?);
    CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_default()
        .insert(path.to_path_buf(), (modified, data.clone()));
    Ok(data)
}

/// Both sources get a share; unused places go to the other one.
fn share_limit<T>(mut sources: Vec<Vec<T>>, limit: usize) -> Vec<T> {
    let mut quota = vec![0; sources.len()];
    let mut left = limit;
    while left > 0 {
        let before = left;
        for (i, source) in sources.iter().enumerate() {
            if left > 0 && quota[i] < source.len() {
                quota[i] += 1;
                left -= 1;
            }
        }
        if left == before {
            break;
        }
    }
    sources
        .iter_mut()
        .zip(quota)
        .flat_map(|(source, count)| source.drain(..count).collect::<Vec<_>>())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_list_rejects_invalid_responses() {
        for body in ["# empty", "<html>", "10.0.0.0/33", "::/0", "192.0.2.0/24\ninvalid"] {
            assert!(networks(body).is_err());
        }
        assert_eq!(networks("# list\n192.0.2.0/24\n192.0.2.0/24").unwrap(), ["192.0.2.0/24"]);
    }

    #[test]
    fn hub_prefix_reaches_android_tun_rules_only_when_enabled() {
        use duoray_core::routing::{self, GeoData, RoutingSettings};
        let lists = std::env::temp_dir().join(format!("duoray-list-{}", fastrand::u64(..)));
        std::fs::create_dir_all(&lists).unwrap();
        std::fs::write(lists.join(HUB_LIST), "192.0.2.0/24\n").unwrap();
        let geo = GeoData::load(None, Some(&lists));
        std::fs::remove_dir_all(lists).unwrap();
        for enabled in [false, true] {
            let mut settings = RoutingSettings::default();
            settings.simple.whitelist_direct = enabled;
            let mut config = serde_json::json!({"inbounds":[{}],"outbounds":[{"tag":"proxy","protocol":"vless"}]});
            routing::apply(&mut config, &settings, &geo);
            let config = crate::service::mobile_config(config, crate::settings::DEFAULT_MTU);
            let direct = config["routing"]["rules"].as_array().unwrap().iter().any(|r| {
                r["outboundTag"] == routing::DIRECT_TAG && r["ip"].as_array().is_some_and(|ips| ips.iter().any(|ip| ip == "192.0.2.0/24"))
            });
            assert_eq!(direct, enabled);
        }
    }

    #[test]
    fn search_limit_leaves_room_for_each_source() {
        let rows = share_limit(vec![(0..300).collect(), vec![1000, 1001]], 100);
        assert_eq!(rows.len(), 100);
        assert!(rows.contains(&1000) && rows.contains(&1001));
        assert_eq!(rows.iter().filter(|value| **value < 300).count(), 98);
        assert_eq!(share_limit(vec![(0..10).collect::<Vec<_>>(), (10..20).collect()], 100).len(), 20);
        assert_eq!(share_limit(vec![(0..80).collect::<Vec<_>>(), (100..180).collect()], 100).len(), 100);
    }
}
