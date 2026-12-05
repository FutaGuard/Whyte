//! NRD source definitions, downloading and parsing.
//!
//! Every source carries a registration-date [`Window`]: the range of dates its entries can
//! have been registered on. Only phase1 (one file per registration day) is exact; the others
//! are rolling snapshots whose window is relative to the list's own reference date.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek};
use std::path::Path;

use anyhow::{Context, Result, bail};
use base64::Engine;
use chrono::{DateTime, Days, NaiveDate, Utc};
use flate2::read::MultiGzDecoder;
use futures::StreamExt;
use reqwest::header::LAST_MODIFIED;
use tempfile::NamedTempFile;
use tokio::io::AsyncWriteExt;

use crate::config::NrdList;
use crate::domain;

/// Phase2 snapshot files and their age range in days `(file, oldest, newest)`.
const PHASE2_FILES: &[(&str, u64, u64)] = &[("nrd-1w.csv", 7, 0), ("nrd-1m.csv", 30, 0)];
/// Phase3 "latest" daily file: covers one registration day published with a lag of up to a few days.
const PHASE3_WINDOW: (u64, u64) = (3, 0);
/// Phase4 hagezi lists: `nrdA-B` holds domains registered A..=B days before the list date.
const PHASE4_FILES: &[(&str, u64, u64)] = &[
    ("nrd7", 7, 1),
    ("nrd14-8", 14, 8),
    ("nrd21-15", 21, 15),
    ("nrd28-22", 28, 22),
    ("nrd35-29", 35, 29),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// ZIP archive of plain-text lists.
    Zip,
    /// One entry per line; `#`, `!`, `;` lines are comments.
    Text,
    /// CSV; the domain column is found from the header or the first data row.
    Csv,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Window {
    /// Registered on exactly this date.
    On(NaiveDate),
    /// Registered between `oldest` and `newest` days before the list's reference date.
    DaysAgo { oldest: u64, newest: u64 },
}

impl Window {
    /// Inclusive `(earliest, latest)` registration dates.
    pub fn interval(self, reference: NaiveDate) -> (NaiveDate, NaiveDate) {
        match self {
            Window::On(date) => (date, date),
            Window::DaysAgo { oldest, newest } => (
                reference - Days::new(oldest),
                reference - Days::new(newest),
            ),
        }
    }
}

/// One downloadable list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    /// Stable key used to record completed runs, e.g. `phase4:nrd7`.
    pub key: String,
    pub url: String,
    pub format: Format,
    pub window: Window,
    /// Date the run is recorded under: the registration date for dated sources, the fetch
    /// date for snapshots. A `(key, run_date)` pair is fetched at most once unless forced.
    pub run_date: NaiveDate,
}

/// Phase1 (whoisds) file for registration `date`; `{args}` = base64("YYYY-MM-DD.zip").
pub fn dated(list: &NrdList, date: NaiveDate) -> Option<Source> {
    let template = list.phase1.url()?;
    let args = base64::engine::general_purpose::STANDARD
        .encode(format!("{}.zip", date.format("%Y-%m-%d")));
    Some(Source {
        key: "phase1".to_owned(),
        url: expand(template, &args),
        format: Format::Zip,
        window: Window::On(date),
        run_date: date,
    })
}

/// Rolling snapshot sources (phase2..4) fetched on `today`.
pub fn snapshots(list: &NrdList, today: NaiveDate) -> Vec<Source> {
    let mut out = Vec::new();
    if let Some(template) = list.phase2.url() {
        out.extend(PHASE2_FILES.iter().map(|&(file, oldest, newest)| Source {
            key: format!("phase2:{file}"),
            url: expand(template, file),
            format: Format::Csv,
            window: Window::DaysAgo { oldest, newest },
            run_date: today,
        }));
    }
    if let Some(url) = list.phase3.url() {
        out.push(Source {
            key: "phase3".to_owned(),
            url: url.to_owned(),
            format: Format::Csv,
            window: Window::DaysAgo {
                oldest: PHASE3_WINDOW.0,
                newest: PHASE3_WINDOW.1,
            },
            run_date: today,
        });
    }
    if let Some(template) = list.phase4.url() {
        out.extend(PHASE4_FILES.iter().map(|&(file, oldest, newest)| Source {
            key: format!("phase4:{file}"),
            url: expand(template, &format!("{file}.txt")),
            format: Format::Text,
            window: Window::DaysAgo { oldest, newest },
            run_date: today,
        }));
    }
    out
}

/// Substitutes `{args}`, or appends `arg` when the template has no placeholder.
fn expand(template: &str, arg: &str) -> String {
    if template.contains("{args}") {
        template.replacen("{args}", arg, 1)
    } else {
        format!("{template}{arg}")
    }
}

/// A downloaded list on disk plus the HTTP `Last-Modified` date, if any.
pub struct Download {
    pub file: NamedTempFile,
    pub last_modified: Option<NaiveDate>,
}

