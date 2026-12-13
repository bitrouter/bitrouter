//! Native Responses audio input. No remote fetch, decoding or transcription.

use serde::{Deserialize, Serialize};

/// One native `input_audio` part, usable inside `ResponsesRequest.input`.
/// Exactly one source is required. Audio is supported only in user messages.
/// <https://developers.openai.com/api/docs/guides/audio-understanding>
#[derive(Clone, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(transform = constrain_audio_schema))]
#[serde(untagged, deny_unknown_fields)]
pub enum ResponsesInputAudio {
    File {
        #[serde(rename = "type")]
        kind: ResponsesInputAudioKind,
        #[cfg_attr(feature = "schema", schemars(length(min = 1)))]
        file_id: String,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "nonnull_optional"
        )]
        #[cfg_attr(feature = "schema", schemars(with = "ResponsesAudioFormat"))]
        format: Option<ResponsesAudioFormat>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "super::super::present_nullable"
        )]
        prompt_cache_breakpoint: Option<Option<ResponsesPromptCacheBreakpoint>>,
    },
    Inline {
        #[serde(rename = "type")]
        kind: ResponsesInputAudioKind,
        #[cfg_attr(
            feature = "schema",
            schemars(
                length(max = 52428800),
                regex(
                    pattern = "^data:audio/(wav|mpeg|mp4|webm|ogg|pcm);base64,(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{4}|[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)$"
                )
            )
        )]
        audio_url: String,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "nonnull_optional"
        )]
        #[cfg_attr(feature = "schema", schemars(with = "ResponsesAudioFormat"))]
        format: Option<ResponsesAudioFormat>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "super::super::present_nullable"
        )]
        prompt_cache_breakpoint: Option<Option<ResponsesPromptCacheBreakpoint>>,
    },
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ResponsesInputAudioKind {
    InputAudio,
}

impl<'de> Deserialize<'de> for ResponsesInputAudio {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        // Retain presence separately from null until exclusivity has been
        // checked. Validate here so typed SDK users and codecs share one rule.
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields {
            #[serde(rename = "type")]
            kind: ResponsesInputAudioKind,
            #[serde(default, deserialize_with = "super::super::present_nullable")]
            file_id: Option<Option<String>>,
            #[serde(default, deserialize_with = "super::super::present_nullable")]
            audio_url: Option<Option<String>>,
            #[serde(default, deserialize_with = "nonnull_optional")]
            format: Option<ResponsesAudioFormat>,
            #[serde(default, deserialize_with = "super::super::present_nullable")]
            prompt_cache_breakpoint: Option<Option<ResponsesPromptCacheBreakpoint>>,
        }
        let Fields {
            kind,
            file_id,
            audio_url,
            format,
            prompt_cache_breakpoint,
        } = Fields::deserialize(decoder)?;
        match (file_id, audio_url) {
            (Some(Some(file_id)), None) if !file_id.is_empty() => Ok(Self::File {
                kind,
                file_id,
                format,
                prompt_cache_breakpoint,
            }),
            (None, Some(Some(audio_url))) => {
                let media_type = audio_url_media_type(&audio_url)
                    .ok_or_else(|| serde::de::Error::custom("invalid inline audio data URL"))?;
                if format
                    .as_ref()
                    .is_some_and(|format| format.media_type() != media_type)
                    || media_type == "audio/pcm" && format.is_none()
                {
                    return Err(serde::de::Error::custom("inconsistent inline audio format"));
                }
                Ok(Self::Inline {
                    kind,
                    audio_url,
                    format,
                    prompt_cache_breakpoint,
                })
            }
            _ => Err(serde::de::Error::custom(
                "input_audio requires exactly one nonempty source",
            )),
        }
    }
}

#[cfg(feature = "schema")]
fn constrain_audio_schema(schema: &mut schemars::Schema) {
    let mut rules = Vec::new();
    for media_type in [
        "audio/wav",
        "audio/mpeg",
        "audio/mp4",
        "audio/webm",
        "audio/ogg",
        "audio/pcm",
    ] {
        let mut rule = serde_json::json!({
            "if":{"properties":{"audio_url":{"pattern":format!("^data:{media_type};")}},"required":["audio_url"]},
            "then":{"properties":{"format":{"properties":{"type":{"const":media_type}}}}}
        });
        if media_type == "audio/pcm" {
            rule["then"]["required"] = serde_json::json!(["format"]);
        }
        rules.push(rule);
    }
    schema.insert("allOf".into(), rules.into());
}

