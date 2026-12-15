//! Selected-target compatibility defaults must preserve older serialized forms.

use bitrouter_ai::types::{ModelCompatibility, ResponsesCompatibility};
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
