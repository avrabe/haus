//! Techem's monthly consumption report ("Verbrauchsinfo"), read from the
//! positioned text of its PDF (REQ-TECHEM-002, DD-029).
//!
//! The report holds one table: heating (kWh, allocator units) and hot water
//! (kWh, m³) for the report's month, the month before and the same month a
//! year earlier. A column's values are told apart by their position on the
//! page, not by their order in the text: a missing value ("–*") leaves its
//! column empty, so counting tokens would shift the rest. Only these numbers
//! are kept; names and addresses on the page are never read out.
//!
//! Techem corrects a month later: a value marked "**" was incomplete when the
//! PDF was made, and the next report's "month before" column carries the
//! corrected one. [`merge`] keeps, per field, the value from the newest report.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

/// A calendar month, e.g. 2026-11.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Month {
    pub year: i32,
    pub month: u32,
}

impl Month {
    pub fn new(year: i32, month: u32) -> Option<Self> {
        (1..=12).contains(&month).then_some(Month { year, month })
    }

    /// "2026-11".
    pub fn key(self) -> String {
        format!("{:04}-{:02}", self.year, self.month)
    }

    pub fn parse_key(s: &str) -> Option<Self> {
        let (y, m) = s.split_once('-')?;
        Month::new(y.parse().ok()?, m.parse().ok()?)
    }

    pub fn first_day(self) -> NaiveDate {
        NaiveDate::from_ymd_opt(self.year, self.month, 1).expect("a valid month")
    }

    pub fn next(self) -> Self {
        if self.month == 12 {
            Month {
                year: self.year + 1,
                month: 1,
            }
        } else {
            Month {
                year: self.year,
                month: self.month + 1,
            }
        }
    }

    pub fn prev(self) -> Self {
        if self.month == 1 {
            Month {
                year: self.year - 1,
                month: 12,
            }
        } else {
            Month {
                year: self.year,
                month: self.month - 1,
            }
        }
    }

    pub fn of(d: NaiveDate) -> Self {
        use chrono::Datelike;
        Month {
            year: d.year(),
            month: d.month(),
        }
    }
}

impl fmt::Display for Month {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.key())
    }
}

const MONTHS: [&str; 12] = [
    "Januar",
    "Februar",
    "März",
    "April",
    "Mai",
    "Juni",
    "Juli",
    "August",
    "September",
    "Oktober",
    "November",
    "Dezember",
];

/// A run of characters on one line of the page; `x` is where it starts.
#[derive(Clone, Debug, PartialEq)]
pub struct Token {
    pub x: f64,
    pub text: String,
}

/// One line of the page, its tokens left to right; `y` grows upwards.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub y: f64,
    pub tokens: Vec<Token>,
    /// The line's characters left to right, for finding where a word starts
    /// inside a token.
    pub chars: Vec<(f64, String)>,
}

impl Line {
    /// Where each occurrence of `word` (without spaces) starts.
    fn find(&self, word: &str) -> Vec<f64> {
        let mut s = String::new();
        let mut at: Vec<f64> = Vec::new();
        for (x, c) in &self.chars {
            for ch in c.chars().filter(|c| !c.is_whitespace()) {
                s.push(ch);
                at.extend(std::iter::repeat_n(*x, ch.len_utf8()));
            }
        }
        s.match_indices(word).map(|(i, _)| at[i]).collect()
    }
}

/// Characters closer than this on a line (pt) belong to one token.
const GAP: f64 = 7.0;
/// Characters whose baselines differ by less than this (pt) share a line.
const SAME_LINE: f64 = 2.0;

/// Group positioned characters `(x, y, text)` into lines and tokens.
pub fn lines(mut chars: Vec<(f64, f64, String)>) -> Vec<Line> {
    chars.retain(|c| c.0.is_finite() && c.1.is_finite());
    chars.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mut rows: Vec<Vec<(f64, f64, String)>> = Vec::new();
    for c in chars {
        match rows.last_mut() {
            Some(r) if (r[0].1 - c.1).abs() < SAME_LINE => r.push(c),
            _ => rows.push(vec![c]),
        }
    }
    rows.into_iter()
        .map(|mut r| {
            r.sort_by(|a, b| a.0.total_cmp(&b.0));
            let y = r[0].1;
            let chars = r.iter().map(|(x, _, s)| (*x, s.clone())).collect();
            let mut tokens: Vec<Token> = Vec::new();
            let mut last = f64::NEG_INFINITY;
            for (x, _, s) in r {
                match tokens.last_mut() {
                    Some(t) if x - last <= GAP => t.text.push_str(&s),
                    _ => tokens.push(Token { x, text: s }),
                }
                last = x;
            }
            for t in &mut tokens {
                t.text = t.text.trim().to_string();
            }
            tokens.retain(|t| !t.text.is_empty());
            Line { y, tokens, chars }
        })
        .collect()
}

