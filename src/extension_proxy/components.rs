use axum::{
    body::Body,
    extract::State,
    http::{
        HeaderMap, Request, StatusCode,
        header::{CACHE_CONTROL, CONTENT_TYPE},
    },
    response::Response,
};

use crate::error::ServiceError;
use crate::upstream::read_limited;

use super::{ExtensionProxyConfig, ExtensionProxyService, handlers, headers, status_error};

const CHECK_RESPONSE_LIMIT: usize = 4 * 1024 * 1024;
const CHECK_RESPONSE_HEADERS: &[&str] = &["content-type", "x-retry-after"];
const FILES_PATH: &str = "/com/files/";

pub(crate) async fn check(
    State(service): State<ExtensionProxyService>,
    request: Request<Body>,
) -> Result<Response, ServiceError> {
    let content_type = request.headers().get(CONTENT_TYPE).cloned();
    let body = handlers::read_body(request.into_body()).await?;

    let mut upstream = service
        .client
        .post(service.config.components_url.clone())
        .body(body);
    if let Some(content_type) = content_type {
        upstream = upstream.header(CONTENT_TYPE, content_type);
    }
    let response = upstream
        .send()
        .await
        .map_err(|err| ServiceError::upstream("components", &err))?;
    if response.status().is_server_error() {
        return Err(ServiceError::bad_gateway("components", "status"));
    }

    let status = response.status();
    let mut kept_headers = HeaderMap::new();
    for name in CHECK_RESPONSE_HEADERS {
        if let Some(value) = response.headers().get(*name) {
            kept_headers.insert(*name, value.clone());
        }
    }
    let body = read_limited(response, CHECK_RESPONSE_LIMIT, "components").await?;
    let body = match files_rewrite(&service.config) {
        Some((upstream_files, public_files)) => {
            let text = std::str::from_utf8(&body)
                .map_err(|_| ServiceError::bad_gateway("components", "invalid_text"))?;
            Body::from(text.replace(&upstream_files, &public_files))
        }
        None => Body::from(body),
    };

    let mut response = Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = kept_headers;
    Ok(response)
}

pub(crate) async fn file(
    State(service): State<ExtensionProxyService>,
    request: Request<Body>,
) -> Result<Response, ServiceError> {
    let name = request
        .uri()
        .path()
        .strip_prefix(FILES_PATH)
        .filter(|name| is_component_file(name))
        .ok_or_else(|| status_error(StatusCode::NOT_FOUND, "Not Found"))?;
    let url = service
        .config
        .components_url
        .join("files/")
        .and_then(|files| files.join(name))
        .map_err(ServiceError::internal)?;

    let builder = service
        .download_client
        .request(request.method().clone(), url);
    let response = headers::copy_allowed_request_headers(builder, request.headers())
        .send()
        .await
        .map_err(|err| ServiceError::upstream("component_download", &err))?;
    if response.status().is_server_error() {
        return Err(ServiceError::bad_gateway("component_download", "status"));
    }
    let cache_control = response.headers().get(CACHE_CONTROL).cloned();
    let mut response = handlers::proxy_response(response).await?;
    if let Some(cache_control) = cache_control {
        response.headers_mut().insert(CACHE_CONTROL, cache_control);
    }
    Ok(response)
}

fn files_rewrite(config: &ExtensionProxyConfig) -> Option<(String, String)> {
    let public_files = config.proxy_base_url.as_ref()?.join(FILES_PATH).ok()?;
    let upstream_files = config.components_url.join("files/").ok()?;
    Some((upstream_files.into(), public_files.into()))
}

