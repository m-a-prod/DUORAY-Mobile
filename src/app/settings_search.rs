//! Search destinations, including controls on the separate routing tab.
//! Only public labels and keywords go in the index, never user settings.

use slint::{ModelRc, VecModel};

use crate::{Actions, SettingsHit};

// Each target identifies a control or group to reveal in the Slint page.
// Keep dependent controls searchable even if their parent switch is off.
type Topic = (&'static str, &'static str, &'static str);
const SECTIONS: &[(i32, &str, &[Topic])] = &[
    (1, "Подключение", &[
        ("mode", "Режим работы", "vpn впн прокси proxy socks5 http"),
        ("proxy", "Параметры прокси", "порт socks5 http логин и пароль новый скопировать адрес хотспот hotspot доступ через точку доступа раздача разрешение локальной сети"),
        ("ip", "IPv6", "ipv4 ip версия протокола туннель"),
        ("mtu", "MTU туннеля", "мту размер пакета байт vpn впн"),
        ("kill", "Kill switch", "killswitch киллсвитч килл свитч кил свитч защита при обрыве vpn блокировать интернет"),
        ("always", "Постоянный VPN", "постоянная впн always on alwayson android после перезагрузки блокировать соединения без vpn"),
    ]),
    (2, "Автоподключение и фон", &[
        ("boot", "При запуске DUORAY", "автозапуск приложения подключаться автоматически последний сервер"),
        ("wifi", "VPN без Wi‑Fi", "подключение подключаться wifi вайфай мобильная сеть переключение отключать на wi fi"),
        ("live", "Живой пинг", "live ping проверка задержки сервера"),
        ("reserve", "Держать подключение", "задержка смены сервера резерв резервный сервер переподключение переключать через сбой обрыв failover"),
        ("battery", "Работа в фоне", "разрешения батарея батареи энергосбережение ограничения аккумулятор android"),
        ("autostart", "Автозапуск в системе", "запуск разрешения прошивка xiaomi huawei honor autostart"),
    ]),
    (3, "Серверы и пинг", &[
        ("switch", "Сразу менять сервер", "смена переключаться при выборе сервера"),
        ("sort", "Сортировать по пингу", "сортировка порядок задержка ping"),
        ("method", "Метод проверки пинга", "ping http get head tcp icmp задержка"),
        ("url", "Адрес проверки", "ping http url ссылка сайт"),
        ("ping-mode", "Режим проверки", "ping http default double keepalive keep alive запросы"),
        ("threads", "Потоки проверки", "потоков на wi fi wifi вайфай мобильной сети одновременно"),
        ("timeout", "Таймаут", "тайм аут timeout ping время ожидания"),
    ]),
    (4, "Подписки", &[
        ("hwid", "Отправлять HWID и данные устройства", "хвид идентификатор модель ос заголовки x hwid user agent"),
        ("happ", "Happ Spoof", "хапп спуф другое устройство новые id android ios windows macos user agent"),
        ("alarm", "Точные будильники", "обновление подписок по расписанию расписание автообновление фон разрешения doze"),
    ]),
    (5, "Оформление", &[
        ("theme", "Тема", "темы цвет как в системе тёмная светлая графитовая oled чёрная catppuccin коралловая tokyo night dracula nord one dark gruvbox rosé pine матрица"),
        ("size", "Размер текста", "шрифта масштаб увеличить уменьшить"),
        ("type", "Показывать тип сервера", "протокол"),
        ("notifications", "Уведомления", "свернуть уведомление закреплять в шторке скорость в фоне трафик live update строка состояния"),
        ("widgets", "Виджеты", "виджет widget главный экран рабочий стол кнопка подключение подробно избранное"),
    ]),
    (6, "Ядро Xray", &[
        ("version", "Версия ядра Xray", "выбрать сменить скачать обновить встроенное xray core иксрей требования подписки к ядру совместимость релизы"),
        ("watch", "Контроль ядра", "автоперезапуск перезапуск зависание watchdog"),
        ("ram", "Лимит памяти Xray", "ограничение память оперативная озу мб ram"),
        ("journal", "Журнал Xray", "лог логи log ошибки диагностика"),
    ]),
    (7, "О приложении", &[
        ("updates", "Обновления DUORAY", "что нового обновление проверить сейчас проверять автообновление скачивать по мобильной сети мобильная сеть загрузка версия update"),
        ("reports", "Отчёты об ошибках", "отправлять отчёт диагностика телеметрия конфиденциальность"),
        ("about", "О приложении", "duoray версия разработчик сайт telegram телеграм поддержка dualizm исходный код github лицензия gpl"),
    ]),
    (8, "Приложения", &[
        ("apps", "Обход VPN для приложений", "исключить исключения приложения через vpn все кроме выбранных только выбранные напрямую мимо раздельное туннелирование split tunneling"),
        ("auto", "Android Auto", "андроид авто андроидавто androidauto com google android projection gearhead обход"),
        ("hidden", "Системные и скрытые", "процессы службы пакеты без значка"),
    ]),
    (9, "Маршрутизация", &[
        ("advanced", "Продвинутая маршрутизация", "расширенные настройки профили правила"),
        ("simple", "Российские сайты", "напрямую россия ru рф su банки госуслуги"),
        ("simple", "Белый список", "напрямую белые списки операторов whitelist"),
        ("simple", "Локальная сеть", "напрямую локальная сеть роутер принтер lan nas"),
        ("portal", "Вход в публичный Wi-Fi", "wifi вайфай авторизация метро кафе портал captive portal"),
        ("profiles", "Профили и правила", "новый профиль название профиля добавить правило правила подписки остальной трафик блокировать стратегия доменов domainstrategy asis ipifnonmatch ipondemand ip cidr порты tcp udp"),
        ("geo", "Geo-базы и списки", "обновить базы поиск geoip dat geosite гео списки адреса"),
        ("network", "Сервер по сети", "свой сервер для wi fi wifi вайфай мобильной сети ssid геолокация местоположение"),
    ]),
    (10, "Поддержка", &[
        ("report", "Сообщить о проблеме", "обратная связь код отчёта отправить ошибку поддержка"),
    ]),
];

fn normalize(text: &str) -> String {
    text.to_lowercase().replace('ё', "е").split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ")
}

struct Entry {
    hit: SettingsHit,
    title: String,
    terms: String,
}

fn index() -> Vec<Entry> {
    let mut entries = Vec::new();
    for &(section, name, topics) in SECTIONS {
        for &(target, title, aliases) in topics {
            entries.push(Entry {
                hit: SettingsHit { title: title.into(), section, target: target.into() },
                title: normalize(title),
                terms: normalize(&format!("{title} {aliases} {name}")),
            });
        }
    }
    entries
}

fn search(entries: &[Entry], query: &str) -> Vec<SettingsHit> {
    let query = normalize(query);
    if query.is_empty() {
        return Vec::new();
    }
    // Prefer a visible title to a synonym. Ties follow the order in Settings.
    let mut hits: Vec<_> = entries.iter()
        .filter(|e| query.split_whitespace().all(|word| e.terms.contains(word)))
        .collect();
    hits.sort_by_key(|e| (e.title != query, !e.title.starts_with(&query), !e.title.contains(&query), !e.terms.contains(&query)));
    hits.into_iter().map(|e| e.hit.clone()).collect()
}

pub(super) fn wire(actions: &Actions) {
    let entries = index();
    actions.on_search_settings(move |query| ModelRc::new(VecModel::from(search(&entries, &query))));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_open_the_right_destinations() {
        let entries = index();
        for (query, section, target) in [
            ("  мТу ", 1, "mtu"),
            ("vpn MTU", 1, "mtu"),
            ("kill-switch", 1, "kill"),
            ("задержка смены", 2, "reserve"),
            ("сразу менять", 3, "switch"),
            ("  KeepAlive", 3, "ping-mode"),
            ("HWID", 4, "hwid"),
            ("видж", 5, "widgets"),
            ("xray логи", 6, "journal"),
            ("отчеты", 7, "reports"),
            ("что нового", 7, "updates"),
            ("обход", 8, "apps"),
            ("скрытые", 8, "hidden"),
            ("Android Auto", 8, "auto"),
            ("андроид   Авто", 8, "auto"),
            ("com.google.android.projection.gearhead", 8, "auto"),
            ("Wi‑Fi публичный", 9, "portal"),
            ("geoip.dat", 9, "geo"),
            ("код отчёта", 10, "report"),
        ] {
            let results = search(&entries, query);
            let hit = results.first().unwrap_or_else(|| panic!("no matches for {query}"));
            assert_eq!((hit.section, hit.target.as_str()), (section, target), "{query}");
        }
    }

    #[test]
    fn all_titles_are_searchable_and_unrelated_terms_do_not_match() {
        let entries = index();
        for entry in &entries {
            let hits = search(&entries, &entry.title);
            assert_eq!(hits[0].title, entry.hit.title);
        }
        for query in ["", "  ", "…", "mtu виджеты"] {
            assert!(search(&entries, query).is_empty());
        }
    }
}