/// One value as a report shows it.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Value {
    pub v: f64,
    /// Marked "**": not all readings were in when the PDF was made.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub provisional: bool,
}

/// The four values of one month; `None` where the report shows none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Values {
    pub heat_kwh: Option<Value>,
    pub heat_units: Option<Value>,
    pub water_kwh: Option<Value>,
    pub water_m3: Option<Value>,
}

/// What one report says.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// The month the report is for.
    pub month: Month,
    /// The report's date.
    pub issued: NaiveDate,
    /// Its columns: the month, the month before, the year before.
    pub columns: Vec<(Month, Values)>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ParseError(pub String);

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "not a Techem Verbrauchsinfo: {}", self.0)
    }
}

impl std::error::Error for ParseError {}

fn err(s: &str) -> ParseError {
    ParseError(s.to_string())
}

/// A token's text without spaces: the PDF spaces out kerned letters.
fn squash(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

fn joined(l: &Line) -> String {
    squash(&l.tokens.iter().map(|t| t.text.as_str()).collect::<String>())
}

/// "November2026" (spaces removed) → 2026-11.
fn month_in(s: &str) -> Option<Month> {
    MONTHS.iter().enumerate().find_map(|(i, name)| {
        let at = s.find(name)?;
        let digits: String = s[at + name.len()..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        (digits.len() == 4).then(|| Month::new(digits.parse().ok()?, i as u32 + 1))?
    })
}

/// "1.072", "1,6", "191**" → the value; "–*" → None.
fn value(s: &str) -> Option<Value> {
    let provisional = s.contains("**");
    let num: String = s
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == ',')
        .collect();
    if num.is_empty() || !num.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    // German: "." groups thousands, "," is the decimal comma.
    let v: f64 = num.replace('.', "").replace(',', ".").parse().ok()?;
    Some(Value { v, provisional })
}

/// Read a report from the lines of its page.
pub fn parse(page: &[Line]) -> Result<Report, ParseError> {
    let all: Vec<String> = page.iter().map(joined).collect();
    if !all.iter().any(|l| l.contains("Verbrauchsinfofür")) {
        return Err(err("no \"Verbrauchsinfo für\" heading"));
    }
    let month = all
        .iter()
        .find_map(|l| l.split_once("Zeitraum").and_then(|(_, r)| month_in(r)))
        .ok_or_else(|| err("no reporting period"))?;
    let issued = all
        .iter()
        .position(|l| l == "Datum")
        .and_then(|i| all.get(i + 1))
        .and_then(|d| NaiveDate::parse_from_str(d, "%d.%m.%Y").ok())
        .ok_or_else(|| err("no report date"))?;
    // The column heads: three "Verbrauch im", then the comparison column.
    let head = page
        .iter()
        .find(|l| l.find("Verbrauchim").len() >= 3)
        .ok_or_else(|| err("no table head"))?;
    let mut starts = head.find("Verbrauchim");
    starts.truncate(3);
    let end = head
        .find("aktueller")
        .first()
        .copied()
        .unwrap_or(f64::INFINITY);
    // The first column's values are right-aligned and may start a little
    // left of its head; the label column ends well before that.
    let margin = 30.0;
    let column = |x: f64| -> Option<usize> {
        if x >= end || x < starts[0] - margin {
            return None;
        }
        Some(if x >= starts[2] {
            2
        } else if x >= starts[1] {
            1
        } else {
            0
        })
    };
    // Per line: the text of each column.
    let cells = |l: &Line| -> [String; 3] {
        let mut c: [String; 3] = Default::default();
        for t in &l.tokens {
            if let Some(i) = column(t.x) {
                c[i].push_str(&squash(&t.text));
            }
        }
        c
    };
    // The columns are the month, the month before and the year before. The
    // month names under the heads must agree where they can be read ("März"
    // sometimes sits in the head line, its year below).
    let head_at = page.iter().position(|l| std::ptr::eq(l, head)).unwrap_or(0);
    let months = [
        month,
        month.prev(),
        Month {
            year: month.year - 1,
            ..month
        },
    ];
    if let Some(names) = page.get(head_at + 1).map(cells) {
        for (n, want) in names.iter().zip(months) {
            if let Some(m) = month_in(n) {
                if m != want {
                    return Err(err(
                        "the columns are not the month, the month before and the year before",
                    ));
                }
            }
        }
    }
    let mut values = [Values::default(); 3];
    let mut section: Option<&str> = None;
    for l in &page[head_at + 2..] {
        let label = squash(
            &l.tokens
                .iter()
                .filter(|t| t.x < starts[0] - margin)
                .map(|t| t.text.as_str())
                .collect::<String>(),
        );
        if label.contains("Heizung") {
            section = Some("heat");
        } else if label.contains("Warmwasser") {
            section = Some("water");
        }
        let c = cells(l);
        for (i, cell) in c.iter().enumerate() {
            let v = &mut values[i];
            let slot = match (section, cell) {
                (Some("heat"), s) if s.ends_with("kWh") => &mut v.heat_kwh,
                (Some("heat"), s) if s.ends_with("Einheiten") => &mut v.heat_units,
                (Some("water"), s) if s.ends_with("kWh") => &mut v.water_kwh,
                (Some("water"), s) if s.ends_with("m³") => &mut v.water_m3,
                _ => continue,
            };
            if slot.is_none() {
                *slot = value(cell);
            }
        }
        if section == Some("water") && c.iter().any(|s| s.ends_with("m³")) {
            break;
        }
    }
    if values[0].heat_kwh.is_none() && values[0].water_m3.is_none() {
        return Err(err("no heating or hot water values for the month"));
    }
    let columns = months.into_iter().zip(values).collect();
    Ok(Report {
        month,
        issued,
        columns,
    })
}

/// A stored value and the date of the report it came from.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Known {
    pub value: Value,
    pub issued: NaiveDate,
}

