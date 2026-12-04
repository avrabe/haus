//! The server-rendered dashboard (REQ-UI-001..004, DD-002): HTML built on the
//! server from the store, vendored htmx for refreshing the overview, SVG
//! trends drawn here. No wasm, no npm.
//!
//! Every value is shown with the time it was measured; a value older than
//! its source's hold, or from a source that is not connected, is marked
//! stale (SC-003). Store reads run on a blocking thread (REQ-STORE-001).

use crate::state::{run_blocking, AppState};
use axum::{
    extract::{Path, Query, State},
    http::{header, StatusCode},
    response::{Html, IntoResponse, Response},
};
use haus_core::chart;
use haus_core::store::{Quantity, SeriesId, SeriesMeta, Source};
use haus_core::warn::{self, Alert, Kind, Warning};
use std::collections::{BTreeMap, HashMap};

const PAGE: &str = include_str!("../assets/page.html");
const CSS: &str = include_str!("../assets/haus.css");
/// Closes the app switcher on a tap outside it or Escape (REQ-UI-015).
const JS: &str = include_str!("../assets/haus.js");
const HTMX: &str = include_str!("../assets/htmx-2.0.4.min.js");

/// One series with its newest point.
#[derive(Clone, Debug)]
pub struct SeriesView {
    pub id: SeriesId,
    pub meta: SeriesMeta,
    pub latest: Option<(i64, f64)>,
}

/// Which sources are connected right now.
#[derive(Clone, Copy, Debug, Default)]
pub struct Live {
    pub loriot: bool,
    /// `None`: the Loxone source is not configured.
    pub loxone: Option<bool>,
}

pub(crate) fn live(state: &AppState) -> Live {
    Live {
        loriot: state.sources.loriot.connected(),
        loxone: state.sources.loxone.as_ref().map(|h| h.connected()),
    }
}

/// HTML-escape text.
pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// "just now", "5 min ago", "3 h ago", "2 d ago".
pub fn age(now_ms: i64, ts_ms: i64) -> String {
    let s = (now_ms - ts_ms).max(0) / 1000;
    match s {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", s / 60),
        3600..=172_799 => format!("{} h ago", s / 3600),
        _ => format!("{} d ago", s / 86_400),
    }
}

/// Whether a value no longer says how things are now (SC-003).
pub fn is_stale(v: &SeriesView, live: Live, now_ms: i64) -> bool {
    let Some((ts, _)) = v.latest else {
        return true;
    };
    match v.meta.key.source {
        Source::Loriot | Source::Wmbus => now_ms - ts > chart::hold_ms(v.meta.key.source),
        // Loxone sends only changes: an old value is current while the
        // source is connected.
        Source::Loxone => live.loxone != Some(true) || now_ms - ts > chart::hold_ms(Source::Loxone),
    }
}

fn label(q: Quantity) -> &'static str {
    match q {
        Quantity::Temperature => "Temperature",
        Quantity::Humidity => "Humidity",
        Quantity::BatteryVoltage => "Battery",
        Quantity::Motion => "Movements",
        Quantity::Activity => "Activity",
        Quantity::ValvePosition => "Valve",
        Quantity::Heating => "Heating",
        Quantity::Other => "Value",
    }
}

fn value(v: f64, unit: &str) -> String {
    let n = if v.fract() == 0.0 && v.abs() < 1e9 {
        format!("{v:.0}")
    } else {
        format!("{v:.1}")
    };
    if unit.is_empty() {
        n
    } else {
        format!("{n} {unit}")
    }
}

/// Series silent for longer than this are left off the overview (retired
/// sensors); the status page still lists them.
pub const OVERVIEW_MAX_AGE_MS: i64 = 30 * 86_400_000;

static LABELS: std::sync::OnceLock<haus_core::label::Labels> = std::sync::OnceLock::new();

/// Read and check `HAUS_LABELS` (per-series labels) once at startup.
pub fn load_labels(path: Option<&str>) -> Result<(), String> {
    let Some(p) = path else { return Ok(()) };
    let json = std::fs::read_to_string(p).map_err(|e| format!("HAUS_LABELS {p}: {e}"))?;
    let l = haus_core::label::Labels::parse(&json).map_err(|e| format!("HAUS_LABELS {p}: {e}"))?;
    let _ = LABELS.set(l);
    Ok(())
}

/// The sensor part of a label: the operator's label, else what the source
/// name says beyond the room and the quantity (REQ-UI-007).
pub(crate) fn sensor_label(m: &SeriesMeta, room: &str) -> Option<String> {
    LABELS
        .get()
        .and_then(|l| l.get(&m.key))
        .map(str::to_string)
        .or_else(|| haus_core::label::short(&m.name, Some(room), m.quantity))
}

/// "Temperature · Spiegel", plus the field when a sensor has several.
pub(crate) fn what(m: &SeriesMeta, room: &str) -> String {
    let mut w = label(m.quantity).to_string();
    if let Some(s) = sensor_label(m, room) {
        w = format!("{w} · {s}");
    }
    let f = m.key.field.as_str();
    if m.key.source == Source::Loxone && f != "Default" {
        w = format!("{w} ({f})");
    }
    w
}

/// The room a series belongs to: its room, else its display name.
fn room_of(m: &SeriesMeta) -> &str {
    m.room.as_deref().unwrap_or(&m.name)
}

/// Order of quantities within a room.
fn rank(q: Quantity) -> u8 {
    match q {
        Quantity::Temperature => 0,
        Quantity::Humidity => 1,
        Quantity::Heating => 2,
        Quantity::ValvePosition => 3,
        _ => 9,
    }
}

/// The path prefix every page URL starts with (`HAUS_BASE_PATH`, REQ-UI-008):
/// "" or e.g. "/haus". Pages link relatively against `<base href>`, so only
/// the template needs it.
static BASE_PATH: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Set once at startup, before the server answers.
pub fn set_base_path(base: &str) {
    let _ = BASE_PATH.set(base.to_string());
}

/// The nav v1 switcher's HTML (`HAUS_NAV`, REQ-UI-009); empty when unset,
/// so a page is unchanged.
static NAV_HTML: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Read and check `HAUS_NAV` with `HAUS_NAV_SELF`; set once at startup.
/// Both unset: no switcher. One without the other, or a file that fails
/// the contract: an error naming what is wrong.
pub fn load_nav(file: Option<&str>, me: Option<&str>) -> Result<(), String> {
    let html = nav_html(file, me)?;
    let _ = NAV_HTML.set(html);
    Ok(())
}

fn nav_html(file: Option<&str>, me: Option<&str>) -> Result<String, String> {
    Ok(
        match (file.filter(|s| !s.is_empty()), me.filter(|s| !s.is_empty())) {
            (None, None) => String::new(),
            (Some(_), None) => return Err("HAUS_NAV is set but HAUS_NAV_SELF is not".into()),
            (None, Some(_)) => return Err("HAUS_NAV_SELF is set but HAUS_NAV is not".into()),
            (Some(f), Some(me)) => {
                let json = std::fs::read_to_string(f).map_err(|e| format!("HAUS_NAV {f}: {e}"))?;
                let nav =
                    haus_core::nav::parse(&json, me).map_err(|e| format!("HAUS_NAV {f}: {e}"))?;
                haus_core::nav::render_menu(&nav, me, esc)
            }
        },
    )
}

fn base_href() -> String {
    format!("{}/", BASE_PATH.get().map(String::as_str).unwrap_or(""))
}

/// `HAUS_BASE_PATH`: unset, empty or "/" is no prefix; otherwise "/" followed
/// by segments of letters, digits, '-', '_' and '.', without "." or "..".
/// A trailing "/" is dropped.
pub fn parse_base_path(v: Option<&str>) -> Result<String, String> {
    let v = v.unwrap_or("").trim();
    let v = v.strip_suffix('/').unwrap_or(v);
    if v.is_empty() {
        return Ok(String::new());
    }
    let ok = v.starts_with('/')
        && v[1..].split('/').all(|seg| {
            !seg.is_empty()
                && seg != "."
                && seg != ".."
                && seg
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        });
    if ok {
        Ok(v.to_string())
    } else {
        Err(format!(
            "HAUS_BASE_PATH {v:?}: expected a path like /haus (letters, digits, - _ . between slashes)"
        ))
    }
}

