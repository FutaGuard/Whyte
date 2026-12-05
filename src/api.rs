use std::pin::Pin;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::get;
use axum::Router;
use bytes::{Bytes, BytesMut};
use chrono::{Days, Months, NaiveDate, Utc};
use futures::{Stream, TryStreamExt};
use serde_json::json;
use sqlx::PgPool;
use tracing::error;

/// Response body chunks are flushed at roughly this size.
const CHUNK_SIZE: usize = 64 * 1024;

#[derive(Clone)]
struct AppState {
    pool: PgPool,
    token: Option<Arc<str>>,
}

/// `/health` is open; `/api/*` requires the bearer token when one is configured.
pub fn router(pool: PgPool, token: Option<&str>) -> Router {
    let state = AppState {
        pool,
        token: token.map(Arc::from),
    };
    let api = Router::new()
        .route("/api/nrd/{period}", get(get_nrd))
        .route("/api/stats/{period}", get(get_stats))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_token));
    Router::new()
        .route("/health", get(health))
        .merge(api)
        .with_state(state)
}

/// First registration date included in `period`: `01d`, `07d`, `01m`..`11m`, `01y`.
pub fn period_start(period: &str, today: NaiveDate) -> Option<NaiveDate> {
    if period.len() != 3 || !period.is_ascii() {
        return None;
    }
    let (n, unit) = period.split_at(2);
    let n: u32 = n.parse().ok()?;
    match (unit, n) {
        ("d", 1 | 7) => today.checked_sub_days(Days::new(n.into())),
        ("m", 1..=11) => today.checked_sub_months(Months::new(n)),
        ("y", 1) => today.checked_sub_months(Months::new(12)),
        _ => None,
    }
}

async fn require_token(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if let Some(expected) = &state.token {
        let presented = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        if !presented.is_some_and(|p| constant_time_eq(p.as_bytes(), expected.as_bytes())) {
            return (StatusCode::UNAUTHORIZED, "missing or invalid bearer token\n").into_response();
        }
    }
    next.run(req).await
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, self.1).into_response()
    }
}

fn parse_period(period: &str) -> Result<(NaiveDate, NaiveDate), ApiError> {
    let today = Utc::now().date_naive();
    period_start(period, today).map(|start| (start, today)).ok_or_else(|| {
        ApiError(
            StatusCode::BAD_REQUEST,
            format!("unsupported period {period:?}; use 01d, 07d, 01m..11m or 01y\n"),
        )
    })
}

/// Streams domains registered within the period (by earliest possible registration date),
/// newest first, one per line.
async fn get_nrd(
    State(state): State<AppState>,
    Path(period): Path<String>,
) -> Result<Response, ApiError> {
    let (since, today) = parse_period(&period)?;
    let pool = state.pool;
    let stream: Pin<Box<dyn Stream<Item = Result<Bytes, sqlx::Error>> + Send>> =
        Box::pin(async_stream::try_stream! {
            let mut rows = sqlx::query_scalar::<_, String>(
                "SELECT domain_name FROM nrd_domains WHERE registered_min >= $1
                 ORDER BY registered_min DESC, domain_name",
            )
            .bind(since)
            .fetch(&pool);
            let mut buf = BytesMut::with_capacity(CHUNK_SIZE);
            while let Some(domain) = rows.try_next().await? {
                buf.extend_from_slice(domain.as_bytes());
                buf.extend_from_slice(b"\n");
                if buf.len() >= CHUNK_SIZE {
                    yield buf.split().freeze();
                }
            }
            if !buf.is_empty() {
                yield buf.freeze();
            }
        });
    let stream = stream.inspect_err(|err| error!("streaming domains failed: {err}"));

    let disposition = format!(
        "attachment; filename=\"nrd-{period}-{}.txt\"",
        today.format("%Y%m%d")
    );
    let mut resp = Body::from_stream(stream).into_response();
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    // `period` passed validation, so the header value is plain ASCII.
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&disposition).expect("ascii header"),
    );
    Ok(resp)
}

async fn get_stats(
    State(state): State<AppState>,
    Path(period): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let (since, today) = parse_period(&period)?;
    let count = crate::db::count_since(&state.pool, since).await.map_err(|err| {
        error!("counting domains failed: {err:#}");
        ApiError(StatusCode::INTERNAL_SERVER_ERROR, "database error\n".to_owned())
    })?;
    Ok(Json(json!({
        "period": period,
        "start_date": since.to_string(),
        "end_date": today.to_string(),
        "count": count,
    })))
}

async fn health() -> Json<serde_json::Value> {
    Json(json!({ "status": "ok" }))
}

#[cfg(test)]
mod tests {
    use axum::http::Request;
    use sqlx::postgres::PgPoolOptions;
    use tower::ServiceExt;

    use super::*;

    fn date(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    #[test]
    fn periods() {
        let today = date("2026-03-31");
        assert_eq!(period_start("01d", today), Some(date("2026-03-30")));
        assert_eq!(period_start("07d", today), Some(date("2026-03-24")));
        // Month arithmetic clamps to the last day of the shorter month.
        assert_eq!(period_start("01m", today), Some(date("2026-02-28")));
        assert_eq!(period_start("11m", today), Some(date("2025-04-30")));
        assert_eq!(period_start("01y", today), Some(date("2025-03-31")));
        for bad in ["", "1d", "02d", "12m", "00m", "02y", "07x", "0é", "001d"] {
            assert_eq!(period_start(bad, today), None, "{bad:?}");
        }
    }

    /// Lazily connecting pool: requests rejected before touching the database never connect.
    fn app(token: Option<&str>) -> Router {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap();
        router(pool, token)
    }

    async fn status(app: Router, uri: &str, auth: Option<&str>) -> StatusCode {
        let mut req = Request::get(uri);
        if let Some(auth) = auth {
            req = req.header(header::AUTHORIZATION, auth);
        }
        app.oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn token_guards_api_but_not_health() {
        assert_eq!(status(app(Some("s3cret")), "/health", None).await, StatusCode::OK);
        assert_eq!(
            status(app(Some("s3cret")), "/api/stats/07d", None).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status(app(Some("s3cret")), "/api/nrd/07d", Some("Bearer wrong")).await,
            StatusCode::UNAUTHORIZED
        );
        // Correct token passes auth and reaches period validation.
        assert_eq!(
            status(app(Some("s3cret")), "/api/nrd/99x", Some("Bearer s3cret")).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(status(app(None), "/api/nrd/99x", None).await, StatusCode::BAD_REQUEST);
    }
}
