//! Use the service transaction so recovery uses the same configuration as the core.
//! This small wire extension keeps the desktop's existing cross-platform IPC transport.
use anyhow::{Context, Result, anyhow, bail};
use axum::{body::Body, http::Request};
use nyanpasu_utils::core::CoreType;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Deserialize)]
struct Envelope<T> {
    code: String,
    data: Option<T>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
struct Revision {
    epoch: u64,
    generation: u64,
    effective_hash: String,
}

#[derive(Deserialize)]
struct Status {
    state: Value,
    #[serde(rename = "type")]
    core_type: Option<CoreType>,
    revision: Option<Revision>,
}

#[derive(Deserialize)]
struct Operation {
    phase: String,
    output: Option<Outcome>,
    error: Option<OperationError>,
}

#[derive(Deserialize)]
struct OperationError {
    kind: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Outcome {
    #[serde(rename = "type")]
    kind: String,
    outcome: String,
    revision: Revision,
}

async fn rpc<T: DeserializeOwned>(route: &str, payload: Option<Value>) -> Result<T> {
    let request = match payload {
        Some(payload) => Request::post(route)
            .header("Content-Type", "application/json")
            .body(Body::from(serde_json::to_vec(&payload)?))?,
        None => Request::get(route).body(Body::empty())?,
    };
    // Service errors can contain config fragments. Never forward their raw body.
    let response = nyanpasu_ipc::client::send_request(nyanpasu_ipc::SERVICE_PLACEHOLDER, request)
        .await
        .map_err(|_| {
            anyhow!("Service configuration request failed ({route}); service v2 is required")
        })?
        .cast_body::<Envelope<T>>()
        .await
        .map_err(|_| anyhow!("Invalid service configuration response ({route})"))?;
    if response.code != "Ok" {
        bail!("Service rejected configuration request ({route})");
    }
    response
        .data
        .ok_or_else(|| anyhow!("Missing service configuration response ({route})"))
}

fn operation_id() -> String {
    // The actual wire format is 16-8-8 lowercase hex, not a UUID or plain hex.
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    format!(
        "{nanos:016x}-{:08x}-{:08x}",
        std::process::id(),
        rand::random::<u32>()
    )
}

fn accepted_outcome(operation: Operation) -> Result<Outcome> {
    if operation.phase != "succeeded" {
        // Do not print the service's raw error message: it may contain config data.
        let kind = operation
            .error
            .and_then(|error| error.kind)
            .unwrap_or_else(|| "unknown".into());
        bail!("Service configuration was not applied ({kind})");
    }
    let output = operation
        .output
        .ok_or_else(|| anyhow!("Missing service apply outcome"))?;
    if output.kind != "reconciled"
        || !matches!(
            output.outcome.as_str(),
            "noop" | "patched" | "reloaded" | "restarted" | "switched"
        )
    {
        bail!(
            "Service did not retain the requested configuration ({})",
            output.outcome
        );
    }
    Ok(output)
}

pub(crate) async fn reconcile(core_type: &CoreType, config: String) -> Result<()> {
    let id = operation_id();
    tokio::time::timeout(
        Duration::from_secs(90),
        reconcile_inner(core_type, config, &id),
    )
    .await
    .map_err(|_| {
        anyhow!("Service apply confirmation timed out; check operation {id} before retrying")
    })?
    .with_context(|| format!("Service apply operation {id}; confirm its state before retrying"))
}

async fn reconcile_inner(core_type: &CoreType, config: String, id: &str) -> Result<()> {
    let before: Status = rpc("/v2/core/status", None).await?;
    if before.state != "Running" || before.core_type.as_ref() != Some(core_type) {
        bail!(
            "The selected service core is not running; configuration update will not start or switch it"
        );
    }
    let revision = before
        .revision
        .context("Service does not expose configuration revisions; update the service")?;
    let effective: Value = rpc("/v2/core/effective-config", None).await?;
    if let Some(previous) = effective.get("config").and_then(Value::as_str) {
        let previous: serde_yaml::Value = serde_yaml::from_str(previous)
            .map_err(|_| anyhow!("Invalid service effective configuration"))?;
        let desired: serde_yaml::Value = serde_yaml::from_str(&config)
            .map_err(|_| anyhow!("Invalid generated configuration"))?;
        if previous["profile"]["store-fake-ip"].as_bool() != Some(true)
            && desired["profile"]["store-fake-ip"].as_bool() == Some(true)
        {
            tracing::warn!(target: "app", "Enabling Fake-IP persistence may refresh cached addresses and require a managed core replacement; existing connections may be interrupted");
        }
    }
    let _: Value = rpc("/v2/core/submit", Some(json!({
        "operation_id": id,
        "command": {"type": "reconcile", "core_type": core_type, "config": config, "expected_applied": revision}
    }))).await?;
    // Poll the admitted identity; never resubmit with a new ID after uncertain transport.
    loop {
        let operation: Operation = rpc(
            "/v2/core/operation",
            Some(json!({"operation_id": id, "wait_ms": 5000})),
        )
        .await?;
        if matches!(operation.phase.as_str(), "queued" | "running") {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        }
        let outcome = accepted_outcome(operation)?;
        let after: Status = rpc("/v2/core/status", None).await?;
        if after.state != "Running"
            || after.core_type.as_ref() != Some(core_type)
            || after.revision.as_ref() != Some(&outcome.revision)
        {
            bail!(
                "Service configuration changed before confirmation; refresh state before retrying"
            );
        }
        return Ok(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_operation_id_matches_service_parser() {
        let id = operation_id();
        assert_eq!(id.split('-').map(str::len).collect::<Vec<_>>(), [16, 8, 8]);
        assert!(
            id.bytes()
                .all(|b| b == b'-' || b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
    }

    #[test]
    fn rollback_and_failed_operations_are_not_committed_or_logged_with_secrets() {
        for outcome in ["rolled_back", "started"] {
            let operation: Operation = serde_json::from_value(json!({"phase":"succeeded", "output":{
                "type":"reconciled", "outcome":outcome, "revision":{"epoch":4,"generation":1,"effective_hash":"abc"},
                "failed_apply":"secret-value"
            }})).unwrap();
            let error = accepted_outcome(operation).unwrap_err().to_string();
            assert!(!error.contains("secret-value"));
        }
        let operation: Operation = serde_json::from_value(
            json!({"phase":"failed","error":{"kind":"revision_conflict","message":"secret-value"}}),
        )
        .unwrap();
        assert_eq!(
            accepted_outcome(operation).unwrap_err().to_string(),
            "Service configuration was not applied (revision_conflict)"
        );
    }
}