/// What haus knows of one month, field by field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub heat_kwh: Option<Known>,
    pub heat_units: Option<Known>,
    pub water_kwh: Option<Known>,
    pub water_m3: Option<Known>,
}

fn pick(old: Option<Known>, new: Option<Value>, issued: NaiveDate) -> Option<Known> {
    let Some(value) = new else { return old };
    match old {
        Some(o) if o.issued > issued => Some(o),
        _ => Some(Known { value, issued }),
    }
}

/// Fold a report into what is known: per field, the newest report's value
/// wins, also when it is marked provisional (Techem's later reports carry
/// the corrected values, marked or not); a value a report leaves out ("–*")
/// never erases one.
pub fn merge(known: &mut BTreeMap<Month, Record>, r: &Report) {
    for (m, v) in &r.columns {
        if *v == Values::default() {
            continue;
        }
        let rec = known.entry(*m).or_default();
        rec.heat_kwh = pick(rec.heat_kwh, v.heat_kwh, r.issued);
        rec.heat_units = pick(rec.heat_units, v.heat_units, r.issued);
        rec.water_kwh = pick(rec.water_kwh, v.water_kwh, r.issued);
        rec.water_m3 = pick(rec.water_m3, v.water_m3, r.issued);
    }
}

/// A month's outside temperature: the mean and the heating degree days.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Climate {
    pub mean_c: f64,
    /// Heating degree days G20/15 (VDI 4710): the sum of 20 °C minus the
    /// day's mean over the days with a mean below 15 °C.
    pub degree_days: f64,
    pub days: u32,
}

