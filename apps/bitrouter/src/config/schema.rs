//! Configuration schema artifact owned by the application.

use anyhow::{Context, Result};
/// Current configuration format, independent of the software release.
pub const SPEC_VERSION: &str = bitrouter_ai::revision::CONFIGURATION;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Render the versioned configuration schema with deterministic object ordering.
pub fn render() -> Result<String> {
    let mut root = serde_json::to_value(schemars::schema_for!(crate::config::Config))
        .context("serializing generated schema")?;
    if let Some(obj) = root.as_object_mut() {
        obj.insert(
            "x-bitrouter-spec-version".to_string(),
            serde_json::Value::String(SPEC_VERSION.to_string()),
        );
        obj.insert(
            "$id".to_string(),
            serde_json::Value::String(format!(
                "https://bitrouter.dev/schema/v{VERSION}/config.schema.json"
            )),
        );
        obj.insert(
            "title".to_string(),
            serde_json::Value::String("BitRouter config".to_string()),
        );
    }
    // Key-sort before rendering, exactly as `registry::serialize_data` does.
    //
    // Not cosmetic. `serde_json::Map` is a `BTreeMap` (sorted) by default and
    // an insertion-ordered map under the `preserve_order` feature — and cargo
    // unifies features across the build graph, so whether this artifact came
    // out sorted depended on whether *some unrelated crate* in `dist-helper`'s
    // tree happened to turn `preserve_order` on. It did: the chain behind
    // `bitrouter-sdk/acp`. Dropping that feature from this helper silently
    // reordered all 3,234 lines of the committed schema without changing a
    // single value.
    //
    // Sorting here makes the bytes a function of the schema alone, so the
    // committed artifact and `dist-helper check` stop being hostage to an
    // unrelated dependency's features.
    let mut out =
        serde_json::to_string_pretty(&sort_value(root)).context("formatting schema JSON")?;
    out.push('\n');
    Ok(out)
}

fn sort_value(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let sorted: std::collections::BTreeMap<_, _> = map
                .into_iter()
                .map(|(key, value)| (key, sort_value(value)))
                .collect();
            serde_json::Value::Object(sorted.into_iter().collect())
        }
        serde_json::Value::Array(values) => {
            serde_json::Value::Array(values.into_iter().map(sort_value).collect())
        }
        scalar => scalar,
    }
}

#[cfg(test)]
mod tests {
    use super::{SPEC_VERSION, render};

    #[test]
    fn configuration_namespace_matches_schema_and_specification() -> anyhow::Result<()> {
        let value: serde_json::Value = serde_json::from_str(&render()?)?;
        assert_eq!(value["x-bitrouter-spec-version"], SPEC_VERSION);
        let specification = include_str!("../../../../specs/protocol/configuration/README.md");
        assert!(specification.contains(&format!("`{SPEC_VERSION}`")));
        Ok(())
    }

