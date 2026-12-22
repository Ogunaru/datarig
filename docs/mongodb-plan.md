# MongoDB and MongoDB Atlas Support Plan

Status: **Phase 0 complete** on branch `feat/mongodb-support` (commit `43a5575`, branched from `main` at `fe2ff65`). Ready to start **Phase 1**.

## Locked Architectural Decisions

MongoDB Atlas support is **in MVP (Phase 1) scope** alongside local standalone and replica-set servers.

1. **Driver stack**: Custom pure-Rust `OP_MSG` client built on `bson 3.1.0`, `hickory-resolver 0.26.4`, `stringprep 0.1.5`, and existing workspace crates (`ring`, `data-encoding`, `zeroize`, `tokio`, `serde`, `serde_json`, `datarig-tls`, `datarig-ssh` over `BoxedStream`).
2. **MongoDB Atlas in MVP**:
   - `mongodb+srv://` DNS SRV (`_mongodb._tcp.<host>`) and TXT (`<host>`) seedlist discovery (rejected over single-host SSH tunnels).
   - Validate every SRV target with `mongo_uri::validate_srv_target()` (parent-domain check, single trailing dot stripped) and enforce at most one TXT record merged via `mongo_uri::merge_txt_options()` (`authSource`, `replicaSet`, `loadBalanced` only; URI options take precedence).
   - `effective_tls()` defaults to `TlsMode::VerifyFull` (`rustls-platform-verifier`, zero bundled roots). Do not allow silent `TlsMode::Prefer` downgrade: MongoDB speaks TLS from byte 0. Pass the dialed hostname (never the tunnel endpoint) as SNI / certificate verification target.
   - `hello` handshake with `application.name: "datarig"`, optional `speculativeAuthenticate`, replica-set primary discovery (when not `directConnection=true`), and `loadBalanced: true` (reject combos with `replicaSet`, `directConnection=true`, or multiple hosts; require `serviceId` in the `hello` reply; stay pinned to the single connection).
   - `SCRAM-SHA-256` via `ring` (`PBKDF2_HMAC_SHA256`, `HMAC_SHA256`, `SHA256`, `SystemRandom`, `verify_slices_are_equal`), `stringprep::saslprep`, `data-encoding`, and `zeroize`: reject `\0` in username/password, escape `=`/`=3D` and `,`/`=2C`, enforce iteration floor `i >= 4096`, authenticate against `auth_source()`, and verify `ServerSignature` in constant time.
   - Database listing via `{ listDatabases: 1, authorizedDatabases: true, nameOnly: true }` on `admin` with fallback to the URI database (probing `listCollections`) on `Unauthorized` (code 13) or older servers.
3. **Language abstraction**: Add `Language::Mongo` (not a fake `Dialect::Mongo`) using the Phase 0 `Language::engine()` and `Language::sql_dialect() -> Option<Dialect>` split.
4. **Query editor syntax (MVP)**: Strict JSON / Extended JSON command documents (for example `{"find": "customers", "filter": {"tier": "pro"}, "limit": 50}`), split on balanced top-level `{...}` object boundaries. A single shared JSON command parser and `Classifier::Mongo` in `datarig-core` drive both TUI safety prompts and driver read-only allowlisting:
   - Allowed read commands: `find`, `countDocuments`, `distinct`, pure-read `aggregate` (rejecting `$out`, `$merge`, `$function`, `$accumulator`, `$where`), `listCollections`, `listIndexes`, and `collStats`.
   - Reject unparsed JSON, deprecated `count` ambiguity, write/admin commands, and `$where`/`$function`/`$accumulator` on read-only sessions.
5. **Result model (MVP)**: Fixed column list per result for compatibility with `RowStore`, `SpillFile`, `ParquetWriter`, and `XlsxWriter`: `_id` first, deterministic sampled top-level keys, and an `_extra` JSON catch-all column (or optional single `_doc` toggle). Serialize nested documents/arrays and BSON scalars with `ValueKind::Json` using Canonical Extended JSON v2 (`ColumnMeta::json = true` so `grid::viewer_text_of()` pretty-prints automatically).

## Empirical Phase 0 Spike (`rustc 1.93.0`, `edition = "2024"`)

Measured with `[profile.release]` (`lto = true`, `codegen-units = 1`, `strip = true`) against datarig's `34.92 MiB` baseline (`0.55.0`) and `crates/bench/budgets.toml` limit `binary_mib_max = 38.0` (`~3.1 MiB` headroom):

