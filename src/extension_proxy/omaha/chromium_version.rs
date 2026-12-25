use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use serde_json::Value;
use tokio::sync::Mutex;
use url::Url;

use crate::{
    error::ServiceError,
    upstream::{checked_response, read_limited},
};

const VERSION_RESPONSE_LIMIT: usize = 1024 * 1024;
const REFRESH: Duration = Duration::from_secs(60 * 60);
const RETRY: Duration = Duration::from_secs(60);
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Default)]
pub(crate) struct ChromiumVersionCache {
    inner: Arc<Mutex<CacheData>>,
}

#[derive(Default)]
struct CacheData {
    versions: Vec<String>,
    next_refresh: Option<Instant>,
}

impl ChromiumVersionCache {
    pub(crate) async fn random_version(
        &self,
        client: &reqwest::Client,
        url: &Url,
    ) -> Result<String, ServiceError> {
        let (cached, due) = {
            let mut inner = self.inner.lock().await;
            let now = Instant::now();
            let cached = !inner.versions.is_empty();
            let due = inner.next_refresh.is_none_or(|at| at <= now);
            if cached && due {
                inner.next_refresh = Some(now + RETRY);
            }
            (cached, due)
        };

        if !cached {
            self.refresh(client, url).await;
        } else if due {
            let (cache, client, url) = (self.clone(), client.clone(), url.clone());
            tokio::spawn(async move { cache.refresh(&client, &url).await });
        }

        let inner = self.inner.lock().await;
        if inner.versions.is_empty() {
            return Err(crate::extension_proxy::bad_request(
                "could not get random chrome version",
            ));
        }
        Ok(inner.versions[fastrand::usize(..inner.versions.len())].clone())
    }

    async fn refresh(&self, client: &reqwest::Client, url: &Url) {
        let fetched = tokio::time::timeout(FETCH_TIMEOUT, fetch_versions(client, url)).await;
        if let Ok(Ok(versions)) = fetched
            && !versions.is_empty()
        {
            let mut inner = self.inner.lock().await;
            inner.next_refresh = Some(Instant::now() + REFRESH);
            inner.versions = versions;
        }
    }
}

async fn fetch_versions(client: &reqwest::Client, url: &Url) -> Result<Vec<String>, ServiceError> {
    let response =
        checked_response(client.get(url.clone()).send().await, "chromium_versions").await?;
    let text = read_limited(response, VERSION_RESPONSE_LIMIT, "chromium_versions").await?;
    let data: Value = serde_json::from_slice(&text).map_err(ServiceError::internal)?;
    let array = data
        .as_array()
        .ok_or_else(|| ServiceError::internal("invalid response"))?;
    let mut versions = Vec::with_capacity(array.len());
    for item in array {
        let version = item
            .get("version")
            .and_then(Value::as_str)
            .ok_or_else(|| ServiceError::internal("missing/invalid version in response"))?;
        if !is_valid_version(version) {
            return Err(ServiceError::internal(
                "missing/invalid version in response",
            ));
        }
        versions.push(version.to_string());
    }
    Ok(versions)
}

fn is_valid_version(version: &str) -> bool {
    let mut parts = version.split('.').peekable();
    if parts.peek().is_none() {
        return false;
    }
    parts.all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum::{Router, routing::get};
    use tokio::net::TcpListener;

    use super::*;

    async fn versions_server(body: &'static str, delay: Duration) -> Url {
        let route = Router::new().route(
            "/",
            get(move || async move {
                tokio::time::sleep(delay).await;
                body
            }),
        );
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, route).await.unwrap();
        });
        Url::parse(&url).unwrap()
    }

    fn stale_cache() -> ChromiumVersionCache {
        let cache = ChromiumVersionCache::default();
        cache.inner.try_lock().unwrap().versions = vec!["159.0.8154.112".to_string()];
        cache
    }

    #[tokio::test]
    async fn empty_release_list_keeps_known_versions() {
        let url = versions_server("[]", Duration::ZERO).await;
        let cache = stale_cache();
        let client = reqwest::Client::new();
        for _ in 0..2 {
            assert!(cache.random_version(&client, &url).await.is_ok());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    #[tokio::test]
    async fn slow_release_list_does_not_delay_requests() {
        let url = versions_server("[]", Duration::from_secs(5)).await;
        let cache = stale_cache();
        let client = reqwest::Client::new();
        let version = tokio::time::timeout(
            Duration::from_millis(500),
            cache.random_version(&client, &url),
        )
        .await;
        assert!(version.unwrap().is_ok());
    }
}
