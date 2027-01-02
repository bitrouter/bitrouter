# Model-only routing

`bitrouter/auto` addresses a configured router named `auto`. Other named
routers use `bitrouter/<id>`. Select a configured name before sending traffic.

Start with a saved `bitrouter.yaml`. Use `bitrouter init` to create one if
needed, then choose model selectors from `bitrouter models`.

```bash
bitrouter policy init auto --router auto \
  --strong provider:strong-model --economy provider:economy-model
bitrouter policy check --config bitrouter.yaml
bitrouter policy show auto --disk --config bitrouter.yaml
bitrouter serve --config bitrouter.yaml
```

Initialization saves `policy.yaml` and a router binding and reports
`config_activation: saved_only`.
Explicitly reload or start the daemon before using that saved configuration.
A missing configured source fails validation.

In the shipped auto-router template, `strong` remains the default. The
`balanced` and `economy` tiers use OpenRouter and require its own credential.
Replace old `bitrouter:` model pins in saved policies with configured provider
selectors and recheck the policy before reloading.

## Source and execution

The portable document has `spec_version: policy/1.0.0-beta.1` and named
`policies`. Every tier is `{model, effort?}`. A target effort replaces caller
effort. Omission preserves caller effort. Requests retain all admitted
context. Tool-bearing requests use the source's explicit tool-safe tier rules.

Classified routes use typed `RouteClass` keys in `task-family|next-step|risk`
form and require the exact `classifier_digest` for the configured classifier. Missing or low-confidence
classifications abstain to the default. The optional classifier uses the same
OpenAI Decisions wire as the public API:

```yaml
decision_model:
  model: gpt-6-luna
  base_url: https://api.openai.com/v1
  api_key_env: OPENAI_API_KEY
```

Omit both connection fields to use the OpenAI pair shown. To override either,
explicitly set both `base_url` and `api_key_env`, even when one equals its default.
Partial bindings fail at startup before reading a credential or dispatching.
A custom base must include its API prefix and implement the Decisions contract;
the executor appends `/decisions`. Internal classifier calls disable redirects
and HTTP-client retries, including HTTP/2 protocol nacks.
System One/TypeSafe is retired. Replace old model, endpoint
and credential settings explicitly; a URL alone does not translate protocols.
The classifier rubric commitment is now version 2. Policies pinning the prior
digest need an explicit source update and activation. Changing backend
configuration requires restart.

Router bindings select literal policy names. Different names in one source
are independent policies.

## Inspect and update

`policy status` and `policy show [name]` default to the selected instance's
active state. Use `--disk` or `--view disk` for saved source, including offline
inspection. An unavailable instance never silently becomes a disk read.
`show` returns the complete resubmittable document in `source`, with view,
availability, source digest and router bindings in the surrounding report.

```bash
bitrouter policy diff policy.yaml candidate.yaml
bitrouter policy publish candidate.yaml --expected-digest <current-source-digest> --config bitrouter.yaml
bitrouter policy rollback <previous-source-digest> --expected-digest <current-source-digest> --config bitrouter.yaml
bitrouter policy reload --config bitrouter.yaml
```

CAS is an explicit argument, never inferred from document contents. Updates
atomically replace source and reload a reachable daemon. A rejected reload
restores the prior current-format source with CAS and reloads it. Concurrent
changes are preserved and reported. Local updates use file/process authority;
service activation separately requires authentication, scopes, and CAS.

[Evaluation and explicit updates](workflow-optimization.md) describes the
client-driven evaluation workflow. Evaluation facts and drafts never activate
source changes automatically. ACL files are separate and use
`bitrouter access-policy create`, `access_policy.dir` in `bitrouter.yaml`, then
`bitrouter key sign --policy`. A key whose policy is not loaded gets 403. See
[access policies](../../../docs/operations.md#limit-what-a-key-can-use).
