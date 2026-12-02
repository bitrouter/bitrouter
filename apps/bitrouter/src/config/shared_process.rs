//! Read-once startup inputs, before daemon or home discovery.

use anyhow::{Context, Result, ensure};
use tokio::io::AsyncReadExt as _;

mod probe;

use crate::paths::ConfigSource;

const MAX_SELECTED_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) struct LocalInput {
    pub config: super::Config,
    pub document: serde_json::Value,
}

pub(crate) enum Selection {
    Local(Option<Box<LocalInput>>),
}

/// Keep the validated startup inputs for use during assembly.
pub(crate) async fn select(source: &ConfigSource) -> Result<Selection> {
    let ConfigSource::File(path) = source else {
        return Ok(Selection::Local(None));
    };
    let file = tokio::fs::File::open(path)
        .await
        .context("opening selected gateway configuration")?;
    let text = read_selected(file).await?;
    parse_local(&text, super::env_lookup)
}

async fn read_selected(reader: impl tokio::io::AsyncRead + Unpin) -> Result<String> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_SELECTED_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .context("reading selected gateway configuration")?;
    ensure!(
        bytes.len() as u64 <= MAX_SELECTED_BYTES,
        "selected gateway configuration exceeds 16 MiB"
    );
    String::from_utf8(bytes).context("gateway configuration is not UTF-8")
}

#[cfg(test)]
fn parse_with(text: &str, lookup: impl Fn(&str) -> Option<String>) -> Result<Selection> {
    parse_local(text, lookup)
}

fn parse_local(text: &str, lookup: impl Fn(&str) -> Option<String>) -> Result<Selection> {
    if selects_shared(text)? {
        anyhow::bail!("gateway_state.mode=shared was removed; use a single-instance configuration");
    }
    local_input(text, lookup).map(|input| Selection::Local(Some(Box::new(input))))
}

/// Inspect only syntax and literal mode, without consulting the environment.
fn selects_shared(text: &str) -> Result<bool> {
    // Existing local YAML substitutes before parsing, including unquoted flow
    // values such as {listen: ${LISTEN}}. A structural probe can mask those
    // tokens without consulting their environment or changing the local input.
    let references = std::cell::RefCell::new(std::collections::HashMap::new());
    let prefix = format!("BRPROBE_{}_", uuid::Uuid::new_v4().simple());
    let probe = super::substitute_with(text, |name| {
        let mut references = references.borrow_mut();
        let token = format!("{prefix}{}", references.len());
        Some(references.entry(name.to_owned()).or_insert(token).clone())
    })
    .map_err(|_| anyhow::anyhow!("invalid selected gateway environment reference"))?;
    // Stable tokens preserve YAML anchors and aliases. A missing variable with
    // different fallbacks can produce distinct real keys but identical probe
    // keys. Only synthetic probe-key collisions are tolerated; literal duplicate
    // selectors must fail before looking up any real environment values.
    let probe = probe::parse(&probe, &prefix)
        .map_err(|_| anyhow::anyhow!("invalid selected gateway configuration"))?;
    ensure!(
        probe.is_object(),
        "gateway mode must be selected by a YAML mapping"
    );
    ensure!(
        probe
            .as_object()
            .is_none_or(|fields| fields.keys().all(|key| !references
                .borrow()
                .values()
                .any(|token| key.contains(token)))),
        "gateway process field names cannot be environment references"
    );
    if let Some(state) = probe.get("gateway_state") {
        ensure!(
            state.is_object() && state.get("mode").is_some_and(serde_json::Value::is_string),
            "gateway_state must explicitly select a literal mode"
        );
    }
    match probe
        .pointer("/gateway_state/mode")
        .and_then(|mode| mode.as_str())
    {
        None | Some("local") => Ok(false),
        Some("shared") => Ok(true),
        Some(_) => anyhow::bail!("gateway_state.mode must be the literal local"),
    }
}

