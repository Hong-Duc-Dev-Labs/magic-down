#!/usr/bin/env python3
"""Per-connection throttled HTTP server for multi-connection download benchmarks.

Serves a synthetic file of ``--size-mb`` MiB and caps every TCP connection at
``--rate-mib`` MiB/s independently, so a client using N parallel range requests
scales linearly (N x rate) until the network itself saturates.

Range handling is real: GET and HEAD both answer 206 with ``Content-Range`` when
a ``Range: bytes=...`` header is present, which is what the downloader's probe
and segment workers require.

Used by ``scripts/bench-speed.ps1``. Example:

    python scripts/bench-throttle.py --size-mb 200 --rate-mib 4 --port 8099
"""

from __future__ import annotations

import argparse
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

CHUNK_BYTES = 64 * 1024
ZERO_CHUNK = b"\0" * CHUNK_BYTES


class ThrottledServer(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def __init__(self, addr, total_bytes: int, rate_bytes_per_sec: float):
        super().__init__(addr, ThrottledHandler)
        self.total_bytes = total_bytes
        self.rate_bytes_per_sec = rate_bytes_per_sec


def parse_range(header: str, total: int) -> tuple[int, int] | None:
    """Parses a single ``bytes=`` range. Returns inclusive (start, end) or None if unsatisfiable."""
    if not header.startswith("bytes="):
        return None
    spec = header[len("bytes=") :].split(",")[0].strip()
    if "-" not in spec:
        return None
    raw_start, raw_end = spec.split("-", 1)
    try:
        if not raw_start:
            # Suffix range: last N bytes.
            suffix = int(raw_end)
            if suffix <= 0:
                return None
            start = max(total - suffix, 0)
            end = total - 1
        else:
            start = int(raw_start)
            end = int(raw_end) if raw_end else total - 1
    except ValueError:
        return None
    if start < 0 or start >= total or end < start:
        return None
    return start, min(end, total - 1)


class ThrottledHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server: ThrottledServer

    def log_message(self, fmt: str, *args) -> None:  # noqa: D102 - silence access log
        if getattr(self.server, "verbose", False):
            sys.stderr.write("%s - %s\n" % (self.address_string(), fmt % args))

    def do_HEAD(self) -> None:  # noqa: N802 - http.server API
        self._serve(send_body=False)

    def do_GET(self) -> None:  # noqa: N802 - http.server API
        self._serve(send_body=True)

    def _serve(self, send_body: bool) -> None:
        total = self.server.total_bytes
        header = self.headers.get("Range")
        if header:
            span = parse_range(header, total)
            if span is None:
                self.send_response(416)
                self.send_header("Content-Range", f"bytes */{total}")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            start, end = span
            self.send_response(206)
            self.send_header("Content-Range", f"bytes {start}-{end}/{total}")
        else:
            start, end = 0, total - 1
            self.send_response(200)

        length = end - start + 1
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Length", str(length))
        self.send_header("Accept-Ranges", "bytes")
        self.send_header("ETag", '"bench-throttle-v1"')
        self.end_headers()
        if not send_body:
            return

        remaining = length
        rate = self.server.rate_bytes_per_sec
        while remaining > 0:
            n = min(CHUNK_BYTES, remaining)
            try:
                self.wfile.write(ZERO_CHUNK[:n] if n < CHUNK_BYTES else ZERO_CHUNK)
                self.wfile.flush()
            except (BrokenPipeError, ConnectionResetError):
                return
            remaining -= n
            if rate > 0:
                time.sleep(n / rate)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--size-mb", type=float, default=200.0, help="served file size in MiB")
    parser.add_argument(
        "--rate-mib",
        type=float,
        default=4.0,
        help="per-connection throughput cap in MiB/s (0 = unthrottled)",
    )
    parser.add_argument("--port", type=int, default=8099)
    parser.add_argument("--bind", default="0.0.0.0", help="listen address")
    parser.add_argument("--verbose", action="store_true", help="log every request")
    args = parser.parse_args()

    total_bytes = int(args.size_mb * 1024 * 1024)
    rate = args.rate_mib * 1024 * 1024
    server = ThrottledServer((args.bind, args.port), total_bytes, rate)
    server.verbose = args.verbose
    print(
        f"bench-throttle: serving {args.size_mb:g} MiB at {args.rate_mib:g} MiB/s per connection "
        f"on http://{args.bind}:{args.port}/file.bin",
        flush=True,
    )
    try:
        server.serve_forever(poll_interval=0.2)
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
