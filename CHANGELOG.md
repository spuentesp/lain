# Changelog

All notable changes to LAIN are documented here. Versions follow
[Semantic Versioning](https://semver.org/).

## [0.17.0] - 2026-12-15

### Added

- **QNX message passing contracts.** Lain links `resmgr_attach` /
  `name_attach` servers to `name_open` / `open` / `MsgSend` clients across
  repositories, with the C struct each send carries. The new
  `get_qnx_ipc_map` tool lists servers, clients, payload layouts, image
  entries and unresolved sites. `diff_contracts` reports a changed message
  struct as `LayoutChanged`, and a client whose own copy no longer matches as
  `DefinitionMismatch`. A path below a server registered with
  `_RESMGR_FLAG_DIR` binds to it as a heuristic. The fixture was checked
  against QNX 8.0 in QEMU (`tests/fixtures/qnx/qemu`). See
  `docs/protocol-coverage.md` for the limits.

### Changed

- **Indexing uses less memory.** The peak is 28% lower on Saleor (1,086 to
  786 MB) and 24% lower on NuttX (2,274 to 1,733 MB), with the same nodes and
  edges. Scan results no longer pile up ahead of the graph writer, the
  sensors share one buffer per source file (64 MB of text at most) instead of
  each copying it, and moving a repository into the combined graph no longer
  holds extra copies of its nodes and edges.

### Fixed

- **A C struct that contains itself could use all memory.** Only broken C has
  one, but the QNX sensor kept expanding it until memory ran out. It is now left
  as it is, and the expansion of nested structs has a limit.

## [0.16.3] - 2026-11-27

### Fixed

- **Agents claiming files at the same time could get "presence coordination
  unavailable" instead of a grant or a conflict.** Each claim holds the
  presence lock for a zoanthrope round trip, and a waiter gave up after a
  fixed 5 s, so with ten agents on a slow machine the last ones in the queue
  failed (seen as `linearizability_n10_stress` flaking on Windows CI). A
  claim now keeps waiting while other claims keep completing, up to 30 s,
  and still gives up after 5 s if the holder is stuck.
- **The gRPC consumer sensor held a parse tree of every Rust file at once.**
  Following wrapper methods takes two passes over a repository, and the
  first kept each file's tree-sitter tree for the second: about 0.85 GB on
  OpenShell (~780 Rust files), the largest part of a snapshot index job's
  peak. The second pass now parses each file again and drops it before the
  next: about 0.17 GB, at the cost of a second parse (+4 s per OpenShell
  job, ~14%). Same candidates either way.
- **Indexing a Rust repository built it.** rust-analyzer asks cargo for crate
  metadata, so it wrote the workspace's own `target/` — gigabytes of
  regenerable build output in a repository Lain was only asked to read. The
  Rust language server now gets a cargo target directory of Lain's own,
  under `~/.local/lain/lsp-target/`, one per workspace so two repositories
  never contend for the same cargo lock. An operator who already set
  `CARGO_TARGET_DIR` chose where cargo writes, and that choice is left
  alone.
- **On macOS a PR fetch still re-indexed the watched repo.** The watcher
  skips events that stay inside `.git` and leave HEAD alone, but FSEvents
  reports paths with symlinks resolved, so a checkout under a symlink (any
  macOS temp dir: `/var` -> `/private/var`) never matched its own `.git`.
  Both spellings now match.
- **The engine kept gigabytes of memory it no longer used.** libgit2,
  tree-sitter, zlib and the C++ runtime allocate through glibc, which
  keeps freed memory in its arenas, and Lain's own allocator (mimalloc)
  holds freed pages a while too. Startup, every snapshot build and every
  snapshot index job left 0.7–1.2 GB behind. The server now returns both
  allocators' free memory after each of them and once idle
  (`LAIN_HEAP_TRIM=0` turns it off; glibc builds only).
  Two PR analyses (NVIDIA/OpenShell #4995 then #6003) on the Parallax Fly
  image, whole container: peaks 5.3 / 6.2 GB -> 4.3 / 4.3 GB, at rest
  4.8 GB -> 2.8 GB, same wall time.
- **A snapshot job killed mid-index left its worktree and scratch graph
  behind for good** (the scratch graph in `$TMPDIR`, which is RAM on a
  tmpfs `/tmp`; an indexing error leaked it too). The scratch graph now
  lives under `<data_dir>/job-tmp/` and is removed on every exit path,
  and starting the snapshot workers removes what a crashed process left.
- **Index-cache entries of an older analyzer version stayed on disk** until
  the size budget reached them, though this build never reads them. The
  server now removes, at startup, those no build has used within the
  snapshot retention window (`LAIN_SNAPSHOT_RETENTION_DAYS`, default 7), so
  two versions sharing a data dir do not delete each other's cache.

### Added

- `LAIN_MEM_PROBE=1` logs RSS, swap and the peak since the previous probe
  for each snapshot build phase, index job and tool call;
  `scripts/measure_pr_memory.py` replays a Parallax PR analysis against a
  real server and reports them. `measure_snapshot_memory` reports the real
  per-phase peak (`VmHWM`) instead of the RSS at exit.

## [0.16.2] - 2026-11-25

### Fixed

- **A new commit re-indexed every repository of the federation.** A
  snapshot job indexed its repo from scratch even when the index cache
  already held the same commit — after a restart, or when an entry was
  baked into an image, one analysis re-paid the full indexing cost of
  every other repo in the workspace (NemoClaw: ~150 s and GBs of RSS).
  A snapshot job now reuses the cache entry it finds on disk,
  `prepare_snapshot` and restart recovery no longer queue cached repos
  at all, and claiming a queued job is one atomic step so two workers
  cannot index the same repo twice. A `git fetch` that only touches
  `.git` no longer rebuilds the live graph and relinks every federated
  repo. `LAIN_SNAPSHOT_RESIDENT_IDLE_SECS` (default `0` = off) drops
  resident snapshot federations no tool call holds, and the server no
  longer starts a second snapshot worker pool over the same data
  directory. Two PR analyses on the Parallax Fly image: peak
  6.6 GB -> 4.5 GB, settled 5.3 GB -> 3.3 GB.

## [0.16.1] - 2026-11-23

- **`lain prewarm` builds the startup checkpoint without serving.** It runs the server's
  own startup pipeline to completion and exits, so an image build or deploy hook can bake
  `startup-complete.json` and the next `lain server` restores the graph instead of
  re-indexing (minutes of CPU on a small VM). It exits non-zero and names the reason when
  no checkpoint could be published. `lain reindex` still does not write the checkpoint (it
  skips the relink and contract join), and now says so in the docs.
- **A startup that does not restore the checkpoint says why.** `federation startup cache
  miss: ...` names the failed gate (no record, drifted inputs, a repo not written by this
  build, changed output files), and a skipped publish names its cause (a repo `Degraded`,
  a dirty worktree, inputs changed mid-run) in place of "inputs changed or worktree is
  dirty" for all of them.
- **The server answers while it indexes.** Indexing ran its synchronous parsing, sensor
  scans and edge resolution directly on the tokio worker threads. With a few repos indexing
  at once on a small machine (workers = CPUs), every worker sat inside a scan and nothing
  polled the HTTP listener: `/health` and every tool call stalled for the length of a scan
  (8–15 s on three ~1,000-file repos pinned to 2 CPUs, minutes on a large federation, long
  enough for a client's handshake timeout to kill it). That work now runs off the async
  workers; the same measurement peaks at about 0.4 s.
- **Housekeeping.** Dependency bumps (serde_json, loom, jsonschema 0.61, proptest-state-machine
  0.9, three GitHub Actions); the nightly CI schedules are removed and CodeQL no longer runs on
  every PR push; the Linux release binary is built on Ubuntu 24.04 (documented floor).

## [0.16.0] - 2026-11-20

- **The file watcher no longer busy-loops on an idle repo.** It reacted to read-only
  access events (an `open`/`read` of the watched directory), and the indexer's own
  directory reads and git status raise exactly those, so every indexing pass scheduled
  the next one: thousands of passes per minute on an idle checkout, with the overlay
  refreshing continuously. Read-only access events are now dropped at the watcher
  callback; a completed write (`Close(Write)`), create, modify, remove and rename still
  trigger a pass. The index-budget file count is also walked at most once per ten minutes
  instead of on every pass. Measured on the watcher test repo: about 900 to 12,000 receiver
  cycles per run down to 2 (one per edit). Test-only: the fake daemons in
  `cli::oneshot`, `tests/oneshot_e2e.rs` and `tests/shared_daemon_mcp.rs` now reset
  accepted sockets to blocking, which macOS does not do for them.

- **The startup checkpoint is no longer skipped when the git sensor is briefly busy.**
  Publishing `startup-complete.json` used fail-fast git calls and gave up with
  `GitSensor mutex held by another thread` whenever anchor mining or a sibling
  index held the sensor, so a restart sometimes found no checkpoint (and the
  `federation_startup_cache` test failed on a quiet machine). The three calls
  now retry for up to five seconds; any other error still fails at once.
- **Startup no longer warns about, or degrades a repo for, a projection that raced a re-index.**
  A `Not found: Source/Target node ... not found` while projecting edges means
  the graph changed between projecting nodes and edges. It was logged at `WARN`
  and, at startup, marked the repo `degraded` until the next tick repaired it.
  The repo is now queued for another projection and nothing is reported; any
  other projection error still warns and degrades as before. The per-edge
  `cross-repo target ... not yet projected; upserting placeholder` line, an
  expected step, is now `debug`.
- **Blind-spot counts stop counting things that are not blind spots.**
  - The Rust gRPC sensor recorded one `RpcStubUnknown` for the whole repository
    whose count was the number of `.rs` files (774 for OpenShell). It now counts
    only Rust files that name a generated client type (`*_client::FooClient`) yet
    yielded no identified call, which is where an unfollowed wrapper could hide
    an RPC.
  - Dynamic SQL, dynamic ORM queries (SQL and Django sensors) and unclassified
    frontend values in test or fixture files no longer count in the coverage
    ledger. Their graph edges stay. NeMo Agent Toolkit's `OrmDynamicQuery` total
    was entirely test code, and NemoClaw's 981 unclassified frontend values were
    mostly tests.
- **TypeScript / JavaScript gRPC consumer sensor.** `.ts`, `.tsx`, `.js`, `.jsx`,
  `.mjs` and `.cjs` files now emit RPC consumers. A client handle is recognised
  where it is built or typed (`new FooClient(..)`, `FooClient.connect(..)`,
  `createPromiseClient(FooService, ..)`, `x: FooClient`) and only when the type
  is imported from a gRPC-style module or named by one (`@nvidia/openshell-sdk`
  vouches for `OpenShell`), so an app's own `SandboxClient` is not read as a
  stub. Calls are `client.method(..)`, `this.client.method(..)` and
  `client.raw.method(..)`, PascalCased to the proto method; a narrowed view such
  as `OpenShellReadClient` names its underlying service. The host comes from a
  literal or template address (`gateway: "https://127.0.0.1:${port}"`) or a
  `process.env` read. An SDK facade (`client.sandbox.execStream(..)`) names no
  proto method and stays unbound.
- **Go `net/http` clients are not gRPC stubs.** `oidcHTTPClient.Do(req)` was read
  as an RPC stub because the receiver ends in `Client`. A receiver declared as
  `http.Client` is skipped, and `Do`/`Get`/`Post`/`PostForm`/`Head` on a `*Client`
  receiver count only with a context first argument, as a generated stub takes.
- **Rust gRPC wrappers are followed on real code.** Three separate causes kept
  OpenShell's `CachedOpenShellClient` from binding: (1) a file the bundled
  grammar cannot parse (`#[cfg(..)]` on a field of a destructuring pattern)
  was skipped whole, so the wrapper module was never analyzed; the sensor now
  retries with attributes blanked at the same offsets; (2) `x.clone().rpc()`
  lost the receiver's type, so `self.client.clone().rpc()` was not seen as a
  generated-client call; (3) a call on the wrapper type itself
  (`self.workspace()`) made a one-RPC wrapper body look like two RPCs, and an
  unmapped call on a locally defined wrapper type (whose module is called
  `*_client`) was reported as an RPC stub. All three are fixed.
- **A timed-out repo says why, and its budget is configurable.** A repo whose
  indexing exceeded the budget was reported `failed` with `error: null`; only
  the server log had the reason. `get_coverage` (live), the scope's `unreviewed`
  entries and `/health` now carry the indexer's error, and scope adds
  `cause: "index_timeout" | "index_error"`. The message names the budget and
  the knob. `repos[].index_timeout_secs` sets a per-repo budget (it wins over
  `LAIN_INDEX_TIMEOUT`). With neither set, the default budget scales with the
  repo: 60 s plus one second per ten files, capped at 30 minutes (OpenShell's
  2.1k files get 273 s, NemoClaw's 6.7k get 725 s). A fixed 60 s failed both
  on a clean scan.
- **Linux release binary is built for Ubuntu 24.04 or newer.** The release job
  built on `ubuntu-latest` (glibc 2.43), so the binary ran on no supported
  Ubuntu. It now builds on `ubuntu-24.04` (glibc 2.39) and fails the release if
  either binary needs glibc newer than 2.39 or libstdc++ newer than
  `GLIBCXX_3.4.33`. Measured: the binary needs glibc 2.39 and `GLIBCXX_3.4.31`,
  so **Ubuntu 22.04 is not supported by the release binary**: the bundled ONNX
  Runtime does not link there. A tested route for 22.04 (the `ort`
  `load-dynamic` feature) is not done.
- **Federation graph schema bump: `FEDERATION_GRAPH_VERSION` 6 → 7.** Reference
  edges (`list_service_refs`, provenance `ref` with `usage`) add an
  `EdgeProvenance` variant. Older graphs are refused at load; run `lain reindex`
  to back up and rebuild.
- **Merge same-reason unresolved records in `get_coverage`.** Two sensors can
  report `OrmDynamicQuery` for one repository (SQL and Django ORM); the repo's
  ledger listed it twice. It is now one row per reason with the summed count,
  at most five distinct sample ids, and merged exact locations.

- **Refresh changed Rust wrapper proofs.** A source/config cache miss rebuilds
  local delegation evidence and withholds name-only inference until a complete
  repository refresh; contract resolution borrows the prepared configuration.
- **Share the Rust candidate query during repository preparation.** Candidate
  discovery and semantic probes reuse one compiled query across all files.
- **Count empty files in the Rust analysis cache budget.** File paths, hashes,
  and container overhead count toward the limit even without RPC candidates.
- **Preserve lower binding confidence.** URL defaults cap confidence instead of
  raising ambiguous matches; URL-default and wrapper provenance record the
  confidence actually retained on the binding.
- **Retract interrupted reference generations.** Track reference-node ids before
  persistence and inventory loaded graphs once, so orphan nodes are removed on
  retry or restart while unchanged rejoins still perform zero saves.

- **Persist contract rejoin differences only.** Unchanged executable/reference
  edges and reference nodes cause zero saves; usage changes still update edges,
  and removed reference endpoints are checked directly for cleanup.
- **Keep exact root bindings valid.** Exact-method root handlers can be confirmed
  for matching service consumers; wildcard, ANY-root, external-root, and hostless
  root proposals retain the catch-all refusal.
- **Keep indexing ready when coverage persistence fails.** Log ledger write
  failures and expose the repository coverage error from the live index while
  preserving the successful graph and readiness transition.
- **Identify URL fallback evidence explicitly.** Consumer facts carry optional
  URL-default environment names instead of docstrings, and fallback-only joins
  use `url_default` heuristic provenance at confidence at most 0.5. Declared
  environment service identity takes precedence. Repository/federation graph schemas are
  now version 6; run `lain reindex` to rebuild older graphs.
- **Require evidence for Rust wrapper receivers.** Unresolved receivers must
  match the wrapper name before unique-method fallback can bind; typed
  provenance replaces description parsing. Reuse bounded, content/config-hashed
  repository candidate sets and borrow prepared config during per-file lookup.
- **Analyze Django sites once per index.** Generic SQL deduplication and the
  Django sensor share one pass-scoped analysis, discarded after indexing.

- **Reuse lightweight federation query views.** Cache one embedding-free view by
  graph revision and contract snapshot generation, invalidate it on graph writes,
  and retain the last view when contract rejoining fails.
- **Honor repository scope in graph queries.** Keep local symbol IDs and only
  include the selected repository and its binding neighbours; semantic filters
  read each symbol from its owning repository checkout.
- **Read query properties without serializing graph nodes.** Common fields come
  from query references, edge lookup is deferred, label groups use query labels
  (including the empty unlabeled key), and vanished group nodes return errors.
- **Keep query groups aligned with results.** Remove filtered or paginated nodes
  from group membership and refresh counts after filters and result caps.

- **Follow Rust gRPC wrapper bodies automatically.** Repository-local methods
  delegating to one generated client RPC now bind their callers without config,
  with `wrapper_followed` provenance and reduced confidence for unique-name
  fallback. Ambiguous bodies and denied methods stay excluded; explicit
  mappings retain priority, and snapshots rebuild from pinned source.

- **Query federation bindings in `query_graph`.** Queries now read the joined
  federation instead of a local placeholder, exposing consumer-to-provider
  `Binds` edges with confidence, provenance kind, and source. HTTP bindings
  also expose direct `Consumes`/`SendsHttp` legs in the in-memory query view.
- **Group graph queries by properties and property pairs.** Node properties,
  consumer/provider repo or service, neighbour properties, edge properties,
  and path-prefix buckets support count aggregates sorted by `count` or
  `call_sites`, with limits applied to groups.
- **Reject unknown graph filter keys.** Invalid filters now return
  `invalid_argument` naming the key and accepted fields; repo, path,
  resolution, provenance, and confidence filters support comparisons.
- **Explain graph query cardinalities.** Optional `explain: true` reports
  `{op, nodes, edges}` after every step; `meta.matched_before_limit` now
  accompanies explicit limits, including limits that do not truncate.
- **Derive GraphQL request and response schemas from SDL.** Root arguments
  and scalar/object results are available for queries, mutations, and
  subscriptions, with SDL type references such as `ID!` and `JSONString`
  preserved by `get_contract`. Descriptions, directives, and same-line
  fields no longer swallow declarations or shift their source locations.
- **Serve indexing coverage ledgers for live repositories.** `get_coverage`
  now reads retained sensor counts, languages, skips, and unresolved records
  from the live indexing pass, including after a warm restart.
- **Correct unsupported-language skips for supported source files.** Missing
  detailed sensor counts no longer label Python and other supported languages
  as `UnsupportedLanguage`; oversized files retain a separate `SizeCap` skip.
- **Map hand-written Rust gRPC wrappers to RPCs.** Repository
  `.lain/patterns/rust-grpc.yaml` overrides can declare exact wrapper types
  and methods, generated client targets, RPC methods, and provenance;
  each original call site binds through the proto catalog.
- **Exclude Rust Result helpers from gRPC detection.** `unwrap`, `expect`,
  their fallback/error variants, and `map_err` no longer become RPC calls.
- **Reject root-route binding confirmations.** `check_binding` returns
  `catch_all_route` for HTTP `/` candidates, and `apply_contract_context`
  refuses the same mappings.
- **Exclude same-service-only HTTP calls from unresolved coverage.**
  Relative calls with dynamic methods and only a compatible internal
  endpoint are classified as internal without a cross-service bind.
- **Keep file basenames ambiguous in cross-repo blast radius.** A file with
  the requested name no longer hides same-named symbols in other repositories;
  only an exact file path selects a File node before ambiguity checks.

- **Resolve chained JavaScript URL defaults.** Immutable aliases and template
  concatenation can use `process.env.X || "https://host"` (and `??`) defaults;
  coverage records the external host and flags source defaults in `url_defaults`.
- **Honor declared environment service mappings.** `services[].env` resolves
  without a source env file and no longer increments the unmapped-env ledger.
- **Persist service-reference bindings.** Resolved URL literals now produce typed
  federation `Binds` edges from ServiceRef sites to service Module anchors, with `Ref`
  provenance and production/test/config/doc usage. `query_graph` traverses these
  edges and filters their provenance, resolution and usage; reindex/rejoin
  retracts stale references. References remain separate from executable calls.
  The append-only node/provenance variants preserve existing bincode
  discriminants and graph layout, so existing graphs remain readable without
  a schema-header bump.
- **Require an unambiguous blast-radius seed.** Cross-repo blast radius accepts
  node ids or unique paths and rejects duplicate names with candidate ids and
  paths before traversal; `find_symbol` supplies ids for follow-up tools.
- **Cache service-reference suggestions.** Repeated requests reuse the current
  contract generation and reference set; embedding paths are reused within the
  initial request. Suggestions remain independent of item pagination.
- **Scope unresolved targets consistently.** A single candidate service is
  exposed as `target_service`; the service filter matches owners, targets, or
  candidate endpoint services.
- **Count dynamic ORM sites exactly by location.** Django, SQL and ORM-model
  sensors retain per-file and per-directory counts independently of bounded
  site samples, and persist them in live and pinned coverage ledgers. Generic
  SQL ORM reports delegate sites recognized by the Django detector so the
  same site is counted once.
  `get_coverage` and `list_unresolved` report exact pre-pagination groups with
  `groups_are_samples: false`; maps retain 4096 paths plus an explicit `<other>`
  bucket whose count preserves the total. Legacy ledgers without location counts
  remain marked as sampled until `lain reindex` rebuilds them.

- **Stop emitting format strings and prose as `HttpRoute`.** Go
  `fmt.Errorf("%w: …", err)` literals and browser event names matched the
  `x.y("literal", ident)` route shape. A candidate path now must contain no
  whitespace and no `%` that is not a `%HH` escape, and a verbless (`ANY`)
  route must be rooted (`/…`) or `*`.
- **Bind hostless gRPC stubs by proto contract.** A stub with no dial address
  (tonic/python generated client, non-literal host) used to land
  `rpc_stub_unknown`. It now binds to the single other service exposing that
  `service.method`; two owners still stay unresolved.
- **Expose each repo's absolute checkout path** as `repo_path` on
  `list_services` / `get_service` (live reads) so consumers stop guessing the
  directory from the repo id.
- **New unresolved reason `not_a_call`.** An unmatched call site in
  test/fixture/mock code (`no_match` / `no_route_in_service`) is reclassified
  instead of counted as a loose end. Test sites that bind keep their edge.

## [0.15.0] - 2026-11-10

- **Fix the startup cache on a repository reached through a symlink.** The
  git sensor canonicalizes its workspace, so the tracked paths it reports
  are canonical, but the repository root came from the configuration
  unchanged. Where the two spelled the same directory differently — macOS
  `/var` vs `/private/var`, a symlinked checkout, a Windows short name —
  every tracked file read as "tracked path outside repository" and the
  startup cache could never be written. The root is now canonicalized
  before the tracked paths are made relative to it.
- **Distribution: publish only what the release actually builds.** The
  release workflow builds Linux and Windows; the macOS ARM64 target was
  dropped in v0.14.0 (an unresolvable ONNX Runtime linker error) and has
  not returned. `Formula/lain.rb` no longer carries an `on_macos` stanza,
  and `server.json` no longer advertises a `macos-aarch64` binary — both
  pointed at assets that are never published. macOS users install with
  `cargo install --git https://github.com/spuentesp/lain.git` or the npm
  launcher until the target comes back.
- **Distribution: fill the Homebrew checksums from the published
  `SHA256SUMS`.** v0.14.0 shipped a Formula whose `sha256` values did
  not match the published artifacts (the post-publish step was skipped),
  so `brew install lain` failed checksum verification. `scripts/fill-formula-sha256.py`
  fills the hashes from a published release's `SHA256SUMS` and
  `--check` verifies them; `scripts/test_fill_formula_sha256.py` pins
  the behaviour in CI.
- Say why an answer may be incomplete. `get_call_sites`, `assess_change`,
  `explain_dispatch` and `get_cross_repo_blast_radius` report an
  `answer_scope` field — `get_blast_radius` and `get_call_chain` state the same
  reason in their text (they have no structured output): `null` (omitted for
  cross-repo blast radius)
  when the answer is complete — including an empty
  answer that is a confirmed absence — and otherwise one of `unresolved_name`,
  `ambiguous_target`, `dynamic_target`, `stale_or_unindexed` or `truncated`. A
  runtime-selected path in the contract tools is now reported as `dynamic_target`
  instead of `no_route_in_service`, which claimed a service had been checked
  when no service was involved. `get_call_chain` searches every definition of
  both names, so several definitions are not a gap for it — its answer says how
  many it covered and its `answer_scope` never carries `ambiguous_target`.
  `explain_dispatch` now resolves ambiguous names the way `find_symbol` does, so
  the reported target matches the one other tools name. No numeric confidence is
  added: the reasons name
  what the analyzer could not see. Cross-repo answers also flag duplicate names
  within the selected repo, runtime-dispatch edges, stale seed files, and
  unfinished or unavailable federation members. See `docs/quickstart-tools.md`.

- Resolve repository-local JavaScript URL constants, named imports, CommonJS destructuring, object members, and simple zero-argument helpers with bounded syntax evaluation, and bound GraphQL call extraction to its own string literal so SQL documents no longer parse as GraphQL operations. Preserve URL-constructor replacement semantics, lexical scope, and uncertain environment defaults; reject ignored or escaping import inputs and stop rendering opaque URLs as root requests. Honor request-option overwrite order and keep unknown methods uncertain. Stop emitting WebSocket server providers from client callbacks, recognize FastAPI keyword route registrations through configurable queries, keep WebSocket, topic, and table suggestions within their protocol, and show captured HTTP source expressions and hosts in unresolved results. Advance the contract analyzer revision to 10 to invalidate older snapshot analysis; graph serialization is unchanged. NVIDIA HTTP smoke checks now distinguish test traffic from non-test source bindings and offer `NAT_REQUIRE_NON_TEST_HTTP_BINDINGS=1` for a strict source-coverage gate.

- Reuse validated completed federation checkpoints on unchanged startup, retain live watchers after cache hits, and support `LAIN_REQUIRE_STARTUP_CACHE=1` for prepared-cache-only launches. Share checksum-validated static reference artifacts within a bounded disk cache, defer cross-repo projection until local indexing completes, retract obsolete derived references without repeating peer matching, prune unselected repo nodes, reuse identical signature matches, and compile TypeScript ORM queries once per scan. Count service-reference lines incrementally instead of rescanning the file per URL. Graph serialization is unchanged. See `docs/STARTUP_CACHE.md`.

- Index Rust gRPC declarations and lexical context once per file, and reuse compiled detection queries across workspace scans, avoiding repeated whole-tree scope searches on large Rust files while preserving identity evidence and ambiguity checks.

- Bind raw graph and code reads to named snapshots, with errors instead of live fallback when a snapshot or repo is unavailable.

- Add schema-valid structured output to raw analysis tools and `search_code`, preserve their text output, and expose `get_contract` provider handlers as `{repo, file, symbol}`.

- Include source locations and provenance in raw graph results, compose chained traversal paths, and add deterministic cursor pagination.

- Add first-class ORM model/table/column relations and migration evidence for Django, SQLAlchemy, Prisma, Drizzle, TypeORM, and Sequelize. `FEDERATION_GRAPH_VERSION` advances from 4 to 5; run `lain reindex` to back up and rebuild older graphs.

- Add operation-scoped topic/GraphQL payload reads and frontend `Renders`, `Stores`, `Forwards`, and `Discards` relations, keeping dynamic or ambiguous lineage explicitly unresolved.

- Preserve OpenTelemetry resource and scope identity, and report relation, emitter, and snapshot readiness through `get_capabilities`.

- Keep MCP cold-start handshakes non-blocking with an installed default embedding model by deferring checksum verification and ONNX initialization until first use; semantic capability reports warming until the model is ready.

- Use syntax-backed ORM extraction and evidence-based frontend dispositions, fail snapshot source reads explicitly, and sort default-capped query results by name and id before truncation.

- Refuse to bridge to a shared daemon whose `version`, `build_commit`, or `index_build_id` differs from the client's. The error names the socket and both identities, and no competing indexer is started beside the stale daemon; restart the daemon or use `--no-share` / `LAIN_MCP_NO_SHARE=1`. `lain oneshot` checks the shared daemon it would reuse the same way and fails the call instead of answering with stale code; `LAIN_ONESHOT_NO_SHARE=1` is its explicit private fallback.

## [0.14.0] - 2026-10-30

- Allow exact consumer `site` selectors in confirmed mappings, so repeated RPC calls within one symbol can target different services. Existing selectors remain supported.
- Use the existing LSP pool for bounded live Rust RPC method-definition evidence, including closure receivers; snapshots retain revision-pinned syntax inference and explicit coverage gaps. Advance the contract analyzer cache revision to 8; graph persistence is unchanged.
- Reuse the document the language server already has open for identity requests: a file is opened once and re-announced only when its content changes, instead of being reopened on every probe. After a language server dies and is restarted, the document is opened again — a change notification alone is dropped by a server that never received the matching open.

### Added

- **Rust gRPC consumer identity in federation.** Generated-client call sites
  are compared with protobuf provider facts across repositories. A unique
  identity is emitted as an RPC consumer at the call site, with an unknown
  destination, and `list_unresolved` exposes source/provider evidence and
  compatible mappings for `check_binding`. Unknown or ambiguous identities
  remain explicit coverage gaps. Snapshot resolution reads the pinned source
  blobs without LSP. The analyzer cache revision advances; the serialized
  federation graph schema does not change. See `docs/RUST_GRPC_CONTRACTS.md`.

- **Python gRPC consumers are detected through stub handles.** `self._stub`
  and `stub` receivers bind to the service their constructor names, and a
  channel whose address is a constructor parameter resolves through the file's
  env read: one env var is taken as is, and with several only an
  address-shaped one (`GATEWAY`, `HOST`, `URL`, `ADDR`, `ENDPOINT`, `SERVER`)
  is taken — two or more address-shaped names stay unresolved. The bind is
  service-level: the variable names a gateway, not a verified dial address.
  OpenShell's Python SDK is the first target. `FEDERATION_GRAPH_VERSION` is
  unchanged.
- **`repos[].packages`** lists the package names a repo publishes (npm, PyPI,
  crates.io, Go modules). A consumer whose manifest names one links to that
  repo even when the name does not contain the repo id.
- **`provides:` declares endpoints the analyzer cannot see.** A service whose
  routes are registered from a runtime configuration file (FastAPI's
  `add_api_route(path=…)` with a path from a Pydantic model, a mesh spec) has
  no route in the source for a static sensor to find. The operator states the
  endpoint — `provides: [{service, key, source}]` — in the shared key grammar
  (`http:POST /chat/stream`, `ws:/websocket`, `topic:kafka/orders.created`),
  and the joiner treats it exactly like a detected provider: it binds
  consumers, it counts for coverage, and `bindings` can attach to it.
- **`host_aliases:` declares which service a host expression dials.** A
  consumer whose URL the analyzer cannot follow — a transparent reverse proxy
  builds its target from a chain of variables — is routed by the operator:
  `host_aliases: [{host, file, service, source}]`. A known path binds like any
  other target; a dynamic path resolves to `no_route_in_service` with the
  service attached, not to a bind.
- **`apply_contract_context` writes contract context at runtime.** The MCP
  tool takes `provides` and `host_aliases` and applies them to the
  federation's `repos.yaml` without a restart. A hand-written `bindings:`
  entry still comes from `check_binding`, which emits the YAML for an
  operator to paste. Dry-run by default: it returns the YAML it would write
  and touches nothing. With `dry_run=false` it validates the whole result,
  writes atomically with a `.bak`, re-joins the contract index, and reports
  `applied: true` only when the declaration is served — a failed re-join
  restores the file, and a restore that fails is reported as such rather
  than claimed. A write that loses a race with another writer is refused.

- **GraphQL provider -> resolver edge** (`CallsGraphql`, appended last in
  `EdgeType` so stored discriminants are unchanged). The resolver-link sensor
  now links each SDL root field to the function that serves it, and learns
  graphene (`resolve_<field>` on a `graphene.ObjectType`; the class name picks
  Query, Mutation or Subscription; graphene mutation classes are not covered).
  `get_call_chain`, `trace_dependency` and impact traversal cross the contract
  boundary, `get_cross_runtime_callers` lists the SDL field a resolver serves,
  and a resolver is an `http_handler` entry point in `used_by`. Existing graphs
  gain the edges at the next `lain reindex`; `FEDERATION_GRAPH_VERSION` is
  unchanged.
- **Generated GraphQL documents link to their users.** A function that
  references `<Operation>Document` (or `<Operation>Doc`) gets a `Calls` edge to
  that operation's `graphql-call:` node, so a trace continues from the call
  site into the code that runs it.
- **`trace_flow`**: one read-only tool that returns a path across the contract
  boundary from an endpoint, symbol or table, `downstream` toward the data or
  `upstream` toward consumers. `strategy` is `breadth` (default) or `depth`
  (follow one chain to its end). Each hop says whether it is an engine fact or
  a heuristic, and `gaps` says where and why the chain stops, including
  `consumers_pending` while repos are still indexing.
- **Django ORM table sensor** (`django_orm_sensor`). Maps Django model classes
  to tables (`Meta.db_table`, else `<app_label>_<classname>`; abstract models
  have none, proxies use their parent's) and emits `ReadsTable` /
  `WritesTable` edges from the function that runs `Model.objects…` chains,
  `get_object_or_404`, or saves a model instance. A chain with only custom
  manager methods is a heuristic read (confidence 0.6). Anything it cannot
  resolve (bare `Model.objects`, dynamic receivers, ambiguous model names,
  non-literal `db_table`) goes on the coverage ledger as `OrmDynamicQuery`.
  The app label is a path heuristic: a custom `AppConfig.label` is not read.
  No schema change: `FEDERATION_GRAPH_VERSION` is unchanged.
- Embedding models are declared in `models.toml` (built in; a user file at
  `~/.config/lain/models.toml` can add models or change the default). The
  default, granite-embedding-small-english-r2 (Apache-2.0, about 195 MB), is
  installed with `lain models install`, which the installers run. Each file is
  checked against its pinned SHA-256 before it is kept or loaded. The server
  never downloads: without an installed model, semantic search is off and the
  log says how to install one. `lain models list` and `lain models path` show
  the state. Models install under the user data directory, or `LAIN_MODEL_DIR`.
  Installers skip the model when `LAIN_SKIP_MODEL_INSTALL=1` is set.
- `list_service_refs` takes `suggestions: true` to also return suggested routes
  for production references that match no route of their service. Each carries
  `suggested: true` and a score; they are proposals, never links. `min_score`
  (default 0.6) sets the cut-off. `suggestions_status` says why there are none
  when a server context, a contract index or an embedding model is missing.
- **Two operator switches for language servers.** `LAIN_DISABLE_LSP=1` turns
  every language server off, so the scanner falls back to tree-sitter and no
  `rust-analyzer` / `gopls` process is ever spawned; unset, empty and `0` leave
  LSP on, matching the other `LAIN_DISABLE_*` knobs. `LAIN_LSP_LEAN=1` keeps
  LSP but starts `rust-analyzer` in a memory-saving profile with proc-macro
  expansion, build scripts and the workspace member's own `default` feature
  switched off. That profile is a deliberate trade: rust-analyzer then
  resolves *less* than the user's build does — derive-generated impls,
  `env!("OUT_DIR")` code and default-feature code stay invisible to
  `textDocument/references` — so it is opt-in and the default profile keeps
  full fidelity. `scripts/lsp-memory-probe.py` measures the trade on any
  repository: on the Lain checkout the lean profile saves roughly 500–600
  MiB of peak RSS (~17–21%).

### Changed

- **Per-repo index budget is `LAIN_INDEX_TIMEOUT`.** `LAIN_REINDEX_TIMEOUT`
  now bounds only the startup budget. The per-repo pipeline budget (default
  60 s) no longer follows it: set `LAIN_INDEX_TIMEOUT` to raise it for a large
  repo.
- **Repos index concurrently at startup**, up to `max_concurrent_indexers` at
  a time, before the cross-repo pass runs. One slow repo no longer holds the
  rest of the federation behind it.

- Indexing skips files no event idiom can match (a whole-file `RegexSet`
  prefilter in front of the per-line walk; CRLF files and unbuildable sets fall
  back to the full walk; `LAIN_IDIOM_GATE=0` turns it off). On Saleor in a
  release build the event sensor drops from 8.5 s to 3.3 s with identical
  output. Each sensor's wall time is now logged ("sensor finished").
- Service references from prose (READMEs, docs, changelogs) are classified as
  `documentation`, not `production`. Test scripts named by their stem
  (`testcontainer.sh`) are `test`. `list_service_refs` accepts the new value.
- A compose file's build context and published ports name the producer of an
  address: `localhost:<published>` and `<service>:<container port>` resolve to
  the repo's service when the service builds from that repo. Image-only
  services and unpublished ports are not claimed.
- **`rust-analyzer` no longer runs `cargo check` on save, and no longer
  publishes its own diagnostics.** The multiplexer only ever reads
  `textDocument/documentSymbol` and `textDocument/references` — it never
  consumes `textDocument/publishDiagnostics` — so the on-save check and the
  diagnostic pass cost a rustc process per workspace and changed no symbol.
  Every symbol Lain extracts is unchanged.

### Fixed

- **`LAIN_TEST_NO_LSP=1` now actually disables LSP.** The multiplexer built
  the disabled-binary set and then wrote an empty set into the struct, so the
  hatch was a no-op: the scanner still spawned `rust-analyzer` / `gopls` in
  the tests that asked it not to. `tests/cli_surface.rs` set the variable and
  believed it was taking effect.
- **A URL built from an enclosing scope did not resolve.** The HTTP client
  sensor recorded only module-level assignments for JavaScript and
  TypeScript, and resolved an identifier only against the innermost enclosing
  function. A `const` in a request handler, fetched from a nested closure —
  the shape of a reverse proxy — left the call's URL as the bare identifier,
  so its host was never known. Assignments are now recorded per scope, and
  an identifier is resolved through the scope chain, innermost first: a name
  assigned in an enclosing scope is visible in a nested closure, a name
  assigned in a sibling scope is not, and a name assigned twice in one scope
  stays unresolved.
- **A URL built from an environment variable did not say so.** The HTTP client
  sensor took the host from the hole at the front of the URL, so a URL that
  *named* its host — `${UPSTREAM_HTTP_ORIGIN}/chat`, a reverse proxy's origin
  built from `new URL(process.env.NAT_BACKEND_URL)` — was recorded as an
  unresolved expression and could not be routed to a service. The sensor now
  follows the name through the file's assignments: a name resolves to the
  expression it is assigned, a template to the hole that carries the origin, a
  member expression to its base (`upstream.protocol` → `upstream`), and a call
  to its arguments (`new URL(NAT_BACKEND_URL)`), stopping at the environment
  variable that configures the host. Only the origin is followed, so a literal
  host stays a literal and an env var in the path is never mistaken for the
  host. A service that declares the variable in `env:` now receives those
  consumers without an operator declaring them.
- `get_service` returned an empty `used_by` for every consumer: it looked the
  caller up in the per-repo graph with a global id, found nothing, and walked
  the call-site node instead, silently. It now resolves callers and walks
  `used_by` on the projected backend with indexed edge lookups (`edges_to`),
  and logs when a caller is missing.
- `diff_contracts` and snapshot-backed views hydrated a snapshot inside the
  async handler and pinned runtime workers, so a few concurrent calls stopped
  `/health` from answering. Hydration and diffing now run off the workers. A
  single long call is not made faster.
- Sensors looked up the enclosing function with 1-based lines against the
  indexer's 0-based ranges, so a call on a function's last line missed it and
  one on the line above hit it.
- `lain schema dump` always uses the stub embedder, so the tool schema does not
  depend on which model is installed.
- Embeddings use each model's declared pooling. Granite small r2 is trained
  with CLS pooling and lain averaged tokens, so its vectors were not the ones
  the model was fit to produce. The manifest declares `pooling` per model; an
  explicitly named model uses `LAIN_EMBEDDING_POOLING` (`mean` by default).
  On Sock Shop the same suggestion scores 0.955 under CLS against 0.915 under
  mean.
- Verbless HTTP routes whose path starts with a method (`GET /health`, from Go
  1.22 mux patterns and tracing labels) take that method instead of `ANY`.
- The embedder passes `token_type_ids` only to models that declare it, so
  encoders without that input load instead of falling back to the stub.
- Cargo watches pattern inputs at their actual locations and resolves Git HEAD
  in worktrees. Repeated commands reuse the build instead of rerunning the
  build script because its watched paths do not exist.
- Go message producers resolve package-level environment values on Windows.
  Package scope keys now use forward slashes, matching the cross-package lookup.


## 0.13.0 — 2026-10-27

Message-bus and job-queue detection, and environment-backed topic names.
No federation schema change: `FEDERATION_GRAPH_VERSION` stays at 4, and no
persisted node or edge shape changed. Recovery is not needed.

### Added

- **Bus and job-queue idioms**, as data in `frameworks.yaml`. Redis (pub/sub,
  Streams with `XADD` and `XREADGROUP`), MQTT, AWS SQS and SNS, Kinesis,
  EventBridge, NATS, Pulsar, GCP Pub/Sub, Temporal, Dramatiq, Inngest, Sidekiq,
  Resque, Huey, BullMQ, Bull, RQ, ActiveJob, asynq, Kafka (kafka-python, Spring,
  Confluent.Kafka, Kotlin, Sarama) and RabbitMQ (Spring `convertAndSend`,
  `@RabbitListener`, `setQueueNames`). The broker is a field on the entry.
- **Environment scalar channel** in `env_sensor`, next to the URL channel. It
  resolves `${VAR}`, `${VAR:-default}` and `$VAR` with compose semantics, and
  drops flags, numbers, sizes, local paths and placeholders.
- **Environment-backed topics.** A constant or Go helper that reads the
  environment resolves through the scalar channel. The C# and Kotlin walkers are
  back for `.cs` and `.kt` files.
- **Go producers across packages.** A value such as `kafka.Topic` resolves to a
  package-level value in another directory. A pattern entry can require a
  marker (`requires: sarama`), so a bare `Topic:` field elsewhere mints nothing.
- **Coverage reasons for producers.** An unresolved producer is reported as
  `EnvAmbiguous` (sources disagree), `EnvUnmapped` (no source and no code
  default) or `DynamicTopic`, with `path:line` samples.
- `compose.full.yaml` and `compose.full.yml` are read by the env sensor.

### Changed

- The broker label is data on the pattern entry. The hard-coded AMQP prefix
  match in `broker_for` is gone.
- The env sensor reads each file once and derives both channels from it.
- `EventSensor` registers by hand, so it can report coverage through
  `scan_with_report`. The registration uses the conventional `SensorEntry` form.
- **URL channel:** `compose.full.yaml` is now read for URL bindings too. This is
  the one change to that channel: repos that use that file name gain URL bindings.

### Added (fixes and new detection, after the bus sensors)

- **Celery producers.** `task.delay(...)` and `task.apply_async(...)` produce
  `celery/<name>`, the topic the task's `@app.task` consumer already names.
- **Next.js App Router.** A `route.ts` under `app/` is an HTTP provider for its
  directory's URL, one per exported verb. Route groups are not in the URL;
  `[id]` is `:id`; `[...slug]` is `*`. Pages Router is not covered.
- **Wrapper call sites.** A producer whose topic is a parameter of its function
  (`def publish(queue_name, ...)`) is expanded at each literal call site in the
  repo. Python and TS/JS, one hop, one line per call.
- **Same-service providers.** A call whose only provider is in its own service
  resolves as `Internal`, with no cross-service `Binds` edge (invariant I5).

### Fixed

- A FastAPI route path must start with `/`, so `@mock.patch("pkg.module.fn")`
  no longer becomes an HTTP route.
- A GraphQL fragment on an object type is not a root operation; its fields no
  longer appear as `Query.<field>` consumers. Fragments on `Query`, `Mutation`
  or `Subscription` keep their fields.
- A `.gitignore` negation such as `!.semgrep/` no longer pulls tooling
  directories into the sensor walk.
- A Celery task under a stacked decorator (`@app.task` then `@allow_writer()`)
  keeps its function name.
- `prepare_snapshot` with no `repos` pins every configured repo at `HEAD`.
  Before, it produced a snapshot with no repos.
- One language server per repo root. Before, each repo ran four `rust-analyzer`
  instances over the same workspace, and a replaced repo's servers were never
  stopped.

### Changed (behavior to know)

- **Index rebuilds on a Lain build change.** A persisted graph records the build
  that wrote it (`<graph>.build`). A different build, or no stamp, rebuilds the
  graph once with a log line. No manual `lain reindex` is needed for this.
- **Snapshot and cache identity include the source.** `analyzer_version` now
  carries a hash of `src/`, so snapshots and cache entries built before a change
  are not reused after it.
- `lsp_pool_size` defaults to 1 (was 4).

### Not in 0.13.0 (deferred in writing, see `docs/acceptance/RELEASE-0.13.0-AUDIT.md`)

- Quartz, ZeroMQ, Debezium connector configuration, Terraform and SNS-to-SQS
  fan-out, Kubernetes CronJob, webhook entry points.
- Consumers keep the joiner's dynamic-topic sentinel; they do not carry
  `EnvAmbiguous` or `EnvUnmapped`.
- Code defaults used for environment reads are not flagged as assumed.

## 0.12.1 — 2026-10-26

No product code changes. Test, CI and documentation only.

### Changed

- Federation blast-radius latency is enforced (`LAIN_BENCH_ENFORCE=1`) only on
  `--release` builds, where it measures p99 about 66 ms against a 100 ms target.
  The earlier 142 ms reading came from the unoptimized test profile.
- The incremental mutation gate is no longer a CI job. It runs locally before a
  merge, in file batches, because a large PR diff ran past the job's time limit.

### Fixed

- A flaky presence attribution test polls for the auto-claim to a deadline
  instead of asserting after a fixed delay.
- Two equivalent mutants are excluded in `.cargo/mutants.toml`, with reasons.

## 0.12.0 — 2026-10-25

### Fixed

- Large-workspace indexing: GraphQL SDL keyword probes now reuse validated
  strings instead of validating the entire schema for every token. HTTP route
  and client scans reuse compiled tree-sitter queries per framework within a
  scan, and rebuild them after loading each scan's configuration. Fixed router
  prefix regexes and bundled WebSocket idioms compile once instead of once
  per file. Event scans compile topic and schedule idioms once per language
  per scan, preserving repository-local overrides. Field-access scans collect
  outbound call sites once instead of cloning the graph for each file. Source
  locations, provider/consumer facts and per-repository overrides retain their
  existing semantics.

### Changed

- Reindex defers the whole-graph checkpoint to one write at the end instead of
  rewriting the federated graph after every batch. Saleor 3-repo federation,
  cold reindex: 54.8 s to 52.5 s.
- HTTP client and route detection run in parallel over blocks of 256 files,
  each block against one shared, read-only query set. Saleor 3-repo federation,
  cold reindex: 51.3 s to 37.5 s (clients) and 37.5 s to 30.4 s (routes). Peak
  RSS is about 2.7 GB on that federation (measured on current `dev`). Earlier
  figures of 1.4 to 1.7 GB could not be reproduced later on the same code.
- Field-access sensors find the enclosing function from one per-file span list
  instead of walking the whole tree for each call site.
- Federated projection clones only the node types a cross-repo matcher can
  use.
- mimalloc is the global allocator.
- Optional shared tree-sitter parse cache, bounded by `parse_cache_mb` in the
  federation config (default `0`, disabled). With the cache at 256 MB, cold
  reindex is faster by about 12 % and RSS grows by about 1.2 GB, so it stays
  off by default.

### Fixed

- The federated graph content is now the same on every reindex of the same
  tree. Persisted index maps and federated repo maps are ordered, ingestion
  applies chunk results in chunk order, path removals run in sorted order, and
  a name shared by several nodes in one repo resolves to the smallest id. The
  file bytes still differ between runs (node-index order and the
  `last_lsp_sync` / `last_git_sync` stamps); `canonical_federated_graph_diff`
  compares graphs by content and ignores the stamps. The on-disk format is
  unchanged, so no `FEDERATION_GRAPH_VERSION` bump and no `lain reindex` is
  needed.

## 0.11.0 — 2026-10-20

### Added

- `docs/protocol-coverage.md`: the protocol coverage audit as
  maintained prose — one section per `ContractKey` kind (sensors,
  joiner resolver, `check_binding`/`bindings` grammar, dashboard
  view edges), a bus/system detection backlog (one line per missing
  system — MQTT, NATS, Redis, SQS/SNS, Kinesis, EventBridge, Pulsar,
  ZeroMQ, Pub/Sub, job queues, Quartz, Inngest, Debezium — with the
  client call shapes to look for), and a recipe for adding any of
  them as pure detection patterns (no new contract kind). The
  machine-readable twin is `federation::contracts::coverage_matrix`,
  whose exhaustive `match` over `ContractKey` binds every variant to
  its coverage row: a new kind breaks the match at compile time, and
  the arm's assert — driven by the per-variant exemplars — fails the
  test until the row is declared (a bare `=> ()` arm would satisfy
  only the compiler).

- `repos.yaml#bindings` and the `check_binding` MCP tool accept
  `topic:` / `rpc:` / `ws:` (and `websocket:`) / `table:` keys, and
  the confirmed-binding matcher resolves those consumer facts — all
  six `ContractKey` kinds can now be manually confirmed, not just
  HTTP and GraphQL. The four new kinds take the colon forms
  (`topic:<broker>:<name>`, `rpc:<system>:<service>:<method>`,
  `ws:<route>`, `table:<name>`) and keep the sensor wire forms
  (`topic:<broker>/<name>`, `rpc:<service>/<method>`,
  `websocket:<route>`). Topic/RPC keys use one split discipline: the
  wire form splits at the first `/` (the name may carry further `/`
  and `:` — Redis `orders:created`, MQTT `sensors/temp`), the colon
  form takes exactly two (resp. three) non-empty components (`topic:a:b:c`
  and `rpc:a:b:c:d` are rejected for their arity), and a string that
  would read under both shapes (`topic:a:b/c`) is rejected as
  ambiguous rather than guessed. `check_binding`'s
  verdict reuses the existing reason values — cross-kind →
  `method_mismatch`, same-kind mismatch → `template_mismatch` — so
  the tool schemas and `docs/tool-schema.json` are unchanged. Grammar
  reference: `docs/REPOS_YAML.md` (`bindings`).

- Zero-config multi-agent shared daemon: `lain mcp` (stdio) now
  attaches to — or starts — one resident `lain mcp --daemon` per
  machine and bridges stdin↔socket JSON-RPC to it transparently. The
  daemon is keyed by the resolved workspace **set** (sorted canonical
  paths → short hash; a singleton set keeps the historical
  `oneshot` socket key), a live daemon whose served set is a superset
  covers subset clients, and N agents share one index and one memory
  with no configuration. `LAIN_MCP_NO_SHARE=1` opts out; every failure
  path still falls back to the historical private server.
- `add_workspaces` daemon-side MCP tool (`paths: [string]`): hot-adds
  workspace paths to the served federation — the same path
  `workspaces.yaml`/`repos.yaml` reload uses (per-repo index, cross-repo
  relink, watchers) — and returns per-repo indexing status. Idempotent
  (`already` for known paths); typed errors for non-repo or unreadable
  paths. A late `lain mcp` client whose workspaces are not covered calls
  it automatically before bridging, so the daemon serves the union.
- `no share` as a configurable per-instance property (default stays the
  shared daemon above). Three surfaces, one property: `share: false` in
  `repos.yaml` (flat key, default `true`; non-bool is a config error),
  `lain mcp --no-share`, and `LAIN_MCP_NO_SHARE=1` (the hard override;
  its client-side behavior is unchanged — the env now also drives
  daemon-side config synthesis). A no-share instance reports `shared: false` on
  `lain/daemon_info`, is skipped by discovery (never attached to, never
  grown), and refuses `add_workspaces` with the typed `not_shared`
  error before any mutation; a no-share client serves privately on the
  historical fallback path even when a covering shared daemon exists. A
  daemon spawned for a no-share instance carries `share: false` in its
  synthesized config.
- query: `query_graph` results now carry `edges` and `paths` when the
  reported nodes came from a `connect` step. `paths` holds one selected
  shortest matching-edge path per reported node (parallel to `nodes`,
  seed first) and `edges` the deduplicated union of the walked edges on
  those paths, sorted by `(from, to, type)`. Tie-breaks — fewest hops,
  then the outgoing walk, then the lowest seed id, then the lowest-id
  equal-distance predecessor per hop — are documented in
  `docs/query-language.md`. Find/filter-only results omit both fields
  (skip-if-empty), as before. `QueryResult` itself is unchanged; the
  executor's unused `TraversalResult` alias is gone.
- config: `services[].provides_graphql` scopes which services mint
  GraphQL provider endpoints; set `false` for repos that only carry
  SDL copies. No migration needed (default `true` preserves prior
  behavior).
- config: `bindings[].{consumer,provider}.key` accepts
  `graphql:op:field` keys (previously HTTP-only grammar).
- bindings: `repos.yaml#bindings` entries can pin GraphQL consumers
  (keys `graphql:op:field`, consumer `symbol` = node name
  `graphql-call:{op}:{field}`). No migration needed.
- contracts: `check_binding` accepts GraphQL endpoints
  (`graphql:op:field`); new reasons `op_mismatch`/`field_mismatch`.
  Tool schema updated — regenerate `docs/tool-schema.json` consumers
  if you mirror it.

### Changed

- `check_binding` treats an already-bound consumer as a conflict only
  when it is bound to a **different** endpoint: confirming the exact
  pair the joiner already inferred is idempotent (the joiner records
  the entry with `Confirmed` provenance; a newly created `Binds` edge
  is written with it) instead of a hard `already_bound` refusal. A
  `Binds` edge the auto-join already wrote keeps its existing
  provenance (`Static`/`Heuristic`) — only the joiner's index verdict
  flips to `Confirmed`.
  Re-pointing a bound consumer at another endpoint still fails with
  `already_bound`.
- Topic nodes are now canonical hubs: `event_sensor` mints ONE `Topic`
  node per `(broker, topic)` per repo (identity: the `broker/topic`
  label alone — no path, no line) instead of one node per publish/
  subscribe *site*, so a topic used from several files no longer
  fragments into one node per file. Each site keeps its own
  `Produces`/`Consumes` edge on the hub with `SourceSite { path, line }`
  provenance. Existing graphs still load (node ids are content, not
  format — `FEDERATION_GRAPH_VERSION` unchanged), but they carry the
  old per-site `Topic` nodes and their ids until the repo is re-indexed;
  run **`lain reindex`** to rebuild cleanly. `CONTRACT_ANALYZER_REV`
  is bumped (5 → 6) because the analyzer's graph output changed, so
  contract caches keyed on the old revision are ignored and rebuilt.
- The dashboard workspace graph (`get_workspace_graph`) now shows topic
  hubs and their legs: `Topic` nodes with `Produces`/`Consumes` edges
  (plus `Schema` nodes and their hub `PayloadSchema` links) join the
  Function/Method/Class + Calls/Imports scope. Hubs keep per-repo
  identity in the view — the same `broker/topic` in two repos is two
  `Topic` nodes, linked at the contract layer, never merged — and hub
  legs are never drawn cross-repo. The node/edge allowlists are named
  (`WORKSPACE_GRAPH_NODE_TYPES` / `WORKSPACE_GRAPH_EDGE_TYPES`) so the
  protocol-coverage matrix can reference the shipped set.
- `lain mcp --daemon` boots the resolved workspace set as a federation
  (synthesized `repos.yaml` under the runtime dir, set-hash keyed) so
  the served set can grow in hot via `add_workspaces`; idle-exit and
  open-connection pinning are unchanged. Explicit `lain mcp --socket
  PATH` (without `--daemon`) keeps its historical meaning: a private
  server that also binds that socket.
- query: `QueryMeta.plan` is removed from the Rust `QueryMeta` struct.
  It was always `None` and never appeared on the wire, so JSON clients
  see no change; Rust consumers constructing `QueryMeta` must drop the
  field.
- query: `connect` hop counts (`depth`) are now shortest
  matching-edge distances, and a query's start nodes are never
  reported — not even back through a cycle. On multi-path graphs a
  `depth` range can now return nodes the old walk missed (it reported
  first-discovery depths) and stop returning a seed that only appeared
  via a loop.

### Fixed

- The event sensor now loads repository-local `.lain/patterns/*.yaml`
  overrides once per scan, so custom topic producer, consumer, and
  scheduled patterns reach graph extraction. Malformed YAML or event
  regexes fail before replacing the previous sensor output. Regex errors
  identify the override file and framework; failed loads apply no entries.
  Regression coverage also
  verifies the existing HTTP override path and isolation between repos.

- call-graph readiness survives a restart honestly. The
  `calls_published` marker is now persisted with the graph and restored
  on load, so a warm boot after a kill/SIGPIPE mid-index no longer
  reports `call_graph: ready` over a torn `graph.bin` (the map phase
  saves after every batch flush — before the resolve phases re-insert
  `Calls` edges — and the old loader inferred the marker from
  `last_commit`, which still named the previous complete commit).
  Graphs written before the marker existed still load (bincode is
  positional, so a trailing `#[serde(default)]` field cannot express
  their missing stamp; the loader retries the pre-stamp layout and
  falls back to the old `last_commit` inference) — no `lain reindex`
  required, and `PATH_FORMAT_VERSION` is unchanged.
- Event and SQL sensors share one line-comment tokenizer. Quotes preceded
  by an even number of backslashes now close correctly, so a following
  commented-out publish or SQL call cannot produce phantom graph nodes.
- `relink_cross_repo` takes part in the same clear/mark lifecycle as
  the indexing passes: the gate is cleared while the cross-repo `Calls`
  edges are re-resolved and re-stamped for the indexed commit when they
  land. Previously it was a fourth `Calls`-edge producer outside the
  lifecycle, so `call_graph` kept claiming `ready` during the startup
  relink while cross-repo callers answered as false "leaf".
- capability readiness is truthful — `call_graph` reports ready only
  once call edges are served; queries at the ready-transition no longer
  see empty/leaf answers. A re-index pass replaces nodes (taking their
  incident `Calls` edges with them) and only re-inserts them in its
  resolve phase, but the capability kept claiming `ready` for the whole
  rebuild, so `get_call_sites` / `get_blast_radius` answered real
  callers as "leaf" until the pass finished. The serving graph now
  carries a per-pass `calls_published` marker (stamped when the pass's
  call-edge insert phases land, cleared when a pass starts rewriting
  nodes) and `get_capabilities` maps `call_graph` to `ready` only while
  it is set. `symbols` semantics are unchanged.
- contracts: `list_unresolved` candidates honor the item's
  `target_service` — the §9.7 could-match gate (`diff.rs::could_match`'s
  service-name condition). When the resolver named one
  (HTTP `no_route_in_service`, GraphQL `route_owner`), candidates
  come only from that service's endpoints, still subject to the
  per-kind key rules (HTTP method/template matching, GraphQL
  same-op preference within the named service); items without one
  keep listing the whole index, and candidate order is unchanged.
- contracts: `list_unresolved` candidate `reason` now emits
  `prefix_stripped` when the consumer's template matches the endpoint
  only under the §7.4 route matcher's prefix-strip rule (the
  gateway-bridge shape, e.g. `GET /v1/api/orders/{}` →
  `GET /api/orders/{}`). Labels reuse the route matcher's classifier:
  a truly equal key is `same_key`, any other route match is `pattern`,
  and a prefix-bridge match is `prefix_stripped`. Previously every
  route match was labeled `same_key`, so the enum's `prefix_stripped`
  value was never emitted. GraphQL candidate labels are unchanged.
- contracts: `list_unresolved` now lists GraphQL endpoints as
  `candidates` for GraphQL consumers (`graphql-call:{op}:{field}`) —
  same-`op` endpoints when any exist, else all GraphQL endpoints —
  instead of every HTTP endpoint in the index. HTTP consumers are
  unchanged.
- `coverage.unnormalized` now reports subscribers whose topic
  argument was not a literal the `event_sensor` could resolve
  (parameter, f-string, identifier without a same-file const, ...).
  Previously the comment at `event_sensor.rs:712` claimed the
  bucket recorded them; it did not — they were dropped silently.
  `detect_sites` now pushes a `DetectedSite { topic: None,
  kind: Consumes, .. }` for the consumer side when the walker
  matches but the resolve fails, so the dynamic-topic path is
  actually reachable through the sensor (not just through a
  hand-built node in a joiner test). The synthetic per-site
  consumer node then carries a `TopicConsumerFact` whose `name`
  is the new `TOPIC_DYNAMIC_SENTINEL` (`<dynamic>`); `TopicDispatch`
  recognises the sentinel and returns
  `Unresolved { reason: DynamicTopic, .. }`, which the joiner
  pushes onto `coverage.unnormalized` next to the existing HTTP
  `Unnormalized` arm. Producer-side dynamic topics are still
  dropped — there is no `(broker, name)` to anchor a `Topic` hub
  on, and a hub with the sentinel would falsely advertise a
  provider that never resolves. The matching protocol-coverage doc
  caveat (the "Dynamic topic names are dropped silently" note) is
  deleted; the bucket is now the source of truth. Pinned end-to-end
  by `dynamic_topic_on_consumer_emits_sentinel_synthetic_node_and_no_topic_hub`
  (full sensor path: `ch.basic_consume(queue=QUEUE_NAME)` →
  walker → synthetic node → sentinel fact) and the existing
  `topic_join_dynamic_sentinel_is_unnormalized` (dispatch path).
- `coverage.unresolved_refs` is a new sibling bucket of
  `coverage` (§9.7) that records external OpenAPI `$ref`s the
  sensor could not resolve because the body lives outside the
  workspace (`$ref: 'other.yaml#/components/schemas/Foo'`). The
  `OpenApiSensor`'s per-flatten `unresolved_refs` accumulator —
  present since the openapi sensor shipped but discarded by every
  caller — is now wired: the sensor is converted from the
  macro form to a direct `impl Sensor` (overriding
  `scan_with_report`) so the per-repo coverage ledger records
  one `UnresolvedRecord { reason: ExternalSchemaRef, count,
  sample_ids }` per unique foreign URL, and `build_coverage`
  aggregates those into the new bucket (one `UnresolvedRef` per
  URL across the federation, `count` summed across repos). It
  is NOT the same bucket as `unnormalized`: an external `$ref`
  is not a consumer-shaped gap (no caller symbol), so the
  existing `claims_from_coverage` "unnormalized consumer url"
  note doesn't apply; `claims_from_coverage` adds a fourth
  bucket that emits `missing` evidence with the foreign URL as
  the file path. Pinned end-to-end by
  `external_ref_yields_unresolved_record_in_scan_report` (sensor
  path: spec → walker → `ScanReport.unresolved`) and
  `build_coverage_aggregates_external_schema_refs` (coverage
  build path: per-repo records → `Coverage.unresolved_refs`).
  Tool output (`coverage_to_value`) and the schema
  (`docs/tool-schema.json`) get the new `unresolved_refs` field
  on `get_coverage`'s data envelope.
- `apply_confirmed_binding` now MERGES into the existing
  `consumers[gid]` vec rather than wholesale replacing it with a
  single-resolution vec. A node carrying two+ consumer facts
  (`topic-read:<path>:<line>` subscribing to two topics on one
  line, a synthetic `sql-read:` reading two tables, a mixed HTTP
  + topic node) had its non-confirmed resolutions wiped whenever
  any one of them was operator-confirmed: the new key override
  took the whole slot. The fix filters out only the resolution
  whose `bound_endpoints` names the same `provider_key` the
  binding covers (the safety net for repeated bindings), keeps
  every other fact's resolution, and inserts the new confirmed
  resolution at the FRONT of the vec so `consumer(&gid)`
  (`index.rs:60`, `first()`) keeps returning the operator truth
  for the queried key. `binds` already accumulated per-binding
  without dedup, so multi-binding matches on the same node
  correctly grow the edge set — no change there. Pinned by the
  new `confirmed_binding_merges_into_multi_fact_consumers_vec`
  test (one node, two topic subscriptions on one line, confirmed
  binding for one topic — both resolutions survive; the
  confirmed one is `first()`; the other carries the auto-join or
  Unresolved for the un-confirmed topic) and the existing
  `confirmed_binding_reads_complete_comes_from_the_matched_fact`
  which covers the mixed HTTP+topic case.
- Tuning config: the no-`tuning.toml` fallback now scales the
  `embedding_cache_capacity` and `file_content_cache_capacity`
  caps to the host's available memory (`MemAvailable` from
  `/proc/meminfo`, with an 8 GiB fallback on non-Linux or read
  errors). The hardcoded `Default` (10 000 embeddings / 1 000
  files — designed for an 8 GiB developer laptop) punched
  through the budget on a 1 GiB CI sandbox or a 4 GB container
  where Lain runs alongside other workloads. The new
  `TuningConfig::for_runtime()` constructor caps the two caches
  at 5 % of RAM (embeddings get 2/5 of the budget, file content
  gets the rest), clamped to a floor that keeps the caches useful
  on tiny machines and a ceiling that prevents one huge host
  from spending the whole box. `Default` is unchanged — tests
  stay hermetic. Operators who pin the caps via `tuning.toml` keep
  their values (file wins over the host-aware scale). Pinned by
  the new `ram_aware_cache_sizing_tests` module (8 GiB / 1 GiB /
  64 GiB / 0 MiB / Linux / non-Linux paths).
- Readiness: `Capabilities` gains a `mirrors: Capability` field
  (§9.7 schema extension). The per-repo mirror cache that backs
  `git diff` / `git log` is now its own capability, surfaced so an
  agent can tell "the mirror cache needs a rebuild" from
  "the underlying data is broken" — the former leaves
  `git_history` alone once the mirror is fresh, the latter knocks
  it down too. `mirrors` is **optional** (mirrors are
  infrastructure, not a user-visible feature) so its state never
  gates the agent's `exit_code`; agents see the diagnosis but are
  not blocked. As a side-effect, the live `get_capabilities`
  tool's `git_history` field is now honest (it used to be hardcoded
  `Ready` regardless of reality — the F2b/F5 review caught it as
  the same class of "silent lie" the dynamic-topic and external-`$ref`
  fixes closed). `Capabilities::readiness`'s exit-code contract
  is preserved; a new `mirrors_state_does_not_gate_required`
  test pins the optional guarantee.
- Tests: the producer-side leg count for `Topic` hubs had two
  pins (`hub_keeps_one_produces_edge_per_top_level_site`,
  `hub_keeps_one_produces_edge_per_site`); the consumer side
  had none — every existing event_hub_e2e test exercised the
  joiner or workspace view, never the per-site Consumes count.
  F6 audit adds the pair: two new tests (`hub_keeps_one_consumes_edge_per_top_level_site`,
  `hub_keeps_one_consumes_edge_per_site`) and the cross-reconcile
  pin (`deleted_consumer_site_leaves_exactly_one_federated_consumes_leg`,
  the consumer-side mirror of
  `one_deleted_site_leaves_exactly_one_federated_edge_for_its_pair`).
  The audit proves the edge layer's dedup key (which includes
  `site`) does not silently drop the second leg on either side.
- F6b: the TLA+ `CoverageClaim.tla` invariant I3
  (`NoKnownImpactSound` — `claim_fired => \A r \in change_in_scope :
  RepoComplete(r)`) is now pinned by a proptest in
  `diff_tests::no_known_impact_sound_for_arbitrary_repos_and_changes`
  (32 cases × 3 change kinds = 96 evaluations per run). The
  proptest samples random repo counts (1..=5), per-repo
  completeness (complete / carries an unresolved record so
  `is_complete` returns false), and three §9.2 change kinds
  (EndpointAdded / EndpointRemoved / PathChanged) that drive the
  `NoKnownImpact` verdict on `ContractSurface::default()`. Whenever
  `evaluate` returns `Class::NoKnownImpact`, the test asserts
  every in-scope `RepoCoverage::is_complete` returns true — the
  Rust restatement of the spec invariant. TLC's exhaustive check
  is bounded by the .cfg file (2 repos × 2 sensors × 4 langs × 6
  families); the proptest samples a larger state space so any
  regression in the `NoKnownImpactSound` guard at `diff.rs:1930`
  gets caught even when TLC's bounded model would still pass. The
  spec restated inline in the test doc-comment; the proptest
  `PROPT_SEED` env var pins failures to a reproducible case. No
  Quint / TLC setup required — the Rust code that translates the
  spec IS the system under test, and the invariant is encoded as
  Rust types the proptest can construct directly.
- contracts: a `bindings` entry whose `consumer.key` and
  `provider.key` are not a well-formed pair — cross-kind
  (`graphql:…` vs `http:…`), HTTP methods/templates
  `check_binding` would reject, or differing GraphQL `op`/`field` —
  is now a config error at load, and the joiner never binds it (it
  is recorded as an `ill_formed_keys` stale binding if an
  unvalidated config slips through). Previously a cross-kind entry
  could pin a consumer to an endpoint of a different kind (I1,
  "no invented bindings"). Same-kind HTTP template bridges (e.g.
  `GET /v1/api/orders/{}` → `GET /api/orders/{}`) stay supported.
  Recovery: make the pair well-formed (same key kind;
  `check_binding`-compatible methods and templates; equal GraphQL
  `op`/`field`).
- contracts: `check_binding` with a GraphQL consumer and an HTTP
  endpoint key used to return `valid: true` with an unusable
  `bindings_entry` (pre-existing vacuous-match bug); it now returns
  `valid: false` with `op_mismatch`/`field_mismatch`. Re-validate any
  `bindings_entry` saved from the old behavior.
- query: a top-level `find.id` now selects exactly that node. It was
  parsed and then ignored, so `{"op":"find","id":"..."}` answered with
  every match of the other (usually absent) filters — the whole graph.
  `connect.target.id` was already honoured.
- query: `{"not": [...]}` is now a valid wire form for `label` and
  `edge` selectors (e.g. `{"label": {"not": ["deprecated"]}}`). The
  untagged enums rejected the object at parse, so the NOT variants
  were unreachable from JSON.
- query: label selectors match the node's actual label (`test` and
  other attribute-derived labels), not only the `deprecated` flag, and
  results surface that label. `describe_schema` stops advertising the
  labels `async` and `generated` — no producer emits either — and `File`
  nodes no longer advertise `generated`/`test`, which nothing attaches to
  a `File`.

