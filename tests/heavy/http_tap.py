#!/usr/bin/env python3
"""Transparent logging proxy, for heavy tests that assert on the wire.

    http_tap.py <log-file> <listen-port> <backend-port> [cert.pem key.pem]

With a certificate and key the tap terminates TLS and forwards to the plain-HTTP
backend, adding `X-Forwarded-Proto: https`. Terraform needs that: the registry
protocol refuses a plain-`http:` host outright (RFC 0009 §12.3), so the only way
to observe a `terraform init` on the wire is to give it TLS — and the server has
to know the client's scheme, or it advertises `http://` URLs inside documents
that were fetched over `https://`.

Writes one line per request:

    GET /proxy/gems/versions -> 206 (54B) | Range: bytes=89- | Content-Range: …

Why a tap rather than the server's own access log: what these tests assert is
the *client's* request sequence — which conditional headers it sent, whether it
re-fetched after a partial response — and the sequence is the evidence, not the
statuses in isolation.

A *rewrite file* (the `TAP_REWRITE_FILE` environment variable, re-read on
every request so a suite can change it between phases) turns the tap into the
instrument RFC 0018 §4.4 needs: one line per rule,

    <METHOD> <path-prefix> <from-status> <to-status> [Header: value]...

rewrites the backend's status on a matching response — and adds the headers —
before the client sees it. That is how the Refuse and Publish axes are measured
against a server that does not emit those statuses yet: what `cargo` prints on
a `403` with `Retry-After`, whether `mvn deploy` takes `202` for a success. The
transcript records both statuses (`-> 404=>403`), so an assertion can tell a
rewritten answer from a native one.

`Host` is passed through untouched, deliberately. BatleHub builds its absolute
URL templates (npm `dist.tarball`, NuGet service index, PyPI simple pages) from
that header, so a tap that rewrites it hands the client URLs pointing straight
at the backend: every request after the first bypasses the tap and the
transcript looks clean because nothing was observed (RFC 0009 §12.10).
"""

import http.client
import itertools
import os
import re
import ssl
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LOG_PATH, LISTEN_PORT, BACKEND_PORT = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
TLS_CERT, TLS_KEY = (sys.argv[4], sys.argv[5]) if len(sys.argv) > 5 else (None, None)
# `TAP_LOG_MS=1` ends each line with the request's wall time, `[1234ms]`.
LOG_MS = bool(os.environ.get("TAP_LOG_MS"))
LOG = open(LOG_PATH, "a", buffering=1)  # noqa: SIM115 — lives for the process
REWRITE_FILE = os.environ.get("TAP_REWRITE_FILE")
# Request bodies whose path matches TAP_SAVE_BODY_RE are written to
# TAP_SAVE_BODY_DIR as 0001.body, 0002.body…, so a suite can replay one byte
# for byte (huggingface.sh case 29 replays a commit).
SAVE_DIR = os.environ.get("TAP_SAVE_BODY_DIR")
SAVE_RE = re.compile(os.environ["TAP_SAVE_BODY_RE"]) if os.environ.get("TAP_SAVE_BODY_RE") else None
SAVED = itertools.count(1)


def rewrite_rules():
    """The current rewrite rules: `(method, prefix, from, to, [(header, value)])`."""
    if not REWRITE_FILE or not os.path.exists(REWRITE_FILE):
        return []
    rules = []
    with open(REWRITE_FILE) as f:
        for raw in f:
            line = raw.strip()
            if not line or line.startswith("#"):
                continue
            method, prefix, src, dst, *rest = line.split(" ", 4)
            headers = []
            if rest:
                for item in rest[0].split(" ;; "):
                    name, _, value = item.partition(": ")
                    headers.append((name, value))
            rules.append((method, prefix, int(src), int(dst), headers))
    return rules

# Hop-by-hop headers must not be forwarded (RFC 9110 §7.6.1); `Content-Length`
# is re-sent by `_proxy` rather than copied, because a rewritten status may come
# with a body this tap did not receive.
HOP = {"connection", "keep-alive", "transfer-encoding", "te", "trailer", "upgrade"}

