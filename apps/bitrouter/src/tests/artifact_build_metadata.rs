//! Package-local build metadata tests; no application lifecycle is started.

#[path = "../../build_artifact.rs"]
mod build_artifact;

use build_artifact::{BuildMetadata, FeatureSelection, source_revision};
use std::error::Error;

const MANIFEST: &str = include_str!("../../Cargo.toml");

fn selection(manifest: &str, names: &[&str]) -> Result<FeatureSelection, Box<dyn Error>> {
    FeatureSelection::from_manifest(manifest, |variable| {
        names.iter().any(|name| {
            variable == format!("CARGO_FEATURE_{}", name.replace('-', "_").to_uppercase())
        })
    })
}

#[test]
fn canonical_aliases_expand_transitive_features_and_keep_exact_custom_sets()
-> Result<(), Box<dyn Error>> {
    for (roots, expected) in [
        (vec!["otel"], vec!["otel-http"]),
        (vec!["eval-publication"], vec!["eval-publication"]),
        (vec!["server-tools"], vec!["mcp", "server-tools"]),
        (
            vec!["otel", "otel-http", "otel-grpc"],
            vec!["otel-grpc", "otel-http"],
        ),
        (
            vec!["eval-publication", "server-tools", "mcp", "mcp"],
            vec!["eval-publication", "mcp", "server-tools"],
        ),
    ] {
        let selected = selection(MANIFEST, &roots)?;
        assert_eq!(selected.features, expected);
        assert_eq!(selected.profile, "Custom");
        // These normalized names are a reproducible --no-default-features set.
        assert_eq!(selection(MANIFEST, &expected)?.features, selected.features);
    }
    let gateway = selection(MANIFEST, &[])?;
    assert!(gateway.features.is_empty());
    assert_eq!(gateway.profile, "Gateway");
    Ok(())
}

#[test]
fn only_the_manifest_default_closure_is_full_and_all_features_are_custom()
-> Result<(), Box<dyn Error>> {
    let manifest: toml::Value = toml::from_str(MANIFEST)?;
    let features = manifest["features"]
        .as_table()
        .ok_or("missing feature table")?;
    let defaults = features["default"]
        .as_array()
        .ok_or("missing defaults")?
        .iter()
        .map(|value| value.as_str().ok_or("invalid default feature"))
        .collect::<Result<Vec<_>, _>>()?;
    let default = selection(MANIFEST, &["default"])?;
    let explicit = selection(MANIFEST, &defaults)?;
    let normalized = explicit
        .features
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    assert_eq!(default.profile, "Full");
    assert_eq!(explicit.profile, "Full");
    assert_eq!(default.features, explicit.features);
    assert_eq!(selection(MANIFEST, &normalized)?.profile, "Full");
    let all = features.keys().map(String::as_str).collect::<Vec<_>>();
    let all = selection(MANIFEST, &all)?;
    assert_eq!(all.profile, "Custom");
    assert!(all.features.contains(&"guardrails".to_owned()));
    assert!(all.features.contains(&"otel-grpc".to_owned()));
    assert!(
        !all.features
            .iter()
            .any(|name| matches!(name.as_str(), "default" | "otel"))
    );
    Ok(())
}

#[test]
fn manifest_edits_drive_classification_without_a_hardcoded_default_list()
-> Result<(), Box<dyn Error>> {
    let fixture = r#"
        [features]
        default = ["new-capability", "otel"]
        new-capability = ["nested", "dep:implementation"]
        nested = []
        otel = ["otel-http"]
        otel-http = ["implementation/http"]
        extra = []
        [dependencies]
        implementation = { version = "1", optional = true }
        implicit = { version = "1", optional = true }
    "#;
    let full = selection(fixture, &["default"])?;
    assert_eq!(full.profile, "Full");
    assert_eq!(full.features, ["nested", "new-capability", "otel-http"]);
    assert_eq!(
        selection(fixture, &["new-capability", "otel-http"])?.profile,
        "Full"
    );
    assert_eq!(selection(fixture, &["default", "extra"])?.profile, "Custom");
    assert_eq!(selection(fixture, &["implicit"])?.features, ["implicit"]);
    let conflicting = "[features]\ndefault = []\nx-y = []\nx_y = []\n";
    assert!(selection(conflicting, &[]).is_err());
    Ok(())
}

fn metadata(features: &[&str]) -> Result<BuildMetadata, Box<dyn Error>> {
    Ok(BuildMetadata {
        version: "1.2.3".to_owned(),
        source_revision: Some("0123456789abcdef0123456789abcdef01234567".to_owned()),
        target: "x86_64-unknown-linux-gnu".to_owned(),
        selection: selection(MANIFEST, features)?,
    })
}