/// The climate of a month from its daily mean temperatures.
pub fn climate(daily_means: &[f64]) -> Option<Climate> {
    if daily_means.is_empty() {
        return None;
    }
    let n = daily_means.len() as f64;
    Some(Climate {
        mean_c: daily_means.iter().sum::<f64>() / n,
        degree_days: daily_means
            .iter()
            .filter(|t| **t < 15.0)
            .map(|t| 20.0 - t)
            .sum(),
        days: daily_means.len() as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(y: f64, tokens: &[(f64, &str)]) -> Line {
        Line {
            y,
            chars: tokens
                .iter()
                .flat_map(|(x, t)| {
                    t.chars()
                        .enumerate()
                        .map(move |(i, c)| (x + i as f64 * 4.0, c.to_string()))
                })
                .collect(),
            tokens: tokens
                .iter()
                .map(|(x, t)| Token {
                    x: *x,
                    text: t.to_string(),
                })
                .collect(),
        }
    }

    /// The table as the real reports place it (positions from the PDFs,
    /// values invented), with the kerned letters the PDF splits words into.
    fn page(units: [(f64, &str); 2], water_kwh: &str, prev: &str) -> Vec<Line> {
        vec![
            line(720.0, &[(402.0, "V"), (411.0, "erbrauchsinfo für")]),
            line(
                702.0,
                &[
                    (402.0, "N"),
                    (411.0, "o"),
                    (419.0, "vem"),
                    (443.0, "b"),
                    (451.0, "er 2030"),
                ],
            ),
            line(684.8, &[(402.0, "Datum")]),
            line(674.4, &[(402.0, "03.12.2030")]),
            line(
                415.6,
                &[
                    (71.0, "Nachstehend ... für den Zeitraum"),
                    (425.0, "Novem"),
                    (458.0, "ber 2030:"),
                ],
            ),
            line(
                388.8,
                &[
                    (183.0, "Verbrauch im"),
                    (257.0, "Verbrauch im"),
                    (326.0, "Verbrauch im"),
                    (402.0, "aktueller M"),
                    (440.0, "onat im Vergleich zu"),
                ],
            ),
            line(
                378.3,
                &[
                    (177.0, "Novem"),
                    (203.0, "ber 2030"),
                    (257.0, "Oktober 2030"),
                    (326.0, "November 2029"),
                    (402.0, "anderen Haushalten"),
                ],
            ),
            line(
                342.8,
                &[
                    (83.0, "H"),
                    (98.0, "eizung"),
                    (190.0, "2.345 kW"),
                    (230.0, "h"),
                    (257.0, prev),
                    (288.0, "h"),
                    (326.0, "–*"),
                    (418.0, "36 % weniger verbraucht"),
                ],
            ),
            line(327.2, &units),
            line(
                293.0,
                &[
                    (83.0, "W"),
                    (101.0, "arm"),
                    (122.0, "w"),
                    (132.0, "asser"),
                    (199.0, water_kwh),
                    (230.0, "h"),
                    (257.0, "233 kW"),
                    (288.0, "h"),
                    (326.0, "99 kW"),
                    (356.0, "h"),
                ],
            ),
            line(
                277.5,
                &[(212.0, "1,3 m³"), (257.0, "1,4 m³"), (326.0, "0,5 m³")],
            ),
            line(
                213.4,
                &[(
                    71.0,
                    "** Nicht alle Verbräuche waren zum Zeitpunkt der PDF Erstellung vorhanden.",
                )],
            ),
        ]
    }

    fn v(v: f64) -> Option<Value> {
        Some(Value {
            v,
            provisional: false,
        })
    }

    // rivet: verifies REQ-TECHEM-002
    // rivet: verifies DD-029
    #[test]
    fn a_report_is_read_by_column_position() {
        // Units only in the year-before column: by position, not by order.
        let r = parse(&page(
            [(326.0, "37 Einheiten"), (999.0, "")],
            "205 kW",
            "512 kW",
        ))
        .unwrap();
        assert_eq!(r.month, Month::new(2030, 11).unwrap());
        assert_eq!(r.issued, NaiveDate::from_ymd_opt(2030, 12, 3).unwrap());
        let months: Vec<String> = r.columns.iter().map(|c| c.0.key()).collect();
        assert_eq!(months, ["2030-11", "2030-10", "2029-11"]);
        let (now, before, year) = (&r.columns[0].1, &r.columns[1].1, &r.columns[2].1);
        assert_eq!(now.heat_kwh, v(2345.0));
        assert_eq!(now.heat_units, None);
        assert_eq!(before.heat_kwh, v(512.0));
        assert_eq!(before.heat_units, None);
        assert_eq!(year.heat_kwh, None, "–* is no value");
        assert_eq!(year.heat_units, v(37.0));
        assert_eq!(now.water_kwh, v(205.0));
        assert_eq!(now.water_m3, v(1.3));
        assert_eq!(before.water_m3, v(1.4));
        assert_eq!(year.water_kwh, v(99.0));
        assert_eq!(year.water_m3, v(0.5));
    }

    // rivet: verifies REQ-TECHEM-002
    // rivet: verifies DD-029
    #[test]
    fn a_later_report_corrects_a_month() {
        let mut known = BTreeMap::new();
        let oct = Month::new(2030, 10).unwrap();
        // October's own report, early: 700.
        let mut early = parse(&page(
            [(326.0, "37 Einheiten"), (999.0, "")],
            "205 kW",
            "512 kW",
        ))
        .unwrap();
        early.issued = NaiveDate::from_ymd_opt(2030, 11, 5).unwrap();
        early.columns = vec![(
            oct,
            Values {
                heat_kwh: v(700.0),
                heat_units: v(0.0),
                ..Values::default()
            },
        )];
        merge(&mut known, &early);
        // November's report corrects October to 1250, marked provisional.
        let nov = parse(&page(
            [(188.0, "88 Einheiten"), (999.0, "")],
            "205 kW",
            "1.250** kW",
        ))
        .unwrap();
        assert_eq!(
            nov.columns[1].1.heat_kwh,
            Some(Value {
                v: 1250.0,
                provisional: true
            })
        );
        merge(&mut known, &nov);
        assert_eq!(known[&oct].heat_kwh.unwrap().value.v, 1250.0);
        // November's report shows no units for October: the known 0 stays.
        assert_eq!(known[&oct].heat_units.unwrap().value.v, 0.0);
        // Uploading the older report again does not undo the correction.
        merge(&mut known, &early);
        assert_eq!(known[&oct].heat_kwh.unwrap().value.v, 1250.0);
        // A column the report leaves empty (all "–*") adds no month.
        let none = Month::new(2020, 1).unwrap();
        let mut empty = early.clone();
        empty.columns = vec![(none, Values::default())];
        merge(&mut known, &empty);
        assert!(!known.contains_key(&none));
    }

    #[test]
    fn a_word_is_found_inside_a_token() {
        // "Verbrauch im März Verbrauch im April" as one token.
        let l = line(
            388.8,
            &[
                (183.0, "Verbrauch im"),
                (257.0, "Verbrauch im MärzVerbrauch im April"),
            ],
        );
        let at = l.find("Verbrauchim");
        assert_eq!(at.len(), 3);
        assert_eq!(at[1], 257.0);
        assert!(at[2] > at[1] + 40.0);
    }

    // rivet: verifies REQ-TECHEM-002
    #[test]
    fn other_pages_are_refused() {
        assert!(parse(&[line(700.0, &[(100.0, "Rechnung")])]).is_err());
        let mut p = page([(326.0, "37 Einheiten"), (999.0, "")], "205 kW", "512 kW");
        p.retain(|l| l.y != 684.8);
        assert_eq!(parse(&p).unwrap_err(), err("no report date"));
    }

    #[test]
    fn characters_become_lines_and_tokens() {
        let c = |x: f64, y: f64, s: &str| (x, y, s.to_string());
        let l = lines(vec![
            c(20.0, 100.0, "b"),
            c(14.0, 100.5, "a"),
            c(60.0, 99.5, "c"),
            c(10.0, 80.0, "z"),
        ]);
        assert_eq!(l.len(), 2);
        assert_eq!(
            l[0].tokens
                .iter()
                .map(|t| t.text.as_str())
                .collect::<Vec<_>>(),
            ["ab", "c"]
        );
        assert_eq!(l[1].tokens[0].text, "z");
    }

    #[test]
    fn numbers_read_the_german_way() {
        assert_eq!(value("2.345kWh"), v(2345.0));
        assert_eq!(value("0,7m³"), v(0.7));
        assert_eq!(
            value("123**kWh"),
            Some(Value {
                v: 123.0,
                provisional: true
            })
        );
        assert_eq!(value("–*"), None);
        assert!(month_in("ber2026").is_none());
        assert_eq!(month_in("März2025"), Month::new(2025, 3));
    }

    // rivet: verifies REQ-TECHEM-002
    #[test]
    fn degree_days_count_days_below_15() {
        let c = climate(&[10.0, 16.0, -2.0]).unwrap();
        assert_eq!(c.degree_days, 10.0 + 22.0);
        assert!((c.mean_c - 8.0).abs() < 1e-9);
        assert_eq!(c.days, 3);
        assert!(climate(&[]).is_none());
    }
}
