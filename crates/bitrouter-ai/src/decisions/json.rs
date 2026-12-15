//! Exact Decisions evidence, isolated from ordinary JSON's Cargo features.

use serde::{
    Deserialize, Serialize,
    de::{MapAccess, SeqAccess, Visitor},
};
use serde_json::{Value, value::RawValue};
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use super::{
    DecisionContent, DecisionInput, DecisionInputItem, DecisionInputPart, DecisionQuestion,
    DecisionRequest, DecisionToolItem,
};

/// A validated object or array of objects, retaining exact numeric evidence.
/// Construct from JSON text, not an already rounded `serde_json::Value`.
#[derive(Clone, Debug)]
pub struct JsonData(Box<RawValue>);

impl PartialEq for JsonData {
    fn eq(&self, other: &Self) -> bool {
        self.get() == other.get()
    }
}

impl JsonData {
    /// Parse strict JSON and enforce the Decisions JSON-part resource limits.
    pub fn from_json(text: &str) -> Result<Self, serde_json::Error> {
        let raw: &RawValue = serde_json::from_str(text)?;
        match raw.get().as_bytes().first() {
            Some(b'{') => {}
            Some(b'[') => {
                let items: Vec<&RawValue> = serde_json::from_str(raw.get())?;
                if !items.iter().all(|raw| raw.get().starts_with('{')) {
                    return Err(invalid());
                }
            }
            _ => return Err(invalid()),
        }
        let compact = compact_value(raw, 0, &Cell::new(0), 32, 10_000, &str::to_owned, None)?;
        if compact.len() > 256 * 1024 {
            return Err(invalid());
        }
        Ok(Self(RawValue::from_string(compact)?))
    }

    /// Compact, strict JSON suitable for forwarding and textual checks.
    pub fn get(&self) -> &str {
        self.0.get()
    }
}

impl Serialize for JsonData {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

pub(super) fn deserialize_data<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<JsonData, D::Error> {
    let raw = Box::<RawValue>::deserialize(d)?;
    JsonData::from_json(raw.get()).map_err(serde::de::Error::custom)
}

fn invalid() -> serde_json::Error {
    serde::de::Error::custom("invalid or oversized Decisions JSON evidence")
}

/// Redact string values and keys in captured native JSON without decoding
/// numeric evidence through binary64. The named identity field is omitted.
pub fn redact_json(
    raw: &RawValue,
    omit_key: &str,
    text: impl Fn(&str) -> String,
) -> Result<String, serde_json::Error> {
    compact_value(raw, 0, &Cell::new(0), 64, 8_388_608, &text, Some(omit_key))
}

// RawValue already validates numeric grammar. Keep those tokens verbatim and
// traverse literal containers directly: private serializer keys stay ordinary.
fn compact_value(
    raw: &RawValue,
    depth: usize,
    nodes: &Cell<usize>,
    max_depth: usize,
    max_nodes: usize,
    text: &dyn Fn(&str) -> String,
    omit: Option<&str>,
) -> Result<String, serde_json::Error> {
    if nodes.get() >= max_nodes {
        return Err(invalid());
    }
    nodes.set(nodes.get() + 1);
    match raw.get().as_bytes().first() {
        Some(b'{' | b'[') => {
            if depth >= max_depth {
                return Err(invalid());
            }
            let mut d = serde_json::Deserializer::from_str(raw.get());
            serde::Deserializer::deserialize_any(
                &mut d,
                ExactContainer {
                    depth,
                    nodes,
                    max_depth,
                    max_nodes,
                    text,
                    omit,
                },
            )
        }
        Some(b'"') => serde_json::to_string(&text(&serde_json::from_str::<String>(raw.get())?)),
        Some(_) => Ok(raw.get().to_owned()),
        None => Err(invalid()),
    }
}

struct ExactContainer<'a> {
    depth: usize,
    nodes: &'a Cell<usize>,
    max_depth: usize,
    max_nodes: usize,
    text: &'a dyn Fn(&str) -> String,
    omit: Option<&'a str>,
}
impl<'de> Visitor<'de> for ExactContainer<'_> {
    type Value = String;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON evidence container")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<String, A::Error> {
        let mut values = BTreeMap::new();
        let mut seen = BTreeSet::new();
        while let Some(key) = access.next_key::<String>()? {
            if !seen.insert(key.clone()) {
                return Err(serde::de::Error::custom("duplicate JSON evidence key"));
            }
            let raw: &'de RawValue = access.next_value()?;
            if self.omit == Some(key.as_str()) {
                continue;
            }
            values.insert(
                serde_json::to_string(&(self.text)(&key)).map_err(serde::de::Error::custom)?,
                compact_value(
                    raw,
                    self.depth + 1,
                    self.nodes,
                    self.max_depth,
                    self.max_nodes,
                    self.text,
                    self.omit,
                )
                .map_err(serde::de::Error::custom)?,
            );
        }
        Ok(format!(
            "{{{}}}",
            values
                .into_iter()
                .map(|(key, value)| format!("{key}:{value}"))
                .collect::<Vec<_>>()
                .join(",")
        ))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut access: A) -> Result<String, A::Error> {
        let mut values = Vec::new();
        while let Some(raw) = access.next_element::<&'de RawValue>()? {
            values.push(
                compact_value(
                    raw,
                    self.depth + 1,
                    self.nodes,
                    self.max_depth,
                    self.max_nodes,
                    self.text,
                    self.omit,
                )
                .map_err(serde::de::Error::custom)?,
            );
        }
        Ok(format!("[{}]", values.join(",")))
    }
}

