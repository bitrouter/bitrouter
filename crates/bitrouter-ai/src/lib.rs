//! Lightweight public contracts shared by BitRouter, BRO and the HTTP SDK.
//!
//! Public DTOs and intrinsic validation live here. Request execution, extension
//! callbacks, HTTP adapters and telemetry belong to the application. This crate
//! initializes no runtime and makes no network calls.

#![forbid(unsafe_code)]

// Generate the writer, schema and reader from the same wire spelling.
#[cfg(feature = "contracts")]
macro_rules! tagged_beta {
    (
        $(#[$const_doc:meta])* $constant:ident = $wire:literal;
        $(#[$type_attr:meta])* pub enum $ty:ident { $(#[$variant_attr:meta])* $variant:ident }
    ) => {
        $(#[$const_doc])* pub const $constant: &str = $wire;
        $(#[$type_attr])* pub enum $ty {
            $(#[$variant_attr])* #[serde(rename = $wire)] $variant,
        }
        impl<'de> serde::Deserialize<'de> for $ty {
            fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
                let value = <String as serde::Deserialize>::deserialize(decoder)?;
                if crate::revision::accepts($constant, &value) {
                    Ok(Self::$variant)
                } else {
                    Err(serde::de::Error::custom(concat!("unsupported ", stringify!($ty), " revision")))
                }
            }
        }
    };
}

// Wire payloads may contain opaque replay proofs or provider diagnostics. Keep
// their default diagnostics as bounded as the existing model content types.
macro_rules! redacted_contract_debug {
    ($($name:ty),+ $(,)?) => {$(
        impl std::fmt::Debug for $name {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.debug_struct(stringify!($name)).finish_non_exhaustive()
            }
        }
    )+};
}

pub mod artifact;
#[cfg(feature = "contracts")]
pub mod control;
#[cfg(feature = "conversion")]
pub mod conversion;
pub mod decisions;
pub mod document;
#[cfg(feature = "contracts")]
pub mod eval;
#[cfg(feature = "contracts")]
pub mod executions;
pub mod files;
pub mod gateway;
#[cfg(feature = "contracts")]
pub mod policy;
pub mod protocol;
pub mod revision;
pub mod routing;
pub mod stream;
#[cfg(feature = "contracts")]
pub mod tenancy;
pub mod types;

#[cfg(all(test, feature = "contracts"))]
mod protocol_versions {
    use super::{control, eval, executions, policy};
    use serde::de::DeserializeOwned;
    use serde_json::json;

    fn assert_current_beta<T: DeserializeOwned>(current: &str) {
        assert!(serde_json::from_value::<T>(json!(current)).is_ok());
        let (family, _) = current.split_once('/').unwrap_or_default();
        for value in [
            json!({(current): null}),
            json!(null),
            json!(format!("{family}/1.0.0")),
            json!(format!("{family}/1.0.0-beta.99")),
            json!("other/1.0.0-beta.1"),
        ] {
            assert!(serde_json::from_value::<T>(value).is_err());
        }
    }

    #[test]
    fn active_tagged_betas_require_the_exact_qualified_string() {
        assert_current_beta::<control::Version>(control::CONTROL_SPEC_VERSION);
        assert_current_beta::<policy::SpecVersion>(policy::SPEC_VERSION);
        assert_current_beta::<eval::SpecVersion>(eval::SPEC_VERSION);
        assert_current_beta::<executions::Version>(executions::SPEC_VERSION);
    }
}
