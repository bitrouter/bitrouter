//! Lightweight public contracts shared by BitRouter, BRO and the HTTP SDK.
//!
//! Public DTOs and intrinsic validation live here. Request execution, extension
//! callbacks, HTTP adapters and telemetry belong to the application. This crate
//! initializes no runtime and makes no network calls.

#![forbid(unsafe_code)]

// All active tagged beta formats use a JSON string. Serde's default
// unit-enum decoder also accepts an externally tagged object with null.
macro_rules! exact_beta_version {
    ($ty:ty, $active:expr, $version:expr) => {
        impl<'de> serde::Deserialize<'de> for $ty {
            fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
                let value = <String as serde::Deserialize>::deserialize(decoder)?;
                if value == $active {
                    Ok($version)
                } else {
                    Err(serde::de::Error::custom(concat!(
                        "unsupported ",
                        stringify!($ty),
                        " revision"
                    )))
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
pub mod control;
pub mod decisions;
pub mod eval;
pub mod executions;
pub mod gateway;
pub mod policy;
pub mod protocol;
pub mod routing;
pub mod stream;
pub mod tenancy;
pub mod types;

#[cfg(test)]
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