fn local_input(text: &str, lookup: impl Fn(&str) -> Option<String>) -> Result<LocalInput> {
    let resolved = super::substitute_with(text, lookup)?;
    ensure!(
        resolved.len() as u64 <= MAX_SELECTED_BYTES,
        "expanded local configuration exceeds 16 MiB"
    );
    let document: serde_json::Value = serde_saphyr::from_str(&resolved)
        .map_err(|_| anyhow::anyhow!("invalid expanded local configuration"))?;
    if let Some(state) = document.get("gateway_state") {
        ensure!(
            state.get("mode").and_then(serde_json::Value::as_str) == Some("local"),
            "environment substitution must preserve local gateway mode"
        );
    }
    Ok(LocalInput {
        config: super::parse_resolved(&resolved)?,
        document,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_flow_interpolation_keeps_the_existing_parser_contract() -> Result<()> {
        let text = "server: {listen: ${LISTEN}}";
        assert!(matches!(
            parse_with(text, |_| Some("127.0.0.1:4356".into()))?,
            Selection::Local(_)
        ));
        let local = crate::config::parse_with(text, |_| Some("127.0.0.1:4356".into()))?;
        assert_eq!(local.server.listen, "127.0.0.1:4356");
        for text in [
            "${DOCUMENT}",
            "gateway_state: ${STATE}",
            "gateway_state: {mode: ${MODE}}",
        ] {
            assert!(parse_with(text, |_| None).is_err());
        }
        Ok(())
    }

    #[test]
    fn expanded_local_values_cannot_inject_shared_mode() -> Result<()> {
        let text =
            "database: {url: 'postgres://localhost/fixture'}\nserver:\n  listen: ${LISTEN}\n";
        let injected = "127.0.0.1:4356\ngateway_state:\n  mode: shared\n  namespace: injected\n  deployment_key_env: INJECTED_KEY\n";
        let expanded = super::super::substitute_with(text, |_| Some(injected.into()))?;
        assert!(super::super::parse_resolved(&expanded).is_err());
        let error = parse_with(text, |_| Some(injected.into()))
            .err()
            .context("injected shared mode was accepted")?;
        assert_eq!(
            error.to_string(),
            "environment substitution must preserve local gateway mode"
        );
        Ok(())
    }

    #[test]
    fn distinct_local_provider_references_keep_distinct_probe_keys() -> Result<()> {
        let text = "providers:\n  ${FIRST}: {api_base: 'https://one.example/v1', api_key: first}\n  ${SECOND}: {api_base: 'https://two.example/v1', api_key: second}\n";
        let Selection::Local(Some(local)) = parse_with(text, |key| match key {
            "FIRST" => Some("first".into()),
            "SECOND" => Some("second".into()),
            _ => None,
        })?
        else {
            anyhow::bail!("local selection missing");
        };
        assert!(
            local.config.providers.contains_key("first")
                && local.config.providers.contains_key("second")
        );
        Ok(())
    }

    #[test]
    fn local_probe_preserves_aliases_and_fallback_mapping_keys() -> Result<()> {
        let text = "providers:\n  first: &provider_${ANCHOR} {api_base: 'https://one.example/v1', api_key: first}\n  second: *provider_${ANCHOR}\n";
        assert!(matches!(
            parse_with(text, |_| Some("credentials".into()))?,
            Selection::Local(_)
        ));
        let text = "providers:\n  ${MISSING:-first}: {api_base: 'https://one.example/v1', api_key: first}\n  ${MISSING:-second}: {api_base: 'https://two.example/v1', api_key: second}\n";
        assert!(matches!(parse_with(text, |_| None)?, Selection::Local(_)));
        // Probe collision tolerance must not weaken real duplicate validation.
        assert!(parse_with(text, |_| Some("same".into())).is_err());
        for text in [
            "gateway_state: {mode: shared}\ngateway_state: {mode: local}\nserver: {listen: '${PRIVATE}'}",
            "gateway_state: {mode: shared, mode: local}\nserver: {listen: '${PRIVATE}'}",
            "gateway_state:\n  <<: {mode: shared, mode: local}\nserver: {listen: '${PRIVATE}'}",
            "template: &state {mode: shared, mode: local}\ngateway_state: {<<: *state}\nserver: {listen: '${PRIVATE}'}",
        ] {
            let called = std::cell::Cell::new(false);
            assert!(
                parse_with(text, |_| {
                    called.set(true);
                    Some("private".into())
                })
                .is_err()
            );
            assert!(!called.get());
        }
        Ok(())
    }

    #[test]
    fn local_probe_preserves_legal_merge_sequences_and_repeated_merges() -> Result<()> {
        let text = "providers:\n  first:\n    <<: {api_base: 'https://one.example/v1', api_key: first}\n    <<: {models: []}\n  second:\n    <<: [{api_base: 'https://two.example/v1'}, {api_key: second}]\n";
        super::super::parse_with(text, |_| None)?;
        let Selection::Local(Some(input)) = parse_with(text, |_| None)? else {
            anyhow::bail!("local merged input missing");
        };
        assert_eq!(input.config.providers["first"].api_key, "first");
        assert_eq!(input.config.providers["second"].api_key, "second");
        Ok(())
    }

    #[tokio::test]
    async fn local_baseline_uses_the_validated_input_after_file_replacement() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("local.yaml");
        tokio::fs::write(&path, "server: {listen: '127.0.0.1:4567'}\n").await?;
        let source = ConfigSource::File(path.clone());
        let selected = select(&source).await?;
        let Selection::Local(local) = selected;
        tokio::fs::write(path, "gateway_state: {mode: shared}\n").await?;
        let baseline = crate::reload::load_selected_configuration_baseline(&source, local).await?;
        assert_eq!(baseline.config().server.listen, "127.0.0.1:4567");
        assert!(matches!(
            baseline.config().gateway_state,
            super::super::gateway_state::GatewayStateConfig::Local {}
        ));
        Ok(())
    }

    #[tokio::test]
    async fn selected_reader_stops_at_one_detection_byte_before_parsing() -> Result<()> {
        use std::pin::Pin;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use std::task::{Context, Poll};
        use tokio::io::{AsyncRead, ReadBuf};
        struct Counted {
            inner: tokio::io::Repeat,
            count: Arc<AtomicUsize>,
        }
        impl AsyncRead for Counted {
            fn poll_read(
                mut self: Pin<&mut Self>,
                context: &mut Context<'_>,
                buffer: &mut ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                let before = buffer.filled().len();
                let result = Pin::new(&mut self.inner).poll_read(context, buffer);
                self.count
                    .fetch_add(buffer.filled().len() - before, Ordering::SeqCst);
                result
            }
        }
        let exact = read_selected(tokio::io::repeat(b' ').take(MAX_SELECTED_BYTES)).await?;
        assert_eq!(exact.len() as u64, MAX_SELECTED_BYTES);
        let count = Arc::new(AtomicUsize::new(0));
        let error = read_selected(Counted {
            inner: tokio::io::repeat(b'!'),
            count: count.clone(),
        })
        .await
        .err()
        .context("unbounded input unexpectedly succeeded")?;
        assert_eq!(
            error.to_string(),
            "selected gateway configuration exceeds 16 MiB"
        );
        assert_eq!(count.load(Ordering::SeqCst) as u64, MAX_SELECTED_BYTES + 1);
        Ok(())
    }

    #[test]
    fn unavailable_mode_fails_before_environment_lookup() {
        let called = std::cell::Cell::new(false);
        let result = parse_with(
            "gateway_state: {mode: shared}\ndatabase: {url: '${PRIVATE_URL}'}",
            |_| {
                called.set(true);
                None
            },
        );
        assert!(result.is_err());
        assert!(!called.get());
    }
}
