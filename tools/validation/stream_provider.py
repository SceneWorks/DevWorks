#!/usr/bin/env python3
"""Serve the frozen W03/W09 streams on an IPv4 loopback CompatibleChat endpoint."""
import argparse
import hashlib
import json
import re
import select
import socket
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from prepare_workloads import (
    FORMAT,
    GENERATOR,
    MANIFEST,
    MANIFEST_DIGEST,
    SEED,
    SPEC,
    case_specifications,
    verify_sources,
)


STREAM_COUNT = 20
MAX_CONNECTIONS = 32
MAX_BODY = 1024 * 1024
MAX_MANIFEST = 8 * 1024 * 1024
MAX_SCRIPT = 64 * 1024
SOCKET_TIMEOUT = 5
REQUEST_TIMEOUT = 10
MAX_STREAMS_PER_RUN = 400


def load_bytes(path, limit):
    with path.open("rb") as source:
        value = source.read(limit + 1)
    if len(value) > limit:
        raise ValueError(f"{path.name} exceeds its input bound")
    return value


def frozen_inputs(directory, expected_digest):
    directory = directory.resolve(strict=True)
    payload = load_bytes(directory / MANIFEST, MAX_MANIFEST)
    digest = hashlib.sha256(payload).hexdigest()
    retained = load_bytes(directory / MANIFEST_DIGEST, 128).decode("ascii").strip()
    if digest != expected_digest or digest != retained:
        raise ValueError("manifest digest mismatch")
    manifest = json.loads(payload)
    specifications = case_specifications()
    if (manifest["format"] != FORMAT or manifest["seed"] != SEED
            or manifest["scale"] not in ("preflight", "full")
            or manifest["evidenceState"] != "inputs only"
            or [row["adopted"] for row in manifest["cases"]] != specifications["workloads"]
            or [row["id"] for row in manifest["cases"]]
            != [row["id"] for row in specifications["workloads"]]
            or manifest["measurementPolicy"] != specifications["measurementPolicy"]):
        raise ValueError("incorrect workload manifest")
    verify_sources("generator", manifest["generatorSources"], [GENERATOR, SPEC])

    def read_input(relative):
        path = directory / relative
        if path.resolve(strict=True) != path or not path.is_file():
            raise ValueError(f"expected a regular frozen file: {relative}")
        data = load_bytes(path, MAX_SCRIPT)
        record = {"bytes": len(data), "sha256": hashlib.sha256(data).hexdigest()}
        if manifest["files"].get(relative) != record:
            raise ValueError(f"frozen input changed: {relative}")
        return json.loads(data)

    stream_ids = [f"scripted-stream-{index}" for index in range(STREAM_COUNT)]
    rows = read_input("W03/streams.json")
    if [row["id"] for row in rows] != stream_ids:
        raise ValueError("incorrect W03 stream identities")
    scripts = {}
    for row in rows:
        parts = row["parts"]
        if (not isinstance(parts, list) or not 1 <= len(parts) <= 64
                or any(type(part["sequence"]) is not int or part["sequence"] != index
                       or not isinstance(part["text"], str) or not part["text"]
                       or len(part["text"].encode("utf-8")) > 4096
                       for index, part in enumerate(parts))):
            raise ValueError("incorrect W03 stream parts")
        scripts[row["id"]] = tuple(part["text"] for part in parts)

    roots = read_input("W09/roots.json")
    root_ids = [row["id"] for row in roots]
    bindings = read_input("W09/streams.json")
    if (len(root_ids) != 10 or len(set(root_ids)) != 10
            or any(not re.fullmatch(r"w09-root-[0-9]", root) for root in root_ids)
            or bindings["script"] != "../W03/streams.json"
            or [row["id"] for row in bindings["bindings"]] != stream_ids
            or any(row["workRoot"] != root_ids[index % len(root_ids)]
                   for index, row in enumerate(bindings["bindings"]))):
        raise ValueError("incorrect W09 stream bindings")
    return scripts, {row["id"]: row["workRoot"] for row in bindings["bindings"]}


