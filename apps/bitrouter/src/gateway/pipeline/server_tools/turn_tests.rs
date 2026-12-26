//! Turns that end the tool loop or shape the next one: forced tool choices,
//! the round budget, truncation and mixed turns. Each case runs the
//! non-streaming and the streaming loop over the same script; the
//! non-streaming response holds what the stream shows.

use super::*;
use crate::gateway::model::stream::collect::collect_generate;
use crate::gateway::pipeline::server_tools::approval::ApprovalPolicy;
use bitrouter_ai::types::ToolChoice;

/// A scripted upstream turn: its content and finish.
type Turn = (Vec<Content>, FinishReason);

/// `content` as an upstream streams it: text and calls in order, then the
/// finish.
fn streamed((content, finish): &Turn) -> Vec<StreamPart> {
    let mut parts: Vec<StreamPart> = content
        .iter()
        .filter_map(|block| match block {
            Content::Text { text, .. } => Some(StreamPart::TextDelta { text: text.clone() }),
            Content::ToolCall {
                id,
                name,
                arguments,
                provider_metadata,
                ..
            } => Some(StreamPart::ToolCallDelta {
                id: id.clone(),
                name: Some(name.clone()),
                arguments: arguments.clone(),
                provider_metadata: provider_metadata.clone(),
            }),
            _ => None,
        })
        .collect();
    parts.push(StreamPart::Finish {
        reason: finish.clone(),
    });
    parts
}

/// What a client of either loop received for one script, and the prompts
/// each loop sent upstream.
struct Both {
    /// The non-streaming content and finish.
    json: (Vec<Content>, Option<FinishReason>),
    /// The stream, collected into content and a finish.
    stream: (Vec<Content>, Option<FinishReason>),
    json_prompts: Vec<Prompt>,
    stream_prompts: Vec<Prompt>,
}

/// Run `turns` through a non-streaming and a streaming loop from `make`.
async fn both(
    make: impl Fn() -> ServerToolLoop,
    base: &Prompt,
    turns: &[Turn],
) -> anyhow::Result<Both> {
    let upstream = Scripted::new(
        turns
            .iter()
            .map(|(content, finish)| turn(content.clone(), finish.clone()))
            .collect(),
    );
    let outcome = make()
        .run_with_provenance(base, &context(), &upstream)
        .await?;
    let generation = outcome
        .result
        .result
        .generation()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no generation"))?;
    let (parts, stream_prompts) =
        stream_turns_for(make(), base, turns.iter().map(streamed).collect()).await?;
    let collected =
        collect_generate::<_, BitrouterError>(futures::stream::iter(parts.into_iter().map(Ok)))
            .await?;
    Ok(Both {
        json: (generation.content, generation.finish_reason),
        stream: (collected.content, collected.finish_reason),
        json_prompts: upstream.prompts(),
        stream_prompts,
    })
}

/// Each block as a short label: text, `call <id>` or `result <id>`.
fn shape(content: &[Content]) -> Vec<String> {
    content
        .iter()
        .map(|block| match block {
            Content::Text { text, .. } => text.clone(),
            Content::ToolCall { id, .. } => format!("call {id}"),
            Content::ToolResult { call_id, .. } => format!("result {call_id}"),
            other => format!("{other:?}"),
        })
        .collect()
}

fn shell(id: &str) -> Content {
    call(id, "shell", shell_call_metadata())
}

fn plain(id: &str, name: &str) -> Content {
    call(id, name, ProviderMetadata::new())
}

/// A request whose client declares its own `lookup` tool.
fn with_client_tool() -> Prompt {
    let mut base = prompt();
    base.tools.push(function("lookup"));
    base
}

/// [`NativeShell`] whose calls all fail.
struct BrokenShell;

