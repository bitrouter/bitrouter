use super::*;

fn processed(input: &[Value], output: &[Value]) -> Processed {
    Processed {
        response_id: "resp".into(),
        model: "model".into(),
        input: input.iter().map(digest).collect(),
        output: output.to_vec(),
    }
}

fn sent(processed: Processed, items: &[Value]) -> Option<usize> {
    processed.extend("model", items).map(|next| next.sent)
}

#[test]
fn continuation_requires_the_same_context() {
    let user = json!({"type": "message", "role": "user", "content": "hi"});
    let next = json!({"type": "message", "role": "user", "content": "next"});
    let answer = json!({"type": "message", "id": "msg", "role": "assistant", "status": "completed",
        "content": [{"type": "output_text", "text": "yes", "annotations": []}]});
    let replay = json!({"type": "message", "role": "assistant",
        "content": [{"type": "output_text", "text": "yes"}]});
    let call = json!({"type": "function_call", "id": "fc", "call_id": "c", "name": "f",
        "arguments": "{\"a\": 1}"});
    let called = |arguments: &str| json!({"type": "function_call", "call_id": "c", "name": "f", "arguments": arguments});
    let input = [user.clone()];

    let last = || processed(&input, std::slice::from_ref(&answer));
    assert_eq!(
        sent(last(), &[user.clone(), replay.clone(), next.clone()]),
        Some(2)
    );
    assert_eq!(sent(last(), &[user.clone(), replay.clone()]), Some(2));
    assert_eq!(sent(last(), &[user.clone(), next.clone()]), None);
    assert_eq!(sent(last(), &[next.clone(), replay.clone()]), None);
    assert_eq!(sent(last(), &[]), None);
    assert!(last().extend("other", &[user.clone(), replay]).is_none());

    let last = || processed(&input, std::slice::from_ref(&call));
    assert_eq!(sent(last(), &[user.clone(), called("{\"a\":1}")]), Some(2));
    assert_eq!(sent(last(), &[user.clone(), called("{\"a\":2}")]), None);
    let mut extended = called("{\"a\":1}");
    extended["namespace"] = "n".into();
    assert_eq!(sent(last(), &[user, extended]), None);
}

#[test]
fn only_unreadable_reasoning_may_be_missing() {
    let next = json!({"type": "message", "role": "user", "content": "next"});
    let items = std::slice::from_ref(&next);
    let private = json!({"type": "reasoning", "id": "rs", "summary": []});
    assert_eq!(sent(processed(&[], &[private]), items), Some(0));
    let encrypted =
        json!({"type": "reasoning", "id": "rs", "summary": [], "encrypted_content": "x"});
    assert_eq!(
        sent(processed(&[], std::slice::from_ref(&encrypted)), items),
        None
    );
    assert_eq!(
        sent(
            processed(&[], std::slice::from_ref(&encrypted)),
            &[encrypted.clone(), next]
        ),
        Some(1)
    );
}

#[test]
fn connection_belongs_to_one_credential() -> anyhow::Result<()> {
    let client = reqwest::Client::new();
    let request = |id: &str, key: &str| {
        client
            .post("https://api.openai.com/v1/responses")
            .bearer_auth(key)
            .header("x-bitrouter-request-id", id)
            .build()
    };
    let key = connection_key(&request("a", "one")?);
    assert_eq!(key, connection_key(&request("b", "one")?));
    assert_ne!(key, connection_key(&request("a", "two")?));
    Ok(())
}