class Fixture(ThreadingHTTPServer):
    daemon_threads = False
    request_queue_size = MAX_CONNECTIONS

    def __init__(self, args, scripts, roots, trace):
        super().__init__(("127.0.0.1", args.port), Handler)
        self.args = args
        self.scripts = scripts
        self.roots = roots
        self.trace = trace
        self.lock = threading.Lock()
        self.connections = threading.BoundedSemaphore(MAX_CONNECTIONS)
        self.active = 0
        self.requests = 0
        self.sequence = 0
        self.stopping = threading.Event()
        self.trace_failed = threading.Event()

    def record_locked(self, event, **fields):
        self.sequence += 1
        row = dict(event=event, sequence=self.sequence, monotonicNs=time.monotonic_ns(),
                   unixNs=time.time_ns(), active=self.active, **fields)
        if self.trace_failed.is_set():
            raise OSError("fixture trace write failed")
        try:
            print(json.dumps(row, separators=(",", ":")), file=self.trace, flush=True)
        except OSError:
            self.trace_failed.set()
            self.stopping.set()
            raise OSError("fixture trace write failed") from None

    def service_actions(self):
        if self.trace_failed.is_set():
            raise OSError("fixture trace write failed")

    def record(self, event, **fields):
        with self.lock:
            self.record_locked(event, **fields)

    def admit(self, model):
        with self.lock:
            if (self.stopping.is_set() or self.active >= STREAM_COUNT
                    or self.requests >= MAX_STREAMS_PER_RUN):
                return None
            self.active += 1
            self.requests += 1
            fields = dict(request=self.requests, model=model, workRoot=self.roots[model])
            try:
                self.record_locked("admitted", **fields)
            except OSError:
                self.active -= 1
                raise
            return fields

    def settle(self, fields, outcome):
        with self.lock:
            self.active -= 1
            if not self.trace_failed.is_set():
                self.record_locked("closed", outcome=outcome, **fields)

    def process_request(self, request, client_address):
        request.settimeout(SOCKET_TIMEOUT)
        if not self.connections.acquire(blocking=False):
            try:
                request.settimeout(0.05)
                request.sendall(b"HTTP/1.1 503 Service Unavailable\r\n"
                                b"Connection: close\r\nContent-Length: 0\r\n\r\n")
            except OSError:
                pass
            self.shutdown_request(request)
            return
        try:
            super().process_request(request, client_address)
        except BaseException:
            self.connections.release()
            raise

    def process_request_thread(self, request, client_address):
        try:
            super().process_request_thread(request, client_address)
        finally:
            self.connections.release()

    def handle_error(self, request, client_address):
        # An unsolicited parse or transport error must not emit request details.
        return


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def setup(self):
        super().setup()
        self.request_deadline = threading.Timer(REQUEST_TIMEOUT, self.expire_request)
        self.request_deadline.daemon = True
        self.request_deadline.start()

    def expire_request(self):
        try:
            self.connection.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass

    def finish(self):
        self.request_deadline.cancel()
        super().finish()

    def log_message(self, format, *args):
        pass

    def send_error(self, code, message=None, explain=None):
        self.refuse(code, self.responses[code][0])

    def refuse(self, code, message):
        self.reply(code, {"error": {"message": message}})

    def handle_expect_100(self):
        self.send_error(417)
        return False

    def headers_for(self, code, media_type, length=None):
        self.close_connection = True
        self.send_response(code)
        self.send_header("Content-Type", media_type)
        self.send_header("Cache-Control", "no-store")
        self.send_header("Connection", "close")
        if length is not None:
            self.send_header("Content-Length", str(length))
        self.end_headers()

    def reply(self, code, value):
        body = json.dumps(value, separators=(",", ":")).encode("utf-8")
        self.headers_for(code, "application/json", len(body))
        if self.command != "HEAD":
            self.wfile.write(body)

    def do_GET(self):
        if self.server.stopping.is_set():
            self.send_error(503)
            return
        if self.path != "/v1/models":
            self.refuse(404, "Unknown fixture route.")
            return
        self.reply(200, {"object": "list", "data": [
            {"id": model, "object": "model", "created": 0, "owned_by": "devworks-fixture",
             "output_modalities": ["text"]}
            for model in self.server.scripts
        ]})

    def do_POST(self):
        if self.server.args.protected_routing_trace:
            self.server.record("chat_request_received")
        if self.path != "/v1/chat/completions":
            self.refuse(404, "Unknown fixture route.")
            return
        lengths = self.headers.get_all("Content-Length", [])
        if self.headers.get("Transfer-Encoding") is not None or len(lengths) != 1:
            self.send_error(400)
            return
        raw_length = lengths[0]
        if not re.fullmatch(r"[0-9]{1,12}", raw_length):
            self.send_error(400)
            return
        length = int(raw_length)
        if length > MAX_BODY:
            self.send_error(413)
            return
        try:
            body = self.rfile.read(length)
            request = json.loads(body) if len(body) == length else None
        except (ValueError, RecursionError, UnicodeError):
            request = None
        except TimeoutError:
            self.send_error(408)
            return
        if not isinstance(request, dict) or request.get("stream") is not True:
            self.send_error(400)
            return
        self.request_deadline.cancel()
        model = request.get("model")
        del request, body
        if not isinstance(model, str) or model not in self.server.scripts:
            self.refuse(404, "Unknown fixture model.")
            return
        try:
            fields = self.server.admit(model)
        except OSError:
            fields = None
        if fields is None:
            self.send_error(503)
            return
        self.stream(fields)

    def write_event(self, value):
        self.wfile.write(b"data: " + value + b"\n\n")
        self.wfile.flush()

    def check_peer(self, wait):
        if self.server.stopping.is_set():
            raise InterruptedError
        if select.select([self.connection], [], [], wait)[0]:
            if self.connection.recv(1, socket.MSG_PEEK):
                raise ValueError("unexpected input during response")
            raise ConnectionError

    def stream(self, fields):
        args = self.server.args
        outcome = "interrupted"
        try:
            self.headers_for(200, "text/event-stream")
            self.wfile.flush()
            self.server.record("ready", **fields)
            deadline = time.monotonic() + args.hold_timeout
            while args.release_file is not None and not args.release_file.is_file():
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    outcome = "release_timeout"
                    self.server.record("release_timeout", **fields)
                    return
                self.check_peer(min(remaining, 0.025))
            self.server.record("released", **fields)
            model = fields["model"]
            parts = self.server.scripts[model]
            for index, part in enumerate(parts):
                self.check_peer(args.chunk_delay_ms / 1000 if index else 0)
                self.chunk(fields, {"content": part}, None)
                self.server.record("chunk", part=index, **fields)
            usage = None
            metering = {}
            if args.protected_routing_trace:
                # This is the synthetic remote fixture's reported usage. Local measurements come from the runtime.
                usage = {"prompt_tokens": 12, "completion_tokens": len(parts), "total_tokens": 12 + len(parts)}
                metering = {"promptTokens": usage["prompt_tokens"], "completionTokens": usage["completion_tokens"]}
            self.chunk(fields, {}, "stop", usage)
            self.write_event(b"[DONE]")
            self.server.record("terminal", **fields, **metering)
            outcome = "completed"
        except InterruptedError:
            pass
        except ValueError:
            outcome = "unexpected_input"
            self.server.record("unexpected_input", **fields)
        except OSError:
            if not self.server.trace_failed.is_set():
                outcome = "disconnected"
                self.server.record("disconnect", **fields)
        finally:
            self.server.settle(fields, outcome)

    def chunk(self, fields, delta, finish_reason, usage=None):
        frame = {
            "id": f"dw496-{fields['request']}",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": fields["model"],
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
        }
        if usage is not None:
            frame["usage"] = usage
        self.write_event(json.dumps(frame, separators=(",", ":")).encode("utf-8"))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--manifest-sha256", required=True)
    parser.add_argument("--trace", required=True, type=Path)
    parser.add_argument("--protected-routing-trace", action="store_true",
                        help="Record a hashed loopback destination and all completion POSTs for DW-472")
    parser.add_argument("--port", type=int, default=0)
    parser.add_argument("--release-file", type=Path)
    parser.add_argument("--hold-timeout", type=int, default=30)
    parser.add_argument("--chunk-delay-ms", type=int, default=10)
    args = parser.parse_args()
    if not 0 <= args.port <= 65535 or not 1 <= args.hold_timeout <= 120:
        parser.error("port must be 0–65535 and hold timeout must be 1–120 seconds")
    if not 0 <= args.chunk_delay_ms <= 1000:
        parser.error("chunk delay must be 0–1000 ms")
    if args.release_file is not None and args.release_file.exists():
        parser.error("release file must be absent at startup")
    try:
        scripts, roots = frozen_inputs(args.directory, args.manifest_sha256)
        with args.trace.open("x", encoding="utf-8") as trace:
            with Fixture(args, scripts, roots, trace) as server:
                endpoint = f"http://127.0.0.1:{server.server_port}/v1"
                destination = ({"endpointSha256": hashlib.sha256(endpoint.encode("ascii")).hexdigest(),
                                "protectedRouting": True} if args.protected_routing_trace else {"endpoint": endpoint})
                server.record("start", **destination, manifestSha256=args.manifest_sha256)
                print(endpoint, flush=True)
                try:
                    server.serve_forever()
                except KeyboardInterrupt:
                    pass
                finally:
                    server.stopping.set()
            if args.protected_routing_trace:
                server.record("stop")
    except (OSError, ValueError, KeyError, TypeError) as error:
        parser.exit(1, f"{parser.prog}: {error}\n")


if __name__ == "__main__":
    main()
