//! Database tests. Run against a disposable server:
//! `WHYTE_TEST_DATABASE_URL=postgres://postgres:pw@localhost:5432/postgres cargo test --test db`
//! Each test creates and drops its own database. Skipped when the variable is unset.

use std::str::FromStr;
use std::sync::atomic::{AtomicU32, Ordering};

use chrono::NaiveDate;
use sqlx::postgres::{PgConnectOptions, PgPool};
use sqlx::{Connection, Executor, PgConnection};
use whyte::db::{self, UpsertStats};

struct TestDb {
    admin: PgConnectOptions,
    name: String,
    opts: PgConnectOptions,
}

impl TestDb {
    async fn create() -> Option<Self> {
        let url = std::env::var("WHYTE_TEST_DATABASE_URL").ok()?;
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "whyte_test_{}_{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let admin = PgConnectOptions::from_str(&url).unwrap();
        let mut conn = PgConnection::connect_with(&admin).await.unwrap();
        conn.execute(format!("CREATE DATABASE {name}").as_str()).await.unwrap();
        let opts = admin.clone().database(&name);
        Some(Self { admin, name, opts })
    }

    async fn drop(self, pool: PgPool) {
        pool.close().await;
        let mut conn = PgConnection::connect_with(&self.admin).await.unwrap();
        conn.execute(format!("DROP DATABASE {} WITH (FORCE)", self.name).as_str())
            .await
            .unwrap();
    }
}

fn date(s: &str) -> NaiveDate {
    s.parse().unwrap()
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

async fn interval(pool: &PgPool, domain: &str) -> (NaiveDate, NaiveDate) {
    sqlx::query_as("SELECT registered_min, registered_max FROM nrd_domains WHERE domain_name = $1")
        .bind(domain)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn upsert_counts_and_narrows_intervals() {
    let Some(tdb) = TestDb::create().await else { return };
    let pool = db::connect(tdb.opts.clone()).await.unwrap();

    // hagezi nrd7 fetched 2026-12-05.
    let stats = db::upsert_domains(
        &pool,
        &strings(&["a.com", "b.com"]),
        date("2026-11-28"),
        date("2026-12-04"),
    )
    .await
    .unwrap();
    assert_eq!(stats, UpsertStats { inserted: 2, updated: 0 });

    // whoisds day file: a.com was registered exactly on 12-02; c.com is new.
    let stats = db::upsert_domains(
        &pool,
        &strings(&["a.com", "c.com"]),
        date("2026-12-02"),
        date("2026-12-02"),
    )
    .await
    .unwrap();
    assert_eq!(stats, UpsertStats { inserted: 1, updated: 1 });
    assert_eq!(interval(&pool, "a.com").await, (date("2026-12-02"), date("2026-12-02")));

    // A wider later observation does not loosen a narrowed interval.
    db::upsert_domains(&pool, &strings(&["a.com"]), date("2026-11-05"), date("2026-12-05"))
        .await
        .unwrap();
    assert_eq!(interval(&pool, "a.com").await, (date("2026-12-02"), date("2026-12-02")));

    // Disjoint observations widen to the union instead of producing min > max.
    db::upsert_domains(&pool, &strings(&["b.com"]), date("2026-10-01"), date("2026-10-07"))
        .await
        .unwrap();
    assert_eq!(interval(&pool, "b.com").await, (date("2026-10-01"), date("2026-12-04")));

    // Batches larger than one statement.
    let many: Vec<String> = (0..25_000).map(|i| format!("d{i}.net")).collect();
    let stats = db::upsert_domains(&pool, &many, date("2026-12-01"), date("2026-12-01"))
        .await
        .unwrap();
    assert_eq!(stats, UpsertStats { inserted: 25_000, updated: 0 });

    // Period count uses the earliest possible registration date.
    assert_eq!(db::count_since(&pool, date("2026-12-02")).await.unwrap(), 2); // a.com, c.com
    assert_eq!(db::count_since(&pool, date("2026-12-01")).await.unwrap(), 25_002);

    // Retention removes only domains certainly registered before the cutoff.
    assert_eq!(db::cleanup(&pool, date("2026-12-02")).await.unwrap(), 25_000);
    assert_eq!(db::count_since(&pool, date("2000-01-01")).await.unwrap(), 3);

    tdb.drop(pool).await;
}

#[tokio::test]
async fn source_runs_are_recorded_per_date() {
    let Some(tdb) = TestDb::create().await else { return };
    let pool = db::connect(tdb.opts.clone()).await.unwrap();

    assert!(!db::run_exists(&pool, "phase1", date("2026-12-04")).await.unwrap());
    db::record_run(&pool, "phase1", date("2026-12-04"), 10).await.unwrap();
    db::record_run(&pool, "phase1", date("2026-12-04"), 12).await.unwrap();
    assert!(db::run_exists(&pool, "phase1", date("2026-12-04")).await.unwrap());
    assert!(!db::run_exists(&pool, "phase1", date("2026-12-03")).await.unwrap());

    tdb.drop(pool).await;
}

#[tokio::test]
async fn migrates_go_gorm_table() {
    let Some(tdb) = TestDb::create().await else { return };
    let mut conn = PgConnection::connect_with(&tdb.opts).await.unwrap();
    // Schema as created by GORM AutoMigrate in the Go version.
    conn.execute(
        r#"
        CREATE TABLE nrd_domains (
            id bigserial PRIMARY KEY,
            domain_name varchar(255) NOT NULL,
            tld varchar(63) NOT NULL,
            updated_at timestamptz NOT NULL
        );
        CREATE UNIQUE INDEX idx_nrd_domains_domain_name ON nrd_domains (domain_name);
        CREATE INDEX idx_tld ON nrd_domains (tld);
        CREATE INDEX idx_updated_at ON nrd_domains (updated_at);
        INSERT INTO nrd_domains (domain_name, tld, updated_at)
        VALUES ('old.com', 'com', '2026-03-27 10:00:00+00');
        "#,
    )
    .await
    .unwrap();
    conn.close().await.unwrap();

    let pool = db::connect(tdb.opts.clone()).await.unwrap();
    assert_eq!(interval(&pool, "old.com").await, (date("2026-02-20"), date("2026-03-27")));

    let stats = db::upsert_domains(
        &pool,
        &strings(&["old.com", "new.com"]),
        date("2026-03-25"),
        date("2026-03-25"),
    )
    .await
    .unwrap();
    assert_eq!(stats, UpsertStats { inserted: 1, updated: 1 });
    assert_eq!(interval(&pool, "old.com").await, (date("2026-03-25"), date("2026-03-25")));

    tdb.drop(pool).await;
}
