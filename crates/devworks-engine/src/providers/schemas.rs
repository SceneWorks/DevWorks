//! The current selected-operation and installed-package registry, never caller schema bytes.
use crate::native_aliases::{self, Alias};
use devworks_core::{
    authority::policy::{self, Verdict},
    context::InvocationContext,
    fingerprint::sha256_hex,
    ports::{packages::Inspection, storage::*},
    protocol::{
        Id, Revision,
        provider::{QualifiedId, SchemaRef, ToolSchema},
    },
    providers::{PreparedTool, ProviderError, materialize::SchemaDocuments},
    registry::{self, Mode, SchemaRevision},
    services::{
        UseCases,
        artifacts::ArtifactService,
        mcp::{McpSelectionFence, McpToolMaterial},
        packages::{PackageService, policy as package_policy},
    },
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    sync::{Arc, OnceLock},
};

pub struct RegisteredSchemas {
    store: Arc<dyn ApplicationStore>,
    cases: UseCases,
    packages: Option<Arc<PackageService>>,
    artifacts: Arc<ArtifactService>,
}

/// One authorization snapshot for the MCP tools resolved in a single preparation step.
/// Estimation, request encoding, and the final send gate each take their own snapshot.
pub(crate) struct RequestSchemas<'a> {
    registry: &'a RegisteredSchemas,
    context: &'a InvocationContext,
    mcp: OnceLock<Result<(Vec<McpToolMaterial>, McpSelectionFence), ProviderError>>,
}

impl RequestSchemas<'_> {
    pub(crate) fn mcp_selection_fence(&self) -> Option<McpSelectionFence> {
        self.mcp
            .get()
            .and_then(|selection| selection.as_ref().ok())
            .map(|(_, fence)| fence.clone())
    }
}

impl SchemaDocuments for RequestSchemas<'_> {
    fn resolve(
        &self,
        context: &InvocationContext,
        reference: &SchemaRef,
    ) -> Result<Value, ProviderError> {
        if context != self.context {
            return Err(ProviderError::MaterialUnavailable);
        }
        self.registry.resolve(context, reference)
    }

    fn tool(
        &self,
        context: &InvocationContext,
        alias: &ToolSchema,
    ) -> Result<PreparedTool, ProviderError> {
        if context != self.context {
            return Err(ProviderError::MaterialUnavailable);
        }
        if alias.capability_id.as_str().starts_with("mcp/") {
            let (materials, _) = self
                .mcp
                .get_or_init(|| self.registry.selected_mcp_materials(context))
                .as_ref()
                .map_err(Clone::clone)?;
            return prepare_mcp_tool(materials, alias);
        }
        self.registry.tool(context, alias)
    }
}

fn package_wire_name(
    inspection: &Inspection,
    contribution: &devworks_core::ports::packages::InspectedContribution,
) -> String {
    let name = contribution.id.split_once('/').map_or("", |(_, name)| name);
    let name: String = name
        .chars()
        .take(28)
        .map(|c| if c == '.' { '_' } else { c })
        .collect();
    let identity = sha256_hex(
        format!(
            "{}:{}:{}",
            contribution.id, inspection.manifest_digest, contribution.contract_digest
        )
        .as_bytes(),
    );
    format!("pkg_{name}_{}", &identity[..24])
}

fn mode_namespace(mode: Mode) -> &'static str {
    match mode {
        Mode::Query => "devworks-query",
        Mode::Command => "devworks-command",
    }
}

pub(crate) fn builtin_operation(capability: &str) -> Option<(&str, Option<Mode>)> {
    if let Some(operation) = capability.strip_prefix("devworks-query/") {
        Some((operation, Some(Mode::Query)))
    } else if let Some(operation) = capability.strip_prefix("devworks-command/") {
        Some((operation, Some(Mode::Command)))
    } else {
        capability
            .strip_prefix("devworks/")
            .map(|operation| (operation, None))
    }
}

fn matches_builtin_capability(capability: &str, operation: &str, mode: Mode) -> bool {
    builtin_operation(capability).is_some_and(|(selected_operation, selected_mode)| {
        selected_operation == operation && selected_mode.is_none_or(|selected| selected == mode)
    })
}

