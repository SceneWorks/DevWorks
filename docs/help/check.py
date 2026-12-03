#!/usr/bin/env python3
"""Check Help coverage against owning sources; --refresh-settings updates the catalog reference.

Offline and inference-free. It checks real screen/section links, registered operation spelling,
all catalog setting keys/defaults/scopes/adoption, bounded text, and local cross-topic links.
It does not certify a runtime merely because a schema or document exists.
"""
from pathlib import Path
import argparse
import json
import re
import sys

ROOT = Path(__file__).resolve().parents[2]
HELP = ROOT / 'docs/help'


def macro_arguments(source, start):
    depth = 1
    angle = 0
    quoted = False
    escaped = False
    args = []
    part = []
    previous = ''
    for char in source[start:]:
        if quoted:
            part.append(char)
            if escaped:
                escaped = False
            elif char == '\\':
                escaped = True
            elif char == '"':
                quoted = False
            continue
        if char == '"':
            quoted = True
        if char == '<' and previous == ':':
            angle += 1  # turbofish generics, e.g. Map::<String, Value>::new()
        elif char == '>' and angle and previous not in '-=':
            angle -= 1
        if char in '([{':
            depth += 1
        elif char in ')]}':
            depth -= 1
            if depth == 0:
                args.append(''.join(part).strip())
                return args
        if char == ',' and depth == 1 and not angle:
            args.append(''.join(part).strip())
            part = []
        else:
            part.append(char)
        previous = char
    raise ValueError('unclosed setting macro')


def rust_string(literal):
    """A Rust string literal's value: a backslash before a line break continues the string,
    skipping the break and the next line's leading whitespace (which JSON does not allow)."""
    return json.loads(re.sub(r'(?<!\\)((?:\\\\)*)\\\n\s*', r'\1', literal))


def setting_rows():
    source = (ROOT / 'crates/devworks-core/src/settings/catalog.rs').read_text()
    constants = dict(re.findall(r'pub const (\w+): &str = "([^"]+)";', source))
    rows = []
    for found in re.finditer(r'setting!\(', source):
        args = macro_arguments(source, found.end())
        if args[0].startswith('$'):
            continue
        if len(args) not in (8, 9):
            raise ValueError(f'unknown setting macro shape: {args[0]}')
        key = rust_string(args[0]) if args[0].startswith('"') else constants[args[0]]
        label, description = rust_string(args[1]), rust_string(args[2])
        scope = {
            'WORKSPACE': 'Workspace only',
            'PROJECT': 'Project only',
            'INHERITED': 'Workspace → Project',
            'DELIVERY': 'Workspace → Project → Repository',
        }[args[4]]
        default = re.sub(r'\s+', ' ', args[6])
        rows.append((key, label, description, args[3], scope, default, args[7], args[8] if len(args) == 9 else 'Configurable'))
    mapping = dict(re.findall(r'Self::(\w+) => "(roles\.[^"]+)"', source))
    for variant, default in re.findall(r'role\(AgentRole::(\w+), \|\| \{\s*json!\(\s*("(?:[^"\\]|\\[\s\S])*")\s*\)\s*\}\)', source):
        rows.append((mapping[variant], variant, 'Editable role instructions; policies and selected tools still apply.', 'Instructions', 'Workspace → Project', json.dumps(rust_string(default), ensure_ascii=False), 'NextSafeStep', 'Configurable'))
    if not rows or len({row[0] for row in rows}) != len(rows):
        raise ValueError('missing or duplicate catalog settings')
    return rows


def settings_pages():
    """The pages of Settings: each one's title, its Help topic and the settings on it."""
    source = (ROOT / 'crates/devworks-desktop/src/settings_screen/pages.rs').read_text()

    def arms(function):
        body = source.split('pub fn ' + function, 1)[1].split('\n    }\n', 1)[0]
        return re.findall(r'Self::(\w+) => "([^"]*)"', body)

    sections = source.split('pub fn sections', 1)[1].split('pub fn of_setting', 1)[0]
    parts = re.split(r'\n            Self::(\w+) => \{', sections)[1:]
    keys = {name: re.findall(r'S\("([^"]+)"\)', body) for name, body in zip(parts[::2], parts[1::2])}
    keys['Roles'] += re.findall(r'"(roles\.[^"]+)"', source.split('ROLE_KEYS', 1)[1].split('];', 1)[0])
    topics = dict(arms('help_id'))
    return {name: (title, topics.get(name), keys.get(name, [])) for name, title in arms('title')}


