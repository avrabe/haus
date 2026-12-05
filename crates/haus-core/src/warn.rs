//! Warnings: values that need attention (REQ-WARN-001..005, DD-014).
//!
//! A pure evaluation over each series' metadata, its recent points and the
//! sources' connection state at a given time. No stored state, no
//! notifications; the same input always gives the same warnings.

use crate::store::{Quantity, SeriesMeta, Source};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

/// Thresholds; every field has a default, every room can override.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Thresholds {
    /// Mould risk: humidity at or above this, % …
    pub mould_rh: f64,
    /// … for this many hours without a break.
    pub mould_hours: f64,
    /// Too cold below this air temperature, °C.
    pub cold_c: f64,
    /// Too warm above this air temperature, °C.
    pub warm_c: f64,
    /// A LoRaWAN sensor without a value for this many minutes is silent.
    pub silent_minutes: f64,
    /// Battery low below this voltage, V …
    pub battery_v: f64,
    /// … or below this level when the battery reports %.
    pub battery_pct: f64,
    /// Heating anomaly: valve at or above this opening, % …
    pub valve_open_pct: f64,
    /// … for this many hours …
    pub valve_hours: f64,
    /// … while the room warmed by less than this, K.
    pub valve_min_rise_k: f64,
    /// A Loxone temperature or humidity unchanged for this many hours is
    /// stuck (a sensor that stopped sending, e.g. an empty battery: the
    /// Miniserver keeps repeating its last value).
    pub stuck_hours: f64,
    /// Cold radiator: a radiator never warmer than this, °C, …
    pub radiator_cold_c: f64,
    /// … for this many days …
    pub radiator_days: f64,
    /// … while another radiator of the house reached this, °C (the heating
    /// delivered hot water) …
    pub radiator_warm_c: f64,
    /// … and, where the room has a valve, it was open at or above
    /// `valve_open_pct` for at least this share of the time, %.
    pub radiator_valve_share_pct: f64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            mould_rh: 65.0,
            mould_hours: 4.0,
            cold_c: 16.0,
            warm_c: 26.0,
            silent_minutes: 60.0,
            battery_v: 2.6,
            battery_pct: 20.0,
            valve_open_pct: 50.0,
            valve_hours: 2.0,
            valve_min_rise_k: 0.3,
            stuck_hours: 72.0,
            radiator_cold_c: 25.0,
            radiator_days: 7.0,
            radiator_warm_c: 35.0,
            radiator_valve_share_pct: 50.0,
        }
    }
}

/// Per-room settings on top of the defaults.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct RoomSettings {
    /// Outdoor: no climate warnings (outdoor humidity is not mould risk).
    pub outdoor: bool,
    /// Frost-only: only warn below this temperature (cellar, garage); no
    /// warm or comfort warnings.
    pub frost_c: Option<f64>,
    pub mould_rh: Option<f64>,
    pub cold_c: Option<f64>,
    pub warm_c: Option<f64>,
    /// Radiators here are off on purpose: no cold-radiator warning.
    pub unheated: bool,
}

/// The HAUS_WARNINGS file.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct WarnConfig {
    pub defaults: Thresholds,
    pub rooms: HashMap<String, RoomSettings>,
    /// Series whose name contains one of these are not room air (floor
    /// probes, radiators, valve actuators).
    pub not_air: Vec<String>,
}