pub(crate) fn page(title: &str, body: &str) -> Html<String> {
    page_with_nav(
        title,
        body,
        NAV_HTML.get().map(String::as_str).unwrap_or(""),
    )
}

fn page_with_nav(title: &str, body: &str, nav: &str) -> Html<String> {
    Html(
        PAGE.replace("{{BASE}}", &esc(&base_href()))
            .replace(
                "{{HOUSE}}",
                if crate::house_view::configured() {
                    r#"<a href="house">House</a>"#
                } else {
                    ""
                },
            )
            .replace(
                "{{HEIZUNG}}",
                if crate::heating_page::enabled() {
                    r#"<a href="heizung">Heizung</a>"#
                } else {
                    ""
                },
            )
            .replace("{{NAV}}", nav)
            .replace("{{TITLE}}", &esc(title))
            .replace("{{VERSION}}", env!("CARGO_PKG_VERSION"))
            .replace("{{BODY}}", body),
    )
}

fn source_chips(live: Live) -> String {
    let chip = |name: &str, up: bool| {
        format!(
            r#"<span class="chip {}">{name} {}</span>"#,
            if up { "up" } else { "down" },
            if up { "connected" } else { "not connected" }
        )
    };
    let mut s = String::from(r#"<div class="sources">"#);
    s += &chip("LoRaWAN", live.loriot);
    if let Some(l) = live.loxone {
        s += &chip("Loxone", l);
    }
    s + "</div>"
}

/// The overview: every room, its climate and heating values with their age
/// (REQ-UI-001). The wrapper re-fetches itself every 30 s.
fn warn_icon(k: Kind) -> &'static str {
    match k {
        Kind::MouldRisk => "💧",
        Kind::TooCold | Kind::Frost => "❄️",
        Kind::TooWarm => "🔥",
        Kind::SensorSilent | Kind::SourceDown => "📡",
        Kind::SensorStuck => "⏸️",
        Kind::BatteryLow => "🔋",
        Kind::HeatingAnomaly => "♨️",
        Kind::RadiatorCold => "🧊",
    }
}

fn warn_item(w: &Warning, text: &str) -> String {
    format!(
        r#"<li class="warn{}">{} {}</li>"#,
        if w.kind.is_check() { " check" } else { "" },
        warn_icon(w.kind),
        esc(text)
    )
}

/// A duration in words: "40 min", "5 h", "3 d".
fn span(ms: i64) -> String {
    let m = ms.max(0) / 60_000;
    match m {
        0..=119 => format!("{m} min"),
        120..=2879 => format!("{} h", m / 60),
        _ => format!("{} d", m / 1440),
    }
}

/// A warning in a few words, for the room cards and the house view
/// (REQ-UI-011): an alarm keeps its message; a sensor to check says which
/// one (its readable label) and since when. The status page keeps the full
/// message.
pub(crate) fn short_text<'a>(
    w: &Warning,
    meta: impl Fn(u32) -> Option<&'a SeriesMeta>,
    now_ms: i64,
) -> String {
    if !w.kind.is_check() {
        return w.message.clone();
    }
    let who = w
        .series
        .first()
        .and_then(|id| meta(*id))
        .map(|m| sensor_label(m, room_of(m)).unwrap_or_else(|| m.name.clone()));
    let dur = w
        .since_ms
        .map(|t| format!(" for {}", span(now_ms - t)))
        .unwrap_or_default();
    match (w.kind, who) {
        (Kind::SensorStuck, Some(n)) => format!("Check {n}: no change{dur}"),
        (Kind::SensorSilent, Some(n)) => format!("Check {n}: no data{dur}"),
        (Kind::BatteryLow, Some(n)) => format!("Check {n}: battery low"),
        _ => w.message.clone(),
    }
}

/// The overview without dew points (tests).
#[cfg(test)]
pub fn render_overview(
    views: &[SeriesView],
    live: Live,
    now_ms: i64,
    warnings: &[Warning],
) -> String {
    render_overview_with(views, live, now_ms, warnings, &BTreeMap::new())
}

/// A room's dew point and, with an outside dew point, the airing hint
/// (REQ-ANA-001).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RoomAir {
    pub dew_point: f64,
    pub airing: Option<haus_core::humidity::Airing>,
}

/// The dew point of every indoor room with a room temperature (not a floor
/// probe) and a humidity, by the same climate rules as the warnings.
pub(crate) fn room_air(
    data: &[warn::SeriesData],
    now: i64,
    cfg: &warn::WarnConfig,
    outside_dp: Option<f64>,
) -> BTreeMap<String, RoomAir> {
    use haus_core::humidity::{airing, dew_point};
    let mut by: BTreeMap<&str, Vec<&warn::SeriesData>> = BTreeMap::new();
    for d in data {
        by.entry(room_of(&d.meta)).or_default().push(d);
    }
    by.into_iter()
        .filter(|(room, _)| !cfg.rooms.get(*room).is_some_and(|r| r.outdoor))
        .filter_map(|(room, ss)| {
            let c = warn::climate(&ss, now, cfg);
            let (t, rh) = (c.air_c?, c.rh?);
            if c.floor {
                return None;
            }
            let dp = dew_point(t, rh)?;
            Some((
                room.to_string(),
                RoomAir {
                    dew_point: dp,
                    airing: outside_dp.map(|o| airing(t, dp, o)),
                },
            ))
        })
        .collect()
}

