"""Backend stand-in for the parity check: the internal API notification-service calls.

GET  /internal/v1/jwks.json           keys from /data/jwks.json
GET  /internal/v1/webhooks/export     /data/export.json, or 404 when it does not exist
GET  /internal/v1/events              the in-memory feed (after, limit, types)
POST /stub/events                     appends events, one JSON object per line (kept as raw text,
                                      so decimals such as 40.00 reach the services unchanged)
GET  /stub/requests                   every internal-API request seen (path and headers)
POST /stub/reset                      clears the feed and the request log

Standard library only, so it runs on python:3-alpine.
"""

import json
import os
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse

DATA = os.environ.get("STUB_DATA", "/data")
LOCK = threading.Lock()
EVENTS = []
REQUESTS = []


def read(name):
    path = os.path.join(DATA, name)
    if not os.path.exists(path):
        return None
    with open(path, "rb") as handle:
        return handle.read()


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def reply(self, status, body=b"", content_type="application/json"):
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        url = urlparse(self.path)
        if url.path.startswith("/internal/"):
            with LOCK:
                REQUESTS.append({"path": self.path, "headers": dict(self.headers.items())})
        if url.path == "/internal/v1/jwks.json":
            return self.reply(200, read("jwks.json") or b'{"keys":[]}')
        if url.path == "/internal/v1/webhooks/export":
            body = read("export.json")
            if body is None:
                return self.reply(404, b'{"message":"Not found"}')
            return self.reply(200, body)
        if url.path == "/internal/v1/events":
            query = parse_qs(url.query)
            after = int(query.get("after", ["0"])[0])
            limit = int(query.get("limit", ["100"])[0])
            types = set(",".join(query.get("types", [""])).split(","))
            with LOCK:
                later = [e for e in EVENTS if e[0] > after]
            matching = [e for e in later if e[1] in types]
            page = matching[:limit]
            next_cursor = page[-1][0] if len(page) == limit else (later[-1][0] if later else after)
            body = '{"events":[%s],"nextCursor":%d,"hasMore":%s}' % (
                ",".join(e[2] for e in page), next_cursor, "true" if len(matching) > limit else "false")
            return self.reply(200, body.encode())
        if url.path == "/stub/requests":
            with LOCK:
                return self.reply(200, json.dumps(REQUESTS).encode())
        return self.reply(404, b'{"message":"Not found"}')

    def do_POST(self):
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length) if length else b""
        if self.path == "/stub/events":
            with LOCK:
                for line in body.decode().splitlines():
                    if line.strip():
                        event = json.loads(line)
                        EVENTS.append((event["sequence"], event["type"], line.strip()))
            return self.reply(204)
        if self.path == "/stub/reset":
            with LOCK:
                EVENTS.clear()
                REQUESTS.clear()
            return self.reply(204)
        return self.reply(404, b'{"message":"Not found"}')


if __name__ == "__main__":
    ThreadingHTTPServer(("0.0.0.0", 4001), Handler).serve_forever()
