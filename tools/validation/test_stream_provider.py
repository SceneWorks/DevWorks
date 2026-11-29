#!/usr/bin/env python3
"""Check the external workload fixture over real loopback HTTP using the frozen inputs."""
import argparse
import http.client
import json
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path
from types import SimpleNamespace
from urllib.parse import urlsplit

from stream_provider import MAX_BODY, Fixture, frozen_inputs


@contextmanager
def fixture(inputs, digest, hold=False, delay_ms=1):
    with tempfile.TemporaryDirectory(prefix="dw-stream-fixture-") as temporary:
        trace = Path(temporary) / "trace.jsonl"
        gate = Path(temporary) / "release"
        command = [
            sys.executable, str(Path(__file__).with_name("stream_provider.py")), str(inputs),
            "--manifest-sha256", digest, "--trace", str(trace), "--chunk-delay-ms", str(delay_ms),
        ]
        if hold:
            command += ["--release-file", str(gate)]
        with subprocess.Popen(command, stdout=subprocess.PIPE, text=True) as process:
            try:
                port = urlsplit(process.stdout.readline().strip()).port
                assert port is not None, "fixture did not publish an endpoint"
                yield port, trace, gate
            finally:
                if process.poll() is None:
                    if sys.platform == "win32":
                        process.terminate()
                    else:
                        process.send_signal(signal.SIGINT)
                    try:
                        process.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait()
                        raise
            assert process.returncode == (1 if sys.platform == "win32" else 0)


def post(connection, model):
    connection.request("POST", "/v1/chat/completions", json.dumps({
        "model": model,
        "stream": True,
        "messages": [{"role": "user", "content": "unrecorded-prompt-marker"}],
    }), {"Content-Type": "application/json", "Authorization": "unrecorded-credential-marker"})
    return connection.getresponse()


def verify_response(response, model, expected):
    assert response.status == 200
    assert response.getheader("Content-Type") == "text/event-stream"
    records = response.read().decode("utf-8").split("\n\n")
    assert records[-2:] == ["data: [DONE]", ""]
    frames = [json.loads(record.removeprefix("data: ")) for record in records[:-2]]
    assert all(frame["model"] == model for frame in frames)
    assert len({frame["id"] for frame in frames}) == 1
    choices = [frame["choices"][0] for frame in frames]
    assert all(choice["index"] == 0 for choice in choices)
    assert choices[-1] == {"index": 0, "delta": {}, "finish_reason": "stop"}
    assert all(choice["finish_reason"] is None for choice in choices[:-1])
    assert tuple(choice["delta"]["content"] for choice in choices[:-1]) == expected


def events(trace):
    # A reader can run while another thread appends the current line.
    return [json.loads(line) for line in trace.read_bytes().splitlines(keepends=True)
            if line.endswith(b"\n")]


def wait_for(trace, predicate):
    deadline = time.monotonic() + 5
    while True:
        rows = events(trace)
        if predicate(rows):
            return rows
        assert time.monotonic() < deadline, "missing trace event"
        time.sleep(0.01)


def new_connection(port):
    return http.client.HTTPConnection("127.0.0.1", port, timeout=10)


def check_trace(rows, scripts, roots, manifest_digest):
    assert rows[0]["event"] == "start" and rows[0]["manifestSha256"] == manifest_digest
    assert [row["sequence"] for row in rows] == list(range(1, len(rows) + 1))
    times = [row["monotonicNs"] for row in rows]
    assert times == sorted(times)
    for model, expected in scripts.items():
        matching = [row for row in rows if row.get("model") == model]
        assert matching and all(row["workRoot"] == roots[model] for row in matching)
        assert [row["part"] for row in matching if row["event"] == "chunk"] == list(range(len(expected)))
        assert [row["event"] for row in matching] == (
            ["admitted", "ready", "released"] + ["chunk"] * len(expected) + ["terminal", "closed"]
        )
        assert matching[-1]["outcome"] == "completed"
    assert "unrecorded-" not in json.dumps(rows)


