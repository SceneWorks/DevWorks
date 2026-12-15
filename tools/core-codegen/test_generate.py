"""Checks of the core code generator's schema-revision rules (standard library only).

Run from the repository root: python3 -m unittest discover -s tools/core-codegen -p 'test_*.py'
"""
import copy
import importlib.util
import json
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
_SPEC = importlib.util.spec_from_file_location('generate', HERE / 'generate.py')
generate = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(generate)



MCP = ('mcp.servers', 'mcp.configure', 'mcp.connect', 'mcp.disable', 'mcp.remove',
       'mcp.discover', 'mcp.select_tools', 'mcp.classify_tool',
       'mcp.resources', 'mcp.prompts', 'mcp.capabilities')

EVALS_41 = {
    'evals.configure_suite_runs', 'evals.schedule_suite_run', 'evals.start_suite_run',
    'evals.suite_results', 'evals.suite_run', 'evals.suite_run_estimate',
    'evals.suite_run_evidence', 'evals.suite_run_history', 'evals.suite_run_policy',
}

class SchemaRevisionRules(unittest.TestCase):
    def setUp(self):
        self.types = copy.deepcopy(generate.TYPES)
        self.revisions = copy.deepcopy(generate.REVISIONS)

    def tearDown(self):
        generate.TYPES.clear()
        generate.TYPES.update(self.types)
        generate.REVISIONS.clear()
        generate.REVISIONS.update(self.revisions)
        generate.RC = generate.revisioned_types()

    def test_the_recorded_spec_and_register_generate(self):
        names = {o['operation'] for _, o in generate.operations()}
        self.assertIn('artifacts.save', names)
        carried = {o['operation']: generate.introduced_in(o) for _, o in generate.operations()}
        self.assertEqual({n for n, s in carried.items() if s}, {
            'help.search', 'help.read', 'help.topic_for_screen', 'help.package_guides',
            'router.decision_models', 'router.decide',
            'git.integrate', 'git.push',
            'reviews.request', 'reviews.list', 'reviews.findings', 'reviews.readiness',
            'reviews.respond', 'reviews.adjudicate', 'reviews.inspect',
            'repositories.nodes', 'code.search', 'code.architecture', 'code.dependency',
            'code.impact', 'code.source', 'code.traverse', 'code.graph_scope_status', 'code.overview',
            'code.nodes_by_file', 'code.node_detail', 'code.set_trust', 'code.file_impact',
            'code.graph_schema', 'code.call_path', 'code.data_lineage', 'code.consumers',
            'code.publishers', 'code.snippet', 'code.repository_dependencies',
            'artifacts.save', 'artifacts.list', 'history.events', 'history.work_lineage',
            'documents.import', 'documents.list', 'documents.read', 'documents.share', 'documents.move',
            'documents.disable_retrieval', 'documents.remove_index',
            'documents.resolve_citation', 'documents.index',
            'approvals.list', 'approvals.inspect', 'approvals.propose', 'approvals.record_human_decision',
            'approvals.review_queue', 'notifications.list', 'notifications.read',
            'notifications.acknowledge', 'notifications.mark_read',
            'history.git_links', 'history.evidence_links', 'history.tool_usage', 'sessions.briefing',
            'resources.list', 'resources.acquire', 'resources.renew', 'resources.release',
            'resources.holders', 'resources.waiters', 'sessions.list', 'sessions.get',
            'sessions.append_message', 'sessions.start', 'sessions.end', 'agents.delegate', 'workspace.diagnostics',
            'workspace.logs', 'workspace.record_diagnostic', 'router.availability', 'router.catalog',
            'router.embedding_spaces', 'router.route', 'router.pin', 'router.usage', 'router.price_status', 'router.price_override',
            'projects.create', 'workflows.list', 'workflows.create_status', 'workflows.rename_status', 'workflows.order',
            'next_work.claim_project_queue', 'next_work.claim_feature_task',
            'next_work.inspect_claim', 'next_work.release_claim', 'next_work.inspect_queue',
            'knowledge.search', 'knowledge.read', 'knowledge.record', 'knowledge.revise',
            'knowledge.verify', 'knowledge.challenge', 'knowledge.diagnostics', 'knowledge.subgraph',
            'knowledge.entity_bundle', 'knowledge.entity_graph', 'knowledge.claim_bundle', 'knowledge.expand_frontier',
            'knowledge.query', 'knowledge.promote', 'knowledge.tagged_lessons', 'knowledge.relate',
            'knowledge.tag', 'knowledge.retract', 'knowledge.scope', 'knowledge.write_status',
            'knowledge.import_user_data', 'knowledge.delete_by_source',
            'dreaming.revert', 'dreaming.run', 'dreaming.runs', 'dreaming.report',
            'dreaming.settings', 'dreaming.propose',
            'addons.catalog', 'addons.install', 'addons.configure', 'addons.enable',
            'addons.disable', 'addons.update', 'addons.rollback', 'addons.uninstall',
            'router.connections', 'router.configure', 'jobs.list', 'jobs.create', 'jobs.edit',
            'jobs.enable', 'jobs.run_now', 'jobs.inspect', 'jobs.cancel', 'jobs.delete',
            'jobs.disable', 'web.search', 'web.fetch',
            # Feature readiness and queue/workflow revisions on every work record result.
            'features.list', 'features.get', 'features.create', 'features.edit_plan',
            'features.dependencies', 'features.edit', 'issues.list', 'issues.get',
            'issues.create', 'issues.edit', 'tasks.list', 'tasks.get', 'tasks.create',
            'tasks.edit', 'tasks.move', 'tasks.assign', 'tasks.dependency_links',
            'tasks.acceptance_evidence', 'tasks.sync_plan', 'tasks.set_feature',
            # A prioritization's bounded placement (one move, any bucket size).
            'features.prioritize', 'issues.prioritize', 'tasks.prioritize',
            'indexing.status', 'indexing.runs', 'indexing.refresh_overlay',
            'artifacts.read', 'git.pull_request', 'git.push', 'git.integrate', 'browser.sessions', 'browser.input',
            'reviews.list', 'reviews.inspect', 'reviews.request', 'reviews.findings',
            'reviews.respond', 'reviews.adjudicate', 'reviews.readiness',
            'github.account', 'github.poll_status', 'issues.link', 'issues.publish',
            'browser.upload', 'browser.console', 'browser.network',
            'desktop.inspect', 'desktop.capture', 'desktop.request_control',
            'desktop.input', 'desktop.release_control',
            'help.search', 'help.read', 'help.topic_for_screen', 'help.package_guides',
            'conventions.list', 'conventions.read', 'conventions.edit', 'conventions.move',
            'conventions.applicability', 'conventions.delete', 'conventions.delete_resource',
            'conventions.import', 'conventions.retire', 'conventions.index', 'conventions.search',
            'conventions.resources', 'conventions.version',
            'schemas.connections', 'schemas.objects', 'schemas.index', 'schemas.refresh',
            'schemas.configure', 'database.configure_sensitive_columns', 'schemas.code_references',
            'database.read', 'database.execute_write', 'database.apply_migration',
            'database.direct_schema_change', 'database.mysql_readonly_query',
            'database.sensitive_columns', 'database.edit_sensitive_column_rules',
            'analysis.health', 'analysis.cross_repo_links', 'analysis.community_analysis',
            'analysis.status', 'analysis.clusters', 'analysis.cluster_detail', 'analysis.link_and_detect',
            'analysis.process_batch', 'analysis.security', 'analysis.metrics', 'analysis.hotspots',
            'analysis.reanalyze', 'analysis.synthesize', 'analysis.fleet_health',
            'analysis.archival_candidates', 'analysis.file_hotspot',
            'projects.prepare_purge', 'projects.purge_manifest', 'projects.purge',
            'projects.purge_status', 'history.command_receipt', 'agents.post', 'agents.receive', 'agents.ack',
            'agents.history', 'agents.events', 'skills.resources', *MCP,
            'watch.create', 'watch.list', 'watch.inspect', 'watch.cancel', 'containers.create',
            'process.install_project_dependencies', 'skills.set_enabled',
            'addons.invoke', 'addons.invocation', 'addons.read_content', 'addons.run_workflow',
            'settings.read_effective', 'settings.validate', 'settings.save_revision',
            'settings.explain_source', 'dreaming.instructions', 'skills.discover', 'skills.read',
            'skills.draft', 'skills.history', 'skills.rollback', 'roles.read', 'roles.draft',
            'roles.history', 'roles.rollback', 'sessions.transcript',
            # DW-182: the hold conditions of a root at revision 20.
            'runs.start', 'runs.pause', 'runs.continue', 'runs.inspect', 'runs.eligibility',
            # DW-183: a project's agent assignments, introduced at revision 21.
            'agents.list',
            # DW-175: the host's screen-context notice, introduced at revision 23.
            'sessions.append_screen_context',
            # DW-423: coordinator document transfers, introduced at revision 29.
            'documents.transfer_propose', 'documents.transfer_respond', 'documents.transfer_status',
            'imports.preview', 'imports.configure', 'imports.apply', 'imports.runs', 'imports.inspect',
            'imports.settings', 'imports.sync', 'imports.history', 'imports.cancel',
            'maintenance.inspect', 'maintenance.cancel', 'maintenance.scheduled_prune',
            'evals.suites', 'evals.suite', 'evals.suite_history', 'evals.draft_suite',
            'evals.propose_suite', 'evals.activate_suite', 'evals.accept_exception',
            'evals.grade_mcp_command', 'evals.mcp_results','evals.skill_delivery_report',
            'workspace.approve_install', 'repository_docs.generate'} | EVALS_41)
        self.assertEqual({name for name, revisions in carried.items() if revisions == {41}},
                         EVALS_41)
        self.assertEqual({name for name, revisions in carried.items() if 42 in revisions},
                         {'sessions.start', 'agents.delegate'})
        self.assertEqual(carried['repository_docs.generate'], {35})

        for name in MCP:
            self.assertEqual(carried[name], {8})
        for name in ('addons.read_content', 'addons.run_workflow'):
            self.assertEqual(carried[name], {9})
        for name in ('agents.post', 'agents.receive', 'agents.ack', 'agents.history', 'agents.events'):
            self.assertEqual(carried[name], {7})
        for name in ('watch.create', 'watch.list', 'watch.inspect', 'watch.cancel'):
            self.assertEqual(carried[name], {8, 9, 18})
        for name in ('schemas.code_references', 'settings.read_effective', 'settings.validate',
                     'settings.save_revision', 'settings.explain_source'):
            self.assertEqual(carried[name], {8})
        for name in ('projects.prepare_purge', 'projects.purge_manifest', 'projects.purge',
                     'projects.purge_status', 'history.command_receipt'):
            self.assertEqual(carried[name], {6})
        for name in ('schemas.connections', 'schemas.objects', 'schemas.index', 'schemas.refresh',
                     'schemas.configure', 'database.configure_sensitive_columns'):
            self.assertEqual(carried[name], {5})
        for name in ('database.read', 'database.execute_write', 'database.apply_migration',
                     'database.direct_schema_change', 'database.sensitive_columns',
                     'database.edit_sensitive_column_rules'):
            self.assertEqual(carried[name], {9})
        self.assertEqual(carried['database.mysql_readonly_query'], {9, 10})
        self.assertEqual(carried['features.edit'], {2, 3})
        self.assertEqual(carried['resources.renew'], {2})
        for name in ('desktop.inspect', 'desktop.capture', 'desktop.request_control',
                     'desktop.input', 'desktop.release_control'):
            self.assertEqual(carried[name], {3})
        # Revision 45 adds the embedded local endpoint and its protected route bindings.
        self.assertEqual(carried['router.availability'], {2, 3, 45})
        self.assertEqual(carried['router.route'], {3, 45})
        self.assertEqual(carried['router.pin'], {3, 45})
        self.assertEqual(carried['router.connections'], {2, 3, 4, 45})
        self.assertEqual(carried['router.configure'], {2, 3, 4, 5, 45})
        self.assertEqual(carried['router.decision_models'], {4})
        self.assertEqual(carried['router.decide'], {4})
        # Knowledge projections expose independent challenges at revision 3 and the skills that name a
        # lesson at revision 8; full source labels are additive.
        self.assertEqual(carried['knowledge.subgraph'], {2, 3, 8})
        self.assertEqual(carried['knowledge.tag'], {2})
        self.assertEqual(carried['dreaming.revert'], {2, 24})
        self.assertEqual(carried['knowledge.delete_by_source'], {3})
        self.assertEqual(carried['jobs.run_now'], {2})
        self.assertEqual(carried['web.search'], {2})
        self.assertEqual(carried['web.fetch'], {2})
        self.assertEqual(carried['indexing.runs'], {2})
        self.assertEqual(carried['indexing.refresh_overlay'], {2})
        # Revision 19 adds the artifact, reference and live-version identities tag and delete expect.
        self.assertEqual(carried['artifacts.save'], {2, 3, 4, 19})
        self.assertEqual(carried['artifacts.read'], {4})
        self.assertEqual(carried['git.pull_request'], {2})
        self.assertEqual(carried['browser.sessions'], {3})
        # Shared envelopes and union alternatives count only for the operation that selects them:
        # runs.inspect shares the query envelope and reaches Subject (via blockers), never the
        # command aggregate or project scope of history.events.
        self.assertEqual(carried['history.events'], {2, 3})
        # runs.inspect carries only its own hold-condition revision 20 (DW-182).
        self.assertEqual(carried['runs.inspect'], {20})
        self.assertEqual(carried['history.operation_status'], set())

    def test_query_record_renames_at_its_declared_revision_without_widening_config_inputs(self):
        record = generate.TYPES['RouteCatalogModel']
        self.assertIn('"before": 3', generate.record_attrs(record))
        self.assertEqual(record['since']['context_tokens'], 2)
        self.assertEqual(record['since']['latest_family'], 3)
        self.assertNotIn('latest_family', generate.TYPES['RouteModel']['fields'])
        catalog = next(o for _, o in generate.operations() if o['operation'] == 'router.catalog')
        configure = next(o for _, o in generate.operations() if o['operation'] == 'router.configure')
        self.assertEqual(generate.introduced_in(catalog), {2, 3, 4, 45})
        self.assertEqual(generate.introduced_in(configure), {2, 3, 4, 5, 45})

    def test_approval_views_preserve_owner_records_and_new_operations_begin_at_three(self):
        view = generate.TYPES['ApprovalViewRecord']
        self.assertEqual(view['earlierName'], 'ProposalRecord')
        self.assertEqual(view['earlierBefore'], 3)
        self.assertIn('operation_preview', view['since'])
        self.assertEqual(view['since']['reviewed_source'], 3)
        self.assertNotIn('payload', generate.TYPES['ProposalRecord']['fields'])
        self.assertEqual(generate.TYPES['ApprovalContent']['variants']['SavedOperation']['input'], 'SavedCommandInput')
        self.assertIn('SavedCommandInput', generate.SUPPORT)
        byname = {o['operation']: o for _, o in generate.operations()}
        # The review queue shows lessons, which list the skills that name them at revision 8.
        self.assertEqual([r['revision'] for r in byname['approvals.review_queue']['schemaRevisions']], [3, 8])
        self.assertEqual([r['revision'] for r in byname['notifications.mark_read']['schemaRevisions']], [3])
        self.assertEqual(byname['approvals.review_queue']['resultValueType'], 'KnowledgeReviewPage')
        self.assertEqual([r['revision'] for r in byname['notifications.settings']['schemaRevisions']], [1])

    def test_nonprojectable_usage_results_refuse_legacy_instead_of_faking_values(self):
        usage = generate.gen_versioned('RouterUsageResult', generate.TYPES['RouterUsageResult'], generate.TYPES)
        self.assertIn('Current(UsageQueryResult)', usage)
        self.assertIn('current result cannot be represented at this revision', usage)
        self.assertNotIn('*self = Self::Legacy', usage)
        catalog = generate.TYPES['PriceCatalogResult']
        self.assertEqual(catalog['legacy'], 'Page<ModelPriceStatus>')
        self.assertEqual(catalog['earlierName'], 'Page')
        self.assertNotIn('budget', generate.TYPES['TaskPatch']['fields'])
        self.assertNotIn('budget', generate.TYPES['IssuePatch']['fields'])
        self.assertNotIn('budget', generate.TYPES['PlanDraft']['fields'])
        self.assertEqual(generate.DOMAIN_OPS['features.edit_plan']['since']['budget'], 3)
        self.assertEqual(generate.TYPES['PendingFeaturePlan']['since']['budget'], 3)
        self.assertEqual(generate.TYPES['PendingFeaturePlan']['since']['plan_digest'], 3)

    def test_a_legacy_result_keeps_only_its_revisions_members(self):
        # The revert receipt gained its counts at revision 2, so a revision-1 legacy reply drops them.
        rust = generate.gen_versioned('DreamRevertResult', generate.TYPES['DreamRevertResult'], generate.TYPES)
        self.assertIn('if let Self::Legacy(value) = self { value.retain_revision(revision); }', rust)
        self.assertNotIn('Self::Current(value) = self', rust)

    def test_every_versioned_result_with_a_gated_legacy_type_trims_its_legacy_value(self):
        # A legacy value whose type (or page item type) has revision-gated members must be trimmed
        # to the caller's revision, whichever versioned result carries it.
        def gated(name):
            name = name.strip()
            if name.startswith('Page<') and name.endswith('>'):
                name = name[len('Page<'):-1]
            spec = generate.TYPES.get(name)
            return bool(spec and spec.get('since'))

        checked = 0
        for name, spec in generate.TYPES.items():
            if spec.get('kind') != 'versioned' or not spec.get('legacy'):
                continue
            if not gated(spec['legacy']):
                continue
            rust = generate.gen_versioned(name, spec, generate.TYPES)
            self.assertIn(
                'if let Self::Legacy(value) = self { value.retain_revision(revision); }',
                rust,
                name,
            )
            checked += 1
        self.assertGreaterEqual(checked, 2, 'dreaming.revert and analysis.clusters at least')

    def test_skill_resources_project_each_item_to_its_artifact_below_revision_three(self):
        result = generate.DOMAIN_OPS['skills.resources']['result']
        self.assertEqual(result, 'SkillResourcePageResult')
        self.assertEqual(generate.REVISIONS['skills.resources'], [1, 3])
        rust = generate.gen_versioned(result, generate.TYPES[result], generate.TYPES)
        self.assertIn('Legacy(Page<ArtifactRef>)', rust)
        self.assertIn('Current(SkillResourcePage)', rust)
        self.assertIn('.map(|item| item.artifact.clone())', rust)
        # An empty page is the same JSON in both shapes, so it is admitted at revision 3.
        self.assertIn('Self::Legacy(value) if !value.items.0.is_empty() && revision >= 3', rust)
        self.assertEqual(set(generate.TYPES['SkillResource']['fields']), {'path', 'artifact', 'executable'})

    def test_an_operation_can_begin_at_revision_three_without_a_legacy_binding(self):
        operation = next(o for _, o in generate.operations() if o['operation'] == 'next_work.inspect_queue')
        self.assertEqual([r['revision'] for r in operation['schemaRevisions']], [3])
        self.assertEqual(generate.introduced_in(operation), {3})
        results = generate.gen_results(generate.operations())
        self.assertIn('#[schemars(extend("x-since" = 3))]\n    #[serde(rename = "next_work.inspect_queue")]', results)

    def test_card_metadata_does_not_replace_execution_kind_or_legacy_claims(self):
        self.assertEqual(generate.TYPES['WorkRecord']['fields']['claim'], '?ClaimRecord')
        self.assertNotIn('work_kind', generate.TYPES['ClaimRecord']['fields'])
        self.assertEqual(generate.TYPES['WorkRecord']['since']['task_type'], 3)
        self.assertNotIn('task_type', generate.TYPES['FeaturePatch']['fields'])
        feature = next(o for _, o in generate.operations() if o['operation'] == 'features.edit')
        self.assertEqual(generate.introduced_in(feature), {2, 3})

    def test_a_history_page_result_is_projected(self):
        # HistoryPage gates its own checkpoint, so every result carrying it is projected.
        results = generate.gen_results(generate.operations())
        for op in ['HistoryEvents', 'HistoryWorkLineage', 'HistoryGitLinks', 'HistoryEvidenceLinks', 'HistoryToolUsage']:
            self.assertIn(f'Self::{op} {{ value }} => value.retain_revision(revision),', results)

    def test_a_gated_member_of_an_operation_that_never_registers_its_revision_fails(self):
        # ProjectRecord is the result of projects.get, which registers only revision 1.
        record = generate.TYPES['ProjectRecord']
        record['fields']['labels'] = '?Label'
        record['since'] = {'labels': 2}
        generate.RC = generate.revisioned_types()
        with self.assertRaises(SystemExit) as failure:
            generate.operations()
        self.assertIn('introduced at schema revision 2', str(failure.exception))
        self.assertIn('projects.', str(failure.exception))

    def test_registering_the_revision_makes_the_member_reachable(self):
        self.assertTrue(generate.introduced_in(
            next(o for _, o in generate.operations() if o['operation'] == 'artifacts.list')))
        generate.REVISIONS['artifacts.list'] = [1]
        with self.assertRaises(SystemExit):
            generate.operations()

    def test_a_shared_envelope_counts_only_the_branch_its_selector_picks(self):
        doc = json.loads((generate.CONTRACTS / 'artifact-command-request.r2.schema.json').read_text())
        self.assertEqual(generate.doc_since(doc, '/command/kind', 'Save'), {2})
        # The revision-3 Save branch: tags (2) and the workspace scope alternative (3), whose
        # own oneOf belongs to the branch rather than making it a union.
        doc3 = json.loads((generate.CONTRACTS / 'artifact-command-request.r3.schema.json').read_text())
        self.assertEqual(generate.doc_since(doc3, '/command/kind', 'Save'), {2, 3})
        self.assertEqual(generate.doc_since(doc3, '/command/kind', 'Reference'), set())
        self.assertEqual(generate.doc_since(doc, '/command/kind', 'Reference'), set())
        self.assertEqual(generate.doc_since(doc), {2})

    def test_an_exactly_one_choice_lists_each_alternatives_full_required_set(self):
        # The revision-1 alternative is the recorded required list, so an earlier revision
        # document folds back to exactly that list; later members carry their x-since.
        op = generate.DOMAIN_OPS['history.tool_usage']
        attr = generate.choice(op['fields'], op['exactlyOne'], op['since'])
        self.assertIn('{"required": ["rootId", "page"]}', attr)
        self.assertIn('{"required": ["projectId", "page"], "x-since": 2}', attr)
        self.assertIn('{"required": ["workspace", "page"], "x-since": 2}', attr)
        record = generate.record_attrs(generate.TYPES['AttributedGitLink'])
        self.assertIn('"x-earlier" = {"name": "GitLink", "before": 2}', record)
        self.assertIn('rename = "Page"', generate.record_attrs(generate.TYPES['UsagePage']))

    def test_whole_union_introduction_is_nested_and_does_not_clear_the_variant(self):
        action = generate.TYPES['RouterConfigAction']
        action['variants']['CreateEmbeddingSpace'] = {'space_id': 'Id'}
        action['introducedVariants'] = {'CreateEmbeddingSpace': 3}
        generate.RC = generate.revisioned_types()
        self.assertIn('RouterConfigAction', generate.RC)
        self.assertIn(3, generate.type_since('RouterConfigAction'))
        records = generate.gen_records()
        self.assertIn('#[schemars(extend("x-since" = 3))]\n    CreateEmbeddingSpace', records)
        self.assertIn('Self::CreateEmbeddingSpace{..} if revision<3=>{return Err(', records)
        self.assertNotIn('Self::CreateEmbeddingSpace{..} =', records)
        router, operations = next((fam, [o for f, o in generate.operations() if f['family'] == 'router'])
                                  for fam in generate.REGISTER['families'] if fam['family'] == 'router')
        source = generate.gen_family(router, operations)
        self.assertIn('self.action.check_revision(revision)?;', source)
        nested = {'kind': 'record', 'fields': {'actions': '?Items<RouterConfigAction>'}}
        from variant_revision import extend, containing
        self.assertIn('self.actions.check_revision(revision)?;', extend('impl Revisioned for Nested {}', nested, containing(generate.TYPES)))

    def test_whole_union_introduction_refuses_bad_metadata(self):
        from variant_revision import containing
        for metadata in [{'Missing': 3}, {'Connection': 1}, {'Connection': True}]:
            with self.subTest(metadata=metadata):
                generate.TYPES['RouterConfigAction']['introducedVariants'] = metadata
                with self.assertRaises(ValueError):
                    containing(generate.TYPES)


