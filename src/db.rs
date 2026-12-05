use std::str::FromStr;

use anyhow::{Context, Result};
use chrono::NaiveDate;
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions, PgSslMode};
use sqlx::ConnectOptions;

use crate::config::DatabaseConfig;
use crate::domain;

pub static MIGRATOR: Migrator = sqlx::migrate!();

/// Rows per UPSERT statement.
const BATCH_SIZE: usize = 10_000;

pub fn connect_options(cfg: &DatabaseConfig) -> Result<PgConnectOptions> {
    let ssl_mode = PgSslMode::from_str(&cfg.sslmode)
        .with_context(|| format!("invalid sslmode {:?}", cfg.sslmode))?;
    Ok(PgConnectOptions::new()
        .host(&cfg.host)
        .port(cfg.port)
        .username(&cfg.user)
        .password(&cfg.password)
        .database(&cfg.dbname)
        .ssl_mode(ssl_mode))
}

/// Connects and applies pending migrations. Statement logging is off: batch inserts carry
/// thousands of values.
pub async fn connect(opts: PgConnectOptions) -> Result<PgPool> {
    let pool = PgPoolOptions::new()
        .max_connections(10)
        .connect_with(opts.disable_statement_logging())
        .await
        .context("connecting to database")?;
    MIGRATOR.run(&pool).await.context("running migrations")?;
    Ok(pool)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UpsertStats {
    pub inserted: u64,
    pub updated: u64,
}

/// Inserts or refreshes `domains`, all observed with registration interval `[min, max]`.
///
/// For an existing domain the stored interval is narrowed to the intersection with the new
/// one; if the two are disjoint (sources disagree) it widens to their union instead.
/// `domains` must not contain duplicates.
pub async fn upsert_domains(
    pool: &PgPool,
    domains: &[String],
    min: NaiveDate,
    max: NaiveDate,
) -> Result<UpsertStats> {
    const SQL: &str = r#"
        WITH upserted AS (
            INSERT INTO nrd_domains AS d (domain_name, tld, registered_min, registered_max, last_seen)
            SELECT u.domain_name, u.tld, $3::date, $4::date, now()
            FROM UNNEST($1::text[], $2::text[]) AS u(domain_name, tld)
            ON CONFLICT (domain_name) DO UPDATE SET
                registered_min = CASE
                    WHEN GREATEST(d.registered_min, EXCLUDED.registered_min)
                         <= LEAST(d.registered_max, EXCLUDED.registered_max)
                    THEN GREATEST(d.registered_min, EXCLUDED.registered_min)
                    ELSE LEAST(d.registered_min, EXCLUDED.registered_min)
                END,
                registered_max = CASE
                    WHEN GREATEST(d.registered_min, EXCLUDED.registered_min)
                         <= LEAST(d.registered_max, EXCLUDED.registered_max)
                    THEN LEAST(d.registered_max, EXCLUDED.registered_max)
                    ELSE GREATEST(d.registered_max, EXCLUDED.registered_max)
                END,
                tld = EXCLUDED.tld,
                last_seen = EXCLUDED.last_seen
            RETURNING (xmax = 0) AS inserted
        )
        SELECT count(*) FILTER (WHERE inserted), count(*) FROM upserted
    "#;

    let mut stats = UpsertStats::default();
    for chunk in domains.chunks(BATCH_SIZE) {
        let tlds: Vec<&str> = chunk.iter().map(|d| domain::tld(d)).collect();
        let (inserted, total): (i64, i64) = sqlx::query_as(SQL)
            .bind(chunk)
            .bind(&tlds)
            .bind(min)
            .bind(max)
            .fetch_one(pool)
            .await
            .with_context(|| format!("upserting {} domains", chunk.len()))?;
        stats.inserted += inserted as u64;
        stats.updated += (total - inserted) as u64;
    }
    Ok(stats)
}

/// Number of domains registered on or after `since`.
pub async fn count_since(pool: &PgPool, since: NaiveDate) -> Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM nrd_domains WHERE registered_min >= $1")
            .bind(since)
            .fetch_one(pool)
            .await?,
    )
}

/// Deletes domains registered before `cutoff` for certain, and run records older than it.
pub async fn cleanup(pool: &PgPool, cutoff: NaiveDate) -> Result<u64> {
    let deleted = sqlx::query("DELETE FROM nrd_domains WHERE registered_max < $1")
        .bind(cutoff)
        .execute(pool)
        .await?
        .rows_affected();
    sqlx::query("DELETE FROM source_runs WHERE run_date < $1")
        .bind(cutoff)
        .execute(pool)
        .await?;
    Ok(deleted)
}

pub async fn run_exists(pool: &PgPool, source: &str, run_date: NaiveDate) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM source_runs WHERE source = $1 AND run_date = $2)",
    )
    .bind(source)
    .bind(run_date)
    .fetch_one(pool)
    .await?)
}

pub async fn record_run(
    pool: &PgPool,
    source: &str,
    run_date: NaiveDate,
    domain_count: u64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO source_runs (source, run_date, domain_count) VALUES ($1, $2, $3)
         ON CONFLICT (source, run_date)
         DO UPDATE SET domain_count = EXCLUDED.domain_count, fetched_at = now()",
    )
    .bind(source)
    .bind(run_date)
    .bind(domain_count as i64)
    .execute(pool)
    .await?;
    Ok(())
}
