//! Model names claimed by the models.dev v2 catalog.
//!
//! The repository ledger decides which canonical names exist. A catalog claim
//! may add a name or a binding, but never changes or removes a reviewed one.
//! <https://github.com/anomalyco/models.dev#experimental-v2>

use super::*;
use serde::Deserialize;

/// Registered identity source name.
pub(super) const KIND: &str = "models_dev";
/// Complete catalog, including specialized model types.
pub(super) const URL: &str = "https://models.dev/experimental/v2.0/api.json";

/// Only the fields used here are decoded, so catalog growth costs no node budget.
#[derive(Deserialize)]
pub(super) struct Catalog(BTreeMap<String, Host>);

#[derive(Deserialize)]
struct Host {
    id: String,
    models: BTreeMap<String, Model>,
}

#[derive(Deserialize)]
struct Model {
    id: String,
    canonical_id: Option<String>,
    name: Option<String>,
    description: Option<String>,
    limit: Option<Limit>,
    modalities: Option<Modalities>,
}

#[derive(Deserialize)]
struct Limit {
    context: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Modalities {
    input: Vec<String>,
    output: Vec<String>,
}

/// Reviewed ledger changes and the claims that still need a person.
#[derive(Default)]
pub(super) struct Discovery {
    pub added: Vec<Value>,
    pub pending: Vec<Value>,
    pub disagreements: Vec<Value>,
}

/// Validate the source declaration without network access.
pub(super) fn validate(manifest: &Value) -> Result<()> {
    let source = &manifest["identity_source"];
    let request = &source["request"];
    if source["kind"] != KIND
        || request["url"] != URL
        || request["auth"]["kind"] != "none"
        || request.get("query").is_some()
        || request.get("headers").is_some()
    {
        bail!("identity source must request the complete public models.dev v2 catalog");
    }
    hosts(manifest).map(|_| ())
}

/// Registry provider name to models.dev provider key.
fn hosts(manifest: &Value) -> Result<BTreeMap<&str, &str>> {
    manifest["identity_source"]["providers"]
        .as_object()
        .filter(|map| !map.is_empty())
        .context("identity source needs a provider map")?
        .iter()
        .map(|(name, host)| {
            let host = host
                .as_str()
                .filter(|host| !host.is_empty())
                .context("identity provider keys must be nonempty strings")?;
            Ok((name.as_str(), host))
        })
        .collect()
}

/// Decode a complete response and require every configured provider.
///
/// A partial catalog could make an existing model look new, so it is rejected.
pub(super) fn parse(bytes: &[u8], manifest: &Value) -> Result<Catalog> {
    let catalog: Catalog =
        serde_json::from_slice(bytes).context("models.dev v2 catalog has an unknown shape")?;
    for (name, key) in hosts(manifest)? {
        let host = catalog
            .0
            .get(key)
            .filter(|host| !host.models.is_empty())
            .with_context(|| format!("models.dev v2 has no models for provider {name}"))?;
        if key != host.id || host.models.iter().any(|(id, model)| *id != model.id) {
            bail!("models.dev v2 keys and IDs disagree for provider {name}");
        }
    }
    Ok(catalog)
}

/// Spelling key used only to detect a possible duplicate name, never to bind.
fn spelling(id: &str) -> String {
    id.rsplit('/')
        .next()
        .unwrap_or(id)
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Existing names, indexed by catalog claim and by spelling, aliases included.
#[derive(Default)]
struct Names {
    /// Names whose bindings carry different claims, so no claim proves them.
    disputed: BTreeSet<String>,
    claimed: BTreeMap<String, BTreeSet<String>>,
    spelled: BTreeMap<String, BTreeSet<String>>,
}

impl Names {
    fn spell(&mut self, id: &str, name: &str) {
        self.spelled
            .entry(spelling(id))
            .or_default()
            .insert(name.to_owned());
    }

    fn add(&mut self, name: &str, claim: Option<&str>) {
        self.spell(name, name);
        if let Some(claim) = claim {
            self.claimed
                .entry(claim.to_owned())
                .or_default()
                .insert(name.to_owned());
        }
    }

    /// Name for a claim, or why a person must decide and between which names.
    ///
    /// A native ID spelled unlike both names may be a free, faster or resized
    /// variant that the catalog folds into its base model.
    fn resolve(
        &self,
        claim: &str,
        native: &str,
    ) -> std::result::Result<String, (&'static str, BTreeSet<String>)> {
        let established = self.claimed.get(claim);
        let mut candidates = established.cloned().unwrap_or_default();
        for key in [spelling(claim), spelling(native)] {
            candidates.extend(self.spelled.get(&key).into_iter().flatten().cloned());
        }
        let name = match candidates.first() {
            None => claim,
            Some(name)
                if candidates.len() == 1
                    && (name == claim || established.is_some_and(|names| names.contains(name))) =>
            {
                name
            }
            Some(_) => return Err(("ambiguous_name", candidates)),
        };
        if self.disputed.contains(name) && spelling(name) != spelling(claim) {
            return Err(("disputed_name", candidates));
        }
        let native = spelling(native);
        let known = self.spelled.get(&native);
        if native != spelling(claim) && !known.is_some_and(|names| names.contains(name)) {
            return Err(("different_spelling", [name.to_owned()].into()));
        }
        Ok(name.to_owned())
    }
}

/// Add bindings for active unbound offers whose claim identifies one name.
pub(super) fn discover(
    sources: &mut Sources,
    catalog: &Catalog,
    now: chrono::DateTime<Utc>,
) -> Result<Discovery> {
    let manifest = sources.files[&sources.manifest].clone();
    let hosts = hosts(&manifest)?;
    let mut ledger = sources.files[&sources.identities].clone();
    let claim = |provider: &str, native: &str| {
        let model = catalog.0.get(*hosts.get(provider)?)?.models.get(native)?;
        model
            .canonical_id
            .as_deref()
            .filter(|id| canonical_id(id) && !openrouter::is_batch_variant(id))
    };
    let mut names = Names::default();
    let mut bound = BTreeSet::new();
    let mut result = Discovery::default();
    for entry in ledger.as_array().context("identity ledger")? {
        let name = entry["canonical_id"].as_str().context("ledger ID")?;
        names.add(name, None);
        let mut claims = BTreeSet::new();
        for binding in entry["bindings"].as_array().into_iter().flatten() {
            let provider = binding["provider"].as_str().context("binding provider")?;
            let native = binding["provider_model_id"]
                .as_str()
                .context("binding native ID")?;
            bound.insert((provider.to_owned(), native.to_owned()));
            if let Some(claim) = claim(provider, native) {
                names.add(name, Some(claim));
                claims.insert(claim);
            }
        }
        if claims.len() > 1 {
            names.disputed.insert(name.to_owned());
            result
                .disagreements
                .push(json!({"canonical_id":name,"models_dev_ids":claims}));
        }
    }
    // A reviewed alias stays a claim and a spelling of its name.
    for (alias, name) in ledger_aliases(&ledger)? {
        names.add(&name, Some(&alias));
        names.spell(&alias, &name);
    }
    let stamp = now.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
    let paths = sources
        .records("providers")
        .map(|(path, _)| path.clone())
        .collect::<Vec<_>>();
    for path in paths {
        let provider = sources.files.get_mut(&path).context("provider")?;
        let provider_name = provider["name"]
            .as_str()
            .context("provider name")?
            .to_owned();
        let offers = provider["models"].as_array_mut().context("models")?;
        let mut served = offers
            .iter()
            .filter(|offer| offer["status"] == "active")
            .filter_map(|offer| offer["canonical_id"].as_str().map(str::to_owned))
            .collect::<BTreeSet<_>>();
        let mut claims = BTreeMap::<String, Vec<(usize, String)>>::new();
        for (index, offer) in offers.iter().enumerate() {
            let native = offer["provider_model_id"].as_str().context("native ID")?;
            if offer["status"] != "active"
                || offer.get("canonical_id").is_some()
                || bound.contains(&(provider_name.clone(), native.to_owned()))
            {
                continue;
            }
            if let Some(claim) = claim(&provider_name, native) {
                claims
                    .entry(claim.to_owned())
                    .or_default()
                    .push((index, native.to_owned()));
            }
        }
        for (claim, natives) in claims {
            let mut hold = |native: &str, reason: &str, candidates: BTreeSet<String>| {
                result.pending.push(json!({"provider":provider_name,"provider_model_id":native,"models_dev_id":claim,"reason":reason,"candidates":candidates}));
            };
            // Several offers may differ in speed, price or data policy.
            let [(index, native)] = natives.as_slice() else {
                for (_, native) in &natives {
                    hold(native, "several_offers", BTreeSet::new());
                }
                continue;
            };
            let name = match names.resolve(&claim, native) {
                Ok(name) if served.contains(&name) => {
                    hold(native, "several_offers", [name].into());
                    continue;
                }
                Ok(name) => name,
                Err((reason, candidates)) => {
                    hold(native, reason, candidates);
                    continue;
                }
            };
            let new_name = record(&mut ledger, &name, &provider_name, native, &stamp)?;
            names.add(&name, Some(&claim));
            served.insert(name.clone());
            offers[*index]["canonical_id"] = json!(name);
            result.added.push(json!({"provider":provider_name,"provider_model_id":native,"canonical_id":name,"models_dev_id":claim,"new_name":new_name}));
        }
    }
    sources.files.insert(sources.identities.clone(), ledger);
    Ok(result)
}

/// Record evidence for one binding, creating its name when needed.
fn record(
    ledger: &mut Value,
    name: &str,
    provider: &str,
    native: &str,
    stamp: &str,
) -> Result<bool> {
    let entries = ledger.as_array_mut().context("identity ledger")?;
    let known = entries.iter().position(|e| e["canonical_id"] == name);
    let index = known.unwrap_or(entries.len());
    if known.is_none() {
        entries.push(json!({"canonical_id":name,"source_url":URL,"observed_at":stamp}));
    }
    entries[index]
        .as_object_mut()
        .context("identity entry")?
        .entry("bindings")
        .or_insert(json!([]))
        .as_array_mut()
        .context("identity bindings")?
        .push(json!({"provider":provider,"provider_model_id":native,"source_url":URL,"verified_at":stamp}));
    entries.sort_by(|a, b| a["canonical_id"].as_str().cmp(&b["canonical_id"].as_str()));
    Ok(known.is_none())
}

/// Descriptive facts for a recommendation, preferring the model's own lab.
pub(super) fn metadata(sources: &Sources, catalog: &Catalog, name: &str) -> Result<Value> {
    let hosts = hosts(&sources.files[&sources.manifest])?;
    let lab = name.split_once('/').map(|(lab, _)| lab);
    let models = sources.files[&sources.identities]
        .as_array()
        .context("identity ledger")?
        .iter()
        .find(|entry| entry["canonical_id"] == name)
        .and_then(|entry| entry["bindings"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|binding| {
            let host = *hosts.get(binding["provider"].as_str()?)?;
            let native = binding["provider_model_id"].as_str()?;
            Some((host, catalog.0.get(host)?.models.get(native)?))
        })
        .collect::<Vec<_>>();
    let Some((_, model)) = models
        .iter()
        .find(|(host, _)| Some(*host) == lab)
        .or(models.first())
    else {
        return Ok(json!({}));
    };
    let mut facts = json!({});
    if let Some(value) = &model.name {
        facts["name"] = json!(value);
    }
    if let Some(value) = &model.description {
        facts["description"] = json!(value);
    }
    if let Some(value) = model
        .limit
        .as_ref()
        .and_then(|limit| limit.context)
        .filter(|value| *value > 0)
    {
        facts["context_window"] = json!(value);
    }
    if let Some(modalities) = &model.modalities {
        for (key, types) in [
            ("input_modalities", &modalities.input),
            ("output_modalities", &modalities.output),
        ] {
            let kinds = types
                .iter()
                .filter_map(|t| modality(t))
                .collect::<BTreeSet<_>>();
            if !kinds.is_empty() {
                facts[key] = json!(kinds);
            }
        }
    }
    Ok(facts)
}

/// Registry modality for a catalog media type; unfamiliar types are omitted.
fn modality(media: &str) -> Option<&'static str> {
    match media.split('/').next()? {
        "text" => Some("text"),
        "image" => Some("image"),
        "audio" => Some("audio"),
        "video" => Some("video"),
        "application" if media == "application/pdf" => Some("file"),
        _ => None,
    }
}
