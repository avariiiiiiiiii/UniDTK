//! Pure data -> stable, individually routed typography cells.
//!
//! Direct Rust port of `modules/micrographics/ui/composition.js` plus pill-run grouping
//! and non-overlapping arrange-toolbar placement from `widget.js`.

use chrono::{Datelike, FixedOffset, TimeZone, Timelike};
use unidtk_mod_micrographics::{WeatherSnapshot, FRESH_FOR, LOCATION_FOR, PLACE_MIN_RADIUS_M};
use unidtk_shell::widget::{LocalTime, Placement};

use crate::glyphs;

/// Padding of a micrographics pill around its group run, in unscaled points.
pub const PILL_PAD_X: f32 = 7.0;
pub const PILL_PAD_Y: f32 = 3.0;

pub const SCALE_MIN: f32 = 0.55;
pub const SCALE_MAX: f32 = 3.0;

const MONTHS: [&str; 12] = ["ЯНВ", "ФЕВ", "МАР", "АПР", "МАЙ", "ИЮН", "ИЮЛ", "АВГ", "СЕН", "ОКТ", "НОЯ", "ДЕК"];
const DAYS: [&str; 7] = ["ВС", "ПН", "ВТ", "СР", "ЧТ", "ПТ", "СБ"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Style {
    Mechanical,
    Outline,
    Symbols,
}

impl Style {
    #[cfg(test)]
    pub const ALL: [Style; 3] = [Style::Mechanical, Style::Outline, Style::Symbols];

    pub fn parse(raw: Option<&str>) -> Style {
        match raw {
            Some("outline") => Style::Outline,
            Some("symbols") => Style::Symbols,
            _ => Style::Mechanical,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Style::Mechanical => "mechanical",
            Style::Outline => "outline",
            Style::Symbols => "symbols",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Style::Mechanical => "Механика",
            Style::Outline => "Контуры",
            Style::Symbols => "Символы",
        }
    }

    pub fn next(self) -> Style {
        match self {
            Style::Mechanical => Style::Outline,
            Style::Outline => Style::Symbols,
            Style::Symbols => Style::Mechanical,
        }
    }

    pub fn preferred_width(self, scale: f32) -> f32 {
        let base = match self {
            Style::Mechanical => 430.0,
            Style::Outline => 340.0,
            Style::Symbols => 290.0,
        };
        base * scale
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AtomKind {
    Val,
    Lbl,
    Chip,
    Outline,
    Disk,
    Burst,
    Off,
    Warning,
    Ic,
    Daytrack,
    Chance,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VolumeState {
    pub level: u8,
    pub muted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub id: String,
    pub group: String,
    pub kind: AtomKind,
    /// Display text (or percentage string for `Daytrack` / `Chance`). Empty for `Ic`.
    pub text: String,
    /// SVG glyph name for `Ic`.
    pub glyph: Option<&'static str>,
    /// Accessibility / provenance description (never triggers geometric relayout).
    pub title: String,
    pub secondary: bool,
    pub break_before: bool,
}

impl Token {
    pub fn is_symbol(&self) -> bool {
        self.kind == AtomKind::Ic
            || self.id.ends_with(":symbol")
            || self.id.ends_with(":thermometer")
            || self.id.ends_with(":wind-symbol")
            || self.id.ends_with(":pin")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Freshness {
    pub stale: bool,
    pub age: String,
}

pub fn freshness(weather: &WeatherSnapshot, now_unix: i64) -> Freshness {
    let valid = weather.observed_at > 0;
    let delta = if valid { now_unix - weather.observed_at as i64 } else { 0 };
    let minutes = valid.then(|| (delta.max(0) / 60) as u64);
    let age = match minutes {
        None => "время неизвестно".to_string(),
        Some(m) if m < 60 => format!("{m} мин"),
        Some(m) => {
            let h = m / 60;
            let rem = m % 60;
            if rem > 0 { format!("{h} ч {rem} мин") } else { format!("{h} ч") }
        }
    };
    let stale = weather.stale || !valid || delta > FRESH_FOR as i64;
    Freshness { stale, age }
}

fn weather_spec(code: u8) -> Option<(&'static str, &'static str)> {
    Some(match code {
        0 => ("ЯСНО", "clear"),
        1 => ("МАЛООБЛАЧНО", "partly"),
        2 => ("ПЕРЕМЕННАЯ ОБЛАЧНОСТЬ", "partly"),
        3 => ("ПАСМУРНО", "cloud"),
        45 => ("ТУМАН", "fog"),
        48 => ("ИЗМОРОЗЬ", "fog"),
        51 | 53 => ("МОРОСЬ", "drizzle"),
        55 => ("СИЛЬНАЯ МОРОСЬ", "drizzle"),
        56 | 57 => ("ЛЕДЯНАЯ МОРОСЬ", "sleet"),
        61 | 63 => ("ДОЖДЬ", "rain"),
        65 => ("СИЛЬНЫЙ ДОЖДЬ", "rain"),
        66 | 67 => ("ЛЕДЯНОЙ ДОЖДЬ", "sleet"),
        71 | 73 => ("СНЕГ", "snow"),
        75 => ("СИЛЬНЫЙ СНЕГ", "snow"),
        77 => ("СНЕЖНЫЕ ЗЁРНА", "sleet"),
        80 | 81 => ("ЛИВЕНЬ", "rain"),
        82 => ("СИЛЬНЫЙ ЛИВЕНЬ", "rain"),
        85 | 86 => ("СНЕЖНЫЙ ЗАРЯД", "snow"),
        95 => ("ГРОЗА", "thunder"),
        96 | 99 => ("ГРОЗА С ГРАДОМ", "thunder"),
        _ => return None,
    })
}

fn signed(value: i32) -> String {
    if value > 0 { format!("+{value}") } else { value.to_string() }
}

fn format_mm(total: f64) -> String {
    let rounded = (total * 10.0).round() / 10.0;
    if (rounded - rounded.round()).abs() < 1e-6 {
        format!("≈{} ММ", rounded.round() as i64)
    } else {
        format!("≈{} ММ", format!("{rounded:.1}").replace('.', ","))
    }
}

fn name_source(weather: &WeatherSnapshot) -> &'static str {
    match weather.location_name_provider.as_deref() {
        Some("bigdatacloud") => "Название: BigDataCloud.",
        Some("openstreetmap") => "Название: OpenStreetMap. © OpenStreetMap contributors.",
        Some("windows") => "",
        // A name cached before the provider was recorded came from the first provider.
        _ => "Название: BigDataCloud.",
    }
}

fn is_plausible_timezone(tz: &str) -> bool {
    if matches!(tz, "UTC" | "GMT") {
        return true;
    }
    let Some((area, rest)) = tz.split_once('/') else { return false };
    !rest.is_empty()
        && matches!(
            area,
            "Africa" | "America" | "Antarctica" | "Arctic" | "Asia" | "Atlantic" | "Australia" | "Europe" | "Indian" | "Pacific" | "Etc"
        )
}

#[derive(Clone, Copy)]
struct PlaceTime {
    offset: FixedOffset,
    today_ymd: (i32, u32, u32),
}

impl PlaceTime {
    fn from_weather(weather: &WeatherSnapshot, now: &LocalTime) -> Option<Self> {
        let tz = weather.timezone.as_deref()?;
        if !is_plausible_timezone(tz) {
            return None;
        }
        let secs = match weather.utc_offset_seconds {
            Some(off) => off,
            None if matches!(tz, "UTC" | "GMT" | "Etc/UTC" | "Etc/GMT") => 0,
            None => now.offset_secs,
        };
        let offset = FixedOffset::east_opt(secs)?;
        let dt = offset.timestamp_opt(now.unix_secs, 0).single()?;
        Some(PlaceTime { offset, today_ymd: (dt.year(), dt.month(), dt.day()) })
    }

    fn clock(&self, epoch: u64) -> Option<String> {
        let dt = self.offset.timestamp_opt(i64::try_from(epoch).ok()?, 0).single()?;
        Some(format!("{:02}:{:02}", dt.hour(), dt.minute()))
    }

    fn today(&self, epoch: u64) -> bool {
        if epoch == 0 {
            return false;
        }
        let Ok(secs) = i64::try_from(epoch) else { return false };
        let Some(dt) = self.offset.timestamp_opt(secs, 0).single() else { return false };
        (dt.year(), dt.month(), dt.day()) == self.today_ymd
    }

    fn weekday(&self, epoch: u64) -> Option<usize> {
        let dt = self.offset.timestamp_opt(i64::try_from(epoch).ok()?, 0).single()?;
        Some(dt.weekday().num_days_from_sunday() as usize)
    }
}

fn local_clock_hour(epoch: u64, offset_secs: i32) -> (String, bool, usize) {
    let offset = FixedOffset::east_opt(offset_secs).unwrap_or_else(|| FixedOffset::east_opt(0).expect("utc"));
    let secs = i64::try_from(epoch).unwrap_or(0);
    let dt = offset.timestamp_opt(secs, 0).single();
    match dt {
        Some(dt) => (format!("{:02}:00", dt.hour()), true, dt.weekday().num_days_from_sunday() as usize),
        None => ("00:00".into(), false, 0),
    }
}

fn is_secondary_group(group: &str) -> bool {
    matches!(
        group,
        "feels"
            | "wind"
            | "location"
            | "ip-location"
            | "geolocation"
            | "network"
            | "precipitation"
            | "precipitation-amount"
            | "sunrise"
            | "sunset"
            | "daylight"
    )
}

/// Builds the ordered token list from live state (`composition.js:buildTokens`).
pub fn build_tokens(
    now: &LocalTime,
    weather: Option<&WeatherSnapshot>,
    volume: Option<VolumeState>,
    online: bool,
    capabilities: &[&str],
    style: Style,
) -> Vec<Token> {
    let mut result: Vec<Token> = Vec::new();
    let method = weather.and_then(|w| w.location_method.as_deref());
    let approximate = matches!(method, Some("ip" | "coarse" | "default"))
        || weather.and_then(|w| w.accuracy_m).is_some_and(|a| a.is_finite() && a > PLACE_MIN_RADIUS_M);
    // The desktop names the system that gave the fix. The native half is compiled per platform
    // (`r[modules.vertical-slice]`), so an Android tablet must not describe a geolocation
    // subsystem it does not have: the tablet's location comes from `LocationManager`, and its
    // accessibility text and tooltips are read aloud.
    let os = if cfg!(target_os = "android") { "Android" } else { "Windows" };
    let positioning = match method {
        Some("ip") => format!("Оценка {os} по сети"),
        Some("coarse") => format!("Приблизительное место {os}"),
        Some("default") => format!("Место задано в {os}"),
        Some("wifi") => format!("Место {os} по Wi-Fi"),
        Some("cellular") => format!("Место {os} по сотовой сети"),
        Some("satellite") => format!("Место {os} по спутникам"),
        _ => format!("Местоположение {os}"),
    };
    let accuracy = weather
        .and_then(|w| w.accuracy_m)
        .filter(|a| a.is_finite())
        .map(|a| format!(" Заявленная точность: {} м.", a.round() as i64))
        .unwrap_or_default();

    let chip = match style {
        Style::Outline => AtomKind::Outline,
        Style::Symbols => AtomKind::Lbl,
        Style::Mechanical => AtomKind::Chip,
    };

    let push_text = |list: &mut Vec<Token>, id: String, group: &str, kind: AtomKind, text: String, title: String| {
        list.push(Token {
            id,
            group: group.to_string(),
            kind,
            text,
            glyph: None,
            title,
            secondary: is_secondary_group(group),
            break_before: false,
        });
    };
    let push_ic = |list: &mut Vec<Token>, id: String, group: &str, glyph: &'static str, title: String| {
        list.push(Token {
            id,
            group: group.to_string(),
            kind: AtomKind::Ic,
            text: String::new(),
            glyph: Some(glyph),
            title,
            secondary: is_secondary_group(group),
            break_before: false,
        });
    };

    if !capabilities.contains(&"date") {
        let day_idx = (now.weekday as usize) % 7;
        let month_idx = now.month.saturating_sub(1).min(11) as usize;
        push_text(
            &mut result,
            "date:weekday".into(),
            "date",
            if style == Style::Symbols { AtomKind::Outline } else { AtomKind::Lbl },
            DAYS[day_idx].into(),
            String::new(),
        );
        push_text(
            &mut result,
            "date:day".into(),
            "date",
            if style == Style::Symbols { AtomKind::Disk } else { chip },
            now.day.to_string(),
            String::new(),
        );
        push_text(
            &mut result,
            "date:month".into(),
            "date",
            AtomKind::Outline,
            MONTHS[month_idx].into(),
            String::new(),
        );
    }

    if !capabilities.contains(&"time") {
        push_text(
            &mut result,
            "time:clock".into(),
            "time",
            AtomKind::Val,
            format!("{:02}:{:02}", now.h, now.m),
            String::new(),
        );
        if now.is_dst {
            push_text(&mut result, "time:dst".into(), "time", AtomKind::Burst, "DST".into(), String::new());
        }
    }

    if let Some(w) = weather {
        if w.weather_available {
            if let Some(temp_c) = w.temp_c {
                let f = freshness(w, now.unix_secs);
                let source = format!("{positioning}.{accuracy} Обновлено {} назад. Open-Meteo.", f.age);
                if f.stale {
                    push_text(&mut result, "weather:stale".into(), "freshness", AtomKind::Warning, format!("УСТАРЕЛО · {}", f.age), source.clone());
                }
                push_ic(&mut result, "weather:thermometer".into(), "temperature", "thermometer", source.clone());
                push_text(
                    &mut result,
                    "weather:temperature".into(),
                    "temperature",
                    if f.stale { AtomKind::Off } else { AtomKind::Val },
                    format!("{}°C", signed(temp_c)),
                    source.clone(),
                );

                let spec = w.code.and_then(weather_spec);
                let mut glyph = spec.map(|(_, g)| g);
                if glyph == Some("clear") && w.is_day == Some(false) {
                    glyph = Some("moon");
                }
                if glyph == Some("partly") && w.is_day == Some(false) {
                    glyph = Some("partly-night");
                }
                if let Some(g) = glyph {
                    push_ic(&mut result, "weather:symbol".into(), "condition", g, source.clone());
                }
                let label = if glyph == Some("moon") {
                    "ЯСНАЯ НОЧЬ"
                } else {
                    spec.map(|(l, _)| l).unwrap_or("ПОГОДА НЕИЗВЕСТНА")
                };
                for (i, word) in label.split(' ').enumerate() {
                    push_text(&mut result, format!("weather:label:{i}"), "condition", chip, word.into(), source.clone());
                }

                push_ic(&mut result, "weather:feels-label".into(), "feels", "feels", format!("Ощущаемая температура. {source}"));
                let feels_text = match w.feels_c {
                    Some(c) => format!("{}°C", signed(c)),
                    None => "НЕТ ДАННЫХ".into(),
                };
                push_text(
                    &mut result,
                    "weather:feels".into(),
                    "feels",
                    if f.stale { AtomKind::Off } else { AtomKind::Val },
                    feels_text,
                    source.clone(),
                );

                push_ic(&mut result, "weather:wind-symbol".into(), "wind", "wind", source.clone());
                let wind_text = match w.wind_kmh {
                    Some(kmh) => format!("{kmh} км/ч"),
                    None => "НЕТ ДАННЫХ".into(),
                };
                push_text(
                    &mut result,
                    "weather:wind".into(),
                    "wind",
                    if f.stale { AtomKind::Off } else { AtomKind::Val },
                    wind_text,
                    format!("Ветер. {source}"),
                );
            }

            // Forecast and solar tokens (`weather.weatherAvailable`)
            let f = freshness(w, now.unix_secs);
            let second = now.unix_secs.max(0) as u64;
            let source = "Open-Meteo. Прогноз трёх ближайших часовых интервалов; первый интервал уже идёт. Вероятность — максимум отдельного часа, объём приблизительный.";
            let hours: Vec<_> = w
                .precipitation_forecast
                .iter()
                .filter(|h| h.at > second && h.at <= second.saturating_add(10_800))
                .take(3)
                .collect();
            let complete = hours.len() == 3 && hours.windows(2).all(|pair| pair[1].at == pair[0].at + 3600);
            let probabilities = complete && hours.iter().all(|h| h.probability.is_some_and(|p| p <= 100));
            let amounts = complete && hours.iter().all(|h| h.amount_mm.is_some_and(|a| a.is_finite() && a >= 0.0));
            let local = PlaceTime::from_weather(w, now);

            push_ic(&mut result, "forecast:symbol".into(), "precipitation", "rain", source.into());
            if complete {
                let start_sec = hours[0].at.saturating_sub(3600);
                let end_sec = hours[2].at;
                let (start_time, end_time, is_today, start_wd) = match local {
                    Some(pt) => (
                        pt.clock(start_sec).unwrap_or_else(|| "00:00".into()),
                        pt.clock(end_sec).unwrap_or_else(|| "00:00".into()),
                        pt.today(start_sec),
                        pt.weekday(start_sec).unwrap_or(0),
                    ),
                    None => {
                        let (st, _, wd) = local_clock_hour(start_sec, now.offset_secs);
                        let (et, _, _) = local_clock_hour(end_sec, now.offset_secs);
                        let today = FixedOffset::east_opt(now.offset_secs)
                            .and_then(|off| off.timestamp_opt(start_sec as i64, 0).single())
                            .is_some_and(|d| d.year() == now.year && d.month() == now.month && d.day() == now.day);
                        (st, et, today, wd)
                    }
                };
                let date_prefix = if is_today { String::new() } else { format!("{} ", DAYS[start_wd % 7]) };
                let window_str = format!("{date_prefix}{start_time}–{end_time}");
                push_text(
                    &mut result,
                    "forecast:window".into(),
                    "precipitation",
                    AtomKind::Outline,
                    window_str.clone(),
                    format!("Интервал прогноза осадков: {window_str} (по времени места)"),
                );
            }
            let chance_text = if probabilities {
                let max_p = hours.iter().filter_map(|h| h.probability).max().unwrap_or(0);
                format!("{max_p}%")
            } else if f.stale {
                "--%".into()
            } else {
                "НЕТ ДАННЫХ".into()
            };
            push_text(
                &mut result,
                "forecast:chance".into(),
                "precipitation",
                if f.stale || !probabilities { AtomKind::Off } else { AtomKind::Chance },
                chance_text,
                source.into(),
            );
            let amount_text = if amounts {
                let total: f64 = hours.iter().filter_map(|h| h.amount_mm).sum();
                format_mm(total)
            } else if f.stale {
                "ОЖИДАНИЕ ОБНОВЛЕНИЯ".into()
            } else {
                "ОБЪЁМ НЕДОСТУПЕН".into()
            };
            push_text(
                &mut result,
                "forecast:amount".into(),
                "precipitation-amount",
                if f.stale || !amounts { AtomKind::Off } else { AtomKind::Lbl },
                amount_text,
                source.into(),
            );

            let (rise, set) = (w.sunrise_at, w.sunset_at);
            let has_solar = matches!((rise, set), (Some(r), Some(s)) if r > 0 && s > r);
            let is_today_solar = match (has_solar, local, rise, set) {
                (true, Some(pt), Some(r), Some(s)) => pt.today(r) && pt.today(s),
                _ => false,
            };
            let solar_source = "Восход и закат по времени места. Расчёт Open-Meteo.";
            push_ic(&mut result, "sun:rise-label".into(), "sunrise", "sunrise", format!("Восход. {solar_source}"));
            let rise_text = match (has_solar, local, rise) {
                (true, Some(pt), Some(r)) => pt.clock(r).unwrap_or_else(|| "НЕТ ДАННЫХ".into()),
                _ => "НЕТ ДАННЫХ".into(),
            };
            push_text(
                &mut result,
                "sun:rise".into(),
                "sunrise",
                if is_today_solar && !f.stale { AtomKind::Lbl } else { AtomKind::Off },
                rise_text,
                solar_source.into(),
            );
            push_ic(&mut result, "sun:set-label".into(), "sunset", "sunset", format!("Закат. {solar_source}"));
            let set_text = match (has_solar, local, set) {
                (true, Some(pt), Some(s)) => pt.clock(s).unwrap_or_else(|| "НЕТ ДАННЫХ".into()),
                _ => "НЕТ ДАННЫХ".into(),
            };
            push_text(
                &mut result,
                "sun:set".into(),
                "sunset",
                if is_today_solar && !f.stale { AtomKind::Lbl } else { AtomKind::Off },
                set_text,
                solar_source.into(),
            );
            let duration_min = w
                .daylight_seconds
                .filter(|&d| d <= 86_400)
                .map(|d| ((d as f64) / 60.0).round() as u32);
            push_ic(&mut result, "sun:duration-symbol".into(), "daylight", "daylength", format!("Длительность светового дня. {solar_source}"));
            let dur_text = match duration_min {
                Some(m) => format!("{}ч {}м", m / 60, m % 60),
                None => "НЕТ ДАННЫХ".into(),
            };
            push_text(
                &mut result,
                "sun:duration".into(),
                "daylight",
                if is_today_solar && !f.stale { AtomKind::Lbl } else { AtomKind::Off },
                dur_text,
                format!("Длительность светового дня. {solar_source}"),
            );
            if is_today_solar {
                if let (Some(r), Some(s)) = (rise, set) {
                    let frac = ((now.unix_secs as f64 - r as f64) / (s - r) as f64).clamp(0.0, 1.0);
                    let pct = (frac * 100.0).floor() as u32;
                    push_text(
                        &mut result,
                        "sun:progress".into(),
                        "daylight",
                        AtomKind::Daytrack,
                        pct.to_string(),
                        "Ход светового дня от восхода до заката.".into(),
                    );
                }
            }
        }

        if !matches!(w.location_status.as_str(), "available" | "retrying") {
            let status_text = match w.location_status.as_str() {
                "permission-required" => "РАЗРЕШИ ГЕОЛОКАЦИЮ",
                "requesting" => "ОПРЕДЕЛЯЮ МЕСТО",
                "denied" => "ГЕОЛОКАЦИЯ ОТКЛЮЧЕНА",
                "unavailable" => "МЕСТО НЕДОСТУПНО",
                _ => "ОПРЕДЕЛЯЮ МЕСТО",
            };
            push_text(
                &mut result,
                "geo:status".into(),
                "geolocation",
                AtomKind::Outline,
                status_text.into(),
                "Погода использует геолокацию Windows. Открой режим редактирования и нажми «Определить место». Доступ к местоположению управляется в Параметрах Windows.".into(),
            );
        }
        if w.location_status == "available" && !w.weather_available {
            push_text(
                &mut result,
                "geo:weather-unavailable".into(),
                "geolocation",
                AtomKind::Outline,
                "ПОГОДА НЕДОСТУПНА".into(),
                "Windows определила местоположение, но погодный сервис пока не ответил. Обновление повторится автоматически.".into(),
            );
        }
        if w.location_source.as_deref() == Some("windows")
            || w.location_name_status == "available"
            || !w.location.is_empty()
        {
            let place_text = if !w.location.is_empty() {
                w.location.as_str()
            } else if w.location_name_status == "resolving" {
                "ОПРЕДЕЛЯЮ НАЗВАНИЕ"
            } else {
                "НАЗВАНИЕ МЕСТА НЕДОСТУПНО"
            };
            let suffix = if method == Some("default") {
                String::new()
            } else {
                let ns = name_source(w);
                if ns.is_empty() { String::new() } else { format!(" {ns}") }
            };
            let source = format!("{positioning}.{accuracy}{suffix}");
            push_ic(&mut result, "geo:pin".into(), "location", "pin", source.clone());
            push_text(
                &mut result,
                "geo:place".into(),
                "location",
                AtomKind::Lbl,
                format!("{}{place_text}", if approximate { "≈ " } else { "" }),
                source.clone(),
            );
            if method == Some("ip") {
                push_ic(&mut result, "geo:method".into(), "location", "signal", source);
            }
        }
        if let Some(ip) = &w.ip_location {
            let ip_stale = ip.stale || ip.resolved_at == 0 || (now.unix_secs - ip.resolved_at as i64) > LOCATION_FOR as i64;
            let place_join: String = [ip.city.as_str(), ip.country.as_str()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", ");
            let source = format!(
                "{place_join}. Местоположение выхода в интернет по IP{}.",
                if ip_stale { ". Данные устарели" } else { "" }
            );
            push_ic(&mut result, "ip:symbol".into(), "ip-location", "signal", source.clone());
            let label = if !ip.city.is_empty() {
                ip.city.as_str()
            } else if !ip.country.is_empty() {
                ip.country.as_str()
            } else {
                "IP"
            };
            for (i, word) in label.split_whitespace().enumerate() {
                push_text(&mut result, format!("ip:location:{i}"), "ip-location", AtomKind::Lbl, word.into(), source.clone());
            }
            push_text(
                &mut result,
                "ip:source".into(),
                "ip-location",
                AtomKind::Outline,
                if ip_stale { "IP · УСТАРЕЛ" } else { "IP" }.into(),
                source,
            );
        }
    } else {
        // Not one observation has arrived yet: the module is still starting, or its backend never
        // answered (`weather_current` errors until the first snapshot exists). Saying nothing here
        // left a bare date that read as the whole panel — on the tablet that was `СР 30 ДЕК` and
        // nothing else, with no hint that weather was still coming. The empty state says so, and
        // the module's own `weather-update` event replaces it as soon as an observation lands.
        push_text(
            &mut result,
            "geo:status".into(),
            "geolocation",
            AtomKind::Outline,
            "ПОГОДА ЗАГРУЖАЕТСЯ".into(),
            "Первое наблюдение ещё не пришло: панель обновится сама.".into(),
        );
    }

    if !online {
        push_ic(&mut result, "network:symbol".into(), "network", "offline", "Система сообщает отсутствие сетевого подключения".into());
        push_text(&mut result, "network:offline".into(), "network", AtomKind::Warning, "НЕТ ПОДКЛЮЧЕНИЯ".into(), String::new());
    }

    if let Some(vol) = volume {
        if !capabilities.contains(&"system-volume") {
            push_ic(
                &mut result,
                "volume:symbol".into(),
                "volume",
                if vol.muted { "mute" } else { "volume" },
                "Системная громкость".into(),
            );
            push_text(
                &mut result,
                "volume:level".into(),
                "volume",
                if vol.muted { AtomKind::Outline } else { AtomKind::Val },
                if vol.muted { "ЗВУК ВЫКЛ".into() } else { format!("{}%", vol.level) },
                "Системная громкость".into(),
            );
        }
    }

    // Compute `break_before` (mirrors `composition.js:168-171`).
    let first_of_group = |group: &str, list: &[Token]| -> Option<String> {
        list.iter().find(|t| t.group == group).map(|t| t.id.clone())
    };
    let first_cond = first_of_group("condition", &result);
    let first_wind = first_of_group("wind", &result);
    let first_vol = first_of_group("volume", &result);
    for token in &mut result {
        token.break_before = matches!(
            token.id.as_str(),
            "weather:thermometer" | "weather:feels-label" | "ip:symbol" | "geo:status" | "weather:stale"
        ) || (style != Style::Mechanical
            && ((token.group == "condition" && first_cond.as_deref() == Some(token.id.as_str()))
                || (token.group == "wind" && first_wind.as_deref() == Some(token.id.as_str()))
                || (token.group == "volume" && first_vol.as_deref() == Some(token.id.as_str()))));
    }

    result
}

/// Accessible summary text for the grid (`widget.js:252-257`).
pub fn accessible_label(tokens: &[Token]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for s in tokens {
        let spoken = if s.id == "geo:pin" {
            s.title.clone()
        } else if s.id == "forecast:chance" {
            format!("Максимальная вероятность отдельного часа: до {}", s.text)
        } else if s.kind == AtomKind::Daytrack {
            format!("Ход светового дня {}%", s.text)
        } else if !s.text.is_empty() {
            s.text.clone()
        } else if let Some(g) = s.glyph {
            glyphs::spoken_glyph(g).to_string()
        } else {
            String::new()
        };
        if !spoken.is_empty() {
            parts.push(spoken);
        }
    }
    for s in tokens {
        if s.id != "geo:pin" && !s.title.is_empty() {
            parts.push(s.title.clone());
        }
    }
    parts.join(" ")
}

// ─── Layout routing (`pack`, `flow`, `routeElements`) ────────────────────────

#[derive(Clone, Debug)]
pub struct ElementBox {
    pub token_idx: usize,
    pub id: String,
    pub group: String,
    pub is_symbol: bool,
    pub break_before: bool,
    pub w: f32,
    pub h: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlacedAtom {
    pub token_idx: usize,
    pub id: String,
    pub group: String,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayoutBox {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub candidate_w: Option<f32>,
    pub content_w: f32,
    pub content_h: f32,
    pub overflow: bool,
    pub overlay: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct RouteAnchor {
    pub x: f32,
    pub scale: f32,
    pub style: Style,
    pub pills: bool,
    pub previous: Option<LayoutBox>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RouteResult {
    pub placed: Vec<PlacedAtom>,
    pub layout: LayoutBox,
}

struct Packed {
    placed: Vec<PlacedAtom>,
    w: f32,
    h: f32,
}

fn pack(elements: &[ElementBox], width: f32, gap: f32, line_gap: f32) -> Option<Packed> {
    let mut placed: Vec<PlacedAtom> = Vec::with_capacity(elements.len());
    let mut x = 0.0_f32;
    let mut y = 0.0_f32;
    let mut row_height = 0.0_f32;
    let mut row_start = 0usize;

    let flush_row = |placed: &mut [PlacedAtom], row_start: &mut usize, x: &mut f32, y: &mut f32, row_height: &mut f32| {
        if *row_height > 0.0 {
            let rh = *row_height;
            for item in &mut placed[*row_start..] {
                item.y += (rh - item.h) / 2.0;
            }
            *y += rh + line_gap;
            *x = 0.0;
            *row_height = 0.0;
            *row_start = placed.len();
        }
    };

    for i in 0..elements.len() {
        let e = &elements[i];
        if e.w > width || e.w <= 0.0 || e.h <= 0.0 {
            return None;
        }
        if e.break_before {
            flush_row(&mut placed, &mut row_start, &mut x, &mut y, &mut row_height);
        }
        if i == 0 || e.group != elements[i - 1].group {
            let mut j = i;
            let mut group_w = 0.0_f32;
            let mut count = 0usize;
            while j < elements.len() && elements[j].group == e.group {
                group_w += elements[j].w;
                count += 1;
                j += 1;
            }
            if count > 1 {
                group_w += (count - 1) as f32 * gap;
            }
            if group_w <= width && x + group_w > width {
                flush_row(&mut placed, &mut row_start, &mut x, &mut y, &mut row_height);
            }
        }
        if x + e.w > width {
            flush_row(&mut placed, &mut row_start, &mut x, &mut y, &mut row_height);
        }
        placed.push(PlacedAtom {
            token_idx: e.token_idx,
            id: e.id.clone(),
            group: e.group.clone(),
            x,
            y,
            w: e.w,
            h: e.h,
        });
        x += e.w + gap;
        row_height = row_height.max(e.h);
    }
    // Center the last row without advancing `y` by `line_gap`.
    if row_height > 0.0 {
        for item in &mut placed[row_start..] {
            item.y += (row_height - item.h) / 2.0;
        }
    }
    let max_w = placed.iter().map(|e| e.x + e.w).fold(0.0_f32, f32::max);
    Some(Packed { placed, w: max_w, h: y + row_height })
}

fn rects_overlap(ax: f32, ay: f32, aw: f32, ah: f32, bx: f32, by: f32, bw: f32, bh: f32) -> bool {
    ax < bx + bw && ax + aw > bx && ay < by + bh && ay + ah > by
}

fn cut_intervals(free: &[(f32, f32)], cut_l: f32, cut_r: f32) -> Vec<(f32, f32)> {
    let mut out = Vec::with_capacity(free.len() + 1);
    for &(l, r) in free {
        if cut_l >= r || cut_r <= l {
            out.push((l, r));
        } else {
            let left_r = r.min(cut_l);
            if left_r > l {
                out.push((l, left_r));
            }
            let right_l = l.max(cut_r);
            if r > right_l {
                out.push((right_l, r));
            }
        }
    }
    out
}

fn flow(
    elements: &[ElementBox],
    start: (f32, f32),
    area: (f32, f32),
    docks: &[Placement],
    gap: f32,
    line_gap: f32,
    item_gap: f32,
    group_gap: f32,
) -> Option<RouteResult> {
    let mut placed: Vec<PlacedAtom> = Vec::with_capacity(elements.len());
    let mut pending: Vec<Vec<ElementBox>> = Vec::new();
    for e in elements {
        if pending.last().is_some_and(|g| g[0].group == e.group) {
            pending.last_mut().expect("last").push(e.clone());
        } else {
            pending.push(vec![e.clone()]);
        }
    }

    let mut y = start.1;
    let mut row_height = 0.0_f32;
    let mut row_start = 0usize;
    let mut first_row = true;

    let spans = |y: f32, height: f32, first_row: bool| -> Vec<(f32, f32)> {
        let mut free = vec![(if first_row { start.0.max(8.0) } else { 8.0 }, area.0 - 8.0)];
        for d in docks {
            if y + height <= d.y - gap || y >= d.y + d.h + gap {
                continue;
            }
            free = cut_intervals(&free, d.x - gap, d.x + d.w + gap);
        }
        free
    };

    let finish_row = |placed: &mut [PlacedAtom], row_start: &mut usize, y: &mut f32, row_height: &mut f32, first_row: &mut bool| {
        let rh = *row_height;
        let row_slice = &mut placed[*row_start..];
        for (l, r) in spans(*y, rh, *first_row) {
            let left_dock = docks
                .iter()
                .any(|d| *y + rh > d.y - gap && *y < d.y + d.h + gap && (l - (d.x + d.w + gap)).abs() < 0.01);
            if r >= area.0 - 8.0 || left_dock {
                continue;
            }
            let max_right = row_slice
                .iter()
                .filter(|e| e.x >= l - 0.01 && e.x + e.w <= r + 0.01)
                .map(|e| e.x + e.w)
                .fold(f32::NEG_INFINITY, f32::max);
            if max_right.is_finite() {
                let shift = (r - max_right).max(0.0);
                for e in row_slice.iter_mut() {
                    if e.x >= l - 0.01 && e.x + e.w <= r + 0.01 {
                        e.x += shift;
                    }
                }
            }
        }
        for e in row_slice.iter_mut() {
            e.y += (rh - e.h) / 2.0;
        }
        *y += rh + line_gap;
        *row_start = placed.len();
        *row_height = 0.0;
        *first_row = false;
    };

    while !pending.is_empty() && y < area.1 - 8.0 {
        let mut choice: Option<(usize, usize, f32, f32)> = None;
        for (i, group) in pending.iter().enumerate() {
            let gh = group.iter().map(|e| e.h).fold(0.0_f32, f32::max);
            let gw = group.iter().map(|e| e.w).sum::<f32>() + (group.len().saturating_sub(1)) as f32 * item_gap;
            let together = spans(y, row_height.max(gh), first_row).iter().any(|&(l, r)| r - l >= gw);
            let chunk_len = if together {
                group.len()
            } else {
                group.len().min(if group[0].is_symbol { 2 } else { 1 })
            };
            let chunk = &group[..chunk_len];
            let width = chunk.iter().map(|e| e.w).sum::<f32>() + (chunk.len().saturating_sub(1)) as f32 * item_gap;
            let height = chunk.iter().map(|e| e.h).fold(row_height, f32::max);
            if y + height > area.1 - 8.0 {
                continue;
            }
            let row_hits_dock = placed[row_start..].iter().any(|e| {
                docks.iter().any(|d| rects_overlap(e.x, y, e.w, height, d.x - gap, d.y - gap, d.w + 2.0 * gap, d.h + 2.0 * gap))
            });
            if row_hits_dock {
                continue;
            }
            let mut free = spans(y, height, first_row);
            for e in &placed[row_start..] {
                free = cut_intervals(&free, e.x - group_gap, e.x + e.w + group_gap);
            }
            if let Some(&(slot_l, _)) = free.iter().find(|&&(l, r)| r - l >= width) {
                choice = Some((i, chunk_len, height, slot_l));
                break;
            }
        }
        let Some((idx, chunk_len, height, mut x)) = choice else {
            if row_height > 0.0 {
                finish_row(&mut placed, &mut row_start, &mut y, &mut row_height, &mut first_row);
                continue;
            }
            let min_height = pending.iter().flat_map(|g| g.iter()).map(|e| e.h).fold(f32::INFINITY, f32::min);
            let mut next_y = y + min_height.max(1.0) + line_gap;
            for d in docks {
                let edge = d.y + d.h + gap;
                if edge > y && edge < next_y {
                    next_y = edge;
                }
            }
            y = next_y;
            first_row = false;
            continue;
        };
        let chunk: Vec<ElementBox> = pending[idx].drain(..chunk_len).collect();
        if pending[idx].is_empty() {
            pending.remove(idx);
        }
        for e in chunk {
            placed.push(PlacedAtom {
                token_idx: e.token_idx,
                id: e.id,
                group: e.group,
                x,
                y,
                w: e.w,
                h: e.h,
            });
            x += e.w + item_gap;
        }
        row_height = height;
    }

    if !pending.is_empty() {
        return None;
    }
    finish_row(&mut placed, &mut row_start, &mut y, &mut row_height, &mut first_row);
    if placed.is_empty() {
        return None;
    }
    let min_x = placed.iter().map(|e| e.x).fold(f32::INFINITY, f32::min);
    let top = placed.iter().map(|e| e.y).fold(f32::INFINITY, f32::min);
    let max_x = placed.iter().map(|e| e.x + e.w).fold(f32::NEG_INFINITY, f32::max);
    let max_y = placed.iter().map(|e| e.y + e.h).fold(f32::NEG_INFINITY, f32::max);
    let w = max_x - min_x;
    let h = max_y - top;
    Some(RouteResult {
        placed,
        layout: LayoutBox {
            x: min_x,
            y: top,
            w,
            h,
            candidate_w: None,
            content_w: w,
            content_h: h,
            overflow: false,
            overlay: false,
        },
    })
}

fn unique_sorted(mut values: Vec<f32>) -> Vec<f32> {
    values.retain(|v| v.is_finite());
    values.sort_by(|a, b| a.total_cmp(b));
    values.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
    values
}

/// Flow around permanent docks; confined scrolling retains every atom if crowded (`composition.js:routeElements`).
pub fn route_elements(
    elements: &[ElementBox],
    anchor: &RouteAnchor,
    viewport: (f32, f32),
    obstacles: &[Placement],
) -> RouteResult {
    let pad = if anchor.pills { PILL_PAD_X * anchor.scale } else { 0.0 };
    let pad_y = if anchor.pills { PILL_PAD_Y * anchor.scale } else { 0.0 };
    let margin = 8.0_f32;
    let gap = 7.0 * anchor.scale;
    let line_gap = 10.0 * anchor.scale + 2.0 * pad_y;
    let top = obstacles
        .iter()
        .filter(|o| o.w > 0.0 && o.h > 0.0 && o.x < viewport.0 && o.x + o.w > 0.0 && o.y + o.h > 0.0)
        .map(|o| o.y)
        .fold(0.0_f32, f32::min)
        .max(-8.0);
    let right = (viewport.0 - margin).max(margin + 1.0);
    let bottom = (viewport.1 - margin).max(top + 1.0);
    let max_atom = elements.iter().map(|e| e.w).fold(1.0_f32, f32::max);
    let preferred = anchor.style.preferred_width(anchor.scale).max(max_atom);
    let ax = anchor.x.clamp(margin, right - max_atom.min(right - margin));
    let ay = top;
    let docks: Vec<Placement> = obstacles
        .iter()
        .copied()
        .filter(|o| o.w > 0.0 && o.h > 0.0 && o.x < right && o.y < bottom && o.x + o.w > margin && o.y + o.h > top)
        .collect();

    if !elements.is_empty() {
        for start in [(ax, ay), (margin, ay)] {
            if let Some(routed) = flow(elements, start, viewport, &docks, gap + pad, line_gap, gap, gap + 2.0 * pad) {
                return routed;
            }
        }
    }

    let previous = anchor.previous;
    let mut xs_raw = vec![ax, margin];
    if let Some(p) = previous {
        xs_raw.push(p.x);
    }
    xs_raw.extend(docks.iter().map(|o| o.x + o.w + gap));
    let xs: Vec<f32> = unique_sorted(xs_raw).into_iter().filter(|&x| x >= margin && x + max_atom <= right).collect();

    let mut ys_raw = vec![ay, top];
    if let Some(p) = previous {
        ys_raw.push(p.y);
    }
    ys_raw.extend(docks.iter().map(|o| o.y + o.h + gap));
    let ys: Vec<f32> = unique_sorted(ys_raw).into_iter().filter(|&y| y >= top && y < bottom).collect();

    let mut ends_raw = vec![right];
    ends_raw.extend(docks.iter().map(|o| o.x - gap));
    let ends = unique_sorted(ends_raw);

    struct Candidate {
        x: f32,
        y: f32,
        width: f32,
        available: f32,
        layout: Packed,
        score: f32,
        scroll_score: f32,
        overlay: bool,
    }

    let mut best: Option<Candidate> = None;
    let mut fallback: Option<Candidate> = None;

    for &x in &xs {
        for &y in &ys {
            let mut widths_raw = vec![preferred.min(right - x)];
            if let Some(cw) = previous.and_then(|p| p.candidate_w) {
                widths_raw.push(cw);
            }
            widths_raw.extend(ends.iter().map(|&end| end - x));
            let widths: Vec<f32> = unique_sorted(widths_raw).into_iter().filter(|&w| w >= max_atom && x + w <= right).collect();
            for width in widths {
                let mut limit = bottom;
                for o in &docks {
                    if x >= o.x + o.w + gap || x + width <= o.x - gap {
                        continue;
                    }
                    if y >= o.y + o.h + gap {
                        continue;
                    }
                    limit = limit.min(o.y - gap);
                }
                if limit <= y {
                    continue;
                }
                let Some(layout) = pack(elements, width, gap, line_gap) else { continue };
                let distance = (x - ax).hypot(y - ay);
                let stable = previous.is_some_and(|p| (x - p.x).abs() < 1e-4 && (y - p.y).abs() < 1e-4 && p.candidate_w.is_some_and(|cw| (width - cw).abs() < 1e-4));
                let score = distance + (width - preferred).abs() * 0.2 + layout.h * 0.08 - if stable { 24.0 } else { 0.0 };
                let available = limit - y;
                let overflow_amt = (layout.h - available).max(0.0);
                let scroll_score = overflow_amt * 2.0 + score;
                let fits = layout.h <= available;
                if fits && best.as_ref().is_none_or(|b| score < b.score) {
                    best = Some(Candidate { x, y, width, available, layout, score, scroll_score, overlay: false });
                } else if fallback.as_ref().is_none_or(|fb| scroll_score < fb.scroll_score) {
                    fallback = Some(Candidate { x, y, width, available, layout, score, scroll_score, overlay: false });
                }
            }
        }
    }

    let has_best = best.is_some();
    let chosen = best.or(fallback).unwrap_or_else(|| {
        let w = (right - margin).max(1.0);
        let packed = pack(elements, max_atom.max(w), gap, line_gap).unwrap_or(Packed { placed: Vec::new(), w: 0.0, h: 0.0 });
        Candidate {
            x: margin,
            y: top,
            width: w,
            available: bottom - top,
            layout: packed,
            score: 0.0,
            scroll_score: 0.0,
            overlay: true,
        }
    });

    let scrolling = chosen.layout.h > chosen.available;
    let layout = if scrolling && chosen.width - 8.0 >= max_atom {
        pack(elements, chosen.width - 8.0, gap, line_gap).unwrap_or(chosen.layout)
    } else {
        chosen.layout
    };
    let placed: Vec<PlacedAtom> = layout
        .placed
        .into_iter()
        .map(|mut e| {
            e.x += chosen.x;
            e.y += chosen.y;
            e
        })
        .collect();
    let box_w = if scrolling { chosen.width } else { chosen.width.min(layout.w.max(1.0)) };
    let box_h = chosen.available.min(layout.h.max(1.0));
    let overflow = !has_best && (layout.h > chosen.available || layout.w > chosen.width);
    RouteResult {
        placed,
        layout: LayoutBox {
            x: chosen.x,
            y: chosen.y,
            w: box_w,
            h: box_h,
            candidate_w: Some(chosen.width),
            content_w: layout.w,
            content_h: layout.h,
            overflow,
            overlay: chosen.overlay,
        },
    }
}

/// One contiguous run of a semantic group within a row (used both for `pills` backdrops
/// and for tight `SetWindowRgn` regions in `bare` mode).
#[derive(Clone, Debug, PartialEq)]
pub struct GroupRun {
    pub group: String,
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub atoms: Vec<usize>,
}

/// Groups contiguous placed atoms of the same group on the same row (`widget.js:drawPills`).
pub fn group_runs(placed: &[PlacedAtom]) -> Vec<GroupRun> {
    let mut runs: Vec<GroupRun> = Vec::new();
    for (idx, e) in placed.iter().enumerate() {
        let extends = runs.last().is_some_and(|run| {
            run.group == e.group && e.y < run.bottom && e.y + e.h > run.top && e.x >= run.right - 0.5
        });
        if extends {
            let run = runs.last_mut().expect("checked");
            run.right = run.right.max(e.x + e.w);
            run.top = run.top.min(e.y);
            run.bottom = run.bottom.max(e.y + e.h);
            run.atoms.push(idx);
        } else {
            runs.push(GroupRun {
                group: e.group.clone(),
                left: e.x,
                top: e.y,
                right: e.x + e.w,
                bottom: e.y + e.h,
                atoms: vec![idx],
            });
        }
    }
    runs
}

/// Finds a non-overlapping spot for the arrange-mode toolbar (`widget.js:236-245`).
pub fn toolbar_position(
    placed: &[PlacedAtom],
    bounds: &LayoutBox,
    area: (f32, f32),
    docks: &[Placement],
    control_w: f32,
    control_h: f32,
) -> (f32, f32) {
    let first = placed
        .first()
        .map(|p| (p.x, p.y))
        .unwrap_or((bounds.x, bounds.y));
    let mut starts = vec![first.0, 8.0];
    starts.extend(docks.iter().map(|d| d.x + d.w + 8.0));
    let mut bands = vec![(first.1 - 32.0).max(0.0), 0.0];
    bands.extend(placed.iter().map(|e| e.y + e.h + 4.0));

    let blocked = |cx: f32, cy: f32| -> bool {
        if docks.iter().any(|d| rects_overlap(cx, cy, control_w, control_h, d.x, d.y, d.w, d.h)) {
            return true;
        }
        if bounds.overflow {
            rects_overlap(cx, cy, control_w, control_h, bounds.x, bounds.y, bounds.w, bounds.h)
        } else {
            placed.iter().any(|e| rects_overlap(cx, cy, control_w, control_h, e.x, e.y, e.w, e.h))
        }
    };

    for cy in bands {
        for &cx in &starts {
            if cx < 0.0 || cy < 0.0 || cx + control_w > area.0 || cy + control_h > area.1 {
                continue;
            }
            if !blocked(cx, cy) {
                return (cx, cy);
            }
        }
    }
    (first.0.clamp(0.0, (area.0 - control_w).max(0.0)), first.1.clamp(0.0, (area.1 - control_h).max(0.0)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use unidtk_mod_micrographics::{IpLocation, PrecipitationHour};

    fn test_now() -> LocalTime {
        // 2026-10-03T12:00:00Z (Saturday)
        LocalTime {
            year: 2026,
            month: 10,
            day: 3,
            weekday: 6,
            h: 12,
            m: 0,
            s: 0,
            nanos: 0,
            unix_secs: 1_791_028_800,
            offset_secs: 0,
            is_dst: false,
        }
    }

    fn base_weather(now_unix: i64) -> WeatherSnapshot {
        WeatherSnapshot {
            temp_c: Some(13),
            feels_c: Some(13),
            wind_kmh: Some(0),
            code: Some(3),
            is_day: Some(true),
            location: String::new(),
            location_name_status: "unavailable".into(),
            location_name_provider: None,
            observed_at: now_unix as u64,
            stale: false,
            weather_available: true,
            location_source: None,
            location_method: None,
            accuracy_m: None,
            location_status: "available".into(),
            ip_location: None,
            precipitation_forecast: Vec::new(),
            sunrise_at: None,
            sunset_at: None,
            daylight_seconds: None,
            timezone: None,
            utc_offset_seconds: None,
        }
    }

    fn overlap_eps(a: &PlacedAtom, b: &PlacedAtom) -> bool {
        a.x < b.x + b.w - 0.01 && a.x + a.w > b.x + 0.01 && a.y < b.y + b.h - 0.01 && a.y + a.h > b.y + 0.01
    }

    fn overlap_dock(a: &PlacedAtom, d: &Placement) -> bool {
        a.x < d.x + d.w - 0.01 && a.x + a.w > d.x + 0.01 && a.y < d.y + d.h - 0.01 && a.y + a.h > d.y + 0.01
    }

    fn el_box(idx: usize, id: &str, group: &str, w: f32, h: f32) -> ElementBox {
        ElementBox {
            token_idx: idx,
            id: id.into(),
            group: group.into(),
            is_symbol: id.ends_with(":symbol") || id.ends_with(":thermometer") || id.ends_with(":wind-symbol") || id.ends_with(":pin"),
            break_before: false,
            w,
            h,
        }
    }

    #[test]
    fn token_rules_and_capabilities_match_web_contract() {
        let now = test_now();
        let weather = base_weather(now.unix_secs);
        for style in Style::ALL {
            let tokens = build_tokens(&now, Some(&weather), None, true, &[], style);
            assert!(tokens.iter().any(|t| t.id == "weather:feels" && t.text == "+13°C"));
            assert!(tokens.iter().any(|t| t.id == "weather:wind" && t.text == "0 км/ч"));
            assert!(!tokens.iter().any(|t| t.text == "WINDOWS"));

            let mut unknown = weather.clone();
            unknown.feels_c = None;
            unknown.wind_kmh = None;
            unknown.code = None;
            unknown.is_day = None;
            let u_tokens = build_tokens(&now, Some(&unknown), None, true, &[], style);
            assert!(u_tokens.iter().any(|t| t.id == "weather:feels" && t.text == "НЕТ ДАННЫХ"));
            assert!(u_tokens.iter().any(|t| t.id == "weather:wind" && t.text == "НЕТ ДАННЫХ"));
            assert!(!u_tokens.iter().any(|t| matches!(t.glyph, Some("clear" | "moon"))));

            let mut stale = weather.clone();
            stale.observed_at = (now.unix_secs - 1800) as u64;
            let s_tokens = build_tokens(&now, Some(&stale), None, true, &[], style);
            assert!(s_tokens.iter().any(|t| t.id == "weather:stale"));

            let suppressed = build_tokens(
                &now,
                Some(&weather),
                Some(VolumeState { level: 50, muted: false }),
                true,
                &["date", "time", "system-volume"],
                style,
            );
            assert!(!suppressed.iter().any(|t| matches!(t.group.as_str(), "date" | "time" | "volume")));
        }
    }

    #[test]
    fn no_observation_yet_renders_an_explicit_state_instead_of_a_bare_date() {
        let now = test_now();
        // The Android panel showed `СР 30 ДЕК` and nothing else while the backend had no
        // observation at all: silence read as "that is the whole widget".
        let tokens = build_tokens(&now, None, None, true, &[], Style::Mechanical);
        let status = tokens
            .iter()
            .find(|t| t.id == "geo:status")
            .expect("an empty observation needs its own token");
        assert_eq!(status.text, "ПОГОДА ЗАГРУЖАЕТСЯ");
        assert!(tokens.iter().any(|t| t.id == "date:day"), "the date still renders");
        // A real observation replaces it, so the two never coexist.
        let weather = base_weather(now.unix_secs);
        let with_weather = build_tokens(&now, Some(&weather), None, true, &[], Style::Mechanical);
        assert!(!with_weather.iter().any(|t| t.text == "ПОГОДА ЗАГРУЖАЕТСЯ"));
    }

    #[test]
    fn location_copy_names_the_platform_that_provided_the_fix() {
        let now = test_now();
        let mut weather = base_weather(now.unix_secs);
        weather.location_method = Some("ip".into());
        let tokens = build_tokens(&now, Some(&weather), None, true, &[], Style::Mechanical);
        let title = tokens
            .iter()
            .find(|t| t.id == "weather:thermometer")
            .map(|t| t.title.clone())
            .expect("the temperature carries its source");
        let os = if cfg!(target_os = "android") { "Android" } else { "Windows" };
        assert!(title.contains(os), "{title} should name {os}");
        if os == "Android" {
            assert!(!title.contains("Windows"), "an Android panel must not talk about Windows");
        }
    }

    #[test]
    fn place_attribution_forecast_and_solar_rules_match_composition_tests() {
        let now = test_now();
        let weather = base_weather(now.unix_secs);

        // Place independent of weather
        let mut place_only = weather.clone();
        place_only.location_source = Some("windows".into());
        place_only.location_name_status = "available".into();
        place_only.location = "Москва".into();
        place_only.weather_available = false;
        let t_place = build_tokens(&now, Some(&place_only), None, true, &[], Style::Mechanical);
        assert!(t_place.iter().any(|t| t.id == "geo:place" && t.text == "Москва"));

        // Attribution and approximate marker
        let mut estimate = weather.clone();
        estimate.location_source = Some("windows".into());
        estimate.location_method = Some("ip".into());
        estimate.accuracy_m = Some(1500.0);
        estimate.location_name_status = "available".into();
        estimate.location = "Санкт-Петербург".into();
        let t_est = build_tokens(&now, Some(&estimate), None, true, &[], Style::Mechanical);
        assert!(t_est.iter().any(|t| t.id == "geo:place" && t.text == "≈ Санкт-Петербург"));
        assert!(t_est.iter().find(|t| t.id == "weather:temperature").unwrap().title.contains("по сети"));
        assert!(t_est.iter().any(|t| t.id == "weather:feels-label" && t.glyph == Some("feels")));

        let mut osm = estimate.clone();
        osm.location_name_provider = Some("openstreetmap".into());
        let osm_place = build_tokens(&now, Some(&osm), None, true, &[], Style::Mechanical).into_iter().find(|t| t.id == "geo:place").unwrap();
        assert!(osm_place.title.contains("OpenStreetMap") && osm_place.title.contains("© OpenStreetMap contributors"));

        let mut bdc = estimate.clone();
        bdc.location_name_provider = Some("bigdatacloud".into());
        let bdc_place = build_tokens(&now, Some(&bdc), None, true, &[], Style::Mechanical).into_iter().find(|t| t.id == "geo:place").unwrap();
        assert!(bdc_place.title.contains("BigDataCloud") && !bdc_place.title.contains("OpenStreetMap"));

        let mut manual = estimate;
        manual.location_method = Some("default".into());
        manual.location_name_provider = Some("windows".into());
        manual.location = "Дом".into();
        let manual_place = build_tokens(&now, Some(&manual), None, true, &[], Style::Mechanical).into_iter().find(|t| t.id == "geo:place").unwrap();
        assert!(!manual_place.title.contains("Название:"));

        // Forecast + solar + hour boundary reserve + invalid timezone
        let next_end = (now.unix_secs as u64 / 3600) * 3600 + 3600;
        let mut rich = weather;
        rich.timezone = Some("Europe/Moscow".into());
        rich.utc_offset_seconds = Some(10800);
        // 2026-10-03T04:00:00Z = 07:00 MSK, 15:00Z = 18:00 MSK
        rich.sunrise_at = Some(now.unix_secs as u64 - 8 * 3600);
        rich.sunset_at = Some(now.unix_secs as u64 + 3 * 3600);
        rich.daylight_seconds = Some(39_600);
        rich.precipitation_forecast = (0..3)
            .map(|i| PrecipitationHour { at: next_end + i * 3600, probability: Some(0), amount_mm: Some(0.0) })
            .collect();
        let t_rich = build_tokens(&now, Some(&rich), None, true, &[], Style::Mechanical);
        assert!(t_rich.iter().any(|t| t.id == "forecast:chance" && t.text == "0%"));
        assert!(t_rich.iter().any(|t| t.id == "sun:rise" && t.text == "07:00"));
        assert!(t_rich.iter().any(|t| t.id == "sun:duration" && t.text == "11ч 0м"));

        let tomorrow = LocalTime { unix_secs: now.unix_secs + 86_400, ..now };
        let t_expired = build_tokens(&tomorrow, Some(&rich), None, true, &[], Style::Mechanical);
        assert!(t_expired.iter().any(|t| t.id == "forecast:chance" && t.text == "--%"));
        assert!(t_expired.iter().any(|t| t.id == "sun:rise" && t.text == "07:00" && t.kind == AtomKind::Off));

        // Reserve 4th hour across hour boundary
        let mut buffered = rich.clone();
        buffered.precipitation_forecast = (0..4)
            .map(|i| PrecipitationHour { at: next_end + i * 3600, probability: Some((10 + i) as u8), amount_mm: Some(0.0) })
            .collect();
        let after = LocalTime { unix_secs: next_end as i64 + 1, ..now };
        let before = LocalTime { unix_secs: next_end as i64 - 1, ..now };
        assert!(build_tokens(&after, Some(&buffered), None, true, &[], Style::Mechanical).iter().any(|t| t.id == "forecast:chance" && t.text == "13%"));
        assert!(build_tokens(&before, Some(&buffered), None, true, &[], Style::Mechanical).iter().any(|t| t.id == "forecast:chance" && t.text == "12%"));

        // Invalid timezone & partial forecast
        let mut bad = rich;
        bad.timezone = Some("invalid/zone".into());
        bad.precipitation_forecast = vec![PrecipitationHour { at: next_end, probability: None, amount_mm: None }];
        bad.sunrise_at = None;
        bad.sunset_at = None;
        let t_bad = build_tokens(&now, Some(&bad), None, true, &[], Style::Mechanical);
        assert!(t_bad.iter().any(|t| t.id == "forecast:chance" && t.text == "НЕТ ДАННЫХ"));
        assert!(t_bad.iter().any(|t| t.id == "sun:rise" && t.text == "НЕТ ДАННЫХ"));
    }

    #[test]
    fn route_elements_passes_350_random_trials_and_dock_invariants() {
        let now = test_now();
        let mut weather = base_weather(now.unix_secs);
        weather.code = Some(2);
        let mut seed: u32 = 7241;
        let mut next_f = || -> f32 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed as f32 / 4_294_967_296.0
        };

        for trial in 0..350 {
            let vw = 160.0 + next_f() * 1600.0;
            let vh = 100.0 + next_f() * 900.0;
            let style = Style::ALL[trial % Style::ALL.len()];
            let scale = 0.55 + next_f() * 2.45;
            let tokens = build_tokens(&now, Some(&weather), None, true, &[], style);
            let elements: Vec<ElementBox> = tokens
                .iter()
                .enumerate()
                .map(|(i, t)| ElementBox {
                    token_idx: i,
                    id: t.id.clone(),
                    group: t.group.clone(),
                    is_symbol: t.is_symbol(),
                    break_before: t.break_before,
                    w: ((t.text.chars().count().max(2) as f32) * 12.0 * scale + 8.0).min(vw - 16.0),
                    h: (if t.secondary { 25.0 } else { 38.0 }) * scale,
                })
                .collect();
            let docks: Vec<Placement> = (0..(trial % 12))
                .map(|_| Placement {
                    x: next_f() * vw,
                    y: next_f() * vh,
                    w: 30.0 + next_f() * 300.0,
                    h: 30.0 + next_f() * 200.0,
                })
                .collect();
            let anchor = RouteAnchor { x: next_f() * vw * 1.5, scale, style, pills: false, previous: None };
            let res = route_elements(&elements, &anchor, (vw, vh), &docks);
            assert_eq!(res.placed.len(), elements.len(), "all values retained trial {trial}");
            for (i, a) in res.placed.iter().enumerate() {
                assert!(a.x.is_finite() && a.y.is_finite());
                for (j, b) in res.placed.iter().enumerate() {
                    if i != j {
                        assert!(!overlap_eps(a, b), "no atom overlap trial {trial}");
                    }
                }
                if !res.layout.overflow && !res.layout.overlay {
                    assert!(a.x >= 8.0 - 0.01 && a.y >= -8.0 - 0.01 && a.x + a.w <= vw - 8.0 + 0.01 && a.y + a.h <= vh - 8.0 + 0.01, "viewport trial {trial}");
                    for dock in &docks {
                        assert!(!overlap_dock(a, dock), "dock avoided trial {trial}");
                    }
                }
            }
        }

        // Flow around central dock
        let obstacle = Placement { x: 180.0, y: 30.0, w: 160.0, h: 160.0 };
        let items: Vec<ElementBox> = (0..24).map(|i| el_box(i, &format!("flow:{i}"), &format!("g:{i}"), 70.0, 40.0)).collect();
        let flowing = route_elements(
            &items,
            &RouteAnchor { x: 8.0, scale: 1.0, style: Style::Mechanical, pills: false, previous: None },
            (540.0, 420.0),
            &[obstacle],
        );
        assert!(!flowing.layout.overflow);
        assert!(flowing.placed.iter().any(|e| e.x + e.w < obstacle.x && e.y < 190.0));
        assert!(flowing.placed.iter().any(|e| e.x > obstacle.x + obstacle.w && e.y < 190.0));
        assert!(flowing.placed.iter().any(|e| e.y > obstacle.y + obstacle.h));
        assert!(flowing.placed.iter().all(|e| !overlap_dock(e, &obstacle)));

        // Backfill & right-attachment beside dock
        let packed = route_elements(
            &[el_box(0, "date", "date", 130.0, 35.0), el_box(1, "temperature", "temperature", 180.0, 40.0), el_box(2, "wind", "wind", 90.0, 25.0)],
            &RouteAnchor { x: 8.0, scale: 1.0, style: Style::Mechanical, pills: false, previous: None },
            (600.0, 300.0),
            &[Placement { x: 260.0, y: 0.0, w: 120.0, h: 180.0 }],
        );
        assert!(!packed.layout.overflow);
        assert!(packed.placed.iter().find(|e| e.id == "wind").unwrap().x < 253.0);
        assert!(packed.placed.iter().find(|e| e.id == "wind").unwrap().y < 48.0);
        assert_eq!(packed.layout.y, 0.0);

        // Fully occupied screen -> overlay overflow
        let crowded = route_elements(
            &[el_box(0, "wind", "wind", 180.0, 120.0), el_box(1, "feels", "feels", 180.0, 120.0)],
            &RouteAnchor { x: 8.0, scale: 3.0, style: Style::Mechanical, pills: false, previous: None },
            (220.0, 140.0),
            &[Placement { x: 0.0, y: 0.0, w: 220.0, h: 140.0 }],
        );
        assert_eq!(crowded.placed.len(), 2);
        assert!(crowded.layout.overflow && crowded.layout.overlay);
    }

    #[test]
    fn pill_mode_keeps_group_pills_non_overlapping_across_200_trials() {
        let now = test_now();
        let mut weather = base_weather(now.unix_secs);
        weather.wind_kmh = Some(3);
        weather.location = "Рим".into();
        weather.location_source = Some("windows".into());
        weather.ip_location = Some(IpLocation {
            city: "Milan".into(),
            country: "IT".into(),
            ip: "1.2.3.4".into(),
            resolved_at: now.unix_secs as u64,
            stale: false,
        });
        for trial in 0..200usize {
            let tokens = build_tokens(&now, Some(&weather), None, true, &[], Style::Mechanical);
            let elements: Vec<ElementBox> = tokens
                .iter()
                .enumerate()
                .map(|(i, t)| ElementBox {
                    token_idx: i,
                    id: t.id.clone(),
                    group: t.group.clone(),
                    is_symbol: t.is_symbol(),
                    break_before: t.break_before,
                    w: 30.0 + ((i * 37 + trial * 11) % 90) as f32,
                    h: 33.0,
                })
                .collect();
            let res = route_elements(
                &elements,
                &RouteAnchor { x: 8.0, scale: 1.0, style: Style::Mechanical, pills: true, previous: None },
                (500.0 + trial as f32 * 6.0, 400.0),
                &[Placement { x: 300.0, y: 0.0, w: 120.0, h: 120.0 }],
            );
            assert_eq!(res.placed.len(), elements.len());
            if res.layout.overflow {
                continue;
            }
            for (i, a) in res.placed.iter().enumerate() {
                for (j, b) in res.placed.iter().enumerate() {
                    if i == j || a.group == b.group {
                        continue;
                    }
                    let touch = a.x - PILL_PAD_X < b.x + b.w + PILL_PAD_X - 0.01
                        && a.x + a.w + PILL_PAD_X > b.x - PILL_PAD_X + 0.01
                        && a.y - PILL_PAD_Y < b.y + b.h + PILL_PAD_Y - 0.01
                        && a.y + a.h + PILL_PAD_Y > b.y - PILL_PAD_Y + 0.01;
                    assert!(!touch, "pill of {} overlaps pill of {} on trial {trial}", a.id, b.id);
                }
            }
        }
    }
}
