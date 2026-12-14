# User Manual

The README covers installation and a first query. This manual holds the CLI
reference, tuning options, and day-to-day operating notes.

## Concepts

| Term | Meaning |
|------|---------|
| **Project** | A directory with `repos.yaml` (and optionally `workspaces.yaml`) |
| **Workspace** | Named subset of repos from `repos.yaml`. Active one is read once at server start via `--workspace auto` (from `~/.config/lain/active_workspace`) |
| **Federation** | `lain server`'s view of N repos. Not a separate mode |
| **Single-repo** | `lain mcp` — walks up for `.git`, no `repos.yaml` needed |
| **Graph** | petgraph at `.lain/graph.bin`. UUID v5 ids so they round-trip across tools |

## CLI reference

| Command | Purpose |
|---|---|
| `lain mcp` | Start an MCP server on stdio. Zero-args: walks up from the current directory to find `.git`. Repeat `--workspace <PATH>` (or set `LAIN_WORKSPACE=a,b`) to serve several checkouts in one process; no `repos.yaml` is required. |
| `lain setup` | Configure an MCP client and verify the connection. `--dry-run` and `--print-config` don't write files. |
| `lain oneshot` | Call one tool, print the answer, and exit. The first call starts a background `lain mcp` for the repository (it exits on its own after 15 idle minutes, `LAIN_SHARED_IDLE_SECS`); later calls reuse its warm graph. `LAIN_ONESHOT_NO_SHARE=1` forces a private server. Example: `lain oneshot get_blast_radius validate_token`. |
| `lain server` | Start the federation server and, with HTTP transport, the Command Center. |
| `lain repos` | Add, list, or remove entries in `repos.yaml`. |
| `lain workspaces` | Create and switch named groups of repositories. |
| `lain query` | Run a `query_graph` operation array against a saved graph. |
| `lain impact` | Print machine-checkable impact claims for a symbol: `AFFECTED: <repo>:<file>:<symbol>  EVIDENCE: <verified\|needs-investigation\|missing>`. `--format json` for the structured claims. Reads the saved graph like `lain query`. |
| `lain init` | Create a minimal `repos.yaml` for the current Git repository. |
| `lain ask` | PreToolUse hook handler used by `hooks/claude/lain-hook.sh`: takes the hook JSON and prints a decision. To search code from a shell, use `lain oneshot search_code "<text>"`. |
| `lain hooks` | Claim or release files and check branch overlap from agent hooks. |
| `lain doctor` | Check the binary, graph freshness, install paths, and MCP connection. Exit codes are 0 ready, 1 degraded, and 2 unusable. |
| `lain capabilities` | Print readiness of symbols, the call graph, git history and semantic search. Add `--json` for scripts. |
| `lain status` | Print repository, index, and MCP readiness. Add `--json` for scripts. |
| `lain schema` | Write the MCP tool schema used by schema-drift CI. |
| `lain models` | List declared embedding models, install a model with `lain models install [name]`, or print the default model directory with `lain models path`. The installers run `lain models install` for the default model; pinned SHA-256 verification and ONNX loading are deferred to first use so startup is not blocked by them. The server never downloads models itself. |
| `lain reindex` | Rebuild the federated graph from source after a schema bump. Backs up `federated_graph.bin` first. Add `--workspace <name>` to scope the rebuild. |
| `lain prewarm` | Index everything once, publish the startup checkpoint, and exit: run it at image-build or deploy time so `lain server` restores the saved graph instead of re-indexing. Takes the same `--config`, `--param` and `--workspace` as `server`; exits non-zero and names the reason when no checkpoint could be published. |

Run `lain <command> --help` for flags. The generated MCP tool schema lives at
[`tool-schema.json`](tool-schema.json); the human-readable tool guide is
[`quickstart-tools.md`](quickstart-tools.md).

## Tool surface

Lain advertises a small tool surface and keeps the rest registered
but hidden — advertising is not dispatch, so hook scripts can call
hidden tools (claims, heartbeat) whether or not the model sees them.
The shared daemon adds `add_workspaces` (`paths: [string]`) on its
Unix socket only — the tool a late `lain mcp` client uses to hand a
running daemon more workspaces; it is deliberately unadvertised and
daemon-side.
Everything is organized into **capability packages** — small skills,
each with a pitch, a level, and a "when to reach for it" per tool.
`list_packages` renders the whole menu at runtime; `load_package`
opts one into the session's `tools/list` (then refetch it).
`LAIN_TOOL_PROFILE` opts packages in per process and composes as a
comma list. Every count below is pinned by tests against the same
registry the server filters with.

