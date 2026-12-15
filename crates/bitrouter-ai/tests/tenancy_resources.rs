#![cfg(feature = "contracts")]

use bitrouter_ai::tenancy::{
    resources::{Definition, ResourcePut, ResourceRevoke},
    validation::Validate,
};
use serde_json::{Value, json};

fn put() -> serde_json::Value {
    json!({
        "format": 1, "operation_id": "create", "installation_id": "installation",
        "key": {"owner_kind":"tenant", "owner_id":"one", "resource_kind":"credential", "resource_id":"provider-key"},
        "expected_revision": null, "definition": {"kind":"credential", "secret":"private-value"}
    })
}

#[test]
fn resource_commands_require_explicit_cas_and_redact_diagnostics()
-> Result<(), Box<dyn std::error::Error>> {
    let input: ResourcePut = serde_json::from_value(put())?;
    input.validate()?;
    assert!(!format!("{input:?}").contains("private-value"));
    assert!(!format!("{:?}", input.definition).contains("private-value"));
    let mut missing = put();
    if let Some(object) = missing.as_object_mut() {
        object.remove("expected_revision");
    }
    assert!(serde_json::from_value::<ResourcePut>(missing).is_err());
    for invalid in [json!(""), json!("x".repeat(65_537))] {
        let mut value = put();
        value["definition"]["secret"] = invalid;
        assert!(
            serde_json::from_value::<ResourcePut>(value)?
                .validate()
                .is_err()
        );
    }
    let mut value = put();
    value["key"]["resource_kind"] = json!("route");
    assert!(
        serde_json::from_value::<ResourcePut>(value)?
            .validate()
            .is_err()
    );
    Ok(())
}

#[test]
fn environment_credentials_name_a_variable_only_for_operator_pools()
-> Result<(), Box<dyn std::error::Error>> {
    let mut value = put();
    value["key"]["owner_kind"] = json!("operator_pool");
    value["definition"] =
        json!({"kind":"environment_credential", "secret_env":"ANTHROPIC_API_KEY"});
    let input: ResourcePut = serde_json::from_value(value.clone())?;
    input.validate()?;
    assert!(matches!(
        &input.definition,
        Definition::EnvironmentCredential { secret_env } if secret_env == "ANTHROPIC_API_KEY"
    ));
    assert_eq!(serde_json::to_value(&input)?, value);
    assert!(!format!("{input:?}").contains("ANTHROPIC_API_KEY"));
    // A tenant can never name a variable of the Core process.
    let mut tenant = value.clone();
    tenant["key"]["owner_kind"] = json!("tenant");
    assert!(
        serde_json::from_value::<ResourcePut>(tenant)?
            .validate()
            .is_err()
    );
    for name in ["", "1_KEY", "HAS-DASH", "HAS SPACE", &"K".repeat(129)] {
        let mut invalid = value.clone();
        invalid["definition"]["secret_env"] = json!(name);
        assert!(
            serde_json::from_value::<ResourcePut>(invalid)?
                .validate()
                .is_err(),
            "{name}"
        );
    }
    let mut extra = value;
    extra["definition"]["secret"] = json!("inline");
    assert!(serde_json::from_value::<ResourcePut>(extra).is_err());
    Ok(())
}

#[test]
fn malformed_revoke_and_credential_bindings_fail_closed() -> Result<(), Box<dyn std::error::Error>>
{
    assert!(serde_json::from_value::<ResourceRevoke>(json!({
        "format":1,"operation_id":"revoke","installation_id":"installation",
        "reference":{"owner_kind":"tenant","owner_id":"one","resource_kind":"credential","resource_id":"key","revision_id":"r1"}
    })).is_err());
    let mut value = put();
    value["key"]["resource_kind"] = json!("route");
    value["definition"] = json!({"kind":"route", "routing":{}, "selector":"provider/model", "policy":null,
        "credentials":[{"provider":"provider", "account":"default", "credential":{"owner_kind":"tenant","owner_id":"one","resource_kind":"route","resource_id":"key","revision_id":"r1"}}]});
    assert!(
        serde_json::from_value::<ResourcePut>(value)?
            .validate()
            .is_err()
    );
    Ok(())
}

#[cfg(feature = "schema")]
#[test]
fn schema_requires_nullable_cas_without_removing_null() -> Result<(), Box<dyn std::error::Error>> {
    let schema = serde_json::to_value(schemars::schema_for!(ResourcePut))?;
    let required = schema["required"]
        .as_array()
        .ok_or("required properties missing")?;
    assert!(
        required
            .iter()
            .any(|property| property == "expected_revision")
    );
    let nullable = &schema["$defs"]["RequiredNullable_RevisionId"];
    assert!(serde_json::to_string(nullable)?.contains("null"));
    assert_eq!(schema["additionalProperties"], false);
    Ok(())
}

