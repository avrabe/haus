//! Techem reports uploaded on the Heizung page, and the monthly climate
//! that explains them (REQ-TECHEM-002, DD-029).
//!
//! An uploaded PDF is read in memory and dropped: only the month's numbers
//! reach the store, never the PDF or the names and addresses on it.

use crate::state::{run_blocking, AppState};
use axum::extract::{Multipart, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::NaiveDate;
use haus_core::store::Store;
use haus_core::techem::{self, Climate, Month, Record, Report};
use std::collections::BTreeMap;
use std::time::Duration;

/// A Verbrauchsinfo is about 25 KB; anything far larger is not one.
pub const MAX_FILE: usize = 2 * 1024 * 1024;
/// At most this many files are read per upload: 5 years of monthly reports.
pub const MAX_FILES: usize = 60;
/// The upload's whole body.
pub const MAX_BODY: usize = 64 * 1024 * 1024;

/// The hidden subcommand that reads one PDF from stdin.
pub const READ_CMD: &str = "techem-read";
/// Limits of the reading process: a small PDF can inflate to gigabytes
/// (a "zip bomb"), and the reader is a large parser of untrusted input.
const READ_MEMORY_KIB: u64 = 768 * 1024;
const READ_CPU_S: u64 = 20;
const READ_WALL: Duration = Duration::from_secs(30);
/// One reading process at a time, however many uploads come in.
static READING: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

const TECHEM: &str = "techem/";
const CLIMATE: &str = "climate/";

/// The characters of a PDF's pages with their positions.
struct Chars(Vec<(f64, f64, String)>);

impl pdf_extract::OutputDev for Chars {
    fn begin_page(
        &mut self,
        _: u32,
        _: &pdf_extract::MediaBox,
        _: Option<(f64, f64, f64, f64)>,
    ) -> Result<(), pdf_extract::OutputError> {
        Ok(())
    }
    fn end_page(&mut self) -> Result<(), pdf_extract::OutputError> {
        Ok(())
    }
    fn output_character(
        &mut self,
        trm: &pdf_extract::Transform,
        _: f64,
        _: f64,
        _: f64,
        c: &str,
    ) -> Result<(), pdf_extract::OutputError> {
        self.0.push((trm.m31, trm.m32, c.to_string()));
        Ok(())
    }
    fn begin_word(&mut self) -> Result<(), pdf_extract::OutputError> {
        Ok(())
    }
    fn end_word(&mut self) -> Result<(), pdf_extract::OutputError> {
        Ok(())
    }
    fn end_line(&mut self) -> Result<(), pdf_extract::OutputError> {
        Ok(())
    }
}

/// Read a Verbrauchsinfo PDF; blocking. A PDF the reader cannot handle,
/// even one that makes it panic, is an error, never a crash.
pub fn read_pdf(bytes: &[u8]) -> Result<Report, String> {
    if !bytes.starts_with(b"%PDF-") {
        return Err("not a PDF".into());
    }
    let page = std::panic::catch_unwind(|| -> Result<Vec<techem::Line>, String> {
        let doc = pdf_extract::Document::load_mem(bytes).map_err(|e| e.to_string())?;
        if doc.get_pages().len() != 1 {
            return Err("a Verbrauchsinfo has one page".into());
        }
        let mut chars = Chars(Vec::new());
        pdf_extract::output_doc(&doc, &mut chars).map_err(|e| e.to_string())?;
        Ok(techem::lines(chars.0))
    })
    .map_err(|_| "the PDF could not be read".to_string())??;
    techem::parse(&page).map_err(|e| e.to_string())
}

/// `haus techem-read`: one PDF on stdin, the report as JSON on the last
/// line of stdout. Exit 1 if it is not a Verbrauchsinfo.
pub fn read_stdin() -> i32 {
    use std::io::Read;
    let mut b = Vec::new();
    if std::io::stdin()
        .take(MAX_FILE as u64 + 1)
        .read_to_end(&mut b)
        .is_err()
        || b.len() > MAX_FILE
    {
        eprintln!("too large");
        return 1;
    }
    match read_pdf(&b).and_then(|r| serde_json::to_string(&r).map_err(|e| e.to_string())) {
        Ok(json) => {
            println!("\n{json}");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

/// Read a PDF in a separate haus process limited in memory, CPU time and
/// wall time, so a hostile PDF can kill only that process.
#[cfg_attr(test, allow(dead_code))]
pub async fn read_isolated(bytes: Vec<u8>) -> Result<Report, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    read_with(&exe, bytes).await
}

async fn read_with(exe: &std::path::Path, bytes: Vec<u8>) -> Result<Report, String> {
    use tokio::io::AsyncWriteExt;
    let _one = READING.acquire().await.map_err(|e| e.to_string())?;
    // `ulimit -v` is enforced on Linux, where haus runs; elsewhere it may be
    // refused, and the CPU and wall limits still hold.
    let script = format!(
        "ulimit -v {READ_MEMORY_KIB} 2>/dev/null; ulimit -t {READ_CPU_S} 2>/dev/null; exec \"$0\" {READ_CMD}"
    );
    let mut child = tokio::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .arg(exe)
        .env_clear()
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let run = async move {
        // A child that dies early closes the pipe; its exit status tells why.
        let _ = stdin.write_all(&bytes).await;
        drop(stdin);
        child.wait_with_output().await.map_err(|e| e.to_string())
    };
    let out = tokio::time::timeout(READ_WALL, run)
        .await
        .map_err(|_| "reading took too long".to_string())??;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        let why = why.lines().next().unwrap_or("").trim();
        return Err(if why.is_empty() {
            format!("the reader stopped ({})", out.status)
        } else {
            why.chars().take(200).collect()
        });
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let last = stdout
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("");
    serde_json::from_str(last).map_err(|e| e.to_string())
}

/// What haus knows of each month from the reports.
pub fn known(store: &Store) -> Result<BTreeMap<Month, Record>, String> {
    notes(store, TECHEM)
}

/// The climate of each month haus has fetched.
pub fn climate(store: &Store) -> Result<BTreeMap<Month, Climate>, String> {
    notes(store, CLIMATE)
}

fn notes<T: serde::de::DeserializeOwned>(
    store: &Store,
    prefix: &str,
) -> Result<BTreeMap<Month, T>, String> {
    let mut out = BTreeMap::new();
    for (k, v) in store.notes(prefix).map_err(|e| e.to_string())? {
        let Some(m) = Month::parse_key(&k[prefix.len()..]) else {
            continue;
        };
        out.insert(m, serde_json::from_str(&v).map_err(|e| e.to_string())?);
    }
    Ok(out)
}

/// Fold reports into the store; blocking. Returns the months touched.
pub fn save(store: &Store, reports: &[Report]) -> Result<usize, String> {
    let mut all = known(store)?;
    let mut touched = std::collections::BTreeSet::new();
    for r in reports {
        techem::merge(&mut all, r);
        touched.extend(r.columns.iter().map(|c| c.0));
    }
    let rows: Vec<(String, String)> = all
        .iter()
        .filter(|(m, _)| touched.contains(*m))
        .map(|(m, r)| {
            Ok((
                format!("{TECHEM}{}", m.key()),
                serde_json::to_string(r).map_err(|e| e.to_string())?,
            ))
        })
        .collect::<Result<_, String>>()?;
    store.set_notes(&rows).map_err(|e| e.to_string())?;
    Ok(touched.len())
}

/// Only a post from haus's own page is taken: the page has no login, so a
/// foreign page could otherwise post numbers into it. Browsers say where a
/// request comes from in Sec-Fetch-Site, and proxies leave it alone; only
/// "same-origin" (and "none", typed by the user) pass. Without that header
/// only a client that sends no Origin either, a tool such as curl and not a
/// browser, passes.
pub fn allowed_origin(h: &HeaderMap) -> bool {
    match h.get("sec-fetch-site").map(|v| v.to_str()) {
        Some(Ok(v)) => v.eq_ignore_ascii_case("same-origin") || v.eq_ignore_ascii_case("none"),
        Some(Err(_)) => false,
        None => h.get(header::ORIGIN).is_none(),
    }
}

/// POST /heizung: one or more Verbrauchsinfo PDFs. Answers with a redirect
/// back to the page, which says how many were read.
pub async fn upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut form: Multipart,
) -> Response {
    if !allowed_origin(&headers) {
        return (StatusCode::FORBIDDEN, "upload from another site refused").into_response();
    }
    let mut files: Vec<Vec<u8>> = Vec::new();
    let mut failed = 0usize;
    loop {
        match form.next_field().await {
            Ok(Some(f)) => match f.bytes().await {
                Ok(b) if b.is_empty() => {}
                Ok(b) if b.len() > MAX_FILE || files.len() >= MAX_FILES => failed += 1,
                Ok(b) => files.push(b.to_vec()),
                Err(_) => failed += 1,
            },
            Ok(None) => break,
            Err(e) => {
                return (StatusCode::BAD_REQUEST, format!("upload: {e}")).into_response();
            }
        }
    }
    let mut reports = Vec::new();
    let mut bad = 0usize;
    for b in files {
        match read(b).await {
            Ok(r) => reports.push(r),
            Err(e) => {
                // The file name is not logged: it carries the address.
                tracing::warn!("techem: a file was not read: {e}");
                bad += 1;
            }
        }
    }
    let s = state.clone();
    let result = run_blocking(move || save(s.ingest.store(), &reports).map(|n| (n, reports.len())))
        .await
        .map(|(_, ok)| (ok, bad));
    match result {
        Ok((ok, bad)) => {
            tracing::info!("techem: {ok} report(s) read, {} refused", bad + failed);
            if ok > 0 {
                if let Some(p) = crate::weather::place() {
                    tokio::spawn(fill_climate(state.clone(), p));
                }
            }
            (
                StatusCode::SEE_OTHER,
                [(
                    header::LOCATION,
                    format!("heizung?techem={ok}-{}#techem", bad + failed),
                )],
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!("techem: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "store unwritable").into_response()
        }
    }
}

/// The reader: a process of its own; in unit tests, where the test binary
/// has no `techem-read`, in place (`read_with` is tested on the binary).
async fn read(b: Vec<u8>) -> Result<Report, String> {
    #[cfg(not(test))]
    return read_isolated(b).await;
    #[cfg(test)]
    return run_blocking(move || read_pdf(&b)).await;
}

/// The page's notice for `?techem=<read>-<refused>`.
pub fn notice(q: Option<&str>) -> Option<String> {
    let (a, b) = q?.split_once('-')?;
    let (ok, bad): (usize, usize) = (a.parse().ok()?, b.parse().ok()?);
    Some(match (ok, bad) {
        (0, 0) => "No file was chosen.".to_string(),
        (n, 0) => format!("{n} report(s) read."),
        (n, m) => format!("{n} report(s) read, {m} file(s) were not a Techem Verbrauchsinfo."),
    })
}

/// Open-Meteo's archive for the daily mean temperatures from `from` to `to`
/// at the rounded place.
pub fn archive_url(p: crate::weather::Place, from: NaiveDate, to: NaiveDate) -> String {
    format!(
        "https://archive-api.open-meteo.com/v1/archive?latitude={:.1}&longitude={:.1}&start_date={from}&end_date={to}&daily=temperature_2m_mean&timezone=Europe%2FBerlin",
        p.lat, p.lon
    )
}

/// Monthly climate from an archive answer; only months with every day.
pub fn parse_archive(body: &str) -> Result<BTreeMap<Month, Climate>, String> {
    #[derive(serde::Deserialize)]
    struct Daily {
        time: Vec<NaiveDate>,
        temperature_2m_mean: Vec<Option<f64>>,
    }
    #[derive(serde::Deserialize)]
    struct Body {
        daily: Daily,
    }
    let b: Body = serde_json::from_str(body).map_err(|e| e.to_string())?;
    let mut by: BTreeMap<Month, Vec<Option<f64>>> = BTreeMap::new();
    for (d, t) in b.daily.time.iter().zip(b.daily.temperature_2m_mean) {
        by.entry(Month::of(*d)).or_default().push(t);
    }
    Ok(by
        .into_iter()
        .filter_map(|(m, ts)| {
            let days = (m.next().first_day() - m.first_day()).num_days() as usize;
            let all: Option<Vec<f64>> = ts.into_iter().collect();
            let all = all.filter(|v| v.len() == days)?;
            techem::climate(&all).map(|c| (m, c))
        })
        .collect())
}

/// Fetch the climate of the report months that have none yet and are over.
pub async fn fill_climate(state: AppState, p: crate::weather::Place) {
    let s = state.clone();
    let today = chrono::Local::now().date_naive();
    let missing = run_blocking(move || -> Result<Vec<Month>, String> {
        let store = s.ingest.store();
        let have = climate(store)?;
        Ok(known(store)?
            .into_keys()
            .filter(|m| !have.contains_key(m) && m.next().first_day() <= today)
            .collect())
    })
    .await;
    let missing = match missing {
        Ok(m) if !m.is_empty() => m,
        Ok(_) => return,
        Err(e) => {
            tracing::warn!("climate: {e}");
            return;
        }
    };
    let (from, to) = (
        missing[0].first_day(),
        missing[missing.len() - 1].next().first_day() - chrono::Duration::days(1),
    );
    let got = async {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("haus/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| e.to_string())?;
        let r = client
            .get(archive_url(p, from, to))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !r.status().is_success() {
            return Err(format!("HTTP {}", r.status()));
        }
        parse_archive(&r.text().await.map_err(|e| e.to_string())?)
    }
    .await;
    let months = match got {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!("climate: Open-Meteo archive: {e}");
            return;
        }
    };
    let rows: Vec<(String, String)> = months
        .iter()
        .filter(|(m, _)| missing.contains(m))
        .filter_map(|(m, c)| {
            Some((
                format!("{CLIMATE}{}", m.key()),
                serde_json::to_string(c).ok()?,
            ))
        })
        .collect();
    let n = rows.len();
    let s = state.clone();
    match run_blocking(move || s.ingest.store().set_notes(&rows)).await {
        Ok(()) => tracing::info!("climate: {n} month(s) from the Open-Meteo archive"),
        Err(e) => tracing::warn!("climate: {e}"),
    }
}

/// At startup and once a day: fill the climate of finished report months.
pub async fn run_climate(state: AppState, p: crate::weather::Place) {
    let mut tick = tokio::time::interval(Duration::from_secs(24 * 3600));
    loop {
        tick.tick().await;
        fill_climate(state.clone(), p).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // rivet: verifies REQ-TECHEM-002
    #[test]
    fn non_pdfs_and_broken_pdfs_are_refused() {
        assert_eq!(read_pdf(b"hello").unwrap_err(), "not a PDF");
        assert!(read_pdf(b"%PDF-1.4\n garbage").is_err());
    }

    // rivet: verifies REQ-TECHEM-002
    #[test]
    fn only_posts_from_the_page_itself_pass() {
        let with = |pairs: &[(&'static str, &str)]| {
            let mut h = HeaderMap::new();
            for (k, v) in pairs {
                h.insert(*k, v.parse().unwrap());
            }
            allowed_origin(&h)
        };
        assert!(with(&[("sec-fetch-site", "same-origin")]));
        assert!(with(&[("sec-fetch-site", "none")]));
        assert!(!with(&[("sec-fetch-site", "cross-site")]));
        assert!(!with(&[("sec-fetch-site", "same-site")]));
        // A browser without Sec-Fetch-Site still sends Origin: refused.
        assert!(!with(&[("origin", "https://elsewhere.example")]));
        // Neither header: not a browser, so no forged form.
        assert!(with(&[]));
    }

    #[test]
    fn the_notice_says_what_was_read() {
        assert_eq!(notice(Some("3-0")).unwrap(), "3 report(s) read.");
        assert!(notice(Some("2-1")).unwrap().contains("1 file(s) were not"));
        assert!(notice(Some("x")).is_none());
        assert!(notice(None).is_none());
    }

    // rivet: verifies REQ-TECHEM-002
    #[test]
    fn the_archive_gives_whole_months_only() {
        let mut time = Vec::new();
        let mut temp = Vec::new();
        // All of February 2030 and the first two days of March.
        for d in 1..=28 {
            time.push(format!("\"2030-02-{d:02}\""));
            temp.push(if d == 1 {
                "-2.0".to_string()
            } else {
                "10.0".to_string()
            });
        }
        time.push("\"2030-03-01\"".into());
        temp.push("5.0".into());
        time.push("\"2030-03-02\"".into());
        temp.push("null".into());
        let body = format!(
            r#"{{"daily":{{"time":[{}],"temperature_2m_mean":[{}]}}}}"#,
            time.join(","),
            temp.join(",")
        );
        let m = parse_archive(&body).unwrap();
        assert_eq!(m.len(), 1, "March is incomplete");
        let feb = m[&Month::new(2030, 2).unwrap()];
        assert_eq!(feb.days, 28);
        assert!((feb.degree_days - (22.0 + 27.0 * 10.0)).abs() < 1e-9);
        let p = crate::weather::parse_place("48.14,11.58").unwrap();
        let u = archive_url(
            p,
            NaiveDate::from_ymd_opt(2030, 2, 1).unwrap(),
            NaiveDate::from_ymd_opt(2030, 2, 28).unwrap(),
        );
        assert!(
            u.contains("latitude=48.1&longitude=11.6&start_date=2030-02-01&end_date=2030-02-28"),
            "{u}"
        );
    }

    // rivet: verifies REQ-TECHEM-002
    #[test]
    fn reports_are_merged_into_the_store() {
        let path = std::env::temp_dir().join(format!("haus-techem-{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(&path).unwrap();
        let m = Month::new(2030, 11).unwrap();
        let v = |v: f64| {
            Some(techem::Value {
                v,
                provisional: false,
            })
        };
        let r = |issued: (i32, u32, u32), kwh: f64| Report {
            month: m,
            issued: NaiveDate::from_ymd_opt(issued.0, issued.1, issued.2).unwrap(),
            columns: vec![(
                m,
                techem::Values {
                    heat_kwh: v(kwh),
                    ..Default::default()
                },
            )],
        };
        assert_eq!(save(&store, &[r((2030, 12, 3), 700.0)]).unwrap(), 1);
        save(&store, &[r((2031, 1, 5), 1250.0)]).unwrap();
        save(&store, &[r((2030, 12, 3), 700.0)]).unwrap();
        let k = known(&store).unwrap();
        assert_eq!(k[&m].heat_kwh.unwrap().value.v, 1250.0);
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    /// A one-page PDF with `(x, y, text)` in Helvetica 9 pt; `text` is
    /// WinAnsi bytes.
    fn pdf(texts: &[(f64, f64, &[u8])]) -> Vec<u8> {
        use pdf_extract::content::{Content, Operation};
        use pdf_extract::{dictionary, Document, Object, Stream, StringFormat};
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
        });
        let mut ops = Vec::new();
        for (x, y, t) in texts {
            ops.push(Operation::new("BT", vec![]));
            ops.push(Operation::new("Tf", vec!["F1".into(), 9.into()]));
            ops.push(Operation::new(
                "Tm",
                vec![
                    1.into(),
                    0.into(),
                    0.into(),
                    1.into(),
                    (*x as f32).into(),
                    (*y as f32).into(),
                ],
            ));
            ops.push(Operation::new(
                "Tj",
                vec![Object::String(t.to_vec(), StringFormat::Literal)],
            ));
            ops.push(Operation::new("ET", vec![]));
        }
        let content = doc.add_object(Stream::new(
            dictionary! {},
            Content { operations: ops }.encode().unwrap(),
        ));
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id, "Contents" => content,
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => font_id } },
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1,
            }),
        );
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", catalog);
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    /// A Verbrauchsinfo laid out as Techem's (positions measured on real
    /// reports), with invented numbers.
    fn report_pdf() -> Vec<u8> {
        pdf(&[
            (402.0, 720.0, b"Verbrauchsinfo f\xfcr"),
            (402.0, 702.0, b"Februar 2030"),
            (402.0, 684.8, b"Datum"),
            (402.0, 674.4, b"04.03.2030"),
            (
                71.0,
                415.6,
                b"Nachstehend erhalten Sie die Aufstellung f\xfcr den Zeitraum Februar 2030:",
            ),
            (183.0, 388.8, b"Verbrauch im"),
            (257.0, 388.8, b"Verbrauch im"),
            (326.0, 388.8, b"Verbrauch im"),
            (402.0, 388.8, b"aktueller Monat im Vergleich zu"),
            (177.0, 378.3, b"Februar 2030"),
            (257.0, 378.3, b"Januar 2030"),
            (326.0, 378.3, b"Februar 2029"),
            (83.0, 342.8, b"Heizung"),
            (190.0, 342.8, b"2.222 kWh"),
            (257.0, 342.8, b"1.777 kWh"),
            (326.0, 342.8, b"\x96*"),
            (418.0, 342.8, b"40 % weniger verbraucht"),
            (188.0, 327.2, b"71 Einheiten"),
            (257.0, 327.2, b"64 Einheiten"),
            (83.0, 293.0, b"Warmwasser"),
            (199.0, 293.0, b"155** kWh"),
            (257.0, 293.0, b"120 kWh"),
            (326.0, 293.0, b"\x96*"),
            (212.0, 277.5, b"0,9 m\xb3"),
            (257.0, 277.5, b"0,6 m\xb3"),
        ])
    }

    // rivet: verifies REQ-TECHEM-002
    // rivet: verifies DD-029
    #[test]
    fn a_report_pdf_is_read() {
        let r = read_pdf(&report_pdf()).unwrap();
        assert_eq!(r.month, Month::new(2030, 2).unwrap());
        assert_eq!(r.issued, NaiveDate::from_ymd_opt(2030, 3, 4).unwrap());
        let v = |v: f64| {
            Some(techem::Value {
                v,
                provisional: false,
            })
        };
        let (feb, jan, year) = (&r.columns[0].1, &r.columns[1].1, &r.columns[2].1);
        assert_eq!((feb.heat_kwh, feb.heat_units), (v(2222.0), v(71.0)));
        assert_eq!(
            feb.water_kwh,
            Some(techem::Value {
                v: 155.0,
                provisional: true
            })
        );
        assert_eq!(feb.water_m3, v(0.9));
        assert_eq!(
            (jan.heat_kwh, jan.heat_units, jan.water_m3),
            (v(1777.0), v(64.0), v(0.6))
        );
        assert_eq!(*year, techem::Values::default());
    }

    /// The owner's own reports, outside the repository:
    /// `HAUS_TECHEM_PDFS=<dir> cargo test -- --ignored real_reports`.
    #[test]
    #[ignore]
    fn real_reports() {
        let dir = std::env::var("HAUS_TECHEM_PDFS").expect("HAUS_TECHEM_PDFS");
        let mut n = 0;
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            let name = p
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            if name.ends_with(".pdf") && name.contains("Verbrauchsinfo") {
                let r = read_pdf(&std::fs::read(&p).unwrap());
                assert!(r.is_ok(), "{}: {:?}", p.display(), r.err());
                n += 1;
            }
        }
        assert!(n > 0, "no Verbrauchsinfo PDF found");
        eprintln!("{n} reports read");
    }

    fn app(state: AppState) -> axum::Router {
        axum::Router::new()
            .route(
                "/heizung",
                axum::routing::get(crate::heating_page::heizung_page)
                    .post(upload)
                    .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY)),
            )
            .with_state(state)
    }

    fn multipart(files: &[&[u8]], site: &str) -> axum::http::Request<axum::body::Body> {
        let mut body = Vec::new();
        for f in files {
            body.extend_from_slice(b"--XyZ\r\nContent-Disposition: form-data; name=\"report\"; filename=\"r.pdf\"\r\nContent-Type: application/pdf\r\n\r\n");
            body.extend_from_slice(f);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(b"--XyZ--\r\n");
        axum::http::Request::post("/heizung")
            .header("content-type", "multipart/form-data; boundary=XyZ")
            .header("sec-fetch-site", site)
            .body(axum::body::Body::from(body))
            .unwrap()
    }

    // rivet: verifies REQ-TECHEM-002
    #[tokio::test]
    async fn an_upload_is_read_stored_and_shown() {
        use tower::ServiceExt;
        let _g = crate::state::tests::serial().await;
        let state = crate::state::tests::test_state("techem", Default::default());
        let app = app(state.clone());
        let pdf = report_pdf();
        let r = app
            .clone()
            .oneshot(multipart(&[&pdf, b"not a pdf"], "same-origin"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        assert_eq!(r.headers()[header::LOCATION], "heizung?techem=1-1#techem");
        let k = known(state.ingest.store()).unwrap();
        assert_eq!(
            k[&Month::new(2030, 2).unwrap()].heat_kwh.unwrap().value.v,
            2222.0
        );
        assert_eq!(
            k[&Month::new(2030, 1).unwrap()].heat_units.unwrap().value.v,
            64.0
        );
        // Another site's form cannot post.
        let r = app
            .clone()
            .oneshot(multipart(&[&pdf], "cross-site"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        // The page shows the notice and the months.
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::get("/heizung?techem=1-1")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let b = axum::body::to_bytes(r.into_body(), 10 << 20).await.unwrap();
        let h = String::from_utf8_lossy(&b);
        assert!(h.contains("1 report(s) read, 1 file(s) were not"), "{h}");
        assert!(
            h.contains("<td>2030-02</td><td class=\"num\">2222</td>"),
            "{h}"
        );
    }

    /// The haus binary cargo builds next to this test binary (for the
    /// integration tests in tests/).
    fn haus_exe() -> std::path::PathBuf {
        let me = std::env::current_exe().unwrap();
        let exe = me.parent().unwrap().parent().unwrap().join("haus");
        assert!(exe.exists(), "{} not built", exe.display());
        exe
    }

    // rivet: verifies REQ-TECHEM-002
    // rivet: verifies DD-029
    #[tokio::test]
    async fn the_reader_runs_as_its_own_process() {
        let r = read_with(&haus_exe(), report_pdf()).await.unwrap();
        assert_eq!(r, read_pdf(&report_pdf()).unwrap());
        let e = read_with(&haus_exe(), b"%PDF-1.4 nothing".to_vec())
            .await
            .unwrap_err();
        assert!(!e.is_empty());
    }

    /// A 1 MiB PDF whose page inflates to 1 GiB: the reading process hits
    /// its memory limit and dies; haus answers with an error. Linux only,
    /// where `ulimit -v` is enforced.
    // rivet: verifies REQ-TECHEM-002
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_pdf_bomb_kills_only_the_reader() {
        use flate2::{write::ZlibEncoder, Compression};
        use pdf_extract::{dictionary, Document, Object, Stream};
        use std::io::Write;
        let mut z = ZlibEncoder::new(Vec::new(), Compression::best());
        let block = vec![b' '; 1 << 20];
        for _ in 0..1024 {
            z.write_all(&block).unwrap();
        }
        let packed = z.finish().unwrap();
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let content = doc.add_object(Stream::new(
            dictionary! { "Filter" => "FlateDecode" },
            packed,
        ));
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id, "Contents" => content,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1,
            }),
        );
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", catalog);
        let mut bomb = Vec::new();
        doc.save_to(&mut bomb).unwrap();
        assert!(bomb.len() < MAX_FILE, "{}", bomb.len());
        let t = std::time::Instant::now();
        let e = read_with(&haus_exe(), bomb).await.unwrap_err();
        // The limit stopped it, not a parse error after inflating 1 GiB.
        assert!(e.contains("memory allocation"), "{e}");
        assert!(t.elapsed() < READ_WALL + Duration::from_secs(5));
    }
}
