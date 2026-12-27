use super::*;

/// Sources with one provider whose offers and ledger come from the arguments.
fn sources(root: &Path, offers: &[&str], ledger: Value) -> Result<Sources> {
    let mut sources = Sources::load(root)?;
    let names = ledger
        .as_array()
        .context("ledger")?
        .iter()
        .flat_map(|entry| {
            entry["bindings"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|binding| binding["provider"] == "test")
                .map(|binding| (binding["provider_model_id"].clone(), &entry["canonical_id"]))
        })
        .collect::<Vec<_>>();
    let models = offers
        .iter()
        .map(|native| {
            let mut offer = json!({"provider_model_id":native,"status":"active","interfaces":[]});
            if let Some((_, name)) = names.iter().find(|(bound, _)| bound == native) {
                offer["canonical_id"] = (*name).clone();
            }
            offer
        })
        .collect::<Vec<_>>();
    sources
        .files
        .get_mut(&root.join("registry/providers/test.yaml"))
        .context("provider")?["models"] = json!(models);
    sources.files.insert(sources.identities.clone(), ledger);
    Ok(sources)
}

fn entry(name: &str, natives: &[&str]) -> Value {
    let bindings = natives
        .iter()
        .map(|native| json!({"provider":"test","provider_model_id":native,"source_url":"https://example.com/evidence","verified_at":"2026-10-22T00:00:00Z"}))
        .collect::<Vec<_>>();
    json!({"canonical_id":name,"source_url":"https://example.com/evidence","observed_at":"2026-10-22T00:00:00Z","bindings":bindings})
}

fn response(claims: &[(&str, &str)]) -> Result<Vec<u8>> {
    let models = claims
        .iter()
        .map(|(native, claim)| (*native, json!({"id":native,"canonical_id":claim})))
        .collect::<BTreeMap<_, _>>();
    Ok(serde_json::to_vec(
        &json!({"test-host":{"id":"test-host","models":models}}),
    )?)
}

#[test]
fn unambiguous_claims_add_names_once_and_never_change_existing_ones() -> Result<()> {
    let root = fixture()?;
    let ledger = json!([entry("z-ai/glm-5.4", &["glm-5.4"])]);
    let mut sources = sources(root.path(), &["glm-5.4", "opus-5-7", "GLM-5.4-Air"], ledger)?;
    let catalog = identities::parse(
        &response(&[
            ("glm-5.4", "zhipuai/glm-5.4"),
            ("opus-5-7", "anthropic/opus-5-7"),
        ])?,
        &sources.files[&sources.manifest],
    )?;
    let found = identities::discover(&mut sources, &catalog, Utc::now())?;
    assert_eq!(found.added.len(), 1);
    assert_eq!(found.added[0]["canonical_id"], "anthropic/opus-5-7");
    assert_eq!(found.added[0]["new_name"], true);
    assert!(found.pending.is_empty() && found.disagreements.is_empty());
    let offers = &sources.files[&root.path().join("registry/providers/test.yaml")]["models"];
    assert_eq!(offers[0]["canonical_id"], "z-ai/glm-5.4");
    assert_eq!(offers[1]["canonical_id"], "anthropic/opus-5-7");
    assert!(offers[2].get("canonical_id").is_none());
    sources
        .files
        .insert(root.path().join("registry/models/org.yaml"), json!([]));
    sources.document()?;

    let digest = sources.digest()?;
    let again = identities::discover(&mut sources, &catalog, Utc::now())?;
    assert!(again.added.is_empty());
    assert_eq!(sources.digest()?, digest);
    Ok(())
}

#[test]
fn an_established_claim_binds_another_provider_to_the_existing_name() -> Result<()> {
    let root = fixture()?;
    let mut ledger = entry("z-ai/glm-5.4", &["glm-5.4"]);
    ledger["bindings"][0]["provider"] = json!("other");
    let mut sources = sources(root.path(), &["zai-org/GLM-5.4"], json!([ledger]))?;
    sources
        .files
        .get_mut(&sources.manifest)
        .context("manifest")?["identity_source"]["providers"]["other"] = json!("other-host");
    let body = br#"{"test-host":{"id":"test-host","models":{"zai-org/GLM-5.4":{"id":"zai-org/GLM-5.4","canonical_id":"zhipuai/glm-5.4"}}},"other-host":{"id":"other-host","models":{"glm-5.4":{"id":"glm-5.4","canonical_id":"zhipuai/glm-5.4"}}}}"#;
    let catalog = identities::parse(body, &sources.files[&sources.manifest])?;
    let found = identities::discover(&mut sources, &catalog, Utc::now())?;
    assert_eq!(found.added[0]["canonical_id"], "z-ai/glm-5.4");
    assert_eq!(found.added[0]["new_name"], false);
    Ok(())
}

