"""Load canonical architecture data from domain-spec.json; edit that JSON, not generated Rust.
No runtime implementation or authoring mutations occur during import.
"""
import json
from pathlib import Path
_SPEC = json.loads(Path(__file__).with_name('domain-spec.json').read_text())
TYPES = _SPEC['types']
OPS = _SPEC['operations']
LEGACY_RESULTS = _SPEC['earlierInputResults']
FAMILY_RULES = _SPEC['familyRules']
# Canonical operation revisions. Earlier installer shapes are registered separately.
REVISIONS = _SPEC.get('schemaRevisions', {})
ALIASES = {name: {int(wire): shape for wire, shape in pairs.items()}
           for name, pairs in _SPEC.get('schemaAliases', {}).items()}

def all_revisions(name, revisions=REVISIONS):
    return sorted(set(revisions.get(name, [1])) | ALIASES.get(name, {}).keys())

def alias_entry(base, wire, shape):
    return f'{base}.compat{wire}to{shape}'

assert not set(OPS).intersection(LEGACY_RESULTS)
assert all(name == op['operation'] and op['mode'] in {'Query', 'Command', 'Hybrid'} for name, op in OPS.items())
assert all(op['mode'] != 'Hybrid' or {'queryFields', 'commandFields'} <= op.keys() for op in OPS.values())
assert all(r[0] == OPS.get(n, {}).get('introducedRevision', 1) and r == sorted(set(r)) for n, r in REVISIONS.items()) and set(REVISIONS) <= set(OPS) | set(LEGACY_RESULTS)

assert set(ALIASES) <= set(OPS) | set(LEGACY_RESULTS)
assert all(0 < wire < max(REVISIONS[name]) and wire not in REVISIONS[name]
           and (shape == wire or shape in REVISIONS[name])
           for name, aliases in ALIASES.items() for wire, shape in aliases.items())
