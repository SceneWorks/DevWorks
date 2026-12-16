//! Exact input resolution through existing artifact ownership; no I/O inside a write transaction.
use super::{PreparedTool, ProviderError};
use crate::protocol::provider::{ArtifactRef, NativeBinding, SchemaRef, ToolSchema};
use crate::{context::InvocationContext, ports::storage::ApplicationStore};
use serde_json::Value;

/// Resolves a CURRENT registered built-in or installed-package schema for this exact ref/scope.
/// Implementations must reject inactive, unregistered, foreign or changed publications.
pub trait SchemaDocuments: Send + Sync {
    fn resolve(
        &self,
        context: &InvocationContext,
        reference: &SchemaRef,
    ) -> Result<Value, ProviderError>;
    /// Resolves current capability/schema/alias binding and the owning tool description.
    fn tool(
        &self,
        _context: &InvocationContext,
        _alias: &ToolSchema,
    ) -> Result<PreparedTool, ProviderError> {
        Err(ProviderError::MaterialUnavailable)
    }
}
type DreamGraphViews =
    std::collections::HashSet<crate::services::dreaming::windows::DreamGraphView>;

pub trait Materials {
    fn visible_dream_receipts(
        &self,
        _operation: &crate::protocol::OperationId,
        receipts: &[(i64, String)],
    ) -> Result<(Vec<bool>, DreamGraphViews), ProviderError> {
        Ok((vec![false; receipts.len()], Default::default()))
    }
    /// Resolve each previously delivered page to its currently authorized physical
    /// source. A missing source withholds the page from this request.
    fn page_sources(
        &self,
        references: &[ArtifactRef],
    ) -> Result<Vec<Option<ArtifactRef>>, ProviderError> {
        Ok(vec![None; references.len()])
    }
    fn artifact(&self, reference: &ArtifactRef, max_bytes: u64) -> Result<Vec<u8>, ProviderError>;
    /// Native continuation bytes require their original immutable host/version binding.
    fn native(
        &self,
        _reference: &ArtifactRef,
        _binding: &NativeBinding,
        _max_bytes: u64,
    ) -> Result<Vec<u8>, ProviderError> {
        Err(ProviderError::ForeignNative)
    }
    fn schema(&self, reference: &SchemaRef) -> Result<Value, ProviderError>;
    fn tool(&self, _alias: &ToolSchema) -> Result<PreparedTool, ProviderError> {
        Err(ProviderError::MaterialUnavailable)
    }
}
/// Exact, bounded artifact reads with the artifact's creation provenance. The artifact service
/// implements it; the provider code depends only on this trait.
pub trait ExactArtifacts: Send + Sync {
    /// Physical sources rechecked at send. Derived pages are resolved by their owner.
    fn page_sources(
        &self,
        _snapshot: &dyn crate::ports::storage::ReadSnapshot,
        _ctx: &InvocationContext,
        references: &[ArtifactRef],
        _skill: Option<&crate::services::instructions::scoped::SkillWitness>,
    ) -> Result<Vec<Option<ArtifactRef>>, crate::ports::storage::StorageError> {
        Ok(vec![None; references.len()])
    }
    fn read_exact_artifact(
        &self,
        store: &dyn ApplicationStore,
        context: &InvocationContext,
        reference: &ArtifactRef,
        max_bytes: u64,
    ) -> Result<(Vec<u8>, Value), ProviderError>;
}
/// Scope-bound adapter to the real ArtifactService. This object never grants artifact access.
pub struct OwnedMaterials<'a> {
    pub store: &'a dyn ApplicationStore,
    pub artifacts: &'a dyn ExactArtifacts,
    pub context: &'a InvocationContext,
    pub schemas: &'a dyn SchemaDocuments,
    /// Already bound to the source frame and revalidated by the native send gate.
    pub scoped_skill: Option<&'a crate::services::instructions::scoped::SkillWitness>,
}
impl Materials for OwnedMaterials<'_> {
    fn visible_dream_receipts(
        &self,
        operation: &crate::protocol::OperationId,
        receipts: &[(i64, String)],
    ) -> Result<(Vec<bool>, DreamGraphViews), ProviderError> {
        use crate::ports::storage::{KnowledgeScope, StorageError, read_snapshot};
        use crate::services::dreaming::windows::{prior_action, receipt_graph_views};
        let scope = self
            .context
            .project_id()
            .cloned()
            .map_or(KnowledgeScope::Workspace, KnowledgeScope::Project);
        read_snapshot(self.store, &Default::default(), |read| {
            let repo = read.dreaming()?;
            let Some(run) = repo
                .dream_live_run(&scope)?
                .filter(|r| r.operation_id.as_ref() == Some(operation))
            else {
                return Ok((vec![false; receipts.len()], Default::default()));
            };
            let mut allowed = Vec::with_capacity(receipts.len());
            let mut views = DreamGraphViews::new();
            for (index, digest) in receipts {
                let action = match prior_action(repo, &run, *index) {
                    Ok(row) => row,
                    Err(StorageError::ViewUnavailable | StorageError::ScopeDenied) => {
                        allowed.push(false);
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                if crate::fingerprint::sha256_hex(action.action["result"].to_string().as_bytes())
                    != *digest
                {
                    allowed.push(false);
                    continue;
                }
                let sources = match receipt_graph_views(repo, &run, &action) {
                    Ok(sources) => sources,
                    Err(StorageError::ViewUnavailable | StorageError::ScopeDenied) => {
                        allowed.push(false);
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                let mut visible = true;
                for source in &sources {
                    if !views.contains(source)
                        && !(source.member(read.projects())?
                            && source.published(read.indexing())?)
                    {
                        visible = false;
                        break;
                    }
                }
                allowed.push(visible);
                if visible {
                    views.extend(sources);
                }
            }
            Ok((allowed, views))
        })
        .map_err(|_| ProviderError::MaterialUnavailable)
    }
    fn page_sources(
        &self,
        references: &[ArtifactRef],
    ) -> Result<Vec<Option<ArtifactRef>>, ProviderError> {
        crate::ports::storage::read_snapshot(self.store, &Default::default(), |read| {
            self.artifacts
                .page_sources(read, self.context, references, self.scoped_skill)
        })
        .map_err(|_| ProviderError::MaterialUnavailable)
    }
    fn artifact(&self, reference: &ArtifactRef, max_bytes: u64) -> Result<Vec<u8>, ProviderError> {
        self.artifacts
            .read_exact_artifact(self.store, self.context, reference, max_bytes)
            .map(|v| v.0)
    }
    fn native(
        &self,
        reference: &ArtifactRef,
        binding: &NativeBinding,
        max_bytes: u64,
    ) -> Result<Vec<u8>, ProviderError> {
        exact_native(
            self.artifacts,
            self.store,
            self.context,
            reference,
            binding,
            max_bytes,
        )
    }
    fn tool(&self, alias: &ToolSchema) -> Result<PreparedTool, ProviderError> {
        self.schemas.tool(self.context, alias)
    }
    fn schema(&self, reference: &SchemaRef) -> Result<Value, ProviderError> {
        let schema = self.schemas.resolve(self.context, reference)?;
        verify_schema(reference, &schema)?;
        Ok(schema)
    }
}
pub fn tools(
    materials: &dyn Materials,
    aliases: &[ToolSchema],
    mut charge: impl FnMut(&PreparedTool) -> Result<(), ProviderError>,
) -> Result<Vec<PreparedTool>, ProviderError> {
    // Provider tool definitions are part of the reusable prompt prefix. A caller that
    // discovers the same built-in, package and MCP tools in a different order must send
    // the same definition order without changing the frozen alias names or schemas.
    let mut ordered = aliases.iter().collect::<Vec<_>>();
    ordered.sort_by(|a, b| {
        a.capability_id
            .as_str()
            .cmp(b.capability_id.as_str())
            .then_with(|| a.wire_name.cmp(&b.wire_name))
    });
    ordered
        .iter()
        .map(|alias| {
            let tool = materials.tool(alias)?;
            if tool.wire_name != alias.wire_name
                || tool.capability_id.as_str() != alias.capability_id.as_str()
                || tool.input_schema.schema_id.as_str() != alias.input_schema.schema_id.as_str()
                || tool.input_schema.revision != alias.input_schema.revision
                || tool.input_schema.sha256 != alias.input_schema.sha256
            {
                return Err(ProviderError::InvalidInput("tool_registration_binding"));
            }
            // Charge before canonical verification and retaining another resolved schema.
            // The encoder shares this budget with artifact expansion and the final wire bound.
            charge(&tool)?;
            verify_schema(&alias.input_schema, &tool.schema)?;
            Ok(tool)
        })
        .collect()
}

/// Every material source, including an injected resolver, must present the exact registered ref.
pub fn schema(materials: &dyn Materials, reference: &SchemaRef) -> Result<Value, ProviderError> {
    let schema = materials.schema(reference)?;
    verify_schema(reference, &schema)?;
    Ok(schema)
}
fn verify_schema(reference: &SchemaRef, schema: &Value) -> Result<(), ProviderError> {
    let canonical =
        crate::jcs::canonicalize(schema).map_err(|_| ProviderError::InvalidInput("schema_json"))?;
    if crate::fingerprint::sha256_hex(canonical.as_bytes()) != reference.sha256.as_str() {
        return Err(ProviderError::InvalidInput("schema_digest"));
    }
    if !schema.is_object() {
        return Err(ProviderError::InvalidInput("schema_document"));
    }
    Ok(())
}

/// Records the actual reads, including refs nested in context/native/tool-result artifacts.
pub(crate) struct TrackedMaterials<'a> {
    pub source: &'a dyn Materials,
    pub references: std::cell::RefCell<Vec<ArtifactRef>>,
}
impl TrackedMaterials<'_> {
    fn remember(
        &self,
        reference: &ArtifactRef,
        max: u64,
        bytes: Vec<u8>,
    ) -> Result<Vec<u8>, ProviderError> {
        reference.validate().map_err(ProviderError::InvalidInput)?;
        if bytes.len() as u64 > max {
            return Err(ProviderError::TooLarge);
        }
        if reference.byte_length.get() as u64 != bytes.len() as u64
            || crate::fingerprint::sha256_hex(&bytes) != reference.sha256.as_str()
        {
            return Err(ProviderError::MaterialUnavailable);
        }
        let mut refs = self.references.borrow_mut();
        if !refs.iter().any(|r| {
            r.artifact_id == reference.artifact_id
                && r.version_id == reference.version_id
                && r.sha256 == reference.sha256
                && r.byte_length == reference.byte_length
                && r.media_type == reference.media_type
        }) {
            refs.push(reference.clone());
        }
        Ok(bytes)
    }
}
impl Materials for TrackedMaterials<'_> {
    fn visible_dream_receipts(
        &self,
        operation: &crate::protocol::OperationId,
        receipts: &[(i64, String)],
    ) -> Result<(Vec<bool>, DreamGraphViews), ProviderError> {
        self.source.visible_dream_receipts(operation, receipts)
    }
    fn page_sources(
        &self,
        references: &[ArtifactRef],
    ) -> Result<Vec<Option<ArtifactRef>>, ProviderError> {
        let sources = self.source.page_sources(references)?;
        if sources.len() != references.len() {
            return Err(ProviderError::MaterialUnavailable);
        }
        let mut tracked = self.references.borrow_mut();
        for source in sources.iter().flatten() {
            if !tracked.contains(source) {
                tracked.push(source.clone());
            }
        }
        Ok(sources)
    }
    fn artifact(&self, reference: &ArtifactRef, max: u64) -> Result<Vec<u8>, ProviderError> {
        reference.validate().map_err(ProviderError::InvalidInput)?;
        self.remember(reference, max, self.source.artifact(reference, max)?)
    }
    fn native(
        &self,
        reference: &ArtifactRef,
        binding: &NativeBinding,
        max: u64,
    ) -> Result<Vec<u8>, ProviderError> {
        reference.validate().map_err(ProviderError::InvalidInput)?;
        self.remember(reference, max, self.source.native(reference, binding, max)?)
    }
    fn schema(&self, reference: &SchemaRef) -> Result<Value, ProviderError> {
        self.source.schema(reference)
    }
    fn tool(&self, alias: &ToolSchema) -> Result<PreparedTool, ProviderError> {
        self.source.tool(alias)
    }
}

