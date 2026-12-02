//! Defaults from the immutable retained route.

use bitrouter_ai::{
    tenancy::generation_defaults::CanonicalGenerationDefaultsV1, types::GenerationParams,
};

pub(in crate::tenancy) fn apply(
    defaults: &CanonicalGenerationDefaultsV1,
    params: &mut GenerationParams,
) {
    macro_rules! fill {
        ($($field:ident),+ $(,)?) => {$(
            if params.$field.is_none() && !params.extra.contains_key(stringify!($field)) {
                params.$field = defaults.$field;
            }
        )+};
    }
    fill!(
        temperature,
        top_p,
        max_tokens,
        reasoning_effort,
        top_k,
        seed,
        presence_penalty,
        frequency_penalty
    );
    if params.stop.is_empty()
        && !params.extra.contains_key("stop")
        && let Some(stop) = &defaults.stop
    {
        params.stop.clone_from(stop);
    }
}