def verify_single(inputs, digest, scripts, roots):
    delay_ms = 25
    with fixture(inputs, digest, delay_ms=delay_ms) as (port, trace, _):
        connection = new_connection(port)
        try:
            connection.request("GET", "/v1/models")
            discovery = connection.getresponse()
            assert discovery.status == 200
            models = json.load(discovery)["data"]
            assert [item["id"] for item in models] == list(scripts)
            assert all(item["output_modalities"] == ["text"] for item in models)
            for path in ("/invalid", "/v1/models?route=unknown"):
                connection.request("GET", path)
                response = connection.getresponse()
                assert response.status == 404
                assert json.load(response)["error"]["message"] == "Unknown fixture route."
            response = post(connection, "unknown-model")
            assert response.status == 404
            assert json.load(response)["error"]["message"] == "Unknown fixture model."
            # An over-limit Content-Length is refused before waiting for the body.
            connection.request("POST", "/v1/chat/completions",
                               headers={"Content-Length": str(MAX_BODY + 1)})
            response = connection.getresponse()
            assert response.status == 413
            response.read()
            first, expected = next(iter(scripts.items()))
            verify_response(post(connection, first), first, expected)
        finally:
            connection.close()
        rows = wait_for(trace, lambda rows: rows[-1]["event"] == "closed")
        check_trace(rows, {first: expected}, roots, digest)
        chunks = [row["monotonicNs"] for row in rows if row["event"] == "chunk"]
        # The timestamp follows the socket write. Allow small per-write and timer jitter,
        # with no tight upper bound on a host whose scheduler can delay either handler.
        minimum_ns = (delay_ms - 3) * 1_000_000
        assert all(end - start >= minimum_ns for start, end in zip(chunks, chunks[1:]))


def verify_concurrent(inputs, digest, scripts, roots):
    with fixture(inputs, digest, hold=True) as (port, trace, gate):
        held = []
        try:
            for model in scripts:
                connection = new_connection(port)
                held.append((connection, post(connection, model), model))
            rows = wait_for(trace, lambda rows: sum(row["event"] == "ready" for row in rows) == 20)
            assert rows[-1]["active"] == 20
            assert all(row["event"] not in ("released", "chunk", "terminal") for row in rows)
            rejected = new_connection(port)
            try:
                response = post(rejected, next(iter(scripts)))
                assert response.status == 503
                response.read()
            finally:
                rejected.close()
            gate.touch(exist_ok=False)
            for _, response, model in held:
                verify_response(response, model, scripts[model])
        finally:
            for connection, response, _ in held:
                response.close()
                connection.close()
        rows = wait_for(trace, lambda rows: sum(row["event"] == "closed" for row in rows) == 20)
        assert rows[-1]["active"] == 0
        check_trace(rows, scripts, roots, digest)


def verify_disconnect(inputs, digest, scripts):
    with fixture(inputs, digest, hold=True) as (port, trace, _):
        connection = new_connection(port)
        # Close both owners of the socket while the server waits for the release.
        with post(connection, next(iter(scripts))) as response:
            assert response.status == 200
        connection.close()
        rows = wait_for(trace, lambda rows: rows[-1]["event"] == "closed")
        assert [row["event"] for row in rows] == ["start", "admitted", "ready", "disconnect", "closed"]
        assert rows[-1]["outcome"] == "disconnected" and rows[-1]["active"] == 0



def verify_tamper(inputs, digest):
    with tempfile.TemporaryDirectory(prefix="dw-stream-tamper-") as temporary:
        copy = Path(temporary)
        for name in ("manifest.json", "manifest.sha256", "W03/streams.json",
                     "W09/roots.json", "W09/streams.json"):
            target = copy / name
            target.parent.mkdir(exist_ok=True)
            shutil.copyfile(inputs / name, target)
        for name in ("W03/streams.json", "W09/streams.json"):
            target = copy / name
            target.write_bytes(target.read_bytes() + b" ")
            try:
                frozen_inputs(copy, digest)
            except ValueError as error:
                assert str(error) == f"frozen input changed: {name}"
            else:
                raise AssertionError(f"accepted tampered {name}")
            shutil.copyfile(inputs / name, target)


def verify_trace_failure(scripts, roots):
    class BrokenTrace:
        def write(self, _):
            raise OSError("unreported underlying path detail")

    with Fixture(SimpleNamespace(port=0), scripts, roots, BrokenTrace()) as server:
        model = next(iter(scripts))
        try:
            server.admit(model)
        except OSError as error:
            assert str(error) == "fixture trace write failed"
        else:
            raise AssertionError("fixture admitted a stream without an audit")
        assert server.active == 0 and server.trace_failed.is_set()
        assert server.admit(model) is None
        try:
            server.service_actions()
        except OSError as error:
            assert str(error) == "fixture trace write failed"
        else:
            raise AssertionError("fixture did not fail after losing its trace")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--manifest-sha256", required=True)
    args = parser.parse_args()
    scripts, roots = frozen_inputs(args.directory, args.manifest_sha256)
    verify_tamper(args.directory, args.manifest_sha256)
    verify_trace_failure(scripts, roots)
    verify_single(args.directory, args.manifest_sha256, scripts, roots)
    verify_concurrent(args.directory, args.manifest_sha256, scripts, roots)
    verify_disconnect(args.directory, args.manifest_sha256, scripts)
    print("Verified frozen input tampering, discovery, refusals, exact single-stream and 20-stream responses, held concurrency, configured pacing, and disconnect")


if __name__ == "__main__":
    main()