/// Verify the current native artifact and its original host and account binding before replay.
pub fn exact_native(
    artifacts: &dyn ExactArtifacts,
    store: &dyn ApplicationStore,
    context: &InvocationContext,
    reference: &ArtifactRef,
    binding: &NativeBinding,
    max_bytes: u64,
) -> Result<Vec<u8>, ProviderError> {
    let (bytes, provenance) =
        artifacts.read_exact_artifact(store, context, reference, max_bytes)?;
    let host = store.info().host_actor.0.as_str().to_owned();
    let original: NativeBinding =
        serde_json::from_value(provenance["derived"]["nativeBinding"].clone())
            .map_err(|_| ProviderError::ForeignNative)?;
    if original != *binding
        || provenance["principalKind"] != "Host"
        || provenance["producedBy"].as_str() != Some(&host)
        || !crate::kernel::derivation::DerivedKind::ProviderNativeContinuation.is_in(&provenance)
    {
        return Err(ProviderError::ForeignNative);
    }
    let version = crate::ports::storage::read_snapshot(
        store,
        &crate::ports::storage::ReadOptions::default(),
        |s| s.artifacts().version(&reference.version_id),
    )
    .map_err(|_| ProviderError::MaterialUnavailable)?
    .ok_or(ProviderError::MaterialUnavailable)?;
    if !version.live()
        || version.artifact_id != reference.artifact_id
        || version.blob_digest != reference.sha256.as_str()
        || version.byte_count != reference.byte_length.get()
        || version.media_type != reference.media_type
        || version.source["principalKind"] != "Host"
        || version.source["producedBy"].as_str() != Some(&host)
    {
        return Err(ProviderError::ForeignNative);
    }
    Ok(bytes)
}