pub fn render_overview_with(
    views: &[SeriesView],
    live: Live,
    now_ms: i64,
    warnings: &[Warning],
    air: &BTreeMap<String, RoomAir>,
) -> String {
    let mut rooms: BTreeMap<String, Vec<&SeriesView>> = BTreeMap::new();
    for v in views.iter().filter(|v| {
        rank(v.meta.quantity) < 9
            && v.latest
                .is_some_and(|(ts, _)| now_ms - ts <= OVERVIEW_MAX_AGE_MS)
    }) {
        rooms
            .entry(room_of(&v.meta).to_string())
            .or_default()
            .push(v);
    }
    let mut s = String::from(
        r#"<div id="overview" hx-get="partials/overview" hx-trigger="every 30s" hx-swap="outerHTML">"#,
    );
    s += &source_chips(live);
    let metas: std::collections::HashMap<u32, &SeriesMeta> =
        views.iter().map(|v| (v.id, &v.meta)).collect();
    let meta_of = |id: u32| metas.get(&id).copied();
    let room_names: std::collections::HashSet<&str> = rooms.keys().map(String::as_str).collect();
    let elsewhere: Vec<&Warning> = warnings
        .iter()
        .filter(|w| !room_names.contains(w.room.as_str()))
        .collect();
    if !elsewhere.is_empty() {
        s += r#"<ul class="warnings">"#;
        for w in elsewhere {
            s += &format!(
                r#"<li class="warn">{} <b>{}</b>: {}</li>"#,
                warn_icon(w.kind),
                esc(&w.room),
                esc(&w.message)
            );
        }
        s += "</ul>";
    }
    if rooms.is_empty() {
        s += r#"<p class="empty">No series yet. Import a history or connect a source.</p>"#;
    }
    s += r#"<section class="rooms">"#;
    for (room, mut vs) in rooms {
        vs.sort_by_key(|v| (rank(v.meta.quantity), v.meta.name.clone(), v.id));
        let mine: Vec<&Warning> = warnings.iter().filter(|w| w.room == room).collect();
        // Only an alarm marks the card; a sensor to check is a note on it.
        s += &format!(
            r#"<article class="room{}"><h2>{}</h2><ul>"#,
            if mine.iter().any(|w| !w.kind.is_check()) {
                " warned"
            } else {
                ""
            },
            esc(&room)
        );
        for w in mine {
            s += &warn_item(w, &short_text(w, meta_of, now_ms));
        }
        if let Some(a) = air.get(&room) {
            s += &format!(
                r#"<li class="air"><span class="label">Dew point</span><span class="val">{:.1} °C</span><span class="age">{}</span></li>"#,
                a.dew_point,
                a.airing
                    .map(|x| x.text())
                    .unwrap_or("no outside value to compare")
            );
        }
        for v in vs {
            let stale = is_stale(v, live, now_ms);
            let (val, when) = match v.latest {
                Some((ts, x)) => (value(x, &v.meta.unit), age(now_ms, ts)),
                None => ("–".into(), "no data".into()),
            };
            let what = what(&v.meta, &room);
            s += &format!(
                r#"<li{}><a href="sensor/{}"><span class="label">{}</span><span class="val">{}</span><span class="age">{}</span></a></li>"#,
                if stale { r#" class="stale""# } else { "" },
                v.id,
                esc(&what),
                esc(&val),
                esc(&when)
            );
        }
        s += "</ul></article>";
    }
    s + "</section></div>"
}

fn local_label(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%d.%m. %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

/// One series: latest value, age, and its trend over the chosen range
/// (REQ-UI-002).
pub fn render_sensor(
    v: &SeriesView,
    points: &[(i64, f64)],
    range_key: &str,
    range_ms: i64,
    live: Live,
    now_ms: i64,
) -> String {
    let from = now_ms - range_ms;
    let cols = chart::columns(
        points,
        from,
        now_ms,
        chart::COLUMNS,
        chart::hold_ms(v.meta.key.source),
    );
    let svg = chart::svg(
        &cols,
        &v.meta.unit,
        (&local_label(from), &local_label(now_ms)),
    );
    let mut s = format!(
        r#"<h1>{} · {}</h1><div class="facts">"#,
        esc(room_of(&v.meta)),
        esc(&what(&v.meta, room_of(&v.meta))),
    );
    match v.latest {
        Some((ts, x)) => {
            s += &format!(
                "<span>now <b>{}</b></span><span{}>measured {} ({})</span>",
                esc(&value(x, &v.meta.unit)),
                if is_stale(v, live, now_ms) {
                    r#" class="stale""#
                } else {
                    ""
                },
                esc(&age(now_ms, ts)),
                esc(&local_label(ts))
            )
        }
        None => s += "<span>no data yet</span>",
    }
    s += &format!(
        "<span>source <b>{}</b> {}</span></div><div class=\"ranges\">",
        v.meta.key.source,
        esc(&v.meta.key.source_id)
    );
    for (k, _, l) in chart::RANGES {
        s += &format!(
            r#"<a href="sensor/{}?range={k}"{}>{l}</a>"#,
            v.id,
            if k == range_key { r#" class="on""# } else { "" }
        );
    }
    s + "</div>" + &svg
}

/// Sources, batteries and the age of every series (REQ-UI-003).
/// The status page without battery trends (tests).
#[cfg(test)]
pub fn render_status(
    views: &[SeriesView],
    live: Live,
    now_ms: i64,
    health: &str,
    warnings: &[Warning],
) -> String {
    render_status_with(views, live, now_ms, health, warnings, &HashMap::new())
}

/// A year of each battery series, as its trend (REQ-ANA-002); blocking.
fn battery_forecasts(
    s: &AppState,
    now: i64,
) -> Result<HashMap<u32, haus_core::battery_trend::Forecast>, String> {
    const YEAR: i64 = 365 * 86_400_000;
    let store = s.ingest.store();
    let mut out = HashMap::new();
    for (id, m) in store.series().map_err(|e| e.to_string())? {
        if m.quantity != Quantity::BatteryVoltage {
            continue;
        }
        let low = if m.unit == "%" {
            s.warn.defaults.battery_pct
        } else {
            s.warn.defaults.battery_v
        };
        let p = store
            .range(id, now - YEAR, now)
            .map_err(|e| e.to_string())?;
        if let Some(f) = haus_core::battery_trend::forecast(&p, low, now) {
            out.insert(id, f);
        }
    }
    Ok(out)
}

/// "Mar 2027", "now", "more than 5 years" or "no decline yet".
fn replace_text(f: &haus_core::battery_trend::Forecast, now_ms: i64) -> String {
    use haus_core::battery_trend::FLAT_PER_MONTH;
    match f.low_at_ms {
        Some(t) if t <= now_ms => "now".into(),
        Some(t) => chrono::DateTime::from_timestamp_millis(t)
            .map(|d| format!("~{}", d.with_timezone(&chrono::Local).format("%b %Y")))
            .unwrap_or_default(),
        None if f.per_month <= -FLAT_PER_MONTH => "more than 5 years".into(),
        None => "no decline yet".into(),
    }
}

pub fn render_status_with(
    views: &[SeriesView],
    live: Live,
    now_ms: i64,
    health: &str,
    warnings: &[Warning],
    trends: &HashMap<u32, haus_core::battery_trend::Forecast>,
) -> String {
    let mut s = String::from("<h1>Status</h1>");
    if warnings.is_empty() {
        s += r#"<p class="facts"><span>No warnings.</span></p>"#;
    } else {
        s += "<h2>Warnings</h2><table><tr><th>Room</th><th>Warning</th><th>Since</th></tr>";
        for w in warnings {
            s += &format!(
                "<tr><td>{}</td><td>{} {}</td><td>{}</td></tr>",
                esc(&w.room),
                warn_icon(w.kind),
                esc(&w.message),
                w.since_ms.map(|t| esc(&age(now_ms, t))).unwrap_or_default()
            );
        }
        s += "</table>";
    }
    s += &source_chips(live);
    s += &format!(r#"<p class="facts"><span>{}</span></p>"#, esc(health));
    let batteries: Vec<&SeriesView> = views
        .iter()
        .filter(|v| v.meta.quantity == Quantity::BatteryVoltage)
        .collect();
    if !batteries.is_empty() {
        s += "<h2>Batteries</h2><table><tr><th>Sensor</th><th>Voltage</th><th>Measured</th><th>Trend / 30 d</th><th>Replace</th></tr>";
        for v in batteries {
            let (val, when) = v
                .latest
                .map(|(ts, x)| (value(x, &v.meta.unit), age(now_ms, ts)))
                .unwrap_or_else(|| ("–".into(), "no data".into()));
            let (trend, replace) = match trends.get(&v.id) {
                Some(f) => (
                    format!(
                        "{:+.2}{}",
                        f.per_month,
                        if v.meta.unit == "%" { " %" } else { " V" }
                    ),
                    replace_text(f, now_ms),
                ),
                None => ("–".into(), "needs 2 weeks of history".into()),
            };
            s += &format!(
                r#"<tr><td><a href="sensor/{}">{}</a></td><td class="num">{}</td><td>{}</td><td class="num">{}</td><td>{}</td></tr>"#,
                v.id,
                esc(&v.meta.name),
                esc(&val),
                esc(&when),
                esc(&trend),
                esc(&replace)
            );
        }
        s += "</table>";
    }
    let mut all: Vec<&SeriesView> = views.iter().collect();
    // Oldest first: what has gone quiet is what to look at.
    all.sort_by_key(|v| v.latest.map(|(ts, _)| ts).unwrap_or(i64::MIN));
    s += "<h2>All series</h2><table><tr><th>Room</th><th>Series</th><th>Source</th><th>Last value</th><th>Measured</th></tr>";
    for v in all {
        let (val, when) = v
            .latest
            .map(|(ts, x)| (value(x, &v.meta.unit), age(now_ms, ts)))
            .unwrap_or_else(|| ("–".into(), "no data".into()));
        s += &format!(
            r#"<tr{}><td>{}</td><td><a href="sensor/{}">{}</a></td><td>{}</td><td class="num">{}</td><td>{}</td></tr>"#,
            if is_stale(v, live, now_ms) {
                r#" class="stale""#
            } else {
                ""
            },
            esc(room_of(&v.meta)),
            v.id,
            esc(&what(&v.meta, room_of(&v.meta))),
            v.meta.key.source,
            esc(&val),
            esc(&when)
        );
    }
    s + "</table>"
}

pub(crate) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Every series with its newest point; blocking.
fn load_views(state: &AppState) -> Result<Vec<SeriesView>, String> {
    let store = state.ingest.store();
    let mut out = Vec::new();
    for (id, meta) in store.series().map_err(|e| e.to_string())? {
        out.push(SeriesView {
            id,
            latest: store.latest(id).map_err(|e| e.to_string())?,
            meta,
        });
    }
    Ok(out)
}

fn error(e: String) -> Response {
    tracing::error!("dashboard: {e}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        page(
            "Error",
            "<p class=\"empty\">The store could not be read.</p>",
        ),
    )
        .into_response()
}

async fn views(state: &AppState) -> Result<Vec<SeriesView>, String> {
    let s = state.clone();
    run_blocking(move || load_views(&s)).await
}

/// Every series with its recent points, as the warning rules and the house
/// view need them; blocking.
pub(crate) fn series_data(s: &AppState, now: i64) -> Result<Vec<warn::SeriesData>, String> {
    let store = s.ingest.store();
    let followed = s
        .loxone_followed
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_default();
    let mut data = Vec::new();
    for (id, meta) in store.series().map_err(|e| e.to_string())? {
        // The window, and the value standing at its start (however old:
        // a sensor stuck for months has no point inside the window).
        let from = now - warn::window_ms(&s.warn, &meta);
        let mut recent: Vec<(i64, f64)> = store
            .before(id, from)
            .map_err(|e| e.to_string())?
            .into_iter()
            .collect();
        recent.extend(store.range(id, from, now).map_err(|e| e.to_string())?);
        let live = match meta.key.source {
            Source::Loriot | Source::Wmbus => true,
            Source::Loxone => {
                followed.contains(&(meta.key.source_id.clone(), meta.key.field.clone()))
            }
        };
        data.push(warn::SeriesData {
            id,
            latest: recent.last().copied(),
            meta,
            recent,
            followed: live,
        });
    }
    Ok(data)
}

pub(crate) fn evaluate(
    data: &[warn::SeriesData],
    lv: Live,
    now: i64,
    cfg: &warn::WarnConfig,
) -> Vec<Warning> {
    let mut sources = vec![(Source::Loriot, lv.loriot)];
    if let Some(l) = lv.loxone {
        sources.push((Source::Loxone, l));
    }
    warn::evaluate(data, &sources, now, cfg)
}

/// The current warnings (REQ-WARN-001), evaluated from the store; blocking
/// reads off the runtime. An unreadable store gives no warnings, logged.
pub async fn warnings(state: &AppState) -> Vec<Warning> {
    let s = state.clone();
    let now = now_ms();
    let lv = live(state);
    let result = run_blocking(move || -> Result<Vec<Warning>, String> {
        let data = series_data(&s, now)?;
        Ok(evaluate(&data, lv, now, &s.warn))
    })
    .await;
    result.unwrap_or_else(|e| {
        tracing::error!("warnings: {e}");
        Vec::new()
    })
}

/// The warnings and the rooms' dew points from one pass over the store.
async fn warnings_and_air(state: &AppState) -> (Vec<Warning>, BTreeMap<String, RoomAir>) {
    let s = state.clone();
    let now = now_ms();
    let lv = live(state);
    let outside = crate::weather::outside_dew_point(now);
    let result = run_blocking(move || -> Result<_, String> {
        let data = series_data(&s, now)?;
        Ok((
            evaluate(&data, lv, now, &s.warn),
            room_air(&data, now, &s.warn, outside),
        ))
    })
    .await;
    result.unwrap_or_else(|e| {
        tracing::error!("warnings: {e}");
        (Vec::new(), BTreeMap::new())
    })
}

/// GET /api/warnings: each warning with a stable id and its severity
/// (REQ-WARN-007, seam avrabe/haus#82).
pub async fn warnings_api(State(state): State<AppState>) -> axum::Json<Vec<Alert>> {
    axum::Json(
        warnings(&state)
            .await
            .into_iter()
            .map(Warning::alert)
            .collect(),
    )
}

/// GET /
pub async fn overview_page(State(state): State<AppState>) -> Response {
    match views(&state).await {
        Ok(v) => {
            let (w, air) = warnings_and_air(&state).await;
            page(
                "Rooms",
                &render_overview_with(&v, live(&state), now_ms(), &w, &air),
            )
            .into_response()
        }
        Err(e) => error(e),
    }
}

/// GET /partials/overview
pub async fn overview_partial(State(state): State<AppState>) -> Response {
    match views(&state).await {
        Ok(v) => {
            let (w, air) = warnings_and_air(&state).await;
            Html(render_overview_with(&v, live(&state), now_ms(), &w, &air)).into_response()
        }
        Err(e) => error(e),
    }
}

#[derive(serde::Deserialize)]
pub struct RangeQuery {
    range: Option<String>,
}

/// A series and the points of its chart.
type SensorData = (
    SeriesView,
    Vec<(i64, f64)>,
    Option<haus_core::activity::Pattern>,
);

/// GET /sensor/{id}?range=1h|24h|7d|90d
/// Weeks of history the motion pattern uses.
const PATTERN_WEEKS: i64 = 8;

/// A timestamp's local (date, weekday from Monday, hour).
fn local_slot(t: i64) -> (i64, usize, usize) {
    use chrono::{Datelike, Timelike};
    let d = chrono::DateTime::from_timestamp_millis(t)
        .unwrap_or_default()
        .with_timezone(&chrono::Local);
    (
        d.date_naive().num_days_from_ce() as i64,
        d.weekday().num_days_from_monday() as usize,
        d.hour() as usize,
    )
}

/// The weekday × hour grid of a motion sensor, shaded by mean movements.
pub fn render_pattern(p: &haus_core::activity::Pattern) -> String {
    let mut s = format!(
        "<h2>When it sees movement</h2><p class=\"note\">Mean movements per hour, last {PATTERN_WEEKS} weeks ({} days with readings).</p>",
        p.days
    );
    if p.days == 0 {
        return s + r#"<p class="empty">No readings close enough together yet.</p>"#;
    }
    let max = p.mean.iter().flatten().cloned().fold(0.0, f64::max);
    s += r#"<div class="pattern"><table><tr><th></th>"#;
    for h in 0..24 {
        s += &format!(
            "<th>{}</th>",
            if h % 3 == 0 {
                h.to_string()
            } else {
                String::new()
            }
        );
    }
    s += "</tr>";
    for (wd, name) in ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"]
        .iter()
        .enumerate()
    {
        s += &format!("<tr><th>{name}</th>");
        for h in 0..24 {
            let v = p.mean[wd][h];
            let a = if max > 0.0 { v / max } else { 0.0 };
            s += &format!(r#"<td style="--a:{a:.2}" title="{name} {h:02}:00 {v:.1}"></td>"#);
        }
        s += "</tr>";
    }
    s + "</table></div>"
}

pub async fn sensor_page(
    State(state): State<AppState>,
    Path(id): Path<SeriesId>,
    Query(q): Query<RangeQuery>,
) -> Response {
    let (key, ms) = chart::range(q.range.as_deref());
    let now = now_ms();
    let s = state.clone();
    let loaded = run_blocking(move || -> Result<Option<SensorData>, String> {
        let store = s.ingest.store();
        let Some((_, meta)) = store
            .series()
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|(i, _)| *i == id)
        else {
            return Ok(None);
        };
        // Start early enough that the value standing at the range start shows.
        let hold = chart::hold_ms(meta.key.source);
        let points = store
            .range(id, now - ms - hold, now)
            .map_err(|e| e.to_string())?;
        let latest = store.latest(id).map_err(|e| e.to_string())?;
        // A motion counter also gets its weekly pattern (REQ-ANA-003).
        let pattern = if meta.quantity == Quantity::Motion {
            let p = store
                .range(id, now - PATTERN_WEEKS * 7 * 86_400_000, now)
                .map_err(|e| e.to_string())?;
            Some(haus_core::activity::weekly(&p, local_slot))
        } else {
            None
        };
        Ok(Some((SeriesView { id, meta, latest }, points, pattern)))
    })
    .await;
    match loaded {
        Ok(Some((v, points, pattern))) => page(
            &v.meta.name,
            &(render_sensor(&v, &points, key, ms, live(&state), now)
                + &pattern.map(|p| render_pattern(&p)).unwrap_or_default()),
        )
        .into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            page("Not found", "<p class=\"empty\">No such series.</p>"),
        )
            .into_response(),
        Err(e) => error(e),
    }
}

/// GET /status
pub async fn status_page(State(state): State<AppState>) -> Response {
    match views(&state).await {
        Ok(v) => {
            let health = format!(
                "{} series in the store, version {}",
                v.len(),
                env!("CARGO_PKG_VERSION")
            );
            let now = now_ms();
            let st = state.clone();
            let batteries = run_blocking(move || battery_forecasts(&st, now))
                .await
                .unwrap_or_else(|e| {
                    tracing::error!("battery trends: {e}");
                    HashMap::new()
                });
            page(
                "Status",
                &render_status_with(
                    &v,
                    live(&state),
                    now,
                    &health,
                    &warnings(&state).await,
                    &batteries,
                ),
            )
            .into_response()
        }
        Err(e) => error(e),
    }
}

/// GET /static/haus.css and /static/htmx-2.0.4.min.js
/// What makes haus installable on a home screen: there it opens without
/// the browser's bars (the only way to full screen on iPad browsers).
const MANIFEST: &str = include_str!("../assets/manifest.webmanifest");
const ICON_180: &[u8] = include_bytes!("../assets/icon-180.png");
const ICON_512: &[u8] = include_bytes!("../assets/icon-512.png");

pub async fn static_file(Path(name): Path<String>) -> Response {
    let (body, ctype): (&[u8], &str) = match name.as_str() {
        "haus.css" => (CSS.as_bytes(), "text/css; charset=utf-8"),
        "haus.js" => (JS.as_bytes(), "text/javascript; charset=utf-8"),
        "htmx-2.0.4.min.js" => (HTMX.as_bytes(), "text/javascript; charset=utf-8"),
        "manifest.webmanifest" => (MANIFEST.as_bytes(), "application/manifest+json"),
        "icon-180.png" => (ICON_180, "image/png"),
        "icon-512.png" => (ICON_512, "image/png"),
        n => match crate::house_view::ASSETS.iter().find(|(a, _)| *a == n) {
            Some((_, body)) => (body.as_bytes(), "text/javascript; charset=utf-8"),
            None => return StatusCode::NOT_FOUND.into_response(),
        },
    };
    (
        [
            (header::CONTENT_TYPE, ctype),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::tests::test_state;
    use haus_core::store::{Point, SeriesKey};
    use haus_core::AppConfig;

    const NOW: i64 = 1_800_000_000_000;
    const MIN: i64 = 60_000;

    fn view(
        id: u32,
        src: Source,
        q: Quantity,
        name: &str,
        room: Option<&str>,
        age_ms: Option<i64>,
        v: f64,
    ) -> SeriesView {
        SeriesView {
            id,
            meta: SeriesMeta {
                key: SeriesKey::new(src, format!("s{id}"), "f"),
                quantity: q,
                unit: match q {
                    Quantity::Temperature => "°C".into(),
                    Quantity::Humidity | Quantity::ValvePosition => "%".into(),
                    Quantity::BatteryVoltage => "V".into(),
                    _ => String::new(),
                },
                name: name.into(),
                room: room.map(str::to_string),
            },
            latest: age_ms.map(|a| (NOW - a, v)),
        }
    }

    fn sample() -> Vec<SeriesView> {
        vec![
            view(
                0,
                Source::Loriot,
                Quantity::Humidity,
                "Cellar",
                None,
                Some(2 * 3600 * 1000),
                71.0,
            ),
            view(
                1,
                Source::Loriot,
                Quantity::Temperature,
                "Cellar",
                None,
                Some(2 * MIN),
                18.88,
            ),
            view(
                2,
                Source::Loriot,
                Quantity::BatteryVoltage,
                "Cellar",
                None,
                Some(2 * MIN),
                3.1,
            ),
            view(
                3,
                Source::Loxone,
                Quantity::Temperature,
                "Room A sensor",
                Some("Room A"),
                Some(5 * 3600 * 1000),
                21.5,
            ),
            view(
                4,
                Source::Loxone,
                Quantity::ValvePosition,
                "Valve <b>",
                Some("Room A"),
                Some(10 * MIN),
                40.0,
            ),
            view(
                5,
                Source::Loxone,
                Quantity::Heating,
                "Controller",
                Some("Room A"),
                None,
                0.0,
            ),
        ]
    }

    // rivet: verifies DD-020
    // rivet: verifies REQ-UI-011
    #[test]
    fn a_sensor_to_check_reads_short_and_an_alarm_keeps_its_message() {
        let lox = view(
            950,
            Source::Loxone,
            Quantity::Temperature,
            "Temperatur Fenster",
            Some("Diele"),
            Some(MIN),
            18.1,
        );
        let lora = view(
            951,
            Source::Loriot,
            Quantity::Temperature,
            "Keller Sensor",
            None,
            Some(MIN),
            9.0,
        );
        let views = [lox.clone(), lora.clone()];
        let meta = |id: u32| views.iter().find(|v| v.id == id).map(|v| &v.meta);
        let w = |kind, series: Vec<u32>, since: Option<i64>| Warning {
            kind,
            room: "Diele".into(),
            series,
            message: "the long message".into(),
            since_ms: since,
        };
        let stuck = w(Kind::SensorStuck, vec![950], Some(NOW - 3 * 86_400_000));
        assert_eq!(
            short_text(&stuck, meta, NOW),
            "Check Fenster: no change for 3 d"
        );
        let silent = w(Kind::SensorSilent, vec![951], Some(NOW - 181 * MIN));
        assert_eq!(
            short_text(&silent, meta, NOW),
            "Check Keller Sensor: no data for 3 h"
        );
        let battery = w(Kind::BatteryLow, vec![951], Some(NOW));
        assert_eq!(
            short_text(&battery, meta, NOW),
            "Check Keller Sensor: battery low"
        );
        // An alarm, or a series not found, keeps the full message.
        assert_eq!(
            short_text(&w(Kind::TooCold, vec![950], None), meta, NOW),
            "the long message"
        );
        assert_eq!(
            short_text(&w(Kind::SensorStuck, vec![9], None), meta, NOW),
            "the long message"
        );
        // A check is a note on the room card; only an alarm marks the card.
        let live = Live {
            loriot: true,
            loxone: Some(true),
        };
        let html = render_overview(
            std::slice::from_ref(&lox),
            live,
            NOW,
            std::slice::from_ref(&stuck),
        );
        assert!(
            html.contains("Check Fenster: no change for 3 d")
                && html.contains(r#"class="warn check""#),
            "{html}"
        );
        assert!(!html.contains(r#"class="room warned""#), "{html}");
        let html = render_overview(&[lox], live, NOW, &[w(Kind::TooCold, vec![950], None)]);
        assert!(html.contains(r#"class="room warned""#));
    }

    // rivet: verifies REQ-UI-007
    // rivet: verifies DD-018
    #[test]
    fn labels_drop_the_room_and_quantity_and_the_operator_file_wins() {
        let m = |id: u32, name: &str, room: &str| {
            view(
                id,
                Source::Loxone,
                Quantity::Temperature,
                name,
                Some(room),
                Some(MIN),
                20.0,
            )
            .meta
        };
        assert_eq!(
            what(&m(900, "Temperatur Küche", "Küche"), "Küche"),
            "Temperature (f)"
        );
        assert_eq!(
            what(&m(901, "Touch Gästebad Spiegel", "Gästebad"), "Gästebad"),
            "Temperature · Touch Spiegel (f)"
        );
        // A LoRaWAN sensor is its own room: only the quantity.
        let lora = view(
            902,
            Source::Loriot,
            Quantity::Humidity,
            "Cellar",
            None,
            Some(MIN),
            50.0,
        )
        .meta;
        assert_eq!(what(&lora, room_of(&lora)), "Humidity");
        // The operator's label replaces the derived one (keys used only here,
        // as LABELS is set once per process).
        let _ = LABELS.set(haus_core::label::Labels::parse(r#"{"s903/f": "Fenster"}"#).unwrap());
        assert_eq!(
            what(&m(903, "Temperatur Küche", "Küche"), "Küche"),
            "Temperature · Fenster (f)"
        );
        assert_eq!(
            what(&m(904, "Temperatur Küche", "Küche"), "Küche"),
            "Temperature (f)"
        );
        // An unreadable file stops startup naming the setting.
        let e = load_labels(Some("/nonexistent/labels.json")).unwrap_err();
        assert!(e.starts_with("HAUS_LABELS /nonexistent/labels.json"), "{e}");
    }

    // rivet: verifies REQ-UI-001
    // rivet: verifies DD-002
    #[test]
    fn overview_groups_rooms_shows_ages_and_marks_stale_values() {
        let live = Live {
            loriot: true,
            loxone: Some(true),
        };
        let html = render_overview(&sample(), live, NOW, &[]);
        // Rooms in order, each a card; the battery is not on the overview.
        let cellar = html.find("<h2>Cellar</h2>").expect("Cellar room");
        let room_a = html.find("<h2>Room A</h2>").expect("Room A room");
        assert!(cellar < room_a);
        assert!(!html.contains("sensor/2\""), "battery on the overview");
        // Temperature before humidity within a room.
        assert!(html.find("sensor/1\"").unwrap() < html.find("sensor/0\"").unwrap());
        // Values with units and ages.
        assert!(
            html.contains("18.9 °C") && html.contains("2 min ago"),
            "{html}"
        );
        // LoRaWAN humidity 2 h old: stale. Loxone 5 h old while connected: not.
        let li = |id: u32| {
            let i = html.find(&format!("sensor/{id}\"")).unwrap();
            html[..i]
                .rfind("<li")
                .map(|j| html[j..i].to_string())
                .unwrap()
        };
        assert!(li(0).contains("stale"), "{}", li(0));
        assert!(!li(1).contains("stale"));
        assert!(!li(3).contains("stale"));
        // No value yet, or silent for months: not on the overview.
        assert!(!html.contains("sensor/5\""));
        let mut old = sample();
        old[1].latest = Some((NOW - OVERVIEW_MAX_AGE_MS - 1, 5.0));
        assert!(!render_overview(&old, live, NOW, &[]).contains("sensor/1\""));
        // Names are escaped ("Valve" is dropped from a valve's label).
        assert!(html.contains("Valve · &lt;b&gt;") && !html.contains("<b>"));
        // The overview refreshes itself.
        assert!(html.contains(r#"hx-get="partials/overview""#));

        // Loxone down: every Loxone value is stale, LoRaWAN unaffected.
        let html = render_overview(
            &sample(),
            Live {
                loriot: true,
                loxone: Some(false),
            },
            NOW,
            &[],
        );
        assert!(html.contains("Loxone not connected"));
        let i = html.find("sensor/3\"").unwrap();
        assert!(html[html[..i].rfind("<li").unwrap()..i].contains("stale"));
    }

    // rivet: verifies REQ-UI-003
    #[test]
    fn status_lists_sources_batteries_and_oldest_series_first() {
        let html = render_status(
            &sample(),
            Live {
                loriot: false,
                loxone: Some(true),
            },
            NOW,
            "6 series",
            &[],
        );
        assert!(html.contains("LoRaWAN not connected") && html.contains("Loxone connected"));
        assert!(html.contains("<h2>Batteries</h2>") && html.contains("3.1 V"));
        // The series without data comes first, then the oldest.
        let first = html.find("sensor/5\"").unwrap();
        let oldest = html.find("sensor/3\"").unwrap();
        let newest = html.find("sensor/1\"").unwrap();
        assert!(first < oldest && oldest < newest);
    }

    #[test]
    fn sensor_page_has_trend_ranges_and_age() {
        let v = &sample()[1];
        let pts: Vec<(i64, f64)> = (0..200)
            .map(|i| (NOW - i * 10 * MIN, 18.0 + i as f64 / 100.0))
            .rev()
            .collect();
        let html = render_sensor(
            v,
            &pts,
            "24h",
            86_400_000,
            Live {
                loriot: true,
                loxone: None,
            },
            NOW,
        );
        assert!(html.contains("<svg") && html.contains(r#"class="line""#));
        assert!(html.contains(r#"href="sensor/1?range=24h" class="on""#));
        assert!(html.contains("2 min ago"));
        for (k, _, _) in chart::RANGES {
            assert!(html.contains(&format!("range={k}")));
        }
    }

    // rivet: verifies REQ-ANA-002
    #[test]
    fn the_status_page_shows_each_batterys_trend_and_replacement() {
        use haus_core::battery_trend::Forecast;
        let views = sample();
        let live = Live {
            loriot: true,
            loxone: Some(true),
        };
        let at = |f| render_status_with(&views, live, NOW, "x", &[], &[(2, f)].into());
        let html = at(Forecast {
            days: 40,
            per_month: -0.12,
            low_at_ms: Some(NOW + 100 * 86_400_000),
        });
        assert!(
            html.contains("Trend / 30 d") && html.contains("-0.12 V"),
            "{html}"
        );
        let month = chrono::DateTime::from_timestamp_millis(NOW + 100 * 86_400_000)
            .unwrap()
            .with_timezone(&chrono::Local)
            .format("~%b %Y")
            .to_string();
        assert!(html.contains(&month), "{month}");
        let flat = Forecast {
            days: 40,
            per_month: 0.0,
            low_at_ms: None,
        };
        assert!(at(flat).contains("no decline yet"));
        let slow = Forecast {
            per_month: -0.01,
            ..flat
        };
        assert!(at(slow).contains("more than 5 years"));
        let due = Forecast {
            low_at_ms: Some(NOW),
            ..slow
        };
        assert!(at(due).contains(">now<"));
        assert!(
            render_status_with(&views, live, NOW, "x", &[], &HashMap::new())
                .contains("needs 2 weeks of history")
        );
    }

    // rivet: verifies REQ-ANA-003
    #[test]
    fn a_motion_sensor_shows_its_week_as_a_grid() {
        use haus_core::activity::Pattern;
        let mut mean = [[0.0; 24]; 7];
        mean[0][8] = 12.0; // Monday 08:00, the busiest hour
        mean[5][20] = 3.0;
        let html = render_pattern(&Pattern { mean, days: 40 });
        assert!(html.contains("40 days with readings"), "{html}");
        assert!(html.contains(r#"style="--a:1.00" title="Mo 08:00 12.0""#));
        assert!(html.contains(r#"style="--a:0.25" title="Sa 20:00 3.0""#));
        assert_eq!(html.matches("<td ").count(), 7 * 24);
        assert!(render_pattern(&Pattern {
            mean: [[0.0; 24]; 7],
            days: 0
        })
        .contains("No readings close enough together yet."));
    }

    // rivet: verifies REQ-ANA-001
    #[test]
    fn rooms_show_their_dew_point_and_whether_airing_helps() {
        use haus_core::humidity::Airing;
        let data = |v: SeriesView| warn::SeriesData {
            id: v.id,
            meta: v.meta,
            latest: v.latest,
            recent: v.latest.into_iter().collect(),
            followed: true,
        };
        let views = vec![
            view(
                1,
                Source::Loriot,
                Quantity::Temperature,
                "Keller",
                None,
                Some(2 * MIN),
                14.0,
            ),
            view(
                2,
                Source::Loriot,
                Quantity::Humidity,
                "Keller",
                None,
                Some(2 * MIN),
                78.0,
            ),
            // An outdoor room is not a room to air.
            view(
                3,
                Source::Loxone,
                Quantity::Temperature,
                "T",
                Some("Terrasse"),
                Some(2 * MIN),
                20.0,
            ),
            view(
                4,
                Source::Loxone,
                Quantity::Humidity,
                "H",
                Some("Terrasse"),
                Some(2 * MIN),
                90.0,
            ),
            // Temperature without humidity: no dew point.
            view(
                5,
                Source::Loxone,
                Quantity::Temperature,
                "T",
                Some("Flur"),
                Some(2 * MIN),
                20.0,
            ),
        ];
        let d: Vec<warn::SeriesData> = views.iter().cloned().map(data).collect();
        let mut cfg = warn::WarnConfig::default();
        cfg.rooms.insert(
            "Terrasse".into(),
            warn::RoomSettings {
                outdoor: true,
                ..Default::default()
            },
        );
        // A humid summer day: outside dew point 16 °C over a 14 °C cellar.
        let air = room_air(&d, NOW, &cfg, Some(16.0));
        assert_eq!(air.keys().collect::<Vec<_>>(), vec!["Keller"]);
        let k = air["Keller"];
        assert!((k.dew_point - 10.25).abs() < 0.1, "{}", k.dew_point);
        assert_eq!(k.airing, Some(Airing::Condenses));
        let live = Live {
            loriot: true,
            loxone: Some(true),
        };
        let html = render_overview_with(&views, live, NOW, &[], &air);
        assert!(
            html.contains("Dew point") && html.contains("10.2 °C"),
            "{html}"
        );
        assert!(html.contains("keep closed: outside air would condense"));
        // Without an outside value the dew point still shows.
        let air = room_air(&d, NOW, &cfg, None);
        assert_eq!(air["Keller"].airing, None);
        assert!(render_overview_with(&views, live, NOW, &[], &air)
            .contains("no outside value to compare"));
    }

    // rivet: verifies REQ-WARN-001
    #[test]
    fn warnings_show_on_their_room_and_on_the_status_page() {
        let live = Live {
            loriot: true,
            loxone: Some(false),
        };
        let w = vec![
            Warning {
                kind: Kind::MouldRisk,
                room: "Room A".into(),
                series: vec![4],
                message: "RH <x> at or above 65 % for 4 h: mould risk".into(),
                since_ms: Some(NOW - 4 * 3_600_000),
            },
            Warning {
                kind: Kind::SourceDown,
                room: "loxone".into(),
                series: vec![],
                message: "loxone is not connected".into(),
                since_ms: None,
            },
        ];
        let html = render_overview(&sample(), live, NOW, &w);
        // On Room A's card, escaped; the card is marked.
        let card = &html[html.find("<h2>Room A</h2>").unwrap()..];
        let card = &card[..card.find("</article>").unwrap()];
        assert!(
            card.contains("mould risk") && card.contains("RH &lt;x&gt;"),
            "{card}"
        );
        assert!(html.contains(r#"<article class="room warned"><h2>Room A</h2>"#));
        // Not on another room's card.
        let other = &html[html.find("<h2>Cellar</h2>").unwrap()..];
        assert!(!other[..other.find("</article>").unwrap()].contains("mould"));
        // A source warning sits above the rooms.
        assert!(html.find("loxone is not connected").unwrap() < html.find("<section").unwrap());
        // The status page lists both, with the age.
        let st = render_status(&sample(), live, NOW, "x", &w);
        assert!(
            st.contains("<h2>Warnings</h2>")
                && st.contains("4 h ago")
                && st.contains("not connected")
        );
        assert!(render_status(&sample(), live, NOW, "x", &[]).contains("No warnings."));
    }

    #[test]
    fn ages_read_naturally() {
        assert_eq!(age(NOW, NOW), "just now");
        assert_eq!(age(NOW, NOW - 5 * MIN), "5 min ago");
        assert_eq!(age(NOW, NOW - 3 * 3600 * 1000), "3 h ago");
        assert_eq!(age(NOW, NOW - 3 * 86_400_000), "3 d ago");
        assert_eq!(
            esc(r#"<a href="x">'&"#),
            "&lt;a href=&quot;x&quot;&gt;&#39;&amp;"
        );
    }

    // rivet: verifies REQ-UI-004
    // rivet: verifies DD-008
    #[test]
    fn the_only_scripts_are_htmx_and_hauss_own() {
        let page = page("t", "b").0;
        // htmx, vendored, and haus.js, haus's own few lines for the switcher.
        assert_eq!(page.matches("<script").count(), 2, "{page}");
        assert!(page.contains(r#"<script src="static/htmx-2.0.4.min.js" defer>"#));
        assert!(page.contains(r#"<script src="static/haus.js" defer>"#));
        assert!(
            JS.len() < 1024 && !JS.contains("http"),
            "haus.js stays small and local"
        );
        assert!(!page.contains("wasm"));
        // The vendored file is the published htmx 2.0.4 (sha256 checked
        // against unpkg when vendored).
        assert!(HTMX.starts_with("var htmx=function()") || HTMX.contains("htmx"));
        assert_eq!(HTMX.len(), 50917);
        // No JavaScript toolchain in the repository.
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for f in [
            "package.json",
            "package-lock.json",
            "crates/loriot-web",
            "Trunk.toml",
        ] {
            assert!(!root.join(f).exists(), "{f} is back");
        }
    }

    // rivet: verifies REQ-UI-008
    // rivet: verifies DD-015
    #[test]
    fn pages_link_relative_to_the_base_path() {
        assert_eq!(parse_base_path(None).unwrap(), "");
        for empty in ["", "/", " "] {
            assert_eq!(parse_base_path(Some(empty)).unwrap(), "", "{empty:?}");
        }
        assert_eq!(parse_base_path(Some("/haus")).unwrap(), "/haus");
        assert_eq!(parse_base_path(Some("/haus/")).unwrap(), "/haus");
        assert_eq!(parse_base_path(Some("/a/b-c_1.2")).unwrap(), "/a/b-c_1.2");
        for bad in ["haus", "/haus//x", "/../x", "/a/.", "/ha us", "/h\"x", "//"] {
            assert!(parse_base_path(Some(bad)).is_err(), "{bad:?}");
        }
        // The template is the only place with the prefix: no other URL in
        // a page or partial starts with "/".
        let page = page("t", "b").0;
        assert!(page.contains(r#"<base href="/">"#), "{page}");
        let live = Live {
            loriot: true,
            loxone: Some(true),
        };
        let views = sample();
        let pages = [
            page,
            render_overview(&views, live, NOW, &[]),
            render_sensor(&views[1], &[], "24h", 86_400_000, live, NOW),
            render_status(&views, live, NOW, "x", &[]),
        ];
        assert!(pages[1].contains(r#"href="sensor/1""#), "{}", pages[1]);
        for html in pages {
            let html = html.replacen(r#"<base href="/">"#, "", 1);
            for attr in ["href=\"/", "src=\"/", "hx-get=\"/", "action=\"/"] {
                assert!(!html.contains(attr), "{attr} in {html}");
            }
        }
    }

    // rivet: verifies REQ-UI-009
    // rivet: verifies DD-016
    // rivet: verifies REQ-UI-015
    #[test]
    fn the_app_switcher_renders_exactly_the_file_and_nothing_when_unset() {
        let dir = std::env::temp_dir().join(format!("haus-nav-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("nav.json");
        std::fs::write(
            &f,
            r#"{"version": 1, "home": {"name": "host", "url": "/"},
                "apps": [{"id": "warte", "name": "warte", "url": "/warte/"},
                         {"id": "haus", "name": "haus", "url": "/haus/", "desc": "Climate"}]}"#,
        )
        .unwrap();
        let fs = f.to_str().unwrap();
        // Unset: the page is byte-identical to the template without a switcher.
        assert_eq!(nav_html(None, None).unwrap(), "");
        let plain = page_with_nav("t", "b", "").0;
        assert_eq!(plain, page("t", "b").0);
        assert!(!plain.contains("apps") && !plain.contains("{{NAV}}"));
        // Set: 1 + apps links, as given (site-absolute, not against the base).
        let nav = nav_html(Some(fs), Some("haus")).unwrap();
        let html = page_with_nav("t", "b", &nav).0;
        let start = html.find(r#"<details class="appswitch">"#).unwrap();
        let block = &html[start..start + html[start..].find("</nav>").unwrap()];
        let hrefs: Vec<&str> = block
            .split("href=\"")
            .skip(1)
            .map(|r| r.split('"').next().unwrap())
            .collect();
        assert_eq!(hrefs, vec!["/", "/warte/", "/haus/"], "{block}");
        assert!(
            block.contains(r#"<a href="/haus/" aria-current="page"><span class="mark" aria-hidden="true">H</span><b>haus</b><span>Climate</span></a>"#),
            "{block}"
        );
        // Outside the switcher no link leaves the base path.
        let rest = html
            .replacen(block, "", 1)
            .replacen(r#"<base href="/">"#, "", 1);
        assert!(!rest.contains("href=\"/"), "{rest}");
        // Half a configuration, or a file that breaks the contract: refused.
        assert!(nav_html(Some(fs), None)
            .unwrap_err()
            .contains("HAUS_NAV_SELF"));
        assert!(nav_html(None, Some("haus"))
            .unwrap_err()
            .contains("HAUS_NAV"));
        assert!(nav_html(Some(fs), Some("photos"))
            .unwrap_err()
            .contains("self"));
        // Version 2 with a mark (REQ-UI-015): the mark replaces the letter.
        std::fs::write(
            &f,
            r#"{"version": 2, "home": {"name": "host", "url": "/"},
                "apps": [{"id": "haus", "name": "haus", "url": "/haus/", "mark": "家"}]}"#,
        )
        .unwrap();
        assert!(nav_html(Some(fs), Some("haus"))
            .unwrap()
            .contains(r#"<span class="mark" aria-hidden="true">家</span><b>haus</b>"#));
        std::fs::write(
            &f,
            r#"{"version": 3, "home": {"name": "h", "url": "/"}, "apps": []}"#,
        )
        .unwrap();
        assert!(nav_html(Some(fs), Some("haus"))
            .unwrap_err()
            .contains("version"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn app(state: AppState) -> axum::Router {
        use axum::routing::get;
        axum::Router::new()
            .route("/", get(overview_page))
            .route("/partials/overview", get(overview_partial))
            .route("/sensor/{id}", get(sensor_page))
            .route("/status", get(status_page))
            .route("/static/{name}", get(static_file))
            .route("/api/warnings", get(warnings_api))
            .with_state(state)
    }

    async fn get(app: &axum::Router, uri: &str) -> (StatusCode, String) {
        use tower::ServiceExt;
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::get(uri)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = r.status();
        let body = axum::body::to_bytes(r.into_body(), 10 << 20).await.unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    // The page can be installed on a home screen, where it opens without
    // the browser's bars; the manifest names only files haus serves.
    // rivet: verifies DD-022
    // rivet: verifies REQ-UI-013
    #[tokio::test]
    async fn the_page_is_installable_as_a_home_screen_app() {
        use tower::ServiceExt;
        let app = app(test_state("manifest", AppConfig::default()));
        let page = page("x", "").0;
        assert!(page.contains(r#"<link rel="manifest" href="static/manifest.webmanifest">"#));
        assert!(page.contains(r#"<link rel="apple-touch-icon" href="static/icon-180.png">"#));
        assert!(page.contains(r#"name="apple-mobile-web-app-capable" content="yes""#));
        let (s, m) = get(&app, "/static/manifest.webmanifest").await;
        assert_eq!(s, StatusCode::OK);
        let m: serde_json::Value = serde_json::from_str(&m).unwrap();
        assert_eq!(m["display"], "fullscreen");
        // No start_url: the app starts on the page it was added from.
        assert!(m.get("start_url").is_none());
        for icon in m["icons"].as_array().unwrap() {
            let src = icon["src"].as_str().unwrap();
            let r = app
                .clone()
                .oneshot(
                    axum::http::Request::get(format!("/static/{src}"))
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK, "{src}");
            assert_eq!(r.headers()[header::CONTENT_TYPE], "image/png");
            let body = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
            assert!(body.starts_with(b"\x89PNG\r\n\x1a\n"), "{src}");
        }
    }

    // rivet: verifies REQ-WARN-006
    #[tokio::test]
    async fn warnings_see_the_value_standing_long_before_the_window() {
        let state = test_state("dash-stuck", AppConfig::default());
        let store = state.ingest.store().clone();
        let meta = view(
            9,
            Source::Loxone,
            Quantity::Temperature,
            "Touch temperature",
            Some("Bathroom"),
            None,
            0.0,
        )
        .meta;
        let id = store.ensure_series(&meta).unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        let day = 24 * 60 * MIN;
        // Last real change 80 days ago, repeated at a reconnect an hour ago.
        store
            .write(&[
                Point {
                    series: id,
                    ts_ms: now - 80 * day,
                    value: 27.7,
                },
                Point {
                    series: id,
                    ts_ms: now - 60 * MIN,
                    value: 27.7,
                },
            ])
            .unwrap();
        // Not followed live yet (no Miniserver mapping): no judgement at all.
        assert!(warnings(&state)
            .await
            .iter()
            .all(|w| w.kind != Kind::SensorStuck));
        *state.loxone_followed.write().unwrap() =
            Some([(meta.key.source_id.clone(), meta.key.field.clone())].into());
        let w = warnings(&state).await;
        let stuck: Vec<_> = w.iter().filter(|w| w.kind == Kind::SensorStuck).collect();
        assert_eq!(stuck.len(), 1, "{w:?}");
        assert_eq!(stuck[0].since_ms, Some(now - 80 * day));
        assert!(!w.iter().any(|w| w.kind == Kind::TooWarm), "{w:?}");
    }

    #[tokio::test]
    async fn routes_answer() {
        let state = test_state("dash-routes", AppConfig::default());
        let store = state.ingest.store().clone();
        let id = store.ensure_series(&sample()[1].meta).unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        store
            .write(&[Point {
                series: id,
                ts_ms: now - MIN,
                value: 19.5,
            }])
            .unwrap();
        let app = app(state);
        let (s, b) = get(&app, "/").await;
        assert_eq!(s, StatusCode::OK);
        assert!(b.contains("19.5 °C") && b.contains("<title>Rooms · haus</title>"));
        let (s, b) = get(&app, "/partials/overview").await;
        assert_eq!(s, StatusCode::OK);
        assert!(b.starts_with(r#"<div id="overview""#));
        let (s, b) = get(&app, &format!("/sensor/{id}?range=7d")).await;
        assert_eq!(s, StatusCode::OK);
        assert!(b.contains(r#"range=7d" class="on""#));
        assert_eq!(get(&app, "/sensor/999").await.0, StatusCode::NOT_FOUND);
        assert_eq!(get(&app, "/status").await.0, StatusCode::OK);
        let (s, b) = get(&app, "/api/warnings").await;
        assert_eq!(s, StatusCode::OK);
        // 19.5 °C in Kitchen: no climate warning; the source is not connected.
        assert!(b.starts_with('[') && b.contains("\"source_down\""), "{b}");
        assert!(
            b.contains(r#""severity":"alarm""#) && b.contains(r#""id":""#),
            "{b}"
        );
        assert_eq!(get(&app, "/static/haus.css").await.0, StatusCode::OK);
        assert_eq!(
            get(&app, "/static/htmx-2.0.4.min.js").await.0,
            StatusCode::OK
        );
        assert_eq!(
            get(&app, "/static/../Cargo.toml").await.0,
            StatusCode::NOT_FOUND
        );
    }

    // rivet: verifies REQ-STORE-001
    #[tokio::test(flavor = "current_thread")]
    async fn the_runtime_stays_responsive_while_a_long_trend_is_read() {
        let _serial = crate::state::tests::serial().await;
        let state = test_state("dash-responsive", AppConfig::default());
        let store = state.ingest.store().clone();
        let id = store.ensure_series(&sample()[3].meta).unwrap();
        // 90 days at one point a minute: about 130 000 points.
        let now = chrono::Utc::now().timestamp_millis();
        let pts: Vec<Point> = (0..130_000)
            .map(|i| Point {
                series: id,
                ts_ms: now - i * MIN,
                value: (i % 50) as f64,
            })
            .collect();
        for c in pts.chunks(50_000) {
            store.write(c).unwrap();
        }
        let app = app(state);

        let (resp, ticks, took) =
            crate::api::tests::ticks_during(get(&app, &format!("/sensor/{id}?range=90d"))).await;
        let (status, body) = resp;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(r#"class="line""#));
        // The read must not run on the runtime: the 5 ms ticker keeps ticking.
        crate::api::tests::assert_runtime_was_free(ticks, took, "/sensor 90d");
    }
}
