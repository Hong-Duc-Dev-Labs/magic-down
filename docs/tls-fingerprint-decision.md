# Phase 03 decision — TLS fingerprint profiles

Date: 2026-12-12. Host: Windows 11 x64, Rust 1.99.1 MSVC, shared target `D:/Dev/.cargo-target`.

## Spike results (timeboxed)

| Candidate | Registry state | Result |
|---|---|---|
| `rquest` | `cargo info rquest` -> **not found in crates.io index**; search shows only a `0.0.0` placeholder. The project renamed itself to `wreq` (0x676e67). | Unavailable under its documented name. |
| `rquest-util` (the crate that actually ships JA3/JA4 Chrome/Firefox/Safari profiles) | v2.2.1, **GPL-3.0** | Cannot ship in this MIT project; using it would create a GPL derivative. |
| `impit` | v0.1.0, description "Parking space for a better package." | Not a usable HTTP client crate. |
| `wreq` 6.0.0-rc.31 (successor, Apache-2.0) | Downloads and compiles patch/deps, then fails building BoringSSL. | **Build blocker (reproduced):** `btls-sys` invokes `cmake` with generator `MinGW Makefiles`; CMake resolves to `cl` (MSVC) which is not on PATH: `The CMAKE_C_COMPILER: cl is not a full path and was not found in PATH`. Failure at 253.7 s into the build. Requires a full MSVC/VS C++ toolchain (or a correctly configured MinGW cmake) on every build machine and in CI. |

Scratch crates lived outside the repo (`%TEMP%\tls-spike`, `%TEMP%\tls-reqwest`); nothing was added to the workspace.

## Measured fallback fingerprint (shipped implementation)

`reqwest 0.12.28` + `rustls 0.23.49`, measured through `https://tls.peet.ws/api/all`:

```
JA3      771,4866-4865-4867-49196-49195-52393-49200-49199-52392-255,5-10-23-45-13-43-35-51-0-16-11,24-29-23,0
JA3 hash 772851023c5bad1cdd21f8c11e813d5a
JA4      t13d1011h2_61a7ad8aa9b6_3fcd1a44f3e3
HTTP/2   ENABLE_PUSH=0, INITIAL_WINDOW_SIZE=2097152, MAX_FRAME_SIZE=16384, MAX_HEADER_LIST_SIZE=16384
         Akamai hash 9b5dcd077a77c5e324b91d8cc306fd5a
```

Chrome/Firefox/Safari ClientHello and HTTP/2 SETTINGS are therefore **not** reproduced by the shipped client.

## Decision

Ship the **header + HTTP/2 parity fallback**:

- `ClientProfile` (`chrome-131-windows`, `chrome-131-macos`, `firefox-133-windows`, `safari-18-macos`) selects a browser-consistent header set: UA, `sec-ch-ua*`, `Accept`, `Accept-Language`, `Sec-Fetch-*`.
- HTTP/2 tuning is enabled (`http2_adaptive_window`, keep-alive) but SETTINGS frames remain hyper defaults.
- Resolution order: per-download -> per-host remembered -> global default.
- One-shot 403/429 retry switches browser family and remembers the winner per host; no loops.
- Client cache is bounded to 4 entries.

## Remaining gap (explicit)

1. TLS ClientHello (JA3/JA4) and HTTP/2 SETTINGS do not match the selected browser. CDNs that gate on TLS/JA3 rather than headers will still block.
2. Closing the gap requires a BoringSSL-based client plus permissively licensed emulation profiles. The ecosystem's profile definitions are GPL-3.0 (`rquest-util`), so an MIT-compatible path needs either a clean-room profile table or a licensing decision from the maintainer.
3. Revisit when `wreq` ships reproducible Windows MSVC builds without a manual `cl`/VS environment, or when its emulation data is re-licensed.

## Verification in this repository

- `crates/magicdown-core/tests/tls_profile_integration.rs`: header assertions (UA, `sec-ch-ua`, `sec-ch-ua-platform`, `Accept-Language`), profile DB round-trip, 403 retry-once, per-host learning.
- `crates/magicdown-core/src/http_client.rs` unit tests cover profile parsing, resolution order and explicit-header precedence.
