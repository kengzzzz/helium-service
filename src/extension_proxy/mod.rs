use std::sync::Arc;

use axum::{
    Router,
    routing::{any, get, post},
};
use reqwest::Client;

use crate::error::ServiceError;

mod components;
mod config;
mod handlers;
mod headers;
mod omaha;
mod proxy;
mod signing;

pub use config::ExtensionProxyConfig;

#[derive(Clone)]
pub struct ExtensionProxyService {
    client: Client,
    download_client: Client,
    crx_client: Client,
    config: Arc<ExtensionProxyConfig>,
    omaha: omaha::OmahaState,
}

impl ExtensionProxyService {
    pub fn new(config: Arc<ExtensionProxyConfig>) -> Self {
        Self {
            client: crate::upstream::metadata_client()
                .expect("metadata HTTP client configuration must be valid"),
            download_client: crate::upstream::download_client()
                .expect("download HTTP client configuration must be valid"),
            crx_client: crate::upstream::public_client(crate::upstream::DOWNLOAD_READ_TIMEOUT)
                .expect("CRX HTTP client configuration must be valid"),
            config,
            omaha: omaha::OmahaState::default(),
        }
    }

    async fn wrap_url(&self, url: &str) -> Result<String, ServiceError> {
        proxy::wrap(self, url)
    }

    async fn unwrap_url(&self, url: &str) -> Result<String, ServiceError> {
        proxy::unwrap(self, url)
    }
}

pub fn app(service: ExtensionProxyService) -> Router {
    Router::new()
        .route("/proxy", any(handlers::handle))
        .route("/cws_snippet", any(handlers::handle))
        .route("/", any(handlers::handle))
        .with_state(service)
}

pub fn chrome_components_app(service: ExtensionProxyService) -> Router {
    Router::new()
        .route("/com", post(components::check))
        .route("/com/files/{*name}", get(components::file))
        .with_state(service)
}

fn status_error(status: axum::http::StatusCode, text: impl Into<String>) -> ServiceError {
    let text = text.into();
    ServiceError::with_status(status, format!("error {}: {text}", status.as_u16()))
}

fn bad_request(text: impl Into<String>) -> ServiceError {
    status_error(axum::http::StatusCode::BAD_REQUEST, text)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn is_valid_app_id(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|byte| matches!(byte, b'a'..=b'p'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_id_validation_matches_chrome_extension_shape() {
        assert!(is_valid_app_id("abcdefghijklmnopabcdefghijklmnop"));
        assert!(!is_valid_app_id("abcdefghijklmnopabcdefghijklmnox"));
        assert!(!is_valid_app_id("short"));
    }
}