| Scratch package | Stripped size | Delta vs baseline | C / `-sys` / `deny.toml` findings |
| --- | ---: | ---: | --- |
| `baseline` (`tokio`) | `0.498 MiB` | `+0.000 MiB` | None |
| `test-a-bson` (`+ bson 3.1.0, serde_json`) | `0.699 MiB` | `+0.200 MiB` | None |
| `test-a-hickory` (`+ hickory-resolver 0.26.4, once_cell`) | `1.728 MiB` | `+1.230 MiB` | None |
| `test-a-opmsg` (`+ ring` SCRAM / `OP_MSG`) | `1.894 MiB` | `+1.396 MiB` | Only existing `ring`; passes `deny.toml` across all 5 targets |
| `test-b-mongodb` (`mongodb 3.10.2`: `compat-3-3-0, bson-3, rustls-tls, dns-resolver`) | `6.572 MiB` | `+6.074 MiB` | Fails `deny.toml`: `webpki-roots 1.0.12` (`CDLA-Permissive-2.0`) and `tiny-keccak 2.0.2` (`CC0-1.0`) |

- **Projected binary size**: Test A is `~36.2 MiB` (`+1.23 MiB` net new over `34.92 MiB`, leaving `~1.8 MiB` headroom). Test B (`mongodb 3.10.2`) projects to `~39.7 MiB` (exceeds `38.0 MiB`), fails `deny.toml`, and still lacks `Arc<rustls::ClientConfig>` / `ServerName` and custom `DialerRef` stream hooks (forcing vendoring).
- **Crate details**:
  - `bson 3.1.0`: MSRV `1.81`, `MIT`, 0 OSV vulns. With `default-features = false`, `compat-3-0-0` is required; `into_canonical_extjson()` and `into_relaxed_extjson()` live on `Bson` (not `Document`) and require both `serde` and `serde_json-1`.
  - `hickory-resolver 0.26.4`: MSRV `1.88`, `MIT OR Apache-2.0`, 0 OSV vulns (`0.25.2` has 3 vulnerabilities). Note: it enables `once_cell/critical-section` without `std`; standalone binaries/tests fail to link with undefined `_critical_section_1_0_release` unless `once_cell/std` is unified (datarig unifies it via `rustls`/`tiberius`/`tracing-core`, so verify standalone `cargo test -p datarig-driver-mongodb` in Phase 1).
  - `mongodb 3.10.2`: MSRV `1.88` (last `ring`-based release; fixes `CVE-2026-120673`, `CVE-2026-126838`, `CVE-2026-129923`, `CVE-2026-135897`). `mongodb 3.11.0` bumped MSRV to `1.94.1` and removed `ring` in favor of `aws-lc-rs`.
- **Phase 1 dependency additions**:
  - Root `Cargo.toml` `[workspace.dependencies]`:
    ```toml
    bson = { version = "3.1.0", default-features = false, features = ["compat-3-0-0", "serde", "serde_json-1"] }
    hickory-resolver = { version = "0.26.4", default-features = false, features = ["tokio", "system-config"] }
    stringprep = "0.1.5"
    ```
  - `crates/drivers/mongodb/Cargo.toml` `[dependencies]`:
    ```toml
    bson.workspace = true
    data-encoding.workspace = true
    datarig-core.workspace = true
    datarig-tls.workspace = true
    futures.workspace = true
    hickory-resolver.workspace = true
    ring.workspace = true
    serde.workspace = true
    serde_json.workspace = true
    stringprep.workspace = true
    tokio = { workspace = true, features = ["io-util", "macros", "net", "rt", "sync", "time"] }
    zeroize.workspace = true
    ```

## Phase 0 Completed Work (`43a5575`)

- **Core decoupling**:
  - `crates/core/src/sql/dialect.rs`: added `Language::engine(self) -> EngineId`, replaced `Language::dialect(self)` with `Language::sql_dialect(self) -> Option<Dialect>`.
  - `crates/core/src/engine/spec.rs`, all 5 engine specs (`postgres`, `mysql`, `mariadb`, `sqlite`, `sqlserver`), and `crates/core/src/engine/rules.rs`: updated `RiskRules::new_classifier`, `EditRules::keeps_pending`, and `SortRules::name` to take `Language` (zero default trait bodies).
  - Updated all `.dialect()` callers across `crates/core/`, `crates/drivers/{mssql,mysql}/`, `crates/bench/`, and `crates/tui/` (`App::tab_dialect -> Option<Dialect>`, `DbCommand::Judged` receives `sql_dialect()`, `run_read_in`/`QuickPurpose::Bind` take `Language`).
