#!/usr/bin/env python3
"""Parity check: the Java and the Rust notification-service, side by side.

Starts scripts/parity/compose.yml (project notification-rs-check, ports 16000-16999), sends the
same requests to both services, normalises what legitimately differs (generated ids, timestamps,
secrets, inbox tokens, signatures, durations) and diffs status, the relevant headers and the JSON
bodies, field order included. Then it publishes the same feed events to both and compares the
deliveries, inbox requests and emails, the requests they made to the backend, the database schema
and Flyway history, and finally swaps the databases (Rust on the Java database and Java on the
Rust one) to prove the two images can replace each other.

  JAVA_IMAGE=slawekradzyminski/notification-service:1.1.1@sha256:... \\
  RUST_IMAGE=notification-service-rs:local python3 scripts/parity/run.py [--keep]

  MODE=broker ...   events from Artemis (one address per service) and emails to the broker

Exit status 0 when nothing differs except the entries listed in ALLOWED (deliberate differences,
see PORTING.md).
"""

import base64
import hashlib
import hmac
import json
import os
import re
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid

HERE = os.path.dirname(os.path.abspath(__file__))
COMPOSE = ["docker", "compose", "-f", os.path.join(HERE, "compose.yml")]
MODE = os.environ.get("MODE", "feed")
BASES = {"java": "http://127.0.0.1:16005", "rust": "http://127.0.0.1:16006"}
STUB = "http://127.0.0.1:16001"
KID = "parity-key"
KEEP = "--keep" in sys.argv

# Differences that are deliberate (PORTING.md, "Deliberate differences"): step name -> reason.
ALLOWED = {
    "api-docs.yaml": "YAML layout differs (springdoc folds long lines); the content is the JSON document",
}
if MODE == "broker":
    # Java 1.1.1's broker listener reads events with the default mapper and loses decimal scale
    # (40.00 -> 40.0); Rust keeps the backend's bytes, as Java's feed mode and contract do.
    for step in ("inbox-requests-after-events", "imported-inbox-requests", "deliveries-after-events"):
        ALLOWED[step] = "Java broker mode writes 40.00 as 40.0 in webhook bodies; Rust keeps exact decimals"

failures = []
notes = []
results = []


def sh(command, check=True, env=None, capture=True):
    merged = dict(os.environ)
    merged.update(env or {})
    result = subprocess.run(command, env=merged, text=True, capture_output=capture)
    if check and result.returncode != 0:
        raise SystemExit(f"command failed: {' '.join(command)}\n{result.stdout}\n{result.stderr}")
    return result.stdout


def b64url(data):
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


class Keys:
    def __init__(self, directory):
        self.key = os.path.join(directory, "key.pem")
        sh(["openssl", "genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048", "-out", self.key])
        modulus = sh(["openssl", "rsa", "-in", self.key, "-noout", "-modulus"]).strip().split("=", 1)[1]
        self.jwks = {"keys": [{"kty": "RSA", "use": "sig", "alg": "RS256", "kid": KID,
                               "n": b64url(bytes.fromhex(modulus)), "e": b64url(bytes.fromhex("010001"))}]}

    def token(self, subject, role, kid=KID, expires_in=600, alg="RS256"):
        now = int(time.time())
        header = b64url(json.dumps({"alg": alg, "kid": kid}).encode())
        claims = {"sub": subject, "auth": [{"authority": role}], "iat": now, "exp": now + expires_in}
        payload = b64url(json.dumps(claims).encode())
        signing_input = f"{header}.{payload}".encode()
        signature = subprocess.run(["openssl", "dgst", "-sha256", "-sign", self.key, "-binary"],
                                   input=signing_input, capture_output=True, check=True).stdout
        return f"{header}.{payload}.{b64url(signature)}"


def request(side, method, path, token=None, body=None, headers=None, raw=None):
    url = BASES[side] + path
    data = raw if raw is not None else (json.dumps(body).encode() if body is not None else None)
    all_headers = dict(headers or {})
    if body is not None and "Content-Type" not in all_headers:
        all_headers["Content-Type"] = "application/json"
    if token:
        all_headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(url, data=data, method=method, headers=all_headers)
    try:
        with urllib.request.urlopen(req, timeout=20) as response:
            return response.status, dict(response.headers.items()), response.read()
    except urllib.error.HTTPError as error:
        return error.code, dict(error.headers.items()), error.read()


