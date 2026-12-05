# Whyte
gathering Newly Registered Domains

## Usage

```sh
cp config.example.yaml config.yaml   # fill in source urls and database
cargo build --release

whyte serve --port 8080              # API + fetch every 6h + daily cleanup
whyte download                       # yesterday's phase1 + today's snapshot lists
whyte download --date 2026-03-01 --days 7 [--force]
whyte cleanup                        # drop domains registered more than 366 days ago
whyte zones --tld org,xyz            # ICANN CZDS zone files -> zones/<tld>.zone.gz (omit --tld: all)
whyte zones --list                   # print approved TLDs
```

All commands take `--config <path>` (default `config.yaml`). Schema migrations run on start,
including conversion of a table created by the earlier Go version.

## Registration dates

Each domain stores an estimated registration interval `[registered_min, registered_max]`:

| Source | Interval |
|---|---|
| phase1 (whoisds, daily file for day D) | exactly D |
| phase2 `nrd-1w` / `nrd-1m` | last 7 / 30 days |
| phase3 (whoisfreaks latest) | last 3 days |
| phase4 hagezi `nrdA-B` | A..B days before the list's `Last modified` date |

Seeing a domain in several sources narrows its interval. Each source file is fetched at most
once per run date (`--force` overrides).

## API

- `GET /api/nrd/{period}`: domains whose earliest possible registration date is within the
  period, newest first, one per line. `period`: `01d`, `07d`, `01m`..`11m`, `01y`.
- `GET /api/stats/{period}`: `{"period", "start_date", "end_date", "count"}`.
- `GET /health`

Only domains known to fall inside the period are returned, so a domain from a 30-day list
appears in `01m` but not in `07d` unless another source narrows its date.