fn alias(id: &str) -> Value {
    json!({"id":id,"source_url":"https://example.com/evidence","verified_at":"2026-10-22T00:00:00Z"})
}

#[test]
fn a_reviewed_alias_is_published_and_never_becomes_a_second_name() -> Result<()> {
    let root = fixture()?;
    let mut old = entry("z-ai/glm-5.4", &[]);
    old["aliases"] = json!([alias("zhipuai/glm-5.4")]);
    let mut sources = sources(root.path(), &["glm-5.4"], json!([old]))?;
    let catalog = identities::parse(
        &response(&[("glm-5.4", "zhipuai/glm-5.4")])?,
        &sources.files[&sources.manifest],
    )?;
    let found = identities::discover(&mut sources, &catalog, Utc::now())?;
    assert_eq!(found.added[0]["canonical_id"], "z-ai/glm-5.4");
    assert_eq!(found.added[0]["new_name"], false);
    sources
        .files
        .insert(root.path().join("registry/models/org.yaml"), json!([]));
    assert_eq!(
        sources.document()?.value()["data"]["model_aliases"],
        json!({"zhipuai/glm-5.4":"z-ai/glm-5.4"})
    );
    Ok(())
}

#[test]
fn a_renamed_model_is_still_recognized_by_its_old_spelling() -> Result<()> {
    let mut renamed = entry("lab/jev-1.14.0", &[]);
    renamed["aliases"] = json!([alias("lab/jev-1.14")]);
    for (claim, bound) in [("lab/jev-1.14.0", true), ("other/jev-1.14", false)] {
        let root = fixture()?;
        let mut sources = sources(root.path(), &["jev-1.14"], json!([renamed]))?;
        let catalog = identities::parse(
            &response(&[("jev-1.14", claim)])?,
            &sources.files[&sources.manifest],
        )?;
        let found = identities::discover(&mut sources, &catalog, Utc::now())?;
        if bound {
            assert_eq!(found.added[0]["canonical_id"], "lab/jev-1.14.0");
            assert_eq!(found.added[0]["new_name"], false);
        } else {
            assert!(found.added.is_empty());
            assert_eq!(found.pending[0]["reason"], "ambiguous_name");
            assert_eq!(found.pending[0]["candidates"], json!(["lab/jev-1.14.0"]));
        }
    }
    Ok(())
}

#[test]
fn conflicting_or_unproven_aliases_are_rejected() -> Result<()> {
    let mut unproven = alias("new/a");
    unproven["source_url"] = json!("http://example.com");
    for (first, second) in [
        (json!([alias("org/b")]), json!([])),
        (json!([alias("org/a")]), json!([])),
        (json!([alias("new/a")]), json!([alias("new/a")])),
        (json!([alias("no-namespace")]), json!([])),
        (json!([unproven]), json!([])),
        (json!("new/a"), json!([])),
    ] {
        let mut ledger = json!([entry("org/a", &[]), entry("org/b", &[])]);
        ledger[0]["aliases"] = first.clone();
        ledger[1]["aliases"] = second;
        assert!(ledger_aliases(&ledger).is_err(), "{first}");
    }
    Ok(())
}

