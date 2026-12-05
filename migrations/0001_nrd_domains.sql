-- Domains with an estimated registration-date interval [registered_min, registered_max].
-- Period queries and retention use these dates, not when a domain was last seen.
DO $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM information_schema.columns
        WHERE table_schema = current_schema()
          AND table_name = 'nrd_domains'
          AND column_name = 'updated_at'
    ) THEN
        -- Table created by the Go/GORM version: updated_at was "last seen", so the real
        -- registration date is unknown. Every Go source covered at most the 35 days before
        -- it was fetched, which bounds the interval.
        ALTER TABLE nrd_domains RENAME COLUMN updated_at TO last_seen;
        ALTER TABLE nrd_domains
            ADD COLUMN registered_min DATE,
            ADD COLUMN registered_max DATE;
        UPDATE nrd_domains
        SET registered_min = (last_seen AT TIME ZONE 'UTC')::date - 35,
            registered_max = (last_seen AT TIME ZONE 'UTC')::date;
        ALTER TABLE nrd_domains
            ALTER COLUMN registered_min SET NOT NULL,
            ALTER COLUMN registered_max SET NOT NULL;
        DROP INDEX IF EXISTS idx_updated_at;
    ELSE
        CREATE TABLE nrd_domains (
            id             BIGSERIAL PRIMARY KEY,
            domain_name    TEXT        NOT NULL UNIQUE,
            tld            TEXT        NOT NULL,
            registered_min DATE        NOT NULL,
            registered_max DATE        NOT NULL,
            last_seen      TIMESTAMPTZ NOT NULL
        );
    END IF;
END
$$;

CREATE INDEX idx_nrd_domains_registered_min ON nrd_domains (registered_min);
CREATE INDEX idx_nrd_domains_registered_max ON nrd_domains (registered_max);

-- One row per completed source fetch; prevents re-downloading the same file.
CREATE TABLE source_runs (
    source       TEXT        NOT NULL,
    run_date     DATE        NOT NULL,
    domain_count BIGINT      NOT NULL,
    fetched_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (source, run_date)
);
