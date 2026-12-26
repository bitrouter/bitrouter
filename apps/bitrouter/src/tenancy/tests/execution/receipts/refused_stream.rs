//! A provider event the caller's encoder refuses ends that execution only.
use super::*;
use bitrouter_ai::tenancy::execution::{Outcome, ReceiptState};
use futures::StreamExt;

fn item(id: &str, kind: &str, fields: Value) -> Value {
    let mut item = json!({"id":id,"type":kind});
    if let (Some(item), Value::Object(fields)) = (item.as_object_mut(), fields) {
        item.extend(fields);
    }
    item
}

/// A Responses stream whose reasoning item completes, optionally unopened.
fn events(opened: bool) -> Vec<Value> {
    let reasoning = item(
        "rs",
        "reasoning",
        json!({"summary":[],"encrypted_content":"sealed"}),
    );
    let message = item(
        "msg",
        "message",
        json!({"role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":"yes","annotations":[]}]}),
    );
    let mut events =
        vec![json!({"type":"response.created","response":{"id":"resp","status":"in_progress"}})];
    if opened {
        events.push(json!({"type":"response.output_item.added","output_index":0,
            "item":item("rs","reasoning",json!({"summary":[]}))}));
    }
    events.extend([
        json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
        json!({"type":"response.output_text.delta","output_index":1,"item_id":"msg","delta":"yes"}),
        json!({"type":"response.completed","response":{"id":"resp","status":"completed",
            "model":"m","output":[reasoning,message],
            "usage":{"input_tokens":4,"output_tokens":1,"total_tokens":5}}}),
    ]);
    events
}

#[tokio::test]
async fn an_event_the_encoder_refuses_does_not_close_tenant_dispatch() -> Result<()> {
    // The provider either has more output than the bounded handoffs hold, or
    // stays open and silent. Its live attempt must not outlast the refusal.
    for silent in [false, true] {
        let sent = AtomicUsize::new(0);
        let script: Script = Arc::new(move || {
            let malformed = sent.fetch_add(1, Ordering::SeqCst) == 0;
            let mut events = events(!malformed);
            if malformed && silent {
                events.truncate(2);
            }
            let wire: String = events
                .iter()
                .map(|event| format!("data: {event}\n\n"))
                .collect();
            let wire = futures::stream::iter([Ok::<_, std::io::Error>(wire)]);
            if malformed && silent {
                axum::body::Body::from_stream(wire.chain(futures::stream::pending()))
            } else {
                axum::body::Body::from_stream(wire)
            }
        });
        let harness = Harness::scripted("responses", script, None, None).await?;
        let client = Harness::client(false)?;

        // The client timeout is far below the 30-second settlement budget.
        let refused = harness.send(&client).send().await?;
        ensure!(refused.status() == StatusCode::OK);
        let id = execution_id(&refused)?;
        let body = refused.text().await?;
        ensure!(
            body.contains("response.failed") && body.contains("upstream_invalid_response"),
            "silent={silent}: {body}"
        );
        // The abandoned provider response stays unresolved, as after a disconnect.
        let receipt = harness.receipt(&client, &id).await?;
        ensure!(
            receipt.outcome == Outcome::Failed
                && receipt.state == ReceiptState::Unknown
                && receipt.attempts.len() == 1
                && receipt.attempts[0].outcome == Outcome::Unknown,
            "silent={silent}: {receipt:?}"
        );

        let next = harness.send(&client).send().await?;
        ensure!(
            next.status() == StatusCode::OK,
            "silent={silent}: {}",
            next.status()
        );
        let id = execution_id(&next)?;
        let body = next.text().await?;
        ensure!(body.contains("response.completed"), "{body}");
        let receipt = harness.receipt(&client, &id).await?;
        ensure!(receipt.outcome == Outcome::Completed);
        ensure!(harness.calls.load(Ordering::SeqCst) == 2);
        harness.fixture.service.shutdown().await?;
    }
    Ok(())
}
