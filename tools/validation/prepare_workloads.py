#!/usr/bin/env python3
"""Prepare and verify offline DevWorks workload inputs (DW-487)."""
import argparse
from collections import Counter
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import stat
import struct
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
SPEC = "docs/architecture/validation-workloads.json"
GENERATOR = "tools/validation/prepare_workloads.py"
SPEC_SHA256 = "62c76bba3f262331403a5a38fa3d1aa1c7dc649737e36369ca4736780cfc3dcf"
ARCHITECTURE = "docs/architecture/devworks-architecture.md"
NATIVE_SEED = "crates/devworks-adapters/examples/validation_workload_profiles.rs"
NATIVE_RETRIEVAL = "crates/devworks-adapters/examples/validation_workload_profiles/retrieval.rs"
NATIVE_TRANSCRIPT = "crates/devworks-adapters/examples/validation_workload_profiles/transcript.rs"
NATIVE_STORAGE = "crates/devworks-adapters/src/storage/sqlite"
TEST_SUPPORT = "crates/devworks-test-support/src"
ENGINE_TESTS = "crates/devworks-engine/tests"
FIXTURES = "crates/devworks-desktop/tests/fixtures"
DOTNET_SDK = "crates/devworks-dotnet-pack/global.json"
DOCUMENTS = {
    "pdf": f"{FIXTURES}/pdf/mixed.pdf",
    "docx": f"{FIXTURES}/docx/mixed-vision.docx",
    "png": f"{FIXTURES}/pdf/pdfium-7881-scan.png",
}
SEED = 487
FIXTURE_TIME_MS = 1_700_000_000_000
FORMAT = 1
MANIFEST = "manifest.json"
MANIFEST_DIGEST = "manifest.sha256"
NATIVE_CASES = {
    "W02": (
        dict(projects=2, featuresOrIssues=20, tasks=100, historyEvents=1000),
        dict(projects=50, featuresOrIssues=500, tasks=10_000, historyEvents=1_000_000),
    ),
    "W08": (
        dict(events=100, pendingDeliveries=400, consumers=4,
             orderedPartitionsPerConsumer=32, independentDeliveries=200, readyAtMs=FIXTURE_TIME_MS),
        dict(events=100_000, pendingDeliveries=400_000, consumers=4,
             orderedPartitionsPerConsumer=32, independentDeliveries=200_000, readyAtMs=FIXTURE_TIME_MS),
    ),
}

# OS builds are evidence from the machines used, independent of asset selection.
PLATFORM_ROWS = [
    ("macOS", "26.2 minimum", ("aarch64-apple-darwin", "x86_64-apple-darwin"),
     ("native",), "Exact 26.2 desktop validation waived by owner"),
    ("macOS", "supported newer release", ("aarch64-apple-darwin", "x86_64-apple-darwin"),
     ("native",), "Available macOS 27 hosts (current Mac, M1 Mac mini, M6 Mac mini)"),
    ("Windows", "10 22H2 build 19045", ("x86_64-pc-windows-msvc",), ("native",),
     "Exact Windows 10 desktop validation waived by owner"),
    ("Windows", "11 in-support feature release", ("x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"),
     ("native",), "Available Windows 11 PC; record its observed CPU and OS build"),
    ("Ubuntu", "24.04 LTS", ("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"),
     ("GNOME Wayland", "GNOME X11"), "Linux desktop validation waived by owner"),
    ("Ubuntu", "26.04 LTS", ("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"),
     ("GNOME Wayland", "GNOME X11"), "Linux desktop validation waived by owner"),
    ("Debian", "13", ("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"),
     ("KDE Plasma Wayland", "KDE Plasma X11"), "Linux desktop validation waived by owner"),
]
CAPABILITIES = (
    "PDF worker", "Rust semantic pack", "TypeScript semantic pack", ".NET semantic pack",
    "Swift semantic pack", "managed browser", "desktop accessibility", "desktop capture",
    "desktop input", "Docker", "Podman", "Apple container",
)


def canonical(value):
    return (json.dumps(value, indent=2, sort_keys=True, ensure_ascii=True) + "\n").encode()


def put(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(canonical(value))


def ndjson(path, values):
    with path.open("wb") as out:
        count = 0
        for value in values:
            out.write((json.dumps(value, sort_keys=True, separators=(",", ":")) + "\n").encode())
            count += 1
    return count


def fingerprint(path):
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode):
        raise ValueError(f"input must be a regular file: {path}")
    digest = hashlib.sha256()
    size = 0
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
            size += len(chunk)
    if size != info.st_size:
        raise ValueError(f"input size changed while reading: {path}")
    return {"bytes": size, "sha256": digest.hexdigest()}


def inventory(root, exclude=()):
    result = {}
    for parent, dirs, files in os.walk(root):
        for name in dirs:
            if (Path(parent) / name).is_symlink():
                raise ValueError(f"unexpected directory link: {Path(parent) / name}")
        for name in files:
            path = Path(parent) / name
            relative = path.relative_to(root).as_posix()
            if relative not in exclude:
                result[relative] = fingerprint(path)
    return result


def source_path(relative):
    path = PurePosixPath(relative)
    if (not path.parts or path.is_absolute() or path.as_posix() != relative
            or ".." in path.parts or "\\" in relative or ":" in relative):
        raise ValueError(f"invalid repository source path: {relative}")
    candidate = (ROOT / Path(*path.parts)).resolve()
    if not candidate.is_relative_to(ROOT.resolve()):
        raise ValueError(f"repository source escapes checkout: {relative}")
    return candidate


def sourced(paths):
    return {path: fingerprint(source_path(path)) for path in sorted(set(paths))}


