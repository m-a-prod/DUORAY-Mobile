//! Check IP conditions without dropping them. Removing an invalid IP from a
//! combined direct/block rule could apply it to every address on that port.

use std::collections::HashSet;
use std::net::IpAddr;

use anyhow::{Result, bail, ensure};
use duoray_core::routing::RoutingSettings;
use serde_json::Value;

type Tags = HashSet<String>;

/// A routing error must not trigger the always-on fallback to older rules.
#[derive(Debug)]
pub struct InvalidRule(String);

impl std::fmt::Display for InvalidRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InvalidRule {}

fn entry(value: &str, tags: Option<&Tags>) -> Result<()> {
    let value = value.trim().trim_start_matches('!');
    let geo = if let Some(tag) = value.strip_prefix("geoip:") {
        Some(tag)
    } else if let Some(ext) = value.strip_prefix("ext:").or_else(|| value.strip_prefix("ext-ip:")) {
        let Some((file, tag)) = ext.split_once(':') else { bail!("Ожидается ext:файл:метка") };
        // Both the APK and the updated asset directory install just one IP database.
        ensure!(file == "geoip.dat", "Для IP-правил доступен только geoip.dat");
        Some(tag)
    } else {
        None
    };
    if let Some(tag) = geo {
        let tag = tag.trim_start_matches('!');
        ensure!(!tag.is_empty() && !tag.contains([':', '@']) && !tag.contains(char::is_whitespace), "Некорректная метка GeoIP");
        if let Some(tags) = tags {
            ensure!(tags.contains(&tag.to_lowercase()), "Метка не найдена в geoip.dat");
        }
        return Ok(());
    }

    let (addr, prefix) = value.split_once('/').map_or((value, None), |(addr, bits)| (addr, Some(bits)));
    let Ok(ip) = addr.parse::<IpAddr>() else { bail!("Ожидается IP-адрес, подсеть CIDR или geoip:метка") };
    if let Some(bits) = prefix {
        // Xray counts IPv4-mapped IPv6 addresses as IPv4.
        let max = if ip.to_canonical().is_ipv4() { 32 } else { 128 };
        ensure!(bits.bytes().all(|b| b.is_ascii_digit()) && bits.parse::<u8>().is_ok_and(|n| n <= max), "Длина префикса CIDR должна быть от 0 до {max}");
    }
    Ok(())
}

/// Same delimiters as duoray-core's free-text rule editor. Diagnostics carry
/// positions only, even when a subscription supplied the offending value.
pub fn editor(text: &str, tags: &Tags) -> Result<()> {
    let entries = text.split(|c: char| c == ',' || c.is_whitespace()).filter(|s| !s.is_empty());
    let mut entries = entries.peekable();
    ensure!(text.is_empty() || entries.peek().is_some(), "Задайте IP-условие или очистите поле");
    for (i, value) in entries.enumerate() {
        if let Err(e) = entry(value, Some(tags)) {
            bail!("Значение №{}. {e}", i + 1);
        }
    }
    Ok(())
}

/// Check before the shared core can discard an unknown GeoIP condition.
pub fn profile(settings: &RoutingSettings, tags: &Tags) -> Result<(), InvalidRule> {
    if settings.advanced
        && let Some(profile) = settings.profile()
    {
        for (i, rule) in profile.rules.iter().enumerate() {
            if rule.enabled
                && let Err(e) = editor(&rule.ips, tags)
            {
                return Err(InvalidRule(format!("Маршрутизация, правило №{}. {e}", i + 1)));
            }
        }
    }
    Ok(())
}

