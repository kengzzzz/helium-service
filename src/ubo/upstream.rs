use axum::http::StatusCode;
use futures_util::{StreamExt, stream::FuturesUnordered};

use crate::{
    error::ServiceError,
    upstream::{checked_response, read_limited},
};

const FILTER_LIST_LIMIT: usize = 64 * 1024 * 1024;
const PATCH_LIMIT: usize = 8 * 1024 * 1024;

/// A patch that is not published yet is normal: one source answers 404, the other one
/// 200 with an HTML page. Older patches exist only on some of the sources.
pub(super) async fn fetch_patch(
    client: &reqwest::Client,
    urls: &[String],
) -> Result<String, ServiceError> {
    let mut failure = None;
    for url in urls {
        match fetch_patch_from(client, url).await {
            Ok(Some(patch)) => return Ok(patch),
            Ok(None) => {}
            Err(err) => failure = Some(err),
        }
    }
    Err(failure.unwrap_or_else(|| ServiceError::with_status(StatusCode::NOT_FOUND, "Not Found")))
}

async fn fetch_patch_from(
    client: &reqwest::Client,
    url: &str,
) -> Result<Option<String>, ServiceError> {
    let response = client.get(url).send().await;
    if response
        .as_ref()
        .is_ok_and(|response| response.status() == StatusCode::NOT_FOUND)
    {
        return Ok(None);
    }
    let response = checked_response(response, "ubo_patch").await?;
    let body = read_limited(response, PATCH_LIMIT, "ubo_patch").await?;
    if !body.starts_with(b"diff ") {
        return Ok(None);
    }
    String::from_utf8(body.to_vec())
        .map(Some)
        .map_err(|_| ServiceError::bad_gateway("ubo_patch", "invalid_text"))
}

pub(super) async fn shotgun_fetch(
    client: &reqwest::Client,
    urls: &[String],
) -> Result<String, ServiceError> {
    let mut requests = urls
        .iter()
        .cloned()
        .map(|url| {
            let client = client.clone();
            async move {
                let response = checked_response(client.get(url).send().await, "ubo_filter").await?;
                let body = read_limited(response, FILTER_LIST_LIMIT, "ubo_filter").await?;
                String::from_utf8(body.to_vec())
                    .map_err(|_| ServiceError::bad_gateway("ubo_filter", "invalid_text"))
            }
        })
        .collect::<FuturesUnordered<_>>();

    let mut last_error = None;
    while let Some(result) = requests.next().await {
        match result {
            Ok(text) => return Ok(text),
            Err(err) => last_error = Some(err),
        }
    }

    Err(last_error.unwrap_or_else(|| ServiceError::internal("no source urls")))
}