- **Atlas-ready URI groundwork**:
  - `crates/core/src/profile/dsn.rs`: extended `dsn::is_url()` for `sqlserver://`, `mssql://`, `mongodb://`, and `mongodb+srv://`.
  - `crates/core/src/profile/mongo_uri.rs` + `crates/core/src/profile/mongo_uri/tests.rs`: pure-Rust parser with `MongoHost`, `MongoUri` (manual `Debug` redacting `password` and `tlsCertificateKeyFilePassword` case-insensitively), `MongoUriError`, `parse()`, `param()` (CI), `effective_tls()` (evaluates all `tls` else all `ssl` else `self.srv`, failing closed to `true` on unrecognized or conflicting values), `auth_source()`, `validate_srv_target()` (strips single trailing `.`, runs `validate_srv_host()`, checks parent domain), and `merge_txt_options()` (allows `authSource`/`replicaSet`/`loadBalanced` only, rejects case-insensitive duplicates before mutating, URI wins).
  - `crates/core/src/profile.rs`: updated `ConnectionConfig::exposed()` to evaluate `mongo_uri::parse()`.
  - `Cargo.toml`: updated stale `21 MiB` budget comment to `38.0 MiB`.
- **Local MongoDB and Atlas-like dev/test infrastructure (`dev/`)**:
  - `dev/docker-compose.yml`: profile-gated `mongodb` (`mongo:8.0`, port `57017:27017`, auth enabled) and `mongodb-rs` (`mongo:8.0`, port `57019:27017`, `--replSet rs0`). Note: `mongodb-rs` runs without `--auth`/`--keyFile` for RS/transaction tests.
  - `dev/init-mongo/01-seed.js` and `dev/init-mongo/init-rs.sh`: Atlas-like users (`datarig`: `readWrite` on `datarig` and `shop` only; `datarig_ro`: `read` on `shop` only), `shop.customers` (NFC/NFD Hangul via `\uXXXX`, CJK, emoji/ZWJ, nested docs/arrays, `ObjectId`/`Date`/`Decimal128`/`Long`/`Int32`/`Double`/`BinData`/`UUID`/`RegExp`/explicit `null` vs omitted, indexes), `shop.heterogeneous`, `shop.events` (5,000 docs + compound/TTL indexes), `shop.active_customers` view, `shop.validated_orders` (`$jsonSchema`), and `datarig.notes`.
  - `dev/tls/make-certs.sh` (`DNS:mongo-tls.test` SAN + mode-`600` `server.pem`), `dev/tls/up-mongo.sh` (`zz_datarig_mongo_tls`, port `57018`, `--tlsMode requireTLS --tlsAllowConnectionsWithoutCertificates`), `dev/tls/down.sh`, `dev/ssh/sshd_config` (`PermitOpen` adds `mongodb:27017 mongo-tls.test:27017`), and `dev/README.md`.
  - `dev/tls/up.sh` and `.github/` were left untouched for CI.
- **Verified baseline**: `cargo test -p datarig-core` (`1485 passed`, including `engine_seam`, `engine_conformance`, `architecture_doc`, `mongo_uri`, `dsn`, `profile`), `cargo test -p datarig-tui --lib` (`751 passed`), `cargo check --workspace --tests`, `cargo clippy --workspace --all-targets -- -D warnings`, and live `mongo:8.0` smoke tests on `mongodb`, `mongodb-rs`, and `up-mongo.sh` all passed (note: on MongoDB 8.0, `listDatabases: 1` returns authorized DBs for `datarig`/`datarig_ro` while `authorizedDatabases: false` fails with `Unauthorized`).

## Repo Guardrails and Pitfalls

