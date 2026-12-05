use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::{Days, NaiveDate, Utc};
use clap::{Parser, Subcommand};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use whyte::processor::{Processor, Summary};
use whyte::{api, config, czds, db};

/// Scheduler tick; completed sources are skipped, so ticks only retry what is missing.
const FETCH_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const CLEANUP_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Parser)]
#[command(version, about = "Gathering Newly Registered Domains")]
struct Cli {
    /// Path to the YAML config file.
    #[arg(long, global = true, default_value = "config.yaml")]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the HTTP API and fetch/clean up on a schedule.
    Serve {
        #[arg(long, default_value_t = 8080)]
        port: u16,
    },
    /// Fetch phase1 for a date range plus today's snapshot sources, then exit.
    Download {
        /// First registration date (YYYY-MM-DD) for phase1; defaults to yesterday (UTC).
        #[arg(long)]
        date: Option<NaiveDate>,
        /// Number of phase1 days to fetch starting at --date.
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
        days: u32,
        /// Re-fetch sources already recorded as done.
        #[arg(long)]
        force: bool,
    },
    /// Delete domains registered more than a year ago.
    Cleanup,
    /// Download ICANN CZDS zone files available to the account.
    Zones {
        #[arg(long, default_value = "zones")]
        output: PathBuf,
        #[arg(long, default_value_t = 5)]
        parallel: usize,
        /// Only these TLDs, comma-separated (e.g. `--tld org,xyz`); default: all approved.
        #[arg(long, value_delimiter = ',')]
        tld: Vec<String>,
        /// Print the approved TLDs and exit without downloading.
        #[arg(long)]
        list: bool,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();
    match run(Cli::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!("{err:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<()> {
    let cfg = config::load(&cli.config)?;
    let today = Utc::now().date_naive();

    if let Command::Zones { output, parallel, tld, list } = &cli.command {
        let client = czds::Client::login(&cfg.icann).await?;
        let zones = client.zones().await?;
        if *list {
            for zone in &zones {
                println!("{}", zone.tld);
            }
            return Ok(());
        }
        let zones = if tld.is_empty() { zones } else { czds::select(zones, tld)? };
        let summary = client.download(zones, output, *parallel).await?;
        if summary.failed > 0 {
            bail!("{} of {} zone downloads failed", summary.failed, summary.total);
        }
        return Ok(());
    }

    let pool = db::connect(db::connect_options(&cfg.database)?).await?;
    let processor = Processor::new(pool.clone(), Arc::new(cfg.nrdlist))?;

    match cli.command {
        Command::Serve { port } => {
            serve(pool, processor, cfg.api.token(), port).await
        }
        Command::Download { date, days, force } => {
            let yesterday = today - Days::new(1);
            let start = date.unwrap_or(yesterday);
            let end = (start + Days::new(u64::from(days) - 1)).min(yesterday);
            if start > end {
                bail!("--date must be before today; phase1 files exist only for past days");
            }
            info!(%start, %end, "downloading");
            check(processor.backfill(start, end, today, force).await)
        }
        Command::Cleanup => processor.cleanup(today).await.map(drop),
        Command::Zones { .. } => unreachable!("handled above"),
    }
}

fn check(summary: Summary) -> Result<()> {
    info!(
        ingested = summary.ingested,
        skipped = summary.skipped,
        failed = summary.failed,
        "run finished"
    );
    if summary.failed > 0 {
        bail!("{} source(s) failed", summary.failed);
    }
    Ok(())
}

async fn serve(
    pool: sqlx::PgPool,
    processor: Processor,
    token: Option<&str>,
    port: u16,
) -> Result<()> {
    if token.is_none() {
        warn!("api.token not set; /api is unauthenticated");
    }
    let shutdown = CancellationToken::new();
    tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            shutdown_signal().await;
            info!("shutting down");
            shutdown.cancel();
        }
    });

    let scheduler = tokio::spawn(schedule(processor, shutdown.clone()));

    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port))
        .await
        .with_context(|| format!("binding port {port}"))?;
    info!(port, "API server listening");
    let served = axum::serve(listener, api::router(pool, token))
        .with_graceful_shutdown(shutdown.clone().cancelled_owned())
        .await
        .context("API server");
    shutdown.cancel();
    scheduler.await.context("scheduler task panicked")?;
    served
}

/// Fetches immediately and every [`FETCH_INTERVAL`]; cleans up every [`CLEANUP_INTERVAL`].
/// Cancellation interrupts an in-flight run; an unfinished source is not recorded as done
/// and is retried on the next start.
async fn schedule(processor: Processor, shutdown: CancellationToken) {
    let mut tick = tokio::time::interval(FETCH_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_cleanup: Option<Instant> = None;
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        let work = async {
            let today = Utc::now().date_naive();
            let summary = processor.scheduled(today).await;
            if let Err(err) = check(summary) {
                warn!("scheduled fetch: {err:#}");
            }
            if last_cleanup.is_none_or(|t| t.elapsed() >= CLEANUP_INTERVAL) {
                match processor.cleanup(today).await {
                    Ok(_) => last_cleanup = Some(Instant::now()),
                    Err(err) => warn!("cleanup failed: {err:#}"),
                }
            }
        };
        tokio::select! {
            _ = shutdown.cancelled() => return,
            () = work => {}
        }
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}
