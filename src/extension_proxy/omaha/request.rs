use serde_json::{Value, json};

use crate::{
    error::ServiceError,
    upstream::{checked_response, read_limited},
};

use super::{
    App, ExtensionProxyService, MAX_EXTENSIONS_PER_REQUEST, OMAHA_JSON_PREFIX, ProtocolVersion,
    bad_request,
};

const OMAHA_RESPONSE_LIMIT: usize = 4 * 1024 * 1024;

pub(crate) async fn request(
    service: &ExtensionProxyService,
    protocol: ProtocolVersion,
    apps: &[App],
) -> Result<Value, ServiceError> {
    if apps.len() > MAX_EXTENSIONS_PER_REQUEST {
        return Err(bad_request("too many apps in a single request"));
    }

    let app_ids = apps
        .iter()
        .map(|app| app.appid.as_str())
        .collect::<Vec<_>>()
        .join(",");
    let browser_version = service
        .omaha
        .chromium_versions
        .random_version(&service.client, &service.config.versions_url)
        .await?;
    let body = craft_request(service, apps, protocol, &browser_version).await?;

    let response = checked_response(
        service
            .client
            .post(service.config.update_url.clone())
            .header("user-agent", chrome_user_agent(&browser_version))
            .header("content-type", "application/json")
            .header("priority", "u=4, i")
            .header("sec-fetch-dest", "empty")
            .header("sec-fetch-mode", "no-cors")
            .header("sec-fetch-site", "none")
            .header("x-goog-update-appid", app_ids)
            .header("x-goog-update-interactivity", "bg")
            .header("x-goog-update-updater", format!("chrome-{browser_version}"))
            .body(serde_json::to_string(&body).map_err(ServiceError::internal)?)
            .send()
            .await,
        "omaha",
    )
    .await?;

    let text = read_limited(response, OMAHA_RESPONSE_LIMIT, "omaha").await?;
    let text = std::str::from_utf8(&text)
        .map_err(|_| ServiceError::bad_gateway("omaha", "invalid_text"))?;
    if !text.starts_with(OMAHA_JSON_PREFIX) {
        return Err(ServiceError::internal("invalid response"));
    }
    serde_json::from_str(&text[OMAHA_JSON_PREFIX.len()..]).map_err(ServiceError::internal)
}

pub(crate) fn chrome_user_agent(version: &str) -> String {
    let major = version.split('.').next().unwrap_or_default();
    format!(
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36"
    )
}

async fn craft_request(
    service: &ExtensionProxyService,
    apps: &[App],
    protocol: ProtocolVersion,
    browser_version: &str,
) -> Result<Value, ServiceError> {
    let mut request = match protocol {
        ProtocolVersion::V3 => v3_template(browser_version),
        ProtocolVersion::V4 => v4_template(browser_version),
    };

    let physmemory = [4, 8, 16][fastrand::usize(..3)];
    request["request"]["hw"]["physmemory"] = json!(physmemory);
    request["request"]["requestid"] = json!(format!("{{{}}}", uuid::Uuid::new_v4()));
    request["request"]["sessionid"] = json!(format!("{{{}}}", uuid::Uuid::new_v4()));

    match protocol {
        ProtocolVersion::V3 => {
            request["request"]["app"] = Value::Array(
                apps.iter()
                    .map(|app| {
                        json!({
                            "appid": app.appid,
                            "version": app.version,
                            "enabled": true,
                            "installedby": "internal",
                            "installsource": "ondemand",
                            "lang": "",
                            "packages": { "package": [{ "fp": format!("2.{}", app.version) }] },
                            "updatecheck": app.updatecheck.clone().unwrap_or_else(|| json!({})),
                        })
                    })
                    .collect(),
            );
        }
        ProtocolVersion::V4 => {
            request["request"]["apps"] = Value::Array(
                apps.iter()
                    .map(|app| {
                        json!({
                            "appid": app.appid,
                            "version": app.version,
                            "enabled": true,
                            "installsource": "ondemand",
                            "lang": "",
                            "updatecheck": app.updatecheck.clone().unwrap_or_else(|| json!({})),
                        })
                    })
                    .collect(),
            );
        }
    }

    let _ = service;
    Ok(request)
}

fn v3_template(browser_version: &str) -> Value {
    json!({
        "request": {
            "@os": "win",
            "@updater": "chromecrx",
            "acceptformat": "crx3,puff",
            "app": [],
            "arch": "x86",
            "dedup": "cr",
            "domainjoined": false,
            "hw": {
                "avx": false,
                "physmemory": 4,
                "sse": false,
                "sse2": false,
                "sse3": false,
                "sse41": false,
                "sse42": false,
                "ssse3": false
            },
            "ismachine": false,
            "nacl_arch": "x86-64",
            "os": {
                "arch": "x86_64",
                "platform": "Windows",
                "version": "10.0.26100.3476"
            },
            "updater": {
                "name": "chromecrx",
                "ismachine": false,
                "autoupdatecheckenabled": true,
                "updatepolicy": 0,
                "version": browser_version
            },
            "prodversion": browser_version,
            "protocol": "3.1",
            "requestid": "",
            "sessionid": "",
            "updaterversion": browser_version,
            "wow64": true
        }
    })
}

fn v4_template(browser_version: &str) -> Value {
    json!({
        "request": {
            "@os": "win",
            "@updater": "chrome",
            "acceptformat": "crx3,download,run",
            "apps": [],
            "arch": "x86_64",
            "dedup": "cr",
            "domainjoined": false,
            "hw": {
                "avx": false,
                "physmemory": 16,
                "sse": false,
                "sse2": false,
                "sse3": false,
                "sse41": false,
                "sse42": false,
                "ssse3": false
            },
            "ismachine": false,
            "os": {
                "arch": "x86_64",
                "platform": "Windows",
                "version": "10.0.26100.3476"
            },
            "prodversion": browser_version,
            "protocol": "4.0",
            "requestid": "",
            "sessionid": "",
            "updaterversion": "0"
        }
    })
}
