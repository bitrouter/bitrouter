use bitrouter_registry::document::{
    Document, ReaderPolicy, RegistryError, SPEC_REVISION, parse_json,
};
use registry_json as serde_json;
use serde_json::{Value, json};

fn minimal() -> Value {
    json!({"version":1,"spec_revision":SPEC_REVISION,"as_of":"2026-10-23T00:00:00Z","data":{"models":[],"providers":[]}})
}

#[test]
fn schema_checks_positive_weight_without_binary64_underflow() -> Result<(), RegistryError> {
    for (raw, valid) in [
        ("0.00000000000000000001e-308", true),
        ("-0.00000000000000000001e-308", false),
        ("-0e-308", false),
    ] {
        let mut value = minimal();
        let mut p = provider();
        p["weight"] = parse_json(raw.as_bytes())?;
        value["data"]["providers"] = json!([p]);
        assert_eq!(
            Document::from_value(value, &ReaderPolicy::default()).is_ok(),
            valid,
            "{raw}"
        );
    }
    Ok(())
}

#[test]
fn packaged_schema_matches_normative_copy() -> Result<(), Box<dyn std::error::Error>> {
    let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../specs/protocol/registry/registry.schema.json");
    assert_eq!(
        std::fs::read_to_string(file)?,
        bitrouter_registry::document::SCHEMA
    );
    Ok(())
}

