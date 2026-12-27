use super::*;
use bitrouter_registry::curation::DiscoveryPolicy;
fn fixture() -> Result<tempfile::TempDir> {
    let root = tempfile::tempdir()?;
    for dir in ["registry/models", "registry/providers"] {
        fs::create_dir_all(root.path().join(dir))?;
    }
    let values = [
        (
            "registry/registry.yaml",
            json!({"version":1,"spec_revision":SPEC_REVISION,"as_of":"2026-10-22T00:00:00Z","future":{"opaque":true},"identity_source":{"kind":"openrouter","request":{"url":"https://openrouter.ai/api/v1/models?output_modalities=all","auth":{"kind":"none"}}}}),
        ),
        (
            "registry/models/org.yaml",
            json!([{"id":"org/model","curation":{"reason":"fixture","source_url":"https://example.com/evidence","checked_at":"2026-10-22T00:00:00Z"}}]),
        ),
        (
            "registry/providers/test.yaml",
            json!({"name":"test","auto_sync":{"feeds":[{"id":"guide","kind":"manual","references":["https://example.com/models"]}]},"status":"active","billing":"usage","api_base":"https://example.com/v1","auth":{"kind":"none"},"models":[{"provider_model_id":"Native/A","canonical_id":"org/model","status":"active","interfaces":[{"protocol":"messages","operation":"generation"}],"future":{"private":{"$serde_json::private::Number":"opaque","other":true}}}]}),
        ),
        (
            "registry/model-identities.yaml",
            json!([{"canonical_id":"org/model","source_url":"https://openrouter.ai/api/v1/models?output_modalities=all","observed_at":"2026-10-22T00:00:00Z","bindings":[{"provider":"test","provider_model_id":"Native/A","source_url":"https://example.com/evidence","verified_at":"2026-10-22T00:00:00Z"}]}]),
        ),
        (
            "registry/model-discovery.yaml",
            json!(DiscoveryPolicy::default()),
        ),
    ];
    for (path, value) in values {
        atomic_write(&root.path().join(path), source::render(&value)?.as_bytes())?;
    }
    Ok(root)
}
#[tokio::test]
async fn shared_directory_validates_each_selection_and_never_fetches_manual_pages() -> Result<()> {
    let transport = feed::Transport::new([])?;
    let mut directory = Some(Ok(json!({
        "a":{"id":"a","models":{"A":{"id":"A"}}},
        "b":{"id":"b","models":{"B":{"id":"B"}}}
    })));
    let mut entry = json!({
        "id":"directory","kind":"models_dev","provider_id":"a",
        "writes":["models","metadata"],"request":{"url":models_dev::URL,"auth":{"kind":"none"}},
        "pagination":{"kind":"none"},"inventory":{"mode":"merge","scope":"public","complete":false,"allow_empty":false}
    });
    for (key, expected) in [("a", "A"), ("b", "B")] {
        entry["provider_id"] = json!(key);
        let received = observe_feed(&transport, &entry, &mut directory).await?;
        assert_eq!(received.models[0].value["provider_model_id"], expected);
    }
    entry["provider_id"] = json!("unknown");
    assert!(
        observe_feed(&transport, &entry, &mut directory)
            .await
            .is_err()
    );
    entry["provider_id"] = json!("a");
    entry["request"]["auth"] = json!({"kind":"bearer","env":"EXAMPLE"});
    assert!(
        observe_feed(&transport, &entry, &mut directory)
            .await
            .is_err()
    );
    let manual = json!({"id":"reference","kind":"manual","references":["https://example.org"]});
    assert!(
        observe_feed(&transport, &manual, &mut directory)
            .await
            .is_err()
    );
    Ok(())
}

#[test]
fn proposal_evidence_requires_compatible_source_even_in_the_same_major() -> Result<()> {
    let root = fixture()?;
    let original = Sources::load(root.path())?;
    let provider = root.path().join("registry/providers/test.yaml");
    let mut record = original.files[&provider].clone();
    record
        .as_object_mut()
        .context("provider")?
        .remove("auto_sync");
    atomic_write(&provider, source::render(&record)?.as_bytes())?;
    assert!(previous_proposal(root.path(), &original).is_err());
    let mut manifest = original.files[&original.manifest].clone();
    manifest["spec_revision"] = json!("1.0.0-beta.1");
    atomic_write(&original.manifest, source::render(&manifest)?.as_bytes())?;
    assert!(previous_proposal(root.path(), &original)?.is_none());
    atomic_write(
        &provider,
        source::render(&original.files[&provider])?.as_bytes(),
    )?;
    assert!(previous_proposal(root.path(), &original)?.is_some());
    Ok(())
}

#[test]
fn one_stream_per_major_and_source_only_manual_guidance() -> Result<()> {
    let root = fixture()?;
    let mut sources = Sources::load(root.path())?;
    let future = "1.4.0-beta.2";
    let manifest = &sources.files[&sources.manifest];
    let mut updated = manifest.clone();
    updated["spec_revision"] = json!(future);
    atomic_write(&sources.manifest, source::render(&updated)?.as_bytes())?;
    build(root.path(), false)?;
    build(root.path(), true)?;
    let dist = root.path().join("dist/registry/v1");
    assert_eq!(fs::read_dir(&dist)?.count(), 1);
    let bytes = fs::read(dist.join("registry.json"))?;
    let document = Document::parse(&bytes, &ReaderPolicy::default())?;
    assert_eq!(document.value()["spec_revision"], future);
    assert!(document.providers()[0].get("auto_sync").is_none());
    let bundled = fs::read(root.path().join("apps/bitrouter/registry-dist/source.json"))?;
    let source: Value = serde_json::from_slice(&bundled)?;
    assert_eq!(source["spec_revision"], future);
    assert!(
        source["source"]
            .as_str()
            .is_some_and(|url| url.ends_with("/registry-v1/dist/registry/v1/registry.json"))
    );
    fs::create_dir(dist.join(future))?;
    fs::write(dist.join(future).join("registry.json"), bytes)?;
    assert!(build(root.path(), true).is_err());
    let provider = sources
        .files
        .get_mut(&root.path().join("registry/providers/test.yaml"))
        .context("fixture provider")?;
    provider["auto_sync"]["feeds"] = json!([]);
    assert!(validate_feeds(provider).is_err());
    Ok(())
}

