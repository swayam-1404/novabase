# SECURITY_REPORT.md - NovaDB Security Assessment (D: worktree)

> **Remediated build (2026-12-14):** request pipelining/framing, persistent sessions, blocking
> accepted streams and an event-driven accept loop are now in place. TLS and per-token rate
> limiting remain open; the transport assumption is loopback plus an operator-provided
> encrypted tunnel. See **REMEDIATION_REPORT.md** §6.

**Audit date:** 2026-12-14
**Scope:** `crates/nova-auth`, `crates/nova-server` (+ protocol), `crates/nova-executor` (query surface), `crates/nova-storage` (at-rest)
**Method:** source review + live probes against `nova-server` on a loopback port with an isolated data directory.

---

## 1. Verdict

Security is **materially better than the previous build**: authentication is now mandatory for the shipped server, passwords use Argon2id with per-user salts, unknown-user authentication runs a dummy hash (timing equalisation), secrets are redacted from `Debug`, and the data directory is exclusively locked.

It is still **not production-safe**: credentials travel in plaintext because there is no TLS, there is no query deadline or rate limit, and any authorized client can trivially block the single global backend with a large write (40.9 s at 10K).

**Security score: 3.5 / 10** — reasonable primitives, no transport security, no DoS resistance, no operational controls.

---

## 2. Authentication and authorization (source review)

| Control | State | Notes |
|---|---|---|
| Password hashing | **Good** | Argon2id, 16-byte salt, `MIN_PASSWORD_BYTES = 8`, max 1024 |
| Unknown-user timing | **Good** | `dummy_hash` verified for missing users |
| Secret redaction | **Good** | `AuthService`/`SessionToken` `Debug` prints `[REDACTED]` |
| Session storage | Partial | In-memory `BTreeMap`; sessions vanish on restart; **no expiry** |
| Token generation | Partial | 32 random bytes (256-bit) hex; operator-supplied token accepted via `register_session` |
| Token comparison | Weak | `BTreeMap::get` — not constant-time (low practical risk at 256 bits) |
| RBAC | **Good** | `ReadOnly` / `ReadWrite` / `Admin` mapped to `Read` / `Write` / `Manage` per command |
| Default posture | **Good** | Server refuses to start without `NOVADB_ADMIN_TOKEN`; binds `127.0.0.1:7400` by default |
| Auth bypass | None found | Unauthenticated request → `ErrorCode::Authentication`; `:collections` requires `Read` |

Live check:

```
:collections (no token)        -> Authentication error  (pass)
:collections (token, ReadOnly) -> "bench\t945\n"        (pass)
students.insert (ReadOnly)     -> Authorization error   (covered by repo test)
```

---

## 3. Transport security — FAIL

- No TLS anywhere: `TcpListener` accepts raw TCP. A bearer token, all queries and all documents cross the network in plaintext.
- `--listen 0.0.0.0:PORT` is accepted with no warning and no encryption.
- No HSTS/certificate story, no mutual TLS, no token rotation/revocation API (only process restart).

**Risk:** high the moment the server is exposed beyond loopback.
**Remediation:** `rustls` with operator-provided cert/key; refuse non-loopback bind without `--tls`.

---

## 4. Authorization granularity — PARTIAL

- Authorization is per *command class*, not per collection: a `ReadOnly` user can read every collection; `ReadWrite` can write every collection.
- `:collections` is classified `Read` and returns collection names and document counts to any authenticated reader.
- No row-level or field-level policy.

**Remediation:** per-collection ACLs; document the current model explicitly.

---

## 5. Denial of service — FAIL

| Vector | Evidence |
|---|---|
| One slow write blocks everything | Global `Mutex<B>`; a 10K insert holds it for 40.9 s |
| Unbounded result work | `max_payload_bytes` (1 MiB) caps the *response*, not the work: `bench.get {}` scans 1M docs in 1.36 s before truncation |
| No query deadline | client timeout 5 s abandons the request, but the server keeps executing and **commits** it (B-04) |
| Connection exhaustion | `max_connections = 64`, thread-per-connection; rejects beyond that with a busy response, but each accepted connection consumes a thread for up to 5 s |
| Retry amplification | Clients see timeouts while writes commit; naive retries duplicate work and load |
| No rate limiting | none per token, per IP, or global |

**Remediation:** cancel tokens/deadlines propagated into execution, per-statement work budget, read-only replica for scans, token-bucket rate limits, and idempotency keys so retries are safe.

---

## 6. Data at rest — PARTIAL

- The snapshot is checksummed (corruption is detected), but **not encrypted**.
- The database directory is locked with `fs2` and permissions default to the creating user; on Windows there is no ACL hardening.
- Snapshot temp files (`.tmp*`) contain full document data and are left behind after a crash (B-12); they are readable by anyone with directory access.
- No secure-erase / key management.

**Remediation:** document "unencrypted at rest"; optionally encrypt pages with an operator key; sweep temp files on open.

---

## 7. Input validation — MOSTLY GOOD

- Protocol enforces `max_payload_bytes` on read and write; malformed frames return typed errors.
- Snapshot reader validates a magic format record and per-record kinds; corrupt snapshots return `Corruption` instead of panicking.
- `:collections` rejects names containing `\n`, `\r`, `\t` and caps output size.
- NovaQL parser is hand-written, no `eval`, no shell/SQL passthrough found.

Gaps: no fuzzing of the protocol or parser; no property tests for the snapshot decoder.

---

## 8. Logging and auditability — FAIL

- The server prints a single "listening on" line.
- No structured logs, no per-query audit trail (principal, command, collection, outcome, duration), no failed-auth logging, no metrics endpoint.
- Errors returned to clients can include OS paths (e.g. `cannot lock database directory <path>`); acceptable for an operator CLI, not for a multi-tenant service.

**Remediation:** JSON-lines audit log with principal/command/outcome; redact paths; Prometheus metrics; health endpoint.

---

## 9. Supply chain — NOT VERIFIED

- `Cargo.lock` is committed.
- `cargo audit` and `cargo deny` were **not run** (not installed in the audit environment); this is a coverage gap, not a pass.
- `cargo clippy -D warnings` fails (B-14), so the lint gate is red.
- Workspace declares no `rust-version` (MSRV).

---

## 10. Findings summary

| ID | Severity | Finding |
|---|---|---|
| S-01 | P1 | No TLS; bearer tokens and data in plaintext |
| S-02 | P1 | No query deadline / work budget; one 10K write blocks all clients for 40.9 s |
| S-03 | P1 | Timeout + commit ambiguity enables duplicate/unintended writes (B-04) |
| S-04 | P2 | No rate limiting, lockout, or auth-failure logging |
| S-05 | P2 | Data and orphan temp snapshots unencrypted at rest |
| S-06 | P2 | No audit log, metrics, or health endpoint |
| S-07 | P3 | Token comparison not constant-time; sessions never expire |
| S-08 | P3 | `cargo audit` / `cargo deny` not part of CI |

**Positive:** mandatory auth, Argon2id, dummy-hash timing defence, RBAC, secret redaction, exclusive DB lock, typed protocol errors, checksummed snapshots.

---

*Relevant code: `crates/nova-auth/src/lib.rs`, `crates/nova-server/src/lib.rs`, `crates/nova-server/src/protocol.rs`, `crates/nova-executor/src/persistent.rs`.*
