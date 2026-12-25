use std::sync::Arc;

use axum::{
    body::Body,
    http::{HeaderValue, Method, Request, StatusCode},
    response::Response,
};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::error::ServiceError;

use super::{ExtensionProxyService, bad_request, handlers, is_valid_app_id, status_error};

mod chromium_version;
mod request;
mod response_v3;
mod response_v4;

const MAX_EXTENSIONS_PER_REQUEST: usize = 100;
const MAX_VERSION_LEN: usize = "65535.65535.65535.65535".len();
pub(crate) const OMAHA_JSON_PREFIX: &str = ")]}'";

#[derive(Clone, Default)]
pub(crate) struct OmahaState {
    chromium_versions: chromium_version::ChromiumVersionCache,
    mixins: Arc<Mutex<MixinPool>>,
}

#[derive(Clone, Default)]
struct MixinPool {
    apps: Vec<App>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct App {
    appid: String,
    version: String,
    updatecheck: Option<Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProtocolVersion {
    V3,
    V4,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResponseType {
    Json,
    Xml,
    Redirect,
}

struct RequestData {
    apps: Vec<App>,
    protocol: ProtocolVersion,
    response_type: ResponseType,
}

pub(crate) async fn user_agent(service: &ExtensionProxyService) -> Option<String> {
    let version = service
        .omaha
        .chromium_versions
        .random_version(&service.client, &service.config.versions_url)
        .await
        .ok()?;
    Some(request::chrome_user_agent(&version))
}

pub(crate) async fn handle_omaha_query(
    service: ExtensionProxyService,
    request: Request<Body>,
) -> Result<Response, ServiceError> {
    let data = get_data(request).await?;
    let apps = check_apps(data.apps)?;
    if apps.is_empty() {
        return Err(bad_request("no allowed extension IDs left to fetch"));
    }

    let mut apps_with_mixins = add_random_extensions(&service, &apps).await;
    fastrand::shuffle(&mut apps_with_mixins);

    let mut omaha_response = request::request(&service, data.protocol, &apps_with_mixins).await?;

    add_to_pool_from_response(&service, &omaha_response).await;
    unmix_response(&apps, &mut omaha_response)?;

    match data.protocol {
        ProtocolVersion::V3 => {
            response_v3::create_response(&service, data.response_type, omaha_response).await
        }
        ProtocolVersion::V4 => {
            response_v4::create_response(&service, data.response_type, omaha_response).await
        }
    }
}

async fn get_data(request: Request<Body>) -> Result<RequestData, ServiceError> {
    match *request.method() {
        Method::GET => handle_get(request.uri()),
        Method::POST => handle_post(request).await,
        _ => Err(status_error(
            StatusCode::METHOD_NOT_ALLOWED,
            "method not allowed",
        )),
    }
}

fn handle_get(uri: &axum::http::Uri) -> Result<RequestData, ServiceError> {
    let query = uri.query().unwrap_or_default();
    let response_type = if url::form_urlencoded::parse(query.as_bytes())
        .any(|(key, value)| key == "response" && value == "redirect")
    {
        ResponseType::Redirect
    } else {
        ResponseType::Xml
    };

    let x_params = url::form_urlencoded::parse(query.as_bytes())
        .filter_map(|(key, value)| (key == "x").then(|| value.into_owned()))
        .collect::<Vec<_>>();
    if x_params.is_empty() || (x_params.len() > 1 && response_type == ResponseType::Redirect) {
        return Err(bad_request("malformed request"));
    }

    Ok(RequestData {
        response_type,
        protocol: ProtocolVersion::V3,
        apps: get_apps_from_query(&x_params)?,
    })
}

fn get_apps_from_query(params: &[String]) -> Result<Vec<App>, ServiceError> {
    params
        .iter()
        .map(|param| {
            let pairs = url::form_urlencoded::parse(param.as_bytes()).collect::<Vec<_>>();
            let has_uc = pairs.iter().any(|(key, _)| key == "uc");
            let appid = pairs
                .iter()
                .find_map(|(key, value)| (key == "id").then(|| value.to_string()))
                .ok_or_else(|| bad_request("invalid x string"))?;
            if !has_uc {
                return Err(bad_request("invalid x string"));
            }
            let version = pairs
                .iter()
                .find_map(|(key, value)| (key == "v").then(|| value.to_string()))
                .unwrap_or_else(|| "0.0.0.0".to_string());

            Ok(App {
                appid,
                version,
                updatecheck: None,
            })
        })
        .collect()
}

async fn handle_post(request: Request<Body>) -> Result<RequestData, ServiceError> {
    if request
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        != Some("application/json")
    {
        return Err(status_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid content-type",
        ));
    }

    let body = handlers::read_body(request.into_body()).await?;
    let body: Value = serde_json::from_slice(&body).map_err(|_| bad_request("invalid body"))?;
    let request = body
        .get("request")
        .ok_or_else(|| bad_request("invalid body"))?;
    let protocol_str = request
        .get("protocol")
        .and_then(Value::as_str)
        .ok_or_else(|| bad_request("unknown omaha protocol version: \"\""))?;
    let protocol = if protocol_str.starts_with("3.") {
        ProtocolVersion::V3
    } else if protocol_str.starts_with("4.") {
        ProtocolVersion::V4
    } else {
        return Err(bad_request(format!(
            "unknown omaha protocol version: \"{protocol_str}\""
        )));
    };

    Ok(RequestData {
        response_type: ResponseType::Json,
        protocol,
        apps: get_apps_for_protocol(request, protocol)?,
    })
}

fn get_apps_for_protocol(
    request: &Value,
    protocol: ProtocolVersion,
) -> Result<Vec<App>, ServiceError> {
    let key = match protocol {
        ProtocolVersion::V3 => "app",
        ProtocolVersion::V4 => "apps",
    };
    let apps = request
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| bad_request("malformed request"))?;

    apps.iter()
        .map(|app| {
            let appid = app
                .get("appid")
                .and_then(Value::as_str)
                .ok_or_else(|| bad_request("malformed request"))?;
            let version = app
                .get("version")
                .and_then(Value::as_str)
                .ok_or_else(|| bad_request("malformed request"))?;
            Ok(App {
                appid: appid.to_string(),
                version: version.to_string(),
                updatecheck: app.get("updatecheck").cloned(),
            })
        })
        .collect()
}

fn check_apps(apps: Vec<App>) -> Result<Vec<App>, ServiceError> {
    let mut ids = std::collections::HashSet::new();
    for app in &apps {
        if !ids.insert(app.appid.as_str()) {
            return Err(bad_request(format!(
                "duplicates not allowed -- {}",
                app.appid
            )));
        }
        if !is_valid_app_id(&app.appid) {
            return Err(bad_request(format!("invalid app id -- {}", app.appid)));
        }
        if app.version.is_empty() || app.version.len() > MAX_VERSION_LEN {
            return Err(bad_request(format!("invalid version -- {}", app.version)));
        }
    }
    Ok(apps)
}

async fn add_random_extensions(service: &ExtensionProxyService, apps: &[App]) -> Vec<App> {
    let n_apps_to_mixin = (((apps.len() as f64).log2() + 1.0).ceil() as usize * 2)
        .min(MAX_EXTENSIONS_PER_REQUEST.saturating_sub(apps.len()));
    let id_set = apps
        .iter()
        .map(|app| app.appid.as_str())
        .collect::<std::collections::HashSet<_>>();
    let mut mixins = {
        let pool = service.omaha.mixins.lock().await;
        pool.apps
            .iter()
            .filter(|app| !id_set.contains(app.appid.as_str()))
            .cloned()
            .collect::<Vec<_>>()
    };
    fastrand::shuffle(&mut mixins);
    mixins.truncate(n_apps_to_mixin);

    apps.iter().cloned().chain(mixins).collect()
}

async fn add_to_pool(service: &ExtensionProxyService, app: App) {
    const MAX_EXTENSIONS_IN_POOL: usize = 1024;

    let mut pool = service.omaha.mixins.lock().await;
    if let Some(entry) = pool.apps.iter_mut().find(|entry| entry.appid == app.appid) {
        entry.version = app.version;
    } else {
        pool.apps.insert(0, app);
    }
    if pool.apps.len() > MAX_EXTENSIONS_IN_POOL {
        pool.apps.truncate(MAX_EXTENSIONS_IN_POOL);
    }
}

async fn add_to_pool_from_response(service: &ExtensionProxyService, response: &Value) {
    let Some(inner) = response.get("response") else {
        return;
    };
    if inner.get("protocol").and_then(Value::as_str) == Some("4.0") {
        if let Some(apps) = inner.get("apps").and_then(Value::as_array) {
            for app in apps {
                let Some(updatecheck) = app.get("updatecheck") else {
                    continue;
                };
                if updatecheck.get("status").and_then(Value::as_str) == Some("ok")
                    && let (Some(appid), Some(version)) = (
                        app.get("appid").and_then(Value::as_str),
                        updatecheck.get("nextversion").and_then(Value::as_str),
                    )
                {
                    add_to_pool(
                        service,
                        App {
                            appid: appid.to_string(),
                            version: version.to_string(),
                            updatecheck: None,
                        },
                    )
                    .await;
                }
            }
        }
    } else if let Some(apps) = inner.get("app").and_then(Value::as_array) {
        for app in apps {
            let version = app
                .pointer("/updatecheck/manifest/version")
                .and_then(Value::as_str);
            if app.pointer("/updatecheck/status").and_then(Value::as_str) == Some("ok")
                && let (Some(appid), Some(version)) =
                    (app.get("appid").and_then(Value::as_str), version)
            {
                add_to_pool(
                    service,
                    App {
                        appid: appid.to_string(),
                        version: version.to_string(),
                        updatecheck: None,
                    },
                )
                .await;
            }
        }
    }
}

fn unmix_response(expected_apps: &[App], response: &mut Value) -> Result<(), ServiceError> {
    let expected = expected_apps
        .iter()
        .map(|app| app.appid.as_str())
        .collect::<std::collections::HashSet<_>>();
    let inner = response
        .get_mut("response")
        .ok_or_else(|| bad_request("invalid response"))?;
    if inner.get("protocol").and_then(Value::as_str) == Some("4.0") {
        if let Some(apps) = inner.get_mut("apps").and_then(Value::as_array_mut) {
            apps.retain(|app| {
                app.get("appid")
                    .and_then(Value::as_str)
                    .is_some_and(|appid| expected.contains(appid))
            });
        }
    } else if let Some(apps) = inner.get_mut("app").and_then(Value::as_array_mut) {
        apps.retain(|app| {
            app.get("appid")
                .and_then(Value::as_str)
                .is_some_and(|appid| expected.contains(appid))
        });
    } else {
        return Err(bad_request("unknown protocol to unmix"));
    }
    Ok(())
}

fn response_headers(response: &mut Response, inner: &Value) -> Result<(), ServiceError> {
    let elapsed_days = inner
        .pointer("/daystart/elapsed_days")
        .and_then(Value::as_i64)
        .unwrap_or_default()
        .to_string();
    let elapsed_seconds = inner
        .pointer("/daystart/elapsed_seconds")
        .and_then(Value::as_i64)
        .unwrap_or_default()
        .to_string();
    let headers = response.headers_mut();
    headers.insert(
        "x-daynum",
        HeaderValue::from_str(&elapsed_days).map_err(ServiceError::internal)?,
    );
    headers.insert(
        "x-daystart",
        HeaderValue::from_str(&elapsed_seconds).map_err(ServiceError::internal)?,
    );
    headers.insert(
        "cache-control",
        HeaderValue::from_static("no-cache, no-store, max-age=0, must-revalidate"),
    );
    headers.insert("accept-ranges", HeaderValue::from_static("none"));
    headers.insert("pragma", HeaderValue::from_static("no-cache"));
    Ok(())
}

fn json_response(mut data: Value) -> Result<Response, ServiceError> {
    let body = format!(
        "{}{}",
        OMAHA_JSON_PREFIX,
        serde_json::to_string(&data).map_err(ServiceError::internal)?
    );
    let inner = data
        .get_mut("response")
        .ok_or_else(|| bad_request("invalid response"))?;
    let mut response =
        handlers::text_response(StatusCode::OK, body, "application/json; charset=utf-8");
    response_headers(&mut response, inner)?;
    Ok(response)
}

fn text_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use std::{net::SocketAddr, sync::Mutex as StdMutex};

