use crate::protocol::provider::EndpointProfile;
use crate::providers::{
    capabilities::Capabilities,
    context::{ContentBlock, ProviderContext},
};

/// A cache control that the stable-prefix strategy can add to a provider request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StableCachePrefix {
    AnthropicBreakpoint,
    OpenAiPromptKey,
}

impl StableCachePrefix {
    /// The provider default represented by an ephemeral breakpoint with no explicit TTL.
    pub const ANTHROPIC_TTL_MS: i64 = 300_000;

    pub fn for_profile(profile: &EndpointProfile) -> Option<Self> {
        match profile {
            EndpointProfile::AnthropicMessages | EndpointProfile::ClaudeSubscriptionMessages => {
                Some(Self::AnthropicBreakpoint)
            }
            EndpointProfile::OpenAiResponses | EndpointProfile::CodexSubscriptionResponses => {
                Some(Self::OpenAiPromptKey)
            }
            _ => None,
        }
    }

    pub fn select(context: &ProviderContext, caps: &Capabilities) -> Option<Self> {
        if context.instructions.is_empty() {
            return None;
        }
        let prefix = Self::for_profile(&caps.binding.endpoint_profile)?;
        match prefix {
            Self::AnthropicBreakpoint
                if caps.cache_breakpoints.supported()
                    && caps.cache_maximum_breakpoints != Some(0)
                    && !context.instructions.iter().any(|b| b.cache.is_some())
                    && context.parameters.tool_cache.is_none()
                    && !context.messages.iter().flat_map(|m| &m.content).any(|b| {
                        matches!(
                            b,
                            ContentBlock::ToolResult { cache: Some(_), .. }
                                | ContentBlock::Image { cache: Some(_), .. }
                                | ContentBlock::Text { cache: Some(_), .. }
                        )
                    }) =>
            {
                Some(prefix)
            }
            Self::OpenAiPromptKey
                if caps.prompt_cache_key.supported()
                    && context.parameters.prompt_cache_key.is_none() =>
            {
                Some(prefix)
            }
            _ => None,
        }
    }
}