    #[test]
    fn opt_in_compatibility_schema_and_config_preserve_defaults() -> anyhow::Result<()> {
        use bitrouter_ai::types::ModelCompatibility;
        /// Reads one typed opt-in from decoded compatibility.
        type Flag = fn(&ModelCompatibility) -> bool;
        let schema: serde_json::Value = serde_json::from_str(&render()?)?;
        let flags: [(&str, &str, &str, Flag); 4] = [
            (
                "responses",
                "ResponsesCompatibility",
                "hosted_video",
                |c: &ModelCompatibility| c.responses.hosted_video,
            ),
            (
                "responses",
                "ResponsesCompatibility",
                "client_video",
                |c: &ModelCompatibility| c.responses.client_video,
            ),
            (
                "responses",
                "ResponsesCompatibility",
                "client_shell",
                |c: &ModelCompatibility| c.responses.client_shell,
            ),
            (
                "messages",
                "MessagesCompatibility",
                "client_bash_editor",
                |c: &ModelCompatibility| c.messages.client_bash_editor,
            ),
        ];
        for (namespace, definition, field, read) in flags {
            let object = &schema["$defs"][definition];
            assert_eq!(object["properties"][field]["type"], "boolean");
            assert!(
                object["required"]
                    .as_array()
                    .is_none_or(|fields| !fields.iter().any(|name| name == field))
            );
            for (settings, enabled) in [
                ("{}".to_owned(), false),
                (format!("{{{namespace}: {{}}}}"), false),
                (format!("{{{namespace}: {{{field}: false}}}}"), false),
                (format!("{{{namespace}: {{{field}: true}}}}"), true),
                // The configuration YAML decoder also accepts quoted booleans.
                (format!("{{{namespace}: {{{field}: 'false'}}}}"), false),
                (format!("{{{namespace}: {{{field}: 'true'}}}}"), true),
            ] {
                let yaml = format!("id: native\ncompatibility: {settings}\n");
                let model: crate::config::ProviderModel = serde_saphyr::from_str(&yaml)?;
                assert_eq!(read(&model.compatibility), enabled);
                let encoded = serde_json::to_value(&model.compatibility)?;
                assert_eq!(
                    encoded[namespace].get(field),
                    enabled.then_some(&serde_json::Value::Bool(true))
                );
                let roundtrip: ModelCompatibility = serde_json::from_value(encoded)?;
                assert_eq!(roundtrip, model.compatibility);
            }
            for invalid in ["null", "1", "[]", "{}"] {
                let yaml =
                    format!("id: native\ncompatibility: {{{namespace}: {{{field}: {invalid}}}}}");
                assert!(serde_saphyr::from_str::<crate::config::ProviderModel>(&yaml).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn progress_floor_schema_matches_optional_runtime_bounds() -> anyhow::Result<()> {
        let schema: serde_json::Value = serde_json::from_str(&render()?)?;
        let tenancy = &schema["$defs"]["TenancyConfig"];
        let floor = &tenancy["properties"]["progress_floor_secs"];
        assert_eq!(floor["type"], serde_json::json!(["integer", "null"]));
        assert_eq!(floor["minimum"].as_f64(), Some(1.0));
        assert_eq!(floor["maximum"].as_f64(), Some(31_536_000.0));
        assert!(
            tenancy["required"]
                .as_array()
                .is_none_or(|items| !items.iter().any(|item| item == "progress_floor_secs"))
        );
        for yaml in ["{}", "progress_floor_secs: null"] {
            let settings: crate::config::tenancy::TenancyConfig = serde_saphyr::from_str(yaml)?;
            assert_eq!(settings.progress_floor_secs, None);
        }
        Ok(())
    }

    #[test]
    fn sandbox_schema_is_closed_and_requires_its_driver_and_network() -> anyhow::Result<()> {
        let schema: serde_json::Value = serde_json::from_str(&render()?)?;
        let sandbox = &schema["$defs"]["SandboxSettings"];
        assert_eq!(sandbox["additionalProperties"], false);
        let required: Vec<&str> = sandbox["required"]
            .as_array()
            .map(|items| items.iter().filter_map(|item| item.as_str()).collect())
            .unwrap_or_default();
        assert_eq!(required, ["driver", "network"]);
        for field in [
            "responses_idle_ttl_secs",
            "messages_idle_ttl_secs",
            "command_timeout_secs",
            "command_timeout_max_secs",
            "output_cap",
            "max_containers",
            "max_containers_per_user",
            "max_concurrent_commands",
        ] {
            assert_eq!(
                sandbox["properties"][field]["minimum"].as_f64(),
                Some(1.0),
                "{field}"
            );
        }
        let server_tools = &schema["$defs"]["ServerToolsConfig"];
        assert!(server_tools["properties"]["sandbox"].is_object());
        assert_ne!(server_tools["additionalProperties"], false);
        Ok(())
    }

    #[test]
    fn rendered_schema_is_key_sorted_everywhere() -> anyhow::Result<()> {
        // Guards the `sort_value` call in `render`.
        //
        // **Be honest about when this can fail.** With `serde_json` built as a
        // `BTreeMap` — the default, and what this workspace resolves to today —
        // every map is sorted already, so deleting the `sort_value` call leaves
        // this test green. Verified, rather than assumed.
        //
        // It is still worth having, because it fires in exactly the situation
        // the sort exists for: the moment any crate in this helper's tree turns
        // `serde_json/preserve_order` on, maps become insertion-ordered and
        // this fails unless `render` sorts. That is not hypothetical — the
        // chain behind `bitrouter-sdk/acp` was doing it, and dropping that
        // feature silently reordered all 3,234 lines of the committed schema
        // without changing a value.
        //
        // The unconditional guard is `dist-helper check` in CI comparing the
        // committed bytes against a fresh render. (`registry.rs`'s
        // `serialize_data_sorts_object_keys_recursively` has the same
        // limitation, for the same reason.)
        //
        // Checked recursively, because the top level alone would still pass
        // with a shallow sort.
        let rendered = render()?;
        let value: serde_json::Value = serde_json::from_str(&rendered)?;

        fn assert_sorted(value: &serde_json::Value, path: &str) {
            match value {
                serde_json::Value::Object(map) => {
                    let keys: Vec<&str> = map.keys().map(String::as_str).collect();
                    let mut expected = keys.clone();
                    expected.sort_unstable();
                    assert_eq!(keys, expected, "keys are unsorted at {path}");
                    for (key, child) in map {
                        assert_sorted(child, &format!("{path}/{key}"));
                    }
                }
                serde_json::Value::Array(items) => {
                    for (index, child) in items.iter().enumerate() {
                        assert_sorted(child, &format!("{path}/{index}"));
                    }
                }
                _ => {}
            }
        }

        assert_sorted(&value, "");
        // Non-vacuity: a schema with nothing in it would satisfy the above.
        assert!(
            value["properties"].as_object().is_some_and(|p| p.len() > 5),
            "the schema rendered nearly empty — this test has stopped testing"
        );
        Ok(())
    }
}