def verify_sources(label, recorded, expected):
    if not isinstance(recorded, dict):
        raise ValueError(f"missing repository provenance for {label}")
    for relative in recorded:
        source_path(relative)
    required = set(expected)
    if recorded.keys() != required:
        missing = sorted(required - recorded.keys())
        unexpected = sorted(recorded.keys() - required)
        raise ValueError(f"incorrect repository provenance for {label}. Missing {missing}. Unexpected {unexpected}.")
    changed = [path for path, current in sourced(required).items() if recorded[path] != current]
    if changed:
        raise ValueError(f"repository inputs changed: {', '.join(changed[:8])}")


def result(expected, prepared, observed, missing, **details):
    for key, count in observed.items():
        if prepared.get(key) != count:
            raise ValueError(f"{key} expected {prepared.get(key)}, observed {count}")
    return dict(expectedCounts=expected, preparedCounts=prepared, observedCounts=observed,
                missing=missing, **details)


def clean_install(case, full, native):
    (case / "empty-workspace").mkdir()
    expected = dict(workspaceEntries=0, optionalEndpoints=0)
    put(case / "profile.json", {"workspace": "empty-workspace", "optionalEndpoints": []})
    return result(expected, expected, dict(workspaceEntries=len(list((case / "empty-workspace").iterdir())),
                                          optionalEndpoints=0),
                  ["Create a clean profile with the signed installed app and confirm optional tools and endpoints are absent."])


def prepare_native(case, full, native, expected):
    reply = subprocess.run([str(native), case.name, "full" if full else "preflight",
                            str(case / "profile")], check=True, stdout=subprocess.PIPE)
    observed = json.loads(reply.stdout)
    if observed != expected or not (case / "profile/workspace.sqlite").is_file():
        raise ValueError(f"{case.name} native seed did not produce all expected rows: {observed}")
    return observed


def native_sources():
    return [NATIVE_SEED, NATIVE_TRANSCRIPT, NATIVE_RETRIEVAL, f"{TEST_SUPPORT}/clock.rs", f"{TEST_SUPPORT}/seed.rs",
            f"{NATIVE_STORAGE}/mod.rs", f"{NATIVE_STORAGE}/repos.rs",
            f"{NATIVE_STORAGE}/migrations.rs", f"{NATIVE_STORAGE}/seed.rs",
            f"{NATIVE_STORAGE}/repos/queue.rs", "Cargo.lock", *(
                path.relative_to(ROOT).as_posix()
                for path in (ROOT / NATIVE_STORAGE / "migrations").glob("*.sql")
            )]


