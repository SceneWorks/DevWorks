"""Pure validation and the local control responder for the Windows native campaign."""
from collections import deque
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, HTTPServer
from ipaddress import ip_address, ip_network
from pathlib import Path
import re
import stat
import threading
import time

NEGATIVE_HOST = "192.0.2.1"  # TEST-NET-1; deliberately exercise non-loopback WFP blocking.
NEGATIVE_PORT = 54432
NEGATIVE_URL = f"http://{NEGATIVE_HOST}:{NEGATIVE_PORT}/v1"
TABLE_SHARD = re.compile(r"ngram-table-\d{5}-of-\d{5}\.safetensors\Z")


def check(condition, message):
    if not condition:
        raise ValueError(message)


def ranges(addresses):
    result = {4: [], 6: []}
    for entry in addresses:
        if "-" in entry:
            lower, upper = (ip_address(value.strip()) for value in entry.split("-", 1))
        else:
            network = ip_network(entry, strict=False)
            lower, upper = network.network_address, network.broadcast_address
        check(lower.version == upper.version and int(lower) <= int(upper), "invalid firewall address range")
        result[lower.version].append((int(lower), int(upper)))
    for version in result:
        merged = []
        for low, high in sorted(result[version]):
            if merged and low <= merged[-1][1] + 1:
                merged[-1] = (merged[-1][0], max(high, merged[-1][1]))
            else:
                merged.append((low, high))
        result[version] = merged
    return result


def verify_addresses(addresses):
    check(ranges(addresses) == ranges([
        "0.0.0.0-126.255.255.255", "128.0.0.0-255.255.255.255",
        "::/128", "::2-ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
    ]), "the native firewall rule must cover all non-loopback IPv4 and IPv6 addresses")


def is_loopback(address):
    ip = ip_address(address)
    return (getattr(ip, "ipv4_mapped", None) or ip).is_loopback


def verify_audit(events, positive_port, hits=(), positive_record=None):
    permitted = [event for event in events if event["id"] == 5156]
    check(not any(not is_loopback(event["address"]) for event in permitted),
          "Windows permitted non-loopback egress from the exact installed proof process")
    allowed_loopback = next((event["record"] for event in permitted
                             if event["address"] == "127.0.0.1" and event["port"] == positive_port
                             and (event["record"] == positive_record or any(
                                 event["sourcePort"] == source_port and event["atMs"] <= accepted_ms
                                 for source_port, accepted_ms in hits))), None)
    blocked_control = any(event["id"] == 5157 and event["address"] == NEGATIVE_HOST
                          and event["port"] == NEGATIVE_PORT for event in events)
    return allowed_loopback if blocked_control else None


@contextmanager
def control_responder():
    hits = deque(maxlen=64)
    hit_lock = threading.Lock()

    def fresh_hits(started):
        with hit_lock:
            return tuple(hit for hit in hits if hit[1] >= started)

    class Endpoint(BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path == "/v1/models":
                body = b'{"object":"list","data":[{"id":"dw472-egress-control","object":"model"}]}'
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                with hit_lock:
                    hits.append((self.client_address[1], self.server.accepted_ms))
            else:
                self.send_error(404)

        def log_message(self, *_):
            pass

    class BoundedServer(HTTPServer):
        def get_request(self):
            client, address = super().get_request()
            self.accepted_ms = time.time_ns() // 1_000_000
            client.settimeout(2)
            return client, address

    with BoundedServer(("127.0.0.1", 0), Endpoint) as server:
        server.timeout = 0.2
        stopped = threading.Event()

        def serve():
            while not stopped.is_set():
                server.handle_request()

        thread = threading.Thread(target=serve, daemon=True)
        thread.start()
        try:
            yield server.server_port, fresh_hits
        finally:
            stopped.set()
            thread.join(timeout=3)
            check(not thread.is_alive(), "loopback control did not stop")


def selected_shard(profile, identity, member):
    check(TABLE_SHARD.fullmatch(member) and re.fullmatch(r"[a-f0-9]{64}", identity),
          "select one pinned Qwen 4 position-table shard")
    profile = Path(profile)
    base = profile / "model-snapshots" / identity
    for entry in (profile, profile / "model-snapshots", base, base / member):
        info = entry.lstat()
        check(entry.resolve(strict=True) == entry.absolute() and not entry.is_symlink() and
              not (getattr(info, "st_file_attributes", 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT),
              "refusing a linked or redirected managed snapshot component")
    shard = base / member
    info = shard.stat()
    check(shard.is_file() and info.st_nlink == 1, "refusing to disturb a shared model file")
    return shard
