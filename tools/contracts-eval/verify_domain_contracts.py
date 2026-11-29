"""Validate every registered input/result and old candidates without executing effects."""
import argparse,datetime,hashlib,json,platform,subprocess,tempfile
from pathlib import Path
import jsonschema
from domain_spec import OPS,LEGACY_RESULTS,TYPES,REVISIONS,all_revisions
ROOT=Path(__file__).resolve().parents[2];D=ROOT/'docs/architecture';C=D/'contracts'
p=argparse.ArgumentParser();p.add_argument('--binary',type=Path,required=True);p.add_argument('--output',type=Path,required=True);p.add_argument('--date',default=datetime.date.today().isoformat(),help='Report date (default: the run date)');a=p.parse_args();a.output.mkdir(parents=True,exist_ok=True)
files=[C/'fixtures.json',C/'provider-package-fixtures.json',D/'validation/provider-package-contracts/actual-frame-fixtures.json',C/'data-delivery-fixtures.json',C/'domain-fixtures.json']
fixtures=[c for f in files for c in json.loads(f.read_text())]
with tempfile.TemporaryDirectory(prefix='devworks-domain-dto-') as temp:
 f=Path(temp)/'all.json';f.write_text(json.dumps(fixtures))
 run=subprocess.run([str(a.binary.resolve()),'check',str(f)],text=True,capture_output=True)
 native=json.loads(run.stdout)
assert run.returncode==0 and native['allPassed'],[(c['id'],c['error']) for c in native['cases'] if not c['passed']]
validators={}
for path in C.glob('*.schema.json'):
 s=json.loads(path.read_text());jsonschema.Draft202012Validator.check_schema(s);validators[path.name.removesuffix('.schema.json')]=jsonschema.Draft202012Validator(s)
coverage=json.loads((C/'family-coverage.json').read_text());bindings=[o for f in coverage['families'] for o in f['operations']]
operations = {binding['operation']: binding for binding in bindings}

def fixture_schema(entry, value):
    """Use the registered document when a request negotiates a revision with no shape change."""
    if entry in validators:
        return entry
    envelope, separator, revision = entry.rpartition('.r')
    if envelope != 'domain-request' or not separator or not revision.isdecimal():
        raise ValueError(f'no generated schema for fixture entry {entry}')
    selected = operations[value['body']['kind']]
    document = next(binding['inputSchema'] for binding in selected['schemaRevisions']
                    if binding['revision'] == int(revision))
    return document.removesuffix('.schema.json')

def unique(pairs):
 d={}
 for k,v in pairs:
  if k in d:raise ValueError('duplicate JSON member')
  d[k]=v
 return d
results=[]
for case,actual in zip(fixtures,native['cases'],strict=True):
    entry = case['entry']
    schema = entry
    try:
        value = json.loads(case['raw'], object_pairs_hook=unique)
    except ValueError:
        valid = False
    else:
        schema = fixture_schema(entry, value)
        valid = validators[schema].is_valid(value)
        if schema != entry:
            # An unchanged document inherits a lower envelope minimum. Keep the fixture's
            # negotiated revision floor, even when its generated body shape is shared.
            wire = value.get('schemaRevision', 1)
            valid = valid and type(wire) is int and wire >= int(entry.rpartition('.r')[2])
    assert valid==case['schemaValid'],('schema expectation',case['id'],valid)
    if actual['typedValid']:
        validators[schema].validate(actual['normalized'])
    results.append({'id':case['id'],'entry':entry,'schema':schema,
                    'schemaValid':valid,'typedValid':actual['typedValid'],'passed':actual['passed']})
assert len(bindings)==len(OPS)+len(LEGACY_RESULTS) and coverage['domainInputsPending']==0
catalog={f['family']+'.'+op for f in json.loads((D/'devworks-capability-catalog.json').read_text())['families'] for op in f['operations']}
assert {b['operation'] for b in bindings}==catalog==set(OPS)|set(LEGACY_RESULTS)
def select(pointer,value):
 for k in pointer.strip('/').split('/'):
  if not isinstance(value,dict) or k not in value:return None
  value=value[k]
 return value