def setting_names():
    """Where a person finds each setting: its page and the name of its row."""
    source = (ROOT / 'crates/devworks-desktop/src/settings_screen/text.rs').read_text()
    labels = dict(re.findall(r'(?:words|number)\(\s*"([^"]+)",\s*"([^"]+)"', source))
    labels.update(re.findall(r'key: "([^"]+)",\s*label: "([^"]+)"', source))
    # The roles panel draws these rows, with names of its own.
    catalog = (ROOT / 'crates/devworks-core/src/settings/catalog.rs').read_text()
    panel = (ROOT / 'crates/devworks-desktop/src/instructions_ops.rs').read_text()
    roles = dict(re.findall(r'AgentRole::(\w+) => "([^"]+)"', panel.split('pub fn role_title', 1)[1]))
    labels.update({key: roles[role] for role, key in re.findall(r'Self::(\w+) => "(roles\.[^"]+)"', catalog)})
    return {key: (title, labels[key]) for title, _, keys in settings_pages().values() for key in keys}


def settings_reference():
    lines = ['# Complete settings reference', '',
             'This local reference is maintained against the app’s actual settings catalog. Workspace-only keys cannot be overridden by a project. Project-only keys use a separate value for each project. Inherited keys resolve Workspace → Project; clearing a project override restores inheritance. Delivery keys also resolve through a repository of the project (Workspace → Project → Repository), and a repository’s value applies to delivery in that repository only; the mandatory review is a harness protection that no scope, a repository included, can change. Defaults are defaults, not evidence that a runtime is installed.', '',
             'Adoption: Immediate applies on save; NextSafeStep waits for the next safe context boundary; NextAdmission affects later admitted work; NewClonesOnly affects new repository clones. HarnessEnforced values are visible policies, not editable relaxations. Agent proposals and current authority still apply.', '',
             'Use [Settings](help:settings) for safe edits and [Recovery](help:recovery) for conflicts or uncertain saves. Values rendered as Rust expressions retain their exact catalog default; byte limits use bytes.', '']
    names = setting_names()
    project_locations = {
        'routing.antigravityDelegation': '- Open the project in Projects and choose **Allow Antigravity task delegation**.',
        'routing.claudeCodeDelegation': '- Requires a qualified Claude Code runtime.',
    }
    for key, label, description, category, scope, default, adoption, policy in setting_rows():
        if scope == 'Project only':
            location = project_locations[key]
        else:
            page, row = names[key]
            location = f'- In Settings: {page} → {row}'
        lines += [f'## {key}', '', label + '.', '',
                  location, f'- Default: `{default}`', f'- Scope: {scope}', f'- Adoption: {adoption}',
                  f'- Policy: {policy}', f'- Section: {category}', '', description, '']
    return '\n'.join(lines)



