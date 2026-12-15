#![cfg(feature = "conversion")]

use anyhow::{Context, Result, ensure};
use bitrouter_ai::conversion::protocol::responses::{
    assistant_turn_commitment, extend_causal_prefix,
};
use bitrouter_ai::conversion::protocol::{inbound_adapter_for, outbound_adapter_for};
use bitrouter_ai::types::{ApiProtocol, Content, Message, ProviderMetadata, Role};
use serde_json::json;

#[test]
fn native_openai_family_history_preserves_developer_role() -> Result<()> {
    for source in [ApiProtocol::ChatCompletions, ApiProtocol::Responses] {
        let request = if source == ApiProtocol::ChatCompletions {
            json!({
                "model":"fixture",
                "messages":[
                    {"role":"developer","content":"Use concise answers"},
                    {"role":"user","content":"Hello"}
                ]
            })
        } else {
            json!({
                "model":"fixture",
                "input":[
                    {"role":"developer","content":"Use concise answers"},
                    {"role":"user","content":"Hello"}
                ]
            })
        };
        let prompt = inbound_adapter_for(&source)
            .context("missing source codec")?
            .parse_request(request)?;
        ensure!(prompt.messages[0].role == Role::Developer);
        ensure!(prompt.system.is_none());
        for target in [ApiProtocol::ChatCompletions, ApiProtocol::Responses] {
            let wire = outbound_adapter_for(&target)
                .context("missing target codec")?
                .render_request(&prompt)?;
            let messages = if target == ApiProtocol::Responses {
                &wire["input"]
            } else {
                &wire["messages"]
            };
            ensure!(messages[0]["role"] == "developer");
        }
        ensure!(
            outbound_adapter_for(&ApiProtocol::Messages)
                .context("missing Messages codec")?
                .render_request(&prompt)
                .is_err()
        );
    }
    Ok(())
}

#[test]
fn causal_commitment_distinguishes_system_and_developer() -> Result<()> {
    let delivered = assistant_turn_commitment(&[Content::Text {
        text: "Answer".into(),
        provider_metadata: ProviderMetadata::new(),
    }])
    .context("missing delivered commitment")?;
    let user = Message::text(Role::User, "Hello");
    let system = extend_causal_prefix(
        None,
        &[Message::text(Role::System, "Instruction"), user.clone()],
        &delivered,
    )
    .context("missing system commitment")?;
    let developer = extend_causal_prefix(
        None,
        &[Message::text(Role::Developer, "Instruction"), user],
        &delivered,
    )
    .context("missing developer commitment")?;
    ensure!(system != developer);
    Ok(())
}