#[async_trait]
impl RouterToolset for BrokenShell {
    async fn list_tools(&self, ctx: &ToolContext) -> Result<Vec<Tool>> {
        NativeShell.list_tools(ctx).await
    }
    async fn call_tool(
        &self,
        name: &str,
        args: &str,
        ctx: &ToolContext,
    ) -> Result<ToolResultOutput> {
        NativeShell.call_tool(name, args, ctx).await
    }
    fn owns(&self, name: &str) -> bool {
        NativeShell.owns(name)
    }
    fn owns_call(&self, name: &str, provider_metadata: &ProviderMetadata) -> bool {
        NativeShell.owns_call(name, provider_metadata)
    }
    async fn execute(&self, _call: &RouterCall, _ctx: &ToolContext) -> Result<ToolExecution> {
        Err(BitrouterError::internal("the shell is broken"))
    }
    fn render_call(&self, call: &RouterCall, ctx: &ToolContext) -> Option<Vec<RenderedItem>> {
        NativeShell.render_call(call, ctx)
    }
    fn render_result(
        &self,
        call: &RouterCall,
        execution: &ToolExecution,
        ctx: &ToolContext,
    ) -> Vec<RenderedItem> {
        NativeShell.render_result(call, execution, ctx)
    }
}

/// Approves no call.
struct DenyAll;

#[async_trait]
impl ApprovalPolicy for DenyAll {
    async fn allow(&self, _call: &RouterCall, _caller: &CallerContext) -> bool {
        false
    }
}

/// A forced choice is met by the round that ran the router's calls, so the
/// next turn lets the model answer. A choice of a client tool stays.
#[tokio::test]
async fn a_forced_tool_choice_holds_for_the_first_turn_only() -> TestResult {
    let lookup = ToolChoice::Tool {
        name: "lookup".into(),
    };
    for (choice, after) in [
        (ToolChoice::Required, ToolChoice::Auto),
        (
            ToolChoice::Tool {
                name: "search".into(),
            },
            ToolChoice::Auto,
        ),
        (lookup.clone(), lookup),
    ] {
        let mut base = with_client_tool();
        base.tool_choice = Some(choice.clone());
        let timed = Arc::new(Timed::new(vec!["search"], Duration::ZERO));
        let make = || {
            tool_loop(
                vec![Arc::new(timed.clone())],
                ServerToolLoopConfig::default(),
            )
        };
        let both = both(
            make,
            &base,
            &[
                (vec![plain("c1", "search")], FinishReason::ToolCalls),
                (vec![text("done")], FinishReason::Stop),
            ],
        )
        .await?;
        for prompts in [&both.json_prompts, &both.stream_prompts] {
            let choices: Vec<Option<ToolChoice>> = prompts
                .iter()
                .map(|prompt| prompt.tool_choice.clone())
                .collect();
            assert_eq!(
                choices,
                [Some(choice.clone()), Some(after.clone())],
                "{choice:?}"
            );
        }
    }
    Ok(())
}

/// The budget of a long round, such as a sandbox's, still applies to a later
/// round of a tool with the loop's shorter budget.
#[tokio::test]
async fn the_largest_round_budget_so_far_applies() -> TestResult {
    let config = ServerToolLoopConfig {
        total_budget: Duration::from_millis(100),
        ..ServerToolLoopConfig::default()
    };
    let mut long = Timed::new(vec!["long"], Duration::from_millis(150));
    long.limits = ToolLimits {
        tool_timeout: Some(Duration::from_secs(5)),
        total_budget: Some(Duration::from_secs(60)),
    };
    let long = Arc::new(long);
    let short = Arc::new(Timed::new(vec!["short"], Duration::ZERO));
    let make = || {
        tool_loop(
            vec![Arc::new(long.clone()), Arc::new(short.clone())],
            config.clone(),
        )
    };
    let both = both(
        make,
        &prompt(),
        &[
            (vec![plain("c1", "long")], FinishReason::ToolCalls),
            (vec![plain("c2", "short")], FinishReason::ToolCalls),
            (vec![text("done")], FinishReason::Stop),
        ],
    )
    .await?;
    assert_eq!(both.json, (vec![text("done")], Some(FinishReason::Stop)));
    assert_eq!(both.stream.1, Some(FinishReason::Stop));
    assert_eq!(both.json_prompts.len(), 3);
    assert_eq!(both.stream_prompts.len(), 3);
    Ok(())
}