def example_source():
    lines = [
        '# Complete native echo example source', '',
        'This is the full source of the tested local development example. It is bundled with the app so the source remains readable offline. Building requires a matching DevWorks source checkout, Rust toolchain, and the path dependencies below; Cargo may need cached dependencies or a network during setup. It does not install itself or bypass human package approval.', '',
        'See [Build and test](help:sdk-start) for commands and [Process protocol](help:sdk-protocol) for framing and lifecycle. Create the files at the shown paths under `docs/help/examples/echo` in a matching source checkout.', ''
    ]
    for relative, language in [
        ('Cargo.toml', 'toml'),
        ('src/main.rs', 'rust'),
        ('src/bin/build_bundle.rs', 'rust'),
        ('contributions.json', 'json'),
        ('event-commit.json', 'json'),
    ]:
        lines.extend(['## ' + relative, '', '```' + language,
                      (HELP / 'examples/echo' / relative).read_text().rstrip(), '```', ''])
    lines.extend([
        'The contribution and event JSON files are typed contract examples, not a complete installable package. Their illustrative digests, tokens, IDs, endpoint and resource declarations must come from the actual host/package publication when used. The echo bundle builder above creates its own real file and schema digests.', ''
    ])
    return '\n'.join(lines)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--refresh-settings', action='store_true')
    parser.add_argument('--refresh-example', action='store_true')
    args = parser.parse_args()
    reference = HELP / 'topics/settings-reference.md'
    expected = settings_reference()
    if args.refresh_settings:
        reference.write_text(expected)
    example = HELP / 'topics/sdk-echo-source.md'
    expected_example = example_source()
    if args.refresh_example:
        example.write_text(expected_example)
    errors = []
    if not example.exists() or example.read_text() != expected_example:
        errors.append('bundled example source drift: run python3 docs/help/check.py --refresh-example')
    if not reference.exists() or reference.read_text() != expected:
        errors.append('settings reference drift: run python3 docs/help/check.py --refresh-settings')
    catalog = json.loads((HELP / 'catalog.json').read_text())
    ids = [topic['id'] for topic in catalog]
    if len(ids) != len(set(ids)):
        errors.append('duplicate topic ID')
    for topic in catalog:
        if not re.fullmatch(r'[A-Za-z0-9_-]{1,128}', topic['id']):
            errors.append('invalid topic ID: ' + topic['id'])
        path = HELP / topic['file']
        if not path.is_relative_to(HELP / 'topics') or not path.is_file():
            errors.append('missing/unsafe topic path: ' + str(path))
            continue
        text = path.read_text()
        if len(text) > 65536 or len(text.encode()) > 262144 or not text.startswith('# ' + topic['title'] + '\n'):
            errors.append('topic title or bound mismatch: ' + topic['id'])
        for target in re.findall(r'\]\(help:([^)]+)\)', text):
            if target not in ids:
                errors.append(topic['id'] + ': broken local topic link: ' + target)
        if re.search(r'\bDW-\d+\b', text):
            errors.append(topic['id'] + ': product text exposes a tracker item instead of a capability limitation')
    routes = (ROOT / 'crates/devworks-desktop/src/route.rs').read_text()
    screens = re.findall(r'\bid: "([^"]+)"[\s\S]*?\bhelp_topic: "([^"]+)"', routes.split('pub static SCREENS:', 1)[1].split('/// The navigation order', 1)[0])
    for screen, topic_id in screens:
        matches = [topic for topic in catalog if screen in topic['screenIds']]
        if len(matches) != 1 or matches[0]['id'] != topic_id:
            errors.append('screen Help mapping missing/drifted: ' + screen)
    settings = (ROOT / 'crates/devworks-core/src/settings/catalog.rs').read_text().split('pub fn help_id', 1)[1].split('\n}', 1)[0]
    section_ids = re.findall(r'=> "(settings-[^"]+)"', settings)
    for section in section_ids:
        matches = [topic for topic in catalog if section in topic['settingsSections']]
        if len(matches) != 1:
            errors.append('Settings Help mapping missing/duplicated: ' + section)
    for title, topic_id, _ in settings_pages().values():
        # The page's Help button finds its topic by this section.
        matches = [topic for topic in catalog if topic_id in topic['settingsSections']]
        if len(matches) != 1 or matches[0]['id'] != topic_id or f'The **{title}** page' not in (HELP / matches[0]['file']).read_text():
            errors.append(f'Settings page without a Help topic about it: {title}')
    registry = (ROOT / 'crates/devworks-core/src/registry/catalog.rs').read_text()
    operations = set(re.findall(r'name: "([a-z_]+\.[a-z_]+)"', registry))
    for topic in catalog:
        for operation in topic['relatedCapabilityIds']:
            if operation not in operations:
                errors.append(topic['id'] + ': unknown operation spelling: ' + operation)
    coverage = json.loads((HELP / 'coverage.json').read_text())
    for owner in coverage['workflowOwners'] + coverage['extensionOwners']:
        if not (ROOT / owner['path']).exists():
            errors.append('missing documented source owner: ' + owner['path'])
        for topic_id in owner['topics']:
            if topic_id not in ids:
                errors.append('missing source-coverage topic: ' + topic_id)
    services = (ROOT / 'crates/devworks-core/src/services/mod.rs').read_text()
    owners = {
        'evals':'evaluations', 'approvals':'approvals', 'queue':'workflow', 'settings':'settings',
        'git':'git-delivery', 'releases':'git-delivery', 'artifacts':'artifacts', 'sessions':'chat', 'history':'overview',
        'resources':'resources', 'runs':'work-controls', 'router':'routing-context', 'jobs':'jobs',
        'connections':'settings-connections', 'knowledge':'knowledge', 'diagnostics':'diagnostics',
        'browser':'browser', 'packages':'addons', 'web':'integrations', 'projects':'projects',
        'repositories':'repositories', 'indexing':'indexing', 'work':'workflow',
        'notifications':'approvals', 'help':'help', 'usage':'usage',
        'prices':'usage', 'graph':'code-exploration', 'repository_analysis':'code-exploration',
        'repository_documentation':'code-exploration',
        'instructions':'settings-Instructions',
        'watchers':'watchers', 'agents':'agents', 'conventions':'conventions',
        'schemas':'databases', 'database':'databases', 'embedding_spaces':'routing-context', 'mcp':'mcp-servers', 'inbound_mcp':'mcp-servers',
        'process_tools':'process-tools', 'containers':'containers', 'desktop':'desktop-control',
        'document_library':'documents-retrieval', 'dreaming':'dreaming',
        'systemone':'settings-embeddings', 'work_imports':'work-imports',
        'maintenance':'settings-Storage', 'workspace_archives':'storage-lifecycle', 'updates':'app-updates',
        'github':'settings-GitHub', 'reviews':'features'
    }
    for owner in re.findall(r'pub fn with_(\w+)\(', services):
        if owner not in owners or owners[owner] not in ids:
            errors.append('new native service needs authored workflow Help coverage: ' + owner)
    if errors:
        print('\n'.join(errors), file=sys.stderr)
        return 1
    print(f'{len(catalog)} topics; {len(screens)} screens; {len(settings_pages())} Settings pages; {len(setting_rows())} settings; local links and operation spellings checked')
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