fn is_component_file(name: &str) -> bool {
    let Some(stem) = name
        .strip_suffix(".crx3")
        .or_else(|| name.strip_suffix(".puff"))
    else {
        return false;
    };
    stem.split('/').all(|segment| {
        !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use axum::{
        Router,
        body::{Body, Bytes},
        http::{HeaderMap, Method, Request, StatusCode, header::RANGE},
        routing::{get, post},
    };
    use http_body_util::BodyExt;
    use tokio::net::TcpListener;
    use tower::ServiceExt;
    use url::Url;

    use super::*;
    use crate::extension_proxy::chrome_components_app;

    const APPID: &str = "djdljekfdkmgooegnajndfmbnjnalnlj";
    const SHA: &str = "6d942688869496639bba36a17d2b0a3be3a7b0c13b14a8c0aca42de16c6f4663";

    #[derive(Default)]
    struct Upstream {
        checks: Mutex<Vec<(Option<String>, Bytes)>>,
        file_requests: AtomicUsize,
    }

    async fn upstream() -> (Url, Arc<Upstream>) {
        let state = Arc::new(Upstream::default());
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        let check_state = Arc::clone(&state);
        let check_base = base.clone();
        let file_state = Arc::clone(&state);
        let route = Router::new()
            .route(
                "/",
                post(move |headers: HeaderMap, body: Bytes| {
                    let state = Arc::clone(&check_state);
                    let base = check_base.clone();
                    async move {
                        let content_type = headers
                            .get("content-type")
                            .map(|value| value.to_str().unwrap().to_string());
                        state.checks.lock().unwrap().push((content_type, body));
                        (
                            [
                                ("content-type", "application/json"),
                                ("x-retry-after", "60"),
                            ],
                            format!(
                                r#")]}}'
{{"response":{{"apps":[{{"urls":[{{"url":"{base}files/{APPID}/{SHA}.crx3"}}]}}]}}}}"#
                            ),
                        )
                    }
                }),
            )
            .route(
                "/files/{*name}",
                get(move |headers: HeaderMap| {
                    let state = Arc::clone(&file_state);
                    async move {
                        state.file_requests.fetch_add(1, Ordering::Relaxed);
                        let range = headers
                            .get(RANGE)
                            .map(|value| value.to_str().unwrap().to_string())
                            .unwrap_or_default();
                        (
                            StatusCode::PARTIAL_CONTENT,
                            [
                                ("cache-control", "public, max-age=31536000, immutable"),
                                ("content-encoding", "gzip"),
                            ],
                            range,
                        )
                    }
                }),
            );
        tokio::spawn(async move {
            axum::serve(listener, route).await.unwrap();
        });
        (Url::parse(&base).unwrap(), state)
    }

    fn app(components_url: Url, proxy_base_url: Option<&str>) -> Router {
        chrome_components_app(ExtensionProxyService::new(Arc::new(ExtensionProxyConfig {
            proxy_base_url: proxy_base_url.map(|url| Url::parse(url).unwrap()),
            hmac_secret: None,
            update_url: components_url.clone(),
            versions_url: components_url.clone(),
            components_url,
        })))
    }

    fn check_request() -> Request<Body> {
        Request::builder()
            .method(Method::POST)
            .uri("/com")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"request":{"protocol":"4.0"}}"#))
            .unwrap()
    }

    #[tokio::test]
    async fn check_forwards_body_and_rewrites_download_urls() {
        let (components_url, upstream) = upstream().await;
        let response = app(
            components_url.clone(),
            Some("https://helium.example.com/ext/"),
        )
        .oneshot(check_request())
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "application/json");
        assert_eq!(response.headers()["x-retry-after"], "60");
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body = std::str::from_utf8(&body).unwrap();
        assert!(body.contains(&format!(
            "https://helium.example.com/com/files/{APPID}/{SHA}.crx3"
        )));
        assert!(!body.contains(components_url.as_str()));

        let checks = upstream.checks.lock().unwrap();
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].0.as_deref(), Some("application/json"));
        assert_eq!(&checks[0].1[..], br#"{"request":{"protocol":"4.0"}}"#);
    }

    #[tokio::test]
    async fn check_keeps_upstream_urls_without_proxy_base_url() {
        let (components_url, _upstream) = upstream().await;
        let response = app(components_url.clone(), None)
            .oneshot(check_request())
            .await
            .unwrap();

        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body = std::str::from_utf8(&body).unwrap();
        assert!(body.contains(&format!("{components_url}files/{APPID}/{SHA}.crx3")));
    }

    #[tokio::test]
    async fn file_forwards_range_requests_and_keeps_caching_and_encoding() {
        let (components_url, upstream) = upstream().await;
        let response = app(components_url, None)
            .oneshot(
                Request::builder()
                    .uri(format!("/com/files/{APPID}/{SHA}.crx3"))
                    .header(RANGE, "bytes=0-15")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response.headers()["cache-control"],
            "public, max-age=31536000, immutable"
        );
        assert_eq!(response.headers()["content-encoding"], "gzip");
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"bytes=0-15");
        assert_eq!(upstream.file_requests.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn file_rejects_other_names_without_contacting_upstream() {
        let (components_url, upstream) = upstream().await;
        let app = app(components_url, None);
        for path in [
            format!("/com/files/{APPID}/state.json"),
            format!("/com/files/{APPID}/../{SHA}.crx3"),
            format!("/com/files/{APPID}/%2e%2e/{SHA}.crx3"),
        ] {
            let response = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
        assert_eq!(upstream.file_requests.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn component_file_names_match_upstream_builds_and_patches() {
        assert!(is_component_file(&format!("{APPID}/{SHA}.crx3")));
        assert!(is_component_file(&format!("{APPID}/{SHA}/{SHA}.puff")));
        assert!(!is_component_file(&format!("{APPID}/{SHA}.json")));
        assert!(!is_component_file(&format!("{APPID}//{SHA}.crx3")));
        assert!(!is_component_file(".crx3"));
    }
}
