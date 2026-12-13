//! Native Responses video observations and strict replay validation.
//!
//! An observed output may lack fields required for replay. Its single typed
//! payload remains hook-visible; no original JSON is hidden in metadata.
//! Source: OpenAI Node SDK c407729, responses.ts 12252–12672.

use serde::{Deserialize, Serialize};

/// Execution stays upstream or with the caller, never in the gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum VideoExecution {
    Server,
    Client,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum VideoStatus {
    InProgress,
    Completed,
    Incomplete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum VideoModality {
    Frames,
    Audio,
}

/// Native content and standalone items, never projected as ordinary files.
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type")]
pub enum ResponsesVideoContent {
    #[serde(rename = "input_video_reference")]
    Reference(
        #[cfg_attr(feature = "schema", schemars(schema_with = "reference_schema"))]
        ResponsesVideoReference,
    ),
    #[serde(rename = "video_metadata_call")]
    MetadataCall(VideoMetadataCall),
    #[serde(rename = "video_metadata_call_output")]
    MetadataOutput(VideoMetadataOutput),
    #[serde(rename = "video_read_call")]
    ReadCall(VideoReadCall),
    #[serde(rename = "video_read_call_output")]
    ReadOutput(VideoReadOutput),
}

#[cfg(feature = "schema")]
fn reference_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    use schemars::JsonSchema;
    let mut hosted = HostedVideoReference::json_schema(generator);
    let mut client = ClientVideoReference::json_schema(generator);
    // The outer internally-tagged item contributes `type`; make it a known
    // property in both closed source branches without opening unknown fields.
    for branch in [&mut hosted, &mut client] {
        if let Some(properties) = branch
            .as_object_mut()
            .and_then(|fields| fields.get_mut("properties"))
            .and_then(serde_json::Value::as_object_mut)
        {
            properties.insert(
                "type".into(),
                serde_json::json!({"const":"input_video_reference"}),
            );
        }
    }
    schemars::json_schema!({"oneOf":[hosted,client]})
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum ResponsesVideoReference {
    Hosted(HostedVideoReference),
    Client(ClientVideoReference),
}

impl From<HostedVideoReference> for ResponsesVideoReference {
    fn from(value: HostedVideoReference) -> Self {
        Self::Hosted(value)
    }
}

impl From<ClientVideoReference> for ResponsesVideoReference {
    fn from(value: ClientVideoReference) -> Self {
        Self::Client(value)
    }
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ClientVideoReference {
    #[cfg_attr(feature="schema",schemars(transform=client_execution_schema))]
    pub execution: VideoExecution,
    #[serde(deserialize_with = "video_id")]
    #[cfg_attr(feature = "schema", schemars(length(min = 1, max = 64)))]
    pub video_id: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub prompt_cache_breakpoint: Option<Option<super::audio::ResponsesPromptCacheBreakpoint>>,
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct HostedVideoReference {
    #[cfg_attr(feature="schema",schemars(transform=hosted_execution_schema))]
    pub execution: VideoExecution,
    #[serde(deserialize_with = "file_id")]
    #[cfg_attr(
        feature = "schema",
        schemars(length(min = 1, max = 64), regex(pattern = "^file[a-zA-Z0-9_-]*$"))
    )]
    pub file_id: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub prompt_cache_breakpoint: Option<Option<super::audio::ResponsesPromptCacheBreakpoint>>,
}

/// Partial observations preserve absent/null fields. `validate_output` proves
/// final output completeness; `replay` additionally proves input suitability.
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct VideoMetadataCall {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub id: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub call_id: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub execution: Option<Option<VideoExecution>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub file_id: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub video_id: Option<Option<String>>,
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct VideoMetadataOutput {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub id: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub call_id: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub execution: Option<Option<VideoExecution>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub output: Option<Option<VideoMetadataResult>>,
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum VideoMetadataResult {
    Metadata(VideoMetadata),
    Diagnostic(String),
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct VideoMetadata {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub duration_seconds: Option<Option<f64>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub width: Option<Option<u32>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub height: Option<Option<u32>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub has_audio: Option<Option<bool>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub source_fps: Option<Option<f64>>,
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct VideoReadCall {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub id: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub call_id: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub execution: Option<Option<VideoExecution>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub file_id: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub video_id: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub status: Option<Option<VideoStatus>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub start_seconds: Option<Option<f64>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub end_seconds: Option<Option<f64>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub modalities: Option<Option<Vec<VideoModality>>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub frames: Option<Option<VideoFrameOptions>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    #[cfg_attr(feature = "schema", schemars(range(min = 0, max = 1)))]
    pub compression: Option<Option<f64>>,
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct VideoFrameOptions {
    #[cfg_attr(feature = "schema", schemars(transform = positive_schema))]
    pub fps: f64,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub crop: Option<Option<VideoCrop>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub size: Option<Option<VideoSize>>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct VideoCrop {
    pub x: u32,
    pub y: u32,
    #[cfg_attr(feature = "schema", schemars(range(min = 1)))]
    pub width: u32,
    #[cfg_attr(feature = "schema", schemars(range(min = 1)))]
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct VideoSize {
    #[cfg_attr(feature = "schema", schemars(range(min = 1)))]
    pub width: u32,
    #[cfg_attr(feature = "schema", schemars(range(min = 1)))]
    pub height: u32,
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct VideoReadOutput {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub id: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub call_id: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub execution: Option<Option<VideoExecution>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub status: Option<Option<VideoStatus>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub output: Option<Option<VideoReadResult>>,
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum VideoReadResult {
    Media(VideoMedia),
    Diagnostic(String),
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct VideoMedia {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub frames: Option<Option<Vec<VideoFrame>>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub audio: Option<Option<VideoAudio>>,
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct VideoFrame {
    #[cfg_attr(feature = "schema", schemars(range(min = 0)))]
    pub timestamp_seconds: f64,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub image_url: Option<Option<String>>,
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct VideoAudio {
    #[cfg_attr(feature = "schema", schemars(range(min = 0)))]
    pub start_seconds: f64,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub audio_url: Option<Option<String>>,
}

/// The stage is a boundary, not a claim that a read succeeded. A done read may
/// have `status: incomplete` or a diagnostic string, and cannot then be replayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum VideoStreamStage {
    Added,
    Done,
    Terminal,
}

/// Strict native request item. Observations are not implicitly valid inputs.
#[derive(Clone, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(transform = replay_schema))]
#[serde(transparent)]
pub struct ResponsesVideoReplay(ResponsesVideoContent);

impl<'de> Deserialize<'de> for ResponsesVideoReplay {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        let item = ResponsesVideoContent::deserialize(decoder)?;
        Self::try_from(item).map_err(serde::de::Error::custom)
    }
}

impl TryFrom<ResponsesVideoContent> for ResponsesVideoReplay {
    type Error = &'static str;
    fn try_from(item: ResponsesVideoContent) -> Result<Self, Self::Error> {
        item.replay()?;
        let execution = match &item {
            ResponsesVideoContent::ReadCall(item) => present(&item.execution),
            ResponsesVideoContent::MetadataCall(item) => present(&item.execution),
            ResponsesVideoContent::MetadataOutput(item) if item.execution.is_none() => {
                Some(&VideoExecution::Client)
            }
            ResponsesVideoContent::MetadataOutput(item) => present(&item.execution),
            ResponsesVideoContent::ReadOutput(item) => present(&item.execution),
            ResponsesVideoContent::Reference(_) => Some(&VideoExecution::Server),
        };
        if execution.is_none() {
            return Err("video replay requires explicit execution");
        }
        Ok(Self(item))
    }
}

impl ResponsesVideoReplay {
    pub fn into_inner(self) -> ResponsesVideoContent {
        self.0
    }
}

#[cfg(feature = "schema")]
fn positive_schema(schema: &mut schemars::Schema) {
    schema.insert("exclusiveMinimum".into(), 0.into());
}

#[cfg(feature = "schema")]
fn hosted_execution_schema(schema: &mut schemars::Schema) {
    schema.insert("const".into(), "server".into());
}
#[cfg(feature = "schema")]
fn client_execution_schema(schema: &mut schemars::Schema) {
    schema.insert("const".into(), "client".into());
}

#[cfg(feature = "schema")]
fn replay_schema(schema: &mut schemars::Schema) {
    let mut rules = Vec::new();
    for (kind, required) in [
        ("video_metadata_call", vec!["id", "call_id", "execution"]),
        ("video_metadata_call_output", vec!["call_id", "output"]),
        (
            "video_read_call",
            vec![
                "id",
                "call_id",
                "execution",
                "status",
                "start_seconds",
                "end_seconds",
                "modalities",
            ],
        ),
        (
            "video_read_call_output",
            vec!["call_id", "execution", "status", "output"],
        ),
    ] {
        let mut properties = serde_json::Map::new();
        for field in &required {
            properties.insert((*field).into(), serde_json::json!({"not":{"type":"null"}}));
        }
        properties.insert(
            "execution".into(),
            serde_json::json!({"enum":["server","client"]}),
        );
        properties.insert(
            "call_id".into(),
            serde_json::json!({"type":"string","minLength":1,"maxLength":64}),
        );
        if required.contains(&"id") {
            properties.insert(
                "id".into(),
                serde_json::json!({"type":"string","minLength":1}),
            );
        } else {
            properties.insert(
                "id".into(),
                serde_json::json!({"anyOf":[{"type":"null"},{"type":"string","minLength":1}]}),
            );
        }
        if kind.starts_with("video_read_") {
            properties.insert("status".into(), serde_json::json!({"const":"completed"}));
        }
        if kind == "video_read_call" {
            for key in ["start_seconds", "end_seconds"] {
                properties.insert(key.into(), serde_json::json!({"type":"number","minimum":0}));
            }
            properties.insert(
                "modalities".into(),
                serde_json::json!({
                    "type":"array","minItems":1,"maxItems":2,"uniqueItems":true,
                    "items":{"enum":["frames","audio"]}
                }),
            );
        }
        if kind.ends_with("_output") {
            let object = if kind == "video_metadata_call_output" {
                serde_json::json!({"type":"object","required":["duration_seconds","width","height","has_audio"],
                    "properties":{"duration_seconds":{"type":"number","exclusiveMinimum":0},
                        "width":{"type":"integer","minimum":1},"height":{"type":"integer","minimum":1},
                        "has_audio":{"type":"boolean"}}})
            } else {
                serde_json::json!({
                    "type":"object",
                    "properties":{
                        "frames":{"anyOf":[{"type":"null"},{"type":"array","maxItems":16384,
                            "items":{"required":["timestamp_seconds","image_url"],"properties":{
                                "timestamp_seconds":{"type":"number","minimum":0},
                                "image_url":{"type":"string","pattern":"^\\s*data:image/(jpeg|png)(;[^;,=]+=[^;,]*)*;[Bb][Aa][Ss][Ee]64(;[^;,=]+=[^;,]*)*,\\s*[A-Za-z0-9+/]"}
                            }}}]},
                        "audio":{"anyOf":[{"type":"null"},{"type":"object","required":["start_seconds","audio_url"],
                            "properties":{"start_seconds":{"type":"number","minimum":0},
                                "audio_url":{"type":"string","pattern":"^\\s*data:audio/(pcm|wav|wave|x-wav|mp4|m4a|x-m4a)(;[^;,=]+=[^;,]*)*;[Bb][Aa][Ss][Ee]64(;[^;,=]+=[^;,]*)*,\\s*[A-Za-z0-9+/]"}}}]}
                    }
                })
            };
            properties.insert(
                "output".into(),
                serde_json::json!({"anyOf":[
                    {"type":"string","minLength":1,"maxLength":2000},object
                ]}),
            );
        }
        rules.push(serde_json::json!({
            "if":{"properties":{"type":{"const":kind}},"required":["type"]},
            "then":{"required":required,"properties":properties}
        }));
        if matches!(kind, "video_metadata_call" | "video_read_call") {
            rules.push(serde_json::json!({
                "if":{"required":["type"],"properties":{"type":{"const":kind},"execution":{"const":"server"}}},
                "then":{"required":["file_id"],"properties":{"video_id":{"type":"null"},
                    "file_id":{"type":"string","minLength":1,"maxLength":64,"pattern":"^file[a-zA-Z0-9_-]*$"}}},
                "else":{"if":{"required":["type"],"properties":{"type":{"const":kind}}},
                    "then":{"required":["video_id"],"properties":{"file_id":{"type":"null"},
                        "video_id":{"type":"string","minLength":1,"maxLength":64}}}}
            }));
        }
        if kind == "video_read_call" {
            rules.push(serde_json::json!({
                "if":{"properties":{"type":{"const":kind},"modalities":{"contains":{"const":"frames"}}},"required":["type","modalities"]},
                "then":{"required":["frames"],"properties":{"frames":{"type":"object"}}}
            }));
        }
    }
    rules.push(serde_json::json!({
        "if":{"required":["type"],"properties":{"type":{"const":"video_metadata_call_output"}},
            "not":{"required":["execution"],"properties":{"execution":{"const":"server"}}}},
        "then":{"properties":{"output":{"type":"object","required":["source_fps"],
            "properties":{"source_fps":{"type":"number","exclusiveMinimum":0}}}}}
    }));
    for (mode, mime) in [
        ("server", "pcm"),
        ("client", "(wav|wave|x-wav|mp4|m4a|x-m4a)"),
    ] {
        rules.push(serde_json::json!({
            "if":{"required":["type","execution"],"properties":{"type":{"const":"video_read_call_output"},"execution":{"const":mode}}},
            "then":{"properties":{"output":{"properties":{"audio":{"properties":{
                "audio_url":{"pattern":format!("^\\s*data:audio/{mime};")}
            }}}}}}
        }));
    }
    rules.push(serde_json::json!({
        "if":{"required":["type","execution"],"properties":{"type":{"const":"video_read_call_output"},"execution":{"const":"server"}}},
        "then":{"properties":{"output":{"anyOf":[{"type":"string"},{"type":"object","anyOf":[
            {"required":["audio"],"properties":{"audio":{"type":"object"}}},
            {"required":["frames"],"properties":{"frames":{"type":"array","minItems":1}}}
        ]}]}}}
    }));
    // A transparent derive can be a reference; siblings constrain that reference.
    schema.insert("allOf".into(), rules.into());
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ResponsesVideoReadTool {
    VideoRead { execution: VideoExecution },
}

pub fn present<T>(value: &Option<Option<T>>) -> Option<&T> {
    value.as_ref().and_then(Option::as_ref)
}

fn nonempty(value: Option<&str>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

fn time(value: f64) -> bool {
    value.is_finite() && value >= 0.0
}
fn positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}
fn diagnostic(value: &str) -> bool {
    (1..=2000).contains(&value.chars().count())
}

impl ResponsesVideoContent {
    /// Check a completed observation against an earlier partial snapshot.
    /// Typed identity/semantic fields cannot disappear or be rewritten.
    pub fn accepts_completion(&self, next: &Self) -> bool {
        if self.validate_partial().is_err() || next.validate_output().is_err() {
            return false;
        }
        match (serde_json::to_value(self), serde_json::to_value(next)) {
            (Ok(old), Ok(new)) => value_extends(&old, &new, ""),
            _ => false,
        }
    }

    pub fn is_reference(&self) -> bool {
        matches!(self, Self::Reference(_))
    }
    pub fn id(&self) -> Option<&str> {
        match self {
            Self::Reference(_) => None,
            Self::MetadataCall(item) => present(&item.id).map(String::as_str),
            Self::MetadataOutput(item) => present(&item.id).map(String::as_str),
            Self::ReadCall(item) => present(&item.id).map(String::as_str),
            Self::ReadOutput(item) => present(&item.id).map(String::as_str),
        }
    }
    pub fn call_id(&self) -> Option<&str> {
        match self {
            Self::Reference(_) => None,
            Self::MetadataCall(item) => present(&item.call_id).map(String::as_str),
            Self::MetadataOutput(item) => present(&item.call_id).map(String::as_str),
            Self::ReadCall(item) => present(&item.call_id).map(String::as_str),
            Self::ReadOutput(item) => present(&item.call_id).map(String::as_str),
        }
    }
    pub fn file_id(&self) -> Option<&str> {
        match self {
            Self::Reference(ResponsesVideoReference::Hosted(item)) => Some(&item.file_id),
            Self::Reference(ResponsesVideoReference::Client(_)) => None,
            Self::MetadataCall(item) => present(&item.file_id).map(String::as_str),
            Self::ReadCall(item) => present(&item.file_id).map(String::as_str),
            Self::MetadataOutput(_) | Self::ReadOutput(_) => None,
        }
    }
    pub fn video_id(&self) -> Option<&str> {
        match self {
            Self::Reference(ResponsesVideoReference::Client(item)) => Some(&item.video_id),
            Self::MetadataCall(item) => present(&item.video_id).map(String::as_str),
            Self::ReadCall(item) => present(&item.video_id).map(String::as_str),
            _ => None,
        }
    }
    /// Effective mode for validation/replay, never an instruction to rewrite
    /// an observed output. Read mode can be resolved only from an exclusive source.
    pub fn execution(&self) -> Option<VideoExecution> {
        match self {
            Self::Reference(ResponsesVideoReference::Hosted(item)) => Some(item.execution),
            Self::Reference(ResponsesVideoReference::Client(item)) => Some(item.execution),
            Self::MetadataCall(item) => present(&item.execution).copied(),
            Self::MetadataOutput(item) => present(&item.execution)
                .copied()
                .or_else(|| item.execution.is_none().then_some(VideoExecution::Client)),
            Self::ReadCall(item) => present(&item.execution).copied().or_else(|| {
                match (present(&item.file_id), present(&item.video_id)) {
                    (Some(_), None) => Some(VideoExecution::Server),
                    (None, Some(_)) => Some(VideoExecution::Client),
                    _ => None,
                }
            }),
            Self::ReadOutput(item) => present(&item.execution).copied(),
        }
    }
    pub fn is_client_call(&self) -> bool {
        self.execution() == Some(VideoExecution::Client)
            && matches!(self, Self::MetadataCall(_) | Self::ReadCall(_))
    }
    fn validate_call_source(&self) -> Result<(), &'static str> {
        match self.execution() {
            Some(VideoExecution::Server)
                if self.file_id().is_some() && self.video_id().is_none() =>
            {
                Ok(())
            }
            Some(VideoExecution::Client)
                if self.video_id().is_some() && self.file_id().is_none() =>
            {
                Ok(())
            }
            _ => Err("video call needs one source matching execution"),
        }
    }
    /// Validate an added snapshot without requiring fields supplied only at done.
    pub fn validate_partial(&self) -> Result<(), &'static str> {
        if self.file_id().is_some() && self.video_id().is_some()
            || self.execution() == Some(VideoExecution::Server) && self.video_id().is_some()
            || self.execution() == Some(VideoExecution::Client) && self.file_id().is_some()
        {
            return Err("video sources conflict with execution");
        }
        match self {
            Self::Reference(ResponsesVideoReference::Hosted(item))
                if item.execution != VideoExecution::Server =>
            {
                return Err("hosted reference requires server execution");
            }
            Self::Reference(ResponsesVideoReference::Client(item))
                if item.execution != VideoExecution::Client =>
            {
                return Err("client reference requires client execution");
            }
            Self::Reference(_) => {}
            Self::ReadCall(item) => {
                for value in [present(&item.start_seconds), present(&item.end_seconds)] {
                    if value.is_some_and(|value| !time(*value)) {
                        return Err("invalid video time");
                    }
                }
                if let (Some(start), Some(end)) =
                    (present(&item.start_seconds), present(&item.end_seconds))
                    && end <= start
                {
                    return Err("invalid video interval");
                }
                if present(&item.compression)
                    .is_some_and(|value| !value.is_finite() || !(0.0..=1.0).contains(value))
                {
                    return Err("invalid video compression");
                }
                if let Some(modalities) = present(&item.modalities)
                    && (modalities.is_empty()
                        || modalities.len() > 2
                        || modalities.len() == 2 && modalities[0] == modalities[1])
                {
                    return Err("invalid video modalities");
                }
                if let Some(frames) = present(&item.frames)
                    && (!positive(frames.fps)
                        || present(&frames.crop)
                            .is_some_and(|crop| crop.width == 0 || crop.height == 0)
                        || present(&frames.size)
                            .is_some_and(|size| size.width == 0 || size.height == 0))
                {
                    return Err("invalid video frame options");
                }
            }
            Self::MetadataOutput(item) => {
                if let Some(VideoMetadataResult::Metadata(value)) = present(&item.output) {
                    value.validate_partial()?;
                }
                if let Some(VideoMetadataResult::Diagnostic(value)) = present(&item.output)
                    && value.chars().count() > 2000
                {
                    return Err("video diagnostic is too long");
                }
            }
            Self::ReadOutput(item) => {
                if let Some(VideoReadResult::Media(value)) = present(&item.output) {
                    value.validate(false)?;
                }
                if let Some(VideoReadResult::Diagnostic(value)) = present(&item.output)
                    && value.chars().count() > 2000
                {
                    return Err("video diagnostic is too long");
                }
            }
            Self::MetadataCall(_) => {}
        }
        if self.file_id().is_some_and(|id| !valid_file_id(id)) {
            return Err("invalid video file ID");
        }
        if self.video_id().is_some_and(|id| !valid_video_id(id)) {
            return Err("invalid client video ID");
        }
        if self.id().is_some_and(str::is_empty)
            || self
                .call_id()
                .is_some_and(|id| id.is_empty() || id.chars().count() > 64)
        {
            return Err("invalid video item identity");
        }
        Ok(())
    }
    /// Prove a final observed item is structurally complete. Read details and
    /// media URLs may legitimately be absent in output; this is not replay proof.
    pub fn validate_output(&self) -> Result<(), &'static str> {
        self.validate_partial()?;
        if self.is_reference() || !nonempty(self.id()) || !nonempty(self.call_id()) {
            return Err("incomplete video output identity");
        }
        match self {
            Self::MetadataCall(item) => {
                if present(&item.execution).is_none() {
                    return Err("incomplete video metadata call");
                }
            }
            Self::MetadataOutput(item) => {
                if present(&item.execution).is_none() {
                    return Err("missing video execution");
                }
                match present(&item.output) {
                    Some(VideoMetadataResult::Metadata(value)) => value.validate()?,
                    Some(VideoMetadataResult::Diagnostic(value)) if diagnostic(value) => {}
                    _ => return Err("invalid video metadata output"),
                }
            }
            Self::ReadCall(item) => {
                if present(&item.status).is_none() {
                    return Err("missing video read status");
                }
            }
            Self::ReadOutput(item) => {
                if present(&item.execution).is_none() || present(&item.status).is_none() {
                    return Err("incomplete video read output");
                }
                if let Some(output) = present(&item.output) {
                    match output {
                        VideoReadResult::Diagnostic(value) if diagnostic(value) => {}
                        VideoReadResult::Media(value) => value.validate(false)?,
                        _ => return Err("invalid video read diagnostic"),
                    }
                }
            }
            Self::Reference(_) => return Err("reference is not a response output"),
        }
        Ok(())
    }
    /// Produce a strict replay item from authoritative typed fields. Only a read
    /// call's omitted execution can be resolved only from an exclusive source.
    /// Pairing, source-reference and interval checks belong to request admission.
    pub fn replay(&self) -> Result<Self, &'static str> {
        self.validate_partial()?;
        let execution = self.execution();
        let mut replay = self.clone();
        if self.is_reference() {
            return Ok(replay);
        }
        if !nonempty(self.call_id()) {
            return Err("missing replay call identity");
        }
        match &mut replay {
            Self::MetadataCall(item) => {
                if !nonempty(present(&item.id).map(String::as_str))
                    || present(&item.execution).is_none()
                {
                    return Err("incomplete replay metadata call");
                }
                self.validate_call_source()?;
            }
            Self::MetadataOutput(item) => {
                if execution.is_none() {
                    return Err("missing replay execution");
                }
                match present(&item.output) {
                    Some(VideoMetadataResult::Metadata(value)) => {
                        value.validate()?;
                        if execution == Some(VideoExecution::Client)
                            && present(&value.source_fps).is_none()
                        {
                            return Err("client metadata requires source FPS");
                        }
                    }
                    Some(VideoMetadataResult::Diagnostic(value))
                        if execution == Some(VideoExecution::Server) && diagnostic(value) => {}
                    _ => return Err("missing replay metadata output"),
                }
            }
            Self::ReadCall(item) => {
                if !nonempty(present(&item.id).map(String::as_str))
                    || present(&item.status) != Some(&VideoStatus::Completed)
                    || present(&item.start_seconds).is_none()
                    || present(&item.end_seconds).is_none()
                    || present(&item.modalities).is_none()
                {
                    return Err("incomplete replay video read");
                }
                self.validate_call_source()?;
                if present(&item.modalities)
                    .is_some_and(|modalities| modalities.contains(&VideoModality::Frames))
                    && present(&item.frames).is_none()
                {
                    return Err("missing replay frame options");
                }
                item.execution = Some(Some(execution.ok_or("missing read execution")?));
            }
            Self::ReadOutput(item) => {
                if present(&item.execution).is_none()
                    || present(&item.status) != Some(&VideoStatus::Completed)
                {
                    return Err("incomplete replay video result");
                }
                match present(&item.output) {
                    Some(VideoReadResult::Diagnostic(value)) if diagnostic(value) => {}
                    Some(VideoReadResult::Media(value)) => {
                        value.validate_input(execution.ok_or("missing read result execution")?)?
                    }
                    _ => return Err("missing replay media"),
                }
            }
            Self::Reference(_) => {}
        }
        Ok(replay)
    }
}

impl VideoMetadata {
    pub fn validate_partial(&self) -> Result<(), &'static str> {
        if present(&self.duration_seconds).is_some_and(|value| !positive(*value))
            || present(&self.width).is_some_and(|value| *value == 0)
            || present(&self.height).is_some_and(|value| *value == 0)
            || present(&self.source_fps).is_some_and(|value| !positive(*value))
        {
            return Err("invalid video metadata");
        }
        Ok(())
    }
    pub fn validate(&self) -> Result<(), &'static str> {
        if !present(&self.duration_seconds).is_some_and(|value| positive(*value))
            || !present(&self.width).is_some_and(|value| *value > 0)
            || !present(&self.height).is_some_and(|value| *value > 0)
            || present(&self.has_audio).is_none()
            || present(&self.source_fps).is_some_and(|value| !positive(*value))
        {
            return Err("incomplete video metadata");
        }
        Ok(())
    }
}

impl VideoMedia {
    pub fn validate_input(&self, execution: VideoExecution) -> Result<(), &'static str> {
        self.validate(false)?;
        let frames = present(&self.frames).map(Vec::as_slice).unwrap_or_default();
        for frame in frames {
            if !present(&frame.image_url)
                .is_some_and(|url| inline_media(url, &["image/jpeg", "image/png"]))
            {
                return Err("video frame has no replayable source");
            }
        }
        let audio = present(&self.audio);
        if let Some(audio) = audio {
            let types: &[&str] = match execution {
                VideoExecution::Server => &["audio/pcm"],
                VideoExecution::Client => &[
                    "audio/wav",
                    "audio/wave",
                    "audio/mp4",
                    "audio/m4a",
                    "audio/x-m4a",
                    "audio/x-wav",
                ],
            };
            if !present(&audio.audio_url).is_some_and(|url| inline_media(url, types)) {
                return Err("video audio has no replayable source");
            }
        }
        if execution == VideoExecution::Server && frames.is_empty() && audio.is_none() {
            return Err("empty replay video media");
        }
        Ok(())
    }
    pub fn validate(&self, replay: bool) -> Result<(), &'static str> {
        let frames = present(&self.frames).map(Vec::as_slice).unwrap_or_default();
        if frames.len() > 16384 {
            return Err("too many video frames");
        }
        let mut previous = -1.0;
        for frame in frames {
            if !time(frame.timestamp_seconds) || frame.timestamp_seconds <= previous {
                return Err("invalid video frame order");
            }
            previous = frame.timestamp_seconds;
        }
        let audio = present(&self.audio);
        if let Some(audio) = audio
            && !time(audio.start_seconds)
        {
            return Err("video audio has no replayable source");
        }
        if replay {
            self.validate_input(VideoExecution::Server)?;
        }
        Ok(())
    }
}

fn valid_file_id(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value.starts_with("file")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn file_id<'de, D: serde::Deserializer<'de>>(decoder: D) -> Result<String, D::Error> {
    let value = String::deserialize(decoder)?;
    if !valid_file_id(&value) {
        return Err(serde::de::Error::custom("invalid hosted video file ID"));
    }
    Ok(value)
}

fn valid_video_id(value: &str) -> bool {
    (1..=64).contains(&value.len())
}

fn video_id<'de, D: serde::Deserializer<'de>>(decoder: D) -> Result<String, D::Error> {
    let value = String::deserialize(decoder)?;
    if !valid_video_id(&value) {
        return Err(serde::de::Error::custom("invalid client video ID"));
    }
    Ok(value)
}

fn inline_media(value: &str, types: &[&str]) -> bool {
    if !types.contains(&"image/png") && value.len() > 50 * 1024 * 1024 {
        return false;
    }
    let Some((header, payload)) = value
        .trim()
        .strip_prefix("data:")
        .and_then(|value| value.split_once(','))
    else {
        return false;
    };
    let mut fields = header.split(';');
    if !fields
        .next()
        .is_some_and(|media_type| types.contains(&media_type))
        || payload.trim().is_empty()
    {
        return false;
    }
    let mut encoded = false;
    for field in fields {
        if field.eq_ignore_ascii_case("base64") && !encoded {
            encoded = true;
        } else if !field.contains('=') {
            return false;
        }
    }
    if !encoded {
        return false;
    }
    let mut decoder = base64::read::DecoderReader::new(
        payload.trim().as_bytes(),
        &base64::engine::general_purpose::STANDARD,
    );
    std::io::copy(&mut decoder, &mut std::io::sink()).is_ok_and(|bytes| bytes <= 50 * 1024 * 1024)
}

fn value_extends(old: &serde_json::Value, new: &serde_json::Value, key: &str) -> bool {
    use serde_json::Value;
    if old == new || old.is_null() {
        return true;
    }
    match (old, new) {
        (Value::Object(old), Value::Object(new)) => old.iter().all(|(key, value)| {
            new.get(key)
                .is_some_and(|next| value_extends(value, next, key))
        }),
        (Value::Array(old), Value::Array(new)) => {
            old.len() <= new.len()
                && old
                    .iter()
                    .zip(new)
                    .all(|(old, new)| value_extends(old, new, key))
        }
        (Value::String(old), Value::String(new)) if key == "status" => {
            old == "in_progress" && matches!(new.as_str(), "completed" | "incomplete")
        }
        (Value::String(old), Value::String(new))
            if matches!(key, "output" | "image_url" | "audio_url") =>
        {
            new.starts_with(old)
        }
        _ => false,
    }
}

redacted_contract_debug!(
    ResponsesVideoContent,
    ResponsesVideoReference,
    ClientVideoReference,
    HostedVideoReference,
    VideoMetadataCall,
    VideoMetadataOutput,
    VideoMetadataResult,
    VideoMetadata,
    VideoReadCall,
    VideoFrameOptions,
    VideoReadOutput,
    VideoReadResult,
    VideoMedia,
    VideoFrame,
    VideoAudio,
    ResponsesVideoReplay
);
