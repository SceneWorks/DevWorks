"""Client for the operator's exact-run Windows Security log witness."""
import json
import os
from pathlib import Path
import re
import secrets
import stat
import time


RESPONSE_TIMEOUT_SECONDS = 30


def physical_directory(path):
    if not path.is_absolute():
        raise ValueError("the Windows audit witness needs an absolute directory")
    for parent in (path, *path.parents):
        info = parent.lstat()
        if not stat.S_ISDIR(info.st_mode) or (
            getattr(info, "st_file_attributes", 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT
        ):
            raise ValueError("the Windows audit witness needs physical directories")
    return path


class AuditWitness:
    def __init__(self, config):
        if set(config) != {"directory", "session"} or not re.fullmatch(r"[a-f0-9]{32}", config["session"]):
            raise ValueError("invalid exact-run Windows audit witness configuration")
        root = physical_directory(Path(config["directory"]))
        self.requests = physical_directory(root / "requests")
        self.response = physical_directory(root / "responses") / "response.json"
        self.session = config["session"]
        previous = self.read_response(time.monotonic() + RESPONSE_TIMEOUT_SECONDS)
        self.sequence = previous["sequence"] if previous else 0

    def read_response(self, deadline):
        while True:
            try:
                file = self.response.open("rb")
                break
            except FileNotFoundError:
                return None
            except PermissionError:
                # Windows can temporarily deny opens while the operator replaces the response.
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise
                time.sleep(min(0.1, remaining))
                if time.monotonic() >= deadline:
                    raise
        with file:
            payload = file.read(262145)
        if len(payload) > 262144:
            raise ValueError("the Windows audit witness response exceeded its limit")
        response = json.loads(payload)
        if (set(response) != {"session", "sequence", "nonce", "kind", "result"}
                or response["session"] != self.session or type(response["sequence"]) is not int
                or response["sequence"] <= 0 or not re.fullmatch(r"[a-f0-9]{32}", response["nonce"])
                or not isinstance(response["result"], dict)):
            raise ValueError("invalid Windows audit witness response")
        return response

    def request(self, kind, arguments):
        self.sequence += 1
        nonce = secrets.token_hex(16)
        request = {"session": self.session, "sequence": self.sequence, "nonce": nonce,
                   "kind": kind, **arguments}
        pending = self.requests / "pending.json"
        deadline = time.monotonic() + RESPONSE_TIMEOUT_SECONDS
        with pending.open("x", encoding="utf-8") as file:
            json.dump(request, file, separators=(",", ":"))
        try:
            while True:
                try:
                    os.replace(pending, self.requests / "request.json")
                    break
                except PermissionError:
                    if time.monotonic() >= deadline:
                        raise
                    time.sleep(0.1)
        finally:
            pending.unlink(missing_ok=True)
        while time.monotonic() < deadline:
            response = self.read_response(deadline)
            if response and response["sequence"] >= self.sequence:
                if (response["sequence"], response["nonce"], response["kind"]) != (self.sequence, nonce, kind):
                    raise ValueError("the Windows audit witness did not answer this request")
                return response["result"]
            time.sleep(0.1)
        raise ValueError("the Windows audit witness did not answer within 30 seconds")
