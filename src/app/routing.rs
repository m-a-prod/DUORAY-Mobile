//! Routing profiles, rules and geo search. The same store format as the desktop.

use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use duoray_core::routing::{Action, RouteProfile, RouteRule, RoutingSettings};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use super::{App, later, with_app};
use crate::service;
use crate::{Actions, AppState, GeoRow, RuleRow};

const NETWORKS: [&str; 3] = ["", "tcp", "udp"];
const STRATEGIES: [&str; 4] = ["", "AsIs", "IPIfNonMatch", "IPOnDemand"];

fn active_profile(settings: &mut RoutingSettings) -> &mut RouteProfile {
    if settings.profiles.is_empty() {
        settings.profiles.push(RouteProfile::default());
    }
    let index = settings.active_profile.min(settings.profiles.len() - 1);
    settings.active_profile = index;
    &mut settings.profiles[index]
}

fn compact(text: &str) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() > 120 {
        format!("{}…", text.chars().take(119).collect::<String>())
    } else {
        text
    }
}

fn rule_row(rule: &RouteRule) -> RuleRow {
    let mut summary = Vec::new();
    if !rule.domains.trim().is_empty() {
        summary.push(format!("Сайты: {}", compact(&rule.domains)));
    }
    if !rule.ips.trim().is_empty() {
        summary.push(format!("IP: {}", compact(&rule.ips)));
    }
    if !rule.ports.trim().is_empty() {
        summary.push(format!("Порты: {}", compact(&rule.ports)));
    }
    if !rule.network.is_empty() {
        summary.push(rule.network.to_uppercase());
    }
    RuleRow {
        enabled: rule.enabled,
        action: Action::ALL.iter().position(|action| *action == rule.action).unwrap_or_default() as i32,
        action_title: rule.action.title().into(),
        summary: if summary.is_empty() { "Нет условий, правило не применяется".into() } else { summary.join(" · ").into() },
        domains: rule.domains.as_str().into(),
        ips: rule.ips.as_str().into(),
        ports: rule.ports.as_str().into(),
        network: NETWORKS.iter().position(|network| *network == rule.network).unwrap_or_default() as i32,
    }
}

fn rule_of(row: &RuleRow) -> RouteRule {
    RouteRule {
        enabled: row.enabled,
        action: Action::ALL.get(row.action as usize).copied().unwrap_or_default(),
        domains: row.domains.to_string(),
        ips: row.ips.to_string(),
        ports: row.ports.to_string(),
        network: NETWORKS.get(row.network as usize).copied().unwrap_or_default().to_string(),
    }
}

impl App {
    pub(super) fn render_routing(&self) {
        let Some(ui) = self.ui() else { return };
        let state = ui.global::<AppState>();
        let settings = &self.store.settings.routing;
        state.set_routing_advanced(settings.advanced);
        let names = settings.profiles.iter().map(|profile| profile.name.as_str().into()).collect::<Vec<_>>();
        state.set_routing_profiles(ModelRc::new(VecModel::from(names)));
        let index = settings.active_profile.min(settings.profiles.len().saturating_sub(1));
        state.set_routing_profile_index(index as i32);
        let profile = settings.profile().cloned().unwrap_or_default();
        state.set_routing_profile_name(profile.name.as_str().into());
        state.set_routing_default_action(Action::ALL.iter().position(|action| *action == profile.default_action).unwrap_or_default() as i32);
        state.set_routing_keep_panel(profile.keep_panel_rules);
        state.set_routing_domain_strategy(STRATEGIES.iter().position(|strategy| *strategy == profile.domain_strategy).unwrap_or_default() as i32);
        let rules = profile.rules.iter().map(rule_row).collect::<Vec<_>>();
        state.set_routing_rules(ModelRc::new(VecModel::from(rules)));
        state.set_routing_geo_status(crate::geo::status(&self.host, None).into());
    }

    /// Saves immediately; applies after a pause, not once per typed character.
    fn edit_routing(&mut self, edit: impl FnOnce(&mut RoutingSettings)) {
        let before = duoray_core::routing::route_private_in_tun(&self.store.settings.routing);
        edit(&mut self.store.settings.routing);
        self.routing_rebuild_pending |= before != duoray_core::routing::route_private_in_tun(&self.store.settings.routing);
        self.save_store();
        self.routing_apply_timer.start(slint::TimerMode::SingleShot, Duration::from_secs(1), || {
            with_app(|app| {
                let rebuild = std::mem::take(&mut app.routing_rebuild_pending);
                if rebuild {
                    service::rebuild_tun("routing");
                } else {
                    service::reconnect();
                }
            })
        });
    }