class AuthorityAttributeRules(unittest.TestCase):
    """Every registered operation states its authority attributes; nothing is inherited by omission."""

    def setUp(self):
        self.saved = copy.deepcopy(generate.OPERATION_AUTHORITY)

    def tearDown(self):
        generate.OPERATION_AUTHORITY.clear()
        generate.OPERATION_AUTHORITY.update(self.saved)

    def refused(self, message):
        with self.assertRaises(SystemExit) as failure:
            generate.operations()
        self.assertIn(message, str(failure.exception))

    def test_every_registered_operation_has_attributes(self):
        generate.operations()
        self.assertIn('assignment_scope: AssignmentScope::Coordinator',
                      generate.gen_catalog(generate.operations()))

    def test_an_operation_without_an_assignment_scope_rule_fails(self):
        del generate.OPERATION_AUTHORITY['sessions.list']
        self.refused('operations without authority attributes: sessions.list')

    def test_an_omitted_attribute_fails(self):
        del generate.OPERATION_AUTHORITY['process.execute']['nativeExecution']
        self.refused('process.execute: authority attributes must be exactly')

    def test_an_unknown_scope_or_operation_fails(self):
        generate.OPERATION_AUTHORITY['sessions.list']['assignmentScope'] = 'anywhere'
        self.refused("sessions.list: unknown assignment scope 'anywhere'")
        generate.OPERATION_AUTHORITY['sessions.list']['assignmentScope'] = 'project'
        generate.OPERATION_AUTHORITY['sessions.renamed'] = dict(generate.OPERATION_AUTHORITY['sessions.list'])
        self.refused('authority attributes for unknown operations: sessions.renamed')

    def test_command_rules_on_a_query_fail(self):
        generate.OPERATION_AUTHORITY['sessions.list']['nativeExecution'] = True
        self.refused('sessions.list: native execution, approval and administration apply only to commands')


