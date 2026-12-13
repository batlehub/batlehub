#!/usr/bin/env python3
"""The two fixtures of the git suite (tests/heavy/git.sh, RFC 0056 §6.9).

    git_fixtures.py egress <log> <port>
    git_fixtures.py forge  <log> <port> <cert> <key> <root>
    git_fixtures.py comb   <levels> <size> > comb.pack

**egress** — the *upstream* tap. The server's mirror fetch reaches github.com
through it (`[registries.proxy]`), as an HTTPS `CONNECT`, so it sees hosts and
not paths: one `EGRESS CONNECT github.com:443` line per tunnel. That is enough
for the claims it carries, which are all about *whether* the instance went
upstream ("a second clone within the TTL contacts nobody"), never about what it
asked there. Every other host is relayed too: it is a tap, not a wall.

**forge** — a forge the suite owns, over TLS, for what github.com cannot be
made to do: a repository with a blob past the 16 MiB object cap and one with a
deep delta chain (case 16), a repository behind a credential (case 8), and a
`302` to another host (case 15). It is `git http-backend` behind a CGI shim;
every request is logged as `FORGE <METHOD> <path> host=<Host>`, with the
`Authorization` *scheme* (never its value) when one was sent. Any path under
`/acme/moved` answers `302` to the same path on `127.0.0.1` — another host by
name, the same listener — so a fetch that followed it would show up here.
"""

import hashlib
import os
import select
import socket
import ssl
import subprocess
import sys
import zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

MODE = sys.argv[1]


def comb(levels, size):
    """§14 q25's comb as a pack git can index: a blob of `size` zeros, then
    `levels` ofs-deltas each copying all of the one before and adding a byte,
    every level named by one tree and one commit so a fetch sends them all.
    git's own repack makes a star of near-identical blobs, never a chain, so
    the chain is written by hand. The pack's commit id goes to stderr."""

    def varint(n):
        out = bytearray()
        while True:
            low, n = n & 0x7F, n >> 7
            out.append(low | (0x80 if n else 0))
            if not n:
                return bytes(out)

    def header(kind, n):
        first, n = (kind << 4) | (n & 0x0F), n >> 4
        out = bytearray()
        while n:
            out.append(first | 0x80)
            first, n = n & 0x7F, n >> 7
        out.append(first)
        return bytes(out)

    def ofs(distance):
        out = bytearray([distance & 0x7F])
        distance >>= 7
        while distance:
            distance -= 1
            out.insert(0, 0x80 | (distance & 0x7F))
            distance >>= 7
        return bytes(out)

    def oid(kind, data):
        return hashlib.sha1(b"%s %d\0" % (kind, len(data)) + data).digest()

    body, offsets, blobs = bytearray(), [], []
    for level in range(levels + 1):
        offsets.append(12 + len(body))
        data = b"\0" * size + b"x" * level
        blobs.append(oid(b"blob", data))
        if level == 0:
            body += header(3, len(data)) + zlib.compress(data)
        else:
            base = size + level - 1
            delta = varint(base) + varint(base + 1)
            delta += bytes([0x80 | 0x10 | 0x20 | 0x40]) + base.to_bytes(3, "little")
            delta += b"\x01x"
            body += header(6, len(delta)) + ofs(offsets[-1] - offsets[-2]) + zlib.compress(delta)
    tree = b"".join(b"100644 l%02d\0" % i + b for i, b in enumerate(blobs))
    commit = (
        b"tree %s\nauthor heavy <heavy@example.test> 0 +0000\n"
        b"committer heavy <heavy@example.test> 0 +0000\n\ncomb\n" % oid(b"tree", tree).hex().encode()
    )
    for kind, code, data in ((b"tree", 2, tree), (b"commit", 1, commit)):
        body += header(code, len(data)) + zlib.compress(data)
    pack = b"PACK" + (2).to_bytes(4, "big") + (levels + 3).to_bytes(4, "big") + body
    sys.stdout.buffer.write(pack + hashlib.sha1(pack).digest())
    sys.stderr.write(oid(b"commit", commit).hex() + "\n")


if MODE == "comb":
    comb(int(sys.argv[2]), int(sys.argv[3]))
    sys.exit(0)