#[test]
fn exact_integer_forms_private_object_keys_and_unknown_rate_members_roundtrip()
-> Result<(), RegistryError> {
    use bitrouter_registry::document::integer;
    for spelling in ["1.0", "1e3", "18446744073709551615"] {
        let value = parse_json(spelling.as_bytes())?;
        assert!(integer(&value).is_some(), "{spelling}");
    }
    for spelling in ["1.0000000000000000001", "18446744073709551616"] {
        assert!(
            integer(&parse_json(spelling.as_bytes())?).is_none(),
            "{spelling}"
        );
    }
    let object = parse_json(br#"{"future":{"$serde_json::private::Number":"123","sibling":1}}"#)?;
    assert!(object["future"].is_object());
    assert_eq!(object["future"]["$serde_json::private::Number"], "123");
    let mut value = minimal();
    let mut p = provider();
    p["models"][0]["interfaces"][0]["pricing"] = json!({"kind":"token","currency":"USD","input_tokens":{"text":{"future":true}},"output_tokens":{"no_cache":"annotation"}});
    value["data"]["providers"] = json!([p]);
    Document::from_value(value.clone(), &ReaderPolicy::default())?;
    value["data"]["providers"][0]["models"][0]["interfaces"][0]["limits"] =
        json!({"context_window":parse_json(b"1.0000000000000000001")?});
    assert!(Document::from_value(value, &ReaderPolicy::default()).is_err());
    Ok(())
}

#[test]
fn one_hour_rates_require_the_default_class_and_a_scoped_feature() -> Result<(), RegistryError> {
    let mut value = minimal();
    let mut p = provider();
    p["models"][0]["interfaces"][0]["protocol"] = json!("messages");
    value["data"]["providers"] = json!([p]);
    let reader = ReaderPolicy::default();
    let mut older = reader.clone();
    older.features.remove("pricing.cache_write_1h.v1");
    for at_tier in [false, true] {
        let mut price = json!({"kind":"token","currency":"USD"});
        if at_tier {
            price["context_tiers"] =
                json!([{"above_input_tokens":100,"input_tokens":{"cache_write_1h":2}}]);
        } else {
            price["input_tokens"] = json!({"cache_write_1h":2});
        }
        let admit = |price: &Value| {
            let mut candidate = value.clone();
            candidate["data"]["providers"][0]["models"][0]["interfaces"][0]["pricing"] =
                price.clone();
            Document::from_value(candidate, &reader)
        };
        assert!(admit(&price).is_err());
        price["requires"] = json!(["pricing.cache_write_1h.v1"]);
        assert!(admit(&price).is_err());
        price["input_tokens"]["cache_write"] = json!(1.25);
        let valid = admit(&price)?;
        assert!(reader.supports(&price));
        assert!(!older.supports(&price));
        Document::from_value(valid.value().clone(), &older)?;
        let mut missing_gate = price.clone();
        missing_gate["requires"] = json!([]);
        assert!(admit(&missing_gate).is_err());
        price["input_tokens"]["cache_write_1h"] = json!(-1);
        assert!(admit(&price).is_err());
    }
    Ok(())
}

#[test]
fn aliases_lead_directly_to_one_canonical_name() -> Result<(), RegistryError> {
    let mut value = minimal();
    let mut p = provider();
    p["models"][0]["canonical_id"] = json!("old/model");
    value["data"]["providers"] = json!([p]);
    for (aliases, valid) in [
        (json!({}), true),
        (json!({"new/model":"old/model","new/gone":"old/gone"}), true),
        (json!(["new/model"]), false),
        (json!({"new/model":null}), false),
        (json!({"new/model":"model"}), false),
        (json!({"model":"old/model"}), false),
        (json!({"old/model":"other/model"}), false),
        (json!({"new/a":"new/b","new/b":"old/model"}), false),
        (json!({"new/a":"new/a"}), false),
    ] {
        value["data"]["model_aliases"] = aliases.clone();
        assert_eq!(
            Document::from_value(value.clone(), &ReaderPolicy::default()).is_ok(),
            valid,
            "{aliases}"
        );
    }
    Ok(())
}

#[test]
fn known_url_and_http_auth_rules_reject_malformed_input() {
    for base in [
        "https://",
        "https://user:secret@api.example.test/v1",
        "https://api.example.test/v1#fragment",
    ] {
        let mut value = minimal();
        let mut p = provider();
        p["api_base"] = json!(base);
        value["data"]["providers"] = json!([p]);
        assert!(Document::from_value(value, &ReaderPolicy::default()).is_err());
    }
    for auth in [
        json!({"kind":"bearer"}),
        json!({"kind":"header","env":"KEY"}),
        json!({"kind":"bearer","env":"KEY","extra_headers":{"Authorization":"collision"}}),
        json!({"kind":"none","extra_headers":{"x-a":"one","X-A":"two"}}),
        json!({"kind":"none","extra_headers":{"x-a":"one\r\ntwo"}}),
    ] {
        let mut value = minimal();
        let mut p = provider();
        p["auth"] = auth;
        value["data"]["providers"] = json!([p]);
        assert!(Document::from_value(value, &ReaderPolicy::default()).is_err());
    }
}

#[test]
fn valid_documentation_fragments_and_numeric_depth_boundary_are_accepted()
-> Result<(), RegistryError> {
    let mut value = minimal();
    let mut p = provider();
    p["doc_url"] = json!("https://example.test/docs#pricing");
    value["data"]["providers"] = json!([p]);
    Document::from_value(value, &ReaderPolicy::default())?;
    let text = format!("{}0.123{}", "[".repeat(64), "]".repeat(64));
    // parse_json performs the duplicate-key pass; from_value applies actual
    // structural depth. A decimal token must not count as a private map layer.
    let parsed = parse_json(text.as_bytes())?;
    assert!(parsed.is_array());
    Ok(())
}

fn provider() -> Value {
    json!({"name":"example","status":"active","billing":"usage","models":[{"provider_model_id":"Vendor/A:B%1","status":"active","interfaces":[{"protocol":"chat_completions","operation":"generation"}]}]})
}

#[test]
fn current_registry_preserves_exact_unknown_information() -> Result<(), Box<dyn std::error::Error>>
{
    let policy = ReaderPolicy::default();
    let document = Document::parse(
        include_bytes!("../../../specs/protocol/registry/examples/registry.json"),
        &policy,
    )?;
    let mut original = document.into_value();
    original["data"]["providers"][0]["future"] = json!({"value":null,"as_of":"not a timestamp","available_until":17,"curation":{"checked_at":42}});
    original["data"]["providers"][0]["implementation_private_key"] =
        json!({"$serde_json::private::Number":"123","sibling":"retained"});
    original["data"]["providers"][0]["models"][0]["interfaces"][0]["future_rate"] =
        parse_json(b"0.100000000000000000000000000001")?;
    let bytes = serde_json::to_vec(&original)?;
    let roundtrip = Document::parse(&bytes, &policy)?;
    assert_eq!(roundtrip.value(), &original);
    assert!(serde_json::to_string(roundtrip.value())?.contains("0.100000000000000000000000000001"));
    Ok(())
}

#[test]
fn schema_example_and_installed_beta_agree() -> Result<(), Box<dyn std::error::Error>> {
    let bytes = include_bytes!("../../../specs/protocol/registry/examples/registry.json");
    let value: ::serde_json::Value = ::serde_json::from_slice(bytes)?;
    let schema: ::serde_json::Value = ::serde_json::from_str(bitrouter_registry::document::SCHEMA)?;
    assert!(jsonschema::validator_for(&schema)?.is_valid(&value));
    assert_eq!(value["spec_revision"], SPEC_REVISION);
    Document::parse(bytes, &ReaderPolicy::default())?;
    Ok(())
}

#[test]
fn version_revision_and_envelope_features_fail_with_upgrade_guidance() -> Result<(), RegistryError>
{
    let mut value = minimal();
    for version in [json!(null), json!(2), json!(1.5), json!("1")] {
        value["version"] = version;
        let error = Document::from_value(value.clone(), &ReaderPolicy::default())
            .err()
            .ok_or_else(|| RegistryError::invalid("", "Invalid version was admitted"))?;
        assert_eq!(error.code, "registry.unsupported_version");
        assert!(error.recovery.contains("Upgrade"));
    }
    value = minimal();
    let policy = ReaderPolicy::default();
    value["future_optional"] = json!({"retained":true});
    for revision in [
        "1.0.0-beta.6",
        "1.0.0-beta.99",
        "1.0.0",
        "1.4.0-rc.1",
        "1.99.0+build.2",
    ] {
        value["spec_revision"] = json!(revision);
        let bytes =
            serde_json::to_vec(&value).map_err(|_| RegistryError::invalid("", "test encoding"))?;
        assert_eq!(Document::parse(&bytes, &policy)?.value(), &value);
    }
    for revision in [
        "2.0.0",
        "0.9.0",
        "1.4.0-rc.01",
        "registry/1.0.0",
        "1.0",
        "policy/1.0.0",
    ] {
        value["spec_revision"] = json!(revision);
        let bytes =
            serde_json::to_vec(&value).map_err(|_| RegistryError::invalid("", "test encoding"))?;
        let error = Document::parse(&bytes, &policy)
            .err()
            .ok_or_else(|| RegistryError::invalid("", "Incompatible revision was admitted"))?;
        assert_eq!(error.code, "registry.unsupported_revision", "{revision}");
    }
    value["spec_revision"] = json!("1.99.0");
    value["requires"] = json!(["future.required.v1"]);
    let error = Document::from_value(value, &policy)
        .err()
        .ok_or_else(|| RegistryError::invalid("", "Unsupported requirement was admitted"))?;
    assert_eq!(error.code, "registry.unsupported_feature");
    Ok(())
}

#[test]
fn unknown_record_vocabulary_is_retained_but_malformed_known_fields_fail()
-> Result<(), RegistryError> {
    let mut value = minimal();
    value["data"]["providers"] = json!([provider()]);
    value["data"]["providers"][0]["access"] = json!("future_consent");
    value["data"]["providers"][0]["auth"] = json!({"kind":"future_signing","opaque":[1,2]});
    value["data"]["providers"][0]["models"][0]["interfaces"].as_array_mut().ok_or_else(||RegistryError::invalid("","Missing interfaces"))?.push(json!({"protocol":"future_media","operation":"dream","requires":["future.media.v1"],"pricing":{"kind":"future_bundle","future":null}}));
    let admitted = Document::from_value(value.clone(), &ReaderPolicy::default())?;
    assert_eq!(admitted.value(), &value);
    value["data"]["providers"][0]["models"][0]["interfaces"][0]["limits"] =
        json!({"max_output_tokens":"large"});
    assert!(Document::from_value(value, &ReaderPolicy::default()).is_err());
    Ok(())
}

#[test]
fn identities_profiles_effort_and_prices_are_checked_without_panics() {
    let cases = [
        (
            "duplicate-native",
            json!([
                provider()["models"][0].clone(),
                provider()["models"][0].clone()
            ]),
        ),
        (
            "duplicate-default-profile",
            json!([{"provider_model_id":"a","status":"active","interfaces":[{"protocol":"decisions","operation":"decisions"},{"protocol":"decisions","operation":"decisions","protocol_profile":"default"}]}]),
        ),
        (
            "unverified-effort",
            json!([{"provider_model_id":"a","status":"active","interfaces":[{"protocol":"responses","operation":"generation","reasoning_effort":{"levels":["low"]}}]}]),
        ),
        (
            "unordered-context-tier",
            json!([{"provider_model_id":"a","status":"active","interfaces":[{"protocol":"responses","operation":"generation","pricing":{"kind":"token","currency":"USD","context_tiers":[{"above_input_tokens":10},{"above_input_tokens":9}]}}]}]),
        ),
    ];
    for (name, models) in cases {
        let mut value = minimal();
        let mut p = provider();
        p["models"] = models;
        value["data"]["providers"] = json!([p]);
        assert!(
            Document::from_value(value, &ReaderPolicy::default()).is_err(),
            "{name}"
        );
    }
}

#[test]
fn duplicate_keys_depth_trailing_data_and_excessive_decimals_fail_normally()
-> Result<(), RegistryError> {
    assert!(parse_json(br#"{"a":{"b":1,"b":2}}"#).is_err());
    assert!(parse_json(b"{} {}").is_err());
    let mut deep = "[".repeat(66);
    deep.push('0');
    deep.push_str(&"]".repeat(66));
    assert!(parse_json(deep.as_bytes()).is_err());
    assert_eq!(
        parse_json(b"1.00000000000000000000000000001")?.to_string(),
        "1.00000000000000000000000000001"
    );
    assert!(parse_json(b"1e999999999").is_err());
    Ok(())
}

#[test]
fn known_compatibility_types_are_validated_but_future_profiles_remain_open()
-> Result<(), RegistryError> {
    let mut value = minimal();
    let mut p = provider();
    p["models"] = json!([{"provider_model_id":"native","status":"active","interfaces":[{"protocol":"chat_completions","operation":"generation"}]}]);
    value["data"]["providers"] = json!([p]);
    for (protocol, field) in [
        ("chat_completions", "supports_store"),
        ("chat_completions", "supports_prefix_completion"),
        ("messages", "unsigned_thinking"),
        ("messages", "deferred_tool_loading"),
        ("messages", "client_bash_editor"),
        ("responses", "stateless"),
        ("responses", "client_tool_search"),
        ("responses", "hosted_video"),
        ("responses", "client_video"),
        ("responses", "client_shell"),
    ] {
        value["data"]["providers"][0]["models"][0]["interfaces"][0]["protocol"] = json!(protocol);
        value["data"]["providers"][0]["models"][0]["interfaces"][0]["compatibility"] =
            json!({field: "invalid"});
        assert!(Document::from_value(value.clone(), &ReaderPolicy::default()).is_err());
        value["data"]["providers"][0]["models"][0]["interfaces"][0]["compatibility"] =
            json!({field: false});
        Document::from_value(value.clone(), &ReaderPolicy::default())?;
    }
    value["data"]["providers"][0]["models"][0]["interfaces"][0]["compatibility"] =
        json!({"supports_prefix_completion": "invalid"});
    value["data"]["providers"][0]["models"][0]["interfaces"][0]["protocol_profile"] =
        json!("future");
    Document::from_value(value, &ReaderPolicy::default())?;
    Ok(())
}

#[test]
fn execution_compatibility_features_require_scoped_guards() -> Result<(), RegistryError> {
    for (protocol, field, enabled, feature) in [
        (
            "chat_completions",
            "supports_prefix_completion",
            json!(true),
            "chat_completions.prefix_completion.v1",
        ),
        (
            "chat_completions",
            "file_format",
            json!("deepseek_flat"),
            "chat_completions.file_format.v1",
        ),
        (
            "messages",
            "unsigned_thinking",
            json!(true),
            "messages.unsigned_thinking.v1",
        ),
        (
            "messages",
            "deferred_tool_loading",
            json!(true),
            "messages.deferred_tool_loading.v1",
        ),
        (
            "messages",
            "client_bash_editor",
            json!(true),
            "messages.client_bash_editor.v1",
        ),
        (
            "responses",
            "stateless",
            json!(true),
            "responses.stateless.v1",
        ),
        (
            "responses",
            "client_tool_search",
            json!(true),
            "responses.client_tool_search.v1",
        ),
        (
            "responses",
            "hosted_video",
            json!(true),
            "responses.hosted_video.v1",
        ),
        (
            "responses",
            "client_video",
            json!(true),
            "responses.client_video.v1",
        ),
        (
            "responses",
            "client_shell",
            json!(true),
            "responses.client_shell.v1",
        ),
    ] {
        let mut value = minimal();
        let mut p = provider();
        p["models"] = json!([{"provider_model_id":"native","status":"active","interfaces":[{"protocol":protocol,"operation":"generation","compatibility":{field:enabled}}]}]);
        value["data"]["providers"] = json!([p]);
        assert!(Document::from_value(value.clone(), &ReaderPolicy::default()).is_err());
        let interface = &mut value["data"]["providers"][0]["models"][0]["interfaces"][0];
        interface["requires"] = json!([feature]);
        let mut earlier = ReaderPolicy::default();
        earlier.features.remove(feature);
        assert!(!earlier.supports(interface));
        assert!(ReaderPolicy::default().supports(interface));
        Document::from_value(value, &ReaderPolicy::default())?;
    }
    Ok(())
}

#[test]
fn opt_in_defaults_and_feature_scope_preserve_older_readers()
-> Result<(), Box<dyn std::error::Error>> {
    for (protocol, field, feature) in [
        ("responses", "hosted_video", "responses.hosted_video.v1"),
        ("responses", "client_video", "responses.client_video.v1"),
        ("responses", "client_shell", "responses.client_shell.v1"),
        (
            "messages",
            "client_bash_editor",
            "messages.client_bash_editor.v1",
        ),
    ] {
        let mut earlier = ReaderPolicy::default();
        earlier.features.remove(feature);
        let mut value = minimal();
        let mut p = provider();
        p["models"][0]["interfaces"] = json!([{"protocol":protocol,"operation":"generation"}]);
        value["data"]["providers"] = json!([p]);
        for compatibility in [json!({}), json!({field:false})] {
            let interface = &mut value["data"]["providers"][0]["models"][0]["interfaces"][0];
            interface["compatibility"] = compatibility;
            assert!(earlier.supports(interface));
            let bytes = serde_json::to_vec(&value)?;
            assert_eq!(Document::parse(&bytes, &earlier)?.value(), &value);
        }
        for invalid in [json!(null), json!("true"), json!(1), json!([]), json!({})] {
            value["data"]["providers"][0]["models"][0]["interfaces"][0]["compatibility"] =
                json!({field:invalid});
            assert!(Document::from_value(value.clone(), &ReaderPolicy::default()).is_err());
        }
        value["data"]["providers"][0]["models"][0]["interfaces"][0]["compatibility"] =
            json!({field:true});
        // An ancestor guard cannot substitute for the exact interface's guard.
        for scope in ["", "/data/providers/0", "/data/providers/0/models/0"] {
            let mut guarded = value.clone();
            guarded.pointer_mut(scope).ok_or("missing guard scope")?["requires"] = json!([feature]);
            assert!(Document::from_value(guarded, &ReaderPolicy::default()).is_err());
        }
        value["data"]["providers"][0]["models"][0]["interfaces"][0]["requires"] = json!([feature]);
        let admitted = Document::from_value(value.clone(), &earlier)?;
        let interface = &admitted.providers()[0]["models"][0]["interfaces"][0];
        assert!(!earlier.supports(interface));
        assert!(ReaderPolicy::default().supports(interface));
        assert_eq!(admitted.value(), &value);
        assert!(interface.get("capabilities").is_none());
        assert!(interface.get("input_modalities").is_none());
    }
    Ok(())
}