## 0.10.0 — 2026-10-13

> **MINOR bump — the coordination contract changed.** Lain's
> coordination core is now delegated to
> [`zoanthrope`](https://github.com/spuentesp/zoanthrope) as an
> external dependency, and three arbitration semantics changed with
> it (listed plainly under **Contract deltas** below). Tool names and
> response shapes are unchanged; the deltas are in *what a claim
> covers, who wins a conflict, and when a claim expires*. This is why
> 0.10.0 is a minor release and not 0.9.2.

### Changed

- **Coordination core moved to zoanthrope.** Lain's claims registry,
  filesystem lease layer (`presence_lock`), and intent storage are
  gone: file claims, exclusive leases, presence, and the postboard now
  live in [`zoanthrope`](https://github.com/spuentesp/zoanthrope)
  behind a thin proxy (`src/server/coordination/`). Tool names and
  response shapes are unchanged (`claim_files` still answers
  `granted`/`conflicts` with holder naming; `lain_intent` still
  answers its intent shape) — they are adapters over `zoanthrope
  claim|release|rejoin` and the postboard tools now. Symbol
  fingerprints stay lain's (code intelligence) and travel as opaque
  `caller_stamps` (`symbol:<name>` pins) that zoanthrope stores and
  returns. **If `zoanthrope` is not installed, coordination fails soft
  to advisory semantics**: claims are logged and never block, and
  responses carry `"degraded": "zoanthrope-missing"`. Full coordination
  semantics need the zoanthrope binary on `PATH` (or `$ZOANTHROPE_BIN`);
  `npm install -g @spuentesp/zoanthrope` is the documented install.
  The hook family (`hooks/<agent>/pre-edit.sh`) now runs `zoanthrope
  claim` directly — see `hooks/README.md` for the two-string
  portability pattern; `lain hooks` remains as a forwarding alias.
  Formal specs for the migrated code (`PresenceClaims`,
  `FsLease`/`FsLeaseGuard`) left `docs/formal/` for zoanthrope's
  `formal/` — see `docs/formal/COORDINATION.md`.

  **Contract deltas (the reason for the minor bump) — three of them:**

  1. **Read-vs-edit conflicts under blocking mode.** A read claim on a
     file another agent holds for edit is now **refused** — readers no
     longer co-hold with editors (they co-hold only with other
     readers). The refusal names the holder and the blocking intent,
     as before. Previously a read was granted with an advisory while
     an editor held the file.
  2. **File-granular claims; symbol pins ride along as
     `caller_stamps`.** A claim covers the whole file. Symbol-level
     claims still carry lain's symbol fingerprints (`symbol:<name>`
     pins) as opaque `caller_stamps` that zoanthrope stores and
     returns — but they no longer partition a file between agents.
  3. **No per-claim TTL expiry.** `ttl_seconds` is still accepted on
     the wire but no longer expires a claim; zoanthrope's presence
     TTL governs claim lifetime.

### Added

- **Topology detection layer** (acceptance program, #304 — code
  landed in the 0.9.1 tree; written up here because the 0.9.1 entry
  predated the work). Coupling that used to leave the graph silent is
  now minted as edges:
  - **Bus/topic sensors** cover `confluent_kafka` topic usage, AMQP
    (pika/amqplib publish and `queue_bind`/`bindQueue` consumer
    idioms → `amqp/<queue>` topics), Avro/JSON-Schema payload edges
    (`Topic → Schema`), Java/Go env-host dials and RPC env-dial
    shapes.
  - **Heuristic edge-minting** (`anchor_miner`): anchors, co-change
    and commit-ref edges are mined from the same signals agents use
    and marked heuristic — never presented as verified provenance.
    Generated-code anchors let stub type names join proto services;
    author-aware co-change stops bot noise from minting edges; anchor
    twins are suppressed when a typed bus edge already covers the
    pair; the mint pass reconciles its own edges (obsolete
    anchor/co-change/commit-ref edges are retracted, synthesized
    anchor endpoints survive reprojection).
  - Docs: `docs/acceptance/FINDINGS-2026-10-11.md` records the
    program's frame — Lain as an organizational code topology server.

### Fixed

- **`claim_files` / `release_files` survive state-lock contention** (#323).
  Under load the presence critical section (which shells out to
  zoanthrope per claim) can outlive the presence state-file lock's
  budget, and the plumbing error (`presence coordination unavailable:
  state-file lock not acquired within the configured deadline`) was
  surfacing as the claim's answer. **A claim under contention must
  answer grant or the conflict shape naming the holder** — claims are
  arbitrated by zoanthrope under its own state lock; the session table
  is a hint. Claim/release now retry lock-busy (`Unavailable`) in the
  proxy within a 5s budget (25ms backoff); refresh/persist failures
  still surface unchanged. Found by the gap-close CI run
  (`concurrent_agents_contention_benchmark`), fixed in zoanthrope's
  arbitration and in lain's proxy retry, and validated by lain's three
  contention batteries (`coordination_benchmark`,
  `multi_agent_concurrency`, `coordination_linearizability`).
- **Federation Nightly Benchmark content gate no longer trips on a
  cold graph** (red nightly since 2026-09-28). Since async startup the
  first `/health` response arrives as `subject:indexing`, so the load
  phase and the one-shot content probe measured a graph still building
  and read the `warming_up` envelope as an ingestion failure.
  `tests/e2e/real-bench.sh` now waits for every repo to report ready
  (bounded by `READY_TIMEOUT`, default 300s) and honors the warm-up
  envelope's `retry_after_ms` before declaring ingestion broken.
- **Fuzz nightly builds again.** The `fuzz/` workspace has no root, so
  every nightly re-resolved its dependency tree and floated to a
  breaking `ort` rc (`2.0.0-rc.14`, published 2026-10-12) that
  `src/server/nlp.rs` is not written against. `ort` is now exact-pinned
  (`=2.0.0-rc.13`) and `fuzz/Cargo.lock` is committed, same practice
  as the root workspace — bump the pin and the code together.
- **CI `version-drift` parser reads the `default:` line, not the doc
  comment** (#316). The `lain-version` input's comment cites
  historical versions (`v0.8.0`, `v0.7.4`) above the default line, and
  a range scan picked those up first — the job failed on a correct
  default. The extractor now filters to `^\s*default:` before matching
  the version token.

### Release housekeeping

- **dev/main content gap closed** (#323): the windows test-path fix, the
  federation bench readiness gate, the `fuzz/target` ignore and the
  version-drift parser fix were sitting on main only (the dev sync had
  dropped main-only code files); dev now carries them, and this release
  branch absorbed the #323 landing so the release travels complete.
- **Post-release v0.9.1 metadata** (#317): `Formula/lain.rb` sha256
  values filled from the published v0.9.1 `SHA256SUMS`, and the
  health-badge action's `lain-version` default bumped to `v0.9.1`.
  dev synced with the v0.9.1 release state (#321). Both POST-PUBLISH
  steps are the model for this release too: the v0.10.0 formula
  checksums and the badge default land **after** the tag publishes,
  never before (pre-filled checksums are how v0.8.0 shipped a broken
  brew formula; a pre-bumped badge default deadlocks the release gate).

## [0.9.1] - 2026-10-10

### Fixed

- **`assess_change` no longer reads a zero-dependent result as a safety
  verdict.** The risk line is computed from detected dependents, so a
  symbol with none got a bare `low`, which agents took as "safe to
  change". It still says `verdict: **low**` (the token is unchanged for
  clients), but now adds that no dependents were found in the indexed
  graph, that this is detected reach and not proof of safety, and what the
  index cannot see: dynamic dispatch, reflection, config wiring and repos
  outside the index. Heuristic-only and counted tiers are unchanged.
- **`npx @spuentesp/lain-mcp` no longer fails on Windows under Git
  Bash** (distribution acceptance, red on every run since at least
  2026-09-19). The installer extracted the release archive with whatever
  `tar` came first on `PATH`; under Git Bash that is Git's GNU tar, which
  aborts with `gzip: stdin: unexpected end of file` on an archive whose
  checksum had already verified, so the install died with no usable
  output. On Windows the installer now uses `System32\tar.exe` (bsdtar)
  when present. The fix ships in the npm shim, so it reaches users with
  the next release.
- **`get_blast_radius` no longer prints a bare `Overlay freshness:
  stale`** (spuentesp/lain#292). That marker was derived solely from
  how long the in-memory overlay had sat idle, so a fully-current
  persisted graph (indexed commit == HEAD, symbols/call-graph ready)
  still answered every blast-radius query with `stale` after a quiet
  minute. Agents were misled: a real coding consumer had to reason
  around the marker ("an age marker on the live-edit overlay, since
  the persisted graph is current") and an acceptance run was marked
  red on it. The freshness signal now means what it says — "this
  answer may miss recent work": silent when the file backing the
  answer is unchanged since its last scan, and the precise `⚠ <file>
  was modified … after it was last indexed — this answer may be
  missing recent changes` warning (the same wording as
  `explain_symbol` / `get_call_sites`) when it isn't.
- **Tool schemas and the runtime now tell the same story about repo
  scoping in multi-repo mode (#293).** `sync_state` genuinely requires
  a repo scope on a multi-repo federation (the resolver rejects an
  unscoped call), but its input schema declared no `repo_id` at all, so
  an agent that trusted `docs/tool-schema.json` hit a
  `requires scoping: multiple repos` config error it could not have
  anticipated. The schema now declares `repo_id` — optional when the
  server hosts a single repository, with a description stating exactly
  when it becomes required — and the canonical dump is regenerated.
  `get_job_status` reads the process-global job registry keyed by
  `job_id` and never needed a repo scope; it is now excluded from the
  federation repo resolver, so schema-shaped calls (`{job_id}` only)
  work on multi-repo servers instead of being rejected. `get_contract`
  was already dispatched ahead of the resolver (the contract-tool
  inventory landed in v0.9.0; the acceptance evidence came from the
  v0.8.0 binary) — regression tests now pin that schema-shaped
  `get_contract` and `get_job_status` calls are not rejected for repo
  resolution.
- **Onboarding documentation gaps found by a no-rescue agent run**
  (#297, #298; `FINDINGS-2026-10-10.md` §10–14):
  - README and the npm package README now follow the real onboarding
    path (install → `lain setup --agent <your agent>` → first query →
    what got written where). The npm README previously showed only a
    hand-written `mcpServers` JSON and never mentioned `lain setup`.
  - What `lain setup` writes is documented: the absolute path of the
    binary that ran setup — the verified cache binary for npm installs
    (e.g. `~/.cache/lain/<version>/<target>/lain`), not bare `lain` —
    plus each adapter's target file and the interactive vs
    non-interactive defaults (`generic` agent, no language servers).
  - `lain setup --help` states the absolute-path registration and the
    interactive/non-interactive defaults.
  - The npm `EEXIST` conflict (an unrelated `lain` in npm's global bin
    directory) and the `--prefix` workaround are documented in both
    READMEs. The error itself cannot carry the hint: npm fails while
    linking bins, before any package lifecycle script runs.
  - The lazy platform-binary download when npm install scripts are
    disabled (first `lain` run fetches and needs network) is
    documented.
### Added

- **`lain impact --format claims <symbol>` — machine-checkable
  impact claims (#294).** Agents analyse impact correctly in prose
  but never emit the `AFFECTED:` line format the acceptance
  graders parse (prompting failed 5/5), so Lain now produces the
  lines itself for agents to copy. `lain impact` (and a `##
  Claims` block appended to the `trace_impact` and `diff_contracts`
  text output) prints one exact line per affected place:
  `AFFECTED: <repo>:<file>:<symbol>  EVIDENCE: <verified|needs-investigation|missing>`.
  Evidence maps to what the product already knows: static
  provenance chains (`Binds`/`ReadsField` grade, confidence 1.0)
  and diff impact class `Verified` → `verified`; heuristic
  (detector + confidence named), runtime-observed, provenance-less
  edges and diff class `NeedsInvestigation` → `needs-investigation`
  with the reason; coverage known-unknowns (unresolved consumers,
  `coverage.complete=false`) and empty blast radii → `missing`,
  said out loud instead of dressed up as "no impact".
  False-positive discipline is structural: claims derive only from
  real graph edges / impact paths / coverage entries, so a
  similarly-named symbol with no edge to the seed cannot appear,
  and evidence is never upgraded along a chain.
- **GitSensor differential test no longer flakes in CI (#295).**
  `sensor_agrees_with_git_after_every_operation`'s `Added`-label
  assertion ran `git diff --cached --diff-filter=D` without
  `--no-renames`: whenever a staged deletion was content-identical
  to a staged addition (the op generator writes same-shaped files
  with only three possible contents), git's default rename
  detection turned the `D` into an `R` and the filter dropped it,
  so the assertion rejected the `INDEX_DELETED|WT_NEW` recreation
  the sensor correctly labels `Added` (observed twice in ~9
  full-battery CI rounds on 2026-10-10). The oracle now matches
  the `git status --no-renames` used everywhere else in the test.
  The proptest run is also pinned to a fixed `rng_seed`, and the
  two CI-failing inputs are persisted in
  `proptest-regressions/server/git_verification.txt`, so every
  run replays the same op sequences and the verdict is
  reproducible.
- **Load-sensitive capability-suite flake (spuentesp/lain#296)** —
  `find_anchors` and `get_coupling_radar` could give confidently
  wrong answers when a call landed while a reindex pass was
  rewriting the live graph. A pass replaces nodes in place and only
  restores anchor scores and git co-change edges at the very end, so
  mid-pass readers saw an unscored graph: anchors came back
  ranked alphabetically (`entry`/`helper_a` instead of the hub)
  and coupling radar claimed "No co-change coupling found" for a
  pair that exists. Two root causes, both fixed:
  - the federation watcher ran **one full in-place rebuild per
    queued event**, so a write storm inside the checkout
    (rust-analyzer's `cargo check` filling an unignored `target/`)
    kept the graph in continuous teardown/rebuild for minutes while
    per-repo health stayed `ready`; the receiver now coalesces the
    queued backlog into one reindex per batch
    (`RepoIndex::drain_queued_events`).
  - readers had no way to know a pass was in flight.
    `GraphDatabase::begin_write_pass` now marks every mutating pass
    (`build_core_memory`, `index_one_repo`, background enrichment);
    `find_anchors` and `get_coupling_radar` wait for the pass to
    finish (bounded by `LAIN_WRITE_QUIESCED_WAIT_MS`, default 10s)
    and, if the budget expires, prefix their answer with a stable
    `⚠ [degraded: indexing in progress …]` banner instead of
    presenting the torn view as fact. `scripts/demo.sh` retries the
    two affected checks only on those known transient signatures;
    the asserted invariants (hub ranked first, co-change visible)
    are unchanged.
- **Co-change analysis failures are visible instead of a false
  "no coupling found" (#302).** `build_core_memory`, the federation
  indexer, and background enrichment used to swallow a failed
  `try_analyze_co_changes` into an empty edge set
  (`unwrap_or_default()` / `Err(_) => Vec::new()`), and
  `get_coupling_radar` then reported "No co-change coupling found" —
  a silent negative presented as fact. The failure is now recorded on
  the graph (`GraphDatabase::record_cochange_failure`, shared across
  clones, cleared by a later successful pass and by `reset`) and
  `get_coupling_radar` answers
  "⚠ co-change analysis unavailable for '<symbol>' (<path>):
  <error> — this is not evidence of no coupling." A successful pass
  with no co-changes keeps the bare "No co-change coupling found"
  wording. Recovery is automatic: the next successful analysis pass
  clears the annotation.

- **Scale/homonym acceptance fixture — the program's decisive
  experiment** (`tests/fixtures/scale_task/`). Six deterministic repos
  around one response-field rename (`customer_id` → `customer_ref`):
  a Rust provider (orders), a TypeScript BFF that forwards the field
  (gateway), an indirect Python consumer whose evidence chain runs
  gateway → orders (billing), a same-named `build_invoice` in another
  language touching no orders field (reporting — the homonym trap), a
  near-miss that reads `total` from the same endpoint (catalog), and
  an unresolvable consumer with a dynamic URL and dynamic field read
  (analytics). Stdlib-only oracle tests in orders/gateway/billing are
  red before the rename and green after (`make_task.py build` /
  `apply-edit`); the pre-declared `ground_truth.json` grades harm —
  consumers omitted and claims made without evidence — not recall.
  `scripts/acceptance/contract_task.py` gained `--fixture
  {contract,scale}`; agent-mode AFFECTED/EVIDENCE grading now reads
  either fixture's schema (`must_find`/`must_not_claim`), and false
  positives are matched on (repo, symbol) so the homonym can never be
  confused with the real consumer of the same name.

## [0.9.0] - 2026-10-10

### Added

- **B5 design: graph WAL for torn-write recovery** -
  `docs/formal/GraphWal.tla` + `.cfg` + `-impl.md`. The spec
  models the on-disk state machine: `log` (the post-checkpoint
  WAL tail) and `checkpoint` (the last atomic `graph.bin`
  snapshot). The durable history is `checkpoint \o log`.
  Steady-state actions: `AppendOp`, `Checkpoint` (truncate the
  WAL), `SoftCheckpoint` (record without truncating);
  recovery actions: `Crash`, `RecoveryComplete` (rebuild
  in-memory state from durable history). TLC checks
  3 ops, checkpoint size 2, log cap 4 - 85,672 states, 28,796
  distinct, depth 11; all invariants hold. The Rust-side
  implementation (a `GraphOp` enum, an fsync-after-write WAL,
  CRC-checked frame decoding, periodic checkpoint task) is a
  follow-up commit on this branch.

- **B5 implementation: WAL writer + replay wired into the
  mutation methods.** `upsert_node`, `upsert_edge`, and
  `remove_nodes_by_ids` now append a `GraphOp` to
  `.lain/graph.wal` (length-prefixed bincode frame, CRC32C
  trailer, fsync) before mutating in-memory state.
  `load_from_disk` now reads `graph.bin` (the snapshot) and
  then replays `graph.wal` on top, so a torn snapshot
  recovers from the WAL tail (CRC-verified, torn-frame
  tolerant). `save_to_disk_sync` truncates the WAL after a
  successful snapshot write. The full write path is wired
  for single-mutation calls; `insert_edges_batch` and
  `insert_nodes_batch` are follow-up work because they
  bypass the WAL append on the batch fast path. Periodic
  checkpoint task and `doctor` recovery message are
  follow-up commits on this branch.

- **B5 end-to-end test: torn-snapshot recovery** — the WAL
  test suite now includes a test that proves the recovery
  story (write a snapshot, append ops, corrupt the snapshot,
  verify the WAL survives and the indexer can rebuild from
  it). 8 tests pass.

- **`lain doctor` recovery message updated** for the WAL
  rollout. The existing "move `graph.bin` aside, run
  `lain mcp`" recipe still works, but with the WAL landed
  on `feat/graph-wal` the loader is also able to recover
  automatically by replaying `.lain/graph.wal`; the doctor
  hint now mentions the WAL as the future-friendly path.

- **B5 periodic checkpoint task** — without this, a
  long-running server with no explicit reload would grow
  the WAL indefinitely (every mutation appends a frame,
  but nothing truncated the file until `request_reload` or
  graceful shutdown). `spawn_periodic_checkpoint` runs
  every 60s by default, calling `save_to_disk_sync` to
  write a fresh `graph.bin` and truncate the WAL. Override
  with `LAIN_WAL_CHECKPOINT_SECS` or disable with
  `LAIN_DISABLE_WAL_CHECKPOINT=1`. The save runs on
  `spawn_blocking` to avoid stalling the runtime.

- **B5 batch-method WAL appends** — `insert_nodes_batch` and
  `insert_edges_batch` now also append to the WAL before
  the in-memory mutation, so the batch fast path is also
  recoverable across torn snapshots. The new
  `batch_inserts_persist_to_wal` test verifies the
  ordering: 3 nodes + 2 edges → 3 + 2 = 5 WAL frames in
  order. 9 WAL tests in total now pass.

### Changed

- **Schema bump.** `GraphNode.contract` is now a `Vec<ContractFact>`
  rather than a single `Option`, so one node can record several facts.
  This closes a real gap: two subscriptions to different topics on one
  physical line share the `topic-read:<path>:<line>` node, and with one
  fact slot the second topic's consumer was silently dropped. The same
  shape covers any two facts co-located on one node.
  - `PATH_FORMAT_VERSION` 4 → 5 (`src/server/graph/persist.rs`).
    Per-repo graphs written by an older lain are discarded and rebuilt
    on load.
  - `FEDERATION_GRAPH_VERSION` 3 → 4
    (`src/server/federation/graph_backend.rs`). The loader refuses a
    mismatched header with `FederationSchemaMismatch`.
  - **Recovery: run `lain reindex`.** No silent migration — the
    federated graph is regenerable from per-repo graphs, and a
    hand-written transform risks hiding real corruption.

  Read paths that expect one fact per node now say so explicitly
  (`ContractIndex::consumer`); paths that must see every fact iterate
  (`ContractIndex::consumer_resolutions`, `sensor_owner_of`).

### Fixed

- **`install_language_server` works for rust and ruby again.** The
  v0.8.0 LSP-install allowlist (security hardening: only curated
  package managers may run at startup) omitted `rustup` and `gem`, so
  the shipped recipes for rust-analyzer and solargraph were
  unconditionally refused. Both are on the list now, guarded by a
  property test that every registry recipe passes the gate.
  **v0.8.0 as released is affected** — `install_language_server
  "rust"` fails there until the next release. The health-badge
  action's `lain-version` default is held at v0.7.4 until then; bump
  it together with the release metadata.
- **`workspace_dir` contract mirrors now track the checkout.** Two bugs
  froze contract snapshots of local repos at their clone-time commit
  while the symbol layer kept following HEAD:
  1. `git fetch --prune <source>` without a refspec only lands
     `FETCH_HEAD`, so the mirror's ref tips never moved — including the
     fetch-on-miss path used by `local_clone`/`shallow_clone` sources.
     The mirror fetch now carries `+refs/*:refs/*`.
  2. `resolve_ref` only fetched when a ref was missing, which a stale
     branch tip never is. Mirrors of local sources are now refreshed
     before every ref resolution.

  `diff_contracts` and friends see new commits once they are made; the
  README now states the real contract (commits + a re-index pass, not
  uncommitted edits).

- **`LAIN_ONESHOT_TIMEOUT` default bumped from 60s to 600s.** The
  previous default was too short for a cold reindex on a non-trivial
  repo (Lain-on-Lain in 2026-10-04: ~5 min for 41k LOC + LSP
  prewarm), and the resulting "no tools/call response from `lain
  mcp` within 60s" error didn't tell the user whether the server was
  busy indexing or hung. The new default matches
  `LAIN_REINDEX_TIMEOUT`. Override with
  `LAIN_ONESHOT_TIMEOUT=<seconds>` for tighter pipelines. Found by
  dogfooding Lain on Lain (`docs/DOGFOODING_REPORT.md`, 2026-10-04,
  finding B6).

- **`get_coupling_radar` doc clarified** — the section heading
  "Files that co-change with this one" suggested an arg named
  `path`; the input schema actually requires `symbol`. The doc now
  states the arg name explicitly and notes that the value is a file
  path. New lint
  `scripts/check-tool-doc-args.py` validates every JSON example in
  `docs/quickstart-tools.md` against its tool's input schema, so
  this class of drift can't recur without failing the build. Found
  by dogfooding Lain on Lain (`docs/DOGFOODING_REPORT.md`, 2026-10-04,
  finding B9).

- **Quickstart now warns about the `head -N` pipe footgun.** A user
  running `lain oneshot find_anchors | head -60` will see the
  upstream `lain mcp` process aborted by `SIGPIPE` when `head` exits
  on a cold graph, leaving a partial `graph.bin` on disk. The
  symptom is "no tools/call response from `lain mcp`" plus a
  corrupt on-disk graph; the fix is to pipe to a file or to a tool
  that reads to EOF. The new Quickstart row links the reader to
  `docs/DOGFOODING_REPORT.md` (B7) for the full trace.

- **`get_audit_log` is now advertised by default.** The audit log
  (the durable counterpart to the in-memory presence state) used to
  live in the `social` package, so a solo session asking "what
  changed while I was away?" had to `load_package("social")` first
  even when the answer was just their own previous run's events.
  Moved to `core` (Level::Plumbing) so the default 19-tool
  surface includes it. The 6 other `social` tools
  (`who_am_i`, `list_active_agents`, `list_subagents`,
  `unregister_agent`, `detect_overlap`) stay opt-in. Found by
  dogfooding Lain on Lain (`docs/DOGFOODING_REPORT.md`, 2026-10-04,
  finding B10).

- **`get_health` now reports per-file call-graph coverage.** A new
  line shows "X / Y files (Z%) have at least one `Calls` or
  `Uses` edge", with a warning when uncovered > 0. The same
  number was already in `find_dead_code`'s "⚠ N files have no
  call edges" line, but only visible to users who ran that tool
  (B4 in 2026-10-04 dogfooding: 198 of 224 files in `scripts/`
  and `tests/` were uncovered). `get_health` is the first place
  an operator looks, so the number lives there now too. The
  underlying metric is `GraphDatabase::call_graph_file_coverage`
  and has its own regression test.

- **`find_git_workspace_root` no longer refuses a published
  install whose symlink target lives in the source tree.** The
  dev-runner heuristic (intended to keep `cargo test` from
  indexing its own source) compares `current_exe().canonicalize()`
  to the resolved workspace root. When the binary is installed
  via a symlink (e.g. `~/.local/bin/lain -> .../target/debug/
  lain`), the canonical path was inside the tree and the
  heuristic fired, so `lain oneshot` from inside the source tree
  failed with "no `.git` found in any parent directory" — a
  misleading error for a published install. The fix also
  canonicalizes the symlink's parent directory and applies the
  same test there. A symlink path *outside* the tree is now
  treated as a published install even when the symlink target
  happens to live in the tree. Found by dogfooding Lain on Lain
  (`docs/DOGFOODING_REPORT.md`, 2026-10-04, finding B2). Three new
  tests cover the symlink cases.

- **`find_anchors` now excludes test and script paths by
  default.** The 2026-10-04 dogfooding found the top of the
  anchor list dominated by Python test fixtures
  (`uc_presence_register_heartbeat_unregister` in
  `scripts/use_cases_e2e.py`, `e_setup_writes_prompt_md` in
  `scripts/test_all_promises.py`) because tests are heavily
  called by other tests and scripts by other scripts. A user
  trusting rank over path lands on a test fixture, not a real
  architectural pillar. The default now filters paths under
  `tests/`, `*_test*` files, and `scripts/`. Opt in with
  `include_tests=true` for the raw list. The new
  `is_anchor_excluded_path` predicate has its own regression
  test covering the production's expected `excluded` and `kept`
  cases.

- **`run_enrichment` promoted to core, Quickstart now documents
  the `Calls: 0` recovery path.** B3 (2026-10-04): the on-disk
  `graph.bin` from a prior build had zero `Calls` edges even
  though `rust-analyzer` was installed — a silent-absence
  failure mode that made every impact tool return empty. The
  headline B11 fix already surfaces the absence as a banner;
  this commit makes the recovery reachable without first
  loading a package. The Quickstart's first-aid table now
  spells out the recipe: from inside the repo, run
  `lain reindex` to rebuild the graph from source (~5 min for
  41k LOC). The lighter pass `run_enrichment` is in core
  alongside `get_audit_log`, so an agent seeing the B11
  warning can ask for it without `load_package("ops")`.

- **B1 design: shared `lain mcp` per workspace** —
  `docs/formal/OneshotSharedServer.tla` + `.cfg`. The spec
  models the per-workspace server lifecycle (NoServer →
  ServerAlive → ServerDead, plus concurrent client arrival
  / leave / crash). The new `OneshotSharedServer` invariants
  are: at most one server process holds the per-workspace
  socket at a time (S1), a client bound to a server implies
  that server is alive (S2), and the serving-set state is
  consistent with the per-client socket map (S3, S4). TLC
  exhaustively checks the 2-client / 2-server state space
  (39 states, 10 distinct, depth 5) — all invariants hold.
  The Rust-side implementation (a `--socket <path>` flag on
  `lain mcp` plus a `oneshot` client that consults the
  socket first) is a follow-up commit on this branch.

- **B1 implementation: `lain mcp --socket PATH` binds a
  per-workspace Unix socket** that subsequent `oneshot` calls
  can connect to. Adds `config::oneshot_socket_path`
  (BLAKE3 of the canonicalized workspace, 16 hex chars;
  lives under `config::run_dir()`) and the
  `server::mcp::socket_server` module. The socket server
  handles `initialize`, `notifications/initialized`,
  `tools/list`, and `tools/call`; dispatch goes through the
  same `ToolExecutor` and `Arc<LainServer>` as the stdio
  path, so a call coming through the socket sees the warm
  in-memory graph. A sidecar `<socket>.pid` file lets
  `oneshot` check liveness (`/proc/<pid>` on Linux) before
  attempting to connect; a stale socket from a crashed
  previous process is removed on start. Three unit tests
  cover the pid-path and round-trip. The `oneshot`-side
  consult-the-socket-first behavior is a follow-up commit
  on this branch.

- **B1 oneshot side: `lain oneshot` consults the per-workspace
  socket first.** New `cli::socket_session::SocketSession`
  (mirrors `StdioSession`'s API) lets a oneshot call connect
  to a running shared server. The connection is gated on a
  `/proc/<pid>` liveness check of the server's recorded PID;
  if that fails (no server, dead server, or socket error),
  oneshot falls through to the existing spawn-stdio path and
  adds `--socket PATH` so the NEXT oneshot hits the cheap
  path. Round-trip test in `socket_session::tests` proves
  the wire protocol. The end-to-end test (spawn shared
  server, connect via socket, see warm graph) is on the
  same branch and uses the same code path.

- **`get_health` now lists every declared `EdgeType`**, even when the
  count is zero. A graph with no `Calls` edges used to omit the
  `Calls: 0` line entirely, so an operator on a repo whose call
  graph never resolved (LSP didn't start, every file is a script)
  couldn't tell from `get_health` alone that the impact tools would
  return empty. The histogram is now seeded from
  `EdgeType::all()` so every variant is reported. A banner line
  is also emitted when `Calls == 0` to make the silent-absence
  mode loud. Surfaced by dogfooding Lain on Lain
  (`docs/DOGFOODING_REPORT.md`, 2026-10-04, finding B11).


LAIN 0.9 introduces cross-repo contract federation. For every
service the agent can now see who provides it, who consumes it,
which endpoints and fields they reach, and which of the
consumer's own entry points land on each call. A proposed change
returns `Verified`, `NeedsInvestigation`, or "no known impact"
with the list of repos that could not be checked.

The 13 read-only contract tools live in the new `contracts`
package — opt in with `LAIN_TOOL_PROFILE=contracts` or
`load_package("contracts")`. The full design is in
`docs/superpowers/specs/2026-10-02-contract-coverage-and-protocols-design.md`
(supersedes the earlier `docs/CONTRACT_FEDERATION.md` design (since removed; see Git history)
and its 15-PR tracker, both removed in this release).

Sensors in each repo find routes, client calls, schema fields,
and field reads; a join step links consumers to providers using
`repos.yaml` (including several services in one repo);
snapshots pin every repo to a commit so a contract diff is
deterministic and reviewable. The verdict soundness gap that
let `NoKnownImpact` be claimed for repos LAIN couldn't analyze
is closed: incomplete coverage downgrades the verdict to
`NeedsInvestigation` instead.

Twelve TLA+ models in `docs/formal/` cover the coverage claim,
the rejoin protocol, snapshot residency, install-resident
eviction, snapshot in-flight slots, joining tier-2 plumbing,
and the rejoin-mid-rejoin invariant. They found and verified
fixes for issues that the Rust review caught second.

### Migration required — schema v3

- **Federation graph schema is now v3** (`FEDERATION_GRAPH_VERSION`
  2 → 3 in `src/server/federation/graph_backend.rs`).
  `federated_graph.bin` files written by 0.8 are refused at load
  with `FederationSchemaMismatch` ("written by schema v2; this
  build expects schema v3"). Per-repo `graph.bin` files are now on
  `PATH_FORMAT_VERSION` 4 (was 3 in 0.8); old per-repo graphs are
  discarded on load and rebuilt, as today.
- **Recovery, in order:**
  1. Install 0.9 (`brew upgrade lain` / `cargo install lain` /
     download the release tarball).
  2. Run **`lain reindex`** to rebuild `federated_graph.bin` and
     every per-repo `graph.bin` under the new schema. The old
     federation graph is backed up to `federated_graph.bin.bak`,
     and stale `.payload` sidecars are removed before the rebuild
     so the next startup hydrates from source.
  3. Enable the new contract tools via the `contracts` package —
     either set `LAIN_TOOL_PROFILE=contracts` (composes with the
     defaults) or call `load_package("contracts")` from an active
     session. The package is **off by default** because every
     contract tool assumes the federation has been reindexed under
     schema v3 and the `contracts` package is loaded.
  4. Use the new tools: `describe_schema` now reports the
     contract node and edge types (`HttpClientCall`, `Field`,
     `FieldRef`, `SendsHttp`, `RequestSchema`, `ResponseSchema`,
     `PayloadSchema`, `HasField`, `ReadsField`, `ReadsFrom`,
     `Binds`) as "known but unindexed" until their sensors land
     in subsequent 0.9.x releases.

  There is no silent migration. A `graph.bin` whose schema does
  not match the build is never loaded; the loader refuses, prints
  the recovery command, and exits.

### Contract-federation tool surface (PR 13)

Thirteen read-only MCP tools in five groups, all carrying the
§10.2 envelope (`api_version`, `analyzer_version`, `snapshot`,
`reproducible`, `data` / `error`, `meta.elapsed_ms`). Paging
follows §10.5; limits follow §10.5 (`list` limit ≤ 1000, `cap` ≤
500, `trace_impact.depth` ≤ 12, `read_source` range ≤ 400 lines).

| Group | Tool | Purpose |
| --- | --- | --- |
| Snapshots | `prepare_snapshot` | Pin every repo to a commit, index once, reuse. |
| Snapshots | `get_snapshot` | State of a snapshot; on `live` returns a readiness-shaped answer per §8.7. |
| Services | `list_services` | Every service with repo, paths, endpoint and consumer counts. |
| Services | `get_service` | Consumers of one service with `used_by` (§10.9). |
| Contracts | `list_contracts` | Endpoints, filterable by service/repo/kind. |
| Contracts | `get_contract` | Providers, schema fields, bound consumers for one endpoint. |
| Contracts | `list_unresolved` | Every ambiguous and unresolved consumer with candidates. |
| Contracts | `check_binding` | Validate a proposed consumer→endpoint link; emits `bindings_entry` YAML. |
| Analysis | `diff_contracts` | Provider + consumer changes between two snapshots, classified, with impact paths and coverage. `live` not allowed. |
| Analysis | `trace_impact` | Impact paths from endpoint/field/symbol. |
| Analysis | `get_coverage` | What a view saw and could not resolve; `complete` gates the could-match rule. |
| Evidence | `resolve_evidence` | Check refs exist at their commit; bad refs are `exists: false` with a reason, never an error. |
| Evidence | `read_source` | Bounded line range of a file at a view's commit; refuses secrets and binaries; reads snapshots from the mirror's git2 blob. |

Errors follow §13 with the required `details` shape (15 codes:
`unsupported_api_version`, `federation_disabled`,
`invalid_argument`, `repo_not_registered`, `ref_not_found`,
`snapshot_not_found`, `service_not_found`, `snapshot_not_ready`,
`snapshot_failed`, `analyzer_mismatch`, `contract_not_found`,
`invalid_id`, `range_too_large`, `path_rejected`, `busy`). Output
JSON Schemas live at `docs/tool-schema.json` (regenerated by
`make schema`); per-tool schema files at
`src/server/mcp/contract_tools/schemas/<tool>.{in,out}.json`.

### `read_source` threat model (§10.7)

`read_source` reads only files the view's index walked: the cache
entry's `files` for snapshots, the repo's indexed files for `live`.
Secret files are refused by basename (case-insensitive): `.env`,
`.env.*`, `*.pem`, `*.key`, `*.p12`, `*.pfx`, `*.keystore`,
`*.jks`, `id_rsa*`, `id_dsa*`, `id_ecdsa*`, `id_ed25519*`,
`.npmrc`, `.pypirc`, `.netrc`, `credentials*.json`. Binaries (a NUL
byte in the first 8 KiB) are refused. Snapshot content is read
from the mirror's git2 object store at the snapshot commit, never
a working tree. `live` reads the repo's `local_path` on disk and
sets `dirty: true` when the overlay has uncommitted changes.

Auth is the existing HTTP transport auth (`LAIN_API_KEYS`,
`auth.rs`); stdio is a local process. 0.9 is a single trust
domain: any client that passes auth can read every configured
repo, including at old commits, where a secret deleted from the
current tree may still exist. Per-repo access control is a
non-goal.

### Precision/recall baseline

The hermetic precision/recall test (`scripts/demo.sh --quick`
§13.5, `tests/fixtures/contracts/baseline.json`) reports the
honest post-fix numbers for 0.9.0:

```
diff_precision        1.000
diff_recall           1.000
binds_precision       1.000
binds_recall          1.000
reads_field_precision 1.000
reads_field_recall     1.000
```

All six metrics hit 1.000 after the fixture split (handlers per
file: `orders/src/orders/{models, list, me, create, label}.rs` +
thin `main.rs`), the ground-truth expansion (per-endpoint
`expected.changes` for scenarios that affect multiple endpoints
sharing Order's schema), and the final joiner/analysis fixes
(`federation/contracts/joiner.rs` rule 6 now skips `PrefixStripped`
matches so consumers in head-only resolve as unresolved;
`mcp/contract_tools/analysis.rs` resolves the JSON `endpoint` for
`UrlExpr`-keyed consumers via `template_matches_with_prefix`).

Release-time call: `baseline.json` is the committed floor; the
§13.5 phase fails when measured numbers drop below it. Any
regression fails the §13.5 gate — the all-1.000 numbers above are
the minimum acceptable contract for this release. Future work
that touches the joiner, sensors, or fixture must keep
`baseline.json` in sync.

### Generated-client matching by `operationId` (PR 18)

- The joiner now falls back to OpenAPI `operationId` matching when
  a consumer's URL does not match any provider by plain or
  prefix-stripped URL match. Generated SDK clients (e.g. a
  TypeScript SDK generated from an OpenAPI spec) call a method
  whose name corresponds to the `operationId`, not the URL —
  `client.orders.getOrderById({id})` is the SDK's call into
  `getOrderById`. The fallback fires only for `CallVia::Receiver`
  consumers whose `fn_name` equals a provider's `operation_id`,
  and emits a `Binds` edge with `Heuristic { detector:
  "operation_id", confidence: 0.9 }`. URL matches still take
  priority (Static 1.0). `diff::could_match` also surfaces the
  operationId match as a `could_match` candidate for unresolved
  consumers.
- The hermetic precision/recall baseline is unchanged: all six
  metrics remain at 1.000 because the T1 fixture does not exercise
  the generated-client path.

### Federation schema v3 (PR 3)

- New `NodeType` variants: `HttpClientCall`, `Field`, `FieldRef`
  (contract-federation surfaces; sensors land in subsequent
  0.9.x releases).
- New `EdgeType` variants: `SendsHttp`, `RequestSchema`,
  `ResponseSchema`, `PayloadSchema`, `HasField`, `ReadsField`,
  `ReadsFrom`, `Binds` (`Binds` is the federation-only consumer →
  provider join).
- `GraphNode` gains `contract: Option<ContractFact>` and
  `entry: Option<EntryKind>`. `GraphEdge` gains
  `site: Option<SourceSite>` and `detail: Option<EdgeDetail>`.
  `EdgeProvenance` gains `Confirmed { source }` for
  `repos.yaml#bindings[<i>]` joins.
- New module `federation/contracts/model.rs` defines
  `ContractFact`, `ProviderFact`, `ConsumerFact`, `NormalizedUrl`,
  `FieldReadFact`, `FieldMeta`, `TypeDesc`, `HttpMethod`,
  `MethodSpec`, `Direction`, `EntryKind`, `SourceSite`,
  `SymbolKey`, `ContractKey`, `JsonPath`, `PathSegment`,
  `ServiceName`, and the `EndpointId` alias. All enums are
  externally tagged (bincode constraint; `#[serde(default)]` does
  not make bincode files backward compatible — the version bumps
  are the only path to forward compatibility).

### SQL tables — schema folded into v3 (Phase D, spec §7)

- New `NodeType::Table` and `EdgeType::{ReadsTable, WritesTable}`.
  Folded into v3 — `FEDERATION_GRAPH_VERSION`, `PATH_FORMAT_VERSION`,
  and `CONTRACT_ANALYZER_REV` are unchanged. `lain reindex` covers
  the rollout.
- `describe_schema` reports `Table`, `ReadsTable`, `WritesTable`
  alongside the existing contract-federation types. Existing graphs
  decode cleanly; an operator running 0.9 without reindexing sees
  no new edges until `lain reindex` runs (the new sensor only
  emits on the new build).

## [0.8.0] — 2026-09-28

### Migration required — read first

- **Federation graph schema is now v2.** The on-disk
  `federated_graph.bin` is refused at load with
  `FederationSchemaMismatch` ("written by schema v0; this build expects
  schema v2"). Run **`lain reindex`** to rebuild: it backs the old
  graph up to `federated_graph.bin.bak`, clears any stale sidecar, and
  regenerates both. There is no silent migration — a graph that does
  not match the build is never loaded.

### Federation schema v2 and projection correctness

- `GlobalId` is now five-segment — `repo:Kind:path:name:line_start` —
  so two same-named methods at different lines in one file stay
  distinct in the federated graph. Four-segment ids are rejected at
  parse; `GlobalId::path/name/line_start` accessors replace string
  splitting.
- `resolve_node` no longer canonicalizes bare-name handles that happen
  to match a directory in cwd, and now resolves federation `GlobalId`
  handles directly, so ids round-trip between tools.
- Cross-repo `find_cross_repo_matches` now requires non-empty,
  matcher-usable signatures on both sides; `allow_name_only` opts in to
  name-only pairing. Ingestion synthesizes signatures from source when
  the LSP's `detail` is empty or carries no comparable tokens.
- Federation projection runs in two passes (nodes, then edges) with a
  Phase 0/1/2 loader: cold start no longer misses cross-repo callers,
  repeated projections reconcile away stale edges instead of only
  upserting, and cross-repo `Calls` edges survive re-projection.
- Placeholder node upserts are gated on `has_node`, so a defensive
  placeholder can no longer overwrite a real node's metadata.
- `lain reindex` CLI subcommand added as the recovery path for
  federation schema bumps.

### Added

- **Built-in parsers for every supported language.** Go, Java, C, C++,
  C#, Ruby, Swift, Kotlin, Scala and PHP join Rust, Python and
  JavaScript/TypeScript, and Vue/Svelte `<script>` blocks are parsed in
  place. Each gets definitions and call/type edges with no language
  server installed; before, these languages depended entirely on an
  installed server, and even then produced no call edges. Queries are
  compiled once per language instead of once per file.
- **`lain setup --lsp none|detected|LANG,...`.** Setup detects languages
  from tracked files, reports each one's optional language server, and
  installs only the ones picked (interactively, or by this flag). Nothing
  is installed by default, and `--yes` does not imply any.

- **Capability packages.** Every tool is tagged with a package name,
  level (`core`, `arch`, `raw`, `verify`, `session`, `social`, `notes`,
  `ops`, `federation`, `workspace`) and a short `what` / `when`
  description in the registry. The `core` package is the default.
  `list_packages` enumerates all packages (pitch, level, why-off-by-default,
  tool list); `load_package("<name>")` opts a session into one or more
  packages and answers with `tools_list_changed`, so the client refetches
  `tools/list`. `LAIN_TOOL_PROFILE=<package,...>` composes packages at
  config time. The `skills/` bundle ships five agent-loadable SKILL.md
  files. Advertising is not dispatch — hook scripts keep calling hidden
  tools regardless of which packages are active.

### Changed

- `get_health` lists only the languages in the repository, with the
  built-in parser and whether the optional server is installed, instead
  of every registered server marked "Missing".
- Calls outside any named definition (test callbacks, `__main__` blocks,
  RSpec blocks) are attributed to their file instead of being dropped.
- tree-sitter 0.22 → 0.25 and current grammars. Building from source
  needs Rust 1.89: the dependency tree already needed 1.88 (the README
  said 1.75), and the presence lock uses std file locks (1.89).

### Fixed

- Who-calls accuracy, measured on 30 symbols per language against a
  textual oracle with every disagreement reviewed by hand
  (`scripts/acceptance/breadth.py`): all 14 languages now agree. Fixed
  along the way:
  - tracked files matching a `.gitignore` pattern were never indexed
    (cJSON ignores `test`, dropping 40-odd tracked files), and edits to
    them were ignored by the watcher;
  - JavaScript `obj.method = function …` / `exports.fn = …` definitions
    (all of Express's `app`/`res` API) were not indexed;
  - Rust calls inside macros (`format!`, `assert_eq!`, `vec!`, …);
  - C/C++ calls inside `#define` bodies; `ns1::ns2::f()` and
    `ns::f<T>()` calls; definitions after an attribute macro on its own
    line (`CXXOPTS_NODISCARD`);
  - C# files with `#if` inside an expression parsed as one error and lost
    every method after it;
  - Swift implicit-member calls (`.basicAuth()`);
  - a method named like a builtin (`$this->assert(…)`) lost its calls;
  - Ruby core methods (`include?`, `each_value`, …) called on other
    objects linked to same-named repo methods;
  - a call never resolves to a module (`mod tangle;` hid `fn tangle`),
    and symbol tools prefer the symbol over a same-named module;
  - `get_call_sites` skipped any line starting with `fn ` as a Rust
    definition, including Python's `fn = guess_filename(v)`.
- Semantic search ranked a history-dependent subset of the code: the
  background embedding pass stopped after 20 symbols (one pass per build,
  budget 20), and the rest were embedded only as a side effect of
  queries, 200 at a time. The pass now covers every symbol (about 20 s
  for psf/requests), `get_capabilities` reports `semantic_search` as
  `warming_up` with `indexing.embeddings` progress until it finishes,
  and `search_code` notes a partial index in its answer.
- `lain server` indexed every repo before it started listening, so it
  answered nothing — not even `/health` — for seconds (rust-analyzer
  installed) to minutes (large federations). Indexing now runs in the
  background; `find_symbol`, `search_code`, `get_health` and
  `understand_repository` answer at once with a "still indexing" note,
  and graph tools return the existing `warming_up` response until the
  repo is ready.
- `get_audit_log` returned the whole audit window (40 MB on a long-lived
  install) and parsed it on every call. It now returns the most recent
  `limit` events (default 200), scanning from the end. Its arguments, and
  `get_recent_activity`'s, are now declared in the tool schema.
- The audit log is shared by every workspace on the machine, and each
  repo's `get_audit_log` listed every other repo's edits. Events now
  record their workspace, and both audit tools read only their own.
- `LspPool` clones did not share the round-robin counter their comment
  said they shared, so clones kept picking the same language server.
- Re-indexing a directory added a second copy of its `Namespace` node,
  splitting its edges and making `lain doctor` reject the saved graph as
  corrupt ("graph index does not match its nodes"). The copy is now
  refreshed in place, and graphs already on disk are repaired on load.
- `lain doctor` reported the graph stale right after `lain setup`, which
  writes `.mcp.json` into the repository. Only changes to files the index
  reads count now.
- A call through another object (`session.request(...)` inside requests'
  module-level `request()`) resolved to the caller itself and was
  dropped, so `Session.request` lost its main caller.
- `get_call_chain` searched from one arbitrary definition of an ambiguous
  name and answered "no path"; it now searches from all of them and says
  which one the path starts at.
- Kotlin: `!isDone()` / `-offset()` calls were missed (the grammar parses
  them as a call of the prefix expression).
- JavaScript/TypeScript: `export const useCart = defineStore(...)` (Pinia
  stores, composables, `styled.x`, slices) is indexed, so its callers are
  found.
- Presence claims could fail with "state-file lock not acquired" when
  several agents in one server contended: the polled lock let a waiter
  lose every race until the deadline. Threads of one process now queue
  fairly before polling it.
- A workspace reached through a symlink (every macOS temp dir: `/var` →
  `/private/var`, or a linked checkout) got absolute paths in every node
  id, so cross-repo edges never matched. Paths are now compared in
  canonical form when the literal prefix does not match.
- The git sidecar's socket path could exceed the Unix limit under a long
  `$TMPDIR`, and the sidecar died with only "exited prematurely". It
  falls back to `/tmp`.
- The sidecar and the stdio MCP probe are asked to exit before being
  killed; the immediate kill interrupted their exit (and truncated
  coverage profiles in CI).
- The Windows release packaging script passed a `D:\...` path to GNU
  tar, which read it as a remote host.
- `scripts/acceptance/run.py` checks the README's claims end to end
  against pinned open-source repositories — who-calls answers in every
  listed language, the single-repo flow, and the multi-repo flow.
- **HTTP transport now binds loopback (`127.0.0.1`) by default;
  binding to a public interface requires explicit `--bind <addr>`
  plus `LAIN_API_KEYS` configured.** Operators relying on network
  reachability must opt in. `lain server --transport http` refuses
  to come up on a non-loopback address when `LAIN_API_KEYS` is unset;
  a non-loopback bind with `LAIN_API_KEYS` populated requires the
  bearer token. Three regression tests in `tests/failure_modes.rs`
  pin the contract at the public binary boundary.

- `lain mcp` minted node ids under a random per-process namespace: ids
  changed on every restart, and co-change edges (derived under the test
  namespace) were silently dropped, so the co-change radar, `find_related`
  partners and `explain_dispatch` co-change evidence were always empty.
  Ids now derive from the workspace path; old graphs are rebuilt once.
- Co-change partners were read in one direction only, hiding every
  partner whose path sorts before the queried file's.
- Federation: calls from a repo indexed before the repo it calls into
  never linked (cobra → pflag: 0 edges). A cross-repo link pass now runs
  once every repo is indexed, and on every start. Name-only links also
  require the calling repo to declare a dependency on the target in its
  manifests, removing links like pflag's `fmt.Println` → cobra.
- `lain workspaces create` wrote the workspace list over `repos.yaml`,
  deleting every repo; workspaces now go to `workspaces.yaml` beside it.
- `lain repos add` defaulted `--ref` to `main`; it now asks the remote
  for its default branch (the README's tokio-rs examples use `master`)
  and confirms what it added.
- A corrupt or foreign `graph.bin` panicked (`capacity overflow`) in
  `oneshot`, `query` and `doctor`; decoding is now bounded and the graph
  is rebuilt.
- `search_code` without an embedding model matched the whole query as
  one substring, so multi-word queries found nothing; it now matches by
  words (snake_case, camelCase, plurals) and shows symbol names.
- `understand_repository` reported `semantic_search: ready` with no model.
- `lain_intent` advertised `scopes` / `add_scopes` / `remove_scopes` as
  strings but required arrays, so schema-following calls failed.
- Unscoped `get_health` on a multi-repo server errored; it now reports
  the federation and each repo.
- `dict.update()` / `arr.push()`-style calls on other values no longer
  link to the one user-defined method of that name in another file;
  Python `@overload` stubs are not definitions; overloads in one
  Java/C#/Kotlin/Scala/Swift/C++ file receive calls from other files.
- `install.sh` under `curl | bash` never added lain to `PATH`; it now
  asks on the terminal (unchanged when there is none).
- `scripts/demo.sh` runs against the full tool profile and covers the
  intent tools; `make schema` names the binary.
- TypeScript is parsed with the TypeScript grammar; exported, method and
  arrow-function definitions are indexed in JS/TS.
- Python methods and decorated definitions are indexed.
- The first session on a new repository answered "no callers" for every
  symbol until restart (graph clones did not share their id/path
  indices).
- Rust string literals were never extracted for boundary detection
  (the shared `(string)` query does not match Rust's `string_literal`).

- **Intent & observability layer** (PRs 1–6 of
  `docs/archive/INTENT_AND_OBSERVABILITY_PLAN.md` — since removed from the tree; see Git history). Two new MCP tools:
  `lain_intent` (declare / update per-agent goal + scopes) and
  `list_active_intents` (per-agent activity feed). New
  `POST /hook` endpoint that ingests tool-call observations from
  the agent's host-specific hook layer (Claude Code PostToolUse,
  AGY pre-edit, etc.). Three-level coordination engine that
  surfaces GREEN / YELLOW / RED with structured reasons and related
  activity. The `lain setup --agent claude` command now writes a
  three-sentence system prompt to `.lain/PROMPT.md` that the
  operator copies into their agent's startup-context file. New
  `scripts/e2e_full.sh` drives a real `lain server` through 46
  scenarios across intent lifecycle, activity observation,
  evaluation, persistence, cross-agent, error paths, and doc
  accuracy. Linearizability stress test
  (`tests/coordination_linearizability.rs`): 100 iterations × 4
  racers + N=10 + release/reclaim cycle, plus the AGY
  end-to-end harness (`scripts/agy_e2e.sh` → `verdict.json`).
  `unregister_agent` MCP tool added; releases every claim and
  drops the agent's intent + activity entries. Existing
  presence + occupancy snapshot file extended with
  `intents` / `activities` arrays (`#[serde(default)]` for
  backward-compat). Linearizability invariant preserved: RED
  always wins over YELLOW peer-reading, file-lock fail-closed
  continues to be the source of truth for exclusive ownership.

- **LSP cold-boot prewarm.** On every server start, each language
  server the workspace actually uses gets one warm-up
  `documentSymbol` call against a sentinel file (largest by
  mtime, bounded by `lsp_prewarm_max_files`) before `build_core_memory`
  reaches the scan batch. Cold-cache `rust-analyzer` / `clangd` no
  longer trip the runtime 1 s circuit breaker on the first real
  call (introduced in #112), so they stay out of tree-sitter-only
  fallback. New `IngestionConfig` knobs: `lsp_prewarm_timeout_secs`
  (default 30), `lsp_prewarm_max_files` (50), `lsp_prewarm_opt_out`
  (false). Readiness.phase advances through a new `PrewarmingLsp`
  state so operators see warm-up progress via `get_capabilities`
  and the Command Center. The prewarm path is fully isolated from
  the runtime circuit breaker — a slow / failing prewarm never
  marks a binary `unavailable`. Per-language opt-out via
  `lsp_prewarm_skip_extensions` (Vec<String>; default empty) for
  monorepos that mix languages whose LSPs are intentionally
  unavailable.

- **Batched `install_language_server` with auto-detect.** The
  existing single-install tool now accepts a batched `extensions`
  array, plus a special `"auto"` entry that expands to every
  language the workspace's tracked files use. Response carries a
  per-extension outcome (`installed`, `already_installed`,
  `unknown_ext`, `no_install_cmd`, `failed`) so an agent can
  decide whether to retry without parsing free-text errors.
  Idempotent: any binary already on PATH reports
  `already_installed` without spawning a duplicate install
  command. Backward compatible — passing `{language: "rust"}`
  works exactly as before. The `"auto"` entry now returns a
  typed `LainError::Config` instead of silently empty when the
  workspace isn't a git repository.

- **Tool profiles by audience.** `tools/list` advertises the tools in
  the selected packages (see **Capability packages** below). The
  `core` package provides the 16-tool comprehension + impact core
  (`understand_repository`, `find_symbol`, `get_context`, `search_code`,
  `explain_dispatch`, `assess_change`, `get_blast_radius`,
  `get_call_chain`, `find_related`, `find_anchors`, `list_entry_points`,
  `get_coupling_radar`, `find_dead_code`, `get_health`,
  `get_capabilities`, `get_agent_strategy`), plus the active mode's
  Q&A tools — at most 18 in any mode. The `session` package adds
  multiplayer plumbing (claims, heartbeat, occupancy); `ops` adds
  server controls and federation/workspace admin reads; both are
  opt-in via `LAIN_TOOL_PROFILE` and compose as a comma list.
  Advertising is not dispatch: hook scripts keep calling hidden tools,
  so hook-driven multiplayer is unaffected. The active profile is
  exposed through `get_capabilities.tool_profile`. The on-disk
  `docs/tool-schema.json` (84 tools) is the canonical full surface;
  schema-drift CI validates it against `tools/list` under `full`.

- **LSP prewarm visibility + operator knobs.** `GET /health` now
  includes `lsp_prewarm: { binary: { status, ms?, reason? } }` —
  one entry per LSP binary that ran warm-up, with status
  `warmed` / `timed_out` / `failed` / `skipped_no_sentinel` /
  `skipped_unavailable` (snake_case). `lain doctor --json` reports
  the active `tool_profile.{name, advertised_count}` and the
  resolved `lsp_prewarm.{timeout_secs, max_files, opt_out,
  env_opt_out}`. Federation and workspace modes are detected from
  disk (`repos.yaml` multi-repo / `workspaces.yaml` present), so
  the offline `doctor.json` snapshot matches what the live server
  reports on `tools/list`. Workspace-aware advertised_count is
  exact under all modes: the workspace handle is plumbed from
  `LainMcpServer` into `ToolContext` so `get_capabilities`
  reflects the live wire; doctor reads `workspaces.yaml` from disk
  to compute the same count offline.

- **README TL;DR + quickstart-tools callouts.** README's "See
  it run" lists cold-boot prewarm; "What can AI Agents ask LAIN?"
  gained sections 7 (prewarm) and 8 (curated profile); "TL;DR —
  Install in 30 Seconds" gained an `Operator knobs` table covering
  `LAIN_TOOL_PROFILE`, `LAIN_LSP_PREWARM`, and the three prewarm
  tunables with `lain doctor --json` as the diagnostic surface.
  `docs/quickstart-tools.md` was updated alongside.

- **Dynamic-dispatch mitigation (three tiers).** Tree-sitter + LSP
  cannot follow dynamic dispatch (message buses, DI containers,
  schema-driven routers, reflection). The static graph returned
  empty `Calls`/`Uses` lists for any caller routed through those
  patterns, and `get_blast_radius` reported "no dependents found"
  even when the application depended on the function. Three new
  layers close the gap:

  - **Tier 1 — protocol composition.** `get_agent_strategy` now
    teaches the agent to compose `get_blast_radius` with
    `get_coupling_radar`, `find_anchors`, `trace_dependency`, and
    `explain_dispatch` rather than trust a single tool. The
    pre-commit hook (`hooks/claude-code/pre-commit.sh`) now runs
    `LAIN_SMOKE_CMD` (with `LAIN_SMOKE_TIMEOUT_SECS`) when set,
    so the smoke gate is the catch-all for changes the static
    graph cannot reason about. New `docs/dynamic-boundaries.md`
    template for per-repo registration of message buses, DI
    containers, and routers.

  - **Tier 2 — heuristic edges.** New `EdgeType` variants
    `DynamicDispatch`, `BusTopic`, `RouteMatches`. New
    `EdgeProvenance { Static, Heuristic { detector, confidence },
    Runtime { trace_id, last_seen_unix } }` carried on every
    `GraphEdge`. New `dynamic_dispatch_sensor` walks the
    workspace and emits heuristic edges from matching files to
    deterministic `Hub:<detector>` synthetic nodes, with per-
    detector confidence constants (message_bus=0.7,
    container=0.6, schema_router=0.5, reflection=0.4).
    `get_blast_radius` gained `include_weak_edges` and honours
    `LAIN_HEURISTIC_MIN_CONFIDENCE` (default 0.5). Below-threshold
    edges stay out of the default view.

  - **Tier 3 — runtime synthesis.** New `explain_dispatch` tool
    (in the default `Semantic` profile) returns
    `{verdict, static_callers, heuristic_callers, runtime_callers,
    co_change_partners}` per symbol. The `verdict` field
    (`static_only`, `heuristic_only`, `runtime_only`,
    `runtime_confirmed`, `insufficient_evidence`) is the single
    string an agent should route on. The `runtime_trace`
    module (`src/server/runtime_trace/`) carries the
    `RuntimeTraceStore` API surface; the OTLP gRPC adapter
    itself is deferred to a follow-up PR.

- **Backfill CLI.** `lain hooks backfill-heuristics
  --workspace <path> [--graph <path>] [--dry-run]` re-runs the
  heuristic sensor against an existing `.lain/graph.bin` without
  a full re-index of static edges. Idempotent: deterministic UUID
  v5 identifiers mean re-runs add zero new edges. Use after
  upgrading lain that predates Tier 2.

- **Awareness doc coverage.** All twelve agent awareness files
  under `hooks/` (`claude`, `claude-code`, `cursor`, `codex`,
  `cline`, `copilot`, `gemini`, `kimi`, `agy`, `windsurf`,
  `opencode`, plus `kimi/skills/lain/SKILL.md`) gained a
  "Dynamic Dispatch Caveat" section that links back to
  `docs/dynamic-dispatch.md` in the lain repo.

- **Umbrella doc.** `docs/dynamic-dispatch.md` describes the
  three tiers end-to-end, documents the new env vars
  (`LAIN_HEURISTIC_MIN_CONFIDENCE`, `LAIN_TRACE_TTL_SECS`,
  `LAIN_TRACE_MAX_EDGES`), and lists what the mitigation does
  not solve. Linked from `docs/INDEX.md`.

- **Polished.** Removed dead `_force_use` helper from
  `explain_dispatch`; tightened `NodeType` import scope;
  `resolve_node` rejects empty handles explicitly so the new
  empty-name `File` nodes (source of heuristic edges) cannot
  be silently matched by `find_node_by_name("")`.

- **OTLP listener startup hook.** `cli/server.rs` now binds the
  runtime-trace OTLP HTTP listener at startup, gated by
  `LAIN_TRACE_RUNTIME=true` and a configurable
  `LAIN_TRACE_OTLP_PORT` (default 4318, the OTLP/HTTP convention).
  The listener runs on its own `TcpListener`, completely separate
  from the MCP transport, so trace ingestion never shares a port
  with the agent-facing API and never competes for MCP request
  budget. Bind failure is downgraded to a startup warning — the
  server still comes up with tracing disabled rather than failing
  the boot — so an OTLP port collision on a host running other
  observability tooling no longer wedges the MCP entry point.

- **`get_blast_radius` empty-graph contract pinned.** A fresh,
  never-indexed graph now produces a structured `NotFound` from
  `get_blast_radius` rather than a confident "no callers" report.
  The handler walks incoming edges, so a zero-node graph would
  otherwise take the BFS loop's early-exit and report a symbol as
  "isolated" — wrong, because the symbol is missing, not
  unconnected. `resolve_node` already detects the empty-graph
  branch and points the agent at `get_health` and federation
  fallback; the new test in `tools::handlers::impact` pins that
  contract so a future refactor that drops the branch fails loud
  instead of silently regressing.

- **`explain_dispatch` NotFound contract pinned.** A missing
  symbol now surfaces as `NotFound` from `explain_dispatch`
  rather than a confident `verdict: "insufficient_evidence"`
  report. `explain_dispatch` resolves the symbol up-front via
  `resolve_node`, so a future refactor that replaces the
  early-return with a fall-through to `build_with_store` would
  emit a confident "no callers" answer for a symbol that doesn't
  exist at all. The new test in
  `tools::handlers::explain_dispatch` pins the up-front-resolve
  contract so that regression fails at `cargo test` time.

- **Bug #2 sidecar prototype (decision: GO).** Throwaway
  prototype that hosts `git2::Repository` in a child process
  and answers libgit2 calls over a Unix domain socket
  (`src/bin/lain-git-sidecar.rs` + `src/bin/sidecar_bench.rs`).
  Wire protocol in `src/sidecar_proto.rs`. Benchmark at
  1000 iters on the lain repo itself: **average p95 IPC
  overhead = 10.3 µs** across the 5 `GitSensor` methods called
  from `build_core_memory`'s offthread closures. Verdict from the
  plan's decision tree: **GO** (< 500 µs avg p95). Findings
  benchmark write-up (retired from the current docs; preserved in Git history).
  Full architecture design (the production shape, schema
  versioning, child lifecycle, federation health surface) at
  the sidecar architecture record (retired from the current docs; preserved in
  Git history). Next cycle:
  implement `SidecarGitSensor` and the `AnyGitSensor` enum as
  drop-in replacements for `Arc<Mutex<GitSensor>>`, default
  mode stays `InProcess` until soak-tested.

- **Bug #2 sidecar protocol versioning & handshake (Milestone 1).**
  Added `PROTOCOL_VERSION: u32 = 1` constant and mandatory
  `Request::Handshake` / `Response::HandshakeAck` / `Response::HandshakeNack`
  frames to `src/sidecar_proto.rs`. `lain-git-sidecar` now requires
  the handshake as its initial message on connection and rejects
  mismatched protocol versions before processing operational git
  requests. Fixed `lain-git-sidecar` listener loop to cleanly exit
  on `Request::Shutdown` so parent process wait completes immediately.

- **Bug #2 sidecar daemon hardening (Milestone 2).**
  Hardened `lain-git-sidecar` with Linux `PR_SET_PDEATHSIG` (auto-exit
  on parent termination to prevent zombie child processes), async-signal-safe
  socket cleanup on `SIGINT` / `SIGTERM`, RAII `SocketCleaner` guard,
  and canonical path resolution via `dunce::canonicalize`.

- **Bug #2 sidecar client supervisor & lifecycle management (Milestone 3).**
  Added `SidecarGitSensor` and supervisor engine (`src/sidecar.rs`),
  implementing transparent child process spawning, per-call timeouts
  (2s), force-kill on hang, automatic crash recovery with a single retry,
  rolling respawn budget (max 3 retries in 30s) returning `LainError::Unavailable`
  on exhaustion, and diagnostic `SidecarHealth` reporting. End-to-end lifecycle
  suite (`tests/sidecar_lifecycle.rs`) validates normal operations, auto-recovery
  on `kill -9`, and budget exhaustion without server deadlock. Added `Request::IsIgnored`
  to complete the full 7-method `GitSensor` surface.

- **Federation drain contract pinned.** An edge whose source is
  in the local index but whose target is missing now reliably
  ends up in `take_pending_external_edges` instead of being
  counted as dropped. The companion to
  `insert_edges_batch_reports_dropped_count_for_orphan_edges`
  pins the positive arm — the federation's `project_repo`
  drains that queue after the intra-repo edge pass to emit the
  edge to the federated backend, so silently dropping it would
  break cross-repo projection with no operator-visible signal
  (the dropped counter would not move). Also asserts the queue
  starts empty (so a leaking earlier test cannot pollute this
  one) and that `take_pending_external_edges` drains
  (`take_*`, not `peek_*`) so a second call returns empty.

- **Bug #2 hang watchdog.** `LainServer` now spawns a tokio task
  that probes the parking_lot `GitSensor` mutex with `try_lock`
  every 5 s. If the mutex has been continuously held for longer
  than `LAIN_GIT_SENSOR_BUSY_THRESHOLD_SECS` (default 30 s, well
  below the 60 s `index_timeout()` budget), the watchdog emits a
  single `tracing::warn!` per hold with elapsed time and a
  pointer to `scripts/debug-hung-server.sh`. Companion to the
  `try_lock` mitigation in `build_core_memory` — the mitigation
  breaks the cascade; the watchdog surfaces the hang earlier so
  operators see it at ~30 s instead of waiting the full 5-minute
  budget. Threshold is env-tunable. The watchdog honors the
  server-owned cancellation token and clears its shared atomic
  on exit so a server restart doesn't carry a stale timestamp.
  Two regression tests pin both branches (`_warns_when_mutex_held_past_threshold`
  and `_stays_silent_when_threshold_not_crossed`), and the loop
  is extracted into a generic `run_git_sensor_watchdog` free
  function so it can be tested with `Mutex<()>` without
  constructing a real `GitSensor` on disk.

- **OpenSSF Scorecard `Signed-Releases` status documented.** The
  `docs/SCORECARD.md` plan now reflects that `release.yml`
  already runs `cosign sign-blob --yes --bundle ...` with
  keyless OIDC on every per-platform build (PR #84) and
  attaches the bundle to the GitHub Release alongside the SLSA
  provenance, in-toto attestation, SBOM, and SHA256 side-file.
  The remaining 2/10 score on `Signed-Releases` is a
  file-extension mismatch — Scorecard looks for
  `*.sig`/`*.asc`/`*.pem`/`*.gpg`, but cosign v3 writes
  `*.cosign.bundle.json`. The signature is real and
  verifiable; only the filename extension is wrong. Two paths
  forward are documented (extract the raw signature with
  `jq -r '.messageSignature.content' | base64 -d > tarball.sig`,
  or switch to cosign v2 with `--output-signature`); both
  touch `release.yml` and should land as their own PR with a
  dry-run review before the next release ships.

- **Bug #2 hang now visible in `get_health`.** The parking_lot
  `GitSensor` watchdog spawned by `IngestHandle::start_git_sensor_watchdog`
  publishes a wall-clock nanosecond timestamp on the free→held
  transition (CAS, so only the first observer wins) and clears
  it on the held→free transition. Until now that atomic was
  observable only via `tracing::warn!`, which a stdio MCP client
  can't surface. `ToolContext` now carries the live atomic
  (cloned via `LainMcpServer::with_server`), and `get_health`
  appends a `⚠ Bug #2: GitSensor mutex held for {N}s — ...`
  banner whenever it's non-zero. Alertmanager can match the
  literal `Bug #2` without parsing prose; dashboards can
  graph the elapsed-seconds field via a regex. New helper
  `ToolExecutor::git_busy_since_banner` is unit-tested for
  both the free-mutex (`None`) and held-mutex (banner with
  elapsed seconds) branches, plus the NTP-step / future-timestamp
  clamp.

- **OTLP listener now mints runtime edges.** `POST /v1/traces`
  on the runtime-trace listener previously returned
  `receivedSpans: N, storedSpans: 0` for every payload —
  parsed, validated, then dropped because the listener had no
  way to map spans to graph nodes. The new `SpanResolver` type
  alias and `no_resolver()` helper let callers plug in any
  span→node_id policy; `cli::server::run` wires
  `graph.find_node_by_name(span.name)` for the bound single-repo
  graph. When the listener runs with `no_resolver()` (tests,
  sidecar executors without a graph) `storedSpans` stays at 0
  honestly; when the caller supplies a real resolver, parent /
  child span pairs whose names both resolve mint a
  `RuntimeCall` edge that `explain_dispatch` then surfaces.
  Federation-aware resolution that walks every registered
  repo's graph and returns namespaced global ids is a
  follow-up — multi-repo federation calls land here today
  and resolve against the staging placeholder, which is the
  same answer they got before.

- **`explain_symbol` / `get_blast_radius` append `### Open
  annotations`.** The PR #66 carry-over from `FOLLOWUPS.md`
  is now end-to-end pinned. Both tools look up open annotations
  targeting the resolved symbol via
  `open_annotations_for_symbol` (federation-mode only, by
  design — the dedicated `add_annotation` / `list_annotations`
  MCP tools already route by repo). When at least one open
  annotation matches, the markdown body grows a
  `### Open annotations` section listing each entry's
  `[@author, date, kind=…] body_excerpt`. When none match, the
  section is omitted entirely (`format_open_annotations_section`
  returns an empty string for `&[]`). The end-to-end test in
  `tests/annotations_e2e.rs` walks the JSON-RPC dispatcher
  through all three branches (no-annotation / open-annotation /
  resolved-annotation) so the contract can't regress
  silently.

### Fixed — hardening batch

- **Relative workspace paths in `repos.yaml`.** Prevented silent 0-file indexing
  when workspace paths are relative.
- **HTTP listener startup ordering.** `TcpListener::bind` runs before spawning
  the background startup re-index task so the port binds immediately.
- **Federation cold-start loop.** Cycle-detection guard suppresses repeated
  `index_forced` self-trigger loops during cold-start.
- **Coordination lock race.** `with_shared_presence` fails closed on lock
  timeout instead of proceeding unlocked.

### Removed

- Cleaned up obsolete build artifacts and temporary files.

### Fixed — acceptance round

- `search_org` reported per-repo local UUIDs in its `global_id` field
  and deduplicated by (repo, name, path), collapsing same-named
  methods at different lines. It now reports five-segment federation
  ids and keys dedup on `line_start`.
- `get_cross_repo_blast_radius` ignored `repo_id` while its own
  ambiguity error advised passing it. The argument is honoured now
  (and advertised in the tool schema); the `_for_repo` variant remains
  dispatchable as an alias but is no longer advertised.
- The federation external-edge drain skipped cross-repo `Calls` edges
  whose target was already projected — the guard predates the
  `has_node` gate. Cross-repo callers now materialize on cold start.
- LSP references are requested at each symbol's identifier position
  (not `(0, 0)`) and resolved as caller → callee, so call edges point
  the right way when a language server is active.
- `get_cross_repo_blast_radius` accepts `depth` as a number (`3`
  meaning `1..3`) as well as the range string, and a wrong-typed
  `depth` names the type instead of reporting the argument missing.
- Tool descriptions open with "use this when…"; adjacent tools carry
  vs-disambiguation (`get_context` / `explain_dispatch` /
  `understand_repository`, `get_blast_radius` / `get_call_chain`).
- Arg-schema fixes: `get_call_chain`'s `from` / `to` arguments are now
  documented; `annotation` tool's `target` shape (`{ path, line_start,
  line_end }`) is advertised in `tools/list`; `depth` accepts a number
  as sugar for `1..N`; `repo_id` / `session_token` argument names and
  types are clarified.

### Known issues

- **Cross-repo similarity can under-report when language servers are
  active.** Some LSP scan paths leave `signature` unset on scanned
  symbols, and `find_cross_repo_matches` refuses to compare unsigned
  pairs (by design — it will not guess). Call-graph features are
  unaffected. `derive_signature` logs the cause when it cannot
  synthesize one.
- The Windows distribution lane (npm-shim `npx` install) was failing
  at last audit and its fix ships in this release; treat Windows
  binaries as unverified until the release battery's Windows jobs
  pass.
- Fuzz Nightly is red on harness compilation (pre-existing, out of
  scope for this release).

## [0.7.4] — 2026-09-16

### Added

- **Cosign keyless signing.** Platform release tarballs include
  `<tarball>.cosign.bundle.json` signed via GitHub Actions OIDC identity.
- **Dev SPA override.** `LAIN_DEV_SPA_DIR` allows serving Command Center assets
  from disk without rebuilding.
- **Recorder CLI flag.** Added `--ready-timeout-ms` flag to the SPA demo recorder.

### Removed

- **Deleted unverified releases.** Removed `v0.7.0`–`v0.7.3` GitHub release
  assets that predated provenance, SBOM, and checksum signing (tags preserved).

### Fixed

- **Cross-platform path normalization.** MCP tool responses and `AuditEvent.path`
  consistently serialize paths with forward slashes across all platforms.
- **Release packaging alignment.** Updated `Formula/lain.rb` asset URLs and
  sha256 sums to match published release assets, and marked `v0.7.4-rc1` as
  prerelease in GitHub Releases.
- **Bounded MCP request body.** Capped `/mcp` POST body at 4 MiB, returning HTTP
  413 for oversized payloads.
- **Workspace discovery in tests.** Avoids parent-process walk-up hijacking when
  tests run inside `cargo test` / `cargo run`.
- **Test robustness and leak fixes.** Fixed temporary file leaks in e2e scripts,
  made `canonical_claim_path` public for fuzz tests, and prevented fork-PR 403s
  in CI.
- **Cold-boot race.** Resolved "Node not found for handle" startup race via
  `RepoIndex::indexed_signal` and bounded wait.
- **Hot-reload starvation mitigation.** Added cooperative yield in hot-reload
  stress tests on macOS.

## [0.6.2] — 2026-08-28

### Fixed

- **Docs sweep — close 13 drift rows from the audit.** `docs/quickstart-tools.md`
  drops the non-existent `export_graph_json` heading (was 270) and adds
  a *Tools documented elsewhere* section linking to the 28 tools that
  live in `FEDERATION.md` / `multiplayer.md` / `hot-reload.md` /
  `command-center.md`; the canonical surface is 83 tools, so this page
  now covers 39 of them, not all of them. `docs/TECHNICAL.md` swaps a
  `curl … export_graph_json` example for `describe_schema`, and notes
  that `lain schema dump` is the wire-format authority. `docs/ARCHITECTURE.md`
  swaps the "1500 lines" guesstimate for "~1230 lines" (`app.js` is
  1234). `docs/multiplayer.md` corrects the multiplayer tool count from
  "8 new MCP tools" to 14 (8 inline + the 5 listed in their sections)
  and disambiguates the `world_state` envelope field from the
  `get_world_state` MCP tool. `docs/USER_MANUAL.md` and `docs/quickstart-tools.md`
  clarify that `semantic_search` is *filtered from `tools/list`* when no
  NLP model is loaded (66 of 67 advertised), not advertised with an
  "unavailable" answer. `README.md` flips the mermaid agent label from
  Cursor to Agy/Codex (Cursor has no full hook script in `hooks/`) and
  rewords the `lain ask` row. `docs/hot-reload.md` polls every 2 s (was
  every second). `docs/wish-list.md` (since removed; see Git history) refreshes the `61 / 63 / 64` tool
  counts to match the canonical 67. `index.html`/`theme.css`/etc. were
  not touched; no code changes shipped.

- **D-H3 tool-arg consistency.** The `get_repo_info` MCP tool's required
  argument is renamed from `id` to `repo_id`. The old name was confusing
  alongside sibling tools that use `agent_id` / `session_token`, and
  already aligned with `get_cross_repo_blast_radius_for_repo`. Callers
  must update their request bodies; the `docs/FEDERATION.md` reference
  page and `scripts/demo.sh` are updated alongside, and a
  `tool_args_for_caller_identity_are_named_consistently` regression test
  pins the surface so the next drift fails loudly.

- **D-L3 demo.sh binary freshness.** `scripts/demo.sh` now prints the
  binary's version *and* mtime on startup, and warns and exits 2 when
  any source file (`Cargo.toml`, `Cargo.lock`, `src/**/*.rs`) is newer
  than the binary. Previously `--quick` and `--no-build` skipped the
  build but still ran `target/release/lain`, so a demo could silently
  measure a stale binary and report it as current. New flags:
  `--force-build` (rebuild even under `--quick` / `--no-build`) and
  `--allow-stale` (skip the check). The comparison lives in a sourced
  helper, `scripts/demo-freshness.sh`, covered by
  `tests/demo_sh_freshness.sh`.

## [0.6.1] — 2026-08-28

### Added

- **Federation per-repository readiness.** Exposed per-repository readiness
  and staleness metrics via `PerRepoReadiness` and `get_capabilities`.
- **Agent annotations & handoff layer.** Added SQLite-backed MCP tools
  `add_annotation`, `list_annotations`, `resolve_annotation`,
  `leave_handoff_note`, and `get_pending_handoffs`.

### Changed

- **Enriched health badge comment.** PR comment includes capability readiness,
  open annotations, and previous-run deltas.

### Fixed

- **Kimi parent-process discovery.** `lain mcp` resolves workspace by reading
  `/proc/$PPID/cwd` on Linux.
- **Strict workspace resolution.** `resolve_workspaces_strict` provides clear
  remediation errors when no workspace is found, and auto-delegates
  multi-workspace setups to federation mode.
- **Plugin wrapper flag order.** Corrected `--workspace` argument placement in
  `kimi_plugin_wrapper.sh`.

## [0.6.0] — 2026-08-20

Initial public release. Federation `lain server` + single-repo `lain mcp` +
Command Center SPA.