#[cfg(feature = "schema")]
#[test]
fn published_resource_schemas_match_the_public_contract() -> Result<(), Box<dyn std::error::Error>>
{
    use bitrouter_ai::tenancy::resources::ResourceStatus;
    let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../specs/protocol/service-api/resource-provisioning");
    for (name, schema) in [
        ("put.schema.json", schemars::schema_for!(ResourcePut)),
        ("revoke.schema.json", schemars::schema_for!(ResourceRevoke)),
        ("status.schema.json", schemars::schema_for!(ResourceStatus)),
    ] {
        let rendered = format!("{}\n", serde_json::to_string_pretty(&schema)?);
        let path = directory.join(name);
        if std::env::var("BITROUTER_BLESS").as_deref() == Ok("1") {
            std::fs::write(&path, &rendered)?;
        }
        assert_eq!(
            std::fs::read_to_string(path)?,
            rendered,
            "resource schema {name} drifted"
        );
    }
    Ok(())
}

#[test]
fn current_attachment_accepts_all_four_explicit_protocols() -> Result<(), Box<dyn std::error::Error>>
{
    use bitrouter_ai::tenancy::{admission::AdmissionAttachment, ordered::GenerationProtocol};
    let mut original = json!({"inbound_protocol":"messages", "candidate_index":0,
        "credential":{"owner_kind":"tenant","owner_id":"one","resource_kind":"credential","resource_id":"key","revision_id":"r1"},
        "profile":{"owner_kind":"operator_pool","owner_id":"pool","resource_kind":"policy","resource_id":"profile","revision_id":"r1"}});
    let mut attachment: AdmissionAttachment = serde_json::from_value(original.clone())?;
    attachment.validate()?;
    attachment.inbound_protocol = GenerationProtocol::GenerateContent;
    attachment.validate()?;
    original["inbound_protocol"] = json!("generate_content");
    serde_json::from_str::<AdmissionAttachment>(&serde_json::to_string(&original)?)?.validate()?;
    let mut command = put();
    command["key"]["resource_kind"] = json!("route");
    command["definition"] = json!({"kind":"profiled_route","routing":{},"selector":"provider/model","policy":null,
        "credentials":[{"provider":"provider","account":"default","credential":original["credential"]}],"attachments":[original]});
    serde_json::from_value::<ResourcePut>(command)?.validate()?;
    Ok(())
}

#[test]
fn programmatic_routes_check_depth_before_definition_and_command_serialization()
-> Result<(), Box<dyn std::error::Error>> {
    for profiled in [false, true] {
        let credential = json!({"owner_kind":"tenant","owner_id":"one",
            "resource_kind":"credential","resource_id":"key","revision_id":"r1"});
        let mut value = put();
        value["key"]["resource_kind"] = json!("route");
        value["definition"] = json!({"kind":"route","routing":{},
            "selector":"provider/model","policy":null,
            "credentials":[{"provider":"provider","account":"default","credential":credential}]});
        if profiled {
            value["definition"]["kind"] = json!("profiled_route");
            value["definition"]["attachments"] = json!([{
                "inbound_protocol":"messages","candidate_index":0,"credential":credential,
                "profile":{"owner_kind":"operator_pool","owner_id":"pool",
                    "resource_kind":"policy","resource_id":"profile","revision_id":"r1"}
            }]);
        }
        let mut command: ResourcePut = serde_json::from_value(value)?;
        for containers in [1, 124, 125, 10_000] {
            let (Definition::Route { routing, .. } | Definition::ProfiledRoute { routing, .. }) =
                &mut command.definition
            else {
                return Err("route fixture".into());
            };
            let mut nested = Value::Null;
            for _ in 1..containers {
                nested = Value::Array(vec![nested]);
            }
            *routing = Value::Object([("nested".into(), nested)].into_iter().collect());
            let definition_result = command.definition.validate();
            let command_result = command.validate();
            let (Definition::Route { routing, .. } | Definition::ProfiledRoute { routing, .. }) =
                &mut command.definition
            else {
                return Err("route fixture".into());
            };
            // Drop the deep input iteratively before assertions can unwind.
            let mut pending = vec![routing.take()];
            while let Some(value) = pending.pop() {
                match value {
                    Value::Array(values) => pending.extend(values),
                    Value::Object(values) => {
                        pending.extend(values.into_iter().map(|(_, value)| value))
                    }
                    _ => {}
                }
            }
            for result in [definition_result, command_result] {
                if containers <= 124 {
                    result?;
                } else {
                    assert_eq!(
                        result.err().map(|error| error.to_string()).as_deref(),
                        Some("invalid tenancy contract: routing JSON depth"),
                        "profiled={profiled}, containers={containers}"
                    );
                }
            }
        }
    }
    Ok(())
}