- **`crates/core/tests/engine_seam.rs`** + `crates/core/tests/engine_seam/budget.toml`: zero leaks allowed for `EngineId`, `Dialect`, `EngineFacts`, `ExplainFormat`, `EditFormat`, `MonitorFormat`. No catch-all arms, no boolean variant tests, no default bodies in `crates/core/src/engine/spec.rs`, and no aliases. Update the `SEAM` allowlist if adding `crates/core/src/mongo/`.
- **`crates/core/tests/engine_conformance.rs`**: 17 tables + 3 `golden_*` must answer for every engine. Update `engines_are_the_registrys()` when introducing `Language::Mongo` without a fake `Dialect`.
- **`crates/core/tests/architecture_doc.rs`**: add `datarig-driver-mongodb` row, exact `Depends on`, and ASCII diagram entry in `docs/architecture.md`. Follow the "Adding an engine" checklist in `docs/architecture.md`.
- **`crates/tui/tests/book_refs.rs`**: `docs/*.md` must contain no Hangul and no local absolute paths.
- **`crates/i18n/locales/{en,ko}/`**: 25 mirrored TOML files; every new UI key must exist in both `en` and `ko` with matching placeholders.
- **Tooling**: `rust-toolchain.toml` pins `1.93.0`, `[workspace.lints.rust] unsafe_code = "forbid"`, `deny.toml` checks `all-features = true`, and `crates/bench/budgets.toml` enforces `binary_mib_max = 38.0`.
- **Minor Phase 0 carry-overs**:
  - `ConnectionConfig::tls()` in `crates/core/src/profile.rs` currently reads DSN parameters only for `Scheme::Postgres`; wire MongoDB `effective_tls()`/`tls`/`ssl`/CA parameters in Phase 1.
  - `crates/tui/src/app/copy.rs` and `crates/tui/src/app/export.rs` currently reuse `ReadElsewhere` / `ExportWhyReadElsewhere` for non-SQL SQL-format refusals; add a dedicated label in Phase 2/3.

## Phase 1 Checklist (MVP Read-Only + Atlas)

### Core (`crates/core/`)
- [ ] Add `EngineId::MongoDb`, `EngineFacts::MongoDb(MongoFacts)`, `crates/core/src/engine/mongodb.rs` (`SPEC`, `Hierarchy::SchemaOnly`, `Transport::Network { scheme: Scheme::MongoDb, ssh: true }`), and wire `crates/core/src/engine.rs` and `crates/core/src/engine/facts.rs`.
- [ ] Add `Language::Mongo` in `crates/core/src/sql/dialect.rs`; add `Scheme::MongoDb` in `crates/core/src/profile/dsn.rs`; update `crates/core/src/tls.rs` (no `TlsMode::Prefer` downgrade for MongoDB) and `ConnectionConfig::tls()` in `crates/core/src/profile.rs`.
- [ ] Add shared strict JSON command parser + `Classifier::Mongo` (and update `engine_seam.rs` `SEAM` allowlist if placing it under `crates/core/src/mongo/`).
- [ ] Gate unbuilt/unsupported features cleanly: `edit`, `ddl`, `monitor`, `tx.manual_commit`, `filter`, `plan` -> `Fact::No(Why::NotBuilt)`; `links`, `invisible`, `read_only_calls`, `read_only_extensions`, SQL export/copy -> `Fact::No(Why::NotOnEngine)`.
- [ ] Update `crates/core/tests/engine_conformance.rs` and `docs/architecture.md` (`architecture_doc.rs`).

### Driver (`crates/drivers/mongodb/`)
- [ ] Create `crates/drivers/mongodb` using the dependency list above; register it in root `Cargo.toml` (`members` and `[workspace.dependencies]`), `crates/tui/Cargo.toml`, and `crates/tui/src/drivers.rs`.
- [ ] Implement `OP_MSG` framing (opcode `2013`, enforcing `maxMessageSizeBytes`, `maxBsonObjectSize`, `maxWireVersion`) over `BoxedStream` / `datarig_tls::Connector`.
- [ ] Implement Atlas `mongodb+srv://` resolution with `hickory-resolver`, `validate_srv_target()`, single-TXT check, `merge_txt_options()`, `hello` handshake, RS primary discovery, `loadBalanced: true`, and SSH `directConnection=true` enforcement.
- [ ] Implement `SCRAM-SHA-256` auth (`\0` check, `saslprep`, `i >= 4096`, constant-time signature check, `zeroize`).
- [ ] Implement `Driver` (`connect`, `ping`), `SessionRole::{Query, Meta}` (`Monitor` -> `NotSupported`), `listDatabases` with `authorizedDatabases: true` and fallback, `listCollections`/views, `listIndexes`, `$jsonSchema` validator introspection, `maxTimeMS` + `killOp` cancel + `killCursors`, and optional `connectionStatus` read-only proof.
- [ ] Return `_id` + deterministic sampled top-level keys + `_extra` as `ValueKind::Json` Canonical Extended JSON v2 (`ColumnMeta::json = true`).
- [ ] Confirm standalone `cargo test -p datarig-driver-mongodb` links without `_critical_section_1_0_release` issues (unify `once_cell/std` if needed).
- [ ] Add `crates/drivers/mongodb/tests/integration_mongodb.rs` gated on `DATARIG_TEST_MONGO_URL`, `DATARIG_TEST_MONGO_ADMIN_URL`, `DATARIG_TEST_MONGO_RO_URL`, `DATARIG_TEST_MONGO_TLS_URL`, `DATARIG_TEST_MONGO_ATLAS_URL`, and `DATARIG_REQUIRE_MONGO`.