/// A truncated response holds every round the client saw once, and no call
/// without its result, as the stream does.
#[tokio::test]
async fn a_truncated_response_holds_what_the_stream_shows() -> TestResult {
    // The iteration cap: the second turn's call never runs.
    let capped = ServerToolLoopConfig {
        max_iterations: 1,
        ..ServerToolLoopConfig::default()
    };
    let both_capped = both(
        || tool_loop(vec![Arc::new(NativeShell)], capped.clone()),
        &prompt(),
        &[
            (vec![text("first"), shell("c1")], FinishReason::ToolCalls),
            (vec![text("second"), shell("c2")], FinishReason::ToolCalls),
        ],
    )
    .await?;
    assert_eq!(both_capped.json, both_capped.stream);
    assert_eq!(
        shape(&both_capped.json.0),
        ["first", "call hosted-c1", "result hosted-c1", "second"]
    );
    assert_eq!(
        both_capped.json.1,
        Some(FinishReason::Other("max_tool_iterations".into()))
    );

    // The error cap: the failed round shows once.
    let failing = ServerToolLoopConfig {
        max_consecutive_errors: 1,
        ..ServerToolLoopConfig::default()
    };
    let both_failed = both(
        || tool_loop(vec![Arc::new(BrokenShell)], failing.clone()),
        &prompt(),
        &[(vec![text("first"), shell("c1")], FinishReason::ToolCalls)],
    )
    .await?;
    assert_eq!(both_failed.json, both_failed.stream);
    assert_eq!(
        shape(&both_failed.json.0),
        ["first", "call hosted-c1", "result hosted-c1"]
    );
    assert_eq!(
        both_failed.json.1,
        Some(FinishReason::Other("tool_errors".into()))
    );

    // A default router round stays out, and the call the cap stopped is
    // dropped too.
    let timed = Arc::new(Timed::new(vec!["search"], Duration::ZERO));
    let upstream = Scripted::new(vec![
        turn(vec![plain("c1", "search")], FinishReason::ToolCalls),
        turn(
            vec![text("second"), plain("c2", "search")],
            FinishReason::ToolCalls,
        ),
    ]);
    let outcome = tool_loop(vec![Arc::new(timed.clone())], capped)
        .run_with_provenance(&prompt(), &context(), &upstream)
        .await?;
    assert_eq!(content(&outcome.result), [text("second")]);
    Ok(())
}

/// A turn whose finish forbids running tools, as `length` does, runs nothing
/// and returns without the router's calls, which the client never declared:
/// a raw `shell` call or a default router call. The client's own calls and
/// the turn's text stay.
#[tokio::test]
async fn a_turn_cut_short_returns_without_the_routers_calls() -> TestResult {
    let timed = Arc::new(Timed::new(vec!["search"], Duration::ZERO));
    for (calls, expected) in [
        (vec![shell("c1")], vec!["cut"]),
        (vec![plain("c2", "search")], vec!["cut"]),
        (
            vec![shell("c1"), plain("c3", "lookup"), plain("c2", "search")],
            vec!["cut", "call c3"],
        ),
    ] {
        let mut content = vec![text("cut")];
        content.extend(calls);
        let both = both(
            || {
                tool_loop(
                    vec![Arc::new(NativeShell), Arc::new(timed.clone())],
                    ServerToolLoopConfig::default(),
                )
            },
            &with_client_tool(),
            &[(content, FinishReason::Length)],
        )
        .await?;
        assert_eq!(both.json, both.stream);
        assert_eq!(shape(&both.json.0), expected);
        assert_eq!(both.json.1, Some(FinishReason::Length));
        assert_eq!(both.json_prompts.len(), 1);
        assert_eq!(both.stream_prompts.len(), 1);
    }
    assert!(timed.events().is_empty());
    Ok(())
}

