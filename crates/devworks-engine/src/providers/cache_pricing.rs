use devworks_core::{
    ports::storage::StorageError,
    providers::{PreparedRequest, context_policy::StableCachePrefix},
    services::usage::{meter::InputSemantics, pricing::PricingContext},
};

pub(crate) fn pricing(prefix: Option<StableCachePrefix>) -> PricingContext {
    let writes = prefix == Some(StableCachePrefix::AnthropicBreakpoint);
    PricingContext {
        input_semantics: InputSemantics::Unknown,
        cache_read_possible: prefix.is_some(),
        cache_write_possible: writes,
        cache_write_ttl_ms: writes.then_some(StableCachePrefix::ANTHROPIC_TTL_MS),
    }
}

/// A policy can change after admission. A prepared request may send an added cache control
/// only if the admitted pricing covers the resulting cache traffic.
pub(crate) fn verify(
    prepared: &PreparedRequest,
    admitted: &PricingContext,
) -> Result<(), StorageError> {
    if !prepared
        .recorded_context
        .as_ref()
        .and_then(|context| context.context_delivery.as_ref())
        .is_some_and(|delivery| delivery.cache_prefix_selected)
    {
        return Ok(());
    }
    let prefix =
        StableCachePrefix::for_profile(&prepared.profile).ok_or(StorageError::ScopeDenied)?;
    verify_prefix(prefix, admitted)
}

fn verify_prefix(prefix: StableCachePrefix, admitted: &PricingContext) -> Result<(), StorageError> {
    let needed = pricing(Some(prefix));
    if !admitted.cache_read_possible
        || needed.cache_write_possible
            && (!admitted.cache_write_possible
                || admitted.cache_write_ttl_ms != needed.cache_write_ttl_ms)
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use devworks_core::{
        ports::usage::{CacheWriteRate, CostClassification, PriceQuote, UsageRates},
        protocol::{
            Counter, Id, Revision,
            provider::{EndpointProfile, NativeBinding},
        },
        providers::{
            capabilities::{Capabilities, Support},
            context::{CacheBreakpoint, ProviderContext},
        },
        services::usage::pricing::reservation,
    };
    use serde_json::json;

    #[test]
    fn anthropic_prefix_reserves_cache_writes_and_fences_unquoted_scope_drift() {
        let mut material: ProviderContext = serde_json::from_value(json!({
            "version": 1,
            "instructions": [{"text": "Stable role"}],
            "messages": [{"role": "User", "content": [{"kind": "Text", "text": "Read"}]}],
            "parameters": {}
        }))
        .unwrap();
        let mut caps = Capabilities::unknown(NativeBinding {
            connection_id: Id::new("claude").unwrap(),
            account_revision: Revision::new(1).unwrap(),
            endpoint_profile: EndpointProfile::AnthropicMessages,
            model_id: Id::new("test-model").unwrap(),
            context_epoch: Counter::new(0).unwrap(),
        });
        assert_eq!(StableCachePrefix::select(&material, &caps), None);
        caps.cache_breakpoints = Support::Supported;
        let prefix = StableCachePrefix::select(&material, &caps).unwrap();
        let baseline = pricing(None);
        let cached = pricing(Some(prefix));
        assert!(cached.cache_read_possible && cached.cache_write_possible);
        assert_eq!(cached.cache_write_ttl_ms, Some(300_000));
        assert!(verify_prefix(prefix, &baseline).is_err());
        assert!(verify_prefix(prefix, &cached).is_ok());
        let quote = PriceQuote {
            classification: CostClassification::ConfiguredEstimate,
            connection_revision: None,
            publication_provider: None,
            snapshot_id: None,
            price_revision: None,
            override_revision: None,
            currency: "USD".into(),
            rates: Some(UsageRates {
                input_usd_per_million: Some("2".into()),
                output_usd_per_million: Some("5".into()),
                cache_read_usd_per_million: Some("0.2".into()),
                cache_writes: vec![CacheWriteRate {
                    ttl_ms: cached.cache_write_ttl_ms,
                    usd_per_million: "3".into(),
                }],
                ..Default::default()
            }),
            tariffs: vec![],
            untracked_reason: None,
        };
        let before = reservation(&quote, 100, 10, &baseline, &[]).unwrap();
        let after = reservation(&quote, 100, 10, &cached, &[]).unwrap();
        assert!(after.tracked_micro_usd.unwrap() > before.tracked_micro_usd.unwrap());
        assert!(after.monetary_complete);
        caps.cache_maximum_breakpoints = Some(0);
        assert_eq!(StableCachePrefix::select(&material, &caps), None);
        caps.cache_maximum_breakpoints = Some(1);
        material.instructions[0].cache = Some(CacheBreakpoint { ttl: None });
        assert_eq!(StableCachePrefix::select(&material, &caps), None);
    }
}