### TUI and i18n (`crates/tui/`, `crates/i18n/`)
- [ ] Add `("mongodb", "MongoDB")` to `DRIVERS` in `crates/tui/src/app/profiles.rs` and its glyph to `DRIVERS` in `crates/tui/src/icons.rs` (update driver-list snapshot test).
- [ ] Support MongoDB URI query parameters (`authSource`, `replicaSet`, `directConnection`, `loadBalanced`, `tls`) and raw multi-host / `mongodb+srv://` preservation in `profiles.rs`; hide Startup SQL fields for MongoDB profiles.
- [ ] Add JSON command editor lexing/highlighting/balancing (top-level balanced `{...}` command spans).
- [ ] Render `Collections`/`Views` explorer labels (update `crates/i18n/locales/{en,ko}/explorer.toml` and `widgets/{explorer,tree}.rs`) and `Structure` (indexes, validator, sampled fields).

### Phase 1 Exit Gates
- `cargo test -p datarig-core` (`engine_seam`, `engine_conformance`, `architecture_doc`)
- `cargo test -p datarig-driver-mongodb` (unit + integration against `dev/` standalone, `mongodb-rs`, `up-mongo.sh`, and optional Atlas URL)
- `cargo test -p datarig-tui` (including `book_refs` and updated snapshot tests)
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo deny check` and release binary size check (`<= 38.0 MiB` per `crates/bench/budgets.toml`)

## Phase 2 and Phase 3 Roadmap

- **Phase 2**: Relaxed-for-display / Canonical-for-copy-and-filter EJSON split; `DbEvent::ColumnsGrown` or missing-vs-`null`-vs-`undefined` tags + BSON type sidecar (`spill.rs` version bump); non-SQL collection query bar (`Filter`, `Sort`, `Limit`, projection); aggregation-pipeline `group_count`; `_id` keyset export; `ExplainFormat::MongoExplain` + `Plan`/`PlanNode` decoder; sparse JSON/NDJSON export; JSON formatter; completion (commands, collections, `$` operators, dot-paths); optional non-JS `db.<coll>.find(...)` sugar; `docs/site/src/guide/mongodb.md`.
- **Phase 3**: `EditFormat::Mongo` + `_id`-keyed JSON document editor popup (optimistic match on original EJSON, bypass SQL `lex_in`/`split_in`); destructive-command safety prompts (empty-filter `delete`/`update`, `drop`, `dropDatabase`, `$out`/`$merge`, `$where`/`$function`); topology-aware `MongoFacts` (`Standalone` / `ReplicaSet` / `Sharded`) for RS multi-doc transactions (no savepoints, no DDL); `MonitorFormat::MongoDb` + `StatementStamp::MongoOp` (`currentOp`/`serverStatus` + `killOp`); optional X.509/OIDC auth.

## Quick-Start Commands

```sh
# Bring up local dev servers (see dev/README.md)
docker compose -f dev/docker-compose.yml --profile mongodb up -d mongodb
docker compose -f dev/docker-compose.yml --profile mongodb-rs up -d mongodb-rs
sh dev/init-mongo/init-rs.sh
sh dev/tls/make-certs.sh && sh dev/tls/up-mongo.sh dev/tls/.fixture

# Core guardrails
cargo test -p datarig-core --test engine_seam --test engine_conformance --test architecture_doc
cargo test -p datarig-tui --test book_refs
```
