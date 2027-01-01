//! Selected-target compatibility defaults must preserve older serialized forms.

use bitrouter_ai::types::{MessagesCompatibility, ModelCompatibility, ResponsesCompatibility};
use serde_json::json;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn hosted_video_defaults_false_without_changing_existing_encodings() -> TestResult {
    for old in [
        json!({}),
        json!({"stateless": false, "client_tool_search": false}),
        json!({"stateless": true, "client_tool_search": true}),
    ] {
        let compatibility: ResponsesCompatibility = serde_json::from_value(old.clone())?;
        assert!(!compatibility.hosted_video);
        let mut expected = json!({"stateless": false, "client_tool_search": false});
        for (field, value) in old.as_object().ok_or("compatibility object")? {
            expected[field] = value.clone();
        }
        assert_eq!(serde_json::to_value(&compatibility)?, expected);
        let mut explicit_false = old;
        explicit_false["hosted_video"] = json!(false);
        assert_eq!(
            serde_json::from_value::<ResponsesCompatibility>(explicit_false)?,
            compatibility
        );
    }
    let default: ModelCompatibility = serde_json::from_value(json!({}))?;
    assert_eq!(default, ModelCompatibility::default());
    assert!(
        serde_json::to_value(&default)?["responses"]
            .get("hosted_video")
            .is_none()
    );
    Ok(())
}

#[test]
fn hosted_video_opt_in_roundtrips_without_granting_other_compatibility() -> TestResult {
    let mut compatibility = ModelCompatibility::default();
    compatibility.responses.hosted_video = true;
    let value = serde_json::to_value(&compatibility)?;
    assert_eq!(value["responses"]["hosted_video"], true);
    assert_eq!(
        serde_json::from_value::<ModelCompatibility>(value)?,
        compatibility
    );
    assert!(!compatibility.responses.stateless);
    assert!(!compatibility.responses.client_tool_search);
    assert_eq!(
        compatibility.messages,
        ModelCompatibility::default().messages
    );
    assert_eq!(
        compatibility.chat_completions,
        ModelCompatibility::default().chat_completions
    );
    for invalid in [json!(null), json!("true"), json!(1), json!([]), json!({})] {
        assert!(
            serde_json::from_value::<ResponsesCompatibility>(json!({"hosted_video": invalid}))
                .is_err()
        );
    }
    Ok(())
}

#[cfg(feature = "schema")]
#[test]
fn hosted_video_schema_is_an_optional_nonnull_boolean() -> TestResult {
    let schema = serde_json::to_value(schemars::schema_for!(ResponsesCompatibility))?;
    assert_eq!(schema["properties"]["hosted_video"]["type"], "boolean");
    assert!(
        schema["required"]
            .as_array()
            .is_none_or(|fields| !fields.iter().any(|field| field == "hosted_video"))
    );
    Ok(())
}

#[test]
fn client_video_defaults_false_without_changing_existing_encodings() -> TestResult {
    for old in [
        json!({"stateless": false, "client_tool_search": false}),
        json!({"stateless": true, "client_tool_search": true}),
        json!({"stateless": false, "client_tool_search": false, "hosted_video": true}),
    ] {
        let compatibility: ResponsesCompatibility = serde_json::from_value(old.clone())?;
        assert!(!compatibility.client_video);
        assert_eq!(serde_json::to_value(&compatibility)?, old);
        let mut explicit_false = old;
        explicit_false["client_video"] = json!(false);
        assert_eq!(
            serde_json::from_value::<ResponsesCompatibility>(explicit_false)?,
            compatibility
        );
    }
    let default: ModelCompatibility = serde_json::from_value(json!({}))?;
    assert_eq!(default, ModelCompatibility::default());
    assert!(
        serde_json::to_value(&default)?["responses"]
            .get("client_video")
            .is_none()
    );
    Ok(())
}