| Package | Tools | Skill |
|---|---|---|
| `core` | 20 | Orient, understand, assess impact (always on) |
| `arch` | 10 | Map the system: layered views, traces, module comparison |
| `raw` | 8 | Low-level reads: graph queries, snippets, call sites |
| `verify` | 9 | Build, test, lint, coverage, git state |
| `session` | 7 | Multiplayer claiming: register, claim, heartbeat |
| `social` | 5 | Agent roster, overlap detection, audit trail |
| `notes` | 8 | Annotations, handoff notes, intents |
| `ops` | 9 | Server health, reload, LSP install, re-enrichment |
| `federation` | 5 | Org-wide queries (shown automatically in federation mode) |
| `workspace` | 4 | Workspace groups (shown automatically when configured) |
| `contracts` | 17 | Service view across the federation (`list_services`, `get_service`); snapshot pinning (`prepare_snapshot`, `get_snapshot`); contract view (`list_contracts`, `get_qnx_ipc_map`, `get_contract`, `list_unresolved`, `check_binding`, `apply_contract_context`); service references (`list_service_refs`); analysis (`diff_contracts`, `trace_impact`, `trace_flow`, `get_coverage`); evidence (`resolve_evidence`, `read_source`) |
| `full` | 101 | Every registered tool |

### Role recipes

The reliable way to shape an agent's surface is at config time —
`LAIN_TOOL_PROFILE` in the agent's MCP server entry (values compose):

| Agent role | Profile | Why |
|---|---|---|
| Coding agent | *(default)* | 18-tool core: orient, understand, assess impact |
| Reviewer / architect | `arch,verify` | layered maps, module comparison, build/test evidence |
| Coordinator (multi-agent) | `session,social,notes` | claims, roster, handoffs |
| Operator / setup | `ops` | reload, status, LSP install, re-enrichment |

Agent-loadable skill files for these workflows ship in
[`skills/`](../skills/README.md) — one SKILL.md per package group,
installable into any agent's skills directory.

## Server lifecycle

```mermaid
sequenceDiagram
    participant Op as Operator
    participant CLI as lain server
    participant FS as Filesystem
    participant LSP as Language servers
    participant Agent as MCP client

    Op->>CLI: launch
    CLI->>FS: read repos.yaml + workspaces.yaml
    CLI->>LSP: spawn rust-analyzer / pylsp / …
    CLI->>FS: write .lain/graph.bin
    CLI-->>Agent: tools/list
    loop
        Agent->>CLI: tools/call …
        CLI-->>Agent: result
    end
```

Facts worth knowing:

- **stdio is spawn-once per session.** `cargo build` does not restart
  the agent's `lain`. Use `get_health.Build:` to see what binary your
  calls are reaching.
- **HTTP is long-running.** `lain server` does not daemonize; use
  your usual supervisor.
- **Config is hot-reloaded.** `notify` watcher + Unix socket +
  `request_reload` tool. See [hot-reload.md](hot-reload.md).
- **Presence survives restarts.** Persisted to
  `~/.local/lain/state/<stem>-<hash>.json`.

## Hot reload

Three signal sources fan into one `ReloadBus` (capacity 16):

```mermaid
flowchart LR
    N[notify watcher] -->|yaml change| B[ReloadBus]
    U[Unix socket<br/>~/.local/lain/run/&lt;stem&gt;.sock] -->|"reload\n"| B
    M[MCP request_reload] --> B
    B --> R[rebuild task]
    R --> F[diff vs live<br/>add/remove/proj]
```

The CLI writes YAML atomically (temp + rename), then signals the
server. `get_reload_status` reports the state (`idle` /
`rebuilding` / `failed`); Command Center status bar polls every 2 s.

**Not hot-reloaded:** active workspace switch, `--embedding-model`,
`--transport`, `--port`.

## Tuning

`.lain/tuning.toml`. Defaults shown; only set the keys you need.

```toml
semantic_similarity_threshold = 0.3
query_prefix = ""                       # BGE: "Represent this sentence for searching relevant passages: "
lexical_weight = 0.0
anchor_weight = 0.3
cross_encoder_top_k = 20

[ingestion]
lsp_pool_size = 4
files_per_batch = 50
max_files_per_scan = 5000

[presence]
interactive_session_ttl_secs = 600      # agent doing ordinary work
background_session_ttl_secs  = 60       # cron / CI agents
inferred_claim_ttl_secs      = 120      # how long a *guessed* claim lives
state_lock_acquire_timeout_ms = 2000    # then proceed without lock
state_lock_retry_interval_ms  = 20      # tail latency under contention
```

