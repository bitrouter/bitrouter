//! Exercise the installed tenant Executions route through real HTTP sockets.
use super::*;
use bitrouter_ai::executions::{State, Submission};
use bitrouter_sdk::gateway::{
    GatewayClient,
    executions::{Error as ExecutionError, Event, Submitted},
};
use futures::StreamExt;

const TEST_ID: &str = "ex_named_receipt";
const PROTOCOL: &str = "chat_completions";

struct ReleaseCommit(crate::tenancy::Service);
impl Drop for ReleaseCommit {
    fn drop(&mut self) {
        self.0.cleanup.release_gate();
    }
}

#[tokio::test]
async fn named_chat_writes_original_terminal_before_committed_receipt() -> Result<()> {
    for streamed in [false, true] {
        let content = if streamed {
            concat!(
                "id: part-1\ndata: {\"id\":\"chatcmpl-native\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"model-a\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hello\"},\"finish_reason\":null}],\"original_extension\":9007199254740993.0}\n\n",
                "data: {\"id\":\"chatcmpl-native\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"model-a\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: {\"id\":\"chatcmpl-native\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"model-a\",\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7,\"total_tokens\":18,\"prompt_tokens_details\":{\"cached_tokens\":3}}}\n\n",
                "id: terminal-1\ndata: [DONE]\n\n",
            ).to_owned()
        } else {
            let mut value = json_response(PROTOCOL, full_usage(PROTOCOL))?;
            value["original_extension"] = json!("native");
            serde_json::to_string(&value)?
        };
        let provider_gate = Arc::new(Semaphore::new(0));
        let mut h = Harness::with_reply(
            PROTOCOL,
            StatusCode::OK,
            content,
            streamed,
            Some(provider_gate.clone()),
        )
        .await?;
        let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
        let request: Submission = serde_json::from_value(json!({
            "spec_version": "executions/1.0.0-beta.1",
            "routing": {"policy":h.revision.revision_id},
            "input":{"protocol":PROTOCOL,"body":h.request}
        }))?;
        let Submitted::Opened(mut stream) = client.put_execution(TEST_ID, &request, None).await?
        else {
            anyhow::bail!("expected first named execution");
        };
        tokio::time::timeout(TIMEOUT, h.received.recv())
            .await?
            .context("provider request")?;
        let receipt_gate = h
            .fixture
            .service
            .cleanup
            .hold(crate::tenancy::transaction::Phase::Committing);
        let commit = ReleaseCommit(h.fixture.service.clone());
        provider_gate.add_permits(1);
        let mut exact = false;
        loop {
            let Some(Ok(Event::Output(frame))) =
                tokio::time::timeout(TIMEOUT, stream.next()).await?
            else {
                anyhow::bail!("missing original output");
            };
            if let bitrouter_ai::executions::OutputData::Json(body) = &frame.data {
                exact |= body.as_json().contains(if streamed {
                    "9007199254740993.0"
                } else {
                    "original_extension"
                });
            }
            if frame.terminal.is_some() {
                ensure!(!streamed || frame.id.as_deref() == Some("terminal-1"));
                break;
            }
        }
        ensure!(exact);
        tokio::time::timeout(TIMEOUT, receipt_gate.entered.notified()).await?;
        drop(commit);
        let Some(Ok(Event::Receipt(receipt))) =
            tokio::time::timeout(TIMEOUT, stream.next()).await?
        else {
            anyhow::bail!("missing durable receipt");
        };
        ensure!(
            receipt.attempts.len() == 1 && receipt.attempts[0].deployment.starts_with("observed1_")
        );
        let usage = receipt.attempts[0]
            .usage
            .as_ref()
            .context("provider usage")?;
        ensure!(usage.uncached_input_tokens == Some(8) && usage.cached_input_tokens == Some(3));
        ensure!(stream.next().await.is_none());
        ensure!(matches!(
            client.put_execution(TEST_ID, &request, None).await?,
            Submitted::Existing
        ));
        let queried = client.get_execution(TEST_ID).await?;
        ensure!(queried.state == State::Succeeded && queried.receipt.as_ref() == Some(&receipt));
        let lifecycle = client.execution_lifecycle(TEST_ID).await?;
        ensure!(
            lifecycle.execution == queried
                && lifecycle.accepted_at.is_some()
                && lifecycle.ended_at.is_some()
        );
        ensure!(client.fence_execution(TEST_ID).await? == queried);
        ensure!(client.fence_execution("preempted").await?.state == State::Fenced);
        let refused = client.put_execution("preempted", &request, None).await;
        ensure!(matches!(refused, Err(ExecutionError::Service(error)) if error.status == 409));
        ensure!(h.calls.load(Ordering::SeqCst) == 1);
        h.fixture.service.shutdown().await?;
    }
    Ok(())
}