class StubGeneration(unittest.TestCase):
    """The repository-port test stub is read from the trait declarations."""

    def setUp(self):
        import stubs
        self.stubs = stubs

    def test_required_methods_are_stubbed_and_defaulted_ones_are_not(self):
        source = '''
pub trait Sample {
    /// Doc with a brace { and a semicolon; inside.
    fn one(&self, id: &Id, n: u16) -> Result<Vec<(String, u8)>, StorageError>;
    fn two(&mut self, f: &mut dyn FnMut() -> bool) -> Result<(), StorageError> { Ok(()) }
    fn three<T: Into<u8>>(&mut self, v: T) -> Result<u8, StorageError>;
}
'''
        methods = self.stubs.required_methods(source, 'Sample')
        self.assertEqual([m[0] for m in methods], ['one', 'three'])
        self.assertEqual([self.stubs.pattern_free(p) for p in methods[0][2]], ['&self', '_: &Id', '_: u16'])
        self.assertEqual(methods[1][1], '<T: Into<u8>>')

    def test_the_recorded_ports_generate_a_stub_for_every_repository_trait(self):
        text = self.stubs.generate(generate.CORE)
        for name in ('WorkRepository', 'ConventionIndexRead', 'SchemaRepository'):
            self.assertIn(f'impl {name} for Unmodelled', text)

    def refuses(self, source, *named):
        with self.assertRaises(ValueError) as caught:
            for _, _, params, _ in self.stubs.required_methods(source, 'Sample'):
                for p in params:
                    self.stubs.pattern_free(p, 'Sample::m')
        for text in named:
            self.assertIn(text, str(caught.exception))

    def test_a_generic_trait_is_refused(self):
        self.refuses('pub trait Sample<T> { fn m(&self) -> Result<(), StorageError>; }', 'Sample', 'generics')

    def test_an_async_method_is_refused(self):
        self.refuses('pub trait Sample { async fn m(&self) -> Result<(), StorageError>; }', 'Sample::m', 'async')

    def test_an_unsafe_method_is_refused(self):
        self.refuses('pub trait Sample { unsafe fn m(&self) -> Result<(), StorageError>; }', 'Sample::m', 'unsafe')

    def test_a_cfg_attribute_on_a_method_is_refused(self):
        self.refuses('pub trait Sample {\n    #[cfg(unix)]\n    fn m(&self) -> Result<(), StorageError>;\n}', 'Sample::m', 'cfg')

    def test_a_typed_receiver_is_refused(self):
        self.refuses('pub trait Sample { fn m(self: Box<Self>) -> Result<(), StorageError>; }', 'Sample::m', 'receiver')


if __name__ == '__main__':
    unittest.main()
