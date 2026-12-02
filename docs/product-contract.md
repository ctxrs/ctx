# Product Contract

ctx is a local search CLI for existing agent history.

## Promise

Given local provider histories that ctx supports, the CLI treats those native
records as the acquisition authority for import and refresh, publishes an
immutable local Core/Tantivy search generation, and returns deterministic
retrieval results with citations and stable provider/source identities. Core
does not generate an LLM interpretation or require a hosted research agent. It
uploads transcript content only through an explicitly selected external
semantic executor or an explicitly authorized hosted-history sharing policy.
These are separate choices; ordinary local indexing and lexical search require
neither.

## In Scope

- `ctx archive` exports, verifies and restores retained normalized history into
  an archive-owned local root, independently of native provider files.
  `ctx archive prune` previews or reclaims verified superseded snapshots only
  in an archive-owned root. Native roots are refused. Its JSON receipt lists
  the verified eligible and reclaimed snapshot IDs with their byte totals.
- `ctx server` runs an opt-in beta single-node history server with collection
  read/publish/manage grants, durable upload receipts and exact citations.
- `ctx remote` saves named connections and explicit sharing policies. An enabled
  local daemon publishes eligible revisions; `--server NAME` selects remote
  lexical search and retrieval for CLI/MCP without a local index. See
  [hosted history](hosted-history.md) for its boundaries and recovery contract.

- `ctx setup` initializes local storage, publishes discovered supported local
  transcript formats, and in automatic indexing mode can start persistent
  background indexing. Manual indexing runs no persistent or background daemon.
  `ctx setup --no-daemon` is the one-run daemon-autostart opt-out. Output format
  does not change setup autostart behavior.
- `ctx sources` reports known local provider history paths, including whether a
  native source is currently importable.
- `ctx sources add [--replace]` and `ctx sources remove` safely edit named
  provider history roots in local configuration. Replacement retains provider
  and stable name while atomically changing path and complete group state.
- `ctx import` publishes supported local transcript formats and selected local
  history-source plugins as complete normalized Core records. In automatic
  mode it may start the persistent daemon. In manual mode an explicit import
  may start the same daemon/Core refresh engine as a finite worker, waits for
  authoritative Core publication, and then lets that worker exit.
  Explicit custom JSONL and history-source imports use its required
  daemon-owned source-refresh endpoint. `ctx import --no-daemon` never starts
  it and therefore requires an already-running endpoint for those explicit
  provider-source routes.
- `ctx search` can request a bounded refresh of discovered native provider
  sources before returning ranked local hits from the active Core generation,
  with event IDs when a hit maps to an imported event. History-source plugins
  enter Core only through explicit single-source import in 1.0.
  In automatic mode, default background refresh may autostart persistent daemon
  maintenance. In manual mode, default and explicit background refresh read
  only the last published generation and never start or wake a worker.
  Explicit `--refresh wait` may start a finite Core worker; `--refresh off`
  never starts or wakes one. Semantic and hybrid search read existing local
  sidecar coverage only; search does not run vector backfill or download
  embedding models. Hybrid uses semantic evidence only after sidecar coverage
  is complete and dirty work is drained; explicit semantic search may query
  partial coverage for diagnostics.
- `ctx show session` and `ctx show event` resolve ctx-owned identities and read complete
  policy-selected normalized records from the active Core/Tantivy generation.
- `ctx list events` provides
  typed indexed selection, deterministic bounded pages, and streaming JSONL;
  it is not a general expression language or another persistent database.
  These commands do not reopen provider history at query time.
  `ctx show session --out` writes transcript artifacts. Search/show expose the
  provider-owned session ID when known; for Codex, it is the resume UUID.
- `ctx blame` is included in every build. It connects committed file lines,
  commits, and pull requests to locally recorded agent evidence. Its unencrypted
  derived index lives under `search/attribution`; complete history remains in
  Core. Automatic indexing maintains attribution; in manual mode,
  `ctx setup --wait` and `ctx import --all` complete it in the calling command.
- `ctx doctor` reports local storage health.
- `ctx docs` exposes embedded public documentation and generated man pages.
- `ctx upgrade` checks and applies signed CLI releases for official
  installer-managed binaries.
- `ctx index` is the focused indexing surface. With no subcommand it shows a
  one-shot status view; `ctx index mode` reads or changes `auto|manual|scheduled` mode;
  `ctx index watch` follows progress; and `ctx index wait` blocks for selected
  readiness. The canonical config is `[indexing] mode = "auto"|"manual"|"scheduled"`,
  with auto as the default. Auto permits persistent background maintenance; manual
  disables it while retaining finite explicit refresh workers; scheduled keeps
  the persistent daemon without filesystem watching and refreshes incrementally
  every `indexing.interval_minutes`. The mode-change
  commands persist the choice and immediately reconcile daemon supervision.