Cold language servers get one `documentSymbol` request before the main scan.
These settings control that warm-up:

```toml
[ingestion]
lsp_prewarm_timeout_secs = 30
lsp_prewarm_max_files = 50
lsp_prewarm_opt_out = false
lsp_prewarm_skip_extensions = ["js", "css"]
```

Set `LAIN_LSP_PREWARM=false` to skip the warm-up without editing the file.
`lain doctor --json` prints the repository's readiness report; `get_health`
lists each language and whether its language server is installed.

### Language servers

Three environment variables decide how much language intelligence the
indexer buys:

| Variable | Default | Effect |
|---|---|---|
| `LAIN_DISABLE_LSP` | unset | `1` turns every language server off. The scanner falls back to tree-sitter and no `rust-analyzer` / `gopls` process is ever spawned. Unset, empty and `0` leave LSP on. |
| `LAIN_LSP_LEAN` | unset | `1` keeps LSP but starts `rust-analyzer` in a memory-saving profile. Case-insensitive: `1`, `true`, `yes`, `on`. |
| `LAIN_LSP_PREWARM` | unset | `false` skips the cold-boot warm-up. |

`LAIN_DISABLE_LSP` and `LAIN_LSP_LEAN` are the two ends of one dial: the
first buys memory by giving up *all* language intelligence, the second by
giving up *some* of it.

**The lean profile trades symbol fidelity for memory.** It starts
`rust-analyzer` with proc-macro expansion, build scripts and the
workspace member's own `default` feature switched off. rust-analyzer then
resolves *less* than your build does:

- `#[derive(...)]` generates no impl, so a derive-generated `impl Display`
  is invisible to `textDocument/references` — "who implements `Display`?"
  misses every derived type.
- `env!("OUT_DIR")` and `include!` stay unresolved, because build scripts
  never run.
- Code behind your crate's `default` feature is not in the graph.

The default profile keeps full fidelity: rust-analyzer expands proc macros
and resolves the workspace exactly as you build it. The only options the
default profile changes are the ones Lain never reads — rust-analyzer's own
diagnostics and the `cargo check` it runs on save, which cost a rustc
process per workspace and changed no symbol.

`python3 scripts/lsp-memory-probe.py` measures the trade on your own
repository: it starts a real rust-analyzer under each profile and compares
peak RSS. On the Lain checkout itself the lean profile saves roughly
500–600 MiB of peak RSS (~17–21%).

`LAIN_DISABLE_LSP` silences the servers Lain *spawns*. A server bridged in
from another process (`LspMultiplexer::with_server_url`) keeps answering.

`state_lock_retry_interval_ms` sets the contention tail latency:
with eight agents on one file, p99 on `claim_files` is roughly ten
retries' worth.

## Reading the answers

Tools that are easy to over-trust — what they actually mean:

| Tool | Reports | Does **not** mean |
|------|---------|-------------------|
| `find_dead_code` | No `Calls` edges **and** no textual reference anywhere | "Safe to delete." Excludes tests, unindexed files, any symbol whose name appears elsewhere in the tree. Macro-built identifiers are invisible. |
| `get_blast_radius` | Transitive `Calls`/`Uses` dependents (direct + indirect) | "Everything in these files." Doesn't follow `Contains`. Reach through a central dispatcher is genuinely large — act on the **direct** list. |
| `get_call_sites` | Exact call lines, grouped by calling function | "All callers." Macro arguments may not be indexed. Aliases and trait objects aren't located. |
| `find_anchors` | Orchestration hubs (called by many, calling many, with a body) | "Most important." Leaf nodes score 0 by design. Deduped by name — read the path. |
| `explain_symbol` / `get_call_sites` / `get_blast_radius` by **name** | One node that has that name, with a `⚠` line naming others if not unique | "The only node with that name." Pass a node **id** to pick a different one. |
| `get_coupling_radar` | Files that change together in git history | A static dependency. Temporal correlation, not lexical. |
| `semantic_search` | Nearest neighbours by embedding | Exact matches. Use `query_graph` for those. **Conditional on model state**: with no model on disk it is filtered from `tools/list` entirely (no advertised tool, not an "unavailable" answer); with the installer's default model it is advertised immediately and reports `warming_up` through `get_capabilities` until the model finishes loading. |
| `get_cross_repo_blast_radius` | Callers across the federation (**incoming** `Calls`) | What the symbol depends on — that's `trace_dependency`. `depth` is a string range (`"1..3"`). |
| `get_qnx_ipc_map` | QNX namespace providers, clients, message payloads, image entries and unresolved call sites | Runtime IPC activity or resolution of dynamic paths. |