/// Streams `url` into a temp file so large lists never sit in memory.
pub async fn download(client: &reqwest::Client, url: &str) -> Result<Download> {
    let resp = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .with_context(|| format!("GET {url}"))?;
    let last_modified = resp
        .headers()
        .get(LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| DateTime::parse_from_rfc2822(v).ok())
        .map(|dt| dt.with_timezone(&Utc).date_naive());

    let tmp = NamedTempFile::new().context("creating temp file")?;
    let mut out = tokio::fs::File::from_std(tmp.as_file().try_clone()?);
    let mut body = resp.bytes_stream();
    while let Some(chunk) = body.next().await {
        let chunk = chunk.with_context(|| format!("reading body of {url}"))?;
        out.write_all(&chunk).await?;
    }
    out.flush().await?;
    Ok(Download {
        file: tmp,
        last_modified,
    })
}

/// Parsed list contents.
#[derive(Debug, Default)]
pub struct Parsed {
    pub domains: HashSet<String>,
    /// Date from a `# Last modified:` header line (hagezi style), if present.
    pub list_date: Option<NaiveDate>,
}

/// Parses a downloaded file. Gzip compression is detected from the magic bytes for any format.
pub fn parse(path: &Path, format: Format) -> Result<Parsed> {
    let mut file = File::open(path)?;
    let mut magic = [0u8; 4];
    let n = read_prefix(&mut file, &mut magic)?;
    file.rewind()?;
    let magic = &magic[..n];

    if format == Format::Zip {
        if !magic.starts_with(b"PK\x03\x04") {
            bail!("expected a ZIP archive, got {}", describe_magic(magic));
        }
        return parse_zip(file);
    }

    let reader: Box<dyn Read> = if magic.starts_with(&[0x1f, 0x8b]) {
        Box::new(MultiGzDecoder::new(file))
    } else {
        Box::new(file)
    };
    match format {
        Format::Text => parse_text(BufReader::new(reader)),
        Format::Csv => parse_csv(reader),
        Format::Zip => unreachable!(),
    }
}

fn read_prefix(file: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..])? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}

fn describe_magic(magic: &[u8]) -> String {
    if magic.is_empty() {
        "an empty response".to_owned()
    } else if magic.first() == Some(&b'<') {
        "an HTML page (file probably not published yet)".to_owned()
    } else {
        format!("bytes {magic:02x?}")
    }
}

fn parse_zip(file: File) -> Result<Parsed> {
    let mut archive = zip::ZipArchive::new(file).context("opening ZIP archive")?;
    let mut parsed = Parsed::default();
    for i in 0..archive.len() {
        let entry = archive.by_index(i)?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().to_owned();
        let part = parse_text(BufReader::new(entry))
            .with_context(|| format!("reading ZIP entry {name}"))?;
        parsed.domains.extend(part.domains);
        parsed.list_date = parsed.list_date.or(part.list_date);
    }
    Ok(parsed)
}

fn parse_text(mut reader: impl BufRead) -> Result<Parsed> {
    let mut parsed = Parsed::default();
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim();
        if let Some(comment) = text.strip_prefix(['#', '!', ';']) {
            if parsed.list_date.is_none() {
                parsed.list_date = header_date(comment);
            }
            continue;
        }
        if let Some(d) = domain::normalize(text) {
            parsed.domains.insert(d);
        }
    }
    Ok(parsed)
}

/// Parses `Last modified: 05 Dec 2026 07:05 UTC` (hagezi header) into its date.
fn header_date(comment: &str) -> Option<NaiveDate> {
    let (key, value) = comment.split_once(':')?;
    if !key.trim().eq_ignore_ascii_case("last modified") {
        return None;
    }
    let date: Vec<&str> = value.split_whitespace().take(3).collect();
    NaiveDate::parse_from_str(&date.join(" "), "%d %b %Y").ok()
}

