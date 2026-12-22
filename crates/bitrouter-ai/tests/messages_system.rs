#![cfg(feature = "conversion")]

use anyhow::{Result, ensure};
use bitrouter_ai::conversion::protocol::{
    InboundAdapter, OutboundAdapter, chat_completions::ChatCompletionsAdapter,
    messages::MessagesAdapter, responses::ResponsesAdapter,
};
use serde_json::json;

#[test]
fn messages_system_blocks_keep_each_cache_boundary_and_ttl() -> Result<()> {
    for system in [
        json!([
            {"type":"text","text":"stable","cache_control":{"type":"ephemeral","ttl":"1h"}},
            {"type":"text","text":"short-lived","cache_control":{"type":"ephemeral"}},
            {"type":"text","text":"uncached"}
        ]),
        json!([{"type":"text","text":"A"},{"type":"text","text":"B"}]),
        json!([]),
        json!([{"type":"text","text":""}]),
    ] {
        let prompt = MessagesAdapter.parse_request(json!({"model":"fixture","system":system,"messages":[{"role":"user","content":"hello"}]}))?;
        ensure!(MessagesAdapter.render_request(&prompt)?["system"] == system);
        let mut edited = prompt;
        edited.system = Some("replacement".into());
        let rendered = MessagesAdapter.render_request(&edited)?;
        ensure!(!rendered["system"].to_string().contains("stable"));
        ensure!(rendered["system"].to_string().contains("replacement"));
    }
    Ok(())
}

#[test]
fn messages_system_replay_normalizes_implicit_blocks_and_preserves_foreign_empty_behavior()
-> Result<()> {
    let prompt = MessagesAdapter.parse_request(json!({"model":"fixture","system":[{"text":"implicit","cache_control":{"type":"ephemeral"}}],"messages":[{"role":"user","content":"hello"}]}))?;
    ensure!(MessagesAdapter.render_request(&prompt)?["system"][0]["type"] == "text");
    for system in [json!(""), json!([]), json!([{"type":"text","text":""}])] {
        let prompt = MessagesAdapter.parse_request(json!({"model":"fixture","system":system,"messages":[{"role":"user","content":"hello"}]}))?;
        ensure!(prompt.system.is_none());
        ensure!(ChatCompletionsAdapter.render_request(&prompt)?["messages"][0]["role"] == "user");
        ensure!(
            ResponsesAdapter
                .render_request(&prompt)?
                .get("instructions")
                .is_none()
        );
    }
    Ok(())
}
