use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{Days, NaiveDate};
use sqlx::PgPool;
use tracing::{info, warn};

use crate::config::NrdList;
use crate::db;
use crate::sources::{self, Source};

/// Scheduled runs retry phase1 files this many days back, so a missed day is picked up later.
const DATED_LOOKBACK_DAYS: u64 = 3;
/// Domains whose latest possible registration date is older than this are deleted.
pub const RETENTION_DAYS: u64 = 366;

pub struct Processor {
    pool: PgPool,
    client: reqwest::Client,
    list: Arc<NrdList>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Ingested(db::UpsertStats),
    /// Already fetched for this run date.
    Skipped,
}

/// Per-run tally; `failed > 0` means at least one source errored.
#[derive(Debug, Default, Clone, Copy)]
pub struct Summary {
    pub ingested: usize,
    pub skipped: usize,
    pub failed: usize,
}

impl Processor {
    pub fn new(pool: PgPool, list: Arc<NrdList>) -> Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent(concat!("whyte/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(30 * 60))
            .build()?;
        Ok(Self { pool, client, list })
    }

    /// Phase1 for every date in `start..=end`, then each snapshot source once.
    ///
    /// Snapshot lists only describe the present, so they are never fetched per backfill date.
    pub async fn backfill(
        &self,
        start: NaiveDate,
        end: NaiveDate,
        today: NaiveDate,
        force: bool,
    ) -> Summary {
        let mut summary = Summary::default();
        if self.list.phase1.url().is_none() {
            warn!("phase1 url not configured; skipping dated downloads");
        } else {
            for date in start.iter_days().take_while(|d| *d <= end) {
                if let Some(source) = sources::dated(&self.list, date) {
                    self.run_one(&source, today, force, &mut summary).await;
                }
            }
        }
        for source in sources::snapshots(&self.list, today) {
            self.run_one(&source, today, force, &mut summary).await;
        }
        summary
    }

    /// One scheduler tick: phase1 for the last few days plus today's snapshots. Sources that
    /// already completed are skipped, so frequent ticks only retry what is missing.
    pub async fn scheduled(&self, today: NaiveDate) -> Summary {
        let start = today - Days::new(DATED_LOOKBACK_DAYS);
        let end = today - Days::new(1);
        self.backfill(start, end, today, false).await
    }

    pub async fn cleanup(&self, today: NaiveDate) -> Result<u64> {
        let cutoff = today - Days::new(RETENTION_DAYS);
        let deleted = db::cleanup(&self.pool, cutoff).await?;
        info!(deleted, %cutoff, "cleanup removed domains registered before cutoff");
        Ok(deleted)
    }

    async fn run_one(&self, source: &Source, today: NaiveDate, force: bool, summary: &mut Summary) {
        match self.ingest(source, today, force).await {
            Ok(Outcome::Ingested(stats)) => {
                summary.ingested += 1;
                info!(
                    source = %source.key,
                    run_date = %source.run_date,
                    inserted = stats.inserted,
                    updated = stats.updated,
                    "ingested"
                );
            }
            Ok(Outcome::Skipped) => {
                summary.skipped += 1;
                info!(source = %source.key, run_date = %source.run_date, "already fetched; skipping");
            }
            Err(err) => {
                summary.failed += 1;
                warn!(source = %source.key, run_date = %source.run_date, "failed: {err:#}");
            }
        }
    }

    pub async fn ingest(&self, source: &Source, today: NaiveDate, force: bool) -> Result<Outcome> {
        if !force && db::run_exists(&self.pool, &source.key, source.run_date).await? {
            return Ok(Outcome::Skipped);
        }
        info!(source = %source.key, url = %source.url, "downloading");
        let download = sources::download(&self.client, &source.url).await?;
        let format = source.format;
        let file = download.file;
        let parsed = tokio::task::spawn_blocking(move || sources::parse(file.path(), format))
            .await
            .context("parser task panicked")??;
        if parsed.domains.is_empty() {
            bail!("no domains parsed from {}", source.url);
        }

        // Reference date for rolling lists: the list's own header, else HTTP Last-Modified,
        // else the fetch date; never in the future.
        let reference = parsed
            .list_date
            .or(download.last_modified)
            .unwrap_or(today)
            .min(today);
        let (min, max) = source.window.interval(reference);

        let domains: Vec<String> = parsed.domains.into_iter().collect();
        let stats = db::upsert_domains(&self.pool, &domains, min, max).await?;
        db::record_run(&self.pool, &source.key, source.run_date, domains.len() as u64).await?;
        Ok(Outcome::Ingested(stats))
    }
}