    fn render_rule_rows(&self) {
        let Some(ui) = self.ui() else { return };
        let rules = self.store.settings.routing.profile().cloned().unwrap_or_default().rules;
        let rows = rules.iter().map(rule_row).collect::<Vec<_>>();
        ui.global::<AppState>().set_routing_rules(ModelRc::new(VecModel::from(rows)));
    }
}

/// Mirror Slint's TextInput display without writing the composition back
/// into the input. The cursor is a UTF-8 byte offset, including for IDNs.
fn visible_text(text: &str, preedit: &str, cursor: i32) -> String {
    let offset = text.floor_char_boundary(cursor.max(0) as usize);
    [&text[..offset], preedit, &text[offset..]].concat()
}

pub(super) fn wire(actions: &Actions) {
    actions.on_composed_text(|text, preedit, cursor| visible_text(&text, &preedit, cursor).into());
    actions.on_routing_ip_error(|text| {
        let tags = if text.contains("geoip:") || text.contains("geoip.dat:") {
            service::host().map(|host| crate::geo::ip_tags(&host.geo_assets())).unwrap_or_default()
        } else {
            Default::default()
        };
        crate::route_ip::editor(&text, &tags).err().map(|e| e.to_string().into()).unwrap_or_default()
    });
    actions.on_set_routing_advanced(|on| {
        with_app(|app| {
            app.edit_routing(|settings| settings.advanced = on);
            app.render_routing();
        })
    });
    actions.on_routing_select_profile(|index| {
        with_app(|app| {
            app.edit_routing(|settings| {
                settings.active_profile = (index.max(0) as usize).min(settings.profiles.len().saturating_sub(1));
            });
            app.render_routing();
        })
    });
    actions.on_routing_add_profile(|| {
        with_app(|app| {
            app.edit_routing(|settings| {
                let number = settings.profiles.len() + 1;
                settings.profiles.push(RouteProfile { name: format!("Профиль {number}"), ..Default::default() });
                settings.active_profile = settings.profiles.len() - 1;
            });
            app.render_routing();
        })
    });
    actions.on_routing_remove_profile(|| {
        with_app(|app| {
            app.edit_routing(|settings| {
                if settings.profiles.len() > 1 {
                    let index = settings.active_profile.min(settings.profiles.len() - 1);
                    settings.profiles.remove(index);
                    settings.active_profile = index.saturating_sub(1);
                }
            });
            app.render_routing();
        })
    });
    actions.on_routing_profile_name(|text| {
        with_app(|app| {
            let name = text.trim().to_string();
            if name.is_empty() {
                return;
            }
            app.edit_routing(|settings| active_profile(settings).name = name);
            app.render_routing();
        })
    });
    actions.on_routing_default_action(|index| {
        with_app(|app| {
            let action = Action::ALL.get(index as usize).copied().unwrap_or_default();
            app.edit_routing(|settings| active_profile(settings).default_action = action);
        })
    });
    actions.on_routing_keep_panel(|on| {
        with_app(|app| app.edit_routing(|settings| active_profile(settings).keep_panel_rules = on));
    });
    actions.on_routing_domain_strategy(|index| {
        with_app(|app| {
            let strategy = STRATEGIES.get(index as usize).copied().unwrap_or_default().to_string();
            app.edit_routing(|settings| active_profile(settings).domain_strategy = strategy);
        })
    });
    actions.on_routing_add_rule(|| {
        with_app(|app| {
            app.edit_routing(|settings| active_profile(settings).rules.push(RouteRule::default()));
            app.render_rule_rows();
        })
    });
    actions.on_routing_rule_edited(|index, row| {
        with_app(|app| {
            let rule = rule_of(&row);
            let mut row = row;
            let display = rule_row(&rule);
            row.action_title = display.action_title;
            row.summary = display.summary;
            app.edit_routing(|settings| {
                if let Some(current) = active_profile(settings).rules.get_mut(index as usize) {
                    *current = rule;
                }
            });
            if let Some(ui) = app.ui() {
                let model = ui.global::<AppState>().get_routing_rules();
                if model.row_data(index as usize).as_ref() != Some(&row) {
                    model.set_row_data(index as usize, row);
                }
            }
        })
    });
    actions.on_routing_rule_removed(|index| {
        with_app(|app| {
            app.edit_routing(|settings| {
                let rules = &mut active_profile(settings).rules;
                if (index as usize) < rules.len() {
                    rules.remove(index as usize);
                }
            });
            app.render_rule_rows();
        })
    });
    actions.on_routing_rule_moved(|index, delta| {
        with_app(|app| {
            app.edit_routing(|settings| {
                let rules = &mut active_profile(settings).rules;
                let other = index as i64 + delta as i64;
                if index >= 0 && other >= 0 && (index as usize) < rules.len() && (other as usize) < rules.len() {
                    rules.swap(index as usize, other as usize);
                }
            });
            app.render_rule_rows();
        })
    });

    actions.on_routing_update_geo(|| {
        with_app(|app| {
            let Some(ui) = app.ui() else { return };
            let state = ui.global::<AppState>();
            if state.get_routing_geo_busy() {
                return;
            }
            state.set_routing_geo_busy(true);
            state.set_routing_geo_status("Обновление geoip, geosite и списков…".into());
            let host = app.host.clone();
            std::thread::spawn(move || {
                let result = crate::geo::update(&host, true);
                later(move |app| {
                    if let Some(ui) = app.ui() {
                        let state = ui.global::<AppState>();
                        state.set_routing_geo_busy(false);
                        let error = result.as_ref().err().map(|error| format!("{error:#}"));
                        state.set_routing_geo_status(crate::geo::status(&app.host, error).into());
                    }
                });
            });
        })
    });

    let generation = Arc::new(AtomicU64::new(0));
    let timer = Rc::new(slint::Timer::default());
    actions.on_routing_geo_search(move |query| {
        let current = generation.fetch_add(1, Ordering::Relaxed) + 1;
        let query = query.trim().to_string();
        if query.is_empty() {
            timer.stop();
        }
        with_app(|app| {
            let Some(ui) = app.ui() else { return };
            let state = ui.global::<AppState>();
            state.set_routing_geo_results(ModelRc::new(VecModel::from(Vec::<GeoRow>::new())));
            if query.is_empty() {
                state.set_routing_geo_search_status("".into());
                return;
            }
            state.set_routing_geo_search_status("Поиск…".into());
            let assets = app.host.geo_assets();
            let generation = generation.clone();
            let query_for_timer = query.clone();
            timer.start(slint::TimerMode::SingleShot, Duration::from_millis(200), move || {
                let query = query_for_timer.clone();
                let assets = assets.clone();
                let generation = generation.clone();
                std::thread::spawn(move || {
                    let result = crate::geo::search(&assets, &query);
                    later(move |app| {
                        if generation.load(Ordering::Relaxed) != current {
                            return;
                        }
                        let Some(ui) = app.ui() else { return };
                        let state = ui.global::<AppState>();
                        match result {
                            Ok(rows) => {
                                let count = rows.len();
                                let rows = rows
                                    .into_iter()
                                    .map(|m| GeoRow { source: m.source.into(), tag: m.tag.into(), value: m.value.into() })
                                    .collect::<Vec<_>>();
                                state.set_routing_geo_results(ModelRc::new(VecModel::from(rows)));
                                state.set_routing_geo_search_status(if count == 0 { "Ничего не найдено".into() } else { format!("Найдено: {count}").into() });
                            }
                            Err(error) => {
                                state.set_routing_geo_search_status(crate::diag::sanitize(&error.to_string()).into());
                            }
                        }
                    });
                });
            });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rule_keeps_ime_composition_at_the_cursor() {
        assert_eq!(visible_text("1.1.1.1", "2", 7), "1.1.1.12");
        assert_eq!(visible_text("192.0..1/24", "2", 6), "192.0.2.1/24");
        assert_eq!(visible_text("тест.", "рф", 9), "тест.рф");
        assert_eq!(visible_text("я", "а", 1), "ая");
        assert_eq!(visible_text("4", "43", i32::MAX), "443");
    }

    #[test]
    fn rule_row_round_trip_keeps_the_core_fields() {
        let rule = RouteRule {
            enabled: false,
            action: Action::Block,
            domains: "example.com\ngeosite:category-ru".into(),
            ips: "geoip:private, 192.168.1.0/24".into(),
            ports: "80,443".into(),
            network: "udp".into(),
        };
        let row = rule_row(&rule);
        assert_eq!(row.action_title, "Блокировать");
        assert!(row.summary.contains("Сайты:"));
        assert!(row.summary.contains("UDP"));
        assert_eq!(rule_of(&row), rule);
    }
}