#[test]
fn deterministic_build_preserves_raw_data_and_recommendation_removal_never_deletes_inventory()
-> Result<()> {
    let root = fixture()?;
    build(root.path(), false)?;
    build(root.path(), true)?;
    let before = fs::read(root.path().join("dist/registry/v1/registry.json"))?;
    let document = Document::parse(&before, &ReaderPolicy::default())?;
    assert_eq!(document.value()["future"], json!({"opaque":true}));
    assert_eq!(
        document.providers()[0]["models"][0]["future"]["private"]["$serde_json::private::Number"],
        "opaque"
    );
    atomic_write(&root.path().join("registry/models/org.yaml"), b"[]\n")?;
    build(root.path(), false)?;
    let after = Document::parse(
        &fs::read(root.path().join("dist/registry/v1/registry.json"))?,
        &ReaderPolicy::default(),
    )?;
    assert!(after.models().is_empty());
    assert_eq!(after.providers(), document.providers());
    Ok(())
}

#[test]
fn discovery_exclusions_remove_recommendations_without_changing_inventory() -> Result<()> {
    let root = fixture()?;
    let mut sources = Sources::load(root.path())?;
    let before = sources.document()?;
    sources.files.insert(
        root.path().join("registry/model-discovery.yaml"),
        json!(DiscoveryPolicy {
            tombstones: vec![json!({
                "id": "org/model",
                "source_url": "https://example.com/evidence",
                "recorded_at": "2026-10-22T00:00:00Z",
                "reason": "Publisher withdrew the recommendation"
            })],
            ..Default::default()
        }),
    );
    let snapshot = json!({"data": [{"id": "org/model"}]});
    discovery::apply(
        &mut sources,
        &snapshot,
        &identity_ids(&snapshot)?,
        Utc::now(),
    )?;
    let after = sources.document()?;
    assert!(after.models().is_empty());
    assert_eq!(after.providers(), before.providers());
    Ok(())
}