fn builtin_tool(
    operation: &str,
    mode: Mode,
    revision: SchemaRevision,
    wire_name: &str,
    selected: &registry::ModeBinding,
) -> Result<ToolSchema, ProviderError> {
    let schema: Value = selected.input_schema(revision).to_value();
    let reference = schema_ref(operation, mode, revision, &schema)?;
    Ok(ToolSchema {
        wire_name: wire_name.into(),
        capability_id: QualifiedId::try_from(format!("devworks/{operation}"))
            .map_err(ProviderError::InvalidInput)?,
        input_schema: reference,
    })
}
/// Current built-in tools the shared selection permits this agent to see. This is the
/// complete inventory, not a provider request: a turn planner must project a bounded
/// subset before dispatch because one request accepts at most 256 aliases. Query and
/// command bindings have distinct frozen IDs so both modes can be offered in one turn.
fn render_builtins(
    selected: Vec<(&'static str, Mode, SchemaRevision)>,
) -> Result<Vec<ToolSchema>, StorageError> {
    let mut tools = selected
        .into_iter()
        .map(|(name, mode, revision)| {
            let mode_name = match mode {
                Mode::Query => "query",
                Mode::Command => "command",
            };
            let wire_name = if name == "database.mysql_readonly_query" {
                "mysql_readonly_query".into()
            } else {
                format!("{}_{}", name.replace('.', "_"), mode_name)
            };
            if wire_name.len() > 128 {
                return Err(StorageError::InvalidRecord(
                    "built-in alias too long".into(),
                ));
            }
            let binding = registry::find(name)
                .and_then(|descriptor| descriptor.binding(mode))
                .ok_or(StorageError::ScopeDenied)?;
            let mut tool =
                builtin_tool(name, mode, revision, &wire_name, binding).map_err(|error| {
                    StorageError::InvalidRecord(format!("built-in schema: {error:?}"))
                })?;
            tool.capability_id =
                QualifiedId::try_from(format!("{}/{}", mode_namespace(mode), name))
                    .map_err(|error| StorageError::InvalidRecord(error.into()))?;
            Ok(tool)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let aliases = native_aliases::selected(&tools)
        .map(|alias| {
            alias
                .tool()
                .map_err(|_| StorageError::InvalidRecord("invalid analysis tool schema".into()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    tools.extend(aliases);
    tools.sort_by(|a, b| {
        a.capability_id
            .as_str()
            .cmp(b.capability_id.as_str())
            .then_with(|| a.wire_name.cmp(&b.wire_name))
    });
    if tools
        .iter()
        .map(|tool| tool.wire_name.as_str())
        .collect::<std::collections::HashSet<_>>()
        .len()
        != tools.len()
    {
        return Err(StorageError::InvalidRecord(
            "ambiguous built-in alias".into(),
        ));
    }
    Ok(tools)
}

fn selected_builtin_bindings(
    store: &dyn ApplicationStore,
    ctx: &InvocationContext,
    descriptors: impl Iterator<Item = &'static registry::OperationDescriptor>,
    required_mode: Option<Mode>,
    registered: impl Fn(&str, Mode) -> bool,
) -> Result<Vec<(&'static str, Mode, SchemaRevision)>, StorageError> {
    if ctx.principal_kind() != devworks_core::context::PrincipalKind::Agent {
        return Err(StorageError::ScopeDenied);
    }
    read_snapshot(store, &ReadOptions::default(), |snapshot| {
        current_context(snapshot, ctx)?;
        let worktree = assignment_worktree(snapshot, ctx)?;
        let ctx = worktree.as_ref().unwrap_or(ctx);
        let principal = snapshot.authority().principal(ctx.principal())?;
        let plan_reviewer = principal.as_ref().and_then(|p| p.role)
            == Some(devworks_core::settings::catalog::AgentRole::PlanReviewer);
        let source_enabled = if plan_reviewer {
            crate::plan_review::source_enabled(snapshot.work(), ctx)?
        } else {
            false
        };
        let effective = policy::resolve_policy(snapshot.configuration(), ctx.project_id())?;
        let mut selected = Vec::new();
        for descriptor in descriptors {
            if plan_reviewer && !(source_enabled && descriptor.name == "code.source") {
                continue;
            }
            for binding in descriptor.modes {
                if required_mode.is_none_or(|mode| mode == binding.mode)
                    && registered(descriptor.name, binding.mode)
                    && matches!(
                        policy::registered_tool_visibility(
                            ctx,
                            principal.as_ref(),
                            &effective,
                            descriptor,
                            binding,
                            binding.effect,
                        ),
                        Verdict::Allow
                    )
                {
                    let revision = *descriptor.revisions.last().ok_or_else(|| {
                        StorageError::InvalidRecord("operation has no schema revision".into())
                    })?;
                    selected.push((descriptor.name, binding.mode, revision));
                }
            }
        }
        Ok(selected)
    })
}

/// The disposable reviewer mounts only the frozen parent code.source read owner.
/// Use the same native operation policy and alias/schema renderer as the runtime.
pub(crate) fn managed_plan_tools(
    store: &dyn ApplicationStore,
    ctx: &InvocationContext,
) -> Result<Vec<ToolSchema>, StorageError> {
    render_builtins(selected_builtin_bindings(
        store,
        ctx,
        registry::find("code.source").into_iter(),
        Some(Mode::Query),
        |operation, mode| operation == "code.source" && mode == Mode::Query,
    )?)
}

impl RegisteredSchemas {
    pub fn new(
        store: Arc<dyn ApplicationStore>,
        cases: UseCases,
        packages: Option<Arc<PackageService>>,
        artifacts: Arc<ArtifactService>,
    ) -> Self {
        Self {
            store,
            cases,
            packages,
            artifacts,
        }
    }

    pub(crate) fn for_request<'a>(&'a self, context: &'a InvocationContext) -> RequestSchemas<'a> {
        RequestSchemas {
            registry: self,
            context,
            mcp: OnceLock::new(),
        }
    }

    /// Generates the exact same schema reference consumed by resolve/tool. No arbitrary ID is
    /// parsed into an operation, and no uncomposed operation enters this inventory. This is
    /// only a candidate alias: `SchemaDocuments::tool(context, alias)` separately qualifies
    /// the current principal/profile/selected operation before any provider receives it.
    pub fn builtin(
        &self,
        operation: &str,
        mode: Mode,
        revision: SchemaRevision,
        wire_name: &str,
    ) -> Result<ToolSchema, ProviderError> {
        let descriptor = registry::find(operation).ok_or(ProviderError::MaterialUnavailable)?;
        let selected = descriptor
            .binding(mode)
            .ok_or(ProviderError::MaterialUnavailable)?;
        if !descriptor.supports(revision) || !self.registered(operation, mode) {
            return Err(ProviderError::MaterialUnavailable);
        }
        builtin_tool(operation, mode, revision, wire_name, selected)
    }

    pub fn selected_builtins(
        &self,
        ctx: &InvocationContext,
    ) -> Result<Vec<ToolSchema>, StorageError> {
        let selected = self.selected_builtin_bindings(ctx, registry::all().iter(), None)?;
        render_builtins(selected)
    }

    fn selected_builtin_bindings(
        &self,
        ctx: &InvocationContext,
        descriptors: impl Iterator<Item = &'static registry::OperationDescriptor>,
        required_mode: Option<Mode>,
    ) -> Result<Vec<(&'static str, Mode, SchemaRevision)>, StorageError> {
        selected_builtin_bindings(
            self.store.as_ref(),
            ctx,
            descriptors,
            required_mode,
            |name, mode| self.registered(name, mode),
        )
    }

    pub fn selected_mcp_tools(
        &self,
        ctx: &InvocationContext,
    ) -> Result<Vec<ToolSchema>, StorageError> {
        let service = self.cases.mcp_service().ok_or(StorageError::ScopeDenied)?;
        read_snapshot(self.store.as_ref(), &ReadOptions::default(), |snapshot| {
            service
                .selected_tool_materials(ctx, snapshot)
                .map(|materials| {
                    materials
                        .into_iter()
                        .map(|material| material.alias)
                        .collect()
                })
        })
    }

    /// The provider caller's full currently selected, durably dispatchable inventory. Keep
    /// external aliases behind the same selection and authority check as the tool dispatcher.
    pub fn selected_agent_tools(
        &self,
        ctx: &InvocationContext,
    ) -> Result<Vec<ToolSchema>, StorageError> {
        let mut tools = self.selected_builtins(ctx)?;
        if self.cases.mcp_service().is_some()
            && !crate::plan_review::isolated_role(self.store.as_ref(), ctx)?
        {
            tools.extend(self.selected_mcp_tools(ctx)?);
        }
        tools.extend(self.selected_package_tools(ctx)?);
        tools.sort_by(|a, b| {
            a.capability_id
                .as_str()
                .cmp(b.capability_id.as_str())
                .then_with(|| a.wire_name.cmp(&b.wire_name))
        });
        let mut names = std::collections::HashSet::new();
        let mut ids = std::collections::HashSet::new();
        if tools
            .iter()
            .any(|tool| !names.insert(&tool.wire_name) || !ids.insert(tool.capability_id.as_str()))
        {
            return Err(StorageError::InvalidRecord(
                "ambiguous selected agent tool".into(),
            ));
        }
        Ok(tools)
    }

    /// Only explicit package-tool selections can reach an agent's provider request. Use
    /// the same installed-version and file checks that materialization and dispatch repeat
    /// at their own boundaries.
    pub(crate) fn selected_package_tools(
        &self,
        ctx: &InvocationContext,
    ) -> Result<Vec<ToolSchema>, StorageError> {
        if self.packages.is_none() || !self.cases.has_query("addons.catalog") {
            return Ok(Vec::new());
        }
        let choices = read_snapshot(self.store.as_ref(), &ReadOptions::default(), |snapshot| {
            let policy = match package_context(snapshot, ctx) {
                Ok(policy) => policy,
                Err(StorageError::ScopeDenied) => return Ok(BTreeMap::new()),
                Err(error) => return Err(error),
            };
            let mut packages: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for (capability, on) in policy.tool_overrides.into_iter().flatten() {
                if !on || capability.starts_with("mcp/") || builtin_operation(&capability).is_some()
                {
                    continue;
                }
                if let Some((package, _)) = capability.split_once('/') {
                    packages
                        .entry(package.to_owned())
                        .or_default()
                        .insert(capability);
                }
            }
            Ok(packages)
        })?;
        let mut tools = Vec::new();
        for (package, enabled) in choices {
            let (inspection, _) = match self.package_metadata(ctx, &package) {
                Ok(installed) => installed,
                Err(ProviderError::MaterialUnavailable | ProviderError::Unsupported(_)) => continue,
                Err(error) => {
                    return Err(StorageError::InvalidRecord(format!(
                        "package tool selection: {error:?}"
                    )));
                }
            };
            for c in inspection
                .contributions
                .iter()
                .filter(|c| c.kind == "Tool" && enabled.contains(&c.id))
            {
                let Some(descriptor) = c.descriptor.as_ref() else {
                    continue;
                };
                if devworks_core::fingerprint::canonical_digest(descriptor)
                    .ok()
                    .as_ref()
                    != Some(&c.contract_digest)
                {
                    continue;
                }
                let schema = &descriptor["meta"]["inputSchema"];
                if !inspection
                    .schema_assets
                    .iter()
                    .any(|asset| &asset.reference == schema)
                {
                    continue;
                }
                let input_schema: SchemaRef =
                    serde_json::from_value(schema.clone()).map_err(|error| {
                        StorageError::InvalidRecord(format!(
                            "selected package tool schema: {error}"
                        ))
                    })?;
                let capability_id = QualifiedId::try_from(c.id.clone())
                    .map_err(|error| StorageError::InvalidRecord(error.into()))?;
                tools.push(ToolSchema {
                    capability_id,
                    wire_name: package_wire_name(&inspection, c),
                    input_schema,
                });
            }
        }
        Ok(tools)
    }

    fn selected_mcp_materials(
        &self,
        ctx: &InvocationContext,
    ) -> Result<(Vec<McpToolMaterial>, McpSelectionFence), ProviderError> {
        let service = self
            .cases
            .mcp_service()
            .ok_or(ProviderError::MaterialUnavailable)?;
        read_snapshot(self.store.as_ref(), &ReadOptions::default(), |snapshot| {
            service.selected_tool_materials_with_fence(ctx, snapshot)
        })
        .map_err(|_| ProviderError::MaterialUnavailable)
    }
    /// Only exact registered built-in bindings have a durable turn dispatcher. A package
    /// declaring a built-in-looking capability ID is still an external tool.
    pub(crate) fn builtin_binding(
        &self,
        capability: &QualifiedId,
        reference: &SchemaRef,
    ) -> Option<(&'static registry::OperationDescriptor, Mode, SchemaRevision)> {
        let (operation, selected_mode) = builtin_operation(capability.as_str())?;
        let descriptor = registry::find(operation)?;
        let revision = SchemaRevision(u32::try_from(reference.revision.get()).ok()?);
        for binding in descriptor.modes {
            if selected_mode.is_some_and(|mode| mode != binding.mode) {
                continue;
            }
            let Ok(registered) = self.builtin(operation, binding.mode, revision, "recorded") else {
                continue;
            };
            if registered.input_schema.schema_id == reference.schema_id
                && registered.input_schema.revision == reference.revision
                && registered.input_schema.sha256 == reference.sha256
            {
                return Some((descriptor, binding.mode, revision));
            }
        }
        None
    }
    pub(crate) fn selected_native_alias(
        &self,
        ctx: &InvocationContext,
        alias: Alias,
        reference: &SchemaRef,
    ) -> Result<ToolSchema, ProviderError> {
        let expected = alias.tool()?;
        if !equal(&expected.input_schema, reference) {
            return Err(ProviderError::MaterialUnavailable);
        }
        // Use the same selection policy as the inventory, checking only this alias's operation
        // dependencies. Resolving or rechecking one alias must not rebuild unrelated schemas.
        let operations = alias.operations();
        let selected = self
            .selected_builtin_bindings(
                ctx,
                operations.iter().filter_map(|name| registry::find(name)),
                None,
            )
            .map_err(|_| ProviderError::MaterialUnavailable)?;
        if !alias.selected(|op, mode| {
            selected
                .iter()
                .any(|(name, active_mode, _)| *name == op && *active_mode == mode)
        }) {
            return Err(ProviderError::MaterialUnavailable);
        }
        Ok(expected)
    }
    /// Execute a host-defined tool through its exact selected native operations. Agent tool
    /// dispatch calls this after recording the dispatch marker and reading the bound arguments.
    pub fn dispatch_native_alias(
        &self,
        engine: &crate::turn_engine::TurnEngine,
        ctx: &InvocationContext,
        capability: &QualifiedId,
        reference: &SchemaRef,
        options: &ReadOptions,
        arguments: &Value,
    ) -> Result<Value, StorageError> {
        let alias = Alias::from_capability(capability.as_str()).ok_or(StorageError::ScopeDenied)?;
        self.selected_native_alias(ctx, alias, reference)
            .map_err(|_| StorageError::ScopeDenied)?;
        alias.dispatch(engine, ctx, options, arguments)
    }
    fn registered(&self, op: &str, mode: Mode) -> bool {
        match mode {
            Mode::Query => self.cases.has_query(op),
            Mode::Command => self.cases.has_command(op),
        }
    }
    fn builtin_document(
        &self,
        ctx: &InvocationContext,
        reference: &SchemaRef,
    ) -> Result<
        Option<(
            Value,
            &'static registry::OperationDescriptor,
            &'static registry::ModeBinding,
        )>,
        ProviderError,
    > {
        // The schema ID names the one operation and mode whose document can match, so only that
        // binding is materialized and hashed.
        let revision = SchemaRevision(
            u32::try_from(reference.revision.get())
                .map_err(|_| ProviderError::MaterialUnavailable)?,
        );
        let Some((name, mode)) = builtin_schema_binding(reference.schema_id.as_str()) else {
            return Ok(None);
        };
        if let Some(d) = registry::find(name) {
            for selected in d.modes.iter().filter(|binding| binding.mode == mode) {
                if !self.registered(d.name, selected.mode) || !d.supports(revision) {
                    continue;
                }
                let schema: Value = selected.input_schema(revision).to_value();
                let expected = schema_ref(d.name, selected.mode, revision, &schema)?;
                if equal(&expected, reference) {
                    read_snapshot(self.store.as_ref(), &ReadOptions::default(), |s| {
                        current_context(s, ctx)?;
                        let worktree = if d.family == "indexing" {
                            assignment_worktree(s, ctx)?
                        } else {
                            None
                        };
                        let ctx = worktree.as_ref().unwrap_or(ctx);
                        let principal = s.authority().principal(ctx.principal())?;
                        let effective =
                            policy::resolve_policy(s.configuration(), ctx.project_id())?;
                        if !matches!(
                            policy::registered_tool_visibility(
                                ctx,
                                principal.as_ref(),
                                &effective,
                                d,
                                selected,
                                selected.effect
                            ),
                            Verdict::Allow
                        ) {
                            return Err(StorageError::ScopeDenied);
                        }
                        Ok(())
                    })
                    .map_err(|_| ProviderError::MaterialUnavailable)?;
                    return Ok(Some((schema, d, selected)));
                }
            }
        }
        Ok(None)
    }
    fn package_metadata(
        &self,
        ctx: &InvocationContext,
        package: &str,
    ) -> Result<(Inspection, i64), ProviderError> {
        let service = self
            .packages
            .as_ref()
            .ok_or(ProviderError::MaterialUnavailable)?;
        if !self.cases.has_query("addons.catalog") {
            return Err(ProviderError::MaterialUnavailable);
        }
        let (record, version, revision) =
            read_snapshot(self.store.as_ref(), &ReadOptions::default(), |s| {
                package_context(s, ctx)?;
                let registry = service.registry(s.packages())?;
                let (record, version) = registry.get(package).ok_or(StorageError::ScopeDenied)?;
                let view = devworks_core::services::packages::view::package_record(
                    s.packages(),
                    &registry,
                    record,
                    service.platform(),
                    service.runtimes().as_ref(),
                    ctx.project_id().map(|p| p.0.as_str()),
                )?;
                if !matches!(
                    view.availability,
                    Some(devworks_core::protocol::records::PackageAvailability::Ready)
                ) {
                    return Err(StorageError::ScopeDenied);
                }
                Ok((
                    record.clone(),
                    version.clone().ok_or(StorageError::ScopeDenied)?,
                    s.packages().registry_revision()?,
                ))
            })
            .map_err(|_| ProviderError::MaterialUnavailable)?;
        let mut inspection =
            package_policy::inspection(&version).ok_or(ProviderError::MaterialUnavailable)?;
        if crate::package_host::recovery::compact(&inspection) {
            // The legacy record still binds its original bundle. Reinspection never accepts a
            // caller substitute or weakens original visibility to obtain it.
            use crate::package_host::recovery::{Refused, recover};
            let info = self.store.info();
            let metadata_context = devworks_core::context::HostIngress::new(self.store.as_ref())
                .context(
                    info.host_actor,
                    devworks_core::context::PrincipalKind::Host,
                    ctx.invocation_id().clone(),
                    Id::new("package-metadata-recovery").expect("static"),
                    devworks_core::protocol::Counter::new(info.restore_epoch)
                        .map_err(|_| ProviderError::MaterialUnavailable)?,
                    Revision::new(1).expect("positive"),
                );
            inspection = recover(
                self.store.as_ref(),
                &self.artifacts,
                service,
                &metadata_context,
                &version,
            )
            .map_err(|refused| match refused {
                Refused::NoSource => {
                    ProviderError::Unsupported("legacy package metadata needs reinstall")
                }
                Refused::Unreadable => {
                    ProviderError::Unsupported("legacy package source unavailable; reinstall")
                }
                Refused::Mismatch => ProviderError::MaterialUnavailable,
            })?;
            if inspection.package_id != record.package_id {
                return Err(ProviderError::MaterialUnavailable);
            }
        }
        Ok((inspection, revision))
    }
    fn package_document(
        &self,
        ctx: &InvocationContext,
        reference: &SchemaRef,
    ) -> Result<Value, ProviderError> {
        let package = reference
            .schema_id
            .as_str()
            .split('/')
            .next()
            .ok_or(ProviderError::MaterialUnavailable)?;
        let (inspection, revision) = self.package_metadata(ctx, package)?;
        let value = self.package_schema(&inspection, reference)?;
        self.package_version_current(ctx, &inspection, revision)?;
        Ok(value)
    }

    fn package_schema(
        &self,
        inspection: &Inspection,
        reference: &SchemaRef,
    ) -> Result<Value, ProviderError> {
        let value =
            serde_json::to_value(reference).map_err(|_| ProviderError::MaterialUnavailable)?;
        let asset = inspection
            .schema_assets
            .iter()
            .find(|asset| asset.reference == value)
            .ok_or(ProviderError::MaterialUnavailable)?;
        let bytes = self.file(inspection, &asset.path, 8 * 1024 * 1024)?;
        serde_json::from_slice(&bytes).map_err(|_| ProviderError::MaterialUnavailable)
    }

    fn package_version_current(
        &self,
        ctx: &InvocationContext,
        inspection: &Inspection,
        revision: i64,
    ) -> Result<(), ProviderError> {
        read_snapshot(self.store.as_ref(), &ReadOptions::default(), |read| {
            package_context(read, ctx)?;
            let current = read.packages().package(&inspection.package_id)?;
            if read.packages().registry_revision()? != revision
                || !current.is_some_and(|package| {
                    package.installed
                        && package.enabled
                        && package.active_digest.as_deref() == Some(&inspection.manifest_digest)
                })
            {
                return Err(StorageError::ScopeDenied);
            }
            Ok(())
        })
        .map_err(|_| ProviderError::MaterialUnavailable)
    }

    fn file(&self, i: &Inspection, path: &str, max: u64) -> Result<Vec<u8>, ProviderError> {
        let expected = i
            .files
            .iter()
            .find(|f| f.path == path)
            .ok_or(ProviderError::MaterialUnavailable)?;
        let length = expected.byte_length;
        if length > max {
            return Err(ProviderError::TooLarge);
        }
        let service = self
            .packages
            .as_ref()
            .ok_or(ProviderError::MaterialUnavailable)?;
        let file = std::fs::File::open(service.files().path(
            &i.package_id,
            &i.manifest_digest,
            path,
        ))
        .map_err(|_| ProviderError::MaterialUnavailable)?;
        let mut bytes = Vec::new();
        file.take(length + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| ProviderError::MaterialUnavailable)?;
        if bytes.len() as u64 != length || sha256_hex(&bytes) != expected.sha256 {
            return Err(ProviderError::MaterialUnavailable);
        }
        Ok(bytes)
    }
}
pub(crate) fn schema_ref(
    op: &str,
    mode: Mode,
    revision: SchemaRevision,
    schema: &Value,
) -> Result<SchemaRef, ProviderError> {
    let mode = match mode {
        Mode::Query => "query",
        Mode::Command => "command",
    };
    let canonical =
        devworks_core::jcs::canonicalize(schema).map_err(|_| ProviderError::MaterialUnavailable)?;
    Ok(SchemaRef {
        schema_id: QualifiedId::try_from(format!("devworks/{op}.{mode}.input"))
            .map_err(ProviderError::InvalidInput)?,
        revision: Revision::new(i64::from(revision.0)).map_err(ProviderError::InvalidInput)?,
        sha256: sha256_hex(canonical.as_bytes())
            .try_into()
            .map_err(ProviderError::InvalidInput)?,
    })
}
/// The operation and mode a built-in `devworks/{op}.{mode}.input` schema ID names.
fn builtin_schema_binding(schema_id: &str) -> Option<(&str, Mode)> {
    let rest = schema_id.strip_prefix("devworks/")?;
    if let Some(op) = rest.strip_suffix(".query.input") {
        Some((op, Mode::Query))
    } else {
        rest.strip_suffix(".command.input")
            .map(|op| (op, Mode::Command))
    }
}
fn equal(a: &SchemaRef, b: &SchemaRef) -> bool {
    a.schema_id.as_str() == b.schema_id.as_str() && a.revision == b.revision && a.sha256 == b.sha256
}
fn assignment_worktree(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
) -> Result<Option<InvocationContext>, StorageError> {
    use devworks_core::services::git::context::{AssignmentCheckout, assignment_worktree};
    match assignment_worktree(
        read,
        ctx,
        AssignmentCheckout {
            any_for_visibility: true,
            ..Default::default()
        },
    ) {
        Err(StorageError::ScopeDenied) => Ok(None),
        result => result,
    }
}

fn current_context(s: &dyn ReadSnapshot, ctx: &InvocationContext) -> Result<(), StorageError> {
    if s.stamp().store_id != *ctx.store_id()
        || s.stamp().restore_epoch != ctx.restore_epoch().get()
        || s.actors().actor_kind(ctx.principal())? != Some(ctx.principal_kind())
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(())
}
fn package_context(
    s: &dyn ReadSnapshot,
    ctx: &InvocationContext,
) -> Result<policy::EffectivePolicy, StorageError> {
    current_context(s, ctx)?;
    let d = registry::find("addons.catalog").ok_or(StorageError::ScopeDenied)?;
    let selected = d.binding(Mode::Query).ok_or(StorageError::ScopeDenied)?;
    let binding = s.authority().principal(ctx.principal())?;
    let effective = policy::resolve_policy(s.configuration(), ctx.project_id())?;
    if !matches!(
        policy::registered_tool_visibility(
            ctx,
            binding.as_ref(),
            &effective,
            d,
            selected,
            devworks_core::registry::EffectClass::External
        ),
        Verdict::Allow
    ) {
        return Err(StorageError::ScopeDenied);
    }
    if ctx.principal_kind() == devworks_core::context::PrincipalKind::Agent
        && effective.profile != Some(policy::AccessProfile::Full)
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(effective)
}

fn prepare_mcp_tool(
    materials: &[McpToolMaterial],
    alias: &ToolSchema,
) -> Result<PreparedTool, ProviderError> {
    let material = materials
        .iter()
        .find(|material| {
            material.alias.capability_id.as_str() == alias.capability_id.as_str()
                && material.alias.wire_name == alias.wire_name
                && equal(&material.alias.input_schema, &alias.input_schema)
        })
        .ok_or(ProviderError::MaterialUnavailable)?;
    Ok(PreparedTool {
        wire_name: alias.wire_name.clone(),
        capability_id: alias.capability_id.clone(),
        input_schema: alias.input_schema.clone(),
        schema: material.schema.clone(),
        description: Some(material.description.clone()),
    })
}

impl SchemaDocuments for RegisteredSchemas {
    fn resolve(
        &self,
        ctx: &InvocationContext,
        reference: &SchemaRef,
    ) -> Result<Value, ProviderError> {
        if let Some(alias) = Alias::from_schema(reference.schema_id.as_str()) {
            self.selected_native_alias(ctx, alias, reference)?;
            return Ok(alias.document());
        }
        use devworks_core::providers::chat_reply;
        if reference.schema_id.as_str() == chat_reply::SCHEMA_ID {
            return if ctx.ingress_namespace().as_str() == "workspace-replies"
                && ctx
                    .workspace_reply()
                    .and_then(|reply| reply.output_schema.as_ref())
                    == Some(reference)
                && reference == &chat_reply::reference()
            {
                Ok(chat_reply::document())
            } else {
                Err(ProviderError::MaterialUnavailable)
            };
        }
        let decision = devworks_core::providers::systemone::result_reference();
        if reference.schema_id == decision.schema_id {
            return if equal(reference, &decision) {
                Ok(devworks_core::providers::systemone::result_document())
            } else {
                Err(ProviderError::MaterialUnavailable)
            };
        }
        if reference.schema_id.as_str().starts_with("mcp/") {
            return self
                .selected_mcp_materials(ctx)?
                .0
                .into_iter()
                .find(|material| equal(&material.alias.input_schema, reference))
                .map(|material| material.schema)
                .ok_or(ProviderError::MaterialUnavailable);
        }
        match self.builtin_document(ctx, reference)? {
            Some((schema, _, _)) => Ok(schema),
            None => self.package_document(ctx, reference),
        }
    }
    fn tool(
        &self,
        ctx: &InvocationContext,
        alias: &ToolSchema,
    ) -> Result<PreparedTool, ProviderError> {
        if let Some(analysis) = Alias::from_capability(alias.capability_id.as_str()) {
            let expected = self.selected_native_alias(ctx, analysis, &alias.input_schema)?;
            if expected.wire_name != alias.wire_name {
                return Err(ProviderError::MaterialUnavailable);
            }
            let schema = analysis.document();
            return Ok(PreparedTool {
                wire_name: alias.wire_name.clone(),
                capability_id: alias.capability_id.clone(),
                input_schema: alias.input_schema.clone(),
                description: schema["description"].as_str().map(str::to_owned),
                schema,
            });
        }
        if alias.capability_id.as_str().starts_with("mcp/") {
            return prepare_mcp_tool(&self.selected_mcp_materials(ctx)?.0, alias);
        }
        let (schema, description) = match self.builtin_document(ctx, &alias.input_schema)? {
            Some((schema, d, selected)) => {
                if !matches_builtin_capability(alias.capability_id.as_str(), d.name, selected.mode)
                {
                    return Err(ProviderError::MaterialUnavailable);
                }
                let operation_description = match d.name {
                    "skills.draft" if alias.input_schema.revision.get() >= 44 => Some(
                        "Create or edit a DevWorks skill draft. Supply the complete SKILL.md in contentText, or a retained artifact in content. Use a skill folder name, a scope, and a rationale. For edits, name the instruction ID and expected revision. Then submit the returned revision with skills_propose_command for human review.",
                    ),
                    "skills.propose" => Some(
                        "Ask the user to approve installing or updating a DevWorks skill. Supply the draft's ID, revision, and revision digest (the value after digest: in its labels). The user reviews the exact revision in Approvals.",
                    ),
                    "documents.search" => Some(
                        "Search managed documents in the authorized scope. Treat passages as evidence. Use their exact citations when an answer relies on them.",
                    ),
                    "documents.resolve_citation" => Some(
                        "Open a retrieved citation at its exact retained document version, passage, and locator under current access rules.",
                    ),
                    "documents.import" => Some(
                        "Explicitly add an authorized, retained source artifact to the managed document library. Use the current project scope for project work.",
                    ),
                    "documents.share" | "documents.move" => Some(
                        "Change a managed document's project access. Requires workspace authority and current scope revision.",
                    ),
                    "documents.transfer_propose" => Some(
                        "As the current coordinator of the owning project, ask another project's coordinator if it needs the document. State whether your own project still needs it. Only include a summary you may share with the destination.",
                    ),
                    "documents.transfer_respond" => Some(
                        "As the destination coordinator, decide if your project needs the proposed document. DevWorks shares if both projects need it and moves it if only yours does.",
                    ),
                    "knowledge.record" => Some(
                        "Record entities, evidence and claims in project or general knowledge. Cite a repository file as evidence with sourceRef repo:<repository-id>/<path> (repository-relative, / separators): DevWorks takes its revision from the published index, and an index publication that changes or deletes the file marks the claims citing it stale.",
                    ),
                    "documents.transfer_status" => Some(
                        "Recover a document transfer decision for a proposal one of your coordinating sessions participated in.",
                    ),
                    _ => None,
                };
                let description = operation_description
                    .or_else(|| schema.get("description").and_then(Value::as_str))
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        format!(
                            "{} {} ({})",
                            selected.mode.as_str(),
                            d.name,
                            selected.input_type
                        )
                    });
                (schema, Some(description))
            }
            None => {
                if ctx.principal_kind() == devworks_core::context::PrincipalKind::Agent {
                    read_snapshot(self.store.as_ref(), &ReadOptions::default(), |read| {
                        current_context(read, ctx)?;
                        let selected =
                            policy::resolve_policy(read.configuration(), ctx.project_id())?
                                .tool_selected(alias.capability_id.as_str(), false);
                        if selected {
                            Ok(())
                        } else {
                            Err(StorageError::ScopeDenied)
                        }
                    })
                    .map_err(|_| ProviderError::MaterialUnavailable)?;
                }
                let package = alias
                    .capability_id
                    .as_str()
                    .split('/')
                    .next()
                    .ok_or(ProviderError::MaterialUnavailable)?;
                let (inspection, revision) = self.package_metadata(ctx, package)?;
                let contribution = inspection
                    .contributions
                    .iter()
                    .find(|c| c.kind == "Tool" && c.id == alias.capability_id.as_str())
                    .ok_or(ProviderError::MaterialUnavailable)?;
                let descriptor = contribution
                    .descriptor
                    .as_ref()
                    .ok_or(ProviderError::MaterialUnavailable)?;
                let digest = devworks_core::fingerprint::canonical_digest(descriptor)
                    .map_err(|_| ProviderError::MaterialUnavailable)?;
                if digest != contribution.contract_digest
                    || descriptor["meta"]["inputSchema"] != json!(alias.input_schema)
                {
                    return Err(ProviderError::MaterialUnavailable);
                }
                if alias.wire_name.starts_with("pkg_")
                    && alias.wire_name != package_wire_name(&inspection, contribution)
                {
                    return Err(ProviderError::MaterialUnavailable);
                }
                let schema = self.package_schema(&inspection, &alias.input_schema)?;
                let help = self.file(&inspection, &inspection.help_file, 1024 * 1024)?;
                let description =
                    String::from_utf8(help).map_err(|_| ProviderError::MaterialUnavailable)?;
                self.package_version_current(ctx, &inspection, revision)?;
                (schema, Some(description))
            }
        };
        Ok(PreparedTool {
            wire_name: alias.wire_name.clone(),
            capability_id: alias.capability_id.clone(),
            input_schema: alias.input_schema.clone(),
            schema,
            description,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_builtin_schema_id_names_exactly_its_operation_and_mode() {
        for descriptor in registry::all() {
            for binding in descriptor.modes {
                let revision = *descriptor.revisions.last().unwrap();
                let schema = binding.input_schema(revision).to_value();
                let reference =
                    schema_ref(descriptor.name, binding.mode, revision, &schema).unwrap();
                assert_eq!(
                    builtin_schema_binding(reference.schema_id.as_str()),
                    Some((descriptor.name, binding.mode))
                );
            }
        }
        assert_eq!(builtin_schema_binding("mcp/server/lookup.input"), None);
        assert_eq!(builtin_schema_binding("devworks/help.read.output"), None);
    }
}
