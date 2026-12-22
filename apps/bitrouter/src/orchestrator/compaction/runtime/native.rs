//! Native threshold requests pause at compaction so the same atomic publisher
//! can retain protected/recent turns before scheduling the task continuation.
use super::*;

impl Runtime {
    pub(super) async fn native_threshold_step(
        &self,
        model: &dyn Model,
        job: CompactJob<'_>,
        stream: Option<mpsc::Sender<Value>>,
    ) -> Result<(Option<Value>, Vec<Value>)> {
        let CompactJob {
            state,
            name,
            task,
            before: selected,
            threshold,
            mode,
            events,
            cancel,
        } = job;
        let mut request = task.clone();
        let action = Action::Threshold(threshold);
        loop {
            ensure!(!cancel.is_cancelled(), "response cancelled");
            let before = model.prepare_native(request.clone(), action).await?;
            ensure!(
                before.target == selected.target
                    && before.backend == selected.backend
                    && before.input_tokens <= before.safe_input,
                "compaction_summary_admission_failed"
            );
            let (planned, source_id, plan_id, fork) = {
                let run = state
                    .lock()
                    .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
                let agent = run.agents.get(name).context("missing agent")?;
                require_affinity(&agent.history, &agent.memory, &before)?;
                let source_id = source(&agent.history, &agent.memory)?;
                let plan_id = format!("{source_id}:{}", before.body);
                ensure!(
                    !agent.memory.failed_plans.contains(&plan_id),
                    "compaction_no_progress: source/target already attempted"
                );
                let planned = plan(&agent.history, &agent.memory);
                if before.input_tokens >= threshold {
                    planned
                        .as_ref()
                        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
                }
                (planned.ok(), source_id, plan_id, agent.history.clone())
            };
            let child = self.reserve_context_child(state, name, &before, mode, false)?;
            request["__orchestrator_request_id"] = json!(child);
            let outcome = model
                .send_native_prepared(request.clone(), before.clone(), action, stream.clone())
                .await;
            self.observe_context_child(state, name, &child, &outcome)?;
            ensure!(
                outcome.certainty == Certainty::Observed,
                "recovery_required: native threshold completion unconfirmed"
            );
            let response = outcome.response?;
            let native: Reply =
                serde_json::from_value(response["__orchestrator_native_compaction"].clone())?;
            ensure!(
                !native.unsupported_content,
                "compaction_unexpected_native_output"
            );
            if native.blocks.is_empty() && native.stop_reason != "compaction" {
                // The API did not reach the threshold. This is the task result,
                // not a request to generate the task a second time.
                return Ok((Some(response), fork));
            }
            {
                let mut run = state
                    .lock()
                    .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
                aggregate_usage(&mut run, &response);
                run.agents
                    .get_mut(name)
                    .context("missing agent")?
                    .memory
                    .failed_plans
                    .insert(plan_id);
                if let Some(operation) = run.context.children.get_mut(&child) {
                    operation.summary = true;
                }
                self.persist(&run)?;
            }
            let memory = native.memory(Kind::Threshold, Some(threshold))?.item();
            ensure!(
                serde_json::to_vec(&memory)?.len() <= self.config.max_state_bytes / 4,
                "compaction_summary_empty_or_oversize"
            );
            let plan = planned.context("compaction_no_progress: no safe old prefix")?;
            let mut history = plan.protected.clone();
            history.push(memory.clone());
            history.extend(plan.suffix.clone());
            let mut next = request.clone();
            next["input"] = json!(history);
            let after = model.prepare_native(next.clone(), action).await?;
            ensure!(
                after.target == before.target
                    && after.output_tokens == before.output_tokens
                    && after.safe_input == before.safe_input
                    && after.input_tokens < before.input_tokens
                    && after.input_tokens < threshold
                    && after.input_tokens <= after.safe_input,
                "compaction_no_progress"
            );
            self.install_compaction(Install {
                state,
                name,
                child,
                source_id,
                plan,
                history,
                memory,
                mode,
                before: &before,
                after: &after,
                events,
                cancel,
            })
            .await?;
            request = next;
        }
    }
}