def native_profile(case, full, native):
    small, expected = NATIVE_CASES[case.name]
    prepared = (expected if full else small).copy()
    observed = {}
    missing = []
    if native is None:
        missing.append("Native SQLite profile is absent. Prepare with --native-seed.")
    else:
        observed.update(prepare_native(case, full, native, prepared))
    if case.name == "W02":
        missing.append("Run the page, filter, edit, history and simultaneous scope cases through the installed app.")
    else:
        base = SEED % 100
        failed = [bucket * 100 + base - base % 2 + (SEED + bucket) % 2
                  for bucket in range(prepared["events"] // 100)]
        expected = {**expected, "failureEventIds": 1000, "orderedFailureEvents": 500,
                    "independentFailureEvents": 500}
        prepared.update(failureEventIds=1000, orderedFailureEvents=500, independentFailureEvents=500)
        if not full:
            prepared.update(failureEventIds=1, orderedFailureEvents=0, independentFailureEvents=1)
            missing.append("The 100-event preflight has one fail-once event in an independent partition. Use full scale for both classes.")
        observed["failureEventIds"] = ndjson(case / "fail-once.jsonl", (
            {"eventId": f"w08-event-{i}", "ordered": i % 2 == 0} for i in failed
        ))
        observed["orderedFailureEvents"] = sum(i % 2 == 0 for i in failed)
        observed["independentFailureEvents"] = sum(i % 2 != 0 for i in failed)
        put(case / "queue-clock.json", {
            "seedClock": "devworks_test_support::FixedClock",
            "fixtureReadyAtMs": FIXTURE_TIME_MS,
            "runClock": "Record the installed runtime clock when the workload starts. Subtract runStartMs - fixtureReadyAtMs from age readings for the seeded cohort.",
        })
        missing.append("Register four controlled fixture consumers in the installed runtime and bind fail-once/restart controls.")
    return result(expected, prepared, observed, missing)


def transcript(case, full, native):
    expected = dict(messages=100_000, attachments=1000, streams=20,
                    nativeMessages=100_000, nativeAttachmentReferences=1000)
    prepared = expected if full else dict(messages=1000, attachments=10, streams=20,
                                          nativeMessages=1000, nativeAttachmentReferences=10)
    attachment = case / "attachment.pdf"
    shutil.copyfile(ROOT / DOCUMENTS["pdf"], attachment)

    def messages():
        for n in range(prepared["messages"]):
            text = f"Message {n}: review workload {n % 31}. " + "Detail " * ((n + SEED) % 50)
            if n % 3 == 0:
                text += f"\n\n```rust\nfn message_{n}() -> usize {{ {n} }}\n```"
            value = {"id": f"w03-message-{n}", "sequence": n + 1,
                     "role": "user" if n % 2 == 0 else "assistant", "text": text}
            if n % 100 == 0:
                value["attachment"] = attachment.name
            yield value

    n = ndjson(case / "messages.jsonl", messages())
    with (case / "messages.jsonl").open("rb") as source:
        attached = sum("attachment" in json.loads(row) for row in source)
    streams = []
    for n_stream in range(prepared["streams"]):
        streams.append({"id": f"scripted-stream-{n_stream}", "parts": [
            {"sequence": part, "text": f"Stream {n_stream} chunk {part}."}
            for part in range(20 + n_stream % 5)
        ]})
    put(case / "streams.json", streams)
    observed = dict(messages=n, attachments=attached, streams=len(streams))
    missing = ["Open the conversation in the signed app and run the controlled scripted streams."]
    if native:
        observed.update(prepare_native(case, full, native, {
            key: prepared[key] for key in ("nativeMessages", "nativeAttachmentReferences")
        }))
    else:
        missing.append("Native SQLite profile and retained attachment are absent. Prepare with --native-seed.")
    return result(expected, prepared, observed, missing)


LANGUAGES = {
    "rs": ("rust/src", "//", "pub fn entry_{n}() -> usize {{ {n} }}"),
    "ts": ("typescript/src", "//", "export function entry_{n}(): number {{ return {n}; }}"),
    "cs": ("dotnet/src", "//", "internal class Entry{n} {{ internal int Read() => {n}; }}"),
    "swift": ("swift/Sources/Workload", "//", "public func entry_{n}() -> Int {{ {n} }}"),
    "py": ("structural/python", "#", "def entry_{n}(): return {n}"),
    "go": ("structural/go", "//", "package workload\nfunc entry{n}() int {{ return {n} }}"),
}


def extraction(case, full, native):
    adopted = (500, 10_000)
    scales = adopted if full else (100,)
    counts = {}
    for size in scales:
        dest = case / str(size)
        changes = {"edit": [], "rename": [], "delete": []}
        source_paths = []
        lines = Counter()
        languages = list(LANGUAGES)
        declarations = [f"pub mod entry_{i};" for i in range(len(languages), size, len(languages))]
        rust_modules = [" ".join(declarations[i:i + 20]) for i in range(0, len(declarations), 20)]
        swift_package = [
            "// swift-tools-version: 6.0",
            "import PackageDescription",
            'let package = Package(name: "Workload", products: [.library(name: "Workload", targets: ["Workload"])], targets: [.target(name: "Workload")])',
        ]
        for n in range(size):
            lang = languages[n % len(languages)]
            directory, comment, definition = LANGUAGES[lang]
            rel = f"{directory}/entry_{n}.{lang}"
            head = definition.format(n=n).splitlines()
            head.extend(definition.format(n=n + size * extra).splitlines()[-1] for extra in range(1, 8))
            if n == 0:
                rel, head = "rust/src/lib.rs", rust_modules
            if n == 3:
                rel, head = "swift/Package.swift", swift_package
            pad = [f"{comment} workload {SEED}, file {n}, line {i}" for i in range(len(head), 100)]
            path = dest / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(("\n".join(head + pad) + "\n").encode())
            source_paths.append(path)
            lines[lang] += path.read_bytes().count(b"\n")
            if n > 3 and len(changes["edit"]) < size // 100:
                changes["edit"].append({"path": rel, "line": 100,
                                        "replacement": definition.format(n=n + size * 8).splitlines()[-1]})
            # These files have independent definitions. Renaming or deleting a Rust module
            # would require changing its parent declaration as a second source mutation.
            if n > 3 and lang in ("ts", "cs", "swift") and len(changes["rename"]) < max(1, size // 500):
                changes["rename"].append({"from": rel, "to": f"{directory}/renamed_{n}.{lang}"})
                changes["delete"].append(rel)

        configs = {
            "rust/Cargo.toml": '[package]\nname = "workload"\nversion = "0.1.0"\nedition = "2024"\n[lib]\npath = "src/lib.rs"\n',
            "typescript/tsconfig.json": '{"compilerOptions":{"strict":true,"target":"ES2022"},"include":["src/**/*.ts"]}\n',
            "dotnet/Workload.csproj": '<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net10.0</TargetFramework></PropertyGroup></Project>\n',
        }
        for relative, content in configs.items():
            (dest / relative).write_bytes(content.encode())
        shutil.copyfile(ROOT / DOTNET_SDK, dest / "dotnet/global.json")
        put(dest / "incremental.json", changes)
        counts[str(size)] = dict(sourceFiles=sum(path.is_file() for path in source_paths),
                                 sourceLines=sum(lines.values()), edits=len(changes["edit"]),
                                 renames=len(changes["rename"]), deletes=len(changes["delete"]))
        put(dest / "source-lines.json", lines)

    def sizes(values):
        return {str(size): dict(sourceFiles=size, sourceLines=size * 100, edits=size // 100,
                                renames=max(1, size // 500), deletes=max(1, size // 500)) for size in values}
    return result(sizes(adopted), sizes(scales), counts,
                  ["Run structural extraction and each configured semantic pack through the installed app. Apply edits, renames and deletes as separate variants."],
                  semanticPacks=["Rust", "TypeScript", ".NET", "Swift"],
                  sourceFileCounting="Counts include the Rust module root and Swift package source. Non-source project descriptors are separate.",
                  incrementalTargets="Renames and deletes target standalone translation units without breaking Rust module declarations.")


GRAPH_STRUCT = struct.Struct("<III")
GRAPH_KINDS = ("ring-call", "short-call", "index-reference", "hub-reference", "cross-repository")


def graph(case, full, native):
    adopted = (100_000, 1_000_000, 5_000_000)
    scales = adopted if full else (800,)
    counts = {}
    for size in scales:
        per_repo = size // 8
        dest = case / str(size)
        dest.mkdir()
        with (dest / "nodes.bin").open("wb") as nodes, (dest / "edges.bin").open("wb") as edges:
            for repo in range(8):
                base = repo * per_repo
                other_repo = (repo // 4 * 4 + (repo + 1) % 4) * per_repo
                hubs = [base + h for h in range(8)]
                node_buffer = bytearray()
                edge_buffer = bytearray()
                for local in range(per_repo):
                    node = base + local
                    node_buffer.extend(GRAPH_STRUCT.pack(node, repo, repo // 4))
                    destinations = (
                        base + (local + 1) % per_repo,
                        base + (local + 13) % per_repo,
                        base + (local * 17 + SEED) % per_repo,
                        hubs[local % len(hubs)],
                        other_repo + local,
                    )
                    for kind, target in enumerate(destinations):
                        edge_buffer.extend(GRAPH_STRUCT.pack(node, target, kind))
                    if local % 8192 == 8191:
                        nodes.write(node_buffer)
                        edges.write(edge_buffer)
                        node_buffer.clear()
                        edge_buffer.clear()
                nodes.write(node_buffer)
                edges.write(edge_buffer)
        counts[str(size)] = dict(nodes=(dest / "nodes.bin").stat().st_size // GRAPH_STRUCT.size,
                                 edges=(dest / "edges.bin").stat().st_size // GRAPH_STRUCT.size)
        put(dest / "queries.json", [
            {"kind": kind, "depth": depth, "scope": project,
             "entryNode": project * 4 * per_repo + SEED % per_repo,
             "targetNode": project * 4 * per_repo + (SEED + depth) % per_repo,
             "searchTerm": f"workload-node-{project * 4 * per_repo + SEED % per_repo}"}
            for kind in ("search", "call-path", "impact", "architecture", "dependencies")
            for depth in (1, 3, 6) for project in (0, 1)
        ])

    def sizes(values):
        return {str(size): dict(nodes=size, edges=5 * size) for size in values}
    return result(sizes(adopted), sizes(scales), counts,
                  ["Load the graph into the installed build's native graph store through its publication path and record the resulting view pins."],
                  topology=dict(directed=True, meanOutgoingEdges=5, projects=2, repositoriesPerProject=4,
                                perRepositoryHubs=8, edgeKinds=GRAPH_KINDS,
                                crossRepository="Inside a project only; the second project is an independent scope control.",
                                cycles="Each repository has its own directed ring."),
                  format=dict(nodeFields=["id", "repository", "project"],
                              edgeFields=["source", "target", "kindIndex"],
                              encoding="Little-endian unsigned 32-bit integers, zero based.",
                              nodeSearchName="workload-node-<id>"), stretchNodes=5_000_000)


def overlay(case, full, native):
    from tempfile import TemporaryDirectory

    environment = {
        name: os.environ[name] for name in (
            "PATH", "SYSTEMROOT", "WINDIR", "COMSPEC", "PATHEXT", "TEMP", "TMP"
        ) if name in os.environ
    }
    environment.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_SYSTEM=os.devnull,
                       GIT_CONFIG_GLOBAL=os.devnull, GIT_TERMINAL_PROMPT="0",
                       GIT_ATTR_NOSYSTEM="1")

    def git(repo, *args, **streams):
        return subprocess.run(["git", "-C", str(repo), *args], env=environment, check=True,
                              stdout=subprocess.PIPE, **streams).stdout.decode().strip()

    def imported_commit(out, ref, label, mark, parent, paths):
        content = f"# Overlay {label}\n".encode()
        out.write(f"commit refs/heads/{ref}\nmark :{mark}\n".encode())
        out.write(f"committer Fixture <fixture@example.invalid> 1700000000 +0000\ndata {len(content)}\n".encode())
        out.write(content + b"\n")
        if parent is not None:
            out.write(f"from :{parent}\n".encode())
        for n in paths:
            program = f"pub fn overlay_{n}() -> usize {{ {n + mark} }}\n".encode()
            out.write(f"M 100644 inline overlay_{n:03}.rs\ndata {len(program)}\n".encode())
            out.write(program + b"\n")
        out.write(b"\n")

    ref_file = case / "source.fast-import"
    with ref_file.open("wb") as out:
        imported_commit(out, "baseline", "baseline", 1, None, range(100))
        for view in range(10):
            imported_commit(out, f"view-{view}", f"view-{view}", view + 2, 1, range(100))
        imported_commit(out, "moving-baseline", "moving-baseline", 12, 1, range(100))
        out.write(b"done\n")

    with TemporaryDirectory(dir=case) as path:
        root = Path(path)
        repo = root / "git"
        repo.mkdir()
        git(repo, "init", "--quiet", "--bare", "--object-format=sha1", "--initial-branch=baseline")
        with ref_file.open("rb") as data:
            git(repo, "fast-import", "--quiet", stdin=data)
        base = git(repo, "rev-parse", "baseline")
        moving = git(repo, "rev-parse", "moving-baseline")
        views = []
        for view in range(10):
            name = f"view-{view}"
            commit = git(repo, "rev-parse", name)
            changed = len(git(repo, "diff", "--name-only", base, commit).splitlines())
            checkout = root / name
            git(repo, "worktree", "add", "--quiet", "--detach", str(checkout), commit)
            if len(list(checkout.glob("overlay_*.rs"))) != 100 or git(checkout, "rev-parse", "HEAD") != commit:
                raise ValueError(f"worktree did not match imported ref: {name}")
            views.append(dict(project=f"project-{view // 5}", branch=name, commit=commit,
                              changedFiles=changed))
        put(case / "worktrees.json", dict(base=base, movingBase=moving, views=views))
    expected = dict(worktrees=10, projects=2, changedFilesPerWorktree=100)
    observed = dict(worktrees=len(views), projects=len({view["project"] for view in views}),
                    changedFilesPerWorktree=min(view["changedFiles"] for view in views))
    if max(view["changedFiles"] for view in views) != expected["changedFilesPerWorktree"]:
        raise ValueError("unexpected overlay changed file count")
    return result(expected, expected, observed,
                  ["Create ten Git worktrees from the verified refs, register them, and advance baseline during installed-app publication."],
                  observedCountMeaning="Ten temporary Git worktrees verified against one baseline. The portable import stream and commit IDs recreate them for each installed-app run.")


DOCUMENT_DIMENSIONS = (384, 1536)
TOPICS = 20


def retrieval(case, full, native):
    adopted = (1000, 10_000)
    scales = adopted if full else (40,)
    chunks = {40: 400, 1000: 100_000, 10_000: 250_000}
    counts = {}
    fixture_bytes = {kind: (ROOT / path).read_bytes() for kind, path in DOCUMENTS.items()}
    (case / "scanned-pages").mkdir()
    (case / "scanned-pages/page.png").write_bytes(fixture_bytes["png"])
    for size in scales:
        dest = case / str(size)
        (dest / "documents").mkdir(parents=True)
        docs = []
        formats = ("txt", "pdf", "docx")
        for n in range(size):
            fmt = formats[n % len(formats)]
            name = f"documents/document-{n:05}.{fmt}"
            content = (f"Workload {SEED}, document {n}. Prepared text document.\n".encode()
                       if fmt == "txt" else fixture_bytes[fmt])
            (dest / name).write_bytes(content)
            docs.append({"id": n, "path": name, "project": n % 2, "format": fmt,
                         "contentSha256": hashlib.sha256(content).hexdigest()})
        ndjson(dest / "documents.jsonl", docs)
        per_doc = chunks[size] // size
        labels = [[] for _ in range(TOPICS * 2)]

        def chunk_rows():
            for n in range(chunks[size]):
                doc = docs[n // per_doc]
                # First ten chunks per topic and project are labeled. Matching rows in the
                # other project have identical vector and lexical scores but are out of scope.
                topic = ((n // per_doc) // 2 * per_doc + n % per_doc) % TOPICS
                slot = doc["project"] * TOPICS + topic
                relevant = len(labels[slot]) < 10
                if relevant:
                    labels[slot].append(n)
                yield dict(id=n, documentId=doc["id"], project=doc["project"],
                           page=1 if doc["format"] == "pdf" else None,
                           ordinal=n % per_doc, vectorBasis=topic if relevant else TOPICS + topic,
                           text=(f"workloadtopic{topic:02}relevant" if relevant else "background passage")
                                + f" for document {doc['id']} chunk {n % per_doc}")

        n_chunks = ndjson(dest / "chunks.jsonl", chunk_rows())
        vector_counts = {}
        for dim in DOCUMENT_DIMENSIONS:
            fmt = struct.Struct(f"<{dim}f")
            basic = [fmt.pack(*(float(i == j) for i in range(dim))) for j in range(TOPICS * 2)]
            path = dest / f"vectors-{dim}.f32le"
            with path.open("wb") as out, (dest / "chunks.jsonl").open("rb") as rows:
                for row in rows:
                    out.write(basic[json.loads(row)["vectorBasis"]])
            vector_counts[str(dim)] = path.stat().st_size // fmt.size
        queries = [
            dict(project=project, query=f"workloadtopic{topic:02}relevant", vectorBasis=topic,
                 relevantChunks=labels[project * TOPICS + topic],
                 forbiddenChunks=labels[(1 - project) * TOPICS + topic])
            for project in range(2) for topic in range(TOPICS)
        ]
        put(dest / "queries-and-relevance.json", queries)
        counts[str(size)] = dict(documents=len(list((dest / "documents").iterdir())),
                                 scannedPageFixtures=len(list((case / "scanned-pages").iterdir())),
                                 chunks=n_chunks, vectorRows=vector_counts, labeledQueries=len(queries),
                                 relevanceLabels=sum(len(query["relevantChunks"]) for query in queries))

    def sizes(values):
        return {str(size): dict(documents=size, scannedPageFixtures=1, chunks=chunks[size],
                                vectorRows={str(dim): chunks[size] for dim in DOCUMENT_DIMENSIONS},
                                labeledQueries=2 * TOPICS, relevanceLabels=2 * TOPICS * 10)
                for size in values}
    if native:
        subprocess.run([str(native), "W07", "full" if full else "preflight", str(case)], check=True)
    return result(sizes(adopted), sizes(scales), counts,
                  ["Ingest documents through the installed app and bind the scripted extraction and vectors to the resulting native chunk IDs. Qualify scanned extraction separately using the reused page."],
                  vectorDimensions=DOCUMENT_DIMENSIONS, topK=10,
                  nativeLexicalInputCheck="verified" if native else "native seed unavailable",
                  vectorEncoding="Row-major little-endian float32, 1 at vectorBasis and 0 elsewhere. Query vectors use the same format.",
                  labelMeaning="Synthetic lexical and vector ground truth with out-of-scope controls. Scripted chunk text does not assert the extraction semantics of the underlying files.")


def combined_load(case, full, native):
    expected = dict(workRoots=10, streams=20, toolCalls=32, queuedJobs=10_000)
    prepared = expected if full else {**expected, "queuedJobs": 100}
    roots = [
        {"id": f"w09-root-{i}", "worktree": f"view-{i}", "workerAllowance": "native default",
         "activities": ["index", "graph read"], "overlayInput": "../W06/worktrees.json"}
        for i in range(prepared["workRoots"])
    ]
    streams = [
        {"id": f"scripted-stream-{i}", "workRoot": roots[i % len(roots)]["id"]}
        for i in range(prepared["streams"])
    ]
    calls = [
        {"id": f"w09-call-{i}", "workRoot": roots[i % len(roots)]["id"],
         "fixture": "bounded local read", "source": f"overlay_{i:03}.rs"}
        for i in range(prepared["toolCalls"])
    ]
    put(case / "roots.json", roots)
    put(case / "streams.json", {"script": "../W03/streams.json", "bindings": streams})
    put(case / "tool-calls.json", calls)
    jobs = ndjson(case / "queued-jobs.jsonl", (
        {"id": f"w09-job-{n}", "workRoot": roots[n % len(roots)]["id"], "fixture": "local no-op"}
        for n in range(prepared["queuedJobs"])
    ))
    return result(expected, prepared,
                  dict(workRoots=len(roots), streams=len(streams), toolCalls=len(calls), queuedJobs=jobs),
                  ["Create ten independently scoped roots in the signed app, admit the controlled jobs, start the live indexing and graph reads, and hold the fixture streams and calls at the requested concurrency."],
                  observedCountMeaning="Input requests and root/fixture bindings. Active calls and queued jobs require the installed app.")


def fault_plan(case, full, native):
    fault_points = {
        "before-commit": "Stop the owned process just before commit.",
        "after-commit-before-wakeup": "Stop it after durable commit and before the dispatcher wakeup.",
        "during-publication": "Stop it while an index or overlay publication is pending.",
        "before-external-dispatch": "Stop it after durable admission and before fixture dispatch.",
        "after-external-commit-before-ack": "Stop it after the owned fixture records its effect and before acknowledgement.",
    }
    pressures = {
        "low-disk": "Use a disposable restricted test volume.",
        "provider-unavailable": "Use the unavailable scripted provider.",
        "helper-unavailable": "Withhold the selected optional helper.",
        "key-store-unavailable": "Withhold the selected platform secret store for the isolated profile.",
    }
    put(case / "faults.json", {"killPoints": fault_points, "pressureStates": pressures})
    expected = dict(killPoints=5, pressureStates=4)
    return result(expected, expected, dict(killPoints=len(fault_points), pressureStates=len(pressures)),
                  ["Bind exact fault boundaries to the integrated candidate and use the native process, fixture effect, volume, helper and secret-store controls."])


CONTRIBUTION_SOURCES = {
    "Semantic": [f"{ENGINE_TESTS}/packages/contributions.rs", f"{ENGINE_TESTS}/packages/semantic_fixture.rs"],
    "Tool": [f"{ENGINE_TESTS}/packages/broker.rs", f"{ENGINE_TESTS}/packages/broker_limits.rs"],
    "Workflow": [f"{ENGINE_TESTS}/packages/workflow.rs", f"{ENGINE_TESTS}/packages/approvals.rs"],
    "EventHandler": [f"{ENGINE_TESTS}/packages/event_intents.rs", f"{ENGINE_TESTS}/packages.rs"],
    "ContextHook": [f"{ENGINE_TESTS}/packages/contributions.rs", f"{ENGINE_TESTS}/packages/compact_inspection.rs"],
    "Content": [f"{ENGINE_TESTS}/packages/contributions.rs", f"{ENGINE_TESTS}/packages/help_guides.rs"],
    "EvalSuite": [f"{ENGINE_TESTS}/packages/eval_suites.rs", f"{ENGINE_TESTS}/eval_suites.rs"],
    "Provider": [f"{ENGINE_TESTS}/providers/packages.rs", f"{ENGINE_TESTS}/providers/package_inference.rs"],
    "NativeUi": [f"{ENGINE_TESTS}/packages.rs", "crates/devworks-desktop/tests/packages.rs"],
}


PACKAGE_CONTRACT = "crates/devworks-extension-protocol/src/package.rs"
PACKAGE_FIXTURES = [
    "docs/architecture/contracts/provider-package-fixtures.json",
    "docs/architecture/validation/provider-package-contracts/actual-frame-fixtures.json",
]
PACKAGE_ROUTER = "crates/devworks-engine/src/package_host/events.rs"
MCP_SOURCES = {
    "localStdio": ["crates/devworks-adapters/tests/mcp_stdio.rs"],
    "remoteHttp": ["crates/devworks-adapters/src/mcp.rs", f"{ENGINE_TESTS}/providers/mcp_end_to_end.rs"],
}
REPLAY_SCHEMA = "devworks/package-availability-changed"


def package_inputs(case, full, native):
    variants = (ROOT / PACKAGE_CONTRACT).read_text().split("pub enum Contribution {", 1)[1].split("\n}", 1)[0]
    if set(re.findall(r"^    (\w+) \{", variants, re.MULTILINE)) != CONTRIBUTION_SOURCES.keys():
        raise ValueError("package contribution inventory changed; update the workload inputs")
    fixture_counts = {}
    for path in PACKAGE_FIXTURES:
        copied = case / Path(path).name
        shutil.copyfile(ROOT / path, copied)
        fixture_counts[copied.name] = len(json.loads(copied.read_bytes()))
    manifest_fixtures = json.loads((case / "provider-package-fixtures.json").read_bytes())
    for kind in CONTRIBUTION_SOURCES:
        if not any(row["id"] == f"contribution-{kind}" and row["typedValid"]
                   and row["schemaValid"] for row in manifest_fixtures):
            raise ValueError(f"recorded contribution fixture is missing for {kind}")
    # EventHandler leads so the round-robin assignment gives it three of the twenty slots.
    kinds = ["EventHandler", *sorted(kind for kind in CONTRIBUTION_SOURCES if kind != "EventHandler")]
    expected = dict(contributionKinds=len(kinds), mcpTransports=2, instances=20,
                    sourceEvents=10_000, subscribingHandlers=3, plannedDeliveries=30_000)
    prepared = expected if full else {**expected, "sourceEvents": 100, "plannedDeliveries": 300}
    instances = [
        {"slot": n, "packageId": f"w11-package-{n}", "contributionKind": kinds[n % len(kinds)]}
        for n in range(prepared["instances"])
    ]
    subscribers = [instance["slot"] for instance in instances if instance["contributionKind"] == "EventHandler"]
    subjects = [instance["packageId"] for instance in instances if instance["slot"] not in subscribers]
    put(case / "fixture-sources.json", {
        "contributions": CONTRIBUTION_SOURCES, "mcp": MCP_SOURCES, "instances": instances,
        "replaySchemaId": REPLAY_SCHEMA, "subscribingHandlerSlots": subscribers,
        "branches": ["required hook fails", "optional hook fails", "update succeeds", "update fails"],
    })
    events = ndjson(case / "replay-events.jsonl", (
        {"id": f"w11-event-{n}", "kind": "PackageAvailabilityChanged", "schemaId": REPLAY_SCHEMA,
         "payload": {"packageId": subjects[n % len(subjects)], "fromVersion": None, "toVersion": None,
                     "fromDigest": None, "toDigest": None,
                     "fromAvailability": "Disabled", "toAvailability": "NotInstalled",
                     "reason": "Validation fixture", "detail": None, "registryRevision": n + 1}}
        for n in range(prepared["sourceEvents"])
    ))
    return result(expected, prepared,
                  dict(contributionKinds=len(kinds), mcpTransports=len(MCP_SOURCES),
                       instances=len(instances), sourceEvents=events, subscribingHandlers=len(subscribers),
                       plannedDeliveries=events * len(subscribers)),
                  ["Build approved native contribution fixture bundles and the owned stdio endpoint against the signed host.",
                   "Supply a runnable Streamable HTTP MCP endpoint for the installed-app test. The source fixtures describe its transport and provider integration.",
                   "Replay the prepared source announcements through the package event router and run the required/optional/update cases."],
                  reusedWireFixtureEntries=fixture_counts,
                  observedCountMeaning="Staged source announcements and fanout planned for three enabled, approved EventHandler subscriptions. Activations and delivery receipts belong to DW-60.")


def platform_inputs(case, full, native):
    rows = [
        dict(family=family, osRow=version, target=target, display=display, qualificationPolicy=policy)
        for family, version, targets, displays, policy in PLATFORM_ROWS
        for target in targets for display in displays
    ]
    targets = sorted({row["target"] for row in rows})
    put(case / "platform-matrix.json", {
        "installerSelection": "OS family and CPU architecture across compatible OS builds",
        "installerTargets": targets, "rows": rows, "optionalCapabilities": CAPABILITIES,
        "nativeHostFields": ["hostId", "target", "osVersion", "osBuild", "cpu", "physicalCores",
                             "logicalCores", "ramBytes", "ssd", "power", "gpu", "display"],
    })
    expected = dict(installerTargets=6, osCpuDisplayRows=19, optionalCapabilityCases=len(CAPABILITIES))
    return result(expected, expected, dict(installerTargets=len(targets), osCpuDisplayRows=len(rows),
                                          optionalCapabilityCases=len(CAPABILITIES)),
                  ["Record each actually used host and installed artifact. Apply the exact-host desktop waiver while retaining CI/package checks. Probe applicable optional capabilities separately."],
                  policySource="DW-59 owner-approved packaging and desktop qualification scope.",
                  observedCountMeaning="Matrix entries emitted. Native hosts and capabilities are identified by their evidence records.")


CASES = {
    "W01": clean_install, "W02": native_profile, "W03": transcript, "W04": extraction,
    "W05": graph, "W06": overlay, "W07": retrieval, "W08": native_profile,
    "W09": combined_load, "W10": fault_plan, "W11": package_inputs, "W12": platform_inputs,
}
def case_sources(case):
    native = native_sources() if case in ("W02", "W03", "W08") else []
    required = {
        "W01": (),
        "W02": native,
        "W03": [*native, DOCUMENTS["pdf"], "crates/devworks-desktop/tests/virtualization.rs",
                f"{ENGINE_TESTS}/providers/content_order.rs",
                "crates/devworks-core/src/services/sessions/transcript.rs"],
        "W04": [DOTNET_SDK, *(f"{ENGINE_TESTS}/packages/{pack}_pack.rs" for pack in
                                ("rust", "typescript", "dotnet", "swift"))],
        "W05": [f"{ENGINE_TESTS}/indexing/graph_reads.rs", "docs/architecture/contracts/graph-read-request.r3.schema.json"],
        "W06": [f"{ENGINE_TESTS}/indexing/graph_impact.rs", "docs/architecture/validation/git-fixture-isolation.md"],
        "W07": [*DOCUMENTS.values(), NATIVE_SEED, NATIVE_RETRIEVAL,
                "crates/devworks-core/src/services/knowledge/model.rs", f"{NATIVE_STORAGE}/documents.rs",
                f"{NATIVE_STORAGE}/migrations/0072_document_lexical.sql"],
        "W08": native,
        "W09": [f"{ENGINE_TESTS}/indexing.rs", f"{ENGINE_TESTS}/runs.rs", f"{ENGINE_TESTS}/jobs.rs"],
        "W10": ["crates/devworks-core/src/ports/storage/contract.rs", f"{ENGINE_TESTS}/indexing/graph_impact.rs",
                f"{ENGINE_TESTS}/runs.rs", f"{ENGINE_TESTS}/providers.rs"],
        "W11": [PACKAGE_CONTRACT, PACKAGE_ROUTER, *PACKAGE_FIXTURES,
                "crates/devworks-engine/src/bin/devworks-package-fixture.rs",
                "crates/devworks-core/src/services/packages/index.rs",
                f"{ENGINE_TESTS}/packages/person_and_event_dispatch.rs",
                *(path for paths in (*MCP_SOURCES.values(), *CONTRIBUTION_SOURCES.values()) for path in paths)],
        "W12": [ARCHITECTURE, "docs/architecture/app-update-release.md", "tools/ci/test-installed-devworks.ps1"],
    }
    return required[case]


CANDIDATE_FIELDS = ("sourceCommit", "version", "installerSha256", "executableSha256", "dependencyInventorySha256")
HOST_FIELDS = ("hostId", "target", "osVersion", "osBuild", "cpu", "physicalCores", "logicalCores",
               "ramBytes", "ssd", "power", "gpu", "display")
IDENTIFIER_PATTERNS = {"sourceCommit": r"[0-9a-f]{40}", "installerSha256": r"[0-9a-f]{64}",
                       "executableSha256": r"[0-9a-f]{64}", "dependencyInventorySha256": r"[0-9a-f]{64}"}


def evidence_context(path):
    incoming = json.loads(path.read_bytes()) if path else {}
    sections = {"candidate": CANDIDATE_FIELDS, "nativeHost": HOST_FIELDS}
    if not isinstance(incoming, dict) or incoming.keys() - sections.keys():
        raise ValueError("context must contain only candidate and nativeHost objects")
    context = {}
    for section, fields in sections.items():
        value = incoming.get(section, {})
        if not isinstance(value, dict) or value.keys() - set(fields):
            raise ValueError(f"unknown context fields in {section}")
        data = {key: value.get(key) for key in fields}
        for key, field in data.items():
            if field is None:
                continue
            if key in ("physicalCores", "logicalCores", "ramBytes"):
                if type(field) is not int or field <= 0:
                    raise ValueError(f"{key} must be a positive integer")
            elif not isinstance(field, str) or not field.strip() or len(field) > 240:
                raise ValueError(f"{key} must be a nonempty string of at most 240 characters")
            if key in IDENTIFIER_PATTERNS and not re.fullmatch(IDENTIFIER_PATTERNS[key], field):
                raise ValueError(f"invalid identity {key}")
        if section == "nativeHost" and data["target"] is not None:
            targets = {target for _, _, row_targets, _, _ in PLATFORM_ROWS for target in row_targets}
            if data["target"] not in targets:
                raise ValueError("nativeHost.target must be one of the six adopted target triples")
        context[section] = data
    return context


def disposable_output(path):
    raw = os.environ.get("DEV_HOST_ROOT")
    if not raw:
        raise ValueError("set DEV_HOST_ROOT to the initialized dev-host root")
    root = Path(raw).resolve(strict=True)
    if not (root / ".dev-host-root").exists():
        raise ValueError("DEV_HOST_ROOT is missing .dev-host-root")
    path = path.resolve()
    parts = path.relative_to(root).parts
    if len(parts) < 5 or parts[0] != "hosts" or parts[2] != "t":
        raise ValueError("output must be a new directory under the TMPDIR emitted by dev-host env")
    if not path.parent.is_dir():
        raise ValueError("output parent must exist")
    return path


def case_specifications():
    payload = source_path(SPEC).read_bytes()
    if hashlib.sha256(payload).hexdigest() != SPEC_SHA256:
        raise ValueError("adopted workload definitions changed; review the preparation scales")
    specs = json.loads(payload)
    cases = specs["workloads"]
    if [case["id"] for case in cases] != list(CASES):
        raise ValueError("adopted workload identifiers changed; update the preparation entry point")
    return specs


def prepare(args):
    out = disposable_output(args.directory)
    native = args.native_seed.resolve(strict=True) if args.native_seed else None
    source = case_specifications()
    context = evidence_context(args.context)
    generator = sourced([GENERATOR, SPEC])
    native_digest = fingerprint(native) if native else None
    out.mkdir()
    cases = []
    for spec in source["workloads"]:
        identifier = spec["id"]
        print(f"Preparing {identifier} {spec['title']}", file=sys.stderr, flush=True)
        case = out / identifier
        case.mkdir()
        reused = sourced(case_sources(identifier))
        data = CASES[identifier](case, args.scale == "full", native)
        cases.append({
            "id": identifier, "adopted": spec, "evidenceId": f"DW-60/{identifier}",
            "reusedSources": reused, **data,
        })
    context_missing = {section: [key for key, value in fields.items() if value is None]
                       for section, fields in context.items()}
    manifest = dict(format=FORMAT, seed=SEED, scale=args.scale, generatorSources=generator,
                    nativeSeedExecutable=native_digest, context=context, missingEvidenceContext=context_missing,
                    measurementPolicy=source["measurementPolicy"], evidenceState="inputs only",
                    cases=cases, files=inventory(out))
    payload = canonical(manifest)
    (out / MANIFEST).write_bytes(payload)
    digest = hashlib.sha256(payload).hexdigest()
    (out / MANIFEST_DIGEST).write_text(digest + "\n", encoding="ascii")
    print(f"{digest}  {out / MANIFEST}")


def verify(args):
    out = args.directory.resolve(strict=True)
    payload = (out / MANIFEST).read_bytes()
    digest = hashlib.sha256(payload).hexdigest()
    retained = (out / MANIFEST_DIGEST).read_text(encoding="ascii").strip()
    if digest != retained or (args.manifest_sha256 and digest != args.manifest_sha256):
        raise ValueError("manifest digest mismatch")
    manifest = json.loads(payload)
    if (manifest["format"] != FORMAT or manifest["seed"] != SEED
            or manifest["scale"] not in ("preflight", "full")):
        raise ValueError("unknown manifest version, seed or scale")
    source = case_specifications()
    if ([case.get("id") for case in manifest["cases"]] != list(CASES)
            or [case.get("adopted") for case in manifest["cases"]] != source["workloads"]):
        raise ValueError("adopted workload definitions changed")
    if manifest["measurementPolicy"] != source["measurementPolicy"]:
        raise ValueError("adopted measurement policy changed")
    current = inventory(out, (MANIFEST, MANIFEST_DIGEST))
    recorded = manifest["files"]
    if current != recorded:
        changed = sorted(path for path in current.keys() | recorded.keys()
                         if current.get(path) != recorded.get(path))
        raise ValueError(f"workload files changed: {', '.join(changed[:8])}")
    verify_sources("generator", manifest.get("generatorSources"), [GENERATOR, SPEC])
    for case in manifest["cases"]:
        verify_sources(case["id"], case.get("reusedSources"), case_sources(case["id"]))
    if any((out / "W01/empty-workspace").iterdir()):
        raise ValueError("expected an empty W01 workspace")
    print(f"Verified {digest}  {out / MANIFEST}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    generation = commands.add_parser("prepare")
    generation.add_argument("directory", type=Path)
    generation.add_argument("--scale", choices=("preflight", "full"), default="preflight")
    generation.add_argument("--native-seed", type=Path)
    generation.add_argument("--context", type=Path)
    verification = commands.add_parser("verify")
    verification.add_argument("directory", type=Path)
    verification.add_argument("--manifest-sha256")
    args = parser.parse_args()
    try:
        (prepare if args.command == "prepare" else verify)(args)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"{parser.prog}: {error}\n")


if __name__ == "__main__":
    main()