#[test]
fn shared_gateway_has_exact_capabilities_and_a_distinct_wire_identity() -> Result<(), Box<dyn Error>>
{
    use bitrouter_ai::artifact::{ArtifactIdentity, DistributionProfile};

    for roots in [
        vec!["multi-instance"],
        vec!["db-postgres", "multi-instance"],
    ] {
        let selected = selection(MANIFEST, &roots)?;
        assert_eq!(selected.features, ["db-postgres", "multi-instance"]);
        assert_eq!(selected.profile, "GatewayShared");
        assert_eq!(selected.wire_profile, "gateway-shared");
        let built = metadata(&roots)?;
        let identity: ArtifactIdentity = serde_json::from_value(built.artifact_json())?;
        assert_eq!(identity.profile, DistributionProfile::GatewayShared);
        assert_eq!(identity.features, selected.features);
        assert!(
            built
                .render()
                .contains("DistributionProfile::GatewayShared")
        );
        assert_ne!(built.artifact_json(), metadata(&[])?.artifact_json());
    }
    for roots in [
        vec!["db-postgres"],
        vec!["multi-instance", "eval-publication"],
        vec!["multi-instance", "otel"],
        vec!["multi-instance", "db-mysql"],
        vec!["multi-instance", "default"],
    ] {
        assert_eq!(selection(MANIFEST, &roots)?.profile, "Custom");
    }
    Ok(())
}

#[test]
fn dependency_edges_preserve_implicit_features_without_inventing_local_capabilities()
-> Result<(), Box<dyn Error>> {
    let fixture = r#"
        [features]
        default = ["strong"]
        strong = ["implicit/codec", "ordinary/codec"]
        weak = ["implicit?/codec"]
        ordinary = []
        [dependencies.implicit]
        version = "1"
        optional = true
        [dependencies.ordinary]
        version = "1"
    "#;
    let full = selection(fixture, &["default"])?;
    assert_eq!(full.features, ["implicit", "strong"]);
    assert_eq!(full.profile, "Full");
    assert_eq!(selection(fixture, &["weak"])?.features, ["weak"]);
    // The equivalent explicit form can appear in a packaged Cargo.toml.
    let packaged = fixture.replace(
        "ordinary = []",
        "ordinary = []\nimplicit = [\"dep:implicit\"]",
    );
    assert_eq!(selection(&packaged, &["default"])?.features, full.features);
    Ok(())
}

#[test]
fn generated_identity_agrees_with_compiled_capabilities() -> Result<(), Box<dyn Error>> {
    let identity = crate::artifact::current();
    assert_eq!(identity, crate::artifact::current());
    assert_eq!(identity.version, crate::VERSION);
    assert!(!identity.target.is_empty());
    assert!(!identity.target.contains(['/', '\\']));
    assert!(identity.features.windows(2).all(|pair| pair[0] < pair[1]));
    for (name, enabled) in [
        ("eval-publication", cfg!(feature = "eval-publication")),
        ("mcp", cfg!(feature = "mcp")),
        ("server-tools", cfg!(feature = "server-tools")),
        ("guardrails", cfg!(feature = "guardrails")),
        ("otel-http", cfg!(feature = "otel-http")),
        ("otel-grpc", cfg!(feature = "otel-grpc")),
        ("multi-instance", cfg!(feature = "multi-instance")),
        ("db-postgres", cfg!(feature = "db-postgres")),
        ("db-mysql", cfg!(feature = "db-mysql")),
    ] {
        assert_eq!(
            identity.features.iter().any(|feature| feature == name),
            enabled,
            "{name}"
        );
    }
    let names = identity
        .features
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let replay = selection(MANIFEST, &names)?;
    assert_eq!(replay.features, identity.features);
    assert_eq!(replay.wire_profile, identity.profile.as_str());
    let metadata = BuildMetadata {
        version: identity.version.clone(),
        source_revision: identity.source_revision.clone(),
        target: identity.target.clone(),
        selection: replay,
    };
    assert_eq!(metadata.artifact_json(), serde_json::to_value(&identity)?);
    let packaged: bitrouter_ai::artifact::ArtifactIdentity =
        serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/artifact.json")))?;
    assert_eq!(packaged, identity);
    Ok(())
}

#[test]
fn explicit_revision_is_validated_and_wins_over_packaged_metadata() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let vcs = directory.path().join(".cargo_vcs_info.json");
    std::fs::write(&vcs, "malformed")?;
    let revision = source_revision(&vcs, Some("ABCDEF0"))?;
    assert_eq!(revision.as_deref(), Some("abcdef0"));
    for invalid in [
        "",
        "main",
        "123456",
        "abcdef0\n",
        "012345x",
        &"a".repeat(65),
    ] {
        assert!(source_revision(&vcs, Some(invalid)).is_err());
    }
    assert!(source_revision(&vcs, None).is_err());
    Ok(())
}

#[test]
fn packaged_revision_uses_only_cargo_vcs_metadata() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let vcs = directory.path().join(".cargo_vcs_info.json");
    assert_eq!(source_revision(&vcs, None)?, None);

    std::fs::write(
        &vcs,
        r#"{"git":{"sha1":"ABCDEF0","dirty":true},"path_in_vcs":"private/source/path"}"#,
    )?;
    let mut metadata = metadata(&[])?;
    metadata.source_revision = source_revision(&vcs, None)?;
    assert_eq!(metadata.source_revision.as_deref(), Some("abcdef0"));
    assert!(!metadata.render().contains("private/source/path"));
    Ok(())
}