pub(super) type Evidence = BTreeMap<String, JsonData>;

/// Auth-body inspection view. JSON evidence is opaque here; wire senders must
/// serialize the original typed data, never this projection.
pub fn opaque_request(raw: &RawValue) -> Result<Value, serde_json::Error> {
    let (mut value, evidence) = project_request(raw)?;
    for path in evidence.keys() {
        let part = value.pointer_mut(path).ok_or_else(invalid)?;
        *part = serde_json::json!({"type":"input_json","data":{}});
    }
    Ok(value)
}

/// Lift JSON evidence out before Serde's buffered enums can round it. Replace
/// the whole part (not its data) and restore its exact typed variant afterward.
pub(super) fn project_request(raw: &RawValue) -> Result<(Value, Evidence), serde_json::Error> {
    let mut evidence = Evidence::new();
    let value = project(raw, "", 0, &mut evidence)?;
    Ok((value, evidence))
}

fn project(
    raw: &RawValue,
    path: &str,
    depth: usize,
    evidence: &mut Evidence,
) -> Result<Value, serde_json::Error> {
    if depth > 64 {
        return Err(invalid());
    }
    match raw.get().as_bytes().first() {
        Some(b'{') => {
            let fields: BTreeMap<String, &RawValue> = serde_json::from_str(raw.get())?;
            let tokens: Vec<_> = path.split('/').skip(1).collect();
            let part = tokens.len() == 4
                && ((tokens[0] == "input" && matches!(tokens[2], "content" | "output"))
                    || (tokens[0] == "questions" && tokens[2] == "instructions"));
            if part
                && fields.get("type").is_some_and(|raw| {
                    serde_json::from_str::<String>(raw.get()).is_ok_and(|kind| kind == "input_json")
                })
            {
                if fields.len() != 2 {
                    return Err(invalid());
                }
                let data = fields.get("data").ok_or_else(invalid)?;
                evidence.insert(path.into(), JsonData::from_json(data.get())?);
                return Ok(serde_json::json!({"type":"input_text","text":""}));
            }
            let mut object = serde_json::Map::new();
            for (key, value) in fields {
                object.insert(
                    key.clone(),
                    project(value, &format!("{path}/{key}"), depth + 1, evidence)?,
                );
            }
            Ok(Value::Object(object))
        }
        Some(b'[') => {
            let items: Vec<&RawValue> = serde_json::from_str(raw.get())?;
            items
                .into_iter()
                .enumerate()
                .map(|(index, raw)| project(raw, &format!("{path}/{index}"), depth + 1, evidence))
                .collect::<Result<Vec<_>, _>>()
                .map(Value::Array)
        }
        _ => serde_json::from_str(raw.get()),
    }
}

pub(super) fn restore_request(
    request: &mut DecisionRequest,
    mut evidence: Evidence,
) -> Result<(), serde_json::Error> {
    fn restore(content: &mut DecisionContent, path: &str, evidence: &mut Evidence) {
        if let DecisionContent::Parts(parts) = content {
            for (index, part) in parts.iter_mut().enumerate() {
                if let Some(data) = evidence.remove(&format!("{path}/{index}")) {
                    *part = DecisionInputPart::InputJson { data };
                }
            }
        }
    }
    if let DecisionInput::Messages(items) = &mut request.input {
        for (index, item) in items.iter_mut().enumerate() {
            match item {
                DecisionInputItem::Message(message) => restore(
                    &mut message.content,
                    &format!("/input/{index}/content"),
                    &mut evidence,
                ),
                DecisionInputItem::Tool(
                    DecisionToolItem::FunctionCallOutput { output, .. }
                    | DecisionToolItem::CustomToolCallOutput { output, .. },
                ) => restore(output, &format!("/input/{index}/output"), &mut evidence),
                _ => {}
            }
        }
    }
    for (index, question) in request.questions.iter_mut().enumerate() {
        let (DecisionQuestion::Predicate { instructions, .. }
        | DecisionQuestion::Choice { instructions, .. }
        | DecisionQuestion::Score { instructions, .. }) = question;
        restore(
            instructions,
            &format!("/questions/{index}/instructions"),
            &mut evidence,
        );
    }
    if !evidence.is_empty() {
        return Err(invalid());
    }
    Ok(())
}