# Request headers worth recording: the ones that make an answer conditional.
# `TAP_LOG_HEADERS` (comma-separated) adds more for one suite: git.sh asks for
# `User-Agent` and `Git-Protocol`, the only wire evidence of which client and
# which protocol version spoke. Opt-in, so no other suite's lines change.
ASKED = ("Range", "If-None-Match", "If-Modified-Since") + tuple(
    h.strip() for h in os.environ.get("TAP_LOG_HEADERS", "").split(",") if h.strip()
)
# Response headers worth recording: the ones that say what kind of answer it is.
# …plus the two RFC 0019 headers a forge response carries: which kind of ref
# answered, and which commit. The mise suite asserts on them. And the two
# RFC 0018 verdict headers: a refusal's state and reason code, and — the
# half no status can show — a `200` that was served *warned*. The quarantine
# suite asserts on both.
ANSWERED = (
    "Content-Range",
    "ETag",
    "Repr-Digest",
    "X-BatleHub-Ref-Kind",
    # RFC 0058 §4.2: a ref served at its last commit while the Hub is down.
    "X-BatleHub-Ref-Stale",
    "X-BatleHub-Resolved-Commit",
    "X-BatleHub-Verdict",
    "X-BatleHub-Reason",
    "X-BatleHub-Listing",
    "X-BatleHub-Listing-Held",
    # RFC 0024: what a rustup channel manifest is — upstream, filtered or
    # repaired — and, when it was repaired, the release that was served in
    # place of the one the alias named. The rustup suite asserts on both, and
    # neither is visible in the status: a repair is a `200` like any other.
    "X-BatleHub-Manifest",
    "X-BatleHub-Version",
    # RFC 0058 §5.7: a hosted repository's answer, never the Hub's.
    "X-BatleHub-Origin",
)


