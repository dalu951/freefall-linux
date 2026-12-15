# Security evidence: Linux Edition (PR 1)

Scanner and regression evidence for the security-sensitive surfaces this
change touches. Re-run everything with `make ci-security` and the tests named
below; CI runs the same gates on every pull request (jobs `gitleaks`,
`leak-scan`, `audit`, `workflows`, plus CodeQL and Scorecard).

## Touched surfaces

| Path | Why it is sensitive | Guard |
| --- | --- | --- |
| `clients/core/src/session.rs` | New screen capture right after a batch acts (core settle) | `clients/core/tests/security_settle.rs` |
| `src/freefall/live/agent.py` | Key names in the live voice agent's prompt | `tests/test_security_linux_live.py` |
| `src/freefall/act/*`, `cli.py` | Linux must fail closed: no input backend, no input monitor | `tests/test_security_linux_live.py`, `tests/test_linux_doctor.py` |
| `src/freefall/safety/gate.py` | Risk check judges element text when the client names the target | `tests/test_risk_image.py` |
| `.github/workflows/*.yml` | macOS/Windows jobs moved to manual dispatch; release stays a draft | actionlint + zizmor |

## Regression guarantees (tested)

- No after-action frame once Esc twice stopped the session.
- No after-action frame in Guide or Dry-run, or when no command acted.
- The after-action frame of a private session is cropped to the bound window.
- A reused PID (same PID, other start time) blocks the after-action frame.
- On Linux the Python brain has no live input backend and reports its input
  monitor as off, so `run --live` refuses to start.
- Protocol v1 (`freefall-protocol.v1.json`, `Protocol.swift`) is unchanged
  (`make ci-schema`).

## Scanner results (`make ci-security`, branch `feat/linux-edition`)

| Gate | Tool | Result |
| --- | --- | --- |
| Secrets in history | gitleaks (39 commits) | no leaks found |
| LAN IPs, home paths, e-mails | `scripts/ci/gate.py leaks` | ok |
| Python dependencies | pip-audit (`--strict`, pinned and hashed) | no known vulnerabilities |
| Rust dependencies | cargo-deny (`--locked`) | advisories, bans, licenses, sources ok |
| Workflows | actionlint, zizmor (min severity low) | no findings |
| Pins and conflicts | `scripts/ci/gate.py pins`, `conflicts` | ok |