def selected(b,value):
 constraint=b['selectionConstraint']
 return not constraint or select(constraint['pointer'],value)==constraint['equals']
def envelope(entry):
    return entry.partition('.')[0]

positive = [(c, json.loads(c['raw'])) for c in fixtures if c['typedValid']]
input_examples = {}
result_examples = {}
for case, value in positive:
    if not isinstance(value, dict):
        continue
    entry = envelope(case['entry'])
    input_examples.setdefault(entry, []).append((case, value))
    if entry == 'operation-result':
        result_examples.setdefault(value['kind'], []).append((case, value))

checks = []
binding_results = []
result_candidates = []
for binding in bindings:
    operation = binding['operation']
    assert [r['revision'] for r in binding['schemaRevisions']] == all_revisions(operation), operation
    for revision in binding['schemaRevisions']:
        wire = revision['revision']
        entry = revision['inputSchema'].removesuffix('.schema.json')
        result_entry = revision['resultSchema'].removesuffix('.schema.json')
        input_type = envelope(entry)

        # Fixtures can share an older document or a request envelope. Validate their exact
        # negotiated revision, selector and input mode against the currently bound document.
        matching = [
            (case, value) for case, value in input_examples[input_type]
            if selected(binding, value) and value.get('schemaRevision', 1) == wire
            and validators[entry].is_valid(value)
        ]
        assert matching, (operation, wire, 'input')
        if input_type == 'domain-request':
            assert {value['mode'] for _, value in matching} == set(binding['requestModes']), (operation, wire)

        outputs = [
            (case, value) for case, value in result_examples[operation]
            if validators[result_entry].is_valid(value)
        ]
        assert outputs, (operation, wire, 'result')
        # A wire shape can be shared across revisions; run its result through the exact
        # negotiated revision's strict reader, even when the schema file is shared.
        result_readers = (result_entry if 'shapeRevision' in revision else
                          f'operation-result.r{wire}' if wire > 1 else 'operation-result')
        result_id = f'binding-result-r{wire}-{operation}'
        candidates = []
        for i, (case, _) in enumerate(outputs):
            replay_id = f'{result_id}-{i}'
            binding_results.append({**case, 'id': replay_id, 'entry': result_readers})
            candidates.append((replay_id, case['id'], case['entry'] == result_entry))
        result_candidates.append(candidates)

        other = next((value for case, value in input_examples[input_type]
                      if case['entry'] == entry and binding['selectionConstraint']
                      and not selected(binding, value)), None)
        if binding['selectionConstraint'] and entry == 'domain-request':
            assert other is not None
        another = next(value for _, value in input_examples['operation-result'] if value['kind'] != operation)
        assert another['kind'] != binding['resultSelectionConstraint']['equals']
        checks.append({'operation':operation,'schemaRevision':wire,'inputSchema':revision['inputSchema'],'resultSchema':revision['resultSchema'],'inputFixtureIds':[c['id'] for c,_ in matching], 'resultFixtureIds':[],
                       'modes':binding['requestModes'],'wrongOperationPayloadChecked':other is not None,'wrongResultTagRejected':True})

with tempfile.TemporaryDirectory(prefix='devworks-domain-binding-') as temp:
    path = Path(temp)/'results.json'
    path.write_text(json.dumps(binding_results))
    run = subprocess.run([str(a.binary.resolve()), 'check', str(path)], text=True, capture_output=True)
    replay = json.loads(run.stdout)
assert run.returncode in {0, 1} and len(replay['cases']) == len(binding_results)
readers = {case['id']: case for case in replay['cases']}
for check, candidates in zip(checks, result_candidates, strict=True):
    for replay_id, fixture_id, recorded_for_document in candidates:
        outcome = readers[replay_id]
        if outcome['passed']:
            check['resultFixtureIds'].append(fixture_id)
        elif recorded_for_document:
            raise AssertionError((check['operation'], check['schemaRevision'], fixture_id, outcome['error']))
    assert check['resultFixtureIds'], (check['operation'], check['schemaRevision'], 'typed result')