#[test]
fn uncertain_claims_are_reported_without_any_change() -> Result<()> {
    // (ledger, unbound offers, claims, reason)
    let cases = [
        // The same spelling under another lab may be the same model.
        (
            json!([entry("z-ai/glm-5.4", &[])]),
            vec!["glm-5.4"],
            vec![("glm-5.4", "zhipuai/glm-5.4")],
            "ambiguous_name",
        ),
        (
            json!([entry("org/a", &["a"]), entry("org/a:tee", &["a:tee"])]),
            vec!["A"],
            vec![("a", "org/a"), ("a:tee", "org/a"), ("A", "org/a")],
            "ambiguous_name",
        ),
        (
            json!([]),
            vec!["a", "lab/a"],
            vec![("a", "org/a"), ("lab/a", "org/a")],
            "several_offers",
        ),
        (
            json!([entry("org/a", &["a"])]),
            vec!["lab/a"],
            vec![("a", "org/a"), ("lab/a", "org/a")],
            "several_offers",
        ),
        (
            json!([]),
            vec!["a-free"],
            vec![("a-free", "org/a")],
            "different_spelling",
        ),
        // One name bound to two models proves neither claim.
        (
            json!([entry("org/k3", &["k3", "k2.8"])]),
            vec!["lab/k2.8"],
            vec![
                ("k3", "org/k3"),
                ("k2.8", "org/k2.8"),
                ("lab/k2.8", "org/k2.8"),
            ],
            "disputed_name",
        ),
    ];
    for (ledger, offers, claims, reason) in cases {
        let root = fixture()?;
        let mut sources = sources(root.path(), &offers, ledger.clone())?;
        // Bound offers are active only where the case is about a served name.
        if reason == "several_offers" && ledger != json!([]) {
            sources
                .files
                .get_mut(&root.path().join("registry/providers/test.yaml"))
                .context("provider")?["models"]
                .as_array_mut()
                .context("models")?
                .push(json!({"provider_model_id":"a","canonical_id":"org/a","status":"active","interfaces":[]}));
        }
        let before = sources.digest()?;
        let catalog = identities::parse(&response(&claims)?, &sources.files[&sources.manifest])?;
        let found = identities::discover(&mut sources, &catalog, Utc::now())?;
        assert!(found.added.is_empty(), "{reason}");
        assert_eq!(found.pending.len(), offers.len(), "{reason}");
        assert!(
            found.pending.iter().all(|p| p["reason"] == reason),
            "{reason}"
        );
        assert_eq!(found.disagreements.is_empty(), reason != "disputed_name");
        assert_eq!(sources.digest()?, before, "{reason}");
    }
    Ok(())
}

#[test]
fn unusable_claims_and_inactive_offers_are_ignored() -> Result<()> {
    let root = fixture()?;
    let mut sources = sources(root.path(), &["a", "b:batch", "c"], json!([]))?;
    sources
        .files
        .get_mut(&root.path().join("registry/providers/test.yaml"))
        .context("provider")?["models"][2]["status"] = json!("staging");
    let claims = [
        ("a", "no-namespace"),
        ("b:batch", "org/b:batch"),
        ("c", "org/c"),
    ];
    let catalog = identities::parse(&response(&claims)?, &sources.files[&sources.manifest])?;
    let found = identities::discover(&mut sources, &catalog, Utc::now())?;
    assert!(found.added.is_empty() && found.pending.is_empty());
    Ok(())
}

#[test]
fn partial_catalogs_and_other_sources_are_rejected() -> Result<()> {
    let root = fixture()?;
    let sources = Sources::load(root.path())?;
    let manifest = &sources.files[&sources.manifest];
    for body in [
        "{}",
        r#"{"test-host":{"id":"test-host","models":{}}}"#,
        r#"{"test-host":{"id":"renamed","models":{"a":{"id":"a"}}}}"#,
        r#"{"test-host":{"id":"test-host","models":{"a":{"id":"b"}}}}"#,
        r#"{"test-host":{"id":"test-host","models":[]}}"#,
        "truncated",
    ] {
        assert!(
            identities::parse(body.as_bytes(), manifest).is_err(),
            "{body}"
        );
    }
    identities::validate(manifest)?;
    for (field, value) in [
        ("kind", json!("openrouter")),
        ("providers", json!({})),
        ("providers", json!({"test":""})),
        (
            "request",
            json!({"url":identities::URL,"auth":{"kind":"none"},"query":{"type":"x"}}),
        ),
        (
            "request",
            json!({"url":"https://models.dev/api.json","auth":{"kind":"none"}}),
        ),
    ] {
        let mut manifest = manifest.clone();
        manifest["identity_source"][field] = value;
        assert!(identities::validate(&manifest).is_err(), "{field}");
    }
    Ok(())
}