    use axum::{Router, extract::State, routing::post};
    use http_body_util::BodyExt;
    use tokio::net::TcpListener;
    use tower::ServiceExt;
    use url::Url;

    use super::*;
    use crate::extension_proxy::ExtensionProxyConfig;

    const APP_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const APP_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    type Seen = Arc<StdMutex<Vec<(axum::http::HeaderMap, Value)>>>;

    async fn update_server(answer: fn(&Value) -> Value) -> (ExtensionProxyService, Seen) {
        let seen = Seen::default();
        let route = Router::new()
            .route(
                "/update",
                post(
                    move |State(seen): State<Seen>,
                          headers: axum::http::HeaderMap,
                          body: String| async move {
                        let body: Value = serde_json::from_str(&body).unwrap();
                        let response = answer(&body);
                        seen.lock().unwrap().push((headers, body));
                        format!("{OMAHA_JSON_PREFIX}\n{response}")
                    },
                ),
            )
            .route(
                "/versions",
                axum::routing::get(|| async { r#"[{"version":"159.0.8154.112"}]"# }),
            )
            .with_state(Arc::clone(&seen));
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, route).await.unwrap();
        });
        let url = |path: &str| Url::parse(&format!("{base}{path}")).unwrap();
        let service = ExtensionProxyService::new(Arc::new(ExtensionProxyConfig {
            proxy_base_url: Some(Url::parse("https://helium.example.com/ext/").unwrap()),
            hmac_secret: Some(b"abcdefghijklmnopqrstuvwxyz123456".to_vec()),
            components_url: url("components"),
            update_url: url("update"),
            versions_url: url("versions"),
        }));
        (service, seen)
    }

    async fn check(service: &ExtensionProxyService, apps: Value) -> (StatusCode, String) {
        let response = crate::extension_proxy::app(service.clone())
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/")
                    .header("content-type", "application/json")
                    .header("user-agent", "Mozilla/5.0 (X11; Linux x86_64) Chrome/158")
                    .body(Body::from(
                        serde_json::json!({ "request": { "protocol": "4.0", "apps": apps } })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    fn update_with_compressed_pipeline(_: &Value) -> Value {
        let download = |name: &str| {
            serde_json::json!({
                "type": "download",
                "size": 1,
                "out": { "sha256": name },
                "urls": [{ "url": format!("https://clients2.googleusercontent.com/{name}") }],
            })
        };
        serde_json::json!({ "response": { "protocol": "4.0", "apps": [
            { "appid": APP_A, "status": "error-unknownApplication" },
            { "appid": APP_B, "status": "ok", "updatecheck": {
                "status": "ok",
                "nextversion": "2.0",
                "pipelines": [
                    { "pipeline_id": "xz", "operations": [
                        download("small.xz"), { "type": "xz" }, { "type": "crx3" }
                    ] },
                    { "pipeline_id": "full", "operations": [
                        download("full.crx"), { "type": "crx3", "in": { "sha256": "full.crx" } }
                    ] },
                ],
            } },
        ] } })
    }

    fn app_id(mut index: usize) -> String {
        let mut id = String::new();
        for _ in 0..32 {
            id.push((b'a' + (index % 16) as u8) as char);
            index /= 16;
        }
        id
    }

    #[tokio::test]
    async fn mixins_never_push_a_request_over_the_limit() {
        let (service, seen) = update_server(update_with_compressed_pipeline).await;
        for index in 1000..1100 {
            for version in ["1.0", "2.0"] {
                let app = App {
                    appid: app_id(index),
                    version: version.to_string(),
                    updatecheck: None,
                };
                add_to_pool(&service, app).await;
            }
        }
        assert_eq!(service.omaha.mixins.lock().await.apps.len(), 100);

        let apps = (0..95)
            .map(|index| serde_json::json!({ "appid": app_id(index), "version": "1.0" }))
            .collect::<Vec<_>>();
        let (status, body) = check(&service, Value::Array(apps)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].1["request"]["apps"].as_array().unwrap().len(), 100);
    }

    #[tokio::test]
    async fn accepts_every_version_chrome_accepts() {
        let (service, _) = update_server(update_with_compressed_pipeline).await;
        let apps = serde_json::json!([{ "appid": APP_B, "version": "2025.1031.1435.12345" }]);
        assert_eq!(check(&service, apps).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn update_checks_hide_the_client_user_agent() {
        let (service, seen) = update_server(update_with_compressed_pipeline).await;
        check(
            &service,
            serde_json::json!([{ "appid": APP_B, "version": "1.0" }]),
        )
        .await;

        let seen = seen.lock().unwrap();
        let user_agent = seen[0].0["user-agent"].to_str().unwrap();
        assert!(user_agent.contains("Windows NT 10.0"), "{user_agent}");
        assert!(user_agent.contains("Chrome/159.0.0.0"), "{user_agent}");
    }

    #[tokio::test]
    async fn update_checks_send_no_usage_pings() {
        let (service, seen) = update_server(update_with_compressed_pipeline).await;
        check(
            &service,
            serde_json::json!([{ "appid": APP_B, "version": "1.0" }]),
        )
        .await;

        let seen = seen.lock().unwrap();
        assert!(seen[0].1["request"]["apps"][0].get("ping").is_none());
    }

    fn malware_without_update(_: &Value) -> Value {
        serde_json::json!({ "response": { "protocol": "4.0", "apps": [
            { "appid": APP_A, "status": "ok", "updatecheck": {
                "status": "noupdate", "_malware": "true", "_other": "x"
            } },
        ] } })
    }

    #[tokio::test]
    async fn v4_keeps_the_malware_mark() {
        let (service, _) = update_server(malware_without_update).await;
        let apps = serde_json::json!([{ "appid": APP_A, "version": "1.0" }]);
        let (status, body) = check(&service, apps).await;

        assert_eq!(status, StatusCode::OK, "{body}");
        let body: Value = serde_json::from_str(&body[OMAHA_JSON_PREFIX.len()..]).unwrap();
        assert_eq!(
            body["response"]["apps"][0]["updatecheck"],
            serde_json::json!({ "status": "noupdate", "_malware": "true" })
        );
    }

    #[tokio::test]
    async fn v4_keeps_updates_when_one_app_is_unknown_or_compressed() {
        let (service, _) = update_server(update_with_compressed_pipeline).await;
        let (status, body) = check(
            &service,
            serde_json::json!([
                { "appid": APP_A, "version": "1.0" },
                { "appid": APP_B, "version": "1.0" },
            ]),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        let body: Value = serde_json::from_str(&body[OMAHA_JSON_PREFIX.len()..]).unwrap();
        let apps = &body["response"]["apps"];
        assert_eq!(apps[0]["status"], "error-unknownApplication");
        assert!(apps[0].get("updatecheck").is_none());
        let pipelines = apps[1]["updatecheck"]["pipelines"].as_array().unwrap();
        assert_eq!(pipelines.len(), 1);
        assert_eq!(pipelines[0]["pipeline_id"], "full");
        let url = pipelines[0]["operations"][0]["urls"][0]["url"]
            .as_str()
            .unwrap();
        assert!(url.contains("full.crx"), "{url}");
    }

    #[test]
    fn get_apps_from_query_defaults_missing_version() {
        let apps =
            get_apps_from_query(&["id=abcdefghijklmnopabcdefghijklmnop&uc".to_string()]).unwrap();
        assert_eq!(apps[0].version, "0.0.0.0");
    }
}