LOG_PATH, PORT = sys.argv[2], int(sys.argv[3])
LOG = open(LOG_PATH, "a", buffering=1)  # noqa: SIM115 — lives for the process


class Egress(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args):
        """Silence BaseHTTPRequestHandler's own stderr logging."""

    def do_CONNECT(self):  # noqa: N802 — http.server's naming
        host, _, port = self.path.rpartition(":")
        LOG.write(f"EGRESS CONNECT {self.path}\n")
        try:
            upstream = socket.create_connection((host, int(port)), timeout=30)
        except (OSError, ValueError):
            self.send_error(502)
            return
        self.send_response(200, "Connection established")
        self.end_headers()
        pair = [self.connection, upstream]
        try:
            while True:
                ready, _, broken = select.select(pair, [], pair, 120)
                if broken or not ready:
                    break
                for src in ready:
                    data = src.recv(65536)
                    if not data:
                        return
                    (upstream if src is self.connection else self.connection).sendall(data)
        finally:
            upstream.close()


class Forge(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    root = ""

    def log_message(self, *_args):
        """Silence BaseHTTPRequestHandler's own stderr logging."""

    def _body(self):
        length = self.headers.get("Content-Length")
        if length:
            return self.rfile.read(int(length))
        if "chunked" in (self.headers.get("Transfer-Encoding") or "").lower():
            chunks = []
            while True:
                size = int(self.rfile.readline().strip().split(b";")[0] or b"0", 16)
                if size == 0:
                    while self.rfile.readline().strip():
                        pass
                    return b"".join(chunks)
                chunks.append(self.rfile.read(size))
                self.rfile.read(2)
        return b""

    def _answer(self, status, headers, body):
        self.send_response(status)
        for k, v in headers:
            self.send_header(k, v)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _handle(self):
        body = self._body()
        scheme = (self.headers.get("Authorization") or "").split(" ", 1)[0]
        LOG.write(
            f"FORGE {self.command} {self.path} host={self.headers.get('Host')}"
            + (f" | Authorization: {scheme}" if scheme else "")
            + "\n"
        )
        path, _, query = self.path.partition("?")
        if path.startswith("/acme/moved"):
            location = f"https://127.0.0.1:{PORT}/elsewhere{path}" + (f"?{query}" if query else "")
            self._answer(302, [("Location", location)], b"")
            return
        env = {
            "PATH": os.environ.get("PATH", ""),
            "GIT_PROJECT_ROOT": self.root,
            "GIT_HTTP_EXPORT_ALL": "1",
            "PATH_INFO": path,
            "QUERY_STRING": query,
            "REQUEST_METHOD": self.command,
            "CONTENT_TYPE": self.headers.get("Content-Type") or "",
            "CONTENT_LENGTH": str(len(body)),
            "HTTP_CONTENT_ENCODING": self.headers.get("Content-Encoding") or "",
            "GIT_PROTOCOL": self.headers.get("Git-Protocol") or "",
        }
        out = subprocess.run(
            ["git", "http-backend"], input=body, env=env, capture_output=True, check=False
        ).stdout
        split = out.find(b"\r\n\r\n")
        head, rest = (out[:split], out[split + 4 :]) if split >= 0 else out.split(b"\n\n", 1)
        status, headers = 200, []
        for line in head.decode("latin-1").splitlines():
            name, _, value = line.partition(":")
            if name.lower() == "status":
                status = int(value.strip().split(" ", 1)[0])
            elif name:
                headers.append((name.strip(), value.strip()))
        self._answer(status, headers, rest)

    do_GET = do_POST = _handle  # noqa: N815


if __name__ == "__main__":
    if MODE == "egress":
        ThreadingHTTPServer(("127.0.0.1", PORT), Egress).serve_forever()
    elif MODE == "forge":
        cert, key, Forge.root = sys.argv[4], sys.argv[5], sys.argv[6]
        server = ThreadingHTTPServer(("127.0.0.1", PORT), Forge)
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(cert, key)
        server.socket = context.wrap_socket(server.socket, server_side=True)
        server.serve_forever()
    else:
        sys.exit(f"unknown mode {MODE}")