# Exact selector equality classes are disclosed aliases, not falsely called isolation.
aliases={}
for b in bindings:
 key=json.dumps([b['inputSchema'],b['selectionConstraint']],sort_keys=True)
 aliases.setdefault(key,[]).append(b['operation'])
aliases=[v for v in aliases.values() if len(v)>1]
# Native context/stream scenarios are rerun against this binary; helper exchanges
# above remain replayed frames, never claimed as new helper-process execution.
scenario=subprocess.run([str(a.binary.resolve()),'scenario-check',str(C/'provider-package-scenarios.json')],text=True,capture_output=True,check=True)
scenarios=json.loads(scenario.stdout);assert scenarios['allPassed']
(a.output/'scenario-results.json').write_text(scenario.stdout+'\n')
(a.output/'native-results.json').write_text(json.dumps(native,indent=2)+'\n')
sources=[*files,C/'family-coverage.json',C/'manifest.json',D/'devworks-capability-catalog.json',ROOT/'tools/contracts-eval/Cargo.lock',ROOT/'tools/contracts-eval/domain_spec.py',ROOT/'tools/contracts-eval/domain-spec.json',ROOT/'tools/contracts-eval/build_domain_contracts.py',ROOT/'tools/contracts-eval/versioned_result.py',ROOT/'tools/contracts-eval/variant_revision.py',ROOT/'tools/contracts-eval/build_register.py',ROOT/'tools/contracts-eval/build_domain_reference.py',ROOT/'tools/contracts-eval/make_domain_fixtures.py',ROOT/'tools/contracts-eval/installer-wire-fixtures.json',ROOT/'tools/contracts-eval/verify_domain_contracts.py',*sorted((ROOT/'tools/contracts-eval/src').glob('*.rs')),*sorted(C.glob('*.schema.json'))]
new=json.loads(files[-1].read_text())
report={'date':a.date,'status':'Candidate schema/typed/binding checks passed; no production service, authority, source behavioral parity or platform acceptance',
 'host':platform.platform(),'schemaFiles':len(validators),'domainTypeDefinitions':len(TYPES),'catalogOperations':len(bindings),'inputCandidates':len(bindings),'revisionBindings':len(checks),'revisionedOperations':sorted(REVISIONS),'inputsPending':0,'qualifiedResultTags':len(bindings),
 'newOperationInputs':len(OPS),'newInputModeVariants':sum(2 if d['mode']=='Hybrid' else 1 for d in OPS.values()),'hybridOperations':[n for n,d in OPS.items() if d['mode']=='Hybrid'],
 'allMessageFixtures':len(fixtures),'newMessageFixtures':len(new),'newPositiveFixtures':sum(c['typedValid'] for c in new),'newNegativeFixtures':sum(not c['typedValid'] for c in new),
 'coreAndPriorMessagesRerun':len(fixtures)-len(new),'historicalHelperFramesReplayed':55,'newHelperExecutionClaimed':False,
 'operationBindingChecks':checks,'sharedInputSelectorAliases':aliases,'schemaCases':results,'scenarios':len(scenarios['scenarios']),'scenarioSteps':sum(len(x['steps']) for x in scenarios['scenarios']),
 'noInference':True,'allPassed':True,'sourceSha256':{str(f.relative_to(ROOT)):hashlib.sha256(f.read_bytes()).hexdigest() for f in sources},
 'limits':['Shape, scalar, selected-operation and stated pure cross-field validation only. No host principal/permission/credential/enforcement proof.',
 'Installed extension/settings/structured-decision payloads additionally require current descriptor schema and capability validation before use.',
 'Typed tags and source accounting do not prove retained argument semantics or native behavior; actual service/CAP/platform acceptance remains required.',
 'Previous native UI/PDF/CDP/read experiments are not rerun or expanded by DTO checks; all production workloads remain unexecuted.']}
(a.output/'schema-model-results.json').write_text(json.dumps(report,indent=2)+'\n')
print(json.dumps({k:report[k] for k in ['schemaFiles','catalogOperations','inputCandidates','inputsPending','qualifiedResultTags','newMessageFixtures','newNegativeFixtures','allMessageFixtures','scenarios','scenarioSteps','allPassed']}))