#[test]
fn client_video_roundtrips_independently_of_hosted_video() -> TestResult {
    for hosted_video in [false, true] {
        for client_video in [false, true] {
            let mut compatibility = ModelCompatibility::default();
            compatibility.responses.hosted_video = hosted_video;
            compatibility.responses.client_video = client_video;
            let value = serde_json::to_value(&compatibility)?;
            assert_eq!(
                value["responses"].get("client_video"),
                client_video.then_some(&json!(true))
            );
            assert_eq!(
                value["responses"].get("hosted_video"),
                hosted_video.then_some(&json!(true))
            );
            assert_eq!(
                serde_json::from_value::<ModelCompatibility>(value)?,
                compatibility
            );
            assert!(!compatibility.responses.stateless);
            assert!(!compatibility.responses.client_tool_search);
            assert_eq!(
                compatibility.messages,
                ModelCompatibility::default().messages
            );
            assert_eq!(
                compatibility.chat_completions,
                ModelCompatibility::default().chat_completions
            );
        }
    }
    for invalid in [json!(null), json!("true"), json!(1), json!([]), json!({})] {
        assert!(
            serde_json::from_value::<ResponsesCompatibility>(json!({"client_video": invalid}))
                .is_err()
        );
    }
    Ok(())
}

#[cfg(feature = "schema")]
#[test]
fn client_video_schema_is_an_optional_nonnull_boolean() -> TestResult {
    let schema = serde_json::to_value(schemars::schema_for!(ResponsesCompatibility))?;
    assert_eq!(schema["properties"]["client_video"]["type"], "boolean");
    assert!(
        schema["required"]
            .as_array()
            .is_none_or(|fields| !fields.iter().any(|field| field == "client_video"))
    );
    Ok(())
}

#[test]
fn client_tool_dialects_default_false_without_changing_existing_encodings() -> TestResult {
    let responses = json!({
        "stateless": true,
        "client_tool_search": true,
        "hosted_video": true,
        "client_video": true
    });
    let decoded: ResponsesCompatibility = serde_json::from_value(responses.clone())?;
    assert!(!decoded.client_shell);
    assert_eq!(serde_json::to_value(&decoded)?, responses);
    let messages = json!({"unsigned_thinking": true, "deferred_tool_loading": true});
    let decoded: MessagesCompatibility = serde_json::from_value(messages.clone())?;
    assert!(!decoded.client_bash_editor);
    assert_eq!(serde_json::to_value(&decoded)?, messages);
    let default = serde_json::to_value(ModelCompatibility::default())?;
    assert!(default["responses"].get("client_shell").is_none());
    assert!(default["messages"].get("client_bash_editor").is_none());
    for invalid in [json!(null), json!("true"), json!(1), json!([]), json!({})] {
        assert!(
            serde_json::from_value::<ResponsesCompatibility>(
                json!({"client_shell": invalid.clone()})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<MessagesCompatibility>(json!({"client_bash_editor": invalid}))
                .is_err()
        );
    }
    Ok(())
}

#[test]
fn client_tool_dialects_roundtrip_without_granting_other_compatibility() -> TestResult {
    for client_shell in [false, true] {
        for client_bash_editor in [false, true] {
            let mut compatibility = ModelCompatibility::default();
            compatibility.responses.client_shell = client_shell;
            compatibility.messages.client_bash_editor = client_bash_editor;
            let value = serde_json::to_value(&compatibility)?;
            assert_eq!(
                value["responses"].get("client_shell"),
                client_shell.then_some(&json!(true))
            );
            assert_eq!(
                value["messages"].get("client_bash_editor"),
                client_bash_editor.then_some(&json!(true))
            );
            assert_eq!(
                serde_json::from_value::<ModelCompatibility>(value)?,
                compatibility
            );
            let mut cleared = compatibility;
            cleared.responses.client_shell = false;
            cleared.messages.client_bash_editor = false;
            assert_eq!(cleared, ModelCompatibility::default());
        }
    }
    Ok(())
}

#[cfg(feature = "schema")]
#[test]
fn client_tool_dialect_schemas_are_optional_nonnull_booleans() -> TestResult {
    for (schema, field) in [
        (
            serde_json::to_value(schemars::schema_for!(ResponsesCompatibility))?,
            "client_shell",
        ),
        (
            serde_json::to_value(schemars::schema_for!(MessagesCompatibility))?,
            "client_bash_editor",
        ),
    ] {
        assert_eq!(schema["properties"][field]["type"], "boolean");
        assert!(
            schema["required"]
                .as_array()
                .is_none_or(|fields| !fields.iter().any(|name| name == field))
        );
    }
    Ok(())
}
