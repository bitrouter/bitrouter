//! Authenticated collaboration messages, bound to the current caller.
use anyhow::Result;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};

use crate::runtime_crypto::DeploymentKey;

fn decrypt(key: &DeploymentKey, owner: &str, encoded: &str) -> Result<Value> {
    let sealed = serde_json::from_slice(
        &URL_SAFE_NO_PAD.decode(
            encoded
                .strip_prefix("enc_msg_br_")
                .ok_or_else(|| anyhow::anyhow!("invalid message envelope"))?,
        )?,
    )?;
    Ok(serde_json::from_slice(&key.open_bound(
        "orchestrator.message",
        &owner,
        &sealed,
    )?)?)
}

pub(super) fn open(key: &DeploymentKey, owner: &str, item: &Value) -> Result<Value> {
    anyhow::ensure!(
        item["content"]
            .as_array()
            .is_some_and(|parts| parts.len() == 1),
        "invalid message content"
    );
    let encoded = item["content"][0]["encrypted_content"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("encrypted message required"))?;
    let decoded = decrypt(key, owner, encoded)?;
    anyhow::ensure!(
        decoded["author"].is_string()
            && decoded["recipient"].is_string()
            && decoded["author"] == item["author"]
            && decoded["recipient"] == item["recipient"]
            && item["agent"]["agent_name"] == item["recipient"],
        "message direction mismatch"
    );
    Ok(decoded["payload"].clone())
}

pub(super) fn unredact(key: &DeploymentKey, owner: &str, value: &Value) -> Result<Value> {
    match value {
        Value::Array(values) => values
            .iter()
            .map(|value| unredact(key, owner, value))
            .collect(),
        Value::Object(values) => {
            let mut result = serde_json::Map::new();
            for (name, value) in values {
                let opened = if matches!(name.as_str(), "message" | "answer" | "last_task_message")
                {
                    decrypt(
                        key,
                        owner,
                        value.as_str().ok_or_else(|| {
                            anyhow::anyhow!("encrypted collaboration text required")
                        })?,
                    )?
                } else {
                    unredact(key, owner, value)?
                };
                result.insert(name.clone(), opened);
            }
            Ok(Value::Object(result))
        }
        _ => Ok(value.clone()),
    }
}

fn encrypt(key: &DeploymentKey, owner: &str, payload: &Value) -> Result<String> {
    let sealed = key.seal_bound(
        "orchestrator.message",
        &owner,
        &serde_json::to_vec(payload)?,
    )?;
    Ok(format!(
        "enc_msg_br_{}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&sealed)?)
    ))
}

pub(super) fn item(
    key: &DeploymentKey,
    owner: &str,
    author: &str,
    recipient: &str,
    payload: &Value,
) -> Result<Value> {
    let encrypted = encrypt(
        key,
        owner,
        &json!({"author":author,"recipient":recipient,"payload":payload}),
    )?;
    Ok(
        json!({"type":"agent_message","id":format!("amsg_{}",uuid::Uuid::new_v4().simple()),
        "author":author,"recipient":recipient,"agent":{"agent_name":recipient},
        "content":[{"type":"encrypted_content","encrypted_content":encrypted}]}),
    )
}

/// Keep model-visible collaboration results intact while sealing their public projection.
pub(super) fn redact(key: &DeploymentKey, owner: &str, value: &Value) -> Result<Value> {
    match value {
        Value::Array(values) => values
            .iter()
            .map(|value| redact(key, owner, value))
            .collect(),
        Value::Object(values) => {
            let mut result = serde_json::Map::new();
            for (name, value) in values {
                let value = if matches!(name.as_str(), "message" | "answer" | "last_task_message") {
                    Value::String(encrypt(key, owner, value)?)
                } else {
                    redact(key, owner, value)?
                };
                result.insert(name.clone(), value);
            }
            Ok(Value::Object(result))
        }
        _ => Ok(value.clone()),
    }
}

#[cfg(test)]
mod tests {
    use anyhow::{Context, ensure};

    use super::*;

    #[test]
    fn message_envelope_preserves_direction_and_authenticates_its_private_payload() -> Result<()> {
        let key = DeploymentKey::from_bytes([31; 32])?;
        let item = item(
            &key,
            "owner",
            "/root",
            "/root/worker",
            &json!({"message":"private assignment"}),
        )?;
        ensure!(item["agent"]["agent_name"] == item["recipient"]);
        ensure!(item["author"] == "/root" && item["recipient"] == "/root/worker");
        ensure!(!item.to_string().contains("private assignment"));
        let encrypted = item["content"][0]["encrypted_content"]
            .as_str()
            .context("missing encrypted content")?;
        ensure!(
            !encrypted.starts_with("enc_br_"),
            "message mistaken for a replay checkpoint"
        );
        let sealed = serde_json::from_slice(
            &URL_SAFE_NO_PAD.decode(
                encrypted
                    .strip_prefix("enc_msg_br_")
                    .context("invalid envelope")?,
            )?,
        )?;
        let opened: Value =
            serde_json::from_slice(&key.open_bound("orchestrator.message", &"owner", &sealed)?)?;
        ensure!(opened["author"] == item["author"] && opened["recipient"] == item["recipient"]);
        ensure!(opened["payload"]["message"] == "private assignment");
        ensure!(
            key.open_bound("orchestrator.message", &"other-owner", &sealed)
                .is_err()
        );
        ensure!(
            key.open_bound("orchestrator.replay", &"owner", &sealed)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn public_wait_and_list_results_seal_every_collaboration_payload() -> Result<()> {
        let key = DeploymentKey::from_bytes([33; 32])?;
        let public = redact(
            &key,
            "owner",
            &json!({"agents":[{"task_name":"/root/worker","last_task_message":"secret task"}],
            "messages":[{"author":"/root/worker","answer":"secret answer"},{"author":"/root","message":"secret followup"}]}),
        )?;
        ensure!(!public.to_string().contains("secret"));
        ensure!(public["messages"][0]["author"] == "/root/worker");
        ensure!(public["agents"][0]["task_name"] == "/root/worker");
        Ok(())
    }
}