- `ctx status` and `ctx doctor` report ctx-owned daemon and supervisor health.
- `ctx daemon run` is an advanced foreground, blocking maintenance command. It
  does not change the configured indexing mode. The daemon performs bounded
  native provider-history refresh and semantic indexing/freshness work.
- `ctx semantic enable|status|disable` owns the semantic-search lifecycle.
  Enablement is the explicit opt-in and may select `--executor builtin|URL` for
  both indexing and query embeddings; without that option, enablement preserves
  the current selection. `--executor builtin` restores local E5, which is also
  the default when no selection exists. An explicit URL discovers and persists
  one accepted opaque vector space for the data root. Identity drift fails
  closed; explicitly accepting a changed identity rebuilds only derived
  semantic data. Status is
  credential-free, read-only, and network-free; disablement retains downloaded
  assets. Lexical search remains available while embeddings build, and hybrid
  search may preserve it with explicit diagnostics when semantic execution
  fails. Built-in semantic document indexing is throttled by default. The
  built-in-only `[semantic] builtin_throttling = false` config opt-out removes
  deliberate inter-batch pacing and uses the safely supported built-in thread
  and batch maxima without changing enablement, executor selection, the pinned
  E5 model, work admission, integrity validation, cancellation, atomic
  publication, or hard limits. Combining the key with an explicitly configured
  HTTP executor is invalid. Status reports both configured and effective
  throttling.
- `ctx stats` reports bounded local usage/value aggregates from the separate
  owner-private `usage.sqlite` sidecar. This default-on product state is
  independent of remote event reporting, has no network path or identity, keeps
  only daily UTC content-free aggregates for approximately 400 days, and fails
  open at foreground recording boundaries. Completed Blame is
  represented by calls, technical outcomes, durations, and exact MCP response
  bytes; transcript content and repository targets do not enter the store. The
  stats report is read-only, uncounted, and separates measured facts from
  versioned estimates. Detail is an option on `ctx stats`; enable, disable, and
  logical reset remain under `ctx status --usage`.
- Output format does not grant or remove refresh authority. Implicit/background
  operations remain inert in manual mode; explicit import and search
  `--refresh wait` may use a finite worker in either human or JSON output.

## Out Of Scope

- hidden LLM calls, a ctx-hosted embedding service, or cloud authentication
  and credential provisioning for external executors; model selection and
  execution belong to the explicitly configured executor;
- commercial seats, SSO, SCIM, or organization-wide identity federation;
- annual plans, device caps, and device-management UI;
- multi-node history serving or remote repository analysis;
- ask/brief agents, cloud research agents, or universal deterministic detector
  accuracy;
- a ctx history browser UI;
- source repository modification;
- shell startup-file modification;
- API-key requirements for core setup/import/search;
- provider-owned history daemons, hooks, or background collection outside
  documented ctx-owned daemon maintenance;
- self-upgrade for unmanaged source builds, package-manager installs, or copied
  binaries;
- provider-native import claims that are not listed in the support matrix.

## Determinism

For the same verified generation, query, filters, and result limit, search
should return the same ranked material in the same order. Timestamps such as
`generated_at` can differ between runs.

## Citation Contract

Results should preserve enough metadata for an agent to verify important
details:

- provider when known;
- ctx-owned session and event IDs;
- provider-owned session ID when known;
- event sequence when known.

Provider-owned IDs are metadata. Positional command arguments are ctx-owned
IDs unless a command explicitly accepts `--provider ... --provider-session ...`.

Search and show read indexed content and complete policy-selected normalized
records from the active Core/Tantivy generation. Explicit import and background
refresh publish provider-file changes into a new search generation.

## Privacy Contract

Core/Tantivy generations, semantic sidecars, `usage.sqlite`, and JSON output
are private by default. A user must review copied output before sharing it
outside the machine. Selecting an external semantic executor is an explicit
authorization to send it raw semantic query text and eligible ctx-created
document chunks and rollups; lexical search and the built-in executor remain
local. Authorizing hosted sharing sends the selected retained sessions to the
configured server. Its operator can read that data. Source/project labels are
selection evidence, not guarantees that transcript text contains no unrelated
work or secrets. Revocation stops future reads; it cannot retract prior copies.
