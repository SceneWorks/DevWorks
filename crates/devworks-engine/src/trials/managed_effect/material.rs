use super::*;
use devworks_core::{
    context::InvocationContext,
    protocol::{Counter, provider::NativeBinding},
    providers::{context::ResultBlock, materialize::exact_native},
};

impl NativeTrials {
    /// Transfer only the immutable artifacts selected by the authenticated child context.
    /// An opaque provider item additionally needs its original host derivation and binding.
    pub(super) fn transfer_context(
        &self,
        effect: &Arc<Effect>,
        parent: &InvocationContext,
        context: &mut ProviderContext,
    ) -> Result<bool, StorageError> {
        let profile = &effect.profile;
        let mut images = false;
        let copy = |reference: &mut ArtifactRef| -> Result<(), StorageError> {
            let (bytes, _) = profile
                .artifacts()
                .read_exact(
                    profile.store().as_ref(),
                    profile.actor(),
                    reference,
                    8 * 1024 * 1024,
                )
                .map_err(|_| StorageError::ScopeDenied)?;
            *reference = self.managed_bytes(effect.clone(), &bytes, &reference.media_type)?;
            Ok(())
        };
        for block in context.messages.iter_mut().flat_map(|m| &mut m.content) {
            match block {
                ContentBlock::Text { .. } => {}
                ContentBlock::Image { artifact, .. } => {
                    copy(artifact)?;
                    images = true;
                }
                ContentBlock::ToolCall { arguments, .. } => copy(arguments)?,
                ContentBlock::ToolResult { content, .. } => {
                    for part in content {
                        if let ResultBlock::Image { artifact, .. } = part {
                            copy(artifact)?;
                            images = true;
                        }
                    }
                }
                ContentBlock::Native { binding, artifact } => {
                    let session = profile
                        .actor()
                        .session_id()
                        .ok_or(StorageError::ScopeDenied)?;
                    let head: NativeBinding =
                        snapshot(profile.store().as_ref(), &ReadOptions::default(), |s| {
                            decoded(
                                s.sessions()
                                    .provider_context_head(session)?
                                    .ok_or(StorageError::ScopeDenied)?
                                    .binding,
                            )
                        })?;
                    if *binding != head
                        || binding.model_id != effect.model
                        || binding.connection_id != effect.connection
                    {
                        return Err(StorageError::ScopeDenied);
                    }
                    let bytes = exact_native(
                        profile.artifacts().as_ref(),
                        profile.store().as_ref(),
                        profile.actor(),
                        artifact,
                        binding,
                        8 * 1024 * 1024,
                    )
                    .map_err(|_| StorageError::ScopeDenied)?;
                    let account = profile
                        .selection()
                        .connection_generation(&effect.connection)
                        .ok_or(StorageError::ScopeDenied)?;
                    let parent_session = parent.session_id().ok_or(StorageError::ScopeDenied)?;
                    let epoch = snapshot(self.store.as_ref(), &ReadOptions::default(), |s| {
                        s.sessions()
                            .session(parent_session)?
                            .map(|v| v.context_epoch)
                            .ok_or(StorageError::ScopeDenied)
                    })?;
                    let mapped = NativeBinding {
                        model_id: binding.model_id.clone(),
                        connection_id: binding.connection_id.clone(),
                        account_revision: Revision::new(account.account)
                            .map_err(|_| StorageError::ScopeDenied)?,
                        endpoint_profile: binding.endpoint_profile.clone(),
                        context_epoch: Counter::new(epoch)
                            .map_err(|_| StorageError::ScopeDenied)?,
                    };
                    *artifact = self.publish_managed_bytes(
                        effect.clone(),
                        &bytes,
                        &artifact.media_type,
                        Some(&mapped),
                    )?;
                    *binding = mapped;
                }
            }
        }
        Ok(images)
    }
}