#[test]
fn global_identity_gate_scans_unchanged_inactive_and_noncurated_bindings() -> Result<()> {
    let root = fixture()?;
    let sources = Sources::load(root.path())?;
    let document = sources.document()?;
    let ids = identity_ids(&json!({"data":[{"id":"org/model"}]}))?;
    validate_bindings(&document, &sources.files[&sources.identities], Some(&ids))?;
    assert!(
        validate_bindings(
            &document,
            &sources.files[&sources.identities],
            Some(&BTreeSet::new())
        )
        .is_err()
    );
    let mut value = document.into_value();
    value["data"]["models"] = json!([]);
    value["data"]["providers"][0]["status"] = json!("withdrawn");
    let document = Document::from_value(value, &ReaderPolicy::default())?;
    assert!(
        validate_bindings(
            &document,
            &sources.files[&sources.identities],
            Some(&BTreeSet::new())
        )
        .is_err()
    );
    assert!(identity_ids(&json!({"data":[{"id":"org/model"}],"total_count":2})).is_err());
    assert!(
        identity_ids(
            &json!({"data":[{"id":"org/model"}],"links":{"next":"https://example.com/next"}})
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn identity_repair_candidate_is_explicit_preserves_native_data_and_passes_admission() -> Result<()>
{
    let root = fixture()?;
    let original = Sources::load(root.path())?;
    let before = original.digest()?;
    let mut candidate = original.clone();
    let provider_path = root.path().join("registry/providers/test.yaml");
    let missing = "org/model:free";
    candidate
        .files
        .get_mut(&provider_path)
        .context("provider")?["models"][0]["canonical_id"] = json!(missing);
    candidate
        .files
        .get_mut(&candidate.identities)
        .context("ledger")?[0]["canonical_id"] = json!(missing);
    candidate
        .files
        .get_mut(&root.path().join("registry/models/org.yaml"))
        .context("models")?[0]["id"] = json!(missing);
    let ledger = candidate.files[&candidate.identities].clone();
    let provider = candidate.files[&provider_path].clone();
    // A similar current ID is evidence of neither a rename nor a paid/free alias.
    let snapshot = json!({"data":[{"id":"org/model"}],"total_count":1,"links":{"next":null}});
    let ids = identity_ids(&snapshot)?;
    let prior = candidate.document()?;
    assert!(
        validate_bindings(&prior, &ledger, Some(&ids)).is_err(),
        "default admission must still reject missing references"
    );
    let repairs = identity_repairs::stage(&mut candidate, &snapshot)?;
    assert_eq!(
        repairs,
        vec![
            json!({"kind":"remove_recommendation","canonical_id":missing,"reason":"canonical_id_not_found"}),
            json!({"kind":"unbind_offer","provider":"test","provider_model_id":"Native/A","canonical_id":missing,"reason":"canonical_id_not_found"})
        ]
    );
    let mut expected = provider;
    expected["models"][0]
        .as_object_mut()
        .context("offer")?
        .remove("canonical_id");
    assert_eq!(candidate.files[&provider_path], expected);
    assert_eq!(candidate.files[&candidate.identities], ledger);
    assert_eq!(Sources::load(root.path())?.digest()?, before);
    let document = candidate.document()?;
    assert!(document.models().is_empty());
    validate_bindings(&document, &ledger, Some(&ids))?;
    assert!(identity_repairs::stage(&mut candidate, &snapshot)?.is_empty());
    materialize_bindings(
        candidate
            .files
            .get_mut(&provider_path)
            .context("provider")?,
        &ledger,
        &ids,
    )?;
    assert_eq!(candidate.files[&provider_path], expected);
    let outputs = build_outputs(root.path(), &candidate)?;
    candidate.publish(&original, &outputs)?;
    let reloaded = Sources::load(root.path())?;
    assert_eq!(reloaded.digest()?, candidate.digest()?);
    validate_bindings(&reloaded.document()?, &ledger, Some(&ids))?;
    build(root.path(), true)?;

    // A later return restores the exact reviewed binding, never a guessed ID.
    materialize_bindings(
        candidate
            .files
            .get_mut(&provider_path)
            .context("provider")?,
        &ledger,
        &[missing.to_owned()].into(),
    )?;
    assert_eq!(
        candidate.files[&provider_path]["models"][0]["canonical_id"],
        missing
    );
    Ok(())
}

#[test]
fn identity_repairs_require_complete_evidence_and_valid_existing_bindings() -> Result<()> {
    let root = fixture()?;
    let mut candidate = Sources::load(root.path())?;
    let before = candidate.digest()?;
    for snapshot in [
        json!({"data":[]}),
        json!({"data":[{"id":"org/model"}],"total_count":2}),
        json!({"data":[{"id":"org/model"}],"links":{"next":"https://example.com/next"}}),
        json!({"data":[{"id":"org/model"},{"id":"org/model"}]}),
    ] {
        assert!(identity_repairs::stage(&mut candidate, &snapshot).is_err());
        assert_eq!(candidate.digest()?, before);
    }
    let snapshot = json!({"data":[{"id":"org/model"}]});
    assert!(identity_repairs::stage(&mut candidate, &snapshot)?.is_empty());
    assert_eq!(candidate.digest()?, before);
    let provider_path = root.path().join("registry/providers/test.yaml");
    candidate
        .files
        .get_mut(&provider_path)
        .context("provider")?["models"][0]["canonical_id"] = json!("org/unverified");
    let conflicting = candidate.digest()?;
    assert!(identity_repairs::stage(&mut candidate, &snapshot).is_err());
    assert_eq!(candidate.digest()?, conflicting);
    Ok(())
}

#[test]
fn identity_repairs_include_noncurated_inactive_offers_and_leave_current_bindings() -> Result<()> {
    let root = fixture()?;
    let mut candidate = Sources::load(root.path())?;
    let provider_path = root.path().join("registry/providers/test.yaml");
    let existing = candidate.files[&provider_path]["models"][0].clone();
    let mut inactive = existing.clone();
    inactive["provider_model_id"] = json!("Native/Inactive");
    inactive["canonical_id"] = json!("org/inactive");
    inactive["status"] = json!("withdrawn");
    candidate
        .files
        .get_mut(&provider_path)
        .context("provider")?["models"]
        .as_array_mut()
        .context("models")?
        .push(inactive.clone());
    let mut identity = candidate.files[&candidate.identities][0].clone();
    identity["canonical_id"] = json!("org/inactive");
    identity["bindings"][0]["provider_model_id"] = json!("Native/Inactive");
    candidate
        .files
        .get_mut(&candidate.identities)
        .context("ledger")?
        .as_array_mut()
        .context("entries")?
        .push(identity);
    let repairs = identity_repairs::stage(&mut candidate, &json!({"data":[{"id":"org/model"}]}))?;
    assert_eq!(repairs.len(), 1);
    assert_eq!(repairs[0]["provider_model_id"], "Native/Inactive");
    inactive
        .as_object_mut()
        .context("inactive")?
        .remove("canonical_id");
    assert_eq!(
        candidate.files[&provider_path]["models"],
        json!([existing, inactive])
    );
    assert_eq!(candidate.document()?.models().len(), 1);
    Ok(())
}
#[test]
fn source_directory_swap_and_crash_recovery_keep_complete_transactions() -> Result<()> {
    let root = fixture()?;
    let original = Sources::load(root.path())?;
    let mut next = Sources::load(root.path())?;
    next.files.get_mut(&next.manifest).context("manifest")?["as_of"] =
        json!("2026-10-22T01:00:00Z");
    next.document()?;
    next.publish(&original, &build_outputs(root.path(), &next)?)?;
    assert_eq!(Sources::load(root.path())?.digest()?, next.digest()?);
    let transaction = root.path().join(".registry-publication");
    fs::create_dir(&transaction)?;
    fs::rename(root.path().join("registry"), transaction.join("previous"))?;
    recover_publication(root.path())?;
    assert_eq!(Sources::load(root.path())?.digest()?, next.digest()?);
    assert!(!transaction.exists());
    Ok(())
}

#[test]
fn published_candidate_matches_reloaded_sources_and_audit_digest() -> Result<()> {
    let root = fixture()?;
    let original = Sources::load(root.path())?;
    let mut candidate = original.clone();
    // Feed adapters and discovery insert fields in a different order from the
    // YAML reader. Include nested objects, arrays, and an exact decimal lexeme.
    let metadata = bitrouter_registry::document::parse_json(
        br#"{"z":[{"z":true,"a":0.100000000000000000000000001},"second"],"a":"first"}"#,
    )?;
    let manifest = candidate
        .files
        .get_mut(&candidate.manifest)
        .context("manifest")?;
    manifest["as_of"] = json!("2026-10-22T01:00:00Z");
    manifest["future"] = metadata.clone();
    manifest["data"] = json!({"future_index":metadata});
    candidate
        .files
        .get_mut(&root.path().join("registry/models/org.yaml"))
        .context("models")?[0]["future"] = metadata.clone();
    let provider = candidate
        .files
        .get_mut(&root.path().join("registry/providers/test.yaml"))
        .context("provider")?;
    provider["future"] = metadata.clone();
    provider["models"][0]["future"] = metadata.clone();
    provider["defaults"] = json!({"interfaces":[{"protocol":"messages","operation":"generation"}]});
    provider["models"][0]
        .as_object_mut()
        .context("model")?
        .remove("interfaces");
    candidate
        .files
        .get_mut(&candidate.identities)
        .context("identities")?[0]["future"] = metadata.clone();

    let outputs = build_outputs(root.path(), &candidate)?;
    let digest = candidate.digest()?;
    let document = candidate.document()?;
    let output_hash = Sha256::digest(rendered(&document)?);
    candidate.publish(&original, &outputs)?;

    validate(root.path())?;
    build(root.path(), true)?;
    let reloaded = Sources::load(root.path())?;
    assert_eq!(digest, reloaded.digest()?);
    assert_eq!(outputs, build_outputs(root.path(), &reloaded)?);
    for path in output_paths(root.path()) {
        assert_eq!(output_hash, Sha256::digest(fs::read(path)?));
    }
    let published = reloaded.document()?;
    assert_eq!(published.value()["future"], metadata);
    assert_eq!(published.value()["data"]["future_index"], metadata);
    assert_eq!(published.models()[0]["future"], metadata);
    assert_eq!(published.providers()[0]["future"], metadata);
    assert_eq!(published.providers()[0]["models"][0]["future"], metadata);
    assert_eq!(
        published.value()["future"]["z"][0]["a"].to_string(),
        "0.100000000000000000000000001"
    );
    Ok(())
}

#[test]
fn numeric_retention_uses_eligible_versions_and_trailing_zero_equivalence() -> Result<()> {
    let root = fixture()?;
    let mut sources = Sources::load(root.path())?;
    let policy = sources
        .manifest
        .parent()
        .context("parent")?
        .join("model-discovery.yaml");
    sources.files.insert(policy,json!(DiscoveryPolicy { families: vec![json!({"key":"org/model","pattern":"^org/model(?P<version>[0-9]+(?:\\.[0-9]+)*)$","retain_versions":1})], ..Default::default() }));
    let provider_path = root.path().join("registry/providers/test.yaml");
    let provider = sources.files.get_mut(&provider_path).context("provider")?;
    provider["models"] = json!([{"provider_model_id":"old","canonical_id":"org/model9","status":"active","interfaces":[{"protocol":"messages","operation":"generation"}]},{"provider_model_id":"new","canonical_id":"org/model10","status":"withdrawn","interfaces":[{"protocol":"messages","operation":"generation"}]}]);
    let snapshot = json!({"data":[{"id":"org/model9"},{"id":"org/model10"}]});
    let identities = identity_ids(&snapshot)?;
    sources.files.insert(
        sources.identities.clone(),
        json!([{"canonical_id":"org/model9"}]),
    );
    sources
        .files
        .insert(root.path().join("registry/models/org.yaml"), json!([]));
    discovery::apply(&mut sources, &snapshot, &identities, Utc::now())?;
    assert_eq!(
        sources.files[&root.path().join("registry/models/org.yaml")][0]["id"],
        "org/model9"
    );
    assert_eq!(
        sources.files[&provider_path]["models"][1]["status"],
        "withdrawn"
    );
    Ok(())
}

#[test]
fn late_output_failure_and_concurrent_unrelated_edits_preserve_prior_tree() -> Result<()> {
    let root = fixture()?;
    build(root.path(), false)?;
    let original = Sources::load(root.path())?;
    let prior = fs::read(root.path().join("dist/registry/v1/registry.json"))?;
    let mut next = original.clone();
    next.files.get_mut(&next.manifest).context("manifest")?["as_of"] =
        json!("2026-10-22T01:00:00Z");
    let outputs = build_outputs(root.path(), &next)?;
    let mut visited_outputs = Vec::new();
    assert!(
        next.publish_with(&original, &outputs, |index| {
            visited_outputs.push(index);
            if index == 2 {
                bail!("injected late write failure")
            }
            Ok(())
        })
        .is_err()
    );
    assert_eq!(visited_outputs, [0, 1, 2]);
    assert_eq!(
        Sources::load(root.path())?.tree_digest,
        original.tree_digest
    );
    assert_eq!(
        fs::read(root.path().join("dist/registry/v1/registry.json"))?,
        prior
    );
    assert!(!root.path().join(".registry-publication").exists());
    fs::write(
        root.path().join("registry/README.md"),
        "concurrent user edit",
    )?;
    assert!(next.publish(&original, &outputs).is_err());
    assert_eq!(
        fs::read_to_string(root.path().join("registry/README.md"))?,
        "concurrent user edit"
    );
    assert_eq!(
        fs::read(root.path().join("dist/registry/v1/registry.json"))?,
        prior
    );
    Ok(())
}

#[test]
fn manifest_unknown_data_defaults_and_invalid_policy_are_handled_explicitly() -> Result<()> {
    let root = fixture()?;
    let mut sources = Sources::load(root.path())?;
    sources
        .files
        .get_mut(&sources.manifest)
        .context("manifest")?["data"] = json!({"future_index":{"opaque":true}});
    let path = root.path().join("registry/providers/test.yaml");
    let provider = sources.files.get_mut(&path).context("provider")?;
    provider["defaults"] =
        json!({"interfaces":[{"protocol":"messages","operation":"generation"}],"future":"kept"});
    provider["models"][0]
        .as_object_mut()
        .context("model")?
        .remove("interfaces");
    let document = sources.document()?;
    assert_eq!(document.value()["data"]["future_index"]["opaque"], true);
    assert_eq!(
        document.providers()[0]["models"][0]["interfaces"][0]["protocol"],
        "messages"
    );
    let provider = sources.files.get_mut(&path).context("provider")?;
    provider["models"][0]["interfaces"] = json!([]);
    assert!(sources.document().is_err()); // explicit [] does not inherit
    sources.files.insert(root.path().join("registry/model-discovery.yaml"),json!({"retain_versions":"bad","families":[{"key":"x","pattern":"(?P<version>[0-9]+)","retain_versions":"bad"}]}));
    assert!(
        discovery::validate(&sources.files[&root.path().join("registry/model-discovery.yaml")])
            .is_err()
    );
    for value in [json!(true), json!(42), json!({})] {
        assert!(identity_ids(&json!({"data":[{"id":"org/model"}],"has_more":value})).is_err());
        assert!(
            identity_ids(&json!({"data":[{"id":"org/model"}],"links":{"next":value}})).is_err()
        );
    }
    Ok(())
}

#[test]
fn registered_adapter_discovers_verified_usable_and_curated_new_model() -> Result<()> {
    let root = fixture()?;
    let mut sources = Sources::load(root.path())?;
    let feed = json!({"id":"catalog","kind":"openrouter_models","writes":["models","metadata"],"request":{"url":bitrouter_registry::openrouter::URL,"auth":{"kind":"none"}},"pagination":{"kind":"none"},"inventory":{"mode":"merge","scope":"public","complete":true,"allow_empty":false}});
    let provider = json!({"name":"openrouter","status":"active","billing":"usage","api_base":"https://openrouter.ai/api/v1","auth":{"kind":"none"},"models":[],"auto_sync":{"feeds":[feed]}});
    let snapshot = json!({"data":[{"id":"org/model11","name":"Model 11","architecture":{"input_modalities":["text","image"],"output_modalities":["text"]},"endpoints":["/api/v1/chat/completions"],"context_length":128000,"supported_parameters":["tools"]},{"id":"org/picture","architecture":{"input_modalities":["text"],"output_modalities":["image"]},"endpoints":["/api/v1/images"]},{"id":"org/model11:batch","architecture":{"input_modalities":["text"],"output_modalities":["text"]},"endpoints":[]}]});
    let ids = identity_ids(&snapshot)?;
    let observed = bitrouter_registry::openrouter::observation(&feed, &snapshot)?;
    assert_eq!(ids.len(), 3);
    assert_eq!(observed.models.len(), 2);
    let stamp = Utc::now();
    let (mut next, _) =
        bitrouter_registry::reconcile::apply(&provider, "catalog", &observed, &stamp)?;
    let mut ledger = json!([]);
    record_openrouter_bindings(&mut ledger, &provider, &observed, &stamp, &ids)?;
    assert!(!serde_json::to_string(&ledger)?.contains(":batch"));
    materialize_bindings(&mut next, &ledger, &ids)?;
    assert_eq!(
        next["models"][0]["interfaces"][0]["protocol"],
        "chat_completions"
    );
    assert!(next["models"][0]["interfaces"][0].get("pricing").is_none());
    assert_eq!(next["models"][1]["interfaces"], json!([]));
    sources
        .files
        .remove(&root.path().join("registry/providers/test.yaml"));
    sources
        .files
        .insert(root.path().join("registry/providers/openrouter.yaml"), next);
    sources.files.insert(sources.identities.clone(), ledger);
    sources
        .files
        .insert(root.path().join("registry/models/org.yaml"), json!([]));
    sources.files.insert(root.path().join("registry/model-discovery.yaml"),json!(DiscoveryPolicy { families: vec![json!({"key":"org/model","pattern":"^org/model(?P<version>[0-9]+)$","retain_versions":1})], ..Default::default() }));
    discovery::apply(&mut sources, &snapshot, &ids, Utc::now())?;
    let doc = sources.document()?;
    assert_eq!(doc.models()[0]["id"], "org/model11");
    assert!(!serde_json::to_string(doc.value())?.contains(":batch"));
    validate_bindings(&doc, &sources.files[&sources.identities], Some(&ids))?;
    let mut generic = observed;
    let pending = hold_unverified_bindings(
        &json!({"name":"other","models":[]}),
        &json!([]),
        &ids,
        &mut generic,
    )?;
    assert_eq!(pending.len(), 2);
    assert!(generic.models[0].value.get("canonical_id").is_none());
    Ok(())
}

#[test]
fn inherited_interface_supports_scoped_pricing_update_without_mutating_defaults() -> Result<()> {
    let price = json!({"id":"prices","kind":"v1_models","writes":["pricing"],"request":{"url":"https://example.com/prices","auth":{"kind":"none"}},"pagination":{"kind":"none"},"response":{"items_path":"/data","mapping":{"/id":"/provider_model_id","/cost":"/interfaces/0/pricing/input_tokens/no_cache"},"defaults":{"interfaces":[{"protocol":"messages","operation":"generation","pricing":{"kind":"token","currency":"USD"}}]}}});
    let mut provider = json!({"name":"test","status":"active","defaults":{"interfaces":[{"protocol":"messages","operation":"generation"}]},"models":[{"provider_model_id":"A","status":"active"}],"auto_sync":{"feeds":[price]}});
    let defaults = provider["defaults"].clone();
    inherit_interfaces(&mut provider)?;
    let observation =
        bitrouter_registry::mapping::normalize(&price, &[json!({"data":[{"id":"A","cost":2}]})])?;
    let stamp = Utc::now();
    let (next, _) =
        bitrouter_registry::reconcile::apply(&provider, "prices", &observation, &stamp)?;
    assert_eq!(
        next["models"][0]["interfaces"][0]["pricing"]["input_tokens"]["no_cache"],
        2
    );
    assert_eq!(next["defaults"], defaults);
    Ok(())
}

#[test]
fn explicit_unsupported_output_retracts_owned_text_interface() -> Result<()> {
    let feed = json!({"id":"catalog","kind":"openrouter_models","writes":["models","metadata"],"request":{"url":bitrouter_registry::openrouter::URL,"auth":{"kind":"none"}},"pagination":{"kind":"none"},"inventory":{"mode":"merge","scope":"public","complete":true,"allow_empty":false}});
    let provider =
        json!({"name":"openrouter","status":"active","models":[],"auto_sync":{"feeds":[feed]}});
    let initial = json!({"data":[{"id":"org/model","architecture":{"input_modalities":["text"],"output_modalities":["text"]},"endpoints":["/api/v1/chat/completions"]}]});
    let observation = bitrouter_registry::openrouter::observation(&feed, &initial)?;
    let stamp = Utc::now();
    let (one, _) =
        bitrouter_registry::reconcile::apply(&provider, "catalog", &observation, &stamp)?;
    assert_eq!(
        one["models"][0]["interfaces"][0]["protocol"],
        "chat_completions"
    );
    let next = json!({"data":[{"id":"org/model","architecture":{"input_modalities":["text"],"output_modalities":["image"]}}]});
    let observation = bitrouter_registry::openrouter::observation(&feed, &next)?;
    let stamp = Utc::now();
    let (two, _) = bitrouter_registry::reconcile::apply(&one, "catalog", &observation, &stamp)?;
    assert_eq!(two["models"][0]["interfaces"], json!([]));
    assert_eq!(two["models"][0]["model_types"], json!([]));
    Ok(())
}

#[test]
fn batch_references_cannot_be_published_through_manual_sources() -> Result<()> {
    for target in ["curated", "canonical", "native"] {
        let root = fixture()?;
        let mut sources = Sources::load(root.path())?;
        match target {
            "curated" => {
                sources
                    .files
                    .get_mut(&root.path().join("registry/models/org.yaml"))
                    .context("curated fixture")?[0]["id"] = json!("org/model:batch");
            }
            "canonical" => {
                sources
                    .files
                    .get_mut(&root.path().join("registry/providers/test.yaml"))
                    .context("provider fixture")?["models"][0]["canonical_id"] =
                    json!("org/model:batch");
            }
            "native" => {
                sources
                    .files
                    .insert(root.path().join("registry/models/org.yaml"), json!([]));
                sources
                    .files
                    .remove(&root.path().join("registry/providers/test.yaml"));
                sources.files.insert(root.path().join("registry/providers/openrouter.yaml"), json!({"name":"openrouter","status":"active","billing":"usage","api_base":"https://openrouter.ai/api/v1","auth":{"kind":"none"},"auto_sync":{"feeds":[{"id":"guide","kind":"manual","references":["https://example.org/catalog"]}]},"models":[{"provider_model_id":"org/model:batch","status":"active","interfaces":[]}]}));
            }
            _ => bail!("unexpected fixture target"),
        }
        let error = sources
            .document()
            .err()
            .context("batch reference was admitted")?;
        assert!(
            error.to_string().contains("batch catalog ID"),
            "{target}: {error:#}"
        );
    }
    Ok(())
}

#[test]
fn endpoint_removal_retracts_owned_chat_but_missing_evidence_preserves_it() -> Result<()> {
    let feed = json!({"id":"catalog","kind":"openrouter_models","writes":["models","metadata"],"request":{"url":bitrouter_registry::openrouter::URL,"auth":{"kind":"none"}},"pagination":{"kind":"none"},"inventory":{"mode":"merge","scope":"public","complete":true,"allow_empty":false}});
    let provider =
        json!({"name":"openrouter","status":"active","models":[],"auto_sync":{"feeds":[feed]}});
    let row = json!({"id":"org/model","architecture":{"input_modalities":["text"],"output_modalities":["text"]},"endpoints":["/api/v1/chat/completions"]});
    let observation = bitrouter_registry::openrouter::observation(&feed, &json!({"data":[row]}))?;
    let stamp = Utc::now();
    let (one, _) =
        bitrouter_registry::reconcile::apply(&provider, "catalog", &observation, &stamp)?;
    let mut cases = Vec::new();
    for endpoints in [None, Some(json!([])), Some(json!(["/api/v1/responses"]))] {
        let mut next = row.clone();
        next.as_object_mut().context("model")?.remove("endpoints");
        if let Some(value) = &endpoints {
            next["endpoints"] = value.clone();
        }
        cases.push((next, endpoints.is_none()));
    }
    let mut no_architecture = row.clone();
    no_architecture
        .as_object_mut()
        .context("model")?
        .remove("architecture");
    no_architecture["endpoints"] = json!([]);
    cases.push((no_architecture, false));
    let mut no_endpoints = row.clone();
    no_endpoints
        .as_object_mut()
        .context("model")?
        .remove("endpoints");
    no_endpoints["architecture"]["output_modalities"] = json!(["image"]);
    cases.push((no_endpoints, false));
    for (next, preserve) in cases {
        let observation =
            bitrouter_registry::openrouter::observation(&feed, &json!({"data":[next]}))?;
        let stamp = Utc::now();
        let (two, _) = bitrouter_registry::reconcile::apply(&one, "catalog", &observation, &stamp)?;
        if preserve {
            assert_eq!(
                two["models"][0]["interfaces"],
                one["models"][0]["interfaces"]
            );
        } else {
            assert_eq!(two["models"][0]["interfaces"], json!([]));
        }
    }
    Ok(())
}

#[test]
fn promotion_ordering_reads_unsupported_beta_timestamps_without_executing_them() -> Result<()> {
    let old=br#"{"version":1,"spec_revision":"1.0.0-beta.1","as_of":"2026-10-22T00:00:00Z","obsolete":{"shape":true}}"#;
    assert!(Document::parse(old, &ReaderPolicy::default()).is_err());
    assert_eq!(
        promoted_as_of(old)?.to_rfc3339(),
        "2026-10-22T00:00:00+00:00"
    );
    assert!(
        promoted_as_of(br#"{"version":2,"spec_revision":"2.0.0","as_of":"2026-10-22T00:00:00Z"}"#)
            .is_err()
    );
    Ok(())
}

#[test]
fn content_revision_and_pending_proposal_are_stable_across_fresh_checks() -> Result<()> {
    let root = fixture()?;
    let accepted = Sources::load(root.path())?;
    let path = root.path().join("registry/models/org.yaml");
    let first: chrono::DateTime<Utc> = "2026-11-01T00:00:00Z".parse()?;
    let later: chrono::DateTime<Utc> = "2026-11-02T00:00:00Z".parse()?;
    let mut pending = accepted.clone();
    pending.files.get_mut(&path).context("models")?[0]["context_window"] = json!(4096);
    pending
        .files
        .get_mut(&pending.manifest)
        .context("manifest")?["as_of"] = json!(first);
    content::finalize(&mut pending, &accepted, None, first)?;
    let mut repeated = pending.clone();
    repeated
        .files
        .get_mut(&repeated.manifest)
        .context("manifest")?["as_of"] = json!(later);
    repeated.files.get_mut(&path).context("models")?[0]["curation"]["checked_at"] = json!(later);
    content::finalize(&mut repeated, &accepted, Some(&pending), later)?;
    assert_eq!(repeated.digest()?, pending.digest()?);
    assert_eq!(
        rendered(&repeated.document()?)?,
        rendered(&pending.document()?)?
    );
    let mut changed = repeated.clone();
    changed.files.get_mut(&path).context("models")?[0]["context_window"] = json!(8192);
    changed
        .files
        .get_mut(&changed.manifest)
        .context("manifest")?["as_of"] = json!(later);
    content::finalize(&mut changed, &accepted, Some(&pending), later)?;
    assert_eq!(
        changed.files[&path][0]["curation"]["checked_at"],
        json!(later)
    );
    assert_ne!(
        rendered(&changed.document()?)?,
        rendered(&pending.document()?)?
    );
    let mut restored = accepted.clone();
    restored
        .files
        .get_mut(&restored.manifest)
        .context("manifest")?["as_of"] = json!(later);
    content::finalize(&mut restored, &accepted, Some(&pending), later)?;
    assert_eq!(restored.digest()?, accepted.digest()?);
    Ok(())
}

#[test]
fn content_comparison_preserves_signed_unknown_numbers_and_exact_noop_bytes() -> Result<()> {
    let root = fixture()?;
    let mut accepted = Sources::load(root.path())?;
    let path = root.path().join("registry/providers/test.yaml");
    accepted.files.get_mut(&path).context("provider")?["future_number"] =
        bitrouter_registry::document::parse_json(b"-1.00")?;
    let mut candidate = accepted.clone();
    let now: chrono::DateTime<Utc> = "2026-11-02T00:00:00Z".parse()?;
    candidate.files.get_mut(&path).context("provider")?["future_number"] = json!(-1);
    candidate
        .files
        .get_mut(&candidate.manifest)
        .context("manifest")?["as_of"] = json!(now);
    content::finalize(&mut candidate, &accepted, None, now)?;
    assert_eq!(candidate.digest()?, accepted.digest()?);
    assert_eq!(
        rendered(&candidate.document()?)?,
        rendered(&accepted.document()?)?
    );
    Ok(())
}

#[test]
fn pending_new_binding_reuses_its_own_verification_time() -> Result<()> {
    let root = fixture()?;
    let accepted = Sources::load(root.path())?;
    let mut pending = accepted.clone();
    pending.files.get_mut(&pending.identities).context("ledger")?[0]["bindings"].as_array_mut().context("bindings")?.push(json!({"provider":"other","provider_model_id":"B","source_url":"https://example.com/evidence","verified_at":"2026-11-01T00:00:00Z"}));
    let mut candidate = pending.clone();
    let now: chrono::DateTime<Utc> = "2026-11-02T00:00:00Z".parse()?;
    candidate
        .files
        .get_mut(&candidate.identities)
        .context("ledger")?[0]["bindings"][1]["verified_at"] = json!(now);
    content::finalize(&mut candidate, &accepted, Some(&pending), now)?;
    assert_eq!(
        candidate.files[&candidate.identities],
        pending.files[&pending.identities]
    );
    Ok(())
}

#[test]
fn pending_recommendation_sets_are_stable_and_future_evidence_is_rejected() -> Result<()> {
    let root = fixture()?;
    let accepted = Sources::load(root.path())?;
    let path = root.path().join("registry/models/org.yaml");
    let first: chrono::DateTime<Utc> = "2026-11-01T00:00:00Z".parse()?;
    let later: chrono::DateTime<Utc> = "2026-11-02T00:00:00Z".parse()?;
    let mut pending = accepted.clone();
    pending.files.get_mut(&path).context("models")?[0]["input_modalities"] =
        json!(["text", "image"]);
    pending
        .files
        .get_mut(&pending.manifest)
        .context("manifest")?["as_of"] = json!(first);
    content::finalize(&mut pending, &accepted, None, first)?;
    let mut repeated = pending.clone();
    repeated.files.get_mut(&path).context("models")?[0]["input_modalities"] =
        json!(["image", "text"]);
    repeated
        .files
        .get_mut(&repeated.manifest)
        .context("manifest")?["as_of"] = json!(later);
    content::finalize(&mut repeated, &accepted, Some(&pending), later)?;
    assert_eq!(repeated.digest()?, pending.digest()?);
    pending.files.get_mut(&path).context("models")?[0]["curation"]["checked_at"] =
        json!("2026-12-01T00:00:00Z");
    let mut repeated = pending.clone();
    assert!(content::finalize(&mut repeated, &accepted, Some(&pending), later).is_err());
    Ok(())
}

#[test]
fn pending_provider_set_representation_and_policy_scope_are_respected() -> Result<()> {
    let root = fixture()?;
    let accepted = Sources::load(root.path())?;
    let path = root.path().join("registry/providers/test.yaml");
    let model_path = root.path().join("registry/models/org.yaml");
    let first: chrono::DateTime<Utc> = "2026-11-01T00:00:00Z".parse()?;
    let later: chrono::DateTime<Utc> = "2026-11-02T00:00:00Z".parse()?;
    let feed = json!({"id":"catalog","kind":"v1_models","writes":["models","metadata"],"request":{"url":"https://example.com/models","auth":{"kind":"none"}},"pagination":{"kind":"none"},"inventory":{"mode":"merge","scope":"public","complete":false},"response":{"items_path":"/data","mapping":{"/id":"/provider_model_id"},"defaults":{"status":"active","interfaces":[]}}});
    let mut pending = accepted.clone();
    pending.files.get_mut(&path).context("provider")?["auto_sync"] = json!({"feeds":[feed]});
    pending.files.get_mut(&path).context("provider")?["models"].as_array_mut().context("models")?.push(json!({"provider_model_id":"B","status":"active","interfaces":[],"model_types":["language","decision"],"availability":{"source_url":"https://example.com/models","scope":"public","checked_at":first},"sync":{"owner":"catalog","field_owners":{"/status":"catalog","/model_types":"catalog"}}}));
    pending
        .files
        .get_mut(&pending.manifest)
        .context("manifest")?["as_of"] = json!(first);
    let mut current_base = accepted.clone();
    current_base.files.get_mut(&path).context("provider")?["auto_sync"] = json!({"feeds":[feed]});
    let mut candidate = pending.clone();
    candidate.files.get_mut(&path).context("provider")?["models"][1]["model_types"] =
        json!(["decision", "language"]);
    candidate.files.get_mut(&path).context("provider")?["models"][1]["availability"]["checked_at"] =
        json!(later);
    candidate
        .files
        .get_mut(&candidate.manifest)
        .context("manifest")?["as_of"] = json!(later);
    content::finalize(&mut candidate, &current_base, Some(&pending), later)?;
    assert_eq!(candidate.digest()?, pending.digest()?);
    // A new reference page cannot restamp an unchanged pending observation.
    candidate.files.get_mut(&path).context("provider")?["auto_sync"]["feeds"]
        .as_array_mut()
        .context("feeds")?
        .push(json!({"id":"docs","kind":"manual","references":["https://example.com/docs"]}));
    candidate.files.get_mut(&path).context("provider")?["models"][1]["availability"]["checked_at"] =
        json!(later);
    content::finalize(&mut candidate, &current_base, Some(&pending), later)?;
    assert_eq!(
        candidate.files[&path]["models"][1]["availability"]["checked_at"],
        json!(first)
    );
    pending.files.get_mut(&model_path).context("models")?[0]["context_window"] = json!(8192);
    pending.files.get_mut(&model_path).context("models")?[0]["curation"]["checked_at"] =
        json!(first);
    let mut candidate = pending.clone();
    let policy = root.path().join("registry/model-discovery.yaml");
    candidate.files.get_mut(&policy).context("policy")?["deprecation_days"] = json!(7);
    candidate
        .files
        .get_mut(&candidate.manifest)
        .context("manifest")?["as_of"] = json!(later);
    content::finalize(&mut candidate, &current_base, Some(&pending), later)?;
    assert_eq!(
        candidate.files[&model_path][0]["curation"]["checked_at"],
        json!(later)
    );
    Ok(())
}

#[test]
fn unknown_root_arrays_remain_ordered_content() -> Result<()> {
    let root = fixture()?;
    let accepted = Sources::load(root.path())?;
    let path = root.path().join("registry/models/org.yaml");
    let first: chrono::DateTime<Utc> = "2026-11-01T00:00:00Z".parse()?;
    let later: chrono::DateTime<Utc> = "2026-11-02T00:00:00Z".parse()?;
    let mut pending = accepted.clone();
    pending.files.get_mut(&path).context("models")?[0]["capabilities"] = json!(["a", "b"]);
    pending
        .files
        .get_mut(&pending.manifest)
        .context("manifest")?["as_of"] = json!(first);
    content::finalize(&mut pending, &accepted, None, first)?;
    let mut candidate = pending.clone();
    candidate.files.get_mut(&path).context("models")?[0]["capabilities"] = json!(["b", "a"]);
    candidate
        .files
        .get_mut(&candidate.manifest)
        .context("manifest")?["as_of"] = json!(later);
    content::finalize(&mut candidate, &accepted, Some(&pending), later)?;
    assert_eq!(candidate.files[&path][0]["capabilities"], json!(["b", "a"]));
    assert_eq!(
        candidate.files[&path][0]["curation"]["checked_at"],
        json!(later)
    );
    Ok(())
}

#[test]
fn first_source_publication_is_already_stable_after_reload() -> Result<()> {
    let root = fixture()?;
    let original = Sources::load(root.path())?;
    let mut candidate = original.clone();
    let path = root.path().join("registry/models/org.yaml");
    candidate.files.get_mut(&path).context("models")?[0]["curation"]["expires_at"] =
        json!("2026-12-01T00:00:00Z");
    candidate.files.get_mut(&path).context("models")?[0]["name"] = json!("New display name");
    candidate.publish(&original, &build_outputs(root.path(), &candidate)?)?;
    let first = fs::read(&path)?;
    let reloaded = Sources::load(root.path())?;
    assert_eq!(first, source::render(&reloaded.files[&path])?.into_bytes());
    let outputs = build_outputs(root.path(), &reloaded)?;
    reloaded.publish(&reloaded, &outputs)?;
    assert_eq!(first, fs::read(path)?);
    Ok(())
}
