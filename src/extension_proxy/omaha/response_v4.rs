use axum::{http::StatusCode, response::Response};
use serde_json::{Value, json};
use url::Url;

use crate::error::ServiceError;

use super::{ExtensionProxyService, ResponseType, bad_request, json_response};

pub(crate) async fn create_response(
    service: &ExtensionProxyService,
    response_type: ResponseType,
    mut data: Value,
) -> Result<Response, ServiceError> {
    data["response"] = filter_response(service, &data).await?;

    if response_type == ResponseType::Json {
        return json_response(data);
    }

    Err(bad_request(format!(
        "unsupported response type for omaha v4: {response_type:?}"
    )))
}

async fn filter_response(
    service: &ExtensionProxyService,
    data: &Value,
) -> Result<Value, ServiceError> {
    let response = data
        .get("response")
        .ok_or_else(|| bad_request("invalid response"))?;
    if response.get("protocol").and_then(Value::as_str) != Some("4.0") {
        return Err(bad_request(
            "trying to pass a non-v4 response through a v4 filter",
        ));
    }

    let apps = match response.get("apps").and_then(Value::as_array) {
        Some(apps) => {
            let mut filtered = Vec::with_capacity(apps.len());
            for app in apps {
                let mut entry = json!({
                    "appid": app.get("appid").cloned().unwrap_or(Value::Null),
                    "status": app.get("status").cloned().unwrap_or(Value::Null),
                    "cohort": "",
                    "cohortname": "",
                });
                if let Some(status) = app.pointer("/ping/status") {
                    entry["ping"] = json!({ "status": status });
                }
                // Apps that are not in the store have a status and no updatecheck.
                if let Some(updatecheck) = app.get("updatecheck") {
                    entry["updatecheck"] = filter_updatecheck(service, updatecheck).await?;
                }
                filtered.push(entry);
            }
            Value::Array(filtered)
        }
        None => Value::Null,
    };

    Ok(json!({
        "server": response.get("server").cloned().unwrap_or(Value::Null),
        "protocol": response.get("protocol").cloned().unwrap_or(Value::Null),
        "daystart": response.get("daystart").cloned().unwrap_or_else(|| json!({})),
        "apps": apps,
    }))
}

/// Marks from the store that Chromium reads, `_malware` disables the extension.
const STORE_FLAGS: &[&str] = &[
    "_malware",
    "_esbAllowlist",
    "_potentially_uws",
    "_policy_violation",
];

async fn filter_updatecheck(
    service: &ExtensionProxyService,
    updatecheck: &Value,
) -> Result<Value, ServiceError> {
    let mut filtered = rewrite_updatecheck(service, updatecheck).await?;
    for flag in STORE_FLAGS {
        if let Some(value) = updatecheck.get(*flag) {
            filtered[*flag] = value.clone();
        }
    }
    Ok(filtered)
}

async fn rewrite_updatecheck(
    service: &ExtensionProxyService,
    updatecheck: &Value,
) -> Result<Value, ServiceError> {
    if updatecheck.get("status").and_then(Value::as_str) != Some("ok") {
        return Ok(json!({ "status": "noupdate" }));
    }

    let Some((pipeline, operations)) = updatecheck
        .get("pipelines")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find_map(full_crx_pipeline)
    else {
        return Ok(json!({ "status": "error-internal" }));
    };

    let mut filtered_ops = Vec::new();
    for op in operations
        .iter()
        .filter(|op| op.get("type").and_then(Value::as_str) == Some("download"))
    {
        if let Some(url) = best_url(operations)? {
            let wrapped = service.wrap_url(url.as_str()).await?;
            filtered_ops.push(json!({
                "type": "download",
                "size": op.get("size").cloned().unwrap_or(Value::Null),
                "out": {
                    "sha256": op.pointer("/out/sha256").cloned().unwrap_or(Value::Null),
                },
                "urls": [{ "url": wrapped }],
            }));
        }
    }

    for op in operations
        .iter()
        .filter(|op| op.get("type").and_then(Value::as_str) == Some("crx3"))
    {
        filtered_ops.push(json!({
            "type": "crx3",
            "in": {
                "sha256": op.pointer("/in/sha256").cloned().unwrap_or(Value::Null),
            },
        }));
    }

    Ok(json!({
        "status": "ok",
        "nextversion": updatecheck.get("nextversion").cloned().unwrap_or(Value::Null),
        "pipelines": [{
            "pipeline_id": pipeline.get("pipeline_id").cloned().unwrap_or(Value::Null),
            "operations": filtered_ops,
        }],
    }))
}

fn full_crx_pipeline(pipeline: &Value) -> Option<(&Value, &[Value])> {
    let operations = pipeline.get("operations")?.as_array()?;
    let supported = operations.iter().all(|op| {
        matches!(
            op.get("type").and_then(Value::as_str),
            Some("download" | "crx3")
        )
    });
    supported.then_some((pipeline, operations.as_slice()))
}

fn best_url(operations: &[Value]) -> Result<Option<Url>, ServiceError> {
    let Some(download_op) = operations
        .iter()
        .find(|op| op.get("type").and_then(Value::as_str) == Some("download"))
    else {
        return Ok(None);
    };

    let mut backup = None;
    if let Some(urls) = download_op.get("urls").and_then(Value::as_array) {
        for url_obj in urls {
            let Some(url_str) = url_obj.get("url").and_then(Value::as_str) else {
                continue;
            };
            let url = Url::parse(url_str).map_err(ServiceError::internal)?;
            if url.scheme() == "https" {
                return Ok(Some(url));
            }
            backup = Some(url);
        }
    }

    Ok(backup)
}

#[allow(dead_code)]
fn _status_code(_: StatusCode) {}