fn parse_csv(reader: impl Read) -> Result<Parsed> {
    let mut rdr = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .comment(Some(b'#'))
        .from_reader(reader);
    let mut parsed = Parsed::default();
    let mut column: Option<usize> = None;
    let mut record = csv::StringRecord::new();
    let mut first = true;
    while rdr.read_record(&mut record)? {
        if first {
            first = false;
            // A header row has no domain in it; pick the column named like "domain".
            if record.iter().all(|f| domain::normalize(f).is_none()) {
                column = record
                    .iter()
                    .position(|f| f.to_ascii_lowercase().contains("domain"));
                continue;
            }
        }
        let col = *column.get_or_insert_with(|| {
            record
                .iter()
                .position(|f| domain::normalize(f).is_some())
                .unwrap_or(0)
        });
        if let Some(d) = record.get(col).and_then(domain::normalize) {
            parsed.domains.insert(d);
        }
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::{Compression, write::GzEncoder};

    use super::*;
    use crate::config::Config;

    fn date(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    fn write_tmp(bytes: &[u8]) -> NamedTempFile {
        let mut f = NamedTempFile::new().unwrap();
        f.write_all(bytes).unwrap();
        f
    }

    fn sorted(p: &Parsed) -> Vec<&str> {
        let mut v: Vec<&str> = p.domains.iter().map(String::as_str).collect();
        v.sort_unstable();
        v
    }

    #[test]
    fn text_list_with_hagezi_header() {
        let f = write_tmp(
            b"# Title: NRD\n# Last modified: 05 Dec 2026 07:05 UTC\n#\nB.com\nb.com\n\n0.0.0.0\nc.org\n",
        );
        let p = parse(f.path(), Format::Text).unwrap();
        assert_eq!(sorted(&p), ["b.com", "c.org"]);
        assert_eq!(p.list_date, Some(date("2026-12-05")));
    }

    #[test]
    fn csv_header_selects_domain_column() {
        let f = write_tmp(b"num,domain_name,create_date\n1,a.com,2026-12-01\n2,b.net,2026-12-01\n");
        let p = parse(f.path(), Format::Csv).unwrap();
        assert_eq!(sorted(&p), ["a.com", "b.net"]);
    }

    #[test]
    fn csv_without_header_uses_first_domain_column() {
        let f = write_tmp(b"a.se\nb.sk\n");
        assert_eq!(sorted(&parse(f.path(), Format::Csv).unwrap()), ["a.se", "b.sk"]);

        let f = write_tmp(b"1,a.com,x\n2,b.com,y\n");
        assert_eq!(sorted(&parse(f.path(), Format::Csv).unwrap()), ["a.com", "b.com"]);
    }

    #[test]
    fn gzip_is_detected_for_csv() {
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(b"id,domain\n1,a.com\n").unwrap();
        let f = write_tmp(&gz.finish().unwrap());
        assert_eq!(sorted(&parse(f.path(), Format::Csv).unwrap()), ["a.com"]);
    }

    #[test]
    fn zip_entries_are_merged() {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("domain-names.txt", opts).unwrap();
            zw.write_all(b"a.com\nb.com\n").unwrap();
            zw.start_file("more.txt", opts).unwrap();
            zw.write_all(b"c.com\n").unwrap();
            zw.finish().unwrap();
        }
        let f = write_tmp(buf.get_ref());
        assert_eq!(
            sorted(&parse(f.path(), Format::Zip).unwrap()),
            ["a.com", "b.com", "c.com"]
        );
    }

    #[test]
    fn zip_rejects_html_error_page() {
        let f = write_tmp(b"<!DOCTYPE html><html>not found</html>");
        let err = parse(f.path(), Format::Zip).unwrap_err().to_string();
        assert!(err.contains("HTML"), "{err}");
    }

    #[test]
    fn windows_resolve_against_reference_date() {
        let r = date("2026-12-05");
        assert_eq!(
            Window::DaysAgo { oldest: 7, newest: 1 }.interval(r),
            (date("2026-11-28"), date("2026-12-04"))
        );
        assert_eq!(
            Window::On(date("2026-12-01")).interval(r),
            (date("2026-12-01"), date("2026-12-01"))
        );
    }

    #[test]
    fn source_urls_and_keys() {
        let cfg: Config = serde_yaml::from_str(
            r#"
nrdlist:
  phase1: { url: "https://w.example/{args}/nrd" }
  phase2: { url: "https://s.example/" }
  phase4: { url: "https://h.example/domains/{args}" }
database: { host: h, port: 1, user: u, dbname: d }
"#,
        )
        .unwrap();
        let today = date("2026-12-05");

        let d = dated(&cfg.nrdlist, date("2026-03-26")).unwrap();
        assert_eq!(d.url, "https://w.example/MjAyNi0wMy0yNi56aXA=/nrd");
        assert_eq!(d.window, Window::On(date("2026-03-26")));

        let snaps = snapshots(&cfg.nrdlist, today);
        let urls: Vec<(&str, &str)> = snaps
            .iter()
            .map(|s| (s.key.as_str(), s.url.as_str()))
            .collect();
        assert_eq!(
            urls,
            [
                ("phase2:nrd-1w.csv", "https://s.example/nrd-1w.csv"),
                ("phase2:nrd-1m.csv", "https://s.example/nrd-1m.csv"),
                ("phase4:nrd7", "https://h.example/domains/nrd7.txt"),
                ("phase4:nrd14-8", "https://h.example/domains/nrd14-8.txt"),
                ("phase4:nrd21-15", "https://h.example/domains/nrd21-15.txt"),
                ("phase4:nrd28-22", "https://h.example/domains/nrd28-22.txt"),
                ("phase4:nrd35-29", "https://h.example/domains/nrd35-29.txt"),
            ]
        );
        assert!(snaps.iter().all(|s| s.run_date == today));
    }
}
