#!/usr/bin/env python3
"""Extract native receipt schema references from six recorded profile source commits."""

import argparse
from collections import defaultdict
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]
OUTPUT = ROOT / 'crates/devworks-core/src/services/artifacts/receipt_reply_schema_archive.tsv'
REGISTER = 'docs/architecture/contracts/family-coverage.json'
SOURCES = {
    '0418d15a7': '0418d15a7401fe254a4a7434325f12e79a3ec6a9',
    '142d9c66': '142d9c66bca46efd1c1f996f26adbe5abd2f9cea',
    '23751f08': '23751f08d9c7f2a1d8bb793ef9463b9faa4599bc',
    '5b2727f3': '5b2727f3e1cf05fe86d40cbbf3bf9447f155db45',
    'b7f5e1f7': 'b7f5e1f7b23ed1b1cc0d9439e7d2edb5d3ba7b2b',
    'bd13ba25': 'bd13ba258224601f25b6f8c8610f7c129d7bd9d7',
}


DUMP_SHA256 = {
    '0418d15a7': 'a6ae171305a4522559f89e44505c78174f7fec892f67974b761d112edf213abd',
    '142d9c66': 'b5beff85eaa3697fc83fb9404eeb6db2c5c2bf6dac5df2fbbbd4ca2405dd61d3',
    '23751f08': '3721748258a19e22f594bcb6d0e5dcf0c40348b662aada3ffb61b22f0b0c7e27',
    '5b2727f3': '0339baf015c90c3f595078951c04f8f358200af2d95b8596a322f3e0aa92144b',
    'b7f5e1f7': '41d6201c777e5ebaafaaf72c7e23004e638bdc9f265d9b5ec55eac4e45257ee1',
    'bd13ba25': '279d6476d62c1aa2a86f2c251079e096ae163faf4685258b8064bdc800d4ea24',
}

# Compile with each archived core's DTOs and registry. Cache the canonical aggregate
# schema per revision and verify that assembly against the archived publisher.
DUMP = r'''
use devworks_core::fingerprint::sha256_hex;
use devworks_core::jcs::canonicalize;
use devworks_core::protocol::{CONTRACT, results::DomainCommandReply};
use devworks_core::registry::{self, Mode, SchemaRevision, schema_at};
use devworks_core::services::artifacts::replies::{REPLY_SCHEMA_NAMESPACE, reply_schema};
use schemars::schema_for;
use std::collections::{BTreeMap, BTreeSet};

fn main() {
    let mut replies = BTreeMap::new();
    let mut checked = BTreeSet::new();
    let mut rows = BTreeSet::new();
    let envelope = schema_for!(DomainCommandReply);
    for op in registry::all() {
        if op.binding(Mode::Command).is_none() {
            continue;
        }
        for &wire in op.revisions {
            let SchemaRevision(revision) = wire;
            let reply = replies.entry(revision).or_insert_with(|| {
                canonicalize(&schema_at(envelope.clone(), wire).to_value()).unwrap()
            });
            let result = canonicalize(&op.result_schema(wire).to_value()).unwrap();
            let id = format!("{REPLY_SCHEMA_NAMESPACE}/{}", op.name);
            let canonical = format!(
                "{{\"$id\":{},\"contract\":{},\"reply\":{reply},\"result\":{result},\"revision\":{revision}}}",
                serde_json::to_string(&id).unwrap(),
                serde_json::to_string(CONTRACT).unwrap(),
            );
            let digest = sha256_hex(canonical.as_bytes());
            if checked.insert(revision) {
                assert_eq!(reply_schema(op, wire).unwrap().sha256.as_str(), digest);
            }
            rows.insert((op.name, revision, digest));
        }
    }
    for (operation, revision, sha256) in rows {
        println!("{operation}\t{revision}\t{sha256}");
    }
}
'''


def git(*args):
    return subprocess.run(['git', '-C', str(ROOT), *args], check=True, text=True, stdout=subprocess.PIPE).stdout


def archive_environment():
    env = dict(os.environ, CARGO_INCREMENTAL='0')
    configured = subprocess.check_output(['dev-host', 'env', '--format', 'sh'], cwd=ROOT, text=True)
    for line in configured.splitlines():
        if line.startswith('export '):
            key, value = shlex.split(line)[1].split('=', 1)
            if key in {'CARGO_TARGET_DIR', 'TMPDIR'}:
                env[key] = value
    return env


def extract(short, commit, directory, env):
    tree = directory / short
    git('worktree', 'add', '--quiet', '--detach', str(tree), commit)
    example = tree / 'crates/devworks-core/examples/dw485_reply_schema_refs.rs'
    try:
        example.parent.mkdir(parents=True, exist_ok=True)
        example.write_text(DUMP)
        return subprocess.check_output(
            ['cargo', 'run', '--locked', '-p', 'devworks-core', '--example', example.stem],
            cwd=tree, env=env, text=True,
        )
    finally:
        example.unlink(missing_ok=True)
        git('worktree', 'remove', str(tree))


def collect(short, commit, dump, rows):
    if sha256(dump.encode()).hexdigest() != DUMP_SHA256[short]:
        raise ValueError(f'{commit}: digest dump differs from the recorded native extraction')
    register = json.loads(git('show', f'{commit}:{REGISTER}'))
    expected = {
        (op['operation'], revision['revision'])
        for family in register['families'] for op in family['operations']
        if 'Command' in op['requestModes'] for revision in op['schemaRevisions']
    }
    seen = set()
    for line in dump.splitlines():
        operation, revision, digest = line.split('\t')
        key = (operation, int(revision))
        if key in seen or not re.fullmatch('[0-9a-f]{64}', digest):
            raise ValueError(f'{commit}: invalid or duplicate digest row {line!r}')
        seen.add(key)
        rows[(*key, digest)].add(commit)
    if seen != expected:
        raise ValueError(f'{commit}: command revision coverage differs from the recorded register')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--output', type=Path, default=OUTPUT)
    parser.add_argument('--dump-directory', type=Path,
                        help='Use already extracted short-commit TSV dumps for the pinned sources')
    args = parser.parse_args()
    rows = defaultdict(set)
    if args.dump_directory:
        for short, commit in SOURCES.items():
            collect(short, commit, (args.dump_directory / f'{short}.tsv').read_text(), rows)
    else:
        env = archive_environment()
        with tempfile.TemporaryDirectory(prefix='devworks-receipt-schema-', dir=env['TMPDIR']) as scratch:
            for short, commit in SOURCES.items():
                collect(short, commit, extract(short, commit, Path(scratch), env), rows)
    output = ['# operation\trevision\tsha256\tsource_commits']
    output.extend(f'{op}\t{revision}\t{digest}\t{",".join(sorted(commits))}'
                  for (op, revision, digest), commits in sorted(rows.items()))
    args.output.write_text('\n'.join(output) + '\n')
    print(f'{len(rows)} distinct schema references from {len(SOURCES)} pinned commits')


if __name__ == '__main__':
    main()