/// In a turn that mixes client calls with calls the router renders, the
/// router's calls run and show as hosted items, and only the client's calls
/// return to the client, in the turn's order.
#[tokio::test]
async fn a_mixed_turn_runs_its_rendered_calls_then_hands_back_the_client_calls() -> TestResult {
    for (calls, expected) in [
        (
            vec![shell("c1"), plain("c2", "lookup")],
            ["running", "call hosted-c1", "call c2", "result hosted-c1"],
        ),
        (
            vec![plain("c2", "lookup"), shell("c1")],
            ["running", "call c2", "call hosted-c1", "result hosted-c1"],
        ),
    ] {
        let mut content = vec![text("running")];
        content.extend(calls);
        let both = both(
            || tool_loop(vec![Arc::new(NativeShell)], ServerToolLoopConfig::default()),
            &with_client_tool(),
            &[(content, FinishReason::ToolCalls)],
        )
        .await?;
        assert_eq!(both.json, both.stream);
        assert_eq!(shape(&both.json.0), expected);
        assert_eq!(both.json.1, Some(FinishReason::ToolCalls));
        assert!(
            both.json.0.iter().any(|block| matches!(block,
                Content::ToolResult { output: ToolResultOutput::Json { value }, .. }
                    if value[0]["stdout"] == "ran \"ls\"")),
            "{:?}",
            both.json.0
        );
        assert!(
            both.json.0.contains(&plain("c2", "lookup")),
            "the client call returns unchanged: {:?}",
            both.json.0
        );
        assert_eq!(both.json_prompts.len(), 1);
        assert_eq!(both.stream_prompts.len(), 1);
    }
    Ok(())
}

/// A denied call of a mixed turn shows its failed result, and the client's
/// calls still return.
#[tokio::test]
async fn a_denied_call_of_a_mixed_turn_still_hands_back_the_client_calls() -> TestResult {
    let both = both(
        || {
            ServerToolLoop::new(
                ToolsetRegistry::new(vec![Arc::new(NativeShell)]),
                ServerToolLoopConfig::default(),
                Arc::new(DenyAll),
            )
        },
        &with_client_tool(),
        &[(
            vec![text("running"), shell("c1"), plain("c2", "lookup")],
            FinishReason::ToolCalls,
        )],
    )
    .await?;
    assert_eq!(both.json, both.stream);
    assert_eq!(
        shape(&both.json.0),
        ["running", "call hosted-c1", "call c2", "result hosted-c1"]
    );
    assert!(
        matches!(
            &both.json.0[3],
            Content::ToolResult {
                output: ToolResultOutput::ExecutionDenied { .. },
                ..
            }
        ),
        "{:?}",
        both.json.0
    );
    assert_eq!(both.json.1, Some(FinishReason::ToolCalls));
    Ok(())
}

/// A mixed turn with a router call that has no rendering returns whole, as
/// before: nothing runs.
#[tokio::test]
async fn a_mixed_turn_with_a_default_router_call_returns_whole() -> TestResult {
    let timed = Arc::new(Timed::new(vec!["search"], Duration::ZERO));
    let content = vec![shell("c1"), plain("c2", "search"), plain("c3", "lookup")];
    let both = both(
        || {
            tool_loop(
                vec![Arc::new(NativeShell), Arc::new(timed.clone())],
                ServerToolLoopConfig::default(),
            )
        },
        &with_client_tool(),
        &[(content.clone(), FinishReason::ToolCalls)],
    )
    .await?;
    assert_eq!(both.json, (content.clone(), Some(FinishReason::ToolCalls)));
    assert_eq!(both.stream, both.json);
    assert!(timed.events().is_empty());
    Ok(())
}
