//! Adding up the usage of several model requests.

use bitrouter_ai::types::{CacheCreation, Usage, UsageOrigin};

/// Combine independent writes. Legacy counts use the default five-minute class.
pub fn add_cache_writes(total: &mut Usage, add: &Usage) {
    if total.cache_creation.is_some() || add.cache_creation.is_some() {
        let partition = |usage: &Usage| {
            usage.cache_creation.unwrap_or(CacheCreation {
                ephemeral_5m_input_tokens: usage.cache_write_tokens,
                ephemeral_1h_input_tokens: 0,
            })
        };
        let left = partition(total);
        let right = partition(add);
        total.cache_creation = Some(CacheCreation {
            ephemeral_5m_input_tokens: left
                .ephemeral_5m_input_tokens
                .saturating_add(right.ephemeral_5m_input_tokens),
            ephemeral_1h_input_tokens: left
                .ephemeral_1h_input_tokens
                .saturating_add(right.ephemeral_1h_input_tokens),
        });
    }
    total.cache_write_tokens = total
        .cache_write_tokens
        .saturating_add(add.cache_write_tokens);
}

/// Add the usage of one request to the running total.
pub fn add_usage(total: &mut Usage, add: &Usage) {
    let total_was_empty = total.prompt_tokens == 0
        && total.completion_tokens == 0
        && total.reasoning_tokens == 0
        && total.cache_read_tokens == 0
        && total.cache_write_tokens == 0
        && total.web_search_count == 0
        && total.origin == UsageOrigin::Unknown
        && total.raw.is_none();
    total.prompt_tokens = total.prompt_tokens.saturating_add(add.prompt_tokens);
    total.completion_tokens = total
        .completion_tokens
        .saturating_add(add.completion_tokens);
    total.reasoning_tokens = total.reasoning_tokens.saturating_add(add.reasoning_tokens);
    total.cache_read_tokens = total
        .cache_read_tokens
        .saturating_add(add.cache_read_tokens);
    add_cache_writes(total, add);
    total.web_search_count = total.web_search_count.saturating_add(add.web_search_count);
    total.origin = if total_was_empty {
        add.origin
    } else {
        combined_usage_origin(total.origin, add.origin)
    };
    if total_was_empty {
        total.raw = add.raw.clone();
    } else if let Some(raw) = add.raw.as_deref() {
        let mut fragments = match total.raw.take() {
            Some(existing) => existing
                .get("provider_usage_fragments")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_else(|| vec![*existing]),
            None => Vec::new(),
        };
        fragments.push(raw.clone());
        total.raw = Some(Box::new(serde_json::json!({
            "provider_usage_fragments": fragments
        })));
    }
}

fn combined_usage_origin(left: UsageOrigin, right: UsageOrigin) -> UsageOrigin {
    match (left, right) {
        (UsageOrigin::Unknown, _) | (_, UsageOrigin::Unknown) => UsageOrigin::Unknown,
        (UsageOrigin::Estimated, _) | (_, UsageOrigin::Estimated) => UsageOrigin::Estimated,
        (UsageOrigin::ProviderReported, UsageOrigin::ProviderReported) => {
            UsageOrigin::ProviderReported
        }
        (UsageOrigin::AuthoritativeReceipt, UsageOrigin::AuthoritativeReceipt) => {
            UsageOrigin::AuthoritativeReceipt
        }
        _ => UsageOrigin::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregated_cache_write_ttls_keep_legacy_writes_in_the_default_class() {
        let legacy = Usage {
            prompt_tokens: 4,
            cache_write_tokens: 4,
            ..Default::default()
        };
        let mixed = Usage {
            prompt_tokens: 248,
            cache_write_tokens: 248,
            cache_creation: Some(CacheCreation {
                ephemeral_5m_input_tokens: 148,
                ephemeral_1h_input_tokens: 100,
            }),
            ..Default::default()
        };
        for (first, second) in [(&legacy, &mixed), (&mixed, &legacy)] {
            let mut total = Usage::default();
            add_usage(&mut total, first);
            add_usage(&mut total, second);
            assert_eq!(total.cache_write_tokens, 252);
            assert_eq!(
                total.cache_creation,
                Some(CacheCreation {
                    ephemeral_5m_input_tokens: 152,
                    ephemeral_1h_input_tokens: 100,
                })
            );
            assert!(total.normalized_buckets().is_ok());
        }
    }

    #[test]
    fn aggregated_usage_retains_provenance_and_every_raw_fragment() {
        let first_raw = serde_json::json!({"input_tokens": 10, "output_tokens": 2});
        let second_raw = serde_json::json!({"input_tokens": 20, "output_tokens": 3});
        let mut total = Usage::default();

        add_usage(
            &mut total,
            &Usage {
                prompt_tokens: 10,
                completion_tokens: 2,
                web_search_count: 1,
                origin: UsageOrigin::ProviderReported,
                raw: Some(Box::new(first_raw.clone())),
                ..Default::default()
            },
        );
        add_usage(
            &mut total,
            &Usage {
                prompt_tokens: 20,
                completion_tokens: 3,
                cache_read_tokens: 5,
                web_search_count: 2,
                origin: UsageOrigin::ProviderReported,
                raw: Some(Box::new(second_raw.clone())),
                ..Default::default()
            },
        );

        assert_eq!(total.prompt_tokens, 30);
        assert_eq!(total.completion_tokens, 5);
        assert_eq!(total.cache_read_tokens, 5);
        assert_eq!(total.web_search_count, 3);
        assert_eq!(total.origin, UsageOrigin::ProviderReported);
        assert_eq!(
            total.raw.as_deref(),
            Some(&serde_json::json!({"provider_usage_fragments": [first_raw, second_raw]}))
        );
    }

    #[test]
    fn estimated_fragment_conservatively_marks_aggregate_estimated() {
        let mut total = Usage::default();
        add_usage(
            &mut total,
            &Usage {
                prompt_tokens: 1,
                origin: UsageOrigin::ProviderReported,
                raw: Some(Box::new(serde_json::json!({"input_tokens": 1}))),
                ..Default::default()
            },
        );
        add_usage(
            &mut total,
            &Usage {
                completion_tokens: 1,
                origin: UsageOrigin::Estimated,
                ..Default::default()
            },
        );

        assert_eq!(total.origin, UsageOrigin::Estimated);
    }
}