Several of these tools also report an `answer_scope` reason
(`ambiguous_target`, `dynamic_target`, `stale_or_unindexed`,
`truncated`) when the answer cannot be complete; `null` means the
answer covers everything the index knows. The vocabulary and the
per-tool shapes are in [`quickstart-tools.md`](quickstart-tools.md).

When the graph is behind HEAD, `get_health` says so and "not
found" answers point at it. Treat `Degraded ⚠` silence as "not in
this graph", not "does not exist".

A "not found" against a graph with **0 nodes** says so explicitly —
usually the workspace hasn't finished indexing; check `get_health`.

In federation mode, per-repo tools bind to the repo the call
resolves to: pass `repo_id`, or a `symbol` that resolves to exactly
one repo. With a single repo nothing to choose. Relative paths
resolve against that repo's checkout.

## Multi-agent coordination

**N agents share one resident daemon automatically.** `lain mcp` is
zero-config multi-agent: the first client starts a shared daemon keyed
by its resolved workspace set, later clients attach to it, and a late
agent that needs other workspaces hands them to the running daemon
(`add_workspaces`), which indexes them in hot — after which subset
clients attach automatically. One index, one memory, one process group
per machine; the daemon exits after an idle window.

**Isolating an instance.** The shared daemon is the default — it is a
service that runs while somebody is connected and exits when idle. To
make one instance private instead, set `share: false` in its
`repos.yaml`, pass `lain mcp --no-share`, or set
`LAIN_MCP_NO_SHARE=1`. All three mark the same property: discovery
skips the instance (it reports `shared: false` and is never attached
to), `add_workspaces` is refused with a typed `not_shared` error, and
a no-share client serves privately (the historical one-server-per-client
path) even when a covering shared daemon exists. The `share` property is
pinned at startup (edit + restart to change it). Note: spawned daemons
inherit their environment, so an ambient `LAIN_MCP_NO_SHARE=1` also
marks warm daemons started in that shell (e.g. `lain oneshot`'s)
no-share — unset it there to keep those shared.

**Stale daemons are refused.** A client bridges only when `version`,
`build_commit`, and `index_build_id` match its own. A mismatch or
missing identity produces an error naming the socket and both
identities. Restart the daemon, or explicitly select a private instance
with `--no-share` / `LAIN_MCP_NO_SHARE=1`; Lain never silently attaches
to stale code or starts a competing indexer in response. `lain oneshot`
applies the same rule to the shared daemon it would reuse: an
incompatible daemon fails the call instead of answering with stale
code, and `LAIN_ONESHOT_NO_SHARE=1` is its explicit private fallback.

Four-call dance per agent (sequence diagram in [multiplayer.md](multiplayer.md#agent-quickstart)):

```
1. register_agent(name, kind)        → {agent_id, session_token, expires_at_unix}
2. (optional) lain_intent(goal, scopes, status) → {intent_id, coordination: {level, reason, related[]}}
3. claim_files(path, symbols?, intent?) → {granted, conflicts, advisories}
4. edit
5. release_files(path)
6. (optional) unregister_agent() — releases every claim, drops the
   intent and activity entries. The expiry loop handles the
   "agent crashed" case; use this when the agent knows it's done.
```

Any authenticated call refreshes the session — no heartbeat loop
needed. The state file is the cross-process coordination point;
two `lain mcp` processes spawned by two agent consoles see each
other through it.

**Attribution (defensive layer).** If an agent forgets `claim_files`,
lain still infers via inotify + `/proc/<pid>/fd` lookup + single-
agent fallback. Inferred claims carry a short TTL and `inferred:
true`; wrong inferences expire on their own.

Backend selection:

| OS | Backend | Notes |
|----|---------|-------|
| Linux | `ProcFsBackend` | `/proc/<pid>/fd` |
| macOS | `LsofBackend` | `lsof -F p` |
| Windows | `NoopBackend` | Falls back to git polling + single-agent heuristic |

Disable with `--no-process-attribution`.

**Commit-time overlap.** `lain detect_overlap --base HEAD~1 --head HEAD`
finds symbol-level conflicts between two git refs. Pair with
`hooks/claude-code/pre-commit.sh` to refuse conflicting commits.

## Troubleshooting

`lain doctor` is the entry point. It checks binary version + git
SHA, hook script presence, config/hooks dirs (reaping session files
older than 30 days), presence registry, and — when `LAIN_URL` is
set — server reachability **and the live MCP surface** (calling
`tools/list` and failing if it errors or advertises zero tools).
Exit 0 clean, 1 on hard failure.

| Symptom | Fix |
|---------|-----|
| `run_build` / `run_tests` "not found" | Server inherits its launcher env. Add `program_dirs` / `program_resolver` to that toolchain's profile — see [`toolchains/README.md`](../toolchains/README.md) |
| Repo stuck in `indexing` / `degraded` / `unavailable` / `missing` | Read server logs. `degraded` is usually LSP binary not on `PATH`. `unavailable` is `fetch()` failed. `missing` is data dir gone |
| `truncated: true` on blast radius | Hit the 1000-node cap. Narrow `depth`, pick a different seed, or use `search_org` first |
| Hand-edit not picked up | `notify` is non-recursive; saves must stay in the same directory. Force with `request_reload` MCP tool |
| Federation server won't start | `lain doctor`. Common: bad YAML, unknown `source.type`, missing `id`/`source` |

## On-disk layout

```text
~/projects/<project>/
├── repos.yaml
├── workspaces.yaml          # optional
└── .lain/
    ├── graph.bin            # per-repo persistent graph
    └── federation/<repo>/   # per-repo data (clones, per-repo graphs)

~/.local/lain/
├── bin/lain
├── run/<stem>.sock          # hot-reload socket
├── state/<stem>-<hash>.json # presence state (hash of config path)
└── models/                  # ONNX model + tokenizer

~/.config/lain/
├── active_workspace
└── recent_projects.json     # Command Center sidebar
```

## Where next

| Want | Read |
|------|------|
| Design rationale | [ARCHITECTURE.md](ARCHITECTURE.md) |
| Source internals | [TECHNICAL.md](TECHNICAL.md) |
| Federation operating | [FEDERATION.md](FEDERATION.md) |
| All MCP tools | [quickstart-tools.md](quickstart-tools.md) |
| `repos.yaml` schema | [REPOS_YAML.md](REPOS_YAML.md) |
| Command Center | [command-center.md](command-center.md) |

## Intent + activity feed

The intent layer is the second-tier surface above `claim_files`.
Agents declare goals and scopes once; hooks auto-record tool
calls; the evaluator returns GREEN / YELLOW / RED before edits.

### Quick start

```bash
# 1. Install the agent's MCP config + system-prompt snippet.
#    Writes .lain/PROMPT.md with the three-sentence protocol;
#    copy it into your agent's startup-context file (CLAUDE.md,
#    .cursorrules, AGENTS.md, …).
lain setup --agent claude

# 2. (Optional) Preview the install without changing anything.
lain setup --agent claude --print-config

# 3. In the agent's session, declare an intent once:
#    > "Before I edit, run `lain_intent` with goal='...', scopes=[...]"
#    The hook layer does the rest automatically.

# 4. The agent's per-agent activity feed is observable to peers:
curl -X POST http://localhost:9999/mcp \
    -H 'Content-Type: application/json' \
    --data '{"jsonrpc":"2.0","id":1,"method":"tools/call",
             "params":{"name":"list_active_intents","arguments":{}}}'
```

### The three-sentence protocol

The setup command writes this to `.lain/PROMPT.md`:

> You are operating in a Lain-managed workspace. Lain coordinates
> across agents via declared intent and automatic observation.
>
> Before a substantial code change, declare your goal and the
> scopes you intend to modify via `lain_intent`. Update the intent
> when your scope materially changes. Do not report individual
> reads or commands; Lain observes those through hooks.

### Hooks

The hook layer (Claude Code PreToolUse, AGY pre-tool, Kimi pre-tool,
Codex pre-tool, Cursor / Continue equivalents) POSTs observations to
`/hook`. The wire shape and per-agent-kind mapping are documented in
`docs/hooks.md`.

For a synchronous answer before Edit fires (a YES/NO/YELLOW call),
agents POST to `/hook/evaluate` with the target path or symbol; the
server returns the GREEN / YELLOW / RED level + reason + related
peer activity.