impl Default for WarnConfig {
    fn default() -> Self {
        Self {
            defaults: Thresholds::default(),
            rooms: HashMap::new(),
            not_air: [
                "Fußboden",
                "Heizkörper",
                "Stellantrieb",
                "Radiator",
                "Floor",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    MouldRisk,
    TooCold,
    TooWarm,
    Frost,
    SensorSilent,
    SensorStuck,
    SourceDown,
    BatteryLow,
    HeatingAnomaly,
    RadiatorCold,
}

impl Kind {
    /// A sensor or source to look at (stuck, silent, battery, connection),
    /// as opposed to an alarm about the room itself (too cold, mould, ...).
    pub fn is_check(self) -> bool {
        matches!(
            self,
            Kind::SensorSilent | Kind::SensorStuck | Kind::SourceDown | Kind::BatteryLow
        )
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Warning {
    pub kind: Kind,
    /// The room, or the source for SourceDown.
    pub room: String,
    /// The series it is about (empty for SourceDown and room-wide ones).
    pub series: Vec<u32>,
    pub message: String,
    /// Since when the condition holds, as far as the data shows (ms).
    pub since_ms: Option<i64>,
}

/// Whether an alerting consumer pushes a warning or only shows it
/// (REQ-WARN-007, DD-028).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Alarm,
    Check,
}

impl Kind {
    /// The owner chose to push every kind (2026-11-25). One arm per kind,
    /// so a new kind cannot compile without a decision.
    pub fn severity(self) -> Severity {
        match self {
            Kind::MouldRisk
            | Kind::TooCold
            | Kind::TooWarm
            | Kind::Frost
            | Kind::SensorSilent
            | Kind::SensorStuck
            | Kind::SourceDown
            | Kind::BatteryLow
            | Kind::HeatingAnomaly
            | Kind::RadiatorCold => Severity::Alarm,
        }
    }
}

/// A warning as `/api/warnings` serves it: the warning's fields plus a
/// stable `id` and its `severity` (REQ-WARN-007, seam avrabe/haus#82).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Alert {
    #[serde(flatten)]
    pub warning: Warning,
    pub id: String,
    pub severity: Severity,
}

impl Warning {
    /// Stable while the condition holds: a hash of the kind, the room and
    /// the sorted series ids. The message and `since_ms` are not part of it.
    pub fn id(&self) -> String {
        use sha2::{Digest, Sha256};
        let kind = serde_json::to_value(self.kind).expect("a unit variant serializes");
        let mut series = self.series.clone();
        series.sort_unstable();
        let mut h = Sha256::new();
        h.update(kind.as_str().unwrap_or_default().as_bytes());
        h.update([0]);
        h.update(self.room.as_bytes());
        h.update([0]);
        for s in series {
            h.update(s.to_be_bytes());
        }
        h.finalize()[..8]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    pub fn alert(self) -> Alert {
        Alert {
            id: self.id(),
            severity: self.kind.severity(),
            warning: self,
        }
    }
}

/// One series and its recent points (oldest first; the window may start with
/// the point standing before it).
#[derive(Clone, Debug)]
pub struct SeriesData {
    pub id: u32,
    pub meta: SeriesMeta,
    pub latest: Option<(i64, f64)>,
    pub recent: Vec<(i64, f64)>,
    /// The source delivers this series live. A series it does not follow (a
    /// retired or unmapped Loxone series) keeps an old stored value that
    /// says nothing about now, so no rule looks at it.
    pub followed: bool,
}

/// How far back the evaluator needs points of `meta`'s series, in ms. The
/// caller passes the points in the window plus the one standing at its start.
pub fn window_ms(cfg: &WarnConfig, meta: &SeriesMeta) -> i64 {
    let mut h = cfg.defaults.mould_hours.max(cfg.defaults.valve_hours);
    if can_stick(meta) {
        h = h.max(cfg.defaults.stuck_hours);
    }
    if is_radiator(meta) || meta.quantity == Quantity::ValvePosition {
        h = h.max(cfg.defaults.radiator_days * 24.0);
    }
    ((h + 1.0) * 3_600_000.0) as i64
}

/// Series the stuck rule watches: Loxone temperatures and humidities (a
/// LoRaWAN sensor that stops sending goes silent instead).
fn can_stick(m: &SeriesMeta) -> bool {
    m.key.source == Source::Loxone
        && matches!(m.quantity, Quantity::Temperature | Quantity::Humidity)
}

/// When `s` has held its latest value for at least `hours`: since when, as
/// far as its points show (the start of the unchanged run).
fn stuck_since(s: &SeriesData, now_ms: i64, hours: f64) -> Option<i64> {
    if !can_stick(&s.meta) {
        return None;
    }
    let (_, v) = s.latest?;
    let same = |x: f64| (x - v).abs() < 0.05;
    let from = now_ms - (hours * 3_600_000.0) as i64;
    if !held_since(&s.recent, from, same) {
        return None;
    }
    let mut since = None;
    for (t, x) in s.recent.iter().rev() {
        if !same(*x) {
            break;
        }
        since = Some(*t);
    }
    since
}

/// A heat cost allocator's radiator surface temperature.
fn is_radiator(m: &SeriesMeta) -> bool {
    m.key.source == Source::Wmbus && m.key.field == "temp_radiator_c"
}

/// The highest value of `points` from `from` on, counting the value standing
/// at `from`; None unless the points reach back to `from`.
fn max_since(points: &[(i64, f64)], from: i64) -> Option<f64> {
    let standing = points.iter().rev().find(|(t, _)| *t <= from)?;
    Some(
        points
            .iter()
            .filter(|(t, _)| *t > from)
            .map(|(_, v)| *v)
            .fold(standing.1, f64::max),
    )
}

/// The share of the time from `from` to `now` that `points` held `ok`, 0..1;
/// None unless the points reach back to `from`.
fn share_since(
    points: &[(i64, f64)],
    from: i64,
    now: i64,
    ok: impl Fn(f64) -> bool,
) -> Option<f64> {
    let standing = points.iter().rev().find(|(t, _)| *t <= from)?;
    let mut steps = vec![(from, standing.1)];
    steps.extend(
        points
            .iter()
            .filter(|(t, _)| *t > from && *t <= now)
            .copied(),
    );
    let mut held = 0i64;
    for (i, (t, v)) in steps.iter().enumerate() {
        let end = steps.get(i + 1).map_or(now, |n| n.0);
        if ok(*v) {
            held += end - t;
        }
    }
    Some(held as f64 / (now - from).max(1) as f64)
}

fn room_of(m: &SeriesMeta) -> &str {
    m.room.as_deref().unwrap_or(&m.name)
}

pub fn is_air(cfg: &WarnConfig, m: &SeriesMeta) -> bool {
    m.quantity == Quantity::Temperature && !cfg.not_air.iter().any(|p| m.name.contains(p.as_str()))
}

/// True when every value of `points` from `from` to `now` satisfies `ok`,
/// counting the value standing at `from`; false without such a value.
fn held_since(points: &[(i64, f64)], from: i64, ok: impl Fn(f64) -> bool) -> bool {
    let standing = points.iter().rev().find(|(t, _)| *t <= from);
    standing.is_some_and(|(_, v)| ok(*v))
        && points
            .iter()
            .filter(|(t, _)| *t > from)
            .all(|(_, v)| ok(*v))
}

/// The room's air temperature now and `ago_ms` ago: medians over its air
/// series' standing values.
fn room_air(cfg: &WarnConfig, series: &[&SeriesData], at: i64) -> Option<f64> {
    let mut v: Vec<f64> = series
        .iter()
        .filter(|s| is_air(cfg, &s.meta))
        .filter_map(|s| {
            s.recent
                .iter()
                .rev()
                .find(|(t, _)| *t <= at)
                .map(|(_, v)| *v)
        })
        .filter(|v| v.is_finite())
        .collect();
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let n = v.len();
    Some(if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    })
}

fn median(mut v: Vec<f64>) -> Option<f64> {
    v.retain(|x| x.is_finite());
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let n = v.len();
    Some(if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    })
}

/// A room's climate as the 3D view colours it (REQ-UI-006), by the rules
/// the warnings use: only series followed live, none that is stuck, no
/// value of a silent LoRaWAN device; the air temperature without floor or
/// radiator probes. Medians over what is left.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Climate {
    pub air_c: Option<f64>,
    pub rh: Option<f64>,
    /// The series the values come from.
    pub used: Vec<u32>,
    /// air_c comes from floor probes: the room has no air sensor
    /// (owner, 2026-11-14: a floor probe close to the room's air is better
    /// than no value).
    pub floor: bool,
}

/// A floor-heating probe, by its name: the fallback when a room has no air
/// sensor. Radiators and valve actuators never stand in for the air.
const FLOOR_PROBE: [&str; 4] = ["Fußboden", "Fussboden", "FBH", "Floor"];

fn is_floor_probe(m: &SeriesMeta) -> bool {
    m.quantity == Quantity::Temperature && FLOOR_PROBE.iter().any(|p| m.name.contains(p))
}

pub fn climate(series: &[&SeriesData], now_ms: i64, cfg: &WarnConfig) -> Climate {
    let d = &cfg.defaults;
    let ok: Vec<&SeriesData> = series
        .iter()
        .copied()
        .filter(|s| s.followed)
        .filter(|s| stuck_since(s, now_ms, d.stuck_hours).is_none())
        .filter(|s| match (s.meta.key.source, s.latest) {
            (_, None) => false,
            (Source::Loriot | Source::Wmbus, Some((t, _))) => {
                (now_ms - t) as f64 <= d.silent_minutes * 60_000.0
            }
            (Source::Loxone, Some(_)) => true,
        })
        .collect();
    let air: Vec<&SeriesData> = ok
        .iter()
        .copied()
        .filter(|s| is_air(cfg, &s.meta))
        .collect();
    let hum: Vec<&SeriesData> = ok
        .iter()
        .copied()
        .filter(|s| s.meta.quantity == Quantity::Humidity)
        .collect();
    // No air sensor: the floor probes stand in, and say so.
    let floor = air.is_empty();
    let air: Vec<&SeriesData> = if floor {
        ok.iter()
            .copied()
            .filter(|s| is_floor_probe(&s.meta))
            .collect()
    } else {
        air
    };
    let floor = floor && !air.is_empty();
    let mut used: Vec<u32> = air.iter().chain(&hum).map(|s| s.id).collect();
    used.sort_unstable();
    Climate {
        floor,
        air_c: median(
            air.iter()
                .filter_map(|s| s.latest.map(|(_, v)| v))
                .collect(),
        ),
        rh: median(
            hum.iter()
                .filter_map(|s| s.latest.map(|(_, v)| v))
                .collect(),
        ),
        used,
    }
}

/// Evaluate every rule at `now_ms`. `connected` holds the configured
/// sources and whether each is connected.
pub fn evaluate(
    series: &[SeriesData],
    connected: &[(Source, bool)],
    now_ms: i64,
    cfg: &WarnConfig,
) -> Vec<Warning> {
    let d = &cfg.defaults;
    let mut out = Vec::new();
    for (src, up) in connected {
        if !up {
            out.push(Warning {
                kind: Kind::SourceDown,
                room: src.to_string(),
                series: vec![],
                message: format!("{src} is not connected: no new values arrive"),
                since_ms: None,
            });
        }
    }
    // Cold radiators: did any radiator of the house get hot in the window?
    let radiator_from = now_ms - (d.radiator_days * 86_400_000.0) as i64;
    let hottest = series
        .iter()
        .filter(|s| s.followed && is_radiator(&s.meta))
        .filter_map(|s| max_since(&s.recent, radiator_from).map(|v| (v, s)))
        .max_by(|a, b| a.0.total_cmp(&b.0));
    let mut rooms: BTreeMap<&str, Vec<&SeriesData>> = BTreeMap::new();
    for s in series.iter().filter(|s| s.followed) {
        rooms.entry(room_of(&s.meta)).or_default().push(s);
    }
    for (room, all) in &rooms {
        let rs = cfg.rooms.get(*room).cloned().unwrap_or_default();
        // A stuck series gets its own warning and takes no part in the room's
        // climate rules: its value is old, whatever it says.
        let mut ss: Vec<&SeriesData> = Vec::new();
        for s in all {
            match stuck_since(s, now_ms, d.stuck_hours) {
                Some(since) => {
                    let (_, v) = s.latest.expect("stuck has a latest value");
                    out.push(Warning {
                        kind: Kind::SensorStuck,
                        room: room.to_string(),
                        series: vec![s.id],
                        message: format!(
                            "{} unchanged at {v:.1}{}{} for over {} h: the sensor may have stopped (battery?); left out of the room's values",
                            s.meta.name,
                            if s.meta.unit.is_empty() { "" } else { " " },
                            s.meta.unit,
                            d.stuck_hours
                        ),
                        since_ms: Some(since),
                    });
                }
                None => ss.push(s),
            }
        }
        let ss = &ss;
        // Per-series rules.
        for s in ss {
            let Some((ts, v)) = s.latest else { continue };
            if s.meta.quantity == Quantity::BatteryVoltage {
                let (low, unit) = if s.meta.unit == "%" {
                    (d.battery_pct, "%")
                } else {
                    (d.battery_v, " V")
                };
                if v < low {
                    out.push(Warning {
                        kind: Kind::BatteryLow,
                        room: room.to_string(),
                        series: vec![s.id],
                        message: format!(
                            "battery {} at {v:.2}{unit} (below {low}{unit})",
                            s.meta.name
                        ),
                        since_ms: Some(ts),
                    });
                }
            }
        }
        // Silence is a device's, not a series': one warning per LoRaWAN
        // device (EUI) whose newest value of any series is too old, listing
        // all of its series.
        let mut devices: BTreeMap<&str, Vec<&SeriesData>> = BTreeMap::new();
        for s in all
            .iter()
            .filter(|s| matches!(s.meta.key.source, Source::Loriot | Source::Wmbus))
        {
            devices
                .entry(s.meta.key.source_id.as_str())
                .or_default()
                .push(s);
        }
        for dev in devices.values() {
            let Some(ts) = dev.iter().filter_map(|s| s.latest.map(|(t, _)| t)).max() else {
                continue;
            };
            if (now_ms - ts) as f64 > d.silent_minutes * 60_000.0 {
                let name = dev
                    .iter()
                    .find(|s| s.meta.quantity != Quantity::BatteryVoltage)
                    .unwrap_or(&dev[0])
                    .meta
                    .name
                    .clone();
                out.push(Warning {
                    kind: Kind::SensorSilent,
                    room: room.to_string(),
                    series: dev.iter().map(|s| s.id).collect(),
                    message: format!("{name} sent nothing for {} min", (now_ms - ts) / 60_000),
                    since_ms: Some(ts),
                });
            }
        }
        if rs.outdoor {
            continue;
        }
        // Room temperature.
        if let Some(t) = room_air(cfg, ss, now_ms) {
            let ids: Vec<u32> = ss
                .iter()
                .filter(|s| is_air(cfg, &s.meta))
                .map(|s| s.id)
                .collect();
            if let Some(frost) = rs.frost_c {
                if t < frost {
                    out.push(Warning {
                        kind: Kind::Frost,
                        room: room.to_string(),
                        series: ids,
                        message: format!("{t:.1} °C, frost risk (below {frost} °C)"),
                        since_ms: None,
                    });
                }
            } else {
                let cold = rs.cold_c.unwrap_or(d.cold_c);
                let warm = rs.warm_c.unwrap_or(d.warm_c);
                if t < cold {
                    out.push(Warning {
                        kind: Kind::TooCold,
                        room: room.to_string(),
                        series: ids,
                        message: format!("{t:.1} °C, too cold (below {cold} °C)"),
                        since_ms: None,
                    });
                } else if t > warm {
                    out.push(Warning {
                        kind: Kind::TooWarm,
                        room: room.to_string(),
                        series: ids,
                        message: format!("{t:.1} °C, too warm (above {warm} °C)"),
                        since_ms: None,
                    });
                }
            }
        }
        // Mould risk: any humidity series of the room held high all window.
        let rh = rs.mould_rh.unwrap_or(d.mould_rh);
        let from = now_ms - (d.mould_hours * 3_600_000.0) as i64;
        for s in ss.iter().filter(|s| s.meta.quantity == Quantity::Humidity) {
            if held_since(&s.recent, from, |v| v >= rh) {
                out.push(Warning {
                    kind: Kind::MouldRisk,
                    room: room.to_string(),
                    series: vec![s.id],
                    message: format!(
                        "{} at or above {rh} % for {} h: mould risk",
                        s.meta.name, d.mould_hours
                    ),
                    since_ms: Some(from),
                });
            }
        }
        // Heating anomaly: a valve open all window, the room not warming.
        let from = now_ms - (d.valve_hours * 3_600_000.0) as i64;
        let valves: Vec<&&SeriesData> = ss
            .iter()
            .filter(|s| s.meta.quantity == Quantity::ValvePosition)
            .filter(|s| held_since(&s.recent, from, |v| v >= d.valve_open_pct))
            .collect();
        if !valves.is_empty() {
            if let (Some(then), Some(now)) = (room_air(cfg, ss, from), room_air(cfg, ss, now_ms)) {
                if now - then < d.valve_min_rise_k {
                    out.push(Warning {
                        kind: Kind::HeatingAnomaly,
                        room: room.to_string(),
                        series: valves.iter().map(|s| s.id).collect(),
                        message: format!(
                            "valve open for {} h but the room went from {then:.1} to {now:.1} °C",
                            d.valve_hours
                        ),
                        since_ms: Some(from),
                    });
                }
            }
        }
        // Cold radiator: never warm all window while the heating delivered
        // hot water elsewhere and the room's valve was open. Without a
        // followed valve nothing tells a stuck radiator from one turned off
        // at its head on purpose, so such rooms are not judged.
        let Some((hot, hot_s)) = hottest.filter(|(v, _)| *v >= d.radiator_warm_c) else {
            continue;
        };
        if rs.unheated || rs.frost_c.is_some() {
            continue;
        }
        let room_valves: Vec<&&SeriesData> = ss
            .iter()
            .filter(|s| s.meta.quantity == Quantity::ValvePosition)
            .collect();
        let valve_share = room_valves
            .iter()
            .filter_map(|v| {
                share_since(&v.recent, radiator_from, now_ms, |x| x >= d.valve_open_pct)
            })
            .fold(None, |a: Option<f64>, x| Some(a.map_or(x, |a| a.max(x))));
        let Some(share) = valve_share.filter(|x| x * 100.0 >= d.radiator_valve_share_pct) else {
            continue;
        };
        for r in ss.iter().filter(|s| is_radiator(&s.meta)) {
            if std::ptr::eq(*r, hot_s) {
                continue;
            }
            let Some(max) = max_since(&r.recent, radiator_from) else {
                continue;
            };
            if max >= d.radiator_cold_c {
                continue;
            }
            let mut ids = vec![r.id];
            ids.extend(room_valves.iter().map(|v| v.id));
            out.push(Warning {
                kind: Kind::RadiatorCold,
                room: room.to_string(),
                series: ids,
                message: format!(
                    "{} never above {max:.1} °C in {} days while {} reached {hot:.1} °C, the room's valve open {:.0} % of the time: check its valve (stuck pin), the lockshield or air",
                    r.meta.name,
                    d.radiator_days,
                    hot_s.meta.name,
                    share * 100.0
                ),
                since_ms: Some(radiator_from),
            });
        }
    }
    out.sort_by(|a, b| (a.kind, &a.room).cmp(&(b.kind, &b.room)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::SeriesKey;

    const NOW: i64 = 1_800_000_000_000;
    const H: i64 = 3_600_000;

    // rivet: verifies REQ-WARN-007
    // rivet: verifies DD-028
    #[test]
    fn alert_id_is_stable_while_the_condition_holds() {
        let w = Warning {
            kind: Kind::SensorSilent,
            room: "Cellar".into(),
            series: vec![7, 3],
            message: "x sent nothing for 61 min".into(),
            since_ms: Some(NOW - 61 * 60_000),
        };
        // A later evaluation: other message, other order of series.
        let later = Warning {
            series: vec![3, 7],
            message: "x sent nothing for 3000 min".into(),
            ..w.clone()
        };
        assert_eq!(w.id(), later.id());
        assert_eq!(w.id().len(), 16);
        // Another room, kind or series set is another condition.
        for other in [
            Warning {
                room: "Office".into(),
                ..w.clone()
            },
            Warning {
                kind: Kind::SensorStuck,
                ..w.clone()
            },
            Warning {
                series: vec![3],
                ..w.clone()
            },
        ] {
            assert_ne!(w.id(), other.id());
        }
        let v = serde_json::to_value(w.clone().alert()).unwrap();
        assert_eq!(v["id"], w.id());
        assert_eq!(v["severity"], "alarm");
        assert_eq!(v["kind"], "sensor_silent");
        assert_eq!(v["series"], serde_json::json!([7, 3]));
    }

    // rivet: verifies REQ-WARN-007
    #[test]
    fn every_kind_pushes() {
        for k in [
            Kind::MouldRisk,
            Kind::TooCold,
            Kind::TooWarm,
            Kind::Frost,
            Kind::SensorSilent,
            Kind::SensorStuck,
            Kind::SourceDown,
            Kind::BatteryLow,
            Kind::HeatingAnomaly,
            Kind::RadiatorCold,
        ] {
            assert_eq!(k.severity(), Severity::Alarm, "{k:?}");
        }
    }

    fn s(
        id: u32,
        src: Source,
        q: Quantity,
        name: &str,
        room: &str,
        unit: &str,
        pts: &[(i64, f64)],
    ) -> SeriesData {
        SeriesData {
            id,
            meta: SeriesMeta {
                key: SeriesKey::new(src, format!("s{id}"), "f"),
                quantity: q,
                unit: unit.into(),
                name: name.into(),
                room: Some(room.into()),
            },
            latest: pts.last().copied(),
            recent: pts.to_vec(),
            followed: true,
        }
    }

    // rivet: verifies DD-024
    // rivet: verifies REQ-UI-006
    // rivet: verifies DD-017
    #[test]
    fn the_house_view_climate_follows_the_warning_rules() {
        let cfg = WarnConfig::default();
        const D: i64 = 24 * H;
        let lox =
            |id, q, name: &str, pts: &[(i64, f64)]| s(id, Source::Loxone, q, name, "Bath", "", pts);
        let t = Quantity::Temperature;
        let air1 = lox(1, t, "Air", &[(NOW - H, 20.0), (NOW - 1000, 20.6)]);
        let air2 = lox(2, t, "Mobile", &[(NOW - 2 * H, 21.0), (NOW - 1000, 21.4)]);
        let floor = lox(3, t, "Bath Fußbodenheizung Temperatur", &[(NOW - H, 30.0)]);
        let stuck = lox(4, t, "Touch", &[(NOW - 80 * D, 27.7), (NOW - H, 27.7)]);
        let mut retired = lox(5, t, "Old", &[(NOW - H, 10.0)]);
        retired.followed = false;
        let rh = lox(6, Quantity::Humidity, "Humidity", &[(NOW - H, 55.0)]);
        let silent = s(
            7,
            Source::Loriot,
            t,
            "Radio",
            "Bath",
            "",
            &[(NOW - 5 * H, 5.0)],
        );
        let fresh = s(
            8,
            Source::Loriot,
            Quantity::Humidity,
            "Radio rh",
            "Bath",
            "",
            &[(NOW - 60_000, 65.0)],
        );
        let all = [&air1, &air2, &floor, &stuck, &retired, &rh, &silent, &fresh];
        let c = climate(&all, NOW, &cfg);
        // Median of 20.6 and 21.4; floor probe, stuck, retired and silent left out.
        assert_eq!(c.air_c, Some(21.0));
        assert_eq!(c.rh, Some(60.0));
        assert_eq!(c.used, vec![1, 2, 6, 8]);
        assert!(!c.floor);
        // No air sensor: the floor probe stands in, marked as such (owner,
        // 2026-11-14); radiators and valves never do.
        let c = climate(&[&floor, &stuck], NOW, &cfg);
        assert_eq!(
            (c.air_c, c.floor, c.used.clone()),
            (Some(30.0), true, vec![3])
        );
        let radiator = lox(9, t, "Heizkörper Temperatur", &[(NOW - H, 45.0)]);
        assert_eq!(climate(&[&radiator, &stuck], NOW, &cfg), Climate::default());
    }

    fn kinds(w: &[Warning]) -> Vec<(Kind, String)> {
        w.iter().map(|w| (w.kind, w.room.clone())).collect()
    }

    // rivet: verifies REQ-WARN-002
    // rivet: verifies DD-014
    #[test]
    fn mould_risk_needs_the_whole_window() {
        let cfg = WarnConfig::default();
        let up = [(Source::Loxone, true)];
        // Held at 70 % from 6 h ago (one event, Loxone-style): warns.
        let held = s(
            1,
            Source::Loxone,
            Quantity::Humidity,
            "RH",
            "Bath",
            "%",
            &[(NOW - 6 * H, 70.0)],
        );
        assert_eq!(
            kinds(&evaluate(&[held], &up, NOW, &cfg)),
            vec![(Kind::MouldRisk, "Bath".into())]
        );
        // Dipped to 60 % two hours ago: no warning.
        let dipped = s(
            1,
            Source::Loxone,
            Quantity::Humidity,
            "RH",
            "Bath",
            "%",
            &[(NOW - 6 * H, 70.0), (NOW - 2 * H, 60.0), (NOW - H, 70.0)],
        );
        assert!(evaluate(&[dipped], &up, NOW, &cfg).is_empty());
        // High only for the last 3 h: no warning yet.
        let recent = s(
            1,
            Source::Loxone,
            Quantity::Humidity,
            "RH",
            "Bath",
            "%",
            &[(NOW - 3 * H, 80.0)],
        );
        assert!(evaluate(&[recent], &up, NOW, &cfg).is_empty());
        // Outdoor humidity is never mould risk.
        let mut c2 = cfg.clone();
        c2.rooms.insert(
            "Terrace".into(),
            RoomSettings {
                outdoor: true,
                ..Default::default()
            },
        );
        let out = s(
            1,
            Source::Loxone,
            Quantity::Humidity,
            "RH",
            "Terrace",
            "%",
            &[(NOW - 6 * H, 95.0)],
        );
        assert!(evaluate(&[out], &up, NOW, &c2).is_empty());
    }

    // rivet: verifies REQ-WARN-003
    #[test]
    fn room_air_temperature_ignores_floor_probes_and_honours_frost_rooms() {
        let cfg = WarnConfig::default();
        let up = [(Source::Loxone, true)];
        // Air 15 °C (median of 14, 15, 16) is too cold; the 30 °C floor probe
        // does not count and does not make it warm.
        let room = vec![
            s(
                1,
                Source::Loxone,
                Quantity::Temperature,
                "Temp A",
                "Office",
                "°C",
                &[(NOW - H, 14.0)],
            ),
            s(
                2,
                Source::Loxone,
                Quantity::Temperature,
                "Temp B",
                "Office",
                "°C",
                &[(NOW - H, 15.0)],
            ),
            s(
                3,
                Source::Loxone,
                Quantity::Temperature,
                "Temp C",
                "Office",
                "°C",
                &[(NOW - H, 16.0)],
            ),
            s(
                4,
                Source::Loxone,
                Quantity::Temperature,
                "Office Fußbodenheizung Temperatur",
                "Office",
                "°C",
                &[(NOW - H, 30.0)],
            ),
        ];
        let w = evaluate(&room, &up, NOW, &cfg);
        assert_eq!(kinds(&w), vec![(Kind::TooCold, "Office".into())]);
        assert!(w[0].message.contains("15.0 °C") && !w[0].series.contains(&4));
        // Too warm.
        let hot = vec![s(
            1,
            Source::Loxone,
            Quantity::Temperature,
            "T",
            "Office",
            "°C",
            &[(NOW - H, 27.0)],
        )];
        assert_eq!(
            kinds(&evaluate(&hot, &up, NOW, &cfg)),
            vec![(Kind::TooWarm, "Office".into())]
        );
        // A cellar at 12 °C is fine as a frost room, 2 °C is not.
        let mut c2 = cfg.clone();
        c2.rooms.insert(
            "Cellar".into(),
            RoomSettings {
                frost_c: Some(3.0),
                ..Default::default()
            },
        );
        let cool = vec![s(
            1,
            Source::Loriot,
            Quantity::Temperature,
            "T",
            "Cellar",
            "°C",
            &[(NOW - 60_000, 12.0)],
        )];
        assert!(evaluate(&cool, &[(Source::Loriot, true)], NOW, &c2).is_empty());
        let frost = vec![s(
            1,
            Source::Loriot,
            Quantity::Temperature,
            "T",
            "Cellar",
            "°C",
            &[(NOW - 60_000, 2.0)],
        )];
        assert_eq!(
            kinds(&evaluate(&frost, &[(Source::Loriot, true)], NOW, &c2)),
            vec![(Kind::Frost, "Cellar".into())]
        );
        // A frost room never gets too_cold or too_warm, but mould still counts.
        let hot_cellar = vec![s(
            1,
            Source::Loriot,
            Quantity::Temperature,
            "T",
            "Cellar",
            "°C",
            &[(NOW - 60_000, 30.0)],
        )];
        assert!(evaluate(&hot_cellar, &[(Source::Loriot, true)], NOW, &c2).is_empty());
        let damp_cellar = vec![s(
            2,
            Source::Loriot,
            Quantity::Humidity,
            "RH",
            "Cellar",
            "%",
            &[(NOW - 5 * H, 70.0), (NOW - 60_000, 70.0)],
        )];
        assert_eq!(
            kinds(&evaluate(&damp_cellar, &[(Source::Loriot, true)], NOW, &c2)),
            vec![(Kind::MouldRisk, "Cellar".into())]
        );
        // Per-room comfort override.
        let mut c3 = cfg.clone();
        c3.rooms.insert(
            "Office".into(),
            RoomSettings {
                cold_c: Some(14.0),
                ..Default::default()
            },
        );
        assert!(evaluate(&room, &up, NOW, &c3).is_empty());
    }

    // rivet: verifies REQ-WARN-004
    #[test]
    fn silence_sources_and_batteries() {
        let cfg = WarnConfig::default();
        let data = vec![
            // LoRaWAN, last value 90 min ago: silent.
            s(
                1,
                Source::Loriot,
                Quantity::Temperature,
                "T",
                "Cellar",
                "°C",
                &[(NOW - 90 * 60_000, 15.0)],
            ),
            // Loxone, 5 h without change: not silent (sends changes only).
            s(
                2,
                Source::Loxone,
                Quantity::Temperature,
                "T",
                "Office",
                "°C",
                &[(NOW - 5 * H, 20.0)],
            ),
            s(
                3,
                Source::Loriot,
                Quantity::BatteryVoltage,
                "Battery",
                "Laundry",
                "V",
                &[(NOW - 60_000, 2.5)],
            ),
            s(
                4,
                Source::Loxone,
                Quantity::BatteryVoltage,
                "Air battery",
                "Office",
                "%",
                &[(NOW - H, 15.0)],
            ),
            s(
                5,
                Source::Loxone,
                Quantity::BatteryVoltage,
                "Air battery 2",
                "Office",
                "%",
                &[(NOW - H, 80.0)],
            ),
        ];
        let w = evaluate(
            &data,
            &[(Source::Loriot, true), (Source::Loxone, false)],
            NOW,
            &cfg,
        );
        let k = kinds(&w);
        assert!(k.contains(&(Kind::SensorSilent, "Cellar".into())), "{k:?}");
        assert_eq!(
            w.iter().filter(|w| w.kind == Kind::SensorSilent).count(),
            1,
            "{w:?}"
        );
        assert!(!k
            .iter()
            .any(|(k, r)| *k == Kind::SensorSilent && r == "Office"));
        assert!(k.contains(&(Kind::SourceDown, "loxone".into())));
        assert_eq!(w.iter().filter(|w| w.kind == Kind::BatteryLow).count(), 2);
        assert!(w
            .iter()
            .any(|w| w.kind == Kind::BatteryLow && w.message.contains("15.00%")));
    }

    const D: i64 = 24 * H;

    /// An allocator's radiator temperature, hourly for 8 days at `c` °C.
    fn radiator(id: u32, room: &str, c: f64) -> SeriesData {
        let pts: Vec<(i64, f64)> = (0..=8 * 24).map(|h| (NOW - 8 * D + h * H, c)).collect();
        let mut r = s(
            id,
            Source::Wmbus,
            Quantity::Temperature,
            &format!("Heizkörper {room}"),
            room,
            "°C",
            &pts,
        );
        r.meta.key.field = "temp_radiator_c".into();
        r
    }

    fn radiator_cold(w: &[Warning]) -> Vec<(String, Vec<u32>)> {
        w.iter()
            .filter(|w| w.kind == Kind::RadiatorCold)
            .map(|w| (w.room.clone(), w.series.clone()))
            .collect()
    }

    fn valve(id: u32, room: &str, pts: &[(i64, f64)]) -> SeriesData {
        s(
            id,
            Source::Loxone,
            Quantity::ValvePosition,
            "Stellantrieb",
            room,
            "%",
            pts,
        )
    }

    // rivet: verifies REQ-WARN-008
    // rivet: verifies REQ-WARN-009
    #[test]
    fn a_radiator_cold_all_week_while_others_heat_is_warned() {
        let cfg = WarnConfig::default();
        let up = [(Source::Wmbus, true), (Source::Loxone, true)];
        let hot = radiator(1, "Zimmer", 59.0);
        let cold = radiator(2, "Bad", 19.5);
        let open = valve(3, "Bad", &[(NOW - 8 * D, 80.0)]);
        let ev = |ss: &[SeriesData], c: &WarnConfig| {
            let mut all = ss.to_vec();
            all.push(open.clone());
            evaluate(&all, &up, NOW, c)
        };
        let w = ev(&[hot.clone(), cold.clone()], &cfg);
        assert_eq!(radiator_cold(&w), vec![("Bad".to_string(), vec![2, 3])]);
        let m = &w
            .iter()
            .find(|w| w.kind == Kind::RadiatorCold)
            .unwrap()
            .message;
        assert!(
            m.contains("never above 19.5 °C in 7 days while Heizkörper Zimmer reached 59.0 °C"),
            "{m}"
        );
        // One warm hour in the week: not cold.
        let mut warmed = cold.clone();
        warmed.recent[100].1 = 30.0;
        assert!(radiator_cold(&ev(&[hot.clone(), warmed], &cfg)).is_empty());
        // Summer: no radiator got hot, so nothing to compare.
        let mild = radiator(1, "Zimmer", 30.0);
        assert!(radiator_cold(&ev(&[mild, cold.clone()], &cfg)).is_empty());
        // Readings for less than the whole week: not judged yet.
        let mut short = cold.clone();
        short.recent.retain(|(t, _)| *t > NOW - 5 * D);
        assert!(radiator_cold(&ev(&[hot.clone(), short], &cfg)).is_empty());
        // No valve in the room: a radiator turned off at its head looks the
        // same as a stuck one, so it is not judged.
        assert!(radiator_cold(&evaluate(&[hot.clone(), cold.clone()], &up, NOW, &cfg)).is_empty());
        // A valve haus does not follow live counts as none.
        let mut unfollowed = open.clone();
        unfollowed.followed = false;
        assert!(radiator_cold(&evaluate(
            &[hot.clone(), cold.clone(), unfollowed],
            &up,
            NOW,
            &cfg
        ))
        .is_empty());
        // A room whose radiators are off on purpose.
        let mut off = cfg.clone();
        off.rooms.insert(
            "Bad".into(),
            RoomSettings {
                unheated: true,
                ..Default::default()
            },
        );
        assert!(radiator_cold(&ev(&[hot, cold], &off)).is_empty());
    }

    // rivet: verifies REQ-WARN-008
    #[test]
    fn with_a_valve_the_radiator_counts_only_while_it_was_open() {
        let cfg = WarnConfig::default();
        let up = [(Source::Wmbus, true), (Source::Loxone, true)];
        let hot = radiator(1, "Zimmer", 59.0);
        let cold = radiator(2, "Bad", 19.5);
        // Open at 80 % for the last 6 of 7 days.
        let open = s(
            3,
            Source::Loxone,
            Quantity::ValvePosition,
            "Stellantrieb",
            "Bad",
            "%",
            &[(NOW - 8 * D, 0.0), (NOW - 6 * D, 80.0)],
        );
        let w = evaluate(&[hot.clone(), cold.clone(), open], &up, NOW, &cfg);
        assert_eq!(radiator_cold(&w), vec![("Bad".to_string(), vec![2, 3])]);
        let m = &w
            .iter()
            .find(|w| w.kind == Kind::RadiatorCold)
            .unwrap()
            .message;
        assert!(m.contains("the room's valve open 86 % of the time"), "{m}");
        // Open only the last 2 days: the radiator was meant to be cold.
        let shut = s(
            3,
            Source::Loxone,
            Quantity::ValvePosition,
            "Stellantrieb",
            "Bad",
            "%",
            &[(NOW - 8 * D, 0.0), (NOW - 2 * D, 80.0)],
        );
        assert!(radiator_cold(&evaluate(&[hot, cold, shut], &up, NOW, &cfg)).is_empty());
    }

    // rivet: verifies REQ-WARN-005
    #[test]
    fn a_valve_open_without_warming_is_an_anomaly() {
        let cfg = WarnConfig::default();
        let up = [(Source::Loxone, true)];
        let valve = s(
            1,
            Source::Loxone,
            Quantity::ValvePosition,
            "Valve",
            "Office",
            "%",
            &[(NOW - 3 * H, 80.0)],
        );
        let flat = s(
            2,
            Source::Loxone,
            Quantity::Temperature,
            "T",
            "Office",
            "°C",
            &[(NOW - 3 * H, 18.0), (NOW - H, 18.1)],
        );
        let w = evaluate(&[valve.clone(), flat], &up, NOW, &cfg);
        assert_eq!(kinds(&w), vec![(Kind::HeatingAnomaly, "Office".into())]);
        // The room warmed by 1 K: fine.
        let warming = s(
            2,
            Source::Loxone,
            Quantity::Temperature,
            "T",
            "Office",
            "°C",
            &[(NOW - 3 * H, 18.0), (NOW - H, 19.0)],
        );
        assert!(evaluate(&[valve.clone(), warming.clone()], &up, NOW, &cfg).is_empty());
        // The valve closed in between: no anomaly.
        let closed = s(
            1,
            Source::Loxone,
            Quantity::ValvePosition,
            "Valve",
            "Office",
            "%",
            &[(NOW - 3 * H, 80.0), (NOW - H, 0.0)],
        );
        let flat2 = s(
            2,
            Source::Loxone,
            Quantity::Temperature,
            "T",
            "Office",
            "°C",
            &[(NOW - 3 * H, 18.0)],
        );
        assert!(evaluate(&[closed, flat2], &up, NOW, &cfg).is_empty());
    }

    #[test]
    fn the_config_file_rejects_unknown_keys_and_fills_defaults() {
        let c: WarnConfig =
            serde_json::from_str(r#"{"rooms": {"Cellar": {"frost_c": 3}}}"#).unwrap();
        assert_eq!(c.defaults, Thresholds::default());
        assert_eq!(c.rooms["Cellar"].frost_c, Some(3.0));
        assert!(
            serde_json::from_str::<WarnConfig>(r#"{"rooms": {"Cellar": {"frost": 3}}}"#).is_err()
        );
        let meta = |src, q| SeriesMeta {
            key: SeriesKey::new(src, "x", "f"),
            quantity: q,
            unit: String::new(),
            name: "x".into(),
            room: None,
        };
        assert!(window_ms(&c, &meta(Source::Loriot, Quantity::Temperature)) >= 4 * H);
        assert!(window_ms(&c, &meta(Source::Loriot, Quantity::Temperature)) < 24 * H);
        assert!(window_ms(&c, &meta(Source::Loxone, Quantity::Humidity)) >= 72 * H);
        // Valves and allocator radiators: the cold-radiator week.
        assert!(window_ms(&c, &meta(Source::Loxone, Quantity::ValvePosition)) >= 7 * 24 * H);
        let mut rad = meta(Source::Wmbus, Quantity::Temperature);
        rad.key.field = "temp_radiator_c".into();
        assert!(window_ms(&c, &rad) >= 7 * 24 * H);
        assert!(window_ms(&c, &meta(Source::Wmbus, Quantity::Temperature)) < 24 * H);
    }

    // rivet: verifies REQ-WARN-006
    // rivet: verifies DD-014
    #[test]
    fn a_loxone_sensor_unchanged_for_days_is_stuck_and_left_out_of_the_room() {
        let cfg = WarnConfig::default();
        let up = [(Source::Loxone, true), (Source::Loriot, true)];
        const D: i64 = 24 * H;
        // Standing since 80 days, repeated by the Miniserver at a reconnect.
        let stuck = s(
            1,
            Source::Loxone,
            Quantity::Temperature,
            "Touch temperature",
            "Bath",
            "°C",
            &[(NOW - 80 * D, 27.7), (NOW - H, 27.7)],
        );
        let alive = s(
            2,
            Source::Loxone,
            Quantity::Temperature,
            "Temperatur Heizkörper",
            "Bath",
            "°C",
            &[(NOW - 4 * D, 18.0), (NOW - 2 * D, 18.6), (NOW - H, 18.5)],
        );
        let w = evaluate(&[stuck.clone(), alive.clone()], &up, NOW, &cfg);
        assert_eq!(w.len(), 1, "{w:?}");
        assert_eq!(w[0].kind, Kind::SensorStuck);
        assert_eq!(w[0].series, vec![1]);
        assert_eq!(w[0].since_ms, Some(NOW - 80 * D));
        assert!(w[0].message.contains("27.7 °C"), "{}", w[0].message);
        // Without the stuck rule its 27.7 °C would make the room too warm.
        let mut never = cfg.clone();
        never.defaults.stuck_hours = 1e9;
        let w = evaluate(&[stuck.clone(), alive.clone()], &up, NOW, &never);
        assert!(w.iter().any(|w| w.kind == Kind::TooWarm), "{w:?}");
        // A stuck humidity raises no mould risk.
        let wet = s(
            3,
            Source::Loxone,
            Quantity::Humidity,
            "Luftfeuchte",
            "Bath",
            "%",
            &[(NOW - 10 * D, 80.0)],
        );
        let w = evaluate(&[wet], &up, NOW, &cfg);
        assert_eq!(
            w.iter().map(|w| w.kind).collect::<Vec<_>>(),
            vec![Kind::SensorStuck]
        );
        // A change inside the window: not stuck. Exactly at the edge: stuck.
        let moved = s(
            4,
            Source::Loxone,
            Quantity::Temperature,
            "T",
            "Hall",
            "°C",
            &[(NOW - 80 * D, 20.0), (NOW - 71 * H, 20.4)],
        );
        assert!(evaluate(&[moved], &up, NOW, &cfg).is_empty());
        let edge = s(
            5,
            Source::Loxone,
            Quantity::Temperature,
            "T",
            "Hall",
            "°C",
            &[(NOW - 72 * H, 20.0)],
        );
        assert_eq!(evaluate(&[edge], &up, NOW, &cfg)[0].kind, Kind::SensorStuck);
        // No point before the window (a new series): unknown, not stuck.
        let young = s(
            6,
            Source::Loxone,
            Quantity::Temperature,
            "T",
            "Hall",
            "°C",
            &[(NOW - 10 * H, 20.0)],
        );
        assert!(evaluate(&[young], &up, NOW, &cfg).is_empty());
        // LoRaWAN goes silent instead; valves are not watched.
        let lora = s(
            7,
            Source::Loriot,
            Quantity::Temperature,
            "T",
            "Cellar",
            "°C",
            &[(NOW - 10 * D, 20.0), (NOW - 5 * 60_000, 20.0)],
        );
        let valve = s(
            8,
            Source::Loxone,
            Quantity::ValvePosition,
            "Valve",
            "Hall",
            "%",
            &[(NOW - 10 * D, 0.0)],
        );
        assert!(evaluate(&[lora, valve], &up, NOW, &cfg).is_empty());
    }

    // rivet: verifies REQ-WARN-004
    #[test]
    fn a_silent_device_gives_one_warning_with_all_its_series() {
        let cfg = WarnConfig::default();
        let up = [(Source::Loriot, true)];
        let dev = |id: u32, eui: &str, q, name: &str, age: i64| {
            let mut x = s(
                id,
                Source::Loriot,
                q,
                name,
                "Cellar",
                "",
                &[(NOW - age, 1.0)],
            );
            x.meta.key = SeriesKey::new(Source::Loriot, eui, format!("f{id}"));
            x
        };
        let m = 60_000;
        let data = vec![
            dev(10, "EUI-A", Quantity::Temperature, "Cellar sensor", 62 * m),
            dev(11, "EUI-A", Quantity::Humidity, "Cellar sensor", 62 * m),
            dev(
                12,
                "EUI-A",
                Quantity::BatteryVoltage,
                "Cellar sensor",
                62 * m,
            ),
            // Another device in the same room, one series fresh: not silent.
            dev(20, "EUI-B", Quantity::Temperature, "Other", 90 * m),
            dev(21, "EUI-B", Quantity::Humidity, "Other", 5 * m),
        ];
        let silent: Vec<Warning> = evaluate(&data, &up, NOW, &cfg)
            .into_iter()
            .filter(|w| w.kind == Kind::SensorSilent)
            .collect();
        assert_eq!(silent.len(), 1, "{silent:?}");
        assert_eq!(silent[0].series, vec![10, 11, 12]);
        assert_eq!(silent[0].message, "Cellar sensor sent nothing for 62 min");
    }

    // rivet: verifies REQ-WARN-006
    #[test]
    fn a_series_not_followed_live_takes_no_part_in_any_rule() {
        let cfg = WarnConfig::default();
        let up = [(Source::Loxone, true)];
        const D: i64 = 24 * H;
        // A retired series: its stored value froze at the import, the sensor
        // itself still changes. Not stuck, not too cold, nothing.
        let mut retired = s(
            1,
            Source::Loxone,
            Quantity::Temperature,
            "T",
            "Bedroom",
            "°C",
            &[(NOW - 6 * D, 1.0)],
        );
        retired.followed = false;
        assert!(evaluate(&[retired.clone()], &up, NOW, &cfg).is_empty());
        retired.followed = true;
        let kinds: Vec<Kind> = evaluate(&[retired], &up, NOW, &cfg)
            .iter()
            .map(|w| w.kind)
            .collect();
        assert!(kinds.contains(&Kind::SensorStuck), "{kinds:?}");
        // Nor does it count in its room's temperature.
        let mut cold = s(
            2,
            Source::Loxone,
            Quantity::Temperature,
            "T2",
            "Bedroom",
            "°C",
            &[(NOW - H, 10.0)],
        );
        cold.followed = false;
        let warm = s(
            3,
            Source::Loxone,
            Quantity::Temperature,
            "T3",
            "Bedroom",
            "°C",
            &[(NOW - H, 20.0)],
        );
        assert!(evaluate(&[cold, warm], &up, NOW, &cfg).is_empty());
    }
}
