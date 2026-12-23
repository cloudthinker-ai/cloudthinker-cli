use std::future::Future;
use std::time::Duration;

use chrono::Utc;
use cloudthinker_api::Error as ApiError;

use crate::error::{CtError, CtResult, to_ct_error};

const BASE_DELAY: Duration = Duration::from_millis(500);
pub(crate) const MAX_RETRY_DELAY: Duration = Duration::from_secs(4);

pub(crate) fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let value = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let at = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    Some(
        (at.with_timezone(&Utc) - Utc::now())
            .to_std()
            .unwrap_or(Duration::ZERO),
    )
}

pub(crate) fn backoff(attempt: u32, retry_after: Option<Duration>) -> Duration {
    retry_after
        .unwrap_or_else(|| BASE_DELAY.saturating_mul(1 << attempt.min(4)))
        .min(MAX_RETRY_DELAY)
}

pub(crate) async fn classify(error: ApiError<()>) -> (CtError, Option<Duration>) {
    let retry_after = match &error {
        ApiError::UnexpectedResponse(response) => retry_after(response.headers()),
        ApiError::ErrorResponse(response) => retry_after(response.headers()),
        _ => None,
    };
    (to_ct_error(error).await, retry_after)
}

#[expect(
    clippy::result_large_err,
    reason = "Passes the generated client's response error through unchanged"
)]
pub(crate) async fn once_after_429<T, F, Fut>(mut call: F) -> Result<T, ApiError<()>>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, ApiError<()>>>,
{
    match call().await {
        Err(error) => match crate::error::short_rate_limit_wait(&error) {
            Some(wait) => {
                tokio::time::sleep(wait).await;
                call().await
            }
            None => Err(error),
        },
        ok => ok,
    }
}

pub(crate) async fn with_retries<T, F, Fut>(attempts: u32, mut call: F) -> CtResult<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, ApiError<()>>>,
{
    let mut attempt = 0;
    loop {
        let error = match call().await {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        let (error, retry_after) = classify(error).await;
        attempt += 1;
        if !error.is_retryable() || attempt >= attempts {
            return Err(error);
        }
        tokio::time::sleep(backoff(attempt, retry_after)).await;
    }
}