/// Panel rules and downloaded lists only meet in the generated config.
/// Xray splits a string on commas, but each array item is one expression.
pub fn config(config: &Value, tags: Option<&Tags>) -> Result<(), InvalidRule> {
    let Some(rules) = config["routing"]["rules"].as_array() else { return Ok(()) };
    for (i, rule) in rules.iter().enumerate() {
        let Some(fields) = rule.as_object() else { continue };
        for (name, field) in fields {
            let Some(key) = ["ip", "source", "sourceIP", "localIP"].into_iter().find(|k| k.eq_ignore_ascii_case(name)) else { continue };
            let check = |(j, value): (usize, &str)| {
                entry(value, tags).map_err(|e| InvalidRule(format!("Конфигурация Xray, правило №{}, {key} №{}. {e}", i + 1, j + 1)))
            };
            match field {
                Value::String(s) => s.split(',').enumerate().try_for_each(check)?,
                Value::Array(a) => a.iter().map(|v| v.as_str().unwrap_or_default()).enumerate().try_for_each(check)?,
                Value::Null => (),
                _ => return Err(InvalidRule(format!("Конфигурация Xray, правило №{}. Некорректное поле {key}", i + 1))),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use duoray_core::routing::{RouteProfile, RouteRule};
    use serde_json::json;

    #[test]
    fn editor_accepts_both_families_and_geoip() {
        let tags = Tags::from(["ru".into(), "private".into()]);
        for text in [
            "",
            "192.0.2.1, 0.0.0.0/0 192.0.2.1/32\n::1,\t::/0 2001:db8::1/128",
            "geoip:RU, geoip:!private, !192.0.2.1, ext:geoip.dat:ru, ext-ip:geoip.dat:!ru",
        ] {
            editor(text, &tags).unwrap();
        }
    }

    #[test]
    fn rejects_incomplete_or_invalid_values_without_echoing_input() {
        let tags = Tags::from(["ru".into()]);
        assert!(editor(" , , ", &tags).is_err());
        for text in [
            "192.168.",
            "300.1.1.1",
            "192.0.2.1/",
            "10.0.0.0/33",
            "10.0.0.0/+1",
            "::/129",
            "::/1/2",
            "::ffff:192.0.2.1/96",
            "example.org",
            "geosite:ru",
            "geoip:",
            "geoip:!",
            "geoip:ru@foo",
            "geoip:missing",
            "ext::ru",
            "ext-ip:missing.dat:ru",
            "ext:geoip.dat:",
        ] {
            let error = editor(&format!("::1, {text}"), &tags).unwrap_err().to_string();
            assert!(error.contains("№2"), "{text}");
            assert!(!error.contains(text), "{text}");
        }
    }

    #[test]
    fn only_enabled_conditions_in_the_active_advanced_profile_matter() {
        let mut settings = RoutingSettings::default();
        settings.profiles[0].rules.push(RouteRule { ips: "geoip:missing".into(), ports: "443".into(), ..Default::default() });
        let tags = Tags::new();
        profile(&settings, &tags).unwrap();
        settings.advanced = true;
        assert!(profile(&settings, &tags).is_err());
        settings.profiles.push(RouteProfile::default());
        settings.active_profile = 1;
        profile(&settings, &tags).unwrap();
        settings.active_profile = 0;
        settings.profiles[0].rules[0].enabled = false;
        profile(&settings, &tags).unwrap();
    }

    #[test]
    fn checks_merged_json_without_splitting_array_items_or_rewriting_rules() {
        let tags = Tags::from(["private".into()]);
        let valid = json!({"routing":{"rules":[
            {"ip": "192.0.2.0/24, ::1", "source": ["geoip:private"], "localIP": ["127.0.0.1"]},
            {"domain": ["geosite:ru"], "port": "443"}
        ]}});
        config(&valid, Some(&tags)).unwrap();
        for bad in [
            json!({"ip":["::1", "192.0.2.1,192.0.2.2"]}),
            json!({"sourceIP":["bad"]}),
            json!({"source":"::/130"}),
            json!({"localIp":[42]}),
            json!({"ip":"geoip:missing"}),
            json!({"ip":{}}),
            json!({"IP":[""]}),
        ] {
            let cfg = json!({"routing":{"rules":[{"port":"53"},bad]}});
            let error = config(&cfg, Some(&tags)).unwrap_err().to_string();
            assert!(error.contains("правило №2"), "{error}");
        }
    }
}