UUID_RE = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
TS_RE = re.compile(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?Z")
SECRET_RE = re.compile(r"whsec_[A-Za-z0-9_-]{43}")
TOKEN_RE = re.compile(r"^[A-Za-z0-9_-]{32}$")
SIG_RE = re.compile(r"t=\d+,v1=[0-9a-f]{64}")
TRACEPARENT_RE = re.compile(r"00-[0-9a-f]{32}-[0-9a-f]{16}-0[01]")


def normalise_text(text, tokens):
    for value, name in tokens.items():
        text = text.replace(value, name)
    # Each container answers on its own published port.
    text = re.sub(r"127\.0\.0\.1:1600[56]", "<host>", text)
    text = SIG_RE.sub("<signature>", text)
    text = TRACEPARENT_RE.sub("<traceparent>", text)
    text = SECRET_RE.sub("<secret>", text)
    text = UUID_RE.sub("<uuid>", text)
    text = TS_RE.sub("<ts>", text)
    return text


def normalise(value, tokens):
    """JSON with order kept as lists of pairs; volatile values replaced."""
    if isinstance(value, list) and value and all(isinstance(p, tuple) for p in value):
        out = []
        # Inbox request ids come from one sequence shared by all inboxes; concurrent deliveries
        # to two inboxes take them in either order, so only their order within a list counts.
        inbox_request = any(key == "receivedAt" for key, _ in value)
        for key, item in value:
            if inbox_request and key == "id":
                item = "<n>"
            if key in ("durationMs",) and isinstance(item, int):
                item = "<n>"
            elif key == "token" and isinstance(item, str) and TOKEN_RE.match(item):
                item = tokens.get(item, "<token>")
            elif key == "timestamp" and isinstance(item, str):
                item = "<ts>"
            out.append((key, normalise(item, tokens)))
        return out
    if isinstance(value, list):
        return [normalise(item, tokens) for item in value]
    if isinstance(value, str):
        return normalise_text(value, tokens)
    return value


def parse(body):
    if not body:
        return None
    try:
        return json.loads(body, object_pairs_hook=lambda pairs: [tuple(p) for p in pairs])
    except ValueError:
        return body.decode(errors="replace")


HEADERS = ["Content-Type", "Allow"]


class Side:
    def __init__(self, name):
        self.name = name
        self.vars = {}
        self.tokens = {}


SIDES = {"java": Side("java"), "rust": Side("rust")}


def compare(step, method, path, token=None, body=None, headers=None, raw=None, check_body=True,
            expect=None):
    seen = {}
    for name, side in SIDES.items():
        resolved = path.format(**side.vars)
        status, response_headers, content = request(name, method, resolved, token, body, headers, raw)
        lower = {k.lower(): v for k, v in response_headers.items()}
        picked = {h: lower.get(h.lower()) for h in HEADERS}
        if "x-request-id" not in lower:
            picked["X-Request-Id"] = "missing"
        parsed = parse(content)
        seen[name] = {"status": status, "headers": picked,
                      "body": normalise(parsed, side.tokens) if check_body else "<skipped>",
                      "raw": parsed}
    java, rust = seen["java"], seen["rust"]
    same = (java["status"], java["headers"], java["body"]) == (rust["status"], rust["headers"], rust["body"])
    if expect is not None and java["status"] != expect:
        notes.append(f"{step}: Java answered {java['status']}, the step expected {expect}")
    results.append((step, same))
    if not same:
        if step in ALLOWED:
            notes.append(f"{step}: allowed difference ({ALLOWED[step]})")
        else:
            failures.append(step)
            print(f"DIFF {step}: {method} {path}")
            for key in ("status", "headers", "body"):
                if java[key] != rust[key]:
                    print(f"  java {key}: {json.dumps(java[key])[:1500]}")
                    print(f"  rust {key}: {json.dumps(rust[key])[:1500]}")
    else:
        print(f"same {step} ({java['status']})")
    return seen


def to_dict(pairs):
    if isinstance(pairs, list) and pairs and all(isinstance(p, tuple) for p in pairs):
        return {k: to_dict(v) for k, v in pairs}
    if isinstance(pairs, list):
        return [to_dict(p) for p in pairs]
    return pairs


def wait_healthy(name, base, seconds=120):
    deadline = time.time() + seconds
    while time.time() < deadline:
        try:
            with urllib.request.urlopen(base + "/actuator/health", timeout=3) as response:
                if response.status == 200:
                    return True
        except (urllib.error.URLError, ConnectionError, TimeoutError):
            pass
        time.sleep(1)
    raise SystemExit(f"{name} did not become healthy")


def publish(events):
    if MODE == "broker":
        for event in events:
            for address, side in (("awesome.commerce.events", "java"), ("aitesters.commerce.events", "rust")):
                properties = json.dumps([{"type": "string", "key": "type", "value": event["type"]},
                                         {"type": "string", "key": "eventId", "value": event["id"]}])
                sh(COMPOSE + ["exec", "-T", "activemq", "/var/lib/artemis-instance/bin/artemis", "producer",
                              "--user", "admin", "--password", "admin", "--protocol", "core",
                              "--destination", f"topic://{address}", "--message-count", "1",
                              "--message", event["raw"], "--properties", properties], env=ENV)
        return
    body = "\n".join(event["raw"] for event in events).encode()
    req = urllib.request.Request(STUB + "/stub/events", data=body, method="POST")
    urllib.request.urlopen(req, timeout=5).read()


def event(sequence, event_type, username, data_text, request_id=None, trace_id=None, span_id=None,
          event_id=None):
    event_id = event_id or str(uuid.uuid4())
    parts = [f'"sequence":{sequence}', f'"id":"{event_id}"', f'"type":"{event_type}"',
             '"occurredAt":"2026-11-10T12:00:00.120Z"', '"orderId":101',
             f'"username":{json.dumps(username)}', f'"data":{data_text}',
             f'"requestId":{json.dumps(request_id)}', f'"traceId":{json.dumps(trace_id)}',
             f'"spanId":{json.dumps(span_id)}']
    return {"id": event_id, "type": event_type, "raw": "{" + ",".join(parts) + "}"}


def verify_signature(side, secret, delivered):
    headers = dict(delivered["headers"])
    match = re.fullmatch(r"t=(\d+),v1=([0-9a-f]{64})", headers.get("X-Webhook-Signature", ""))
    if not match:
        failures.append(f"{side}: no signature in {headers}")
        return
    expected = hmac.new(secret.encode(), f"{match.group(1)}.{delivered['body']}".encode(), hashlib.sha256).hexdigest()
    if not hmac.compare_digest(expected, match.group(2)):
        failures.append(f"{side}: signature does not verify with the secret shown at creation")


ENV = {}


def main():
    work = tempfile.mkdtemp(prefix="notification-parity-")
    keys = Keys(work)
    os.makedirs(os.path.join(work, "data"))
    with open(os.path.join(work, "data", "jwks.json"), "w") as handle:
        json.dump(keys.jwks, handle)
    export = {"subscriptions": [{"id": 41, "username": "parity-client", "url": "inbox://parity-imported-inbox-token1",
                                 "events": ["order.created", "webhook.ping"], "secret": "whsec_imported-secret-0123456789",
                                 "active": True, "description": "imported", "createdAt": "2026-11-01T10:00:00Z",
                                 "updatedAt": "2026-11-01T10:00:00Z", "consecutiveFailures": 0}],
              "inboxes": [{"token": "parity-imported-inbox-token1", "username": "parity-client",
                           "createdAt": "2026-11-01T10:00:00Z"}]}
    with open(os.path.join(work, "data", "export.json"), "w") as handle:
        json.dump(export, handle)
    os.chmod(work, 0o755)
    for root, dirs, files in os.walk(work):
        for name in files:
            os.chmod(os.path.join(root, name), 0o644)
        for name in dirs:
            os.chmod(os.path.join(root, name), 0o755)
    ENV.update({"PARITY_DATA": os.path.join(work, "data"),
                "COMMERCE_EVENTS_PROPERTIES": os.environ.get(
                    "COMMERCE_EVENTS_PROPERTIES",
                    os.path.join(HERE, "..", "..", "..", "awesome-localstack", "artemis", "commerce-events.properties")),
                "EVENTS_TRANSPORT": "broker" if MODE == "broker" else "feed",
                "EMAIL_TRANSPORT": "jms" if MODE == "broker" else "local-outbox"})
    profiles = ["--profile", "broker"] if MODE == "broker" else []
    sh(COMPOSE + profiles + ["down", "-v", "--remove-orphans"], env=ENV, check=False)
    sh(COMPOSE + profiles + ["up", "-d", "db", "backend"] + (["activemq"] if MODE == "broker" else []), env=ENV)
    if MODE == "broker":
        sh(COMPOSE + profiles + ["up", "-d", "--wait", "activemq"], env=ENV)
    overrides = {"java": {"NOTIFICATION_SERVICE_TOKEN": "parity-java-token"},
                 "rust": {"NOTIFICATION_SERVICE_TOKEN": "parity-rust-token"}}
    override_file = os.path.join(work, "override.yml")
    with open(override_file, "w") as handle:
        handle.write("services:\n")
        for name, values in overrides.items():
            handle.write(f"  {name}:\n    environment:\n")
            for key, value in values.items():
                handle.write(f"      {key}: {value}\n")
            if MODE == "broker":
                address = "awesome.commerce.events" if name == "java" else "aitesters.commerce.events"
                handle.write(f"      EVENTS_BROKER_ADDRESS: {address}\n")
                handle.write(f"      NOTIFICATION_EMAIL_DESTINATION: email.{name}\n")
    compose = COMPOSE + ["-f", override_file] + profiles
    sh(compose + ["up", "-d", "java", "rust"], env=ENV)
    started = time.time()
    for name, base in BASES.items():
        wait_healthy(name, base)
    print(f"both healthy after {time.time() - started:.0f}s")
    try:
        scenario(keys)
        compare_databases()
        cross_check(compose, keys)
    finally:
        logs = sh(compose + ["logs", "--no-color", "java", "rust"], env=ENV, check=False)
        with open(os.path.join(work, "logs.txt"), "w") as handle:
            handle.write(logs)
        print(f"logs: {os.path.join(work, 'logs.txt')}")
        if not KEEP:
            sh(compose + ["down", "-v", "--remove-orphans"], env=ENV, check=False)
    same = sum(1 for _, ok in results if ok)
    print(f"\n{same}/{len(results)} steps identical")
    for note in notes:
        print(f"note: {note}")
    if failures:
        print("FAILED: " + ", ".join(failures))
        sys.exit(1)
    print("PARITY OK")


def scenario(keys):
    client = keys.token("parity-client", "ROLE_CLIENT")
    other = keys.token("parity-other", "ROLE_CLIENT")
    admin = keys.token("parity-admin", "ROLE_ADMIN")
    # Wait for the one-time import on both sides.
    for name in SIDES:
        for _ in range(60):
            status, _, content = request(name, "GET", "/api/v1/webhooks", client)
            if status == 200 and b'"id":41' in content:
                break
            time.sleep(1)
        else:
            failures.append(f"{name}: import did not arrive")
    for side in SIDES.values():
        side.tokens["parity-imported-inbox-token1"] = "<imported-inbox>"

    # Public endpoints, authentication and routing.
    compare("health", "GET", "/actuator/health")
    compare("health-liveness", "GET", "/actuator/health/liveness")
    compare("health-readiness", "GET", "/actuator/health/readiness")
    compare("health-unknown-group", "GET", "/actuator/health/nope")
    compare("api-docs", "GET", "/v3/api-docs", headers={"X-Forwarded-Proto": "https",
                                                           "X-Forwarded-Host": "awesome.byst.re", "X-Forwarded-Port": "443"})
    compare("api-docs-local-gateway", "GET", "/v3/api-docs", headers={"X-Forwarded-Proto": "http",
                                                                         "X-Forwarded-Host": "localhost:8081", "X-Forwarded-Port": "80"})
    compare("api-docs.yaml", "GET", "/v3/api-docs.yaml")
    compare("no-token", "GET", "/api/v1/webhooks")
    compare("no-token-unknown-path", "GET", "/nope")
    compare("unknown-path", "GET", "/nope", client)
    compare("trailing-slash", "GET", "/api/v1/webhooks/", client)
    compare("invalid-token-on-health", "GET", "/actuator/health", "not.a.token")
    compare("empty-bearer", "GET", "/api/v1/webhooks", headers={"Authorization": "Bearer "})
    compare("expired-token", "GET", "/api/v1/webhooks", keys.token("parity-client", "ROLE_CLIENT", expires_in=-60))
    compare("unknown-kid", "GET", "/api/v1/webhooks", keys.token("parity-client", "ROLE_CLIENT", kid="other"))
    compare("hs256-token", "GET", "/api/v1/webhooks", keys.token("parity-client", "ROLE_CLIENT", alg="HS256"))
    compare("token-without-role", "GET", "/api/v1/webhooks", keys.token("parity-client", "WRITE"))
    compare("lowercase-bearer", "GET", "/api/v1/webhooks", headers={"Authorization": f"bearer {client}"})
    compare("method-not-allowed", "PATCH", "/api/v1/webhooks", client)
    compare("method-not-allowed-docs", "PATCH", "/v3/api-docs")
    compare("put-event-types", "PUT", "/api/v1/webhooks/event-types", client, body={"url": "x", "events": ["a"]})
    compare("options", "OPTIONS", "/api/v1/webhooks", client)
    compare("head-event-types", "HEAD", "/api/v1/webhooks/event-types", client)
    compare("id-not-a-number", "GET", "/api/v1/webhooks/abc", client)
    compare("id-overflow", "GET", "/api/v1/webhooks/99999999999999999999", client)
    compare("actuator-info", "GET", "/actuator/info", client)
    compare("actuator-index", "GET", "/actuator", client)
    compare("event-types-no-token", "GET", "/api/v1/webhooks/event-types")
    compare("event-types", "GET", "/api/v1/webhooks/event-types", client)
    compare("list-imported", "GET", "/api/v1/webhooks", client)

    # Invalid bodies and unsafe targets.
    compare("create-blank", "POST", "/api/v1/webhooks", client, body={"url": " ", "events": []})
    compare("create-missing-fields", "POST", "/api/v1/webhooks", client, body={})
    compare("create-unknown-event", "POST", "/api/v1/webhooks", client,
            body={"url": "https://example.com/hook", "events": ["order.exploded"]})
    compare("create-internal-event", "POST", "/api/v1/webhooks", client,
            body={"url": "https://example.com/hook", "events": ["notification.requested"]})
    compare("create-no-content-type", "POST", "/api/v1/webhooks", client, raw=b'{"url":"x"}')
    compare("create-empty-no-content-type", "POST", "/api/v1/webhooks", client, raw=b"")
    compare("create-text-plain", "POST", "/api/v1/webhooks", client, raw=b"x", headers={"Content-Type": "text/plain"})
    compare("create-malformed", "POST", "/api/v1/webhooks", client, raw=b"{nope", headers={"Content-Type": "application/json"})
    compare("create-empty", "POST", "/api/v1/webhooks", client, raw=b"", headers={"Content-Type": "application/json"})
    compare("create-null", "POST", "/api/v1/webhooks", client, raw=b"null", headers={"Content-Type": "application/json"})
    compare("create-array", "POST", "/api/v1/webhooks", client, raw=b"[1]", headers={"Content-Type": "application/json"})
    compare("create-url-object", "POST", "/api/v1/webhooks", client, body={"url": {}, "events": ["order.created"]})
    compare("create-events-string", "POST", "/api/v1/webhooks", client, body={"url": "https://example.com", "events": "order.created"})
    compare("create-events-object-item", "POST", "/api/v1/webhooks", client, body={"url": "https://example.com", "events": [{}]})
    compare("create-long-description", "POST", "/api/v1/webhooks", client,
            body={"url": "https://example.com/hook", "events": ["order.created"], "description": "d" * 256})
    compare("create-long-url", "POST", "/api/v1/webhooks", client,
            body={"url": "https://example.com/" + "a" * 2100, "events": ["order.created"]})
    compare("create-21-events", "POST", "/api/v1/webhooks", client,
            body={"url": "https://example.com/hook", "events": ["order.created"] * 21})
    for name, url in [("metadata", "http://169.254.169.254/latest/meta-data/"), ("localhost", "https://localhost/hook"),
                      ("single-label", "http://backend:4001/"), ("ftp", "ftp://example.com/x"),
                      ("credentials", "https://user:pass@example.com/"), ("port", "https://example.com:8080/"),
                      ("private-literal", "https://10.20.30.40/"), ("ipv6-loopback", "http://[::1]/"),
                      ("not-a-url", "not a url"), ("relative", "/relative/path"), ("decimal-ip", "http://2130706433/"),
                      ("unknown-inbox", "inbox://does-not-exist"), ("unresolvable", "https://does-not-exist.invalid/")]:
        compare(f"unsafe-{name}", "POST", "/api/v1/webhooks", client, body={"url": url, "events": ["order.created"]})

    # Inboxes and subscriptions.
    for name, side in SIDES.items():
        status, _, content = request(name, "POST", "/api/v1/webhook-inboxes", client)
        inbox = json.loads(content)
        side.vars["inbox"] = inbox["token"]
        side.tokens[inbox["token"]] = "<inbox-1>"
    compare("list-inboxes", "GET", "/api/v1/webhook-inboxes", client)
    compare("create-literal-unknown-inbox", "POST", "/api/v1/webhooks", client,
                      body={"url": "inbox://{inbox}", "events": ["webhook.ping", "order.created", "order.paid", " order.created"],
                            "description": "parity"})
    # The body above was sent literally; create the real one per side with the side's inbox.
    for name, side in SIDES.items():
        status, _, content = request(name, "POST", "/api/v1/webhooks", client,
                                     body={"url": f"inbox://{side.vars['inbox']}", "events": ["webhook.ping", "order.created", "order.paid"],
                                           "description": "parity"})
        dto = json.loads(content)
        side.vars["sub"] = str(dto["id"])
        side.vars["secret"] = dto["secret"]
    compare("create-public-subscription", "POST", "/api/v1/webhooks", client,
            body={"url": "https://example.com/parity-hook", "events": ["payment.failed"]})
    compare("get-subscription", "GET", "/api/v1/webhooks/{sub}", client)
    compare("get-subscription-other-user", "GET", "/api/v1/webhooks/{sub}", other)
    compare("get-subscription-unknown", "GET", "/api/v1/webhooks/9999", client)
    compare("update-private-target", "PUT", "/api/v1/webhooks/{sub}", client,
            body={"url": "https://10.20.30.40/", "events": ["order.created"]})
    compare("update-invalid-active", "PUT", "/api/v1/webhooks/{sub}", client,
            body={"url": "https://example.com", "events": ["order.created"], "active": "maybe"})
    for name, side in SIDES.items():
        request(name, "PUT", f"/api/v1/webhooks/{side.vars['sub']}", client,
                body={"url": f"inbox://{side.vars['inbox']}", "events": ["webhook.ping", "order.created"], "active": False})
    compare("test-disabled", "POST", "/api/v1/webhooks/{sub}/test", client)
    for name, side in SIDES.items():
        request(name, "PUT", f"/api/v1/webhooks/{side.vars['sub']}", client,
                body={"url": f"inbox://{side.vars['inbox']}", "events": ["webhook.ping", "order.created", "order.paid"],
                      "description": "parity", "active": True})
    compare("get-after-reenable", "GET", "/api/v1/webhooks/{sub}", client)
    rotated = {}
    for name, side in SIDES.items():
        status, _, content = request(name, "POST", f"/api/v1/webhooks/{side.vars['sub']}/rotate-secret", client)
        rotated[name] = json.loads(content)["secret"]
    compare("rotate-secret-shape", "GET", "/api/v1/webhooks/{sub}", client)
    pings = compare("test-ping", "POST", "/api/v1/webhooks/{sub}/test", client)
    for name, side in SIDES.items():
        delivery = to_dict(pings[name]["raw"])
        side.vars["delivery"] = delivery.get("id", "x")
        side.secret = rotated[name]
    compare("inbox-requests-after-ping", "GET", "/api/v1/webhook-inboxes/{inbox}/requests", client)
    for name, side in SIDES.items():
        status, _, content = request(name, "GET", f"/api/v1/webhook-inboxes/{side.vars['inbox']}/requests", client)
        requests_seen = json.loads(content)
        if requests_seen:
            verify_signature(name, rotated[name], requests_seen[0])
    compare("inbox-requests-other-user", "GET", "/api/v1/webhook-inboxes/{inbox}/requests", other)
    compare("deliveries", "GET", "/api/v1/webhooks/{sub}/deliveries", client)
    compare("deliveries-status", "GET", "/api/v1/webhooks/{sub}/deliveries?status=DELIVERED&page=0&size=5", client)
    compare("deliveries-status-empty", "GET", "/api/v1/webhooks/{sub}/deliveries?status=", client)
    compare("deliveries-bad-status", "GET", "/api/v1/webhooks/{sub}/deliveries?status=pending", client)
    compare("deliveries-bad-page", "GET", "/api/v1/webhooks/{sub}/deliveries?page=abc", client)
    compare("deliveries-clamped", "GET", "/api/v1/webhooks/{sub}/deliveries?page=-3&size=500", client)
    compare("delivery", "GET", "/api/v1/webhooks/{sub}/deliveries/{delivery}", client)
    compare("delivery-bad-uuid", "GET", "/api/v1/webhooks/{sub}/deliveries/nope", client)
    compare("delivery-unknown", "GET", f"/api/v1/webhooks/{{sub}}/deliveries/{uuid.uuid4()}", client)
    compare("redeliver", "POST", "/api/v1/webhooks/{sub}/deliveries/{delivery}/redeliver", client)
    compare("admin-list-client", "GET", "/api/v1/admin/webhooks", client)
    compare("admin-list", "GET", "/api/v1/admin/webhooks", admin)
    compare("admin-list-user", "GET", "/api/v1/admin/webhooks?username=parity-client&size=2&page=1", admin)
    compare("admin-list-bad-page", "GET", "/api/v1/admin/webhooks?page=abc", client)
    for index in range(4):
        compare(f"rate-limit-{index}", "POST", "/api/v1/webhooks/{sub}/test", client, check_body=index == 3)
    for index in range(4):
        compare(f"subscription-limit-{index}", "POST", "/api/v1/webhooks", client,
                body={"url": "https://example.com/more", "events": ["payment.failed"]})
    for index in range(3):
        compare(f"inbox-limit-{index}", "POST", "/api/v1/webhook-inboxes", client, check_body=False)

    # Feed events: webhook deliveries and commerce emails.
    trace, span = "4bf92f3577b34da6a3ce929d0e0e4736", "00f067aa0ba902b7"
    order_event = event(1, "order.created", "parity-client",
                        '{"orderId":101,"status":"PENDING","totalAmount":40.00,"items":[{"price":9.90,"qty":2}]}',
                        "parity-order-1", trace, span)
    events = [
        order_event,
        event(2, "order.paid", "parity-other", '{"orderId":7}'),
        event(3, "notification.requested", "parity-client",
              '{"properties":{"amount":"40.00","orderId":"101"},"recipientEmail":"parity.client@example.com",'
              '"recipientName":"Parity Client","requestId":"00000000-0000-0000-0000-00000000a003","template":"PAYMENT_RECEIVED"}',
              "parity-pay-1", trace, span),
        event(4, "notification.requested", "parity-client",
              '{"properties":{"orderId":"101"},"recipientEmail":"parity.client@example.com",'
              '"requestId":"00000000-0000-0000-0000-00000000a004","template":"NOT_A_TEMPLATE"}'),
        event(5, "notification.requested", "parity-client",
              '{"properties":{"orderId":101,"carrier":"DHL","trackingNumber":"TRK-1","username":"spoof"},'
              '"recipientEmail":"p@example.com","requestId":"00000000-0000-0000-0000-00000000a005","template":"ORDER_SHIPPED"}'),
        event(6, "notification.requested", "parity-client",
              '{"properties":{"orderId":"101"},"recipientEmail":"p@example.com",'
              '"requestId":"00000000-0000-0000-0000-00000000a003","template":"ORDER_DELIVERED"}'),
        event(7, "order.paid", "parity-client", '{"orderId":101,"amount":1.0E2}'),
    ]
    publish(events)
    for name, side in SIDES.items():
        side.tokens[order_event["id"]] = "<order-event>"
    time.sleep(8)
    compare("inbox-requests-after-events", "GET", "/api/v1/webhook-inboxes/{inbox}/requests", client)
    compare("imported-inbox-requests", "GET", "/api/v1/webhook-inboxes/parity-imported-inbox-token1/requests", client)
    for name in SIDES:
        status, _, content = request(name, "GET", "/api/v1/webhook-inboxes/parity-imported-inbox-token1/requests", client)
        for delivered in json.loads(content):
            if dict(delivered["headers"]).get("X-Webhook-Event") == "order.created":
                verify_signature(name, "whsec_imported-secret-0123456789", delivered)
                expected = ('{"id":"%s","type":"order.created","createdAt":"2026-11-10T12:00:00.120Z","data":'
                            '{"items":[{"price":9.90,"qty":2}],"orderId":101,"status":"PENDING","totalAmount":40.00}}' % order_event["id"])
                if delivered["body"] != expected:
                    notes.append(f"{name}: order.created body {delivered['body']}")
    compare("deliveries-after-events", "GET", "/api/v1/webhooks/{sub}/deliveries", client)
    compare("emails", "GET", "/api/v1/notifications/emails", client)
    compare("emails-admin-user", "GET", "/api/v1/notifications/emails?username=parity-client&size=1", admin)
    compare("emails-other-user", "GET", "/api/v1/notifications/emails?username=parity-client", other)
    compare("emails-bad-size", "GET", "/api/v1/notifications/emails?size=x", client)
    if MODE == "broker":
        compare("outbox-jms", "GET", "/api/v1/local/notifications/outbox", admin)
        compare_email_queue()
    else:
        compare("outbox-client", "GET", "/api/v1/local/notifications/outbox", client)
        compare("outbox", "GET", "/api/v1/local/notifications/outbox", admin)
        compare("outbox-clear", "DELETE", "/api/v1/local/notifications/outbox", admin)
        compare("outbox-after-clear", "GET", "/api/v1/local/notifications/outbox", admin)
        compare_backend_requests()

    # Deletions.
    compare("delete-subscription-other-user", "DELETE", "/api/v1/webhooks/{sub}", other)
    compare("delete-subscription", "DELETE", "/api/v1/webhooks/{sub}", client)
    compare("delete-subscription-again", "DELETE", "/api/v1/webhooks/{sub}", client)
    compare("delete-inbox", "DELETE", "/api/v1/webhook-inboxes/{inbox}", client)
    compare("delete-inbox-again", "DELETE", "/api/v1/webhook-inboxes/{inbox}", client)
    compare_metrics()
    compare_logs()


def compare_backend_requests():
    with urllib.request.urlopen(STUB + "/stub/requests", timeout=5) as response:
        seen = json.loads(response.read())
    by_side = {"java": [], "rust": []}
    for entry in seen:
        headers = {k.lower(): v for k, v in entry["headers"].items()}
        token = headers.get("x-service-token")
        side = {"parity-java-token": "java", "parity-rust-token": "rust"}.get(token)
        if side:
            by_side[side].append(entry)
    for name, entries in by_side.items():
        feeds = [e for e in entries if e["path"].startswith("/internal/v1/events")]
        if not feeds:
            failures.append(f"{name}: no feed requests")
            continue
        last = feeds[-1]
        print(f"{name} feed request: {last['path']}")
        headers = last["headers"]
        print(f"{name} feed headers: " + ", ".join(sorted(k for k in headers)))
        for header in ("X-Request-Id", "traceparent", "Accept"):
            if header.lower() not in {k.lower() for k in headers}:
                failures.append(f"{name}: feed request without {header}")
    java_paths = sorted({re.sub(r"after=\d+", "after=N", e["path"]) for e in by_side["java"]})
    rust_paths = sorted({re.sub(r"after=\d+", "after=N", e["path"]) for e in by_side["rust"]})
    if java_paths != rust_paths:
        failures.append("backend request paths differ")
        print(f"  java: {java_paths}\n  rust: {rust_paths}")
    else:
        print(f"same backend request paths: {java_paths}")


JOLOKIA = "http://127.0.0.1:16161/console/jolokia/"


def jolokia(mbean, operation, *arguments):
    body = json.dumps({"type": "exec", "mbean": mbean, "operation": operation, "arguments": list(arguments)}).encode()
    req = urllib.request.Request(JOLOKIA, data=body, headers={
        "Authorization": "Basic " + base64.b64encode(b"admin:admin").decode(),
        "Origin": "http://localhost", "Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=10) as response:
        return json.loads(response.read())


def queue_mbean(queue):
    return (f'org.apache.activemq.artemis:address="{queue}",broker="0.0.0.0",component=addresses,'
            f'queue="{queue}",routing-type="anycast",subcomponent=queues')


def compare_email_queue():
    """The email messages, browsed without consuming them, then delivered by the real consumer."""
    seen = {}
    for name in SIDES:
        messages = jolokia(queue_mbean(f"email.{name}"), "browse()").get("value", [])
        summary = []
        for message in messages:
            properties = {k.replace("applicationProperties.", ""): v
                          for k, v in (message.get("StringProperties") or {}).items() if "_AMQ_" not in k}
            summary.append({"type": message.get("type"), "durable": message.get("durable"),
                            "properties": properties, "has_timestamp": message.get("timestamp", 0) > 0,
                            "text": normalise_text(message.get("text", ""), {})})
        print(f"{name} queue email.{name}: {json.dumps(summary)[:900]}")
        seen[name] = summary
    if seen["java"] != seen["rust"]:
        failures.append("email queue messages differ")
    sh(COMPOSE + ["--profile", "broker", "up", "-d", "consumer", "mailpit"], env=ENV)
    for _ in range(60):
        try:
            with urllib.request.urlopen(urllib.request.Request(
                    JOLOKIA + "read/" + urllib.parse.quote(queue_mbean("email"), safe="") + "/ConsumerCount",
                    headers={"Authorization": "Basic " + base64.b64encode(b"admin:admin").decode(),
                             "Origin": "http://localhost"}), timeout=5) as response:
                if json.loads(response.read()).get("value", 0) > 0:
                    break
        except (urllib.error.URLError, ValueError):
            pass
        time.sleep(2)
    for name in SIDES:
        jolokia(queue_mbean(f"email.{name}"), "moveMessages(java.lang.String,java.lang.String)", "", "email")
    subjects = []
    for _ in range(60):
        try:
            with urllib.request.urlopen("http://127.0.0.1:16025/api/v1/messages", timeout=3) as response:
                subjects = [m["Subject"] for m in json.loads(response.read()).get("messages", [])]
        except (urllib.error.URLError, ConnectionError):
            subjects = []
        if len(subjects) >= 4:
            break
        time.sleep(2)
    print(f"Mailpit subjects: {sorted(subjects)}")
    expected = sorted(["Payment received for order #101", "Order #101 has shipped"] * 2)
    if sorted(subjects) != expected:
        failures.append(f"Mailpit received {sorted(subjects)}, expected {expected}")


def compare_metrics():
    names = {}
    for name in SIDES:
        status, _, content = request(name, "GET", "/actuator/prometheus")
        text = content.decode()
        names[name] = {line.split("{")[0].split(" ")[0] for line in text.splitlines() if line and not line.startswith("#")}
        pending = [line for line in text.splitlines() if line.startswith("notification_outbox_pending")]
        print(f"{name} {pending}")
    shared = names["java"] & names["rust"]
    print(f"metrics in both: {sorted(n for n in shared)}")
    for required in ("notification_outbox_pending", "http_server_requests_seconds_count", "http_server_requests_seconds_sum",
                     "http_server_requests_seconds_max"):
        if required not in names["rust"]:
            failures.append(f"rust metrics lack {required}")
    only_java = sorted(n for n in names["java"] - names["rust"] if not n.startswith(("jvm_", "hikaricp_", "executor_", "jdbc_", "tomcat_", "disk_", "logback_", "system_", "application_", "process_files", "process_cpu", "http_client")))
    if only_java:
        notes.append(f"metrics only in Java (besides runtime internals): {only_java}")


def compare_logs():
    for name in SIDES:
        logs = sh(COMPOSE + ["logs", "--no-color", "--no-log-prefix", name], env=ENV, check=False)
        lines = [line for line in logs.splitlines() if line.strip()]
        not_json = [line for line in lines if not line.startswith("{")]
        queued = next((line for line in lines if "Queued PAYMENT_RECEIVED email" in line), None)
        print(f"{name}: {len(lines)} log lines, {len(not_json)} not JSON")
        if queued:
            entry = json.loads(queued)
            print(f"  {name} queued line keys: {list(entry.keys())} requestId={entry.get('requestId')} traceId={entry.get('traceId')}")
            if entry.get("requestId") != "parity-pay-1":
                failures.append(f"{name}: email log line lacks the event's request id")
        else:
            failures.append(f"{name}: no 'Queued PAYMENT_RECEIVED email' log line")
        if not_json and name == "rust":
            failures.append(f"rust: non-JSON log lines: {not_json[:3]}")


def psql(database, query):
    return sh(COMPOSE + ["exec", "-T", "db", "psql", "-U", "postgres", "-d", database, "-At", "-c", query], env=ENV)


def compare_databases():
    dumps = {}
    for database in ("java", "rust"):
        dump = sh(COMPOSE + ["exec", "-T", "db", "pg_dump", "-U", "postgres", "-d", database, "--schema-only",
                             "-n", "notification"], env=ENV)
        dumps[database] = [line for line in dump.splitlines() if not line.startswith("--") and "restrict" not in line]
    if dumps["java"] != dumps["rust"]:
        failures.append("database schemas differ")
        import difflib
        print("\n".join(difflib.unified_diff(dumps["java"], dumps["rust"], "java", "rust", lineterm="")))
    else:
        print("same database schema (pg_dump --schema-only)")
    query = "SELECT installed_rank, version, description, type, script, checksum, installed_by, success FROM notification.flyway_schema_history ORDER BY 1"
    histories = {database: psql(database, query) for database in ("java", "rust")}
    if histories["java"] != histories["rust"]:
        failures.append("flyway histories differ")
        print(f"  java: {histories['java']}\n  rust: {histories['rust']}")
    else:
        print(f"same flyway history:\n{histories['java']}")
    for database in ("java", "rust"):
        print(f"{database} cursor: {psql(database, 'SELECT consumer, last_sequence FROM notification.event_cursors').strip()}"
              f", processed: {psql(database, 'SELECT count(*) FROM notification.processed_events').strip()}")


def cross_check(compose, keys):
    """Each image on the other's database: migrations accepted, secrets decrypted, deliveries signed."""
    client = keys.token("parity-client", "ROLE_CLIENT")
    swap = os.path.join(os.path.dirname(compose[compose.index("-f", 4) + 1]), "swap.yml")
    with open(swap, "w") as handle:
        handle.write("services:\n"
                     "  java:\n    environment:\n      SPRING_DATASOURCE_URL: jdbc:postgresql://db:5432/rust?currentSchema=notification\n"
                     "  rust:\n    environment:\n      SPRING_DATASOURCE_URL: jdbc:postgresql://db:5432/java?currentSchema=notification\n")
    sh(compose + ["-f", swap, "up", "-d", "--force-recreate", "java", "rust"], env=ENV)
    for name, base in BASES.items():
        wait_healthy(name, base)
    for name, other_db in (("java", "rust"), ("rust", "java")):
        status, _, content = request(name, "POST", "/api/v1/webhooks/41/test", client)
        delivery = json.loads(content) if content else {}
        status_inbox, _, inbox = request(name, "GET", "/api/v1/webhook-inboxes/parity-imported-inbox-token1/requests", client)
        pings = [r for r in json.loads(inbox) if dict(r["headers"]).get("X-Webhook-Event") == "webhook.ping"]
        if status != 201 or delivery.get("status") != "DELIVERED" or not pings:
            failures.append(f"{name} on the {other_db} database: ping {status} {delivery.get('status')}")
            continue
        verify_signature(f"{name} on the {other_db} database", "whsec_imported-secret-0123456789", pings[0])
        print(f"{name} on the {other_db} database: migrated, decrypted the imported secret and signed a ping")


if __name__ == "__main__":
    main()