/// Container formats carry their own sample rate; raw PCM must be mono signed
/// 16-bit little-endian at the declared source rate.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type", deny_unknown_fields)]
pub enum ResponsesAudioFormat {
    #[serde(rename = "audio/wav")]
    Wav {},
    #[serde(rename = "audio/mpeg")]
    Mp3 {},
    #[serde(rename = "audio/mp4")]
    M4a {},
    #[serde(rename = "audio/webm")]
    Webm {},
    #[serde(rename = "audio/ogg")]
    Ogg {},
    #[serde(rename = "audio/pcm")]
    Pcm {
        #[serde(deserialize_with = "sample_rate")]
        #[cfg_attr(feature = "schema", schemars(range(min = 8000, max = 48000)))]
        sample_rate: u32,
    },
}

impl ResponsesAudioFormat {
    pub fn media_type(&self) -> &'static str {
        match self {
            Self::Wav {} => "audio/wav",
            Self::Mp3 {} => "audio/mpeg",
            Self::M4a {} => "audio/mp4",
            Self::Webm {} => "audio/webm",
            Self::Ogg {} => "audio/ogg",
            Self::Pcm { .. } => "audio/pcm",
        }
    }
}

/// Explicit cache boundaries retain missing versus null. Lifetime is a minimum.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ResponsesPromptCacheBreakpoint {
    pub mode: ResponsesExplicitCacheMode,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "nonnull_optional"
    )]
    #[cfg_attr(feature = "schema", schemars(with = "ResponsesCacheTtl"))]
    pub ttl: Option<ResponsesCacheTtl>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ResponsesExplicitCacheMode {
    Explicit,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum ResponsesCacheTtl {
    #[serde(rename = "30m")]
    ThirtyMinutes,
    #[serde(rename = "12h")]
    TwelveHours,
}

/// Native request-level explicit caching options. Provider cache support,
/// retention and breakpoint-count limits remain upstream obligations.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ResponsesPromptCacheOptions {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "nonnull_optional"
    )]
    #[cfg_attr(feature = "schema", schemars(with = "ResponsesCacheMode"))]
    pub mode: Option<ResponsesCacheMode>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "nonnull_optional"
    )]
    #[cfg_attr(feature = "schema", schemars(with = "ResponsesCacheTtl"))]
    pub ttl: Option<ResponsesCacheTtl>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "nonnull_optional"
    )]
    #[cfg_attr(feature = "schema", schemars(with = "bool"))]
    pub prewarm: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::super::present_nullable"
    )]
    pub comparison_response_id: Option<Option<String>>,
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ResponsesCacheMode {
    Implicit,
    Explicit,
}

/// Validate the inline transport without allocating decoded audio. This checks
/// base64, not the recording/container itself; the provider owns media decoding.
pub fn audio_url_media_type(value: &str) -> Option<&str> {
    let (media_type, payload) = value.strip_prefix("data:")?.split_once(";base64,")?;
    if value.len() > 50 * 1024 * 1024
        || payload.is_empty()
        || !matches!(
            media_type,
            "audio/wav" | "audio/mpeg" | "audio/mp4" | "audio/webm" | "audio/ogg" | "audio/pcm"
        )
    {
        return None;
    }
    let mut decoder = base64::read::DecoderReader::new(
        payload.as_bytes(),
        &base64::engine::general_purpose::STANDARD,
    );
    std::io::copy(&mut decoder, &mut std::io::sink()).ok()?;
    Some(media_type)
}

fn nonnull_optional<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    decoder: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(decoder).map(Some)
}

fn sample_rate<'de, D: serde::Deserializer<'de>>(decoder: D) -> Result<u32, D::Error> {
    let value = u32::deserialize(decoder)?;
    if !(8000..=48000).contains(&value) {
        return Err(serde::de::Error::custom(
            "audio sample rate must be 8000..48000",
        ));
    }
    Ok(value)
}

redacted_contract_debug!(ResponsesInputAudio);

/// An explicit native kind, never inferred from a recording's MIME type.
pub fn is_input_audio(content: &crate::types::Content) -> bool {
    matches!(content, crate::types::Content::File { provider_metadata, .. }
        if crate::types::provider_namespace(provider_metadata, "openai")
            .and_then(|fields| fields.get("inputKind")).and_then(serde_json::Value::as_str)
            == Some("input_audio"))
}