class Tap(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args):
        """Silence BaseHTTPRequestHandler's own stderr logging."""

    def _read_chunked(self):
        """Decode a `Transfer-Encoding: chunked` request body.

        `BaseHTTPRequestHandler` does not do this, and the clients that need it
        do not announce themselves: `ovsx publish` streams the VSIX chunked with
        no `Content-Length`, so a tap that reads only `Content-Length` forwards
        an **empty body** and the server answers 400 "could not read
        extension/package.json". The failure looks exactly like a broken
        publish endpoint, and the endpoint is fine.
        """
        chunks = []
        while True:
            line = self.rfile.readline().strip()
            size = int(line.split(b";")[0] or b"0", 16)
            if size == 0:
                # Consume the trailer section up to the blank line.
                while self.rfile.readline().strip():
                    pass
                break
            chunks.append(self.rfile.read(size))
            self.rfile.read(2)  # CRLF after each chunk
        return b"".join(chunks)

    def _proxy(self):
        started = time.monotonic()
        body = None
        length = self.headers.get("Content-Length")
        if length:
            body = self.rfile.read(int(length))
        elif "chunked" in (self.headers.get("Transfer-Encoding") or "").lower():
            body = self._read_chunked()
        if body is not None and SAVE_DIR and SAVE_RE and SAVE_RE.search(self.path):
            with open(os.path.join(SAVE_DIR, f"{next(SAVED):04d}.body"), "wb") as f:
                f.write(body)

        headers = {k: v for k, v in self.headers.items() if k.lower() not in HOP}
        if TLS_CERT:
            # The client spoke TLS to us and we speak plain HTTP to the backend.
            # Without this the server builds `http://…` URLs into documents the
            # client fetched over `https://`, and a client that requires TLS
            # (Terraform does) refuses to follow them.
            headers["X-Forwarded-Proto"] = "https"
        # A closed range asked during a fill waits for the fill (RFC 0058 §5.3 L3):
        # minutes on a 6 GiB file, which the huggingface suite raises this for.
        conn = http.client.HTTPConnection("127.0.0.1", BACKEND_PORT, timeout=float(os.environ.get("TAP_BACKEND_TIMEOUT", "120")))
        conn.request(self.command, self.path, body=body, headers=headers)
        resp = conn.getresponse()

        status, extra = resp.status, []
        for method, prefix, src, dst, headers in rewrite_rules():
            if method == self.command and self.path.startswith(prefix) and resp.status == src:
                status, extra = dst, headers
                break
        shown = f"{resp.status}=>{status}" if status != resp.status else f"{status}"

        asked = [f"{h}: {self.headers[h]}" for h in ASKED if self.headers.get(h)]
        # A credential is recorded as its scheme only — `Authorization: Bearer`
        # — never its value: the vsx_login suite asserts that every gallery
        # request the proxy forwarded carried one, and a log with tokens in
        # it would be the leak RFC 0011 §4.4 exists to prevent.
        if self.headers.get("Authorization"):
            asked.append(f"Authorization: {self.headers['Authorization'].split(' ', 1)[0]}")
        answered = [f"{h}: {resp.getheader(h)}" for h in ANSWERED if resp.getheader(h)]

        upstream_length = resp.getheader("Content-Length")
        # A body is relayed as it arrives, never held whole (see `_relay`).
        has_body = self.command != "HEAD" and status not in (204, 304)

        self.send_response(status)
        for k, v in resp.getheaders():
            if k.lower() in HOP or k.lower() == "content-length":
                continue
            self.send_header(k, v)
        for k, v in extra:
            self.send_header(k, v)
        if not has_body:
            # A HEAD keeps the length the GET would have had, which is the only
            # thing a client asks a HEAD for; anything else is length zero.
            self.send_header("Content-Length", upstream_length or "0")
        elif upstream_length is not None:
            self.send_header("Content-Length", upstream_length)
        else:
            self.send_header("Transfer-Encoding", "chunked")
        self.end_headers()

        copied = 0
        try:
            if has_body:
                copied = self._relay(resp, chunked=upstream_length is None)
        finally:
            LOG.write(
                f"{self.command} {self.path} -> {shown} ({copied}B)"
                + (" | " + " ; ".join(asked) if asked else "")
                + (" | " + " ; ".join(answered) if answered else "")
                + (f" [{(time.monotonic() - started) * 1000:.0f}ms]" if LOG_MS else "")
                + "\n"
            )
            conn.close()

    # 1 MiB, raised from 64 KiB. This is a thread-per-connection Python server,
    # so every chunk is a GIL round trip, and a thread that is copying a body
    # holds the interpreter between its own reads and writes. That starves the
    # thread of a *newly accepted* connection, whose request head then reaches
    # actix late — and actix's `client_request_timeout` (5 s, the default; the
    # server does not set it) answers `408` before the request has been read.
    #
    # It is the small requests that fail, which is what makes the symptom
    # confusing. Measured on the closed-world `conda` phase, where micromamba
    # fetches a whole Python environment in parallel: the 23 MB and 14 MB
    # packages came back `200` while `openssl` (3 MB) and `ca-certificates`
    # (a few hundred KB) got `408`s and the install died. Nothing was wrong with
    # the server — the requests that timed out had barely been made.
    #
    # 16× fewer iterations per body, and a socket read or write releases the
    # GIL, so the interpreter is available for longer stretches. 1 MiB per
    # in-flight relay is nothing beside the bodies it is relaying.
    RELAY_CHUNK = 1024 * 1024

    def _relay(self, resp, chunked):
        """Copy the backend's body to the client as it arrives, and return its size.

        Streamed rather than buffered, which is not a nicety: the tap read the
        whole body into memory and wrote it back out, so conda's 444 MB
        `linux-64/repodata.json` put half a gigabyte into one Python process on
        a runner. The threads that were serving other requests stalled behind
        it, their request heads reached actix late, and actix answered its own
        `408 Request Timeout` — a transcript full of timeouts that looked like
        the server failing under load and was the instrument.
        """
        copied = 0
        while True:
            chunk = resp.read(self.RELAY_CHUNK)
            if not chunk:
                break
            if chunked:
                self.wfile.write(f"{len(chunk):x}\r\n".encode())
                self.wfile.write(chunk)
                self.wfile.write(b"\r\n")
            else:
                self.wfile.write(chunk)
            copied += len(chunk)
        if chunked:
            self.wfile.write(b"0\r\n\r\n")
        return copied

    # PATCH too: `batlehub-cli org edit` sends one (RFC 0015-bis §6.P case 7),
    # and http.server answers an unhandled method 501 itself.
    do_GET = do_POST = do_PUT = do_PATCH = do_HEAD = do_DELETE = _proxy


if __name__ == "__main__":
    server = ThreadingHTTPServer(("127.0.0.1", LISTEN_PORT), Tap)
    if TLS_CERT:
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(TLS_CERT, TLS_KEY)
        server.socket = context.wrap_socket(server.socket, server_side=True)
    server.serve_forever()
