//! Stable In-Memory Graph Database using petgraph
//!
//! Uses petgraph's StableGraph for robust graph operations and
//! bincode for high-performance binary persistence. The on-disk
//! representation, version checks, and read-only inspection live
//! in [`persist`].

pub(crate) mod persist;
pub(crate) mod wal;

pub use persist::{inspect_persisted_graph, GraphInspectionError, PATH_FORMAT_VERSION};

use crate::error::LainError;
use crate::schema::{EdgeType, GraphEdge, GraphNode, NodeType, RepoNamespace};
use dashmap::DashMap;
use parking_lot::RwLock;
use petgraph::stable_graph::{NodeIndex, StableGraph};
use petgraph::visit::{EdgeRef, IntoEdgeReferences, IntoNodeReferences};
use petgraph::Direction;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The canonical graph key for a file: workspace-relative, forward-slashed.
///
/// Every site that mints or looks up a path key goes through this. That is
/// the property the orphan sweep depends on — producer keys (from the
/// scanner) and consumer keys (from `git.get_all_tracked_files`, which
/// returns absolute paths) are only comparable because both sides are
/// reduced here first. Checking for a mismatch defensively would not work:
/// an absolute-vs-relative set difference looks like "every node is an
/// orphan", not like an error.
///
/// Paths outside `workspace` (out-of-tree dependencies surfaced by LSP) are
/// kept in their own string form rather than being forced into a bogus
/// relative path; they are stable, just not workspace-relative.
///
/// The workspace and the path may name the same directory through different
/// spellings — a symlink, like macOS's `/var` → `/private/var` under every
/// temp dir, or a checkout reached through a linked directory. A literal
/// prefix match then failed for every file, so every node id carried an
/// absolute path, and cross-repo edges (keyed by relative path) never
/// matched. The canonical forms are compared only when the literal match
/// fails, so the common case costs nothing extra.
pub fn graph_path(workspace: &Path, path: &Path) -> String {
    if let Ok(rel) = path.strip_prefix(workspace) {
        return crate::server::path_util::posix_string(rel);
    }
    let canonical_rel = || -> Option<PathBuf> {
        let ws = dunce::canonicalize(workspace).ok()?;
        if let Ok(rel) = path.strip_prefix(&ws) {
            return Some(rel.to_path_buf());
        }
        let p = dunce::canonicalize(path).ok()?;
        p.strip_prefix(&ws).ok().map(Path::to_path_buf)
    };
    match canonical_rel() {
        Some(rel) => crate::server::path_util::posix_string(&rel),
        None => crate::server::path_util::posix_string(path),
    }
}

/// Which sensor "owns" a node — drives [`GraphDatabase::replace_sensor_output`]
/// so a sensor's rescan replaces only its own previous output (§6.1).
/// The mapping is fixed by node type and `ContractFact` variant:
///
/// - `HttpRoute` with `ProviderOrigin::Code` → [`SensorOwner::HttpSensor`]
/// - `HttpRoute` with `ProviderOrigin::OpenApi` → [`SensorOwner::OpenApiSensor`]
/// - `Schema`, `Field` → [`SensorOwner::GrpcProviderSensor`] for `.proto`,
///   [`SensorOwner::GraphqlProviderSensor`] for `.graphql`/`.gql`,
///   [`SensorOwner::EventSensor`] for `.avsc` / `*.schema.json` (the
///   payload schemas `event_sensor::scan_payload_schemas` emits), else
///   [`SensorOwner::OpenApiSensor`] (which owns `openapi.json` too —
///   never route plain `.json` to the event sensor)
/// - Contract facts win over node-type catch-alls: `WebSocketConsumer`
///   rides on `HttpClientCall`, `TopicConsumer` on `Function`
/// - `HttpClientCall` → [`SensorOwner::HttpClientSensor`] (PR 6)
/// - `FieldRef` → [`SensorOwner::FieldAccessSensor`] (PR 9)
/// - `EntryPointSensor` is special: it clears every node's `entry`
///   field on every run regardless of type, then re-applies its own
///   (§6.6).
///
/// Nodes whose `contract` is `None` (pre-schema-v3) have no owner —
/// they are left alone by `replace_sensor_output`. Sensor owners
/// only govern nodes they themselves wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SensorOwner {
    HttpSensor,
    OpenApiSensor,
    HttpClientSensor,
    FieldAccessSensor,
    EntryPointSensor,
    /// §6.7 / §7.7 (stretch): the event sensor owns `Topic` nodes
    /// plus `Produces` / `Consumes` edges. Its `replace_sensor_output`
    /// call retracts only those.
    EventSensor,
    /// QNX mkifs image entries and `waitfor` dependencies.
    QnxBuildfileSensor,
    /// Phase D (spec §7): the sql sensor owns `Table` nodes, the
    /// synthetic `sql-read:` consumer nodes, and `ReadsTable` /
    /// `WritesTable` edges. A rescan replaces only its own previous
    /// output.
    SqlSensor,
    /// The Django ORM sensor owns the `Table` nodes it mints (marked by
    /// `util::DJANGO_TABLE_MARK` in `signature`), its synthetic
    /// `orm-read:` consumer nodes, and the `ReadsTable` / `WritesTable`
    /// edges it emits. Kept apart from [`Self::SqlSensor`] so neither
    /// sensor's rescan retracts the other's tables.
    DjangoOrmSensor,
    /// Phase E (spec §8.2): the legacy `proto_sensor` emits bare
    /// `Module` nodes with no contract fact. Those are owned here and
    /// retracted on every `scan_workspace`, so a service renamed away
    /// in a `.proto` does not leave its old node behind. The three gRPC
    /// contract sensors each own their own output — see
    /// `GrpcProviderSensor` / `GrpcConsumerSensor` /
    /// `GrpcHandlerLinkSensor`; their `Module` nodes carry `RpcProvider`
    /// / `RpcHandler` facts and are claimed by those arms first.
    ProtoSensor,
    /// Phase E (spec §8.3): legacy `graphql_sensor` output — bare
    /// `Interface` nodes. Same rule as [`Self::ProtoSensor`]: owned
    /// here and retracted per scan. The three GraphQL contract sensors
    /// own their own output.
    GraphqlSensor,
    /// Each protocol sensor owns exactly what it emits. Splitting
    /// these out of the family owners is what makes coexistence
    /// work: `replace_sensor_output` retracts every node with the
    /// given owner, so a shared owner means the sensor that runs
    /// last deletes its peers' Schema / Field / FieldRef nodes.
    GrpcProviderSensor,
    GrpcConsumerSensor,
    GrpcHandlerLinkSensor,
    GraphqlProviderSensor,
    GraphqlConsumerSensor,
    GraphqlResolverLinkSensor,
    /// Phase F (Gap 19): the WebSocket sensor family owns nodes
    /// carrying WebSocketProvider / WebSocketConsumer / WebSocketHandler facts.
    WebSocketSensor,
    OrmModelSensor,
}

/// Map a node to its sensor owner (§6.1 derivation rules). Returns
/// `None` for nodes that no sensor claims (pre-schema-v3 nodes,
/// regular code symbols).
///
/// A node can carry several facts — two subscriptions on one line share
/// a `topic-read:` node and each is a `TopicConsumer`. Owner derivation
/// runs per fact and the results must agree. If they do not, the node is
/// treated as unowned rather than retracted under one sensor, which
/// would delete the other sensor's data with it: a node that lingers is
/// the safe failure, a peer's lost edges are not.
pub fn sensor_owner_of(node: &GraphNode) -> Option<SensorOwner> {
    let mut owner: Option<SensorOwner> = None;
    for fact in &node.contract {
        let Some(o) = derive_owner(node, Some(fact)) else {
            continue;
        };
        match owner {
            None => owner = Some(o),
            Some(prev) if prev == o => {}
            Some(prev) => {
                debug_assert!(
                    false,
                    "node {} carries facts with two owners ({prev:?} vs {o:?})",
                    node.id
                );
                return None;
            }
        }
    }
    if node.contract.is_empty() {
        // No facts: the node-type catch-alls and the legacy
        // fact-less `Module` / `Interface` arms still apply.
        owner = derive_owner(node, None);
    }
    owner
}

fn derive_owner(
    node: &GraphNode,
    fact: Option<&crate::federation::contracts::model::ContractFact>,
) -> Option<SensorOwner> {
    use crate::federation::contracts::model::{ContractFact, ProviderOrigin};
    use crate::schema::NodeType;
    match (node.node_type.clone(), fact) {
        (NodeType::HttpRoute, Some(ContractFact::Provider(p))) => match p.origin {
            ProviderOrigin::Code => Some(SensorOwner::HttpSensor),
            ProviderOrigin::OpenApi => Some(SensorOwner::OpenApiSensor),
        },
        (NodeType::Schema, Some(ContractFact::Schema { .. })) => {
            if node.path.ends_with(".proto") {
                // `grpc_provider_sensor` is the sole emitter of `.proto`
                // Schema/Field nodes, so it owns them and retracts them
                // on rescan. Routing them to `ProtoSensor` (which never
                // calls `replace_sensor_output`) left stale schemas in
                // the graph forever when a message was deleted.
                Some(SensorOwner::GrpcProviderSensor)
            } else if node.path.ends_with(".graphql") || node.path.ends_with(".gql") {
                // Same rule for the same reason: `graphql_provider_sensor`
                // is the emitter, and `SensorOwner::GraphqlSensor` is
                // never passed to `replace_sensor_output` — so those
                // nodes were never retracted either.
                Some(SensorOwner::GraphqlProviderSensor)
            } else if node.path.ends_with(".avsc")
                || node.path.ends_with(".schema.json")
                || node.path.ends_with(".h")
            {
                // Payload schemas (Avro / JSON-Schema) belong to the
                // event/topic sensor: `event_sensor` walks `*.avsc`
                // and `*.schema.json` and emits these nodes
                // (`scan_payload_schemas`), so it is the one sensor
                // entitled to retract them on rescan.
                //
                // NOTE: a plain `.json` path is deliberately NOT here —
                // `openapi_sensor` emits Schema/Field nodes for
                // `openapi.json` / `swagger.json`, and routing those to
                // EventSensor makes `event_sensor`'s
                // `replace_sensor_output` retract them on every scan.
                Some(SensorOwner::EventSensor)
            } else {
                Some(SensorOwner::OpenApiSensor)
            }
        }
        (NodeType::Field, Some(ContractFact::Field(_))) => {
            if node.path.ends_with(".proto") {
                Some(SensorOwner::GrpcProviderSensor)
            } else if node.path.ends_with(".graphql") || node.path.ends_with(".gql") {
                Some(SensorOwner::GraphqlProviderSensor)
            } else if node.path.ends_with(".avsc")
                || node.path.ends_with(".schema.json")
                || node.path.ends_with(".h")
            {
                // Same routing as the `Schema` arm above: the emitter
                // (`event_sensor` for payload schemas) owns its fields.
                Some(SensorOwner::EventSensor)
            } else {
                Some(SensorOwner::OpenApiSensor)
            }
        }
        // Contract-fact ownership must win over the node-type
        // catch-alls below: several facts RIDE on a shared node type
        // (`WebSocketConsumer` on `HttpClientCall`, `TopicConsumer` on
        // `Function`). A catch-all listed first would claim those
        // nodes, and the catch-all's sensor would then retract them on
        // every rescan.
        //
        // §6.7 (stretch): the event sensor owns its synthetic
        // `topic-read:` nodes. Ownership keys on the NAME PREFIX, not
        // on the fact: the node is also the `Produces`/`Consumes` edge
        // anchor for a producer site, which carries **no** fact at all
        // (a producer is not a subscriber), and an unowned node is
        // never retracted — it leaks when the site is deleted.
        //
        // The name guard doubles as the migration arm: pre-fix graphs
        // carry `TopicConsumer` on the real symbol node (named after
        // the function), and retracting those would delete real
        // function nodes and their edges from an operator's graph.
        (NodeType::Function, _)
            if node
                .name
                .starts_with(crate::server::sensors::util::TOPIC_READ_PREFIX) =>
        {
            Some(SensorOwner::EventSensor)
        }
        // Phase D (spec §7): a `Table` node carries a `Table`
        // contract fact (or at scan time a `name`-only payload).
        // The sql sensor owns it — and its synthetic `sql-read:`
        // consumer node, so a rescan retracts a reader whose SQL
        // site was deleted (the stale-reader bug class). The name
        // guard keeps pre-fix graphs working: their `TableConsumer`
        // facts ride real symbol nodes, which this sensor no longer
        // re-emits — retracting those would delete the symbol.
        // The Django ORM sensor's tables carry a marker in `signature`;
        // this arm must precede the catch-all below or `sql_sensor`
        // would claim (and on every rescan retract) them.
        (NodeType::Table, _)
            if node.signature.as_deref()
                == Some(crate::server::sensors::util::DJANGO_TABLE_MARK) =>
        {
            Some(SensorOwner::DjangoOrmSensor)
        }
        (_, Some(ContractFact::TableConsumer(_)))
            if node
                .name
                .starts_with(crate::server::sensors::util::ORM_READ_PREFIX) =>
        {
            Some(SensorOwner::DjangoOrmSensor)
        }
        (_, Some(ContractFact::OrmModel(_)))
        | (_, Some(ContractFact::OrmTable(_)))
        | (_, Some(ContractFact::OrmColumn(_))) => Some(SensorOwner::OrmModelSensor),
        (NodeType::Table, _) | (_, Some(ContractFact::Table(_))) => Some(SensorOwner::SqlSensor),
        (_, Some(ContractFact::TableConsumer(_)))
            if node
                .name
                .starts_with(crate::server::sensors::util::SQL_READ_PREFIX) =>
        {
            Some(SensorOwner::SqlSensor)
        }
        // Phase E (spec §8.2): each gRPC contract sensor owns its own
        // output. Sharing one owner meant `grpc_consumer`'s rescan
        // retracted `grpc_provider`'s Schema/Field nodes and
        // RequestSchema/ResponseSchema edges on every run.
        (_, Some(ContractFact::RpcProvider(_))) => Some(SensorOwner::GrpcProviderSensor),
        (_, Some(ContractFact::QnxPayload(_))) => Some(SensorOwner::EventSensor),
        (_, Some(ContractFact::QnxImageEntry(_))) | (_, Some(ContractFact::QnxWaitFor(_))) => {
            Some(SensorOwner::QnxBuildfileSensor)
        }
        (_, Some(ContractFact::RpcHandler(_))) => Some(SensorOwner::GrpcHandlerLinkSensor),
        (NodeType::Function, _)
            if node
                .name
                .starts_with(crate::server::sensors::grpc_consumer_sensor::RUST_RPC_PREFIX) =>
        {
            Some(SensorOwner::GrpcConsumerSensor)
        }
        (_, Some(ContractFact::RpcConsumer(_))) => Some(SensorOwner::GrpcConsumerSensor),
        // Phase E (spec §8.3): same split for the GraphQL family.
        (_, Some(ContractFact::GraphqlProvider(_))) => Some(SensorOwner::GraphqlProviderSensor),
        (_, Some(ContractFact::GraphqlHandler(_))) => Some(SensorOwner::GraphqlResolverLinkSensor),
        (_, Some(ContractFact::GraphqlConsumer(_))) => Some(SensorOwner::GraphqlConsumerSensor),
        // A `FieldRef` minted by the GraphQL consumer must not be owned
        // by `field_access`, or the latter's rescan deletes it.
        (NodeType::FieldRef, Some(ContractFact::FieldRead(r)))
            if r.origin
                == crate::federation::contracts::model::FieldReadOrigin::GraphqlConsumer =>
        {
            Some(SensorOwner::GraphqlConsumerSensor)
        }
        // Phase F (Gap 19): WebSocket facts are owned by WebSocketSensor.
        (_, Some(ContractFact::WebSocketProvider(_)))
        | (_, Some(ContractFact::WebSocketHandler(_)))
        | (_, Some(ContractFact::WebSocketConsumer(_))) => Some(SensorOwner::WebSocketSensor),
        // Legacy scanners emit bare `Module` / `Interface` nodes with no
        // contract fact (`proto_sensor`, `graphql_sensor`). Placed after
        // every fact arm on purpose: `grpc_provider_sensor` and
        // `graphql_provider_sensor` also emit `Module`, but theirs carry
        // `RpcProvider` / `GraphqlProvider` and are claimed above — a
        // catch-all placed earlier would take retraction away from the
        // sensor that emitted the node.
        (NodeType::Module, None) if node.path.ends_with(".proto") => Some(SensorOwner::ProtoSensor),
        (NodeType::Interface | NodeType::Module, None)
            if node.path.ends_with(".graphql") || node.path.ends_with(".gql") =>
        {
            Some(SensorOwner::GraphqlSensor)
        }
        // Node-type catch-alls last.
        (NodeType::HttpClientCall, _) => Some(SensorOwner::HttpClientSensor),
        (NodeType::FieldRef, _) => Some(SensorOwner::FieldAccessSensor),
        (NodeType::Topic, _) => Some(SensorOwner::EventSensor),
        _ => None,
    }
}

/// Total order for ranking anchors: score descending, then name, path and id
/// ascending, so equal scores rank the same way on every call and in every
/// process (`find_anchors` returned different symbols for tied scores).
pub(crate) fn anchor_order(a: &GraphNode, b: &GraphNode) -> std::cmp::Ordering {
    b.anchor_score
        .unwrap_or(0.0)
        .total_cmp(&a.anchor_score.unwrap_or(0.0))
        .then_with(|| a.name.cmp(&b.name))
        .then_with(|| a.path.cmp(&b.path))
        .then_with(|| a.id.cmp(&b.id))
}

/// A second file that receives the same encoded snapshot as the primary
/// checkpoint file, preceded by `prefix` (the federation envelope for
/// `federated_graph.bin`). See [`GraphDatabase::save_to_disk_sync_mirrored`].
pub(crate) struct PayloadMirror<'a> {
    pub path: &'a Path,
    pub prefix: &'a [u8],
}

/// Fan one encode out to the primary file and, when present, the mirror.
struct Tee<'a, A: std::io::Write, B: std::io::Write> {
    first: &'a mut A,
    second: Option<&'a mut B>,
}

impl<A: std::io::Write, B: std::io::Write> std::io::Write for Tee<'_, A, B> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // Both files must see every byte: write the whole slice to each.
        self.first.write_all(buf)?;
        if let Some(second) = self.second.as_mut() {
            second.write_all(buf)?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.first.flush()?;
        if let Some(second) = self.second.as_mut() {
            second.flush()?;
        }
        Ok(())
    }
}

/// The `index_map` entries, sorted by key, serialized as a map without
/// copying a single id. Encodes exactly like the `BTreeMap<String, NodeIndex>`
/// [`GraphDatabase::build_state`] builds: a map is its length, then its
/// entries in order.
struct SortedIndexMap<'a>(Vec<dashmap::mapref::multiple::RefMulti<'a, String, NodeIndex>>);

impl serde::Serialize for SortedIndexMap<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.iter().map(|entry| (entry.key(), entry.value())))
    }
}

#[derive(Clone)]
pub struct GraphDatabase {
    /// Revision-checked live LSP RPC evidence. Intentionally not persisted.
    rust_rpc_semantics: Arc<
        RwLock<
            HashMap<
                String,
                Vec<crate::server::sensors::grpc_consumer_sensor::semantic::SemanticRpcEvidence>,
            >,
        >,
    >,
    graph: Arc<RwLock<StableGraph<GraphNode, GraphEdge>>>,
    // The three secondary indexes are wrapped in `Arc` so that
    // `GraphDatabase::clone()` (the derive) shares the underlying
    // index state across handles — the `graph` field is already
    // `Arc<RwLock<…>>` for the same reason. `DashMap::clone()` is a
    // deep copy that builds new shards, so a plain `DashMap` field
    // would diverge between two clones of the same database: the
    // federation tests already depend on `db().clone()` and
    // `db().upsert_node(...)` reflecting through subsequent lookups
    // via the original handle. `Arc<DashMap<…>>` makes that work.
    index_map: Arc<DashMap<String, NodeIndex>>,
    path_index: Arc<DashMap<String, Vec<NodeIndex>>>,
    /// A3 — secondary index keyed on `node.name`. Maintained under the same
    /// write lock that updates `index_map` and `path_index`, so a reader that
    /// consults it under the graph read lock sees the old pair or the new
    /// pair, never a mix. The hot call site is `resolve_static_edges` in
    /// the indexing pipeline, which used to scan every node on every pass
    /// (`db.get_all_nodes()`) to build a `HashMap<name, …>` for name-keyed
    /// ref resolution; with this index that scan becomes an O(1) lookup
    /// per ref.
    name_index: Arc<DashMap<String, Vec<NodeIndex>>>,
    last_commit: Arc<RwLock<Option<String>>>,
    /// True while `load_from_disk` replays the WAL: replayed ops go through
    /// the normal mutators and must not be logged again (doing so appended to
    /// the very file being read, so replay never reached EOF).
    wal_replaying: Arc<std::sync::atomic::AtomicBool>,
    /// Open append handle for the WAL (see `wal::WalWriter`); shared by clones.
    wal_writer: Arc<parking_lot::Mutex<wal::WalWriter>>,
    /// One checkpoint at a time: rotate / snapshot / discard must not interleave
    /// with another checkpoint's (a second saver merged into the first one's
    /// retired log, then the first deleted it; both also shared one temp file).
    checkpoint_lock: Arc<parking_lot::Mutex<()>>,
    persistence_path: PathBuf,
    /// When true, every public `insert_*` / `set_*` / `save_to_disk` returns
    /// `LainError::Other("graph is read-only")`. Set by `open_read_only`,
    /// used by sidecar processes that subscribe to an owner's overlay
    /// stream and never mutate the static graph on disk.
    read_only: bool,
    /// Namespace used by `insert_co_change_edges` and
    /// `get_co_change_partners` when minting/looking up the File-node
    /// ids the co-change edges reference. Must match the namespace
    /// the File nodes were inserted under, otherwise the edge endpoints
    /// don't resolve in `index_map` and the edges are silently dropped
    /// by `insert_edges_batch`. Defaults to `RepoNamespace::for_test()`
    /// (stable, test-only); production call sites set it to the owning
    /// repo's namespace via [`Self::set_namespace`] before the first
    /// co-change write.
    namespace: RepoNamespace,
    symbol_repo_scope: Option<String>,
    /// Edges the resolve phase wrote whose target id is not local
    /// (wishlist #13 — cross-repo `Calls`). The petgraph cannot store
    /// an edge to a node that isn't in `index_map`, so instead of
    /// silently dropping them — which hid the federation's headline
    /// bug for months — they live here until the federation's
    /// `project_repo` drains them with [`Self::take_pending_external_edges`]
    /// and emits them to the federated backend. The `Arc<Mutex<…>>`
    /// matches the other shared fields so `GraphDatabase::clone` is
    /// still cheap and points at the same accumulator.
    pending_external_edges: Arc<parking_lot::Mutex<Vec<GraphEdge>>>,
    /// Count of in-flight mutating indexing passes (`build_core_memory`,
    /// `index_one_repo`, background enrichment). Readers that must not
    /// observe a torn mid-pass graph — the pass replaces nodes in
    /// place and only restores anchor scores and co-change edges at
    /// the very end — poll this via [`Self::write_pass_active`] and
    /// wait it out (spuentesp/lain#296: tool calls landing mid-pass
    /// ranked anchors alphabetically and claimed "no co-change").
    /// Shared across clones so a pass begun on one handle is visible
    /// to readers holding any other clone of the same database.
    write_pass_active: Arc<std::sync::atomic::AtomicU64>,
    /// Why the most recent co-change analysis pass failed, when it did
    /// (issue #302). An empty co-change edge set is ambiguous on its
    /// own: it means "nothing co-changes" after a successful pass and
    /// "unknown" after a failed one. The ingest pipeline records the
    /// failure here instead of swallowing it into an empty edge set,
    /// and `get_coupling_radar` reads it so a failed analysis is
    /// reported as unavailable rather than as the false negative
    /// "No co-change coupling found". In-memory only (not WAL-logged,
    /// not persisted): it annotates the pass that just ran, not
    /// durable graph state. Cleared by a later successful pass and by
    /// [`Self::reset`].
    cochange_failure: Arc<RwLock<Option<String>>>,
    /// The commit whose `Calls` edges are fully present in this serving
    /// table. A mutating indexing pass replaces nodes in place —
    /// `replace_nodes_for_paths` takes every incident edge with the old
    /// node — and only re-inserts `Calls` edges in its resolve phase, so
    /// mid-pass this graph answers `get_call_sites` with false
    /// "leaf"/empty verdicts while the nodes themselves still resolve.
    /// Ingest clears the marker when a pass starts rewriting nodes and
    /// stamps it again once the pass's call-edge insert phases have
    /// landed; `get_capabilities` maps `call_graph` to `ready` only while
    /// it is set, so a client that trusts the capability never queries a
    /// half-built call graph. Persisted with the graph (`persist::GraphState`)
    /// and restored on load — a save that lands mid-pass records a cleared
    /// stamp, so a warm boot does not publish `ready` over the torn graph.
    /// Shared across clones.
    calls_published_for: Arc<RwLock<Option<String>>>,
    /// Cached tree-sitter static references extracted during the most recent
    /// full/incremental scan of this repo (`index_one_repo`), so
    /// `relink_cross_repo` can resolve cross-repo calls in memory without
    /// re-reading and re-parsing every tracked source file with tree-sitter.
    cached_static_refs:
        Arc<parking_lot::Mutex<Option<Vec<crate::server::ingest::scan::StaticFileRef>>>>,
}

/// RAII marker for "a mutating indexing pass is running on this graph".
///
/// Held for the duration of one indexing/enrichment pass; the counter
/// it bumps is shared across `GraphDatabase` clones. Readers poll
/// [`GraphDatabase::write_pass_active`] and wait for it to drop to
/// zero before answering. Dropping the guard (including on an early
/// return or a panic unwinding through the pass) clears the slot.
pub struct WritePassGuard {
    active: Arc<std::sync::atomic::AtomicU64>,
}

impl Drop for WritePassGuard {
    fn drop(&mut self) {
        self.active
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// How current the graph is for one file.
///
/// The index is driven by git commits, so a file edited but not yet committed
/// is invisible to it. That is the common case while an agent is working, and
/// the graph cannot detect it from commit history alone — only by comparing the
/// file on disk against when it was last scanned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Freshness {
    /// The file has not changed since it was indexed.
    Fresh,
    /// The file was modified after it was last scanned. Answers about it may
    /// omit new symbols or still show ones that were removed.
    Dirty { modified_ago: std::time::Duration },
    /// No nodes for this path — never indexed, or not tracked by git.
    Absent,
}

impl Freshness {
    /// One line to prepend to a tool response, or `None` when the file is
    /// current and there is nothing worth saying.
    ///
    /// Scoped to the file backing the answer rather than the whole graph: a
    /// global "N commits behind" banner on every response is noise that trains
    /// the reader to ignore it, while "this file changed 4m ago" is a fact they
    /// can act on.
    pub fn note(&self, path: &str) -> Option<String> {
        match self {
            Freshness::Fresh => None,
            Freshness::Dirty { modified_ago } => {
                let secs = modified_ago.as_secs();
                let ago = if secs < 90 {
                    format!("{secs}s")
                } else if secs < 5400 {
                    format!("{}m", secs / 60)
                } else {
                    format!("{}h", secs / 3600)
                };
                Some(format!(
                    "⚠ {path} was modified {ago} ago, after it was last indexed — \
                     this answer may be missing recent changes."
                ))
            }
            Freshness::Absent => Some(format!(
                "⚠ {path} is not in the graph — it may be untracked by git, or not yet indexed."
            )),
        }
    }
}

/// Dedup identity for graph edges.
///
/// Most types are pair-scoped: one edge per `(source, target,
/// edge_type)`, whatever `site` says. That is the historical contract —
/// `Contains` / `Calls` re-emits collapse (`None == None`), and the SQL
/// sensor's site-bearing `ReadsTable` / `WritesTable` edges deliberately
/// collapse to one per `(function, table)`
/// (`tests/sql_tables.rs::d4_cte_subselect_join_emit_reads_to_every_table`).
///
/// The exception is the per-SITE leg types `Produces` / `Consumes`:
/// their `SourceSite` IS the provenance contract (one edge per
/// publish/subscribe site, `tests/event_hub_e2e.rs`), so `site` is part
/// of their identity and two sites on one `(source, target)` both
/// survive. `insert_edges_batch` and `upsert_edge` (WAL replay) share
/// this rule — a looser key on either path silently drops a site.
fn same_edge_identity(existing: &GraphEdge, incoming: &GraphEdge) -> bool {
    if existing.edge_type != incoming.edge_type {
        return false;
    }
    if site_is_identity(&incoming.edge_type) {
        existing.site == incoming.site
    } else {
        true
    }
}

/// Whether `site` is part of this edge type's identity: the per-SITE
/// `Produces` / `Consumes` legs only. Single switch behind both
/// [`same_edge_identity`] and [`edge_identity_key`] so the pair-scoped
/// / per-site split cannot drift between the WAL dedup path and the
/// federation reconcile.
fn site_is_identity(edge_type: &EdgeType) -> bool {
    matches!(edge_type, EdgeType::Produces | EdgeType::Consumes)
}

/// Set-membership form of [`same_edge_identity`]: the key two edges
/// must share to be the same edge — `(edge_type, source_id,
/// target_id)`, plus `site` for the per-SITE `Produces` / `Consumes`
/// legs (`None` elsewhere, where `site` is not identity).
///
/// The federation reconcile (`FederatedIndex::project_edges`) diffs
/// the backend's repo-owned edges against the incoming projection
/// with this key. A looser triple-only key leaves a moved
/// site-variant (same `(source, target)`, new `SourceSite`) alive
/// beside the new leg — the phantom duplicate only a full reindex
/// healed.
pub(crate) fn edge_identity_key(
    edge: &GraphEdge,
) -> (
    EdgeType,
    String,
    String,
    Option<crate::federation::contracts::model::SourceSite>,
) {
    let site = if site_is_identity(&edge.edge_type) {
        edge.site.clone()
    } else {
        None
    };
    (
        edge.edge_type.clone(),
        edge.source_id.clone(),
        edge.target_id.clone(),
        site,
    )
}

impl GraphDatabase {
    pub fn clear_rust_rpc_semantics(&self) {
        self.rust_rpc_semantics.write().clear();
    }
    pub fn set_rust_rpc_semantics(
        &self,
        path: String,
        evidence: Vec<crate::server::sensors::grpc_consumer_sensor::semantic::SemanticRpcEvidence>,
    ) {
        self.rust_rpc_semantics.write().insert(path, evidence);
    }
    pub fn rust_rpc_semantics(
        &self,
        path: &str,
    ) -> Vec<crate::server::sensors::grpc_consumer_sensor::semantic::SemanticRpcEvidence> {
        self.rust_rpc_semantics
            .read()
            .get(path)
            .cloned()
            .unwrap_or_default()
    }
    pub fn new(memory_path: &Path) -> Result<Self, LainError> {
        let db = Self::empty(memory_path);
        if memory_path.exists() {
            db.load_from_disk()?;
        }
        Ok(db)
    }

    /// An in-memory view for protocol probes; persistence writes are disabled.
    pub fn empty_read_only() -> Self {
        let mut db = Self::empty(Path::new(""));
        db.read_only = true;
        db
    }

    /// A fresh in-memory, writable graph. Used by PR 11's snapshot
    /// federations (`§8.5`) so `PetgraphBackend::ephemeral` can wrap
    /// a graph it can `upsert_node` against without ever reaching
    /// the disk. The `persistence_path` is empty (`""`) — the
    /// snapshot backend's `save()` is overridden to be a no-op, so
    /// `GraphDatabase::save_to_disk_sync` is never called on this
    /// graph.
    pub(crate) fn empty_writable() -> Self {
        Self::empty(Path::new(""))
    }

    fn empty(memory_path: &Path) -> Self {
        Self {
            rust_rpc_semantics: Arc::new(RwLock::new(HashMap::new())),
            graph: Arc::new(RwLock::new(StableGraph::new())),
            index_map: Arc::new(DashMap::new()),
            path_index: Arc::new(DashMap::new()),
            name_index: Arc::new(DashMap::new()),
            last_commit: Arc::new(RwLock::new(None)),
            wal_replaying: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            wal_writer: Arc::new(parking_lot::Mutex::new(wal::WalWriter::new(
                wal::wal_path_for(memory_path),
                wal::SyncPolicy::from_env(),
            ))),
            checkpoint_lock: Arc::new(parking_lot::Mutex::new(())),
            persistence_path: memory_path.to_path_buf(),
            read_only: false,
            // Default to the test namespace so existing callers
            // (which all happen to write File nodes under that
            // namespace too) keep working. Production call sites that
            // write File nodes under a per-repo namespace must call
            // `set_namespace` after `new` and before the first
            // `insert_co_change_edges`.
            namespace: RepoNamespace::for_test(),
            symbol_repo_scope: None,
            pending_external_edges: Arc::new(parking_lot::Mutex::new(Vec::new())),
            write_pass_active: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            cochange_failure: Arc::new(RwLock::new(None)),
            calls_published_for: Arc::new(RwLock::new(None)),
            cached_static_refs: Arc::new(parking_lot::Mutex::new(None)),
        }
    }

    /// Set the namespace used by `insert_co_change_edges` and
    /// `get_co_change_partners` when minting/looking up the File-node
    /// ids the co-change edges reference. Must match the namespace
    /// the File nodes were inserted under; see the field's doc
    /// comment for the failure mode when it doesn't.
    pub fn set_namespace(&mut self, namespace: RepoNamespace) {
        self.namespace = namespace;
    }

    /// Current namespace used by co-change id minting. Tests use this
    /// to assert against the same id space the graph will use.
    pub fn namespace(&self) -> &RepoNamespace {
        &self.namespace
    }

    pub fn set_symbol_repo_scope(&mut self, repo: impl Into<String>) {
        self.symbol_repo_scope = Some(repo.into());
    }

    pub fn repo_scope_allows(&self, candidate: &str) -> bool {
        self.symbol_repo_scope
            .as_deref()
            .is_none_or(|repo| repo == candidate)
    }

    pub fn in_symbol_repo_scope(&self, node: &GraphNode) -> bool {
        let Some(repo) = self.symbol_repo_scope.as_deref() else {
            return true;
        };
        node.repo_id.as_deref() == Some(repo)
            || crate::federation::repo_id::GlobalId::parse(&node.id)
                .is_ok_and(|id| id.repo_id() == repo)
    }

    /// Open an existing on-disk graph as immutable.
    ///
    /// Sidecar processes use this to share an owner's static graph without
    /// ever acquiring the workspace write lock. Every mutating method on
    /// the returned handle returns `LainError::Other("graph is read-only")`.
    pub fn open_read_only(memory_path: &Path) -> Result<Self, LainError> {
        let mut g = GraphDatabase::new(memory_path)?;
        g.read_only = true;
        Ok(g)
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Mark the start of a mutating indexing pass. The returned guard
    /// must be held until the pass has fully finished writing (scores
    /// recomputed, co-change edges inserted) so readers can wait out
    /// the torn mid-pass window instead of answering from it
    /// (spuentesp/lain#296).
    pub fn begin_write_pass(&self) -> WritePassGuard {
        self.write_pass_active
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        WritePassGuard {
            active: Arc::clone(&self.write_pass_active),
        }
    }

    /// Whether at least one mutating indexing pass is in flight.
    pub fn write_pass_active(&self) -> bool {
        self.write_pass_active
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
    }

    fn check_writable(&self) -> Result<(), LainError> {
        if self.read_only {
            Err(LainError::Other("graph is read-only".into()))
        } else {
            Ok(())
        }
    }

    pub fn insert_node(&self, node: &GraphNode) -> Result<(), LainError> {
        self.upsert_node(node.clone())
    }

    /// Whether mutations are logged: only for graphs that persist to disk, and
    /// never while the log itself is being replayed.
    fn wal_enabled(&self) -> bool {
        !self.persistence_path.as_os_str().is_empty()
            && !self
                .wal_replaying
                .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Log `ops` (one write, one fsync). **Callers must hold the graph write
    /// lock**, so the log's order is exactly the order mutations take effect
    /// and a checkpoint (which rotates under the same lock) cannot slip
    /// between an op being logged and being applied.
    fn log_ops(&self, ops: &[wal::GraphOp]) -> Result<(), LainError> {
        if ops.is_empty() || !self.wal_enabled() {
            return Ok(());
        }
        self.wal_writer
            .lock()
            .append(ops)
            .map_err(|e| LainError::Database(format!("wal append: {e}")))
    }

    fn log_op(&self, op: wal::GraphOp) -> Result<(), LainError> {
        self.log_ops(std::slice::from_ref(&op))
    }

    pub fn upsert_node(&self, node: GraphNode) -> Result<(), LainError> {
        self.check_writable()?;
        let mut graph = self.graph.write();
        // Logged under the write lock, before the mutation (see `log_ops`).
        self.log_op(wal::GraphOp::UpsertNode(node.clone()))?;

        if let Some(idx) = self.index_map.get(&node.id).map(|r| *r.value()) {
            let existing_hydrated = graph[idx].is_hydrated;
            if node.is_hydrated || !existing_hydrated {
                graph[idx] = node;
            }
        } else {
            let path = node.path.clone();
            let name = node.name.clone();
            let idx = graph.add_node(node.clone());
            self.index_map.insert(node.id.clone(), idx);
            self.path_index.entry(path).or_default().push(idx);
            self.name_index.entry(name).or_default().push(idx);
        }
        Ok(())
    }

    pub fn insert_nodes_batch(&self, new_nodes: &[GraphNode]) -> Result<(), LainError> {
        self.check_writable()?;
        // Phase 1: Collect indices and path entries under graph lock
        let mut graph = self.graph.write();
        let wal_ops: Vec<wal::GraphOp> = new_nodes
            .iter()
            .map(|n| wal::GraphOp::UpsertNode(n.clone()))
            .collect();
        self.log_ops(&wal_ops)?;

        // Collect work: also update the indexes inline (still holding
        // the graph write lock). The previous code released the graph
        // lock before inserting into `self.index_map`, which left a
        // window where a concurrent `insert_edges_batch` (looking up
        // the endpoint via `index_map.get(...)`) would find no entry
        // for nodes that were just added to petgraph, silently dropping
        // edges. Doing the DashMap updates under the same write lock
        // is the same approach the comment in the lone-correct version
        // at graph.rs:401-409 describes (kept serialized with the
        // graph write). The DashMap is sharded internally; a single
        // writer thread doesn't contend on its shards.
        let dash_work: Vec<(String, String, NodeIndex)> = new_nodes
            .iter()
            .filter_map(|node| {
                if let Some(idx) = self.index_map.get(&node.id).map(|r| *r.value()) {
                    // Update existing
                    let existing_hydrated = graph[idx].is_hydrated;
                    if node.is_hydrated || !existing_hydrated {
                        graph[idx] = node.clone();
                    }
                    None
                } else {
                    let path = node.path.clone();
                    let name = node.name.clone();
                    let idx = graph.add_node(node.clone());
                    // Pre-fix this was deferred to Phase 2 (after
                    // `drop(graph)`), creating the race window. Move
                    // it into Phase 1 — still under the same write
                    // lock as the petgraph insert.
                    self.index_map.insert(node.id.clone(), idx);
                    self.path_index.entry(path.clone()).or_default().push(idx);
                    self.name_index.entry(name).or_default().push(idx);
                    Some((node.id.clone(), path, idx))
                }
            })
            .collect();

        // Drop the graph lock now that the indexes are in sync with
        // the petgraph inserts.
        drop(graph);

        // Phase 2 (no-op): the previous parallel DashMap update moved
        // into Phase 1 to keep index updates atomic with the graph
        // write. `dash_work` is still returned for any future caller
        // that wants to do post-insert bookkeeping on the assigned
        // indices, but the inserts themselves are already done.
        let _ = dash_work;

        Ok(())
    }

    /// Replace every node recorded under `paths` with `nodes`, so a re-scan
    /// of a file is idempotent instead of additive.
    ///
    /// Without this the graph only ever grows: a symbol deleted from a file,
    /// a file deleted from the repo, or a file moved to a new path all leave
    /// their nodes behind forever. Those orphans are not merely inert — name
    /// resolution can pick one, and since it carries no live edges the caller
    /// gets a confident answer with a stale path and no callers.
    ///
    /// Atomicity: removals and insertions happen inside one graph write lock,
    /// and each path's `path_index` entry is swapped in a single operation
    /// rather than cleared and refilled. A concurrent reader therefore never
    /// observes a file with zero symbols — which matters because lain's whole
    /// premise is several agents querying while one indexes.
    ///
    /// `Namespace` nodes are never removed: their key is a directory shared by
    /// every file beneath it, so scoping them to a file would delete a module
    /// each time any one of its files was scanned.
    ///
    /// Passing a path with no corresponding entries in `nodes` deletes that
    /// path's nodes outright — the deleted-file case.
    ///
    /// Returns the number of nodes removed.
    pub fn replace_nodes_for_paths(
        &self,
        paths: &[String],
        nodes: &[GraphNode],
    ) -> Result<usize, LainError> {
        self.replace_nodes_inner(paths, nodes, false)
    }

    /// [`Self::replace_nodes_for_paths`], optionally dropping the paths'
    /// `Namespace` nodes too — for directories nothing tracked lives in
    /// any more.
    fn replace_nodes_inner(
        &self,
        paths: &[String],
        nodes: &[GraphNode],
        drop_namespaces: bool,
    ) -> Result<usize, LainError> {
        use std::collections::HashMap as StdHashMap;

        self.check_writable()?;

        // Group incoming nodes by their own path key so each path's index
        // entry can be swapped wholesale below.
        let mut by_path: StdHashMap<&str, Vec<&GraphNode>> = StdHashMap::new();
        for node in nodes {
            by_path.entry(node.path.as_str()).or_default().push(node);
        }

        let mut removed_ids: Vec<String> = Vec::new();
        let mut new_entries: Vec<(String, Vec<NodeIndex>)> = Vec::new();
        // Incoming edges that must survive the replacement.
        //
        // `remove_node` takes every incident edge with it. For the file
        // being re-scanned that is correct — its own outgoing edges are
        // rebuilt from the fresh scan. But *incoming* edges from files
        // that are NOT in this pass are collateral: an incremental
        // re-index only re-resolves refs from the files it scanned, so
        // a caller in an untouched file is never restored and its edge
        // is gone for good. Left unhandled this erodes the graph on
        // every incremental pass — the observed end state was 37 of 335
        // files whose symbols had no edges at all, and functions that
        // were demonstrably called reporting zero callers.
        //
        // Node ids are deterministic (same path + name + kind), so a
        // symbol that still exists after the re-scan comes back under
        // the same id and the edge is still meaningful. A symbol that
        // was genuinely deleted does not come back, and the edge stays
        // dropped — which is also correct.
        let replaced_paths: HashSet<&str> = paths.iter().map(|p| p.as_str()).collect();
        let mut preserved_incoming: Vec<GraphEdge> = Vec::new();
        let mut collateral_edges = 0usize;
        let mut restored_edges = 0usize;

        {
            let mut graph = self.graph.write();

            // Remove in sorted path order. `StableGraph` reuses vacated slots,
            // so the removal order decides the node indices that later
            // inserts get, and callers pass paths in hash order.
            let mut ordered_paths: Vec<&String> = paths.iter().collect();
            ordered_paths.sort_unstable();
            ordered_paths.dedup();
            for path in ordered_paths {
                // Drop the old nodes for this path, keeping Namespace nodes.
                let old = self
                    .path_index
                    .get(path)
                    .map(|r| r.value().clone())
                    .unwrap_or_default();
                let mut kept: Vec<NodeIndex> = Vec::new();
                for idx in old {
                    match graph.node_weight(idx) {
                        Some(n) if n.node_type == NodeType::Namespace && !drop_namespaces => {
                            kept.push(idx);
                        }
                        Some(n) => {
                            let id = n.id.clone();
                            let name = n.name.clone();
                            collateral_edges += graph.edges(idx).count();
                            // Capture inbound edges from files this pass
                            // is not rebuilding, before they go with the
                            // node. Sources inside `replaced_paths` are
                            // skipped: those files are being re-scanned
                            // and will re-resolve their own edges, so
                            // restoring them here would duplicate.
                            for e in graph.edges_directed(idx, Direction::Incoming) {
                                let src_is_replaced = graph
                                    .node_weight(e.source())
                                    .map(|s| replaced_paths.contains(s.path.as_str()))
                                    .unwrap_or(true);
                                if !src_is_replaced {
                                    preserved_incoming.push(e.weight().clone());
                                }
                            }
                            graph.remove_node(idx); // incident edges go with it
                                                    // Remove the stale id → index entry NOW, not
                                                    // after the replacements are inserted: node ids
                                                    // are deterministic (same path+name → same id),
                                                    // so a deferred removal wipes the *fresh* entry
                                                    // inserted below and every id-keyed lookup
                                                    // (get_edges_to, blast radius) silently returns
                                                    // empty while name-keyed lookups still work.
                            self.index_map.remove(&id);
                            // A3 — same rationale for `name_index`: a
                            // node that genuinely goes away must drop
                            // its name entry too. The replacement
                            // re-inserts under the same id (deterministic)
                            // and the same name, so the entry is rebuilt
                            // by the loop below — but a *different* node
                            // that subsequently takes this name (e.g. a
                            // re-introduced symbol with the same name in
                            // a different file) would otherwise leak an
                            // entry pointing at a vacated slot.
                            let name_now_empty =
                                if let Some(mut entry) = self.name_index.get_mut(&name) {
                                    entry.retain(|i| *i != idx);
                                    entry.is_empty()
                                } else {
                                    false
                                };
                            if name_now_empty {
                                self.name_index.remove(&name);
                            }
                            removed_ids.push(id);
                        }
                        // index pointed at a vacated slot; nothing to remove
                        None => {}
                    }
                }

                // Add this path's replacements in the same locked section.
                let mut fresh = kept;
                let mut seen_ids: HashSet<String> = HashSet::new();
                for node in by_path.get(path.as_str()).into_iter().flatten() {
                    // Two source files in the same directory emit the
                    // same `Namespace` node (deterministic id) — without
                    // a guard the second `add_node` creates an orphan
                    // petgraph entry that holds incident edges but is
                    // invisible to the id-keyed index. Keep the first.
                    if !seen_ids.insert(node.id.clone()) {
                        continue;
                    }
                    // A Namespace kept above comes back in the fresh scan
                    // under the same id. Adding it again left two nodes for
                    // one id — edges split between them, and `lain doctor`
                    // rejecting the saved graph ("graph index does not match
                    // its nodes") after every re-index. Refresh it in place.
                    if let Some(existing) = self.index_map.get(&node.id).map(|r| *r.value()) {
                        if let Some(w) = graph.node_weight_mut(existing).filter(|w| w.id == node.id)
                        {
                            *w = (*node).clone();
                            if !fresh.contains(&existing) {
                                fresh.push(existing);
                            }
                            continue;
                        }
                    }
                    let idx = graph.add_node((*node).clone());
                    self.index_map.insert(node.id.clone(), idx);
                    // A3 — mirror the id/path insertion in the
                    // `name_index`. The remove loop above already
                    // dropped the stale name entry for any node that
                    // went away under the same name, so this re-adds
                    // it cleanly; for genuinely new names it is the
                    // first insertion.
                    self.name_index
                        .entry(node.name.clone())
                        .or_default()
                        .push(idx);
                    fresh.push(idx);
                }
                new_entries.push((path.clone(), fresh));
            }

            // Swap the indexes while still holding the graph write lock.
            // Doing it after releasing the lock left a window in which
            // `path_index` still pointed at NodeIndex values already removed
            // from the graph, so a concurrent reader resolved every one of
            // them to `None` and concluded the file had no nodes at all. That
            // was observable: two tools in the same batch disagreed about
            // whether a file was in the graph. Readers that consult
            // `path_index` under the graph read lock now see the old pair or
            // the new pair, never a mix.
            // (`index_map` entries for removed ids were already dropped
            // inline above — see the removal loop for why deferring that
            // wipes freshly re-inserted entries for deterministic ids.)
            // Restore the inbound edges whose endpoints both still
            // exist. Done inside the same write lock so no reader ever
            // observes the node back without its callers.
            for edge in &preserved_incoming {
                if let (Some(s), Some(t)) = (
                    self.index_map.get(&edge.source_id).map(|r| *r.value()),
                    self.index_map.get(&edge.target_id).map(|r| *r.value()),
                ) {
                    let already = graph
                        .edges_connecting(s, t)
                        .any(|e| e.weight().edge_type == edge.edge_type);
                    if !already {
                        graph.add_edge(s, t, edge.clone());
                        restored_edges += 1;
                    }
                }
            }

            for (path, indices) in new_entries {
                if indices.is_empty() {
                    self.path_index.remove(&path);
                } else {
                    self.path_index.insert(path, indices);
                }
            }
        }

        if collateral_edges > 0 {
            tracing::debug!(
                "replace_nodes_for_paths: {} path(s), {} node(s) removed, \
                 {collateral_edges} incident edge(s) removed with them, \
                 {restored_edges} inbound edge(s) restored from unchanged files",
                paths.len(),
                removed_ids.len()
            );
        }

        Ok(removed_ids.len())
    }

    /// Remove nodes by id, with their incident edges. Companion to
    /// [`Self::replace_nodes_for_paths`] for callers that key by id rather than
    /// by file — the federated backend rewrites every node to a global id, and
    /// two repos can share a path, so path is not a usable key there.
    pub fn remove_nodes_by_ids(&self, ids: &[String]) -> Result<usize, LainError> {
        self.check_writable()?;
        let mut removed = 0usize;
        let mut cleared_paths: Vec<(String, NodeIndex)> = Vec::new();
        let mut cleared_names: Vec<(String, NodeIndex)> = Vec::new();
        {
            let mut graph = self.graph.write();
            self.log_op(wal::GraphOp::RemoveNodesByIds(ids.to_vec()))?;
            for id in ids {
                let Some(idx) = self.index_map.get(id).map(|r| *r.value()) else {
                    continue;
                };
                if let Some(node) = graph.node_weight(idx) {
                    cleared_paths.push((node.path.clone(), idx));
                    // A3 — mirror the path bookkeeping for the name
                    // index so a removed id doesn't leave a name
                    // entry pointing at a vacated slot.
                    cleared_names.push((node.name.clone(), idx));
                }
                if graph.remove_node(idx).is_some() {
                    removed += 1;
                }
            }
        }
        for id in ids {
            self.index_map.remove(id);
        }
        // Keep path_index consistent with the graph, or later lookups resolve
        // through a vacated slot.
        for (path, idx) in cleared_paths {
            let now_empty = if let Some(mut entry) = self.path_index.get_mut(&path) {
                entry.retain(|i| *i != idx);
                entry.is_empty()
            } else {
                false
            };
            if now_empty {
                self.path_index.remove(&path);
            }
        }
        // A3 — same cleanup for name_index.
        for (name, idx) in cleared_names {
            let now_empty = if let Some(mut entry) = self.name_index.get_mut(&name) {
                entry.retain(|i| *i != idx);
                entry.is_empty()
            } else {
                false
            };
            if now_empty {
                self.name_index.remove(&name);
            }
        }
        Ok(removed)
    }

    /// Remove edges matching any of the given `(source_id, target_id, edge_type)`
    /// triples. Endpoints are left intact — only the edges themselves go.
    ///
    /// Companion to [`Self::remove_nodes_by_ids`] for callers that need to
    /// retract edges whose endpoints are still live. The federation's
    /// `project_edges` uses it to reconcile: when a per-repo DB drops a
    /// `Calls` edge but the caller and callee are still indexed, the
    /// federated edge would otherwise persist until the node itself went
    /// away. Returning the number actually removed (vs. requested) lets
    /// callers tell "no-op" apart from "the stale edge was already gone".
    pub fn remove_edges(&self, edges: &[GraphEdge]) -> Result<usize, LainError> {
        self.check_writable()?;

        // B5 (2026-10-04): append a single batched
        // `GraphOp::RemoveEdges` op to the WAL before mutating
        // in-memory. The whole batch is one frame; replay
        // reconstructs it atomically.
        let endpoints: Vec<(String, String, EdgeType)> = edges
            .iter()
            .map(|e| {
                (
                    e.source_id.clone(),
                    e.target_id.clone(),
                    e.edge_type.clone(),
                )
            })
            .collect();
        let mut removed = 0usize;
        {
            let mut graph = self.graph.write();
            self.log_op(wal::GraphOp::RemoveEdges {
                endpoints: endpoints.clone(),
            })?;
            let targets: std::collections::HashSet<(String, String, EdgeType)> =
                endpoints.into_iter().collect();
            // Collect first, mutate after: `remove_edge` invalidates the
            // edge-index iterator (`edges_directed` / `edges_connecting`)
            // the moment a removal lands.
            let mut to_remove: Vec<petgraph::stable_graph::EdgeIndex> = Vec::new();
            for edge in graph.edge_references() {
                let w = edge.weight();
                if targets.contains(&(
                    w.source_id.clone(),
                    w.target_id.clone(),
                    w.edge_type.clone(),
                )) {
                    to_remove.push(edge.id());
                }
            }
            for eid in to_remove {
                if graph.remove_edge(eid).is_some() {
                    removed += 1;
                }
            }
        }
        Ok(removed)
    }

    /// Replace the per-sensor output for `owner`: drop every node the
    /// same `owner` previously emitted, then insert `nodes` and
    /// `edges` (§6.1).
    ///
    /// `run_all` rescans the whole repo on every index, but plain
    /// upserts left nodes for deleted routes and calls behind
    /// (upsert can only overwrite a node it sees again). Removing
    /// every node the owner previously emitted first means a route
    /// deleted from source is gone after the rescan — the stale
    /// `HttpRoute` problem 0.8 had.
    ///
    /// `SensorOwner` is derived from a node's `node_type` and
    /// `contract` variant: `HttpRoute + Code origin` → http_sensor,
    /// `HttpRoute + OpenApi origin` (and `Schema` / `Field`) →
    /// openapi_sensor, `HttpClientCall` → http_client_sensor,
    /// `FieldRef` → field_access_sensor. Pre-schema-v3 nodes that
    /// carry no `contract` cannot be assigned an owner and are left
    /// alone — the §6.1 fix only governs sensor-owned nodes.
    ///
    /// `EntryPointSensor` is special: it clears every `GraphNode.entry`
    /// field up front, then re-inserts its own set with the entries
    /// re-applied.
    ///
    /// Returns the number of nodes removed.
    pub fn replace_sensor_output(
        &self,
        owner: SensorOwner,
        nodes: &[GraphNode],
        edges: &[GraphEdge],
    ) -> Result<usize, LainError> {
        self.check_writable()?;

        let owner_for = |n: &GraphNode| sensor_owner_of(n);

        let removed: usize = {
            let mut graph = self.graph.write();

            // 1. Collect ids of every node currently in the graph
            //    that belongs to this owner.
            let stale_ids: Vec<String> = graph
                .node_references()
                .filter_map(|(_, n)| {
                    let o = owner_for(n);
                    if o == Some(owner) {
                        Some(n.id.clone())
                    } else {
                        None
                    }
                })
                .collect();

            // 2. Remove them (and their incident edges).
            let mut removed_ids: Vec<String> = Vec::new();
            for id in &stale_ids {
                if let Some(idx) = self.index_map.get(id).map(|r| *r.value()) {
                    if let Some(node) = graph.node_weight(idx) {
                        let name = node.name.clone();
                        let path = node.path.clone();
                        if graph.remove_node(idx).is_some() {
                            self.index_map.remove(id);
                            let name_empty = self
                                .name_index
                                .get_mut(&name)
                                .map(|mut e| {
                                    e.retain(|i| *i != idx);
                                    e.is_empty()
                                })
                                .unwrap_or(false);
                            if name_empty {
                                self.name_index.remove(&name);
                            }
                            let path_empty = self
                                .path_index
                                .get_mut(&path)
                                .map(|mut e| {
                                    e.retain(|i| *i != idx);
                                    e.is_empty()
                                })
                                .unwrap_or(false);
                            if path_empty {
                                self.path_index.remove(&path);
                            }
                            removed_ids.push(id.clone());
                        }
                    }
                }
            }

            // 3. Special case: EntryPointSensor wipes `entry` on
            //    every node before re-applying its own.
            if matches!(owner, SensorOwner::EntryPointSensor) {
                for n in graph.node_weights_mut() {
                    n.entry = None;
                }
            }
            if !removed_ids.is_empty() {
                self.log_op(wal::GraphOp::RemoveNodesByIds(removed_ids.clone()))?;
            }
            removed_ids.len()
        };

        // 4. Insert the new nodes and edges (uses the existing
        //    batch insert; edges whose endpoints aren't present are
        //    dropped — same contract as `insert_edges_batch`).
        if !nodes.is_empty() {
            self.insert_nodes_batch(nodes)?;
        }
        if !edges.is_empty() {
            self.insert_edges_batch(edges)?;
        }

        Ok(removed)
    }

    /// How current the graph is for `path` (a graph key, i.e. workspace-relative).
    ///
    /// Uses `last_lsp_sync`, the wall-clock second at which the scan read the
    /// file, which every node already carries — so this needs no extra state.
    /// A file whose mtime is newer than that was edited after being scanned.
    ///
    /// Both sides are whole seconds, so an edit landing in the same second as
    /// the scan reads as `Fresh`. That is an acceptable miss for a hint.
    pub fn freshness(&self, workspace: &Path, path: &str) -> Freshness {
        // Hold the graph lock across the `path_index` read: the writer updates
        // both under this same lock, so this observes a consistent pair rather
        // than an index that has outlived the nodes it points at.
        let last_scan = {
            let graph = self.graph.read();
            let Some(indices) = self.path_index.get(path).map(|r| r.value().clone()) else {
                return Freshness::Absent;
            };
            indices
                .iter()
                .filter_map(|idx| graph.node_weight(*idx))
                .filter_map(|n| n.last_lsp_sync)
                .max()
        };
        let Some(last_scan) = last_scan else {
            return Freshness::Absent;
        };

        let resolved = if Path::new(path).is_absolute() {
            PathBuf::from(path)
        } else {
            workspace.join(path)
        };
        let Ok(mtime) = std::fs::metadata(&resolved).and_then(|m| m.modified()) else {
            // Gone from disk. The orphan sweep reclaims it on the next complete
            // pass; until then say nothing rather than guess.
            return Freshness::Fresh;
        };
        let mtime_secs = crate::server::time::unix_secs(mtime);

        if mtime_secs > last_scan {
            Freshness::Dirty {
                modified_ago: std::time::SystemTime::now()
                    .duration_since(mtime)
                    .unwrap_or_default(),
            }
        } else {
            Freshness::Fresh
        }
    }

    /// Drop every node whose file is no longer tracked, and report how many.
    ///
    /// This is a net, not the mechanism: per-file replacement during a scan and
    /// explicit handling of git-reported deletions are what keep the graph
    /// honest. The sweep catches what those miss (a file removed outside git's
    /// view, an interrupted earlier run) and clears any backlog inherited from
    /// builds that never deleted anything.
    ///
    /// `tracked` must be built with [`graph_path`], the same helper the scanner
    /// mints node paths with. That is the actual safety property here, and it
    /// cannot be replaced by a check: `git.get_all_tracked_files` returns
    /// absolute paths, and comparing those against relative node keys does not
    /// look like an error — it looks like every node being an orphan, and the
    /// sweep would delete the entire graph. Routing both sides through one
    /// helper makes the mismatch unrepresentable.
    ///
    /// A successfully enumerated empty tracked set removes all obsolete nodes.
    /// Skip the sweep if Git enumeration failed or the tracked set is partial.
    /// Deliberately has no "refuses to delete more than N%" tripwire: the first
    /// sweep against a graph built by an older lain legitimately drops about
    /// half of it, so a ratio guard would block exactly the cleanup wanted.
    pub fn prune_orphans(&self, tracked: &HashSet<String>) -> Result<usize, LainError> {
        self.check_writable()?;

        // Iterate the per-path index rather than every node: distinct paths are
        // a fraction of node count, and each stale one drops as a whole bucket.
        // Sorted: the map's iteration order is per-process random, and the
        // removal order decides which node slots later inserts reuse.
        let mut stale: Vec<String> = self
            .path_index
            .iter()
            .map(|r| r.key().clone())
            .filter(|key| !tracked.contains(key))
            .collect();
        stale.sort_unstable();

        // Directories that still hold a tracked file: their Namespace nodes
        // stay. Any other stale key is a deleted file or an emptied
        // directory, whose folder node would otherwise live forever.
        let mut live_dirs: HashSet<&str> = HashSet::new();
        for file in tracked {
            let mut dir = file.as_str();
            while let Some(i) = dir.rfind('/') {
                dir = &dir[..i];
                if !live_dirs.insert(dir) {
                    break;
                }
            }
        }

        let mut removed = 0usize;
        for key in stale {
            let emptied = !live_dirs.contains(key.as_str());
            removed += self.replace_nodes_inner(&[key], &[], emptied)?;
        }
        Ok(removed)
    }

    pub fn upsert_nodes_batch(&self, new_nodes: Vec<GraphNode>) -> Result<(), LainError> {
        self.insert_nodes_batch(&new_nodes)
    }

    pub fn insert_edge(&self, edge: &GraphEdge) -> Result<(), LainError> {
        self.check_writable()?;
        let mut graph = self.graph.write();

        let source_idx = self
            .index_map
            .get(&edge.source_id)
            .map(|r| *r.value())
            .ok_or_else(|| {
                LainError::NotFound(format!("Source node {} not found", edge.source_id))
            })?;
        let target_idx = self
            .index_map
            .get(&edge.target_id)
            .map(|r| *r.value())
            .ok_or_else(|| {
                LainError::NotFound(format!("Target node {} not found", edge.target_id))
            })?;

        self.log_op(wal::GraphOp::UpsertEdge(edge.clone()))?;
        graph.add_edge(source_idx, target_idx, edge.clone());
        Ok(())
    }

    /// Insert a batch of edges, skipping any whose endpoints aren't in
    /// the graph. Returns the number that were **dropped**.
    ///
    /// The skip itself is necessary — an edge to a node that no longer
    /// exists can't be added — but it used to be silent, and that
    /// silence hid a real defect: in one production graph, 37 of 335
    /// files had symbols with no `Contains` edge from their own file
    /// node, so their symbols were orphaned and every structural query
    /// about them came back empty. Nothing logged it, no counter
    /// recorded it, and the graph reported itself healthy.
    ///
    /// Callers should log a non-zero return. An indexing pass that
    /// drops edges produced a graph that does not describe the code.
    ///
    /// Cross-repo edges (wishlist #13): an edge whose source IS in the
    /// local index but whose target is not (the resolve phase consulted
    /// the federation's `CrossRepoResolver` and got back a global id)
    /// cannot be added to the local petgraph. Stash it in
    /// [`Self::pending_external_edges`] so the federation's `project_repo`
    /// can drain it via [`Self::take_pending_external_edges`] and emit
    /// it to the federated backend, where the target's global id is
    /// already valid. An edge whose source is also missing is a true
    /// orphan (no caller to attach to) and is counted in the dropped
    /// return — same behavior as before this change, kept so the
    /// `label` warning still reports the genuinely broken case.
    /// Attach an embedding to the node `id` if it still exists. Returns
    /// whether it did.
    ///
    /// The background embedding pass computes for milliseconds per node
    /// while re-indexes run; writing back the copy it read (`upsert_node`)
    /// resurrected nodes a re-index had deleted in the meantime, and
    /// overwrote fields a re-index had refreshed.
    pub fn set_embedding(&self, id: &str, embedding: String) -> Result<bool, LainError> {
        self.check_writable()?;
        let mut graph = self.graph.write();
        let Some(idx) = self.index_map.get(id).map(|r| *r.value()) else {
            return Ok(false);
        };
        match graph.node_weight_mut(idx).filter(|n| n.id == id) {
            Some(node) => {
                node.embedding = Some(embedding);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    pub fn insert_edges_batch(&self, new_edges: &[GraphEdge]) -> Result<usize, LainError> {
        self.check_writable()?;
        let mut graph = self.graph.write();
        // Log only the edges this call will actually add (both endpoints
        // local). Logging every edge, including the ones dropped below, made
        // replay hit "node not found" and fail the whole load.
        let wal_ops: Vec<wal::GraphOp> = new_edges
            .iter()
            .filter(|e| {
                self.index_map.get(&e.source_id).is_some()
                    && self.index_map.get(&e.target_id).is_some()
            })
            .map(|e| wal::GraphOp::UpsertEdge(e.clone()))
            .collect();
        self.log_ops(&wal_ops)?;
        let mut external = self.pending_external_edges.lock();

        let mut dropped = 0usize;
        for edge in new_edges {
            let source_local = self.index_map.get(&edge.source_id).is_some();
            let target_local = self.index_map.get(&edge.target_id).is_some();
            match (source_local, target_local) {
                (true, true) => {
                    let s = self
                        .index_map
                        .get(&edge.source_id)
                        .map(|r| *r.value())
                        .unwrap();
                    let t = self
                        .index_map
                        .get(&edge.target_id)
                        .map(|r| *r.value())
                        .unwrap();
                    // One edge per `same_edge_identity`: pair-scope for
                    // most types (re-inserting an existing edge — every
                    // incremental pass re-emits the folder `Contains`
                    // edges it keeps, and re-resolving unchanged callers
                    // re-emits their calls — piled up duplicates that
                    // inflated every count), plus `site` for the
                    // per-SITE `Produces`/`Consumes` legs so a second
                    // site's `SourceSite` is not silently dropped.
                    let exists = graph
                        .edges_connecting(s, t)
                        .any(|e| same_edge_identity(e.weight(), edge));
                    if !exists {
                        graph.add_edge(s, t, edge.clone());
                    }
                }
                (true, false) => {
                    // Caller exists locally, callee lives in another
                    // repo. Hold the edge for the federation's
                    // `project_repo` to drain.
                    external.push(edge.clone());
                }
                (false, _) => {
                    // Truly orphan — neither endpoint is local.
                    // `insert_edges_reporting` warns about these.
                    dropped += 1;
                }
            }
        }
        Ok(dropped)
    }

    /// Drain every edge the resolve phase stashed because its target
    /// lives outside the local repo (wishlist #13). The federation's
    /// `project_repo` calls this after the regular intra-repo edge
    /// pass: each drained edge has `source_id` rewritten through the
    /// per-repo `local_to_global` map and `target_id` passed through
    /// unchanged because it is already in global form
    /// (`repo_id:Kind:path:name`). Returns the drained vec; calling it
    /// twice in a row returns an empty vec the second time.
    pub fn take_pending_external_edges(&self) -> Vec<GraphEdge> {
        std::mem::take(&mut *self.pending_external_edges.lock())
    }

    /// Insert an edge idempotently per `same_edge_identity` (pair +
    /// type for most edges, plus `site` for the per-SITE
    /// `Produces`/`Consumes` legs). `project_repo` runs on every
    /// add_repo / reload / watcher-triggered index, so without dedup
    /// the federation backend accumulates N copies of each edge over
    /// the lifetime of the server (observed: `total_edges` = 127k
    /// instead of the per-repo 15k on the lain repo itself). WAL
    /// replay routes `UpsertEdge` through here, so this predicate is
    /// deliberately the same one `insert_edges_batch` uses.
    pub fn upsert_edge(&self, edge: GraphEdge) -> Result<(), LainError> {
        let graph = self.graph.read();
        let source_idx = self.index_map.get(&edge.source_id).map(|r| *r.value());
        let target_idx = self.index_map.get(&edge.target_id).map(|r| *r.value());
        if let (Some(s), Some(t)) = (source_idx, target_idx) {
            if graph
                .edges_connecting(s, t)
                .any(|e| same_edge_identity(e.weight(), &edge))
            {
                return Ok(());
            }
        }
        drop(graph);
        // B5 (2026-10-04): write-ahead log. `insert_edge` is
        // the actual mutator; the WAL append happens there
        // too, but `upsert_edge` short-circuits above when the
        // edge already exists, so we only append on the
        // insert path.
        self.insert_edge(&edge)
    }

    /// Bulk idempotent edge upsert with strict endpoint validation
    /// (returns `LainError::NotFound` if any endpoint is missing,
    /// matching [`Self::upsert_edge`]). Acquires the graph write lock
    /// and appends to the WAL once for the whole batch instead of once
    /// per edge.
    pub fn upsert_edges_batch_strict(&self, edges: &[GraphEdge]) -> Result<(), LainError> {
        self.check_writable()?;
        if edges.is_empty() {
            return Ok(());
        }
        let mut graph = self.graph.write();
        let mut resolved: Vec<(NodeIndex, NodeIndex, &GraphEdge)> = Vec::with_capacity(edges.len());
        for edge in edges {
            let source_idx = self
                .index_map
                .get(&edge.source_id)
                .map(|r| *r.value())
                .ok_or_else(|| {
                    LainError::NotFound(format!("Source node {} not found", edge.source_id))
                })?;
            let target_idx = self
                .index_map
                .get(&edge.target_id)
                .map(|r| *r.value())
                .ok_or_else(|| {
                    LainError::NotFound(format!("Target node {} not found", edge.target_id))
                })?;
            resolved.push((source_idx, target_idx, edge));
        }

        let mut to_insert: Vec<(NodeIndex, NodeIndex, GraphEdge)> = Vec::new();
        let mut batch_seen: HashSet<(
            EdgeType,
            String,
            String,
            Option<crate::federation::contracts::model::SourceSite>,
        )> = HashSet::with_capacity(resolved.len());
        for (s, t, edge) in resolved {
            let key = edge_identity_key(edge);
            if !batch_seen.insert(key) {
                continue;
            }
            let exists = graph
                .edges_connecting(s, t)
                .any(|e| same_edge_identity(e.weight(), edge));
            if !exists {
                to_insert.push((s, t, edge.clone()));
            }
        }

        if !to_insert.is_empty() {
            let wal_ops: Vec<wal::GraphOp> = to_insert
                .iter()
                .map(|(_, _, e)| wal::GraphOp::UpsertEdge(e.clone()))
                .collect();
            self.log_ops(&wal_ops)?;
            for (s, t, edge) in to_insert {
                graph.add_edge(s, t, edge);
            }
        }
        Ok(())
    }

    /// O(1) existence check via `index_map` without cloning `GraphNode`.
    pub fn has_node(&self, id: &str) -> bool {
        self.index_map.contains_key(id)
    }

    /// Store or update the cached `StaticFileRef`s for this repo so
    /// `relink_cross_repo` can resolve cross-repo calls without
    /// re-parsing every tracked file with tree-sitter.
    pub(crate) fn set_cached_static_refs(
        &self,
        refs: Vec<crate::server::ingest::scan::StaticFileRef>,
    ) {
        *self.cached_static_refs.lock() = Some(refs);
    }

    /// Update the cached `StaticFileRef`s for `rescanned_paths` (if a
    /// cache is already present), replacing entries from those paths
    /// with `new_refs` and pruning paths not in `tracked_paths`.
    pub(crate) fn update_cached_static_refs(
        &self,
        rescanned_paths: &HashSet<String>,
        tracked_paths: &HashSet<String>,
        new_refs: &[crate::server::ingest::scan::StaticFileRef],
    ) {
        let mut guard = self.cached_static_refs.lock();
        if let Some(ref mut cached) = *guard {
            cached.retain(|r| {
                tracked_paths.contains(&r.file_path) && !rescanned_paths.contains(&r.file_path)
            });
            cached.extend(new_refs.iter().cloned());
        }
    }

    /// Check availability without cloning the reference list.
    pub(crate) fn has_cached_static_refs(&self) -> bool {
        self.cached_static_refs.lock().is_some()
    }

    /// Return a snapshot of the cached `StaticFileRef`s if available.
    pub(crate) fn get_cached_static_refs(
        &self,
    ) -> Option<Vec<crate::server::ingest::scan::StaticFileRef>> {
        self.cached_static_refs.lock().clone()
    }

    pub fn get_node(&self, id: &str) -> Result<Option<GraphNode>, LainError> {
        let graph = self.graph.read();

        Ok(self
            .index_map
            .get(id)
            .and_then(|r| graph.node_weight(*r.value()).cloned()))
    }

    pub fn get_node_by_id(&self, id: &str) -> Result<Option<GraphNode>, LainError> {
        self.get_node(id)
    }

    /// A5 — hand out a read guard on the underlying `StableGraph` so
    /// callers that already hold a `NodeIndex` (e.g. from
    /// `find_indices_by_name`) can resolve it to a node weight
    /// without going back through the id-keyed `index_map`. The guard
    /// is released when the caller's scope exits; concurrent writers
    /// block until then.
    ///
    /// Read-only callers in the indexing pipeline prefer this over
    /// `get_node`/`get_node_by_id` because it avoids the extra
    /// `DashMap` lookup — the resolver already has the index.
    pub fn graph_ref_for_read(
        &self,
    ) -> parking_lot::RwLockReadGuard<'_, StableGraph<GraphNode, GraphEdge>> {
        self.graph.read()
    }

    pub fn traverse(
        &self,
        start: &str,
        edge_type: EdgeType,
        depth: std::ops::Range<u32>,
        direction: Direction,
    ) -> Result<Vec<GraphNode>, LainError> {
        let graph = self.graph.read();
        let Some(start_idx) = self.index_map.get(start).map(|r| *r.value()) else {
            return Ok(Vec::new());
        };
        let min_depth = depth.start;
        let max_depth = depth.end;
        if min_depth > max_depth {
            return Ok(Vec::new());
        }

        let mut visited = HashSet::from([start_idx]);
        let mut queue = VecDeque::from([(start_idx, 0)]);
        let mut result = Vec::new();
        while let Some((current, current_depth)) = queue.pop_front() {
            if current_depth >= max_depth {
                continue;
            }
            for graph_edge in graph.edges_directed(current, direction) {
                if graph_edge.weight().edge_type != edge_type {
                    continue;
                }
                // The "other end" of an edge relative to `current`:
                //   - Outgoing: edges are `current → other`; other end
                //     is `.target()`.
                //   - Incoming: edges are `other → current`; other end
                //     is `.source()`. (`.target()` is `current` itself
                //     in that case, which would loop us back to where
                //     we started.)
                let next = match direction {
                    petgraph::Direction::Outgoing => graph_edge.target(),
                    petgraph::Direction::Incoming => graph_edge.source(),
                };
                if !visited.insert(next) {
                    continue;
                }
                let next_depth = current_depth + 1;
                if let Some(node) = graph.node_weight(next).cloned() {
                    if next_depth >= min_depth {
                        result.push(node);
                    }
                    queue.push_back((next, next_depth));
                }
            }
        }
        Ok(result)
    }

    pub fn find_path(&self, from: &str, to: &str) -> Result<Vec<GraphNode>, LainError> {
        let graph = self.graph.read();
        let (Some(from_idx), Some(to_idx)) = (
            self.index_map.get(from).map(|r| *r.value()),
            self.index_map.get(to).map(|r| *r.value()),
        ) else {
            return Ok(Vec::new());
        };
        let mut parents = HashMap::from([(from_idx, None)]);
        let mut queue = VecDeque::from([from_idx]);
        while let Some(current) = queue.pop_front() {
            if current == to_idx {
                break;
            }
            for graph_edge in graph.edges_directed(current, Direction::Outgoing) {
                let next = graph_edge.target();
                if let std::collections::hash_map::Entry::Vacant(e) = parents.entry(next) {
                    e.insert(Some(current));
                    queue.push_back(next);
                }
            }
        }
        if !parents.contains_key(&to_idx) {
            return Ok(Vec::new());
        }
        let mut indices = Vec::new();
        let mut current = Some(to_idx);
        while let Some(idx) = current {
            indices.push(idx);
            current = parents[&idx];
        }
        indices.reverse();
        Ok(indices
            .into_iter()
            .filter_map(|idx| graph.node_weight(idx).cloned())
            .collect())
    }

    pub fn subgraph_around(
        &self,
        center: &str,
        radius: u32,
    ) -> Result<Vec<(GraphNode, Vec<GraphEdge>)>, LainError> {
        let graph = self.graph.read();
        let Some(center_idx) = self.index_map.get(center).map(|r| *r.value()) else {
            return Ok(Vec::new());
        };
        let mut visited = HashSet::from([center_idx]);
        let mut queue = VecDeque::from([(center_idx, 0)]);
        let mut indices = Vec::new();
        while let Some((current, current_depth)) = queue.pop_front() {
            indices.push(current);
            if current_depth >= radius {
                continue;
            }
            for graph_edge in graph.edges_directed(current, Direction::Outgoing) {
                let next = graph_edge.target();
                if visited.insert(next) {
                    queue.push_back((next, current_depth + 1));
                }
            }
        }
        let selected: HashSet<_> = indices.iter().copied().collect();
        Ok(indices
            .into_iter()
            .filter_map(|idx| {
                let node = graph.node_weight(idx).cloned()?;
                let edges = graph
                    .edges_directed(idx, Direction::Outgoing)
                    .filter(|e| selected.contains(&e.target()))
                    .map(|e| e.weight().clone())
                    .collect();
                Some((node, edges))
            })
            .collect())
    }

    pub fn node_count(&self) -> usize {
        self.graph.read().node_count()
    }

    pub fn edge_count(&self) -> usize {
        self.graph.read().edge_count()
    }

    pub fn get_nodes_by_type(&self, node_type: NodeType) -> Result<Vec<GraphNode>, LainError> {
        let graph = self.graph.read();
        Ok(graph
            .node_weights()
            .filter(|n| n.node_type == node_type)
            .cloned()
            .collect())
    }

    /// Get nodes matching any of the given node types in a single graph traversal
    pub fn get_nodes_by_types(&self, node_types: &[NodeType]) -> Result<Vec<GraphNode>, LainError> {
        let graph = self.graph.read();
        Ok(graph
            .node_weights()
            .filter(|n| node_types.contains(&n.node_type))
            .cloned()
            .collect())
    }

    pub fn get_all_nodes(&self) -> Vec<GraphNode> {
        let graph = self.graph.read();
        graph.node_weights().cloned().collect()
    }

    pub fn all_nodes(&self) -> Vec<GraphNode> {
        let graph = self.graph.read();
        graph
            .node_references()
            .map(|(_, node)| node.clone())
            .collect()
    }

    /// Clones only the nodes whose type is in `types`. Filters under the
    /// read lock so callers that discard most nodes don't pay for them.
    pub fn nodes_of_types(&self, types: &[NodeType]) -> Vec<GraphNode> {
        let graph = self.graph.read();
        graph
            .node_references()
            .filter(|(_, node)| types.contains(&node.node_type))
            .map(|(_, node)| node.clone())
            .collect()
    }

    pub fn all_edges(&self) -> Vec<GraphEdge> {
        let graph = self.graph.read();
        graph.edge_weights().cloned().collect()
    }

    pub fn assert_well_formed(&self) {
        let ids: std::collections::BTreeSet<String> = self
            .get_all_nodes()
            .into_iter()
            .map(|node| node.id)
            .collect();
        for edge in self.all_edges() {
            assert!(
                ids.contains(&edge.source_id) && ids.contains(&edge.target_id),
                "dangling edge: {edge:?}"
            );
        }
    }

    /// One node with this name, chosen deterministically.
    ///
    /// This used to be `node_weights().find(...)` — petgraph iteration
    /// order, which is neither meaningful nor stable across reindexes.
    /// With eleven `fn parse` definitions in this repo, two calls could
    /// legitimately answer about two different functions, which is how
    /// `find_anchors` and `get_anchor_score` ended up reporting
    /// different scores "for `parse`". Sorting by (path, id) at least
    /// makes the choice repeatable; [`Self::find_all_nodes_by_name`]
    /// is what callers should use when they need to know a name was
    /// ambiguous at all.
    pub fn find_node_by_name(&self, name: &str) -> Option<GraphNode> {
        self.find_all_nodes_by_name(name).into_iter().next()
    }

    /// Every node with this name, sorted by (path, id) so the order is
    /// stable across reindexes.
    pub fn find_all_nodes_by_name(&self, name: &str) -> Vec<GraphNode> {
        // A3 — route through `name_index` instead of a full
        // `node_weights()` scan. The index returns the `NodeIndex`
        // values for the name; we still clone the node weights and
        // sort them so the output order matches the previous contract.
        let graph = self.graph.read();
        let mut hits: Vec<GraphNode> = self
            .name_index
            .get(name)
            .map(|indices| {
                indices
                    .iter()
                    .filter_map(|idx| graph.node_weight(*idx).cloned())
                    .collect()
            })
            .unwrap_or_default();
        hits.retain(|node| self.in_symbol_repo_scope(node));
        hits.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.id.cmp(&b.id)));
        hits
    }

    /// A3 — snapshot of the `NodeIndex` values for `name`. Used by the
    /// indexing resolve phase to look up name-keyed refs without cloning
    /// every node in the graph. Returns an empty vec if the name has
    /// no entries — same contract as the previous `get_all_nodes()`
    /// filter.
    pub fn find_indices_by_name(&self, name: &str) -> Vec<NodeIndex> {
        self.name_index
            .get(name)
            .map(|indices| indices.value().clone())
            .unwrap_or_default()
    }

    pub fn find_node_by_path(&self, path: &str) -> Option<GraphNode> {
        // A4: route through `path_index` instead of a full `node_weights()`
        // scan. `has_node_at_path` already does this; the only difference
        // here is what we return. Falls back to None when the path has no
        // entries in the index — same contract as the linear scan.
        let graph = self.graph.read();
        self.path_index.get(path).and_then(|indices| {
            indices
                .iter()
                .filter_map(|idx| graph.node_weight(*idx).cloned())
                .find(|node| self.in_symbol_repo_scope(node))
        })
    }

    /// O(1) existence check via `path_index`, for callers that only need
    /// to know "is there anything here" (e.g. `RepoIndex::sync_overlay`'s
    /// staleness sweep, called once per stale path every cycle) rather
    /// than the node itself — `find_node_by_path` does a full
    /// `node_weights()` scan for that.
    pub fn has_node_at_path(&self, path: &str) -> bool {
        self.path_index.get(path).is_some_and(|v| !v.is_empty())
    }

    /// Return all nodes recorded under `path` via `path_index` (O(1)
    /// lookup in the number of files instead of scanning all nodes in
    /// the graph).
    pub fn get_nodes_in_path(&self, path: &str) -> Vec<GraphNode> {
        let graph = self.graph.read();
        self.path_index
            .get(path)
            .map(|indices| {
                indices
                    .iter()
                    .filter_map(|&idx| graph.node_weight(idx).cloned())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Query nodes with optional filters (used by query executor)
    pub fn query_nodes(
        &self,
        type_selector: Option<&crate::query::spec::TypeSelector>,
        name_selector: Option<&crate::query::spec::NameSelector>,
        label_selector: Option<&crate::query::spec::LabelSelector>,
        path_filter: Option<&str>,
    ) -> Vec<GraphNode> {
        let graph = self.graph.read();
        graph
            .node_weights()
            .filter(|node| self.in_symbol_repo_scope(node))
            .filter(|n| {
                // Type filter
                if let Some(sel) = type_selector {
                    let node_type_str = n.node_type.to_string();
                    if !sel.matches(&node_type_str) {
                        return false;
                    }
                }
                // Name filter
                if let Some(sel) = name_selector {
                    if !sel.matches(&n.name) {
                        return false;
                    }
                }
                // Label filter. Matches the node's query label —
                // `deprecated` when `is_deprecated` is set, else whatever
                // attribute-derived label it carries (`test`, …). It used
                // to see only the `deprecated` flag, so a `find` by any
                // other label answered `count: 0` on a graph full of
                // matching nodes.
                if let Some(sel) = label_selector {
                    if !sel.matches(n.query_label()) {
                        return false;
                    }
                }
                // Path filter
                if let Some(path) = path_filter {
                    if !n.path.contains(path) {
                        return false;
                    }
                }
                true
            })
            .cloned()
            .collect()
    }

    /// Get neighbors of a node by ID
    pub fn get_neighbors(
        &self,
        node_id: &str,
        direction: Direction,
    ) -> Vec<(GraphNode, GraphEdge)> {
        let graph = self.graph.read();

        let Some(idx) = self.index_map.get(node_id).map(|r| *r.value()) else {
            return Vec::new();
        };

        graph
            .edges_directed(idx, direction)
            .filter_map(|e| {
                let neighbor_idx = match direction {
                    Direction::Incoming => e.source(),
                    Direction::Outgoing => e.target(),
                };
                graph
                    .node_weight(neighbor_idx)
                    .cloned()
                    .map(|neighbor| (neighbor, e.weight().clone()))
            })
            .collect()
    }

    /// BFS traverse from a node ID following outgoing edges with depth tracking.
    /// Returns (neighbor_node, edge, depth) tuples.
    pub fn bfs_from(&self, start_id: &str, max_depth: u32) -> Vec<(GraphNode, GraphEdge, u32)> {
        let graph = self.graph.read();

        let Some(start_idx) = self.index_map.get(start_id).map(|r| *r.value()) else {
            return Vec::new();
        };

        let mut results = Vec::new();
        let mut visited = HashSet::new();
        let mut queue: VecDeque<(NodeIndex, u32)> = VecDeque::new();
        queue.push_back((start_idx, 0));

        while let Some((current_idx, depth)) = queue.pop_front() {
            if depth >= max_depth {
                continue;
            }

            for edge in graph.edges_directed(current_idx, Direction::Outgoing) {
                let neighbor_idx = edge.target();
                if visited.contains(&neighbor_idx) {
                    continue;
                }
                visited.insert(neighbor_idx);

                if let Some(neighbor) = graph.node_weight(neighbor_idx).cloned() {
                    results.push((neighbor, edge.weight().clone(), depth + 1));
                    queue.push_back((neighbor_idx, depth + 1));
                }
            }
        }

        results
    }

    pub fn get_edges_from(&self, source_id: &str) -> Result<Vec<GraphEdge>, LainError> {
        let graph = self.graph.read();

        let Some(idx) = self.index_map.get(source_id).map(|r| *r.value()) else {
            return Ok(Vec::new());
        };

        Ok(graph
            .edges_directed(idx, Direction::Outgoing)
            .map(|e| e.weight().clone())
            .collect())
    }

    pub fn get_edges_to(&self, target_id: &str) -> Result<Vec<GraphEdge>, LainError> {
        let graph = self.graph.read();

        let Some(idx) = self.index_map.get(target_id).map(|r| *r.value()) else {
            return Ok(Vec::new());
        };

        Ok(graph
            .edges_directed(idx, Direction::Incoming)
            .map(|e| e.weight().clone())
            .collect())
    }

    pub fn calculate_anchor_scores(&self) -> Result<(), LainError> {
        self.check_writable()?;
        // A6 — split into a read-only compute phase (no graph write
        // lock; runs `par_iter` over nodes for free parallelism on the
        // hot Pass-1 walk) and a write phase (one lock, applies
        // scores). The graph is read-only during the compute phase;
        // the indexing pipeline is the single writer, so the invariant
        // holds.
        //
        // The function's contract is unchanged: scores end up on the
        // node weights, the top symbol normalizes to 100.0, anchor
        // semantics (Calls-only, test-path filtered, log2(1+calls_out),
        // dead-function baseline) are preserved verbatim.
        let (raws, max_raw) = self.compute_anchor_raws()?;
        self.write_anchor_scores(&raws, max_raw)?;
        Ok(())
    }

    /// A6 — compute the raw hub score for every node and the
    /// corpus-wide max. Read-only: takes no write lock, parallel over
    /// node indices via rayon. The two-pass design (compute max,
    /// normalize) requires the full raws Vec plus the max; both come
    /// out of this single pass because the max is just a fold over
    /// the per-node raws.
    ///
    /// Hub semantics preserved from the previous inline version:
    ///
    ///   raw = calls_in * log2(1 + calls_out) * size_factor
    ///   size_factor = min(1, body_lines / 8)
    ///
    /// Test-path symbols and edges with test-path endpoints are
    /// excluded. Functions with zero callers get a half-strength
    /// baseline (`size_factor * 0.5`) so dead code stays visible
    /// without outranking anything that has at least one caller.
    /// Pinned by `anchor_hub_tests::*`.
    fn compute_anchor_raws(&self) -> Result<(Vec<(NodeIndex, f32)>, f32), LainError> {
        use rayon::prelude::*;

        let graph = self.graph.read();
        let indices: Vec<NodeIndex> = graph.node_indices().collect();

        let raws: Vec<(NodeIndex, f32)> = indices
            .par_iter()
            .map(|&idx| {
                let node = &graph[idx];
                if is_test_path(&node.path) {
                    return (idx, 0.0);
                }
                let raw = match node.node_type {
                    NodeType::Function | NodeType::Method => {
                        let calls_in_unfiltered = graph
                            .edges_directed(idx, Direction::Incoming)
                            .filter(|e| e.weight().edge_type == EdgeType::Calls)
                            .count() as f32;
                        let calls_in = graph
                            .edges_directed(idx, Direction::Incoming)
                            .filter(|e| e.weight().edge_type == EdgeType::Calls)
                            .filter(|e| !is_test_path(&graph[e.source()].path))
                            .count() as f32;
                        let calls_out = graph
                            .edges_directed(idx, Direction::Outgoing)
                            .filter(|e| e.weight().edge_type == EdgeType::Calls)
                            .filter(|e| !is_test_path(&graph[e.target()].path))
                            .count() as f32;
                        let body_lines = match (node.line_start, node.line_end) {
                            (Some(s), Some(e)) => e.saturating_sub(s) as f32 + 1.0,
                            _ => 1.0,
                        };
                        let size_factor = (body_lines / 8.0).min(1.0);
                        if calls_in_unfiltered == 0.0 {
                            size_factor * 0.5
                        } else {
                            calls_in * (1.0 + calls_out).log2() * size_factor
                        }
                    }
                    _ => 0.0,
                };
                (idx, raw)
            })
            .collect();

        let max_raw = raws.iter().map(|(_, r)| *r).fold(0.0f32, f32::max);
        Ok((raws, max_raw))
    }

    /// A6 — apply the normalized anchor score plus fan_in / fan_out /
    /// calls_in / calls_out to every node. Takes one write lock for
    /// the whole pass; the per-node writes are O(1) and the lock is
    /// uncontended outside the indexing pipeline.
    fn write_anchor_scores(
        &self,
        raws: &[(NodeIndex, f32)],
        max_raw: f32,
    ) -> Result<(), LainError> {
        self.check_writable()?;
        let mut graph = self.graph.write();

        for (idx, raw) in raws {
            let fan_in = graph.neighbors_directed(*idx, Direction::Incoming).count() as u32;
            let fan_out = graph.neighbors_directed(*idx, Direction::Outgoing).count() as u32;
            let calls_in = graph
                .edges_directed(*idx, Direction::Incoming)
                .filter(|e| e.weight().edge_type == EdgeType::Calls)
                .count() as u32;
            let calls_out = graph
                .edges_directed(*idx, Direction::Outgoing)
                .filter(|e| e.weight().edge_type == EdgeType::Calls)
                .count() as u32;
            let normalized = if max_raw > 0.0 {
                raw / max_raw * 100.0
            } else {
                0.0
            };
            if let Some(node) = graph.node_weight_mut(*idx) {
                node.fan_in = Some(fan_in);
                node.fan_out = Some(fan_out);
                node.calls_in = Some(calls_in);
                node.calls_out = Some(calls_out);
                node.anchor_score = Some(normalized);
            }
        }
        Ok(())
    }

    /// Top symbols by `anchor_score`. Many real codebases contain
    /// dozens of identically-named trivial helpers (e.g. `as_str()` calls
    /// everywhere); without dedup `find_anchors` would return the same
    /// name 20 times in a row. We dedup by NAME and keep the
    /// best-scoring instance of each, so the top-N output reads as a
    /// meaningful list of distinct anchors. The key is the name alone,
    /// not (name, kind): a `parse` function and a `parse` method are
    /// the same anchor for a reader skimming the list.
    pub fn find_anchors(&self, limit: usize) -> Result<Vec<GraphNode>, LainError> {
        let graph = self.graph.read();
        let mut sorted: Vec<_> = graph.node_weights().cloned().collect();
        sorted.sort_by(anchor_order);
        let mut by_name: std::collections::HashMap<String, GraphNode> =
            std::collections::HashMap::new();
        for n in sorted {
            // Insert only the first (best-ranked) instance per name.
            // `sorted` is already in `anchor_order`.
            by_name.entry(n.name.clone()).or_insert(n);
        }
        // Re-sort the deduped set: HashMap iteration order is random per
        // process, so sorting by score alone made which tied symbols
        // survived `take(limit)` differ from one run to the next.
        let mut out: Vec<GraphNode> = by_name.into_values().collect();
        out.sort_by(anchor_order);
        Ok(out.into_iter().take(limit).collect())
    }

    pub fn calculate_depths(&self) -> Result<(), LainError> {
        self.check_writable()?;
        let mut graph = self.graph.write();

        // 1. Reset
        for node in graph.node_weights_mut() {
            node.depth_from_main = None;
        }

        // 2. BFS from entry points
        let mut current_layer: Vec<NodeIndex> = graph
            .node_indices()
            .filter(|&idx| {
                let n = &graph[idx];
                n.name == "main" || n.name == "App"
            })
            .collect();

        let mut depth = 0;
        let mut visited = HashMap::new();

        while !current_layer.is_empty() && depth < 50 {
            let mut next_layer = Vec::new();
            for idx in current_layer {
                if visited.contains_key(&idx) {
                    continue;
                }
                visited.insert(idx, depth);

                if let Some(node) = graph.node_weight_mut(idx) {
                    node.depth_from_main = Some(depth);
                }

                // Find children via Contains edges
                let children: Vec<_> = graph
                    .edges_directed(idx, Direction::Outgoing)
                    .filter(|e| e.weight().edge_type == EdgeType::Contains)
                    .map(|e| e.target())
                    .collect();

                next_layer.extend(children);
            }
            current_layer = next_layer;
            depth += 1;
        }
        Ok(())
    }

    pub fn find_entry_points(&self) -> Result<Vec<GraphNode>, LainError> {
        let graph = self.graph.read();
        Ok(graph
            .node_weights()
            .filter(|n| n.name == "main" || n.name == "App")
            .cloned()
            .collect())
    }

    /// Set the `entry` field on an existing node, identified by `id`.
    /// Returns `Ok(true)` if the node existed and was updated, `Ok(false)`
    /// if the id is unknown (a regex-only detection whose function hasn't
    /// been indexed yet — the sensor will retry on the next scan).
    ///
    /// Phase 1 (`§6.6`) of `entry_point_sensor` calls this for every
    /// regex-detected entry-point after `replace_sensor_output` has wiped
    /// every node's `entry` field. The mutation is a single field
    /// assignment under the graph write lock so concurrent readers see
    /// either the old or the new value, never a torn one.
    pub fn set_entry(
        &self,
        id: &str,
        kind: crate::federation::contracts::model::EntryKind,
    ) -> Result<bool, LainError> {
        self.check_writable()?;
        let mut graph = self.graph.write();
        let Some(idx) = self.index_map.get(id).map(|r| *r.value()) else {
            return Ok(false);
        };
        if let Some(node) = graph.node_weight_mut(idx) {
            node.entry = Some(kind);
            return Ok(true);
        }
        Ok(false)
    }

    /// Ids of every node that has an incoming `Calls` edge into
    /// `node_id`. Sorted for determinism (`§8.3`). Used by
    /// `used_by` (`§10.9`) to walk callers up the call graph.
    pub fn incoming_calls(&self, node_id: &str) -> Vec<String> {
        let graph = self.graph.read();
        let Some(idx) = self.index_map.get(node_id).map(|r| *r.value()) else {
            return Vec::new();
        };
        let mut out: Vec<String> = graph
            .edges_directed(idx, petgraph::Direction::Incoming)
            .filter(|e| e.weight().edge_type == EdgeType::Calls)
            .map(|e| graph[e.source()].id.clone())
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// All `CallsHttp` edges in the graph: `(handler_id, route_id)` pairs.
    /// Used by `entry_point_sensor` (`§6.6`) to tag handler functions as
    /// `EntryKind::HttpHandler`.
    pub fn calls_http_pairs(&self) -> Vec<(String, String)> {
        let graph = self.graph.read();
        let mut out: Vec<(String, String)> = graph
            .edge_references()
            .filter(|e| e.weight().edge_type == EdgeType::CallsHttp)
            .map(|e| (graph[e.source()].id.clone(), graph[e.target()].id.clone()))
            .collect();
        out.sort();
        out
    }

    /// All `CallsGraphql` edges in the graph: `(provider_id, resolver_id)`
    /// pairs. Used by `entry_point_sensor` to tag resolver functions as
    /// `EntryKind::HttpHandler`: a GraphQL resolver runs because a request
    /// reached the schema's endpoint, exactly as an HTTP handler does.
    pub fn calls_graphql_pairs(&self) -> Vec<(String, String)> {
        let graph = self.graph.read();
        let mut out: Vec<(String, String)> = graph
            .edge_references()
            .filter(|e| e.weight().edge_type == EdgeType::CallsGraphql)
            .map(|e| (graph[e.source()].id.clone(), graph[e.target()].id.clone()))
            .collect();
        out.sort();
        out
    }

    pub fn insert_co_change_edges(
        &self,
        pairs: &[(String, String, usize)],
    ) -> Result<(), LainError> {
        let mut edges = Vec::new();
        for (p1, p2, count) in pairs {
            let filename1 = Path::new(p1)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let filename2 = Path::new(p2)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();

            let id1 =
                GraphNode::generate_id(&NodeType::File, p1, &filename1, None, &self.namespace);
            let id2 =
                GraphNode::generate_id(&NodeType::File, p2, &filename2, None, &self.namespace);

            let mut edge = GraphEdge::new(EdgeType::CoChangedWith, id1, id2);
            edge.weight = Some(*count as f32);
            edges.push(edge);
        }
        // Use batch insertion which is inherently resilient to missing nodes
        self.insert_edges_batch(&edges).map(|_| ())
    }

    pub fn get_co_change_partners(
        &self,
        file_path: &str,
    ) -> Result<Vec<(String, usize)>, LainError> {
        let graph = self.graph.read();

        let filename = Path::new(file_path)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let id =
            GraphNode::generate_id(&NodeType::File, file_path, &filename, None, &self.namespace);
        let Some(idx) = self.index_map.get(&id).map(|r| *r.value()) else {
            return Ok(Vec::new());
        };

        // Fold by target path before returning. The graph can hold more
        // than one node for a path (and more than one edge into them),
        // and the raw edge list was emitted verbatim — which is why
        // co-change output showed `src/server/presence_lock.rs (2 times)`
        // three separate times in a four-row list.
        //
        // Max, not sum: the weights are counts of the same underlying
        // co-change relationship observed through different nodes, so
        // adding them would inflate the number rather than merge it.
        //
        // Both directions: a pair is stored once, from the path that sorts
        // first. Reading only outgoing edges hid every partner whose path
        // sorts before this file's — `sessions.py` never saw `models.py`.
        let mut by_path: HashMap<String, usize> = HashMap::new();
        for (e, other) in graph
            .edges_directed(idx, Direction::Outgoing)
            .map(|e| (e.weight(), e.target()))
            .chain(
                graph
                    .edges_directed(idx, Direction::Incoming)
                    .map(|e| (e.weight(), e.source())),
            )
            .filter(|(w, _)| w.edge_type == EdgeType::CoChangedWith)
        {
            let partner = &graph[other];
            let count = e.weight.unwrap_or(0.0) as usize;
            let slot = by_path.entry(partner.path.clone()).or_insert(0);
            *slot = (*slot).max(count);
        }
        let mut out: Vec<(String, usize)> = by_path.into_iter().collect();
        // Strongest partner first, then by path so equal counts are
        // stable across runs instead of following HashMap order.
        out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(out)
    }

    /// Record that the most recent co-change analysis failed (issue
    /// #302), so readers can tell "unknown" apart from a genuine "no
    /// co-changes". In-memory annotation; not persisted.
    pub fn record_cochange_failure(&self, err: impl std::fmt::Display) {
        *self.cochange_failure.write() = Some(err.to_string());
    }

    /// Forget any recorded co-change failure. Called when a co-change
    /// pass completes successfully, so a fixed git repository stops
    /// reporting the stale error.
    pub fn clear_cochange_failure(&self) {
        *self.cochange_failure.write() = None;
    }

    /// The recorded co-change analysis failure, if the most recent pass
    /// failed. `None` means the last pass succeeded or none has run.
    pub fn cochange_failure(&self) -> Option<String> {
        self.cochange_failure.read().clone()
    }

    /// The commit whose `Calls` edges are currently all served by this
    /// graph, or `None` while a mutating pass is between "nodes are being
    /// replaced" and "call edges re-inserted". `get_capabilities` gates
    /// the `call_graph` capability on this so `ready` never claims more
    /// than the graph can answer. The commit key is informational at read
    /// time (consumers check `.is_some()`); it must be compared against
    /// the serving commit if concurrency ever loosens.
    pub fn calls_published_for(&self) -> Option<String> {
        self.calls_published_for.read().clone()
    }

    /// Called when a mutating indexing pass starts rewriting nodes. The
    /// replaced nodes take their incident `Calls` edges with them, so any
    /// previously published commit is no longer fully answered until the
    /// pass's resolve phases finish ([`Self::mark_calls_published`]).
    pub fn clear_calls_published(&self) {
        *self.calls_published_for.write() = None;
    }

    /// Called once a pass's call-edge insert phases have landed for
    /// `commit`: `get_call_sites` answers for that commit are complete
    /// again (relative to what the pass scanned).
    pub fn mark_calls_published(&self, commit: &str) {
        *self.calls_published_for.write() = Some(commit.to_string());
    }

    pub fn get_last_commit(&self) -> Result<Option<String>, LainError> {
        Ok(self.last_commit.read().clone())
    }

    /// Whether the persisted File nodes were minted under a different id
    /// namespace than this graph's — a graph written by a Lain that used a
    /// per-process random namespace. Such a graph must be rebuilt: its ids
    /// match nothing this process derives (co-change edges, lookups by id).
    pub fn minted_in_other_namespace(&self) -> bool {
        let graph = self.graph.read();
        let stale = graph
            .node_weights()
            .filter(|n| n.node_type == NodeType::File)
            .take(20)
            // With the node's own line: scanner File nodes have none, but a
            // language server's FILE-kind symbols carry one in their id.
            .any(|n| {
                n.id != GraphNode::generate_id(
                    &NodeType::File,
                    &n.path,
                    &n.name,
                    n.line_start,
                    &self.namespace,
                )
            });
        stale
    }

    /// Drop every node and edge and forget the indexed commit, so the next
    /// build is a full scan.
    pub fn reset(&self) -> Result<(), LainError> {
        self.check_writable()?;
        let mut graph = self.graph.write();
        *graph = StableGraph::new();
        self.index_map.clear();
        self.path_index.clear();
        self.pending_external_edges.lock().clear();
        *self.last_commit.write() = None;
        // A wiped graph will be rebuilt by a fresh analysis pass; a
        // stale failure from before the reset must not outlive it.
        self.clear_cochange_failure();
        // Same for the call-graph publication marker: nothing is
        // answered until the rebuild's resolve phases land.
        self.clear_calls_published();
        Ok(())
    }

    pub fn set_last_commit(&self, hash: String) -> Result<(), LainError> {
        self.check_writable()?;
        *self.last_commit.write() = Some(hash);
        Ok(())
    }

    pub fn get_stats(&self) -> (usize, usize) {
        let graph = self.graph.read();
        (graph.node_count(), graph.edge_count())
    }

    /// Edge counts grouped by `EdgeType`. Used by `get_health` to
    /// surface the edge-type histogram so operators can tell at a
    /// glance whether the indexer produced the `Calls` and `Uses`
    /// edges (vs. just the cheaper-to-extract `Contains` /
    /// `CoChangedWith` from the static tree-sitter + git phases).
    /// Without this, the only signal that the call graph is empty
    /// is "every impact query returns nothing," which is the exact
    /// failure the user reported as Bug 2.
    ///
    /// Every `EdgeType` variant from [`schema::EdgeType::all()`] is
    /// seeded at 0 so an absent edge type shows up as
    /// `Calls: 0` rather than missing. The "missing" case is the
    /// silent-failure mode operators reported in the 2026-10-04
    /// dogfood: `describe_schema` advertised `Calls` but the
    /// health report never mentioned it, so the silent-absence was
    /// invisible until an impact query returned empty.
    pub fn edge_counts_by_type(&self) -> std::collections::BTreeMap<String, usize> {
        use petgraph::visit::IntoEdgeReferences;
        use std::collections::BTreeMap;
        let graph = self.graph.read();
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for variant in crate::schema::EdgeType::all() {
            counts.insert(format!("{variant:?}"), 0);
        }
        for edge in graph.edge_references() {
            let key = format!("{:?}", edge.weight().edge_type);
            *counts.entry(key).or_insert(0) += 1;
        }
        counts
    }

    /// How many files in the graph have at least one `Calls` or
    /// `Uses` edge out of any symbol in them. Returns
    /// `(covered, total)` where `total` is the number of `File`
    /// nodes in the graph.
    ///
    /// This is the B4 metric for `get_health`: a repo with a
    /// populated `Contains` tree but few files covered by calls
    /// means the indexer's call-extraction phase didn't run on
    /// those files (LSP missing, file is a script, etc.). The 198
    /// of 224 files in the 2026-10-04 Lain-on-Lain dogfood were
    /// uncovered — surfaced in `find_dead_code` as the "⚠ N files
    /// have no call edges" warning. Surfacing the same number in
    /// `get_health` makes the gap visible to anyone running
    /// `lain doctor` or wiring a CI check.
    pub fn call_graph_file_coverage(&self) -> (usize, usize) {
        use petgraph::stable_graph::NodeIndex;
        use petgraph::visit::EdgeRef;
        use std::collections::HashSet;
        let graph = self.graph.read();
        let mut total_files = 0usize;
        let mut file_ids: HashSet<NodeIndex> = HashSet::new();
        for idx in graph.node_indices() {
            if matches!(graph[idx].node_type, crate::schema::NodeType::File) {
                total_files += 1;
                file_ids.insert(idx);
            }
        }
        let mut covered_files: HashSet<NodeIndex> = HashSet::new();
        for edge in graph.edge_references() {
            let kind = &edge.weight().edge_type;
            if kind != &crate::schema::EdgeType::Calls && kind != &crate::schema::EdgeType::Uses {
                continue;
            }
            // Map the source symbol back to the file it lives in via
            // incoming `Contains` edges. The simplest pass is "does
            // either endpoint have a File ancestor"; the cheaper one
            // is to walk each endpoint's `Contains` predecessors
            // once. The endpoint symbols have a `.path` already,
            // so we go via that — no graph walk needed.
            for &endpoint in &[edge.source(), edge.target()] {
                let path_key = graph[endpoint].path.clone();
                let mut file_idx: Option<NodeIndex> = None;
                if let Some(indices) = self.path_index.get(&path_key) {
                    for i in indices.iter() {
                        if graph[*i].node_type == crate::schema::NodeType::File {
                            file_idx = Some(*i);
                            break;
                        }
                    }
                }
                if let Some(idx) = file_idx {
                    covered_files.insert(idx);
                }
            }
        }
        (covered_files.len(), total_files)
    }

    pub fn get_node_at_location(&self, path: &str, line: u32) -> Option<GraphNode> {
        let graph = self.graph.read();

        if let Some(indices) = self.path_index.get(path) {
            indices
                .iter()
                .filter_map(|&idx| graph.node_weight(idx))
                .filter(|n| n.node_type != NodeType::File)
                .filter(|n| n.line_start.unwrap_or(0) <= line && n.line_end.unwrap_or(0) >= line)
                .min_by_key(|n| {
                    n.line_end
                        .unwrap_or(0)
                        .saturating_sub(n.line_start.unwrap_or(0))
                })
                .cloned()
        } else {
            None
        }
    }

    /// The `File` node for `path`, via the path index.
    pub fn get_file_node(&self, path: &str) -> Option<GraphNode> {
        let graph = self.graph.read();
        let indices = self.path_index.get(path)?;
        indices
            .iter()
            .filter_map(|&idx| graph.node_weight(idx))
            .find(|n| n.node_type == NodeType::File)
            .cloned()
    }

    pub fn has_references_from(&self, id: &str) -> bool {
        let graph = self.graph.read();

        let Some(idx) = self.index_map.get(id).map(|r| *r.value()) else {
            return false;
        };

        graph.edges_directed(idx, Direction::Outgoing).any(|e| {
            e.weight().edge_type == EdgeType::Calls || e.weight().edge_type == EdgeType::Uses
        })
    }

    /// Build a snapshot of this graph in its on-disk representation.
    /// Used by the save/load/export paths to keep the snapshot
    /// construction in one place.
    ///
    /// Everything is sampled under ONE `graph.read()` guard: mutations
    /// hold `graph.write()` while they touch `index_map`, `last_commit`
    /// and the publication stamp, so a snapshot can never mix a torn
    /// graph with a stale stamp (the periodic WAL checkpoint raced that
    /// pairing) nor a graph with dangling `index_map` entries.
    fn build_state(&self) -> persist::GraphState {
        let graph_guard = self.graph.read();
        let graph = graph_guard.clone();
        // Ordered, so the same graph always encodes to the same bytes.
        let index_map: std::collections::BTreeMap<String, NodeIndex> = self
            .index_map
            .iter()
            .map(|r| (r.key().clone(), *r.value()))
            .collect();
        let last_commit = self.last_commit.read().clone();
        // The stamp is written as *present* even when cleared: a save that
        // lands mid-pass records `Some(None)`, which the loader must read
        // as "do not publish" rather than as a pre-stamp file.
        let calls_published_for = self.calls_published_for.read().clone();
        drop(graph_guard);
        persist::GraphState::new(graph, index_map, last_commit, calls_published_for)
    }

    /// Save graph to disk asynchronously (non-blocking)
    pub async fn save_to_disk(&self) -> Result<(), LainError> {
        self.check_writable()?;
        // Clone state under lock (fast)
        let (data, persistence_path) = {
            let data = persist::encode_state(&self.build_state())
                .map_err(|e| LainError::Database(e.to_string()))?;
            let persistence_path = self.persistence_path.clone();
            (data, persistence_path)
        };

        // Atomic save: write to .tmp and rename via shared helper
        crate::cli::io::tokio_write_file_atomic(&persistence_path, &data)
            .await
            .map_err(|e| LainError::Database(e.to_string()))?;
        self.write_index_build_stamp()?;

        Ok(())
    }

    /// The identity of the build that wrote the persisted graph, read from the
    /// stamp beside it. `None` when no stamp exists, as for graphs saved before
    /// stamps were written.
    pub fn stored_index_build(&self) -> Option<String> {
        std::fs::read_to_string(self.index_build_stamp_path())
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    /// Whether the persisted graph was written by the build `build`. Anything
    /// else (another build, or no stamp) means the graph must be rebuilt.
    pub fn was_written_by_build(&self, build: &str) -> bool {
        self.stored_index_build().as_deref() == Some(build)
    }

    fn index_build_stamp_path(&self) -> PathBuf {
        let mut name = self.persistence_path.as_os_str().to_owned();
        name.push(".build");
        PathBuf::from(name)
    }

    fn write_index_build_stamp(&self) -> Result<(), LainError> {
        std::fs::write(
            self.index_build_stamp_path(),
            crate::server::build_info::INDEX_BUILD_ID,
        )
        .map_err(|e| LainError::Database(format!("index build stamp: {e}")))
    }

    pub fn save_to_disk_sync(&self) -> Result<(), LainError> {
        self.save_to_disk_sync_mirrored(None)
    }

    /// Stream the snapshot into `out`: the bytes `encode_state(&build_state())`
    /// returns, without cloning the graph or building the payload in memory.
    ///
    /// One `graph.read()` guard covers the whole encode, as in
    /// [`Self::build_state`]: mutations hold `graph.write()` while they touch
    /// `index_map`, `last_commit` and the publication stamp, so what is
    /// written is one consistent snapshot. The cost is that a writer waits for
    /// the encode instead of for a clone.
    fn stream_snapshot<W: std::io::Write>(&self, out: &mut W) -> Result<(), LainError> {
        let graph_guard = self.graph.read();
        // Ordered like the `BTreeMap` `build_state` collects, so the same
        // graph encodes to the same bytes. Holding the map's entries by
        // reference (not copying every id) is safe under the graph guard:
        // writers cannot reach `index_map` without `graph.write()`.
        let mut entries: Vec<_> = self.index_map.iter().collect();
        entries.sort_by(|a, b| a.key().cmp(b.key()));
        let last_commit = self.last_commit.read();
        let calls_published_for = self.calls_published_for.read();
        persist::encode_state_to(
            out,
            &graph_guard,
            SortedIndexMap(entries),
            &last_commit,
            &calls_published_for,
        )
        .map_err(|e| LainError::Database(e.to_string()))
    }

    /// The pre-streaming encode: clone the graph, build the whole payload in
    /// memory. Kept for tests only, as the reference the streamed bytes must
    /// equal and as the writer of "old format" files the loader must accept.
    #[cfg(test)]
    pub(crate) fn encode_snapshot_buffered(&self) -> Vec<u8> {
        persist::encode_state(&self.build_state()).expect("encode")
    }

    /// Checkpoint the graph to `persistence_path`, streaming the encode to a
    /// temp file and renaming it into place, with no full copy of the payload
    /// in memory. With `mirror`, the same bytes (after `mirror.prefix`) go to
    /// a second file in the same pass, published after the WAL step so the
    /// order matches the old "save, then write the `.bin`" sequence.
    ///
    /// A failure at any point (encode error, full disk) drops the writers,
    /// which removes their temp files: the previous good files stay as they
    /// were and the retired WAL stays on disk for recovery.
    pub(crate) fn save_to_disk_sync_mirrored(
        &self,
        mirror: Option<PayloadMirror<'_>>,
    ) -> Result<(), LainError> {
        let _one_checkpoint_at_a_time = self.checkpoint_lock.lock();
        // Start the checkpoint under the graph write lock: every logging
        // mutator appends under that same lock, so after this point all
        // previously acknowledged ops live in the retired log and new ones go
        // to a fresh WAL. (Serialising, writing, then truncating the live WAL
        // dropped ops acknowledged in between: docs/formal/GraphWalCheckpoint.tla.)
        let wal_path = wal::wal_path_for(&self.persistence_path);
        let logging = self.wal_enabled();
        if logging {
            let _guard = self.graph.write();
            // Release the append handle first (it would keep writing to the
            // retired file, and Windows cannot rename an open one); everything
            // acknowledged so far is synced into the retired log.
            self.wal_writer
                .lock()
                .close()
                .map_err(|e| LainError::Database(format!("wal close: {e}")))?;
            wal::rotate(&wal_path).map_err(|e| LainError::Database(format!("wal rotate: {e}")))?;
        }
        let io_err = |e: std::io::Error| LainError::Database(e.to_string());
        let mut main =
            crate::cli::io::AtomicWriter::create(&self.persistence_path).map_err(io_err)?;
        let mut mirrored = match &mirror {
            Some(m) => {
                let mut w = crate::cli::io::AtomicWriter::create(m.path).map_err(io_err)?;
                std::io::Write::write_all(&mut w, m.prefix).map_err(io_err)?;
                Some(w)
            }
            None => None,
        };
        self.stream_snapshot(&mut Tee {
            first: &mut main,
            second: mirrored.as_mut(),
        })?;
        main.commit().map_err(io_err)?;
        self.write_index_build_stamp()?;
        // The snapshot is durable and covers the retired log.
        if logging {
            wal::discard_prev(&wal_path)
                .map_err(|e| LainError::Database(format!("wal discard: {e}")))?;
        }
        if let Some(w) = mirrored {
            w.commit().map_err(io_err)?;
        }
        Ok(())
    }

    pub(crate) fn validate_persisted_payload(data: &[u8]) -> Result<(), LainError> {
        let (state, read) =
            persist::decode_state(data).map_err(|e| LainError::Database(e.to_string()))?;
        if read != data.len() {
            // bincode 2 has no reject_trailing_bytes option: the decoded
            // frame's byte count must match the payload exactly, or the
            // loader would accept a valid frame and silently discard
            // junk after it.
            return Err(LainError::Database(format!(
                "graph payload carries {} trailing bytes after a valid frame ({} of {} consumed)",
                data.len() - read,
                read,
                data.len()
            )));
        }
        if state.path_format_version != PATH_FORMAT_VERSION {
            return Err(LainError::Database(format!(
                "graph payload path format v{} does not match v{}",
                state.path_format_version, PATH_FORMAT_VERSION
            )));
        }
        Ok(())
    }

    pub fn load_from_disk(&self) -> Result<(), LainError> {
        // load_from_disk is allowed on read-only graphs — it's how we hydrate
        // the static sidecar view from the owner's on-disk snapshot. Only
        // *mutations* are gated by `check_writable`.
        let data = std::fs::read(&self.persistence_path)
            .map_err(|e| LainError::Database(e.to_string()))?;

        // Fail soft. A graph we cannot read is not a fatal condition: the
        // source tree is the source of truth and the caller re-indexes. This
        // path used to `?` the deserialize error straight out of
        // `GraphDatabase::new`, which turned any format change into a startup
        // crash instead of a rebuild.
        let state = match persist::decode_state(&data) {
            Ok((state, _)) => state,
            Err(e) => {
                eprintln!(
                    "Ignoring unreadable graph at {}: {e}. Starting empty; \
                     the next index pass will rebuild it.",
                    self.persistence_path.display()
                );
                return Ok(());
            }
        };

        if state.path_format_version != PATH_FORMAT_VERSION {
            eprintln!(
                "Ignoring graph at {} written with path format v{} (this build expects v{}). \
                 Starting empty; the next index pass will rebuild it. Its node ids encode a \
                 different path convention, so merging would duplicate every node.",
                self.persistence_path.display(),
                state.path_format_version,
                PATH_FORMAT_VERSION
            );
            return Ok(());
        }

        self.apply_state_loaded(state)?;

        // B5 (2026-10-04): replay the WAL on top of the snapshot.
        // The snapshot is consistent up to some commit; ops in
        // `graph.wal` were appended after the last checkpoint
        // and represent post-snapshot state. Replay applies them
        // in order. A torn frame (truncated tail or bad CRC)
        // stops the replay; the snapshot is intact.
        let wal_path = wal::wal_path_for(&self.persistence_path);
        // Replayed ops go through the normal mutators; keep them out of the log.
        self.wal_replaying
            .store(true, std::sync::atomic::Ordering::Release);
        let mut apply = |op: &wal::GraphOp| -> std::io::Result<()> {
            let result = match op {
                wal::GraphOp::UpsertNode(n) => self.upsert_node(n.clone()),
                wal::GraphOp::UpsertEdge(e) => self.upsert_edge(e.clone()),
                wal::GraphOp::RemoveNodesByIds(ids) => self.remove_nodes_by_ids(ids).map(|_| ()),
                wal::GraphOp::RemoveEdges { endpoints } => {
                    let edges: Vec<crate::schema::GraphEdge> = endpoints
                        .iter()
                        .map(|(s, t, ty)| {
                            crate::schema::GraphEdge::new(ty.clone(), s.clone(), t.clone())
                        })
                        .collect();
                    self.remove_edges(&edges).map(|_| ())
                }
                wal::GraphOp::CommitIndexMap { .. } => Ok(()),
            };
            match result {
                Ok(()) => Ok(()),
                // An op that refers to something the snapshot no longer has
                // is stale, not fatal: skip it instead of failing startup.
                Err(LainError::NotFound(_)) => Ok(()),
                Err(e) => Err(std::io::Error::other(e.to_string())),
            }
        };
        // The retired log of an interrupted checkpoint comes first, then the
        // live one; each is repaired so later appends stay reachable.
        let replayed = (|| -> std::io::Result<usize> {
            let prev = wal::prev_path_for(&wal_path);
            let a = wal::replay_and_repair(&prev, &mut apply)?;
            let b = wal::replay_and_repair(&wal_path, &mut apply)?;
            Ok(a + b)
        })();
        self.wal_replaying
            .store(false, std::sync::atomic::Ordering::Release);
        let replayed = replayed.map_err(|e| LainError::Database(format!("wal replay: {e}")))?;
        if replayed > 0 {
            tracing::info!(
                "{} replayed {} WAL ops from {}",
                self.persistence_path.display(),
                replayed,
                wal_path.display()
            );
            // Fold the replayed ops into a fresh snapshot so the log does not
            // accumulate across restarts. Read-only views never write.
            if !self.read_only {
                self.save_to_disk_sync()?;
            }
        }
        Ok(())
    }

    /// Apply an already-decoded `persist::GraphState` to this graph
    /// in place. The petgraph + secondary indices + `last_commit`
    /// are all swapped under one write lock so a concurrent
    /// reader never sees a mismatched graph/index pair.
    fn apply_state_loaded(&self, mut state: persist::GraphState) -> Result<(), LainError> {
        persist::heal_duplicate_ids(&mut state);

        let mut path_index = HashMap::new();
        let mut name_index = HashMap::new();
        for (idx, node) in state.graph.node_references() {
            path_index
                .entry(node.path.clone())
                .or_insert_with(Vec::new)
                .push(idx);
            // A3 — rebuild `name_index` in the same pass over the
            // loaded petgraph nodes so `find_indices_by_name` /
            // `find_all_nodes_by_name` work immediately after a cold
            // load, not just after the next indexing pass.
            name_index
                .entry(node.name.clone())
                .or_insert_with(Vec::new)
                .push(idx);
        }

        // Swap the graph and refill the indices under one write lock. The
        // indices are shared by every clone, so refilling them after the
        // lock dropped let a concurrent reader see the new graph with an
        // empty index (or stale NodeIndex values into it).
        let mut graph = self.graph.write();
        *graph = state.graph;
        self.index_map.clear();
        for (k, v) in state.index_map {
            self.index_map.insert(k, v);
        }
        self.path_index.clear();
        for (k, v) in path_index {
            self.path_index.insert(k, v);
        }
        self.name_index.clear();
        for (k, v) in name_index {
            self.name_index.insert(k, v);
        }
        drop(graph);
        // Trust the persisted stamp when the file carried one: `None` there
        // means the save landed mid-pass — nodes replaced, `Calls` edges not
        // yet re-inserted — and publishing would hand out false "leaf"
        // answers. Files written before the stamp existed decode without it
        // (`persist::decode_state`'s pre-stamp fallback); for those, fall
        // back to the pre-stamp inference — a persisted graph was treated as
        // complete for its `last_commit` — so existing warm boots are not
        // stuck at `WarmingUp`.
        *self.calls_published_for.write() = state
            .calls_published_for
            .unwrap_or_else(|| state.last_commit.clone());
        *self.last_commit.write() = state.last_commit;
        Ok(())
    }

    /// Build a fresh `GraphDatabase` from a bincode-encoded
    /// `persist::GraphState` payload without ever touching the
    /// filesystem. PR 11's snapshot hydration uses this to honour
    /// §8.5's "no disk writes from `from_snapshot`" — every prior
    /// implementation round-tripped through a temp file, which
    /// (a) violated §8.5 and (b) raced on the shared staging path
    /// for concurrent builds of the same record.
    ///
    /// Returns the populated database plus the `last_commit` it
    /// recorded (the manager logs it for diagnostics; tests use it
    /// to assert the hydrate path round-trips).
    pub fn from_bytes(data: &[u8]) -> Result<(Self, Option<String>), LainError> {
        let db = Self::empty_read_only();
        // Snapshot hydration only reads from the hydrated DB; the
        // petgraph state is loaded into memory once and never
        // mutated again. `read_only` does not gate the swap; the
        // `read_only: true` flag still guards `save_to_disk` /
        // `insert_*` so a future caller that accidentally tries to
        // mutate through this DB gets a clean error.
        let (state, _) = persist::decode_state(data)
            .map_err(|e| LainError::Database(format!("graph state decode: {e}")))?;
        if state.path_format_version != PATH_FORMAT_VERSION {
            return Err(LainError::Database(format!(
                "graph state path format v{} does not match v{}",
                state.path_format_version, PATH_FORMAT_VERSION
            )));
        }
        db.apply_state_loaded(state)?;
        let last_commit = db.last_commit.read().clone();
        Ok((db, last_commit))
    }

    pub fn export_to_json(&self) -> Result<String, LainError> {
        serde_json::to_string_pretty(&self.build_state())
            .map_err(|e| LainError::Database(e.to_string()))
    }
}

/// Test code is hub-shaped (fixtures call everything, every test calls
/// fixtures) but anchors are entry points into the PRODUCT. Detect by
/// path conventions: a `tests/` directory component, or the Rust
/// `*_tests.rs` / `*_test.rs` / `tests.rs` file-stem conventions used
/// for `#[cfg(test)]` modules under `src/`. Inline cfg(test) modules
/// in regular src files are not detectable by path.
fn is_test_path(path: &str) -> bool {
    if path.split('/').any(|c| c == "tests") {
        return true;
    }
    let stem = path.rsplit('/').next().unwrap_or(path);
    let stem = stem.strip_suffix(".rs").unwrap_or(stem);
    stem == "tests" || stem.ends_with("_tests") || stem.ends_with("_test")
}

#[cfg(test)]
mod streaming_save_tests {
    use super::*;

    fn populated(dir: &Path) -> GraphDatabase {
        // `new` takes the graph FILE: a directory would be read as a corrupt
        // graph. It does not exist yet, so the database starts empty.
        let g = GraphDatabase::new(&dir.join("graph.bin")).unwrap();
        let nodes: Vec<GraphNode> = (0..60)
            .map(|i| {
                let kind = if i % 3 == 0 {
                    NodeType::Class
                } else {
                    NodeType::Function
                };
                // Ids that sort differently from insertion order, so the
                // sorted index map is actually exercised.
                GraphNode::new(
                    kind,
                    format!("sym_{:02}", (i * 7) % 60),
                    format!("src/m{}.rs", i % 5),
                )
            })
            .collect();
        g.insert_nodes_batch(&nodes).unwrap();
        let edges: Vec<GraphEdge> = nodes
            .windows(2)
            .map(|w| GraphEdge::new(EdgeType::Calls, w[0].id.clone(), w[1].id.clone()))
            .collect();
        g.insert_edges_batch(&edges).unwrap();
        g
    }

    fn streamed(g: &GraphDatabase) -> Vec<u8> {
        let mut out = Vec::new();
        g.stream_snapshot(&mut out).unwrap();
        out
    }

    fn temp_files_in(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp."))
            .collect()
    }

    /// The on-disk format must not move: the streamed encode is byte-for-byte
    /// what the buffered encoder produced.
    #[test]
    fn the_streamed_snapshot_is_byte_identical_to_the_buffered_encode() {
        let tmp = tempfile::tempdir().unwrap();
        let g = populated(tmp.path());
        assert_eq!(streamed(&g), g.encode_snapshot_buffered());
    }

    #[test]
    fn an_empty_graph_streams_the_same_bytes_too() {
        let tmp = tempfile::tempdir().unwrap();
        let g = GraphDatabase::new(&tmp.path().join("graph.bin")).unwrap();
        assert_eq!(streamed(&g), g.encode_snapshot_buffered());
    }

    /// Both files get the whole snapshot in one pass; the mirror is the
    /// prefix then exactly the primary's bytes.
    #[test]
    fn a_mirrored_checkpoint_writes_both_files_with_identical_payloads() {
        let tmp = tempfile::tempdir().unwrap();
        let g = populated(tmp.path());
        let mirror_dir = tempfile::tempdir().unwrap();
        let mirror_path = mirror_dir.path().join("copy.bin");
        g.save_to_disk_sync_mirrored(Some(PayloadMirror {
            path: &mirror_path,
            prefix: b"HDR-8-BY",
        }))
        .unwrap();

        let primary = std::fs::read(&g.persistence_path).unwrap();
        let mirrored = std::fs::read(&mirror_path).unwrap();
        assert_eq!(primary, g.encode_snapshot_buffered());
        assert_eq!(&mirrored[..8], b"HDR-8-BY");
        assert_eq!(&mirrored[8..], primary.as_slice());
        assert!(temp_files_in(mirror_dir.path()).is_empty());
        assert!(temp_files_in(g.persistence_path.parent().unwrap()).is_empty());
    }

    /// A checkpoint that cannot finish must not touch the files already on
    /// disk, and must not leave its temp file behind.
    #[test]
    fn a_failed_checkpoint_keeps_the_previous_files_and_leaves_no_temp() {
        let tmp = tempfile::tempdir().unwrap();
        let g = populated(tmp.path());
        std::fs::write(&g.persistence_path, b"PREVIOUS-GOOD").unwrap();
        // The mirror's parent is a regular file, so opening it fails after
        // the primary temp file already exists.
        let blocker = tmp.path().join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        let bad_mirror = blocker.join("copy.bin");

        let err = g
            .save_to_disk_sync_mirrored(Some(PayloadMirror {
                path: &bad_mirror,
                prefix: b"HDR-8-BY",
            }))
            .unwrap_err();
        assert!(matches!(err, LainError::Database(_)), "{err:?}");
        assert_eq!(
            std::fs::read(&g.persistence_path).unwrap(),
            b"PREVIOUS-GOOD"
        );
        assert!(temp_files_in(g.persistence_path.parent().unwrap()).is_empty());
    }
}

#[cfg(test)]
mod replace_tests {
    use super::*;

    fn db(name: &str) -> GraphDatabase {
        let tmp = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&tmp);
        GraphDatabase::new(&tmp).unwrap()
    }

    /// Re-scanning a file must drop the symbols it no longer defines. Before
    /// `replace_nodes_for_paths` the graph only ever grew, so a deleted
    /// function kept answering queries — with a stale path and no live edges.
    #[test]
    fn replace_drops_symbols_the_file_no_longer_defines() {
        let g = db("lain_test_replace_drop");
        let alpha = GraphNode::new(NodeType::Function, "alpha".into(), "src/probe.rs".into());
        let beta = GraphNode::new(NodeType::Function, "beta".into(), "src/probe.rs".into());
        g.insert_nodes_batch(&[alpha.clone(), beta]).unwrap();
        assert!(g.find_node_by_name("beta").is_some(), "precondition");

        let removed = g
            .replace_nodes_for_paths(&["src/probe.rs".to_string()], &[alpha])
            .unwrap();

        assert_eq!(removed, 2, "both old nodes removed before reinsert");
        assert!(g.find_node_by_name("alpha").is_some(), "alpha survives");
        assert!(g.find_node_by_name("beta").is_none(), "beta is gone");
    }

    /// A path with no replacement nodes is the deleted-file case.
    #[test]
    fn replace_with_no_nodes_deletes_the_file() {
        let g = db("lain_test_replace_del");
        let gone = GraphNode::new(NodeType::Function, "gone".into(), "src/gone.rs".into());
        let keep = GraphNode::new(NodeType::Function, "keep".into(), "src/keep.rs".into());
        g.insert_nodes_batch(&[gone, keep]).unwrap();

        g.replace_nodes_for_paths(&["src/gone.rs".to_string()], &[])
            .unwrap();

        assert!(g.find_node_by_name("gone").is_none());
        assert!(
            g.find_node_by_name("keep").is_some(),
            "other files untouched"
        );
    }

    /// Namespace nodes are directory-scoped and shared by every file beneath
    /// them, so a per-file replace must leave them alone.
    #[test]
    fn replace_preserves_namespace_nodes() {
        let g = db("lain_test_replace_ns");
        let ns = GraphNode::new(NodeType::Namespace, "src".into(), "src".into());
        g.insert_nodes_batch(&[ns]).unwrap();

        g.replace_nodes_for_paths(&["src".to_string()], &[])
            .unwrap();

        assert!(
            g.find_node_by_name("src").is_some(),
            "namespace must survive"
        );
    }

    /// Re-scanning a directory re-emits its Namespace node under the same
    /// id; that must refresh the kept node, not add a second one.
    #[test]
    fn replace_does_not_duplicate_a_kept_namespace() {
        let g = db("lain_test_replace_ns_dup");
        let ns = GraphNode::new(NodeType::Namespace, "src".into(), "src".into());
        g.insert_nodes_batch(std::slice::from_ref(&ns)).unwrap();

        for _ in 0..2 {
            g.replace_nodes_for_paths(&["src".to_string()], std::slice::from_ref(&ns))
                .unwrap();
        }

        assert_eq!(g.find_all_nodes_by_name("src").len(), 1);
        let state = g.build_state();
        assert_eq!(state.index_map.len(), state.graph.node_count());
    }

    /// A graph saved with a duplicated Namespace loads with one copy, and
    /// the stray copy's edges move onto it.
    #[test]
    fn load_heals_duplicate_ids() {
        let tmp = std::env::temp_dir().join("lain_test_heal_dup");
        let _ = std::fs::remove_dir_all(&tmp);
        let g = GraphDatabase::new(&tmp).unwrap();
        let ns = GraphNode::new(NodeType::Namespace, "src".into(), "src".into());
        let f = GraphNode::new(NodeType::File, "a.rs".into(), "src/a.rs".into());
        g.insert_nodes_batch(&[ns.clone(), f.clone()]).unwrap();

        let mut state = g.build_state();
        let stray = state.graph.add_node(ns.clone());
        let file = state.index_map[&f.id];
        state.graph.add_edge(
            stray,
            file,
            GraphEdge::new(EdgeType::Contains, ns.id.clone(), f.id.clone()),
        );
        std::fs::write(&g.persistence_path, persist::encode_state(&state).unwrap()).unwrap();

        g.load_from_disk().unwrap();
        assert_eq!(g.find_all_nodes_by_name("src").len(), 1);
        let edges = g.get_edges_from(&ns.id).unwrap();
        assert!(edges.iter().any(|e| e.target_id == f.id), "{edges:?}");
        let saved = g.build_state();
        assert_eq!(saved.index_map.len(), saved.graph.node_count());
    }

    /// A workspace reached through a symlink still yields relative keys.
    #[cfg(unix)]
    #[test]
    fn graph_path_sees_through_a_symlinked_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(real.join("src")).unwrap();
        std::fs::write(real.join("src/lib.rs"), "").unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let real = dunce::canonicalize(&real).unwrap();

        // Workspace spelled through the link, file path canonical…
        assert_eq!(graph_path(&link, &real.join("src/lib.rs")), "src/lib.rs");
        // …and the other way round.
        assert_eq!(graph_path(&real, &link.join("src/lib.rs")), "src/lib.rs");
        // Outside the workspace stays absolute.
        let outside = tmp.path().join("elsewhere.rs");
        assert_eq!(
            graph_path(&real, &outside),
            crate::server::path_util::posix_string(&outside)
        );
    }

    /// An embedding computed for a node a re-index removed meanwhile does
    /// not bring it back.
    #[test]
    fn set_embedding_never_resurrects_a_node() {
        let g = db("lain_test_set_embedding");
        let n = GraphNode::new(NodeType::Function, "gone".into(), "src/gone.rs".into());
        let id = n.id.clone();
        g.insert_nodes_batch(std::slice::from_ref(&n)).unwrap();
        assert!(g.set_embedding(&id, "[1.0]".into()).unwrap());
        assert_eq!(
            g.get_node(&id).unwrap().unwrap().embedding.as_deref(),
            Some("[1.0]")
        );
        g.replace_nodes_for_paths(&["src/gone.rs".to_string()], &[])
            .unwrap();
        assert!(!g.set_embedding(&id, "[2.0]".into()).unwrap());
        assert!(g.get_node(&id).unwrap().is_none());
    }

    /// The sweep drops files git no longer tracks and leaves the rest alone.
    #[test]
    fn prune_orphans_removes_untracked_only() {
        let g = db("lain_test_prune");
        let live = GraphNode::new(NodeType::Function, "live".into(), "src/live.rs".into());
        let dead = GraphNode::new(NodeType::Function, "dead".into(), "src/dead.rs".into());
        g.insert_nodes_batch(&[live, dead]).unwrap();

        let tracked: HashSet<String> = ["src/live.rs".to_string()].into_iter().collect();
        let removed = g.prune_orphans(&tracked).unwrap();

        assert_eq!(removed, 1);
        assert!(g.find_node_by_name("live").is_some());
        assert!(g.find_node_by_name("dead").is_none());
    }

    /// A directory whose last file was deleted loses its folder node; one
    /// that still holds a tracked file (directly or deeper) keeps it.
    #[test]
    fn prune_orphans_drops_namespaces_of_emptied_directories() {
        let g = db("lain_test_prune_ns");
        let ns =
            |name: &str, path: &str| GraphNode::new(NodeType::Namespace, name.into(), path.into());
        let f =
            |name: &str, path: &str| GraphNode::new(NodeType::Function, name.into(), path.into());
        g.insert_nodes_batch(&[
            ns("src", "src"),
            ns("deep", "src/deep"),
            ns("other", "other"),
            f("keep", "src/deep/k.rs"),
            f("gone", "other/d.py"),
        ])
        .unwrap();
        let tracked: HashSet<String> = ["src/deep/k.rs".to_string()].into_iter().collect();
        g.prune_orphans(&tracked).unwrap();
        assert!(g.find_node_by_name("src").is_some());
        assert!(g.find_node_by_name("deep").is_some());
        assert!(
            g.find_node_by_name("other").is_none(),
            "emptied directory's node is gone"
        );
        assert!(g.find_node_by_name("gone").is_none());
    }

    /// `replace_sensor_output` must retract the nodes a sensor
    /// previously emitted and replace them with the new set — this
    /// is the §6.1 fix for stale `HttpRoute` (and the joiner's
    /// other sensor-owned nodes).
    #[test]
    fn replace_sensor_output_drops_stale_nodes_by_owner() {
        use crate::federation::contracts::model::{
            ContractFact, HttpMethod, ProviderFact, ProviderOrigin,
        };

        let g = db("lain_test_replace_sensor_stale");

        let mut route_v1 = GraphNode::new(
            NodeType::HttpRoute,
            "GET /api/users".into(),
            "openapi.yaml".into(),
        );
        route_v1.contract = vec![ContractFact::Provider(ProviderFact {
            method: HttpMethod::Get,
            template: "/api/users".into(),
            handler: None,
            operation_id: Some("listUsers".into()),
            origin: ProviderOrigin::OpenApi,
        })];
        g.insert_nodes_batch(&[route_v1]).unwrap();
        assert!(g.find_node_by_name("GET /api/users").is_some());

        // Rescan with no operations → route is gone.
        let removed = g
            .replace_sensor_output(SensorOwner::OpenApiSensor, &[], &[])
            .unwrap();
        assert_eq!(removed, 1, "the prior OpenApi route must be retracted");
        assert!(
            g.find_node_by_name("GET /api/users").is_none(),
            "stale route must be gone"
        );

        // Rescan with a different operation → the prior route (now
        // absent) is replaced by the new one.
        let mut route_v2 = GraphNode::new(
            NodeType::HttpRoute,
            "POST /api/users".into(),
            "openapi.yaml".into(),
        );
        route_v2.contract = vec![ContractFact::Provider(ProviderFact {
            method: HttpMethod::Post,
            template: "/api/users".into(),
            handler: None,
            operation_id: Some("createUser".into()),
            origin: ProviderOrigin::OpenApi,
        })];
        let removed = g
            .replace_sensor_output(SensorOwner::OpenApiSensor, &[route_v2], &[])
            .unwrap();
        assert_eq!(removed, 0, "fresh insert: nothing to retract");
        assert!(g.find_node_by_name("POST /api/users").is_some());
        assert!(
            g.find_node_by_name("GET /api/users").is_none(),
            "the v1 route stays gone"
        );
    }

    /// `replace_sensor_output` only retracts nodes whose owner
    /// matches the one passed in. An `HttpRoute + Code` route (owned
    /// by `HttpSensor`) must survive an `OpenApiSensor` rescan that
    /// emits nothing.
    #[test]
    fn replace_sensor_output_leaves_other_owners_alone() {
        use crate::federation::contracts::model::{
            ContractFact, HttpMethod, ProviderFact, ProviderOrigin,
        };

        let g = db("lain_test_replace_sensor_owners");

        let mut code_route = GraphNode::new(
            NodeType::HttpRoute,
            "GET /api/users".into(),
            "routes.go".into(),
        );
        code_route.contract = vec![ContractFact::Provider(ProviderFact {
            method: HttpMethod::Get,
            template: "/api/users".into(),
            handler: None,
            operation_id: None,
            origin: ProviderOrigin::Code,
        })];
        g.insert_nodes_batch(&[code_route]).unwrap();

        // OpenApiSensor rescan with no operations must not delete
        // the Code-origin HttpRoute — it belongs to HttpSensor.
        let removed = g
            .replace_sensor_output(SensorOwner::OpenApiSensor, &[], &[])
            .unwrap();
        assert_eq!(
            removed, 0,
            "OpenApiSensor must not retract HttpSensor-owned nodes"
        );
        assert!(g.find_node_by_name("GET /api/users").is_some());
    }

    /// The `EntryPointSensor` owner wipes every node's `entry`
    /// field on every rescan (§6.6) and then re-applies its own.
    /// The wipe is the special-case branch in
    /// `replace_sensor_output`.
    #[test]
    fn replace_sensor_output_clears_entry_fields_for_entry_point_sensor() {
        let g = db("lain_test_replace_sensor_entry");
        let mut handler = GraphNode::new(
            NodeType::Function,
            "scheduledMonthlyReport".into(),
            "src/main.py".into(),
        );
        handler.entry = Some(crate::federation::contracts::model::EntryKind::Scheduled);
        g.insert_nodes_batch(std::slice::from_ref(&handler))
            .unwrap();

        let removed = g
            .replace_sensor_output(SensorOwner::EntryPointSensor, &[], &[])
            .unwrap();
        assert_eq!(removed, 0, "no nodes owned by EntryPointSensor yet");
        let after = g.get_node(&handler.id).unwrap().unwrap();
        assert!(
            after.entry.is_none(),
            "EntryPointSensor must clear every node's entry field"
        );
    }

    /// `sensor_owner_of` maps node type and contract variant per
    /// §6.1. Pre-schema-v3 nodes (no contract) have no owner.
    #[test]
    fn sensor_owner_of_returns_none_for_unowned_nodes() {
        let plain = GraphNode::new(NodeType::Function, "parse".into(), "src/x.rs".into());
        assert!(sensor_owner_of(&plain).is_none());
    }

    /// Payload schema files route to the sensor that emits them
    /// (`event_sensor` scans `*.avsc` and `*.schema.json`), while a
    /// plain `.json` OpenAPI spec stays with `OpenApiSensor`. Routing
    /// `*.schema.json` to OpenApiSensor would strand its nodes — that
    /// sensor never emits them, so `event_sensor`'s rescan could never
    /// retract them — and routing plain `.json` the other way would
    /// let `event_sensor`'s rescan retract `openapi.json` schemas.
    #[test]
    fn payload_schema_files_route_to_event_sensor_and_plain_json_stays_openapi() {
        use crate::federation::contracts::model::{ContractFact, Direction, FieldMeta, TypeDesc};

        let schema_at = |path: &str| {
            let mut n = GraphNode::new(NodeType::Schema, "Order".into(), path.into());
            n.contract = vec![ContractFact::Schema {
                direction: Direction::Payload,
            }];
            n
        };
        let field_at = |path: &str| {
            let mut n = GraphNode::new(NodeType::Field, "customer_id".into(), path.into());
            n.contract = vec![ContractFact::Field(FieldMeta {
                ty: TypeDesc::String,
                required: true,
                nullable: false,
                enum_values: None,
            })];
            n
        };

        for (path, want) in [
            ("schemas/order.avsc", Some(SensorOwner::EventSensor)),
            ("schemas/order.schema.json", Some(SensorOwner::EventSensor)),
            ("openapi.json", Some(SensorOwner::OpenApiSensor)),
        ] {
            assert_eq!(
                sensor_owner_of(&schema_at(path)),
                want,
                "Schema ownership for {path}"
            );
            assert_eq!(
                sensor_owner_of(&field_at(path)),
                want,
                "Field ownership for {path}"
            );
        }
    }
}

#[cfg(test)]
mod remove_by_id_tests {
    use super::*;

    /// The federated backend keys by global id, and two repos can share a file
    /// path, so removal there cannot go through the path index.
    #[test]
    fn remove_nodes_by_ids_drops_only_the_named_nodes() {
        let tmp = std::env::temp_dir().join("lain_test_rm_by_id");
        let _ = std::fs::remove_dir_all(&tmp);
        let g = GraphDatabase::new(&tmp).unwrap();

        let a = GraphNode::new(NodeType::Function, "a".into(), "src/x.rs".into());
        let b = GraphNode::new(NodeType::Function, "b".into(), "src/x.rs".into());
        let (a_id, b_id) = (a.id.clone(), b.id.clone());
        g.insert_nodes_batch(&[a, b]).unwrap();

        let removed = g.remove_nodes_by_ids(&[a_id]).unwrap();

        assert_eq!(removed, 1);
        assert!(g.find_node_by_name("a").is_none());
        assert!(
            g.find_node_by_name("b").is_some(),
            "sibling in same file survives"
        );
        assert!(
            g.get_node(&b_id).unwrap().is_some(),
            "survivor still resolves by id"
        );
    }

    #[test]
    fn batch_removal_preserves_stable_indices_and_survivor_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let g = GraphDatabase::new(&tmp.path().join("graph.bin")).unwrap();
        let nodes: Vec<_> = (0..6)
            .map(|i| GraphNode::new(NodeType::Function, format!("f{i}"), format!("src/{i}.rs")))
            .collect();
        g.insert_nodes_batch(&nodes).unwrap();
        let ids = vec![
            nodes[0].id.clone(),
            nodes[4].id.clone(),
            nodes[2].id.clone(),
        ];
        assert_eq!(g.remove_nodes_by_ids(&ids).unwrap(), 3);
        for (i, node) in nodes.iter().enumerate() {
            assert_eq!(g.get_node(&node.id).unwrap().is_some(), i % 2 == 1);
            assert_eq!(g.find_node_by_path(&node.path).is_some(), i % 2 == 1);
        }
    }

    /// Removing the last node for a path must clear the path entry too, or a
    /// later lookup resolves through a vacated slot.
    #[test]
    fn remove_nodes_by_ids_clears_emptied_path_entry() {
        let tmp = std::env::temp_dir().join("lain_test_rm_path_clear");
        let _ = std::fs::remove_dir_all(&tmp);
        let g = GraphDatabase::new(&tmp).unwrap();

        let only = GraphNode::new(NodeType::Function, "only".into(), "src/solo.rs".into());
        let id = only.id.clone();
        g.insert_nodes_batch(&[only]).unwrap();

        g.remove_nodes_by_ids(&[id]).unwrap();

        assert!(
            g.find_node_by_path("src/solo.rs").is_none(),
            "path entry cleared"
        );
    }
}

#[cfg(test)]
mod freshness_tests {
    use super::*;

    fn node_at(path: &str, scanned_at: i64) -> GraphNode {
        let mut n = GraphNode::new(NodeType::Function, "f".into(), path.into());
        n.last_lsp_sync = Some(scanned_at);
        n
    }

    #[test]
    fn absent_when_path_has_no_nodes() {
        let tmp = std::env::temp_dir().join("lain_test_fresh_absent");
        let _ = std::fs::remove_dir_all(&tmp);
        let g = GraphDatabase::new(&tmp).unwrap();
        assert_eq!(
            g.freshness(Path::new("/nowhere"), "src/nope.rs"),
            Freshness::Absent
        );
    }

    /// The signal that matters: a file edited but not committed is invisible to
    /// a commit-driven index, so mtime is the only thing that reveals it.
    #[test]
    fn dirty_when_file_is_newer_than_the_scan() {
        let ws = std::env::temp_dir().join("lain_test_fresh_dirty_ws");
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/a.rs"), "fn f() {}").unwrap();

        let tmp = std::env::temp_dir().join("lain_test_fresh_dirty");
        let _ = std::fs::remove_dir_all(&tmp);
        let g = GraphDatabase::new(&tmp).unwrap();
        // Scanned long ago; the file on disk is from just now.
        g.insert_nodes_batch(&[node_at("src/a.rs", 1)]).unwrap();

        match g.freshness(&ws, "src/a.rs") {
            Freshness::Dirty { .. } => {}
            other => panic!("expected Dirty, got {other:?}"),
        }
        assert!(g.freshness(&ws, "src/a.rs").note("src/a.rs").is_some());
    }

    #[test]
    fn fresh_when_scan_is_newer_than_the_file() {
        let ws = std::env::temp_dir().join("lain_test_fresh_ok_ws");
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/b.rs"), "fn f() {}").unwrap();

        let tmp = std::env::temp_dir().join("lain_test_fresh_ok");
        let _ = std::fs::remove_dir_all(&tmp);
        let g = GraphDatabase::new(&tmp).unwrap();
        let far_future = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            + 3600;
        g.insert_nodes_batch(&[node_at("src/b.rs", far_future)])
            .unwrap();

        assert_eq!(g.freshness(&ws, "src/b.rs"), Freshness::Fresh);
        // A current file must produce no banner — a note on every answer is
        // noise, and noise gets ignored.
        assert!(g.freshness(&ws, "src/b.rs").note("src/b.rs").is_none());
    }
}

#[cfg(test)]
mod anchor_hub_tests {
    use super::*;

    fn db(name: &str) -> GraphDatabase {
        let tmp = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&tmp);
        GraphDatabase::new(&tmp).unwrap()
    }

    fn func(name: &str, path: &str, lines: (u32, u32)) -> GraphNode {
        let mut n = GraphNode::new(NodeType::Function, name.into(), path.into());
        n.line_start = Some(lines.0);
        n.line_end = Some(lines.1);
        n
    }

    /// A trivial 1-line helper with 20 callers must rank BELOW a
    /// 30-line hub with 5 callers and 10 callees. This is the
    /// `as_str` problem: the old fan_in/(fan_out+1) formula put
    /// the helper on top; hub scoring must not.
    #[test]
    fn hub_outranks_trivial_helper() {
        let g = db("lain_test_anchor_hub");
        let helper = func("as_str", "src/util.rs", (10, 10));
        let hub = func("orchestrate", "src/core.rs", (1, 30));
        let mut nodes = vec![helper.clone(), hub.clone()];
        let mut edges = Vec::new();
        for i in 0..20 {
            let caller = func(&format!("caller{i}"), "src/a.rs", (1, 10));
            edges.push(GraphEdge::new(
                EdgeType::Calls,
                caller.id.clone(),
                helper.id.clone(),
            ));
            nodes.push(caller);
        }
        for i in 0..5 {
            let caller = func(&format!("hubcaller{i}"), "src/b.rs", (1, 10));
            edges.push(GraphEdge::new(
                EdgeType::Calls,
                caller.id.clone(),
                hub.id.clone(),
            ));
            nodes.push(caller);
        }
        for i in 0..10 {
            let callee = func(&format!("callee{i}"), "src/c.rs", (1, 10));
            edges.push(GraphEdge::new(
                EdgeType::Calls,
                hub.id.clone(),
                callee.id.clone(),
            ));
            nodes.push(callee);
        }
        g.insert_nodes_batch(&nodes).unwrap();
        for e in edges {
            g.upsert_edge(e).unwrap();
        }

        g.calculate_anchor_scores().unwrap();

        let helper_score = g
            .get_node(&helper.id)
            .unwrap()
            .unwrap()
            .anchor_score
            .unwrap();
        let hub_score = g.get_node(&hub.id).unwrap().unwrap().anchor_score.unwrap();
        assert!(
            hub_score > helper_score,
            "hub ({hub_score}) should outrank trivial helper ({helper_score})"
        );
        assert_eq!(hub_score, 100.0, "hub is the corpus max, normalizes to 100");
    }

    /// Types/structs/namespaces never rank as anchors — the handler
    /// filters them out anyway, so the scorer aligns with display.
    #[test]
    fn non_functions_score_zero() {
        let g = db("lain_test_anchor_nonfn");
        let s = GraphNode::new(NodeType::Struct, "Config".into(), "src/cfg.rs".into());
        let caller = func("use_cfg", "src/a.rs", (1, 10));
        let edge = GraphEdge::new(EdgeType::Calls, caller.id.clone(), s.id.clone());
        let sid = s.id.clone();
        g.insert_nodes_batch(&[s, caller]).unwrap();
        g.upsert_edge(edge).unwrap();

        g.calculate_anchor_scores().unwrap();

        let score = g.get_node(&sid).unwrap().unwrap().anchor_score.unwrap();
        assert_eq!(score, 0.0, "struct must score 0");
    }

    /// A leaf utility called by everyone but calling nothing is NOT an
    /// orchestration hub: calls_out=0 must zero the score. Live check
    /// on the lain repo showed `as_str` (91 callers, 0 callees) still
    /// ranking top-3 when the log used `2 +` (factor 1 for leaves).
    #[test]
    fn leaf_utility_scores_zero() {
        let g = db("lain_test_anchor_leaf");
        let leaf = func("as_str", "src/util.rs", (1, 10));
        let mut nodes = vec![leaf.clone()];
        let mut edges = Vec::new();
        for i in 0..50 {
            let caller = func(&format!("caller{i}"), "src/a.rs", (1, 10));
            edges.push(GraphEdge::new(
                EdgeType::Calls,
                caller.id.clone(),
                leaf.id.clone(),
            ));
            nodes.push(caller);
        }
        g.insert_nodes_batch(&nodes).unwrap();
        for e in edges {
            g.upsert_edge(e).unwrap();
        }

        g.calculate_anchor_scores().unwrap();

        let score = g.get_node(&leaf.id).unwrap().unwrap().anchor_score.unwrap();
        assert_eq!(score, 0.0, "leaf with calls_out=0 must score 0");
    }

    /// Test helpers are hubs of the test suite, not of the product.
    /// Live check: `make_test_graph` (tests/common) ranked #1 on the
    /// lain repo. Symbols under a `tests/` path never rank as anchors,
    /// and neither do the `*_tests.rs` / `tests.rs` file-stem
    /// conventions used for `#[cfg(test)]` modules under src/.
    #[test]
    fn test_code_scores_zero() {
        let g = db("lain_test_anchor_testcode");
        let test_hub = func("make_test_graph", "tests/common/mod.rs", (1, 60));
        let cfg_test_hub = func("make_test_graph", "src/server/graph_tests.rs", (1, 60));
        let caller = func("a_test", "tests/foo.rs", (1, 20));
        let callee = func("helper", "src/util.rs", (1, 8));
        let e1 = GraphEdge::new(EdgeType::Calls, caller.id.clone(), test_hub.id.clone());
        let e2 = GraphEdge::new(EdgeType::Calls, test_hub.id.clone(), callee.id.clone());
        let e3 = GraphEdge::new(EdgeType::Calls, caller.id.clone(), cfg_test_hub.id.clone());
        let e4 = GraphEdge::new(EdgeType::Calls, cfg_test_hub.id.clone(), callee.id.clone());
        let tid = test_hub.id.clone();
        let cid = cfg_test_hub.id.clone();
        g.insert_nodes_batch(&[test_hub, cfg_test_hub, caller, callee])
            .unwrap();
        for e in [e1, e2, e3, e4] {
            g.upsert_edge(e).unwrap();
        }

        g.calculate_anchor_scores().unwrap();

        let score = g.get_node(&tid).unwrap().unwrap().anchor_score.unwrap();
        assert_eq!(score, 0.0, "tests/ dir symbol must score 0");
        let score = g.get_node(&cid).unwrap().unwrap().anchor_score.unwrap();
        assert_eq!(score, 0.0, "*_tests.rs (cfg(test) module) must score 0");
    }

    /// Calls FROM test code don't make a production function an
    /// orchestration hub. Live check: `Default::default` impls ranked
    /// top-3 because fifty `test_*` functions call them.
    #[test]
    fn calls_from_test_code_do_not_count() {
        let g = db("lain_test_anchor_testcallers");
        let prod = func("default", "src/config.rs", (1, 15));
        let callee = func("helper", "src/util.rs", (1, 8));
        let mut nodes = vec![prod.clone(), callee.clone()];
        // calls_out = 1 so the leaf rule alone can't zero the score;
        // only the test-caller filter can.
        let mut edges = vec![GraphEdge::new(
            EdgeType::Calls,
            prod.id.clone(),
            callee.id.clone(),
        )];
        for i in 0..30 {
            let tcaller = func(&format!("test_caller{i}"), "tests/it.rs", (1, 10));
            edges.push(GraphEdge::new(
                EdgeType::Calls,
                tcaller.id.clone(),
                prod.id.clone(),
            ));
            nodes.push(tcaller);
        }
        g.insert_nodes_batch(&nodes).unwrap();
        for e in edges {
            g.upsert_edge(e).unwrap();
        }

        g.calculate_anchor_scores().unwrap();

        let score = g.get_node(&prod.id).unwrap().unwrap().anchor_score.unwrap();
        assert_eq!(score, 0.0, "called only from tests must score 0");
    }

    /// A Function and a Method sharing a name are the same anchor for
    /// a reader — `parse` the fn and `parse` the method showed up as
    /// two entries on the lain repo. Dedup is by name, not (name, kind).
    #[test]
    fn same_name_function_and_method_dedup_to_one() {
        let g = db("lain_test_anchor_namededup");
        let f = func("parse", "src/a.rs", (1, 30));
        let mut m = GraphNode::new(NodeType::Method, "parse".into(), "src/b.rs".into());
        m.line_start = Some(1);
        m.line_end = Some(30);
        let hub_caller = func("caller", "src/c.rs", (1, 20));
        let callee = func("helper", "src/util.rs", (1, 8));
        // Give both `parse` nodes the same score-relevant shape.
        let e1 = GraphEdge::new(EdgeType::Calls, hub_caller.id.clone(), f.id.clone());
        let e2 = GraphEdge::new(EdgeType::Calls, hub_caller.id.clone(), m.id.clone());
        let e3 = GraphEdge::new(EdgeType::Calls, f.id.clone(), callee.id.clone());
        let e4 = GraphEdge::new(EdgeType::Calls, m.id.clone(), callee.id.clone());
        g.insert_nodes_batch(&[f, m, hub_caller, callee]).unwrap();
        for e in [e1, e2, e3, e4] {
            g.upsert_edge(e).unwrap();
        }

        g.calculate_anchor_scores().unwrap();

        let anchors = g.find_anchors(10).unwrap();
        let parses = anchors.iter().filter(|n| n.name == "parse").count();
        assert_eq!(parses, 1, "function+method `parse` must dedup to one entry");
    }

    /// A function with `calls_in = 0` gets a baseline weight of
    /// `size_factor * 0.5`. Without this, every raw in a fixture
    /// where the LSP path didn't pick up calls is 0; `max_raw` is
    /// 0; every normalized score is 0; the sort is unstable at
    /// zero. Wishlist #14: `find_anchors` returned 0.000 for every
    /// function in small fixtures, the order came back arbitrary.
    ///
    /// The half-strength baseline keeps dead functions visible (so
    /// the user can see what was indexed) while ensuring any
    /// function with at least one caller outranks them:
    /// `calls_in >= 1 ∧ calls_out >= 1 ⇒ raw >= size_factor`,
    /// which strictly exceeds `0.5 * size_factor`.
    #[test]
    fn dead_function_baseline_weight() {
        let g = db("lain_test_anchor_baseline");
        // Big dead function — 16 lines, so size_factor = min(16/8, 1) = 1.0.
        let big_dead = func("big_dead", "src/util.rs", (1, 16));
        // Live hub — same size_factor (1.0), 1 caller, 1 callee.
        // raw = 1 * log2(2) * 1.0 ≈ 1.0 > 0.5 * 1.0 = 0.5 (big_dead).
        let hub = func("hub", "src/core.rs", (1, 16));
        let hub_caller = func("hub_caller", "src/a.rs", (1, 10));
        let hub_callee = func("hub_callee", "src/b.rs", (1, 10));
        let bid = big_dead.id.clone();
        let hid = hub.id.clone();
        let hid2 = hub.id.clone();
        let hid3 = hub.id.clone();
        let cid = hub_caller.id.clone();
        let lid = hub_callee.id.clone();
        g.insert_nodes_batch(&[big_dead, hub, hub_caller, hub_callee])
            .unwrap();
        g.upsert_edge(GraphEdge::new(EdgeType::Calls, cid, hid2))
            .unwrap();
        g.upsert_edge(GraphEdge::new(EdgeType::Calls, hid3, lid))
            .unwrap();

        g.calculate_anchor_scores().unwrap();

        let dead_score = g.get_node(&bid).unwrap().unwrap().anchor_score.unwrap();
        let hub_score = g.get_node(&hid).unwrap().unwrap().anchor_score.unwrap();
        assert!(
            dead_score > 0.0,
            "dead function must have a non-zero baseline ({dead_score}); \
             without it, every raw is 0 in a small fixture and the sort \
             is unstable at zero"
        );
        assert!(
            hub_score > dead_score,
            "live hub ({hub_score}) must outrank dead function \
             ({dead_score}) of identical size_factor"
        );
    }
}

#[cfg(test)]
mod clone_tests {
    use super::*;

    /// The tool context holds a clone taken at startup, before a cold index
    /// runs. When the id/path indices were copied rather than shared, that
    /// clone saw the nodes (shared `graph`) but none of their ids or paths:
    /// callers, blast radius and freshness all answered "nothing" for the
    /// whole first session on a new repo.
    /// A co-change pair is visible from both files, whichever path sorts
    /// first.
    #[test]
    fn co_change_partners_are_symmetric() {
        let tmp = std::env::temp_dir().join("lain_test_cochange_symmetric");
        let _ = std::fs::remove_dir_all(&tmp);
        let db = GraphDatabase::new(&tmp).unwrap();
        let ns = crate::schema::RepoNamespace::for_test();
        let files: Vec<GraphNode> = ["src/models.py", "src/sessions.py"]
            .iter()
            .map(|p| {
                let name = Path::new(p)
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .to_string();
                GraphNode::new_in(NodeType::File, name, p.to_string(), &ns)
            })
            .collect();
        db.insert_nodes_batch(&files).unwrap();
        db.insert_co_change_edges(&[("src/models.py".into(), "src/sessions.py".into(), 3)])
            .unwrap();
        assert_eq!(
            db.get_co_change_partners("src/sessions.py").unwrap(),
            vec![("src/models.py".to_string(), 3)]
        );
        assert_eq!(
            db.get_co_change_partners("src/models.py").unwrap(),
            vec![("src/sessions.py".to_string(), 3)]
        );
    }

    /// A graph written under another namespace (older Lain: random per
    /// process) is detected, and `reset` empties it for a full rebuild.
    #[test]
    fn a_graph_from_another_namespace_is_detected_and_reset() {
        let tmp = std::env::temp_dir().join("lain_test_namespace_mismatch");
        let _ = std::fs::remove_dir_all(&tmp);
        let mut db = GraphDatabase::new(&tmp).unwrap();
        let old_ns = crate::schema::RepoNamespace::fresh();
        let file = GraphNode::new_in(NodeType::File, "a.rs".into(), "src/a.rs".into(), &old_ns);
        db.insert_nodes_batch(&[file]).unwrap();
        db.set_last_commit("abc".into()).unwrap();

        db.set_namespace(old_ns);
        assert!(!db.minted_in_other_namespace(), "same namespace");
        db.set_namespace(crate::schema::RepoNamespace::from_workspace(&tmp));
        assert!(db.minted_in_other_namespace(), "different namespace");

        // A language server's FILE-kind symbol carries its line in its id;
        // it is not a sign of another namespace.
        let ns = crate::schema::RepoNamespace::from_workspace(&tmp);
        let lsp_file = GraphNode::new_in(NodeType::File, "b.rs".into(), "src/b.rs".into(), &ns)
            .with_location_in(0, 40, &ns);
        let fresh = GraphDatabase::new(&tmp.join("fresh")).unwrap();
        let mut fresh = fresh;
        fresh.set_namespace(ns);
        fresh.insert_nodes_batch(&[lsp_file]).unwrap();
        assert!(!fresh.minted_in_other_namespace(), "LSP file symbol");

        db.reset().unwrap();
        assert_eq!(db.get_stats(), (0, 0));
        assert!(!db.has_node_at_path("src/a.rs"));
        assert_eq!(db.get_last_commit().unwrap(), None);
    }

    #[test]
    fn clone_taken_before_indexing_sees_later_writes() {
        let tmp = std::env::temp_dir().join("lain_test_clone_shares_indices");
        let _ = std::fs::remove_dir_all(&tmp);
        let writer = GraphDatabase::new(&tmp).unwrap();
        let reader = writer.clone();

        let caller = GraphNode::new(NodeType::Function, "caller".into(), "src/a.rs".into());
        let callee = GraphNode::new(NodeType::Function, "callee".into(), "src/a.rs".into());
        let (caller_id, callee_id) = (caller.id.clone(), callee.id.clone());
        writer.insert_nodes_batch(&[caller, callee]).unwrap();
        writer
            .insert_edges_batch(&[GraphEdge::new(
                EdgeType::Calls,
                caller_id.clone(),
                callee_id.clone(),
            )])
            .unwrap();

        assert!(reader.get_node(&callee_id).unwrap().is_some(), "id lookup");
        let incoming = reader.get_edges_to(&callee_id).unwrap();
        assert_eq!(incoming.len(), 1, "edge visible through the clone");
        assert_eq!(incoming[0].source_id, caller_id);
        assert!(
            reader.has_node_at_path("src/a.rs"),
            "path index visible through the clone"
        );
    }
}

#[cfg(test)]
mod name_index_tests {
    //! A3 — invariants for the secondary `name_index` on `GraphDatabase`.
    //!
    //! The index is a thin lookup accelerator for the resolve phase; it
    //! must stay in sync with the graph through every mutation path
    //! (`insert_nodes_batch`, `replace_nodes_for_paths`,
    //! `remove_nodes_by_ids`, `upsert_node`). These tests pin that
    //! invariant: a stale entry that points at a vacated slot, or a
    //! missing entry for a live node, would either miss real refs or
    //! manufacture edges to ghosts. Either failure mode is silent at
    //! the call site, so we pin both halves explicitly.

    use super::*;
    use crate::schema::{GraphNode, NodeType};

    fn db(name: &str) -> GraphDatabase {
        let tmp = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&tmp);
        GraphDatabase::new(&tmp).unwrap()
    }

    fn func(name: &str, path: &str) -> GraphNode {
        GraphNode::new(NodeType::Function, name.into(), path.into())
    }

    /// `find_indices_by_name` returns the indices that were inserted,
    /// and `find_all_nodes_by_name` returns the matching node set in
    /// the same (path, id) order the previous linear-scan implementation
    /// produced.
    #[test]
    fn name_index_reflects_insert_nodes_batch() {
        let g = db("lain_test_name_index_insert");
        let alpha = func("alpha", "src/a.rs");
        let beta = func("beta", "src/b.rs");
        g.insert_nodes_batch(&[alpha.clone(), beta.clone()])
            .unwrap();

        let alpha_idx = g.find_indices_by_name("alpha");
        assert_eq!(
            alpha_idx.len(),
            1,
            "alpha must have exactly one entry in the name index"
        );
        let alpha_hits = g.find_all_nodes_by_name("alpha");
        assert_eq!(
            alpha_hits.len(),
            1,
            "alpha must surface from the name-keyed lookup"
        );
        assert_eq!(
            alpha_hits[0].id, alpha.id,
            "the lookup must return alpha's actual node"
        );

        let beta_idx = g.find_indices_by_name("beta");
        assert_eq!(beta_idx.len(), 1);
        assert_ne!(
            alpha_idx[0], beta_idx[0],
            "distinct nodes -> distinct indices"
        );

        assert!(
            g.find_indices_by_name("nonexistent").is_empty(),
            "unknown names must return an empty vec"
        );
    }

    /// Two nodes sharing the same name (common in the wild — eleven
    /// `fn parse` in this repo) must coexist in the name index with
    /// both indices present.
    #[test]
    fn name_index_handles_shared_names_across_paths() {
        let g = db("lain_test_name_index_shared");
        let p1 = func("parse", "src/a.rs");
        let p2 = func("parse", "src/b.rs");
        let p3 = func("parse", "src/c.rs");
        g.insert_nodes_batch(&[p1.clone(), p2.clone(), p3.clone()])
            .unwrap();

        let parse_indices = g.find_indices_by_name("parse");
        assert_eq!(
            parse_indices.len(),
            3,
            "all three `parse` nodes must be in the name index; got {}",
            parse_indices.len()
        );

        let nodes = g.find_all_nodes_by_name("parse");
        assert_eq!(nodes.len(), 3);
        // Sorted by (path, id) — same order the previous linear scan produced.
        assert_eq!(nodes[0].path, "src/a.rs");
        assert_eq!(nodes[1].path, "src/b.rs");
        assert_eq!(nodes[2].path, "src/c.rs");
    }

    /// Re-scanning a file replaces its nodes under the same id (deterministic)
    /// and the same name. The remove loop above must drop the stale name
    /// entry, and the insert loop must re-add it.
    #[test]
    fn name_index_stays_in_sync_after_replace_nodes_for_paths() {
        let g = db("lain_test_name_index_replace");
        let alpha = func("alpha", "src/a.rs");
        let beta = func("beta", "src/a.rs");
        g.insert_nodes_batch(&[alpha.clone(), beta.clone()])
            .unwrap();

        g.replace_nodes_for_paths(&["src/a.rs".to_string()], std::slice::from_ref(&alpha))
            .unwrap();

        let alpha_idx = g.find_indices_by_name("alpha");
        let beta_idx = g.find_indices_by_name("beta");
        assert_eq!(
            alpha_idx.len(),
            1,
            "alpha survives the replace and the name index reflects it"
        );
        assert!(
            beta_idx.is_empty(),
            "beta was removed; its name entry must be gone — got {} entries",
            beta_idx.len()
        );
    }

    /// A symbol that goes away under a name that another surviving node
    /// also uses must leave the name index with the right survivors, not
    /// leak the removed index.
    #[test]
    fn name_index_does_not_leak_removed_indices_on_replace() {
        let g = db("lain_test_name_index_replace_shared");
        let p1 = func("parse", "src/a.rs");
        let p2 = func("parse", "src/b.rs");
        g.insert_nodes_batch(&[p1.clone(), p2.clone()]).unwrap();
        let p2_idx_before = g.find_indices_by_name("parse")[1];
        assert_eq!(g.find_indices_by_name("parse").len(), 2);

        g.replace_nodes_for_paths(&["src/a.rs".to_string()], &[])
            .unwrap();

        let parse_idx = g.find_indices_by_name("parse");
        assert_eq!(
            parse_idx.len(),
            1,
            "the survivor must remain; got {} entries",
            parse_idx.len()
        );
        assert_eq!(
            parse_idx[0], p2_idx_before,
            "the survivor index must be the original src/b.rs parse"
        );
    }

    /// `remove_nodes_by_ids` mirrors the path_index cleanup for the name
    /// index. A removed id must drop its name entry.
    #[test]
    fn name_index_stays_in_sync_after_remove_nodes_by_ids() {
        let g = db("lain_test_name_index_remove_by_id");
        let a = func("alpha", "src/a.rs");
        let b = func("alpha", "src/b.rs");
        g.insert_nodes_batch(&[a.clone(), b.clone()]).unwrap();
        assert_eq!(g.find_indices_by_name("alpha").len(), 2);

        g.remove_nodes_by_ids(std::slice::from_ref(&a.id)).unwrap();

        let alpha_idx = g.find_indices_by_name("alpha");
        assert_eq!(
            alpha_idx.len(),
            1,
            "one alpha remains; name index must reflect exactly that"
        );
        let survivors = g.find_all_nodes_by_name("alpha");
        assert_eq!(survivors.len(), 1);
        assert_eq!(survivors[0].id, b.id);
    }

    /// `upsert_node` (the single-node sibling of `insert_nodes_batch`)
    /// must keep the index in sync too. The federated backend uses this
    /// path, so a regression here would corrupt cross-repo lookups.
    /// The federation resolver regression test
    /// (`runtime_trace::server::tests::federation_resolver_narrows_via_code_repo_attribute`)
    /// exercises the cross-clone propagation end-to-end; this unit test
    /// pins the single-handle invariant.
    #[test]
    fn name_index_stays_in_sync_after_upsert_node() {
        let g = db("lain_test_name_index_upsert");
        g.upsert_node(func("alpha", "src/a.rs")).unwrap();
        assert_eq!(g.find_indices_by_name("alpha").len(), 1);

        // Upsert with the same id (deterministic) but a different path
        // — this is the rename case. Same name, same id, different
        // path; the name entry stays (id is the key, name is the
        // secondary index key), path entry updates.
        let mut renamed = func("alpha", "src/c.rs");
        renamed.id = func("alpha", "src/a.rs").id;
        g.upsert_node(renamed).unwrap();
        assert_eq!(
            g.find_indices_by_name("alpha").len(),
            1,
            "rename under the same id/name keeps the entry count at 1"
        );
    }

    /// Cloning the database must share the name index (Arc<DashMap<…>>).
    /// The federation tests rely on this — the per-repo db is cloned
    /// out of `FederatedIndex` and indexed via `upsert_node`, and
    /// subsequent reads via the original handle must see those writes.
    /// DashMap's `Clone` is a deep copy of the shards; without the
    /// `Arc` wrap, mutations would diverge across handles and the
    /// resolver would silently miss every node.
    #[test]
    fn name_index_propagates_across_clones() {
        let g = db("lain_test_name_index_clone");
        let handle = g.clone();
        g.upsert_node(func("alpha", "src/a.rs")).unwrap();

        let via_handle = handle.find_indices_by_name("alpha");
        assert_eq!(
            via_handle.len(),
            1,
            "a clone must see the upsert; got {} entries",
            via_handle.len()
        );
    }
}

#[cfg(test)]
mod load_from_disk_name_index_tests {
    //! A3 — `load_from_disk` must rebuild `name_index` from the loaded
    //! petgraph nodes. Without this, `find_indices_by_name` and
    //! `find_all_nodes_by_name` return empty until the next indexing
    //! pass repopulates them. The pre-fix code went through
    //! `graph.node_weights()` for name lookups and didn't depend on
    //! the secondary index, so the rebuild was implicit. Post-fix the
    //! secondary index is authoritative; the rebuild must be explicit.

    use super::*;
    use crate::schema::{GraphNode, NodeType};

    /// Persist a small graph, load it fresh, and assert that
    /// `find_node_by_name` works on the loaded instance without any
    /// indexing pass. Pre-fix this test was a no-op (the lookup
    /// used `node_weights()`); post-fix it's the contract that pins
    /// the rebuild in `load_from_disk`.
    #[test]
    fn name_index_is_rebuilt_on_load_from_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("graph.bin");
        let writer = GraphDatabase::new(&path).expect("db");
        let alpha = GraphNode::new(NodeType::Function, "alpha".into(), "src/a.rs".into());
        let beta = GraphNode::new(NodeType::Function, "beta".into(), "src/b.rs".into());
        writer
            .insert_nodes_batch(&[alpha.clone(), beta.clone()])
            .expect("insert");
        writer.save_to_disk_sync().expect("save");

        // Fresh load from the same path. The new instance shares
        // no `name_index` with the writer.
        drop(writer);
        let reader = GraphDatabase::new(&path).expect("reload");
        assert_eq!(reader.node_count(), 2, "two nodes survive the round trip");

        // `find_node_by_name` must work immediately. Pre-fix this
        // test was a no-op (the lookup went through petgraph);
        // post-fix it's the regression test for the rebuild.
        let alpha_hits = reader.find_all_nodes_by_name("alpha");
        assert_eq!(
            alpha_hits.len(),
            1,
            "name_index must be rebuilt on load — got {} hits",
            alpha_hits.len()
        );
        assert_eq!(alpha_hits[0].id, alpha.id);

        let beta_hits = reader.find_all_nodes_by_name("beta");
        assert_eq!(beta_hits.len(), 1);
        assert_eq!(beta_hits[0].id, beta.id);

        // `find_indices_by_name` is the lower-level lookup the
        // resolve phase uses; it must work too.
        assert_eq!(reader.find_indices_by_name("alpha").len(), 1);
        assert_eq!(reader.find_indices_by_name("beta").len(), 1);
        assert!(
            reader.find_node_by_name("missing").is_none(),
            "unknown names still return None"
        );
    }
}

// ─── Call-graph publication stamp across save/load ─────────────────────────
//
// The stamp (`calls_published_for`) is the honesty gate behind
// `get_capabilities.call_graph`. A persist can land mid-pass — the map
// phase saves after every batch flush, before the resolve phases re-insert
// `Calls` edges — so the on-disk graph may hold replaced nodes without
// their call edges. A warm boot must restore the stamp the save recorded,
// never infer `ready` from `last_commit`.

#[cfg(test)]
mod calls_published_persist_tests {
    use super::*;
    use crate::schema::{GraphNode, NodeType};

    fn caller_callee() -> (GraphNode, GraphNode) {
        let caller = GraphNode::new(NodeType::Function, "caller".into(), "src/a.rs".into());
        let callee = GraphNode::new(NodeType::Function, "callee".into(), "src/b.rs".into());
        (caller, callee)
    }

    /// A kill mid-reduce, simulated deterministically at the state level:
    /// a complete pass is committed and saved, then a second pass clears
    /// the stamp and replaces nodes (taking their `Calls` edges) before its
    /// resolve phase runs — and the process dies at the batch flush's save.
    /// The warm boot must NOT report the call graph published: the loaded
    /// graph answers `get_call_sites("callee")` with a false leaf, so the
    /// capability must stay `warming_up` until a pass completes.
    ///
    /// RED before the persisted stamp: `apply_state_loaded` inferred the
    /// stamp from `last_commit` (the previous complete commit), so the
    /// warm boot published `ready` over the torn graph — the bug on the
    /// restart path.
    #[test]
    fn a_mid_pass_save_does_not_publish_call_graph_on_warm_boot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("graph.bin");
        let (caller, callee) = caller_callee();

        // Complete pass at commit-a: nodes + `Calls` edge + stamp + commit.
        let db = GraphDatabase::new(&path).expect("db");
        db.insert_nodes_batch(&[caller.clone(), callee.clone()])
            .expect("insert");
        db.insert_edge(&GraphEdge::new(
            EdgeType::Calls,
            caller.id.clone(),
            callee.id.clone(),
        ))
        .expect("call edge");
        db.mark_calls_published("commit-a");
        db.set_last_commit("commit-a".into()).expect("commit");
        db.save_to_disk_sync().expect("save complete pass");
        assert_eq!(db.calls_published_for().as_deref(), Some("commit-a"));

        // Second pass starts rewriting nodes for commit-b: the stamp is
        // cleared at pass start, `replace_nodes_for_paths` takes the old
        // node's incident `Calls` edge with it, and the batch flush saves
        // before the resolve phase re-inserts call edges.
        db.clear_calls_published();
        let mut caller_b = caller.clone();
        caller_b.line_start = Some(1);
        db.replace_nodes_for_paths(&[caller.path.clone()], &[caller_b])
            .expect("replace caller");
        assert!(
            db.get_edges_from(&caller.id).unwrap().is_empty(),
            "precondition: the replacement dropped the Calls edge"
        );
        db.save_to_disk_sync().expect("mid-pass save");
        drop(db);

        // Warm boot after the kill: the persisted graph is torn and the
        // stamp was cleared when it was written.
        let booted = GraphDatabase::new(&path).expect("warm boot");
        assert_eq!(
            booted.get_last_commit().expect("last_commit").as_deref(),
            Some("commit-a"),
            "precondition: last_commit still names the previous complete commit"
        );
        assert_eq!(
            booted.calls_published_for(),
            None,
            "warm boot must not publish the call graph over a mid-pass save: \
             the loaded graph answers get_call_sites('callee') as a false leaf"
        );
    }

    /// The restore path consults the persisted stamp, not `last_commit`:
    /// a state whose stamp names a different commit than `last_commit`
    /// reloads with the stamp it was saved under. RED before the persisted
    /// stamp, which unconditionally overwrote the gate with `last_commit`.
    #[test]
    fn warm_boot_restores_the_persisted_stamp_not_last_commit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("graph.bin");
        let (caller, callee) = caller_callee();

        let db = GraphDatabase::new(&path).expect("db");
        db.insert_nodes_batch(&[caller, callee]).expect("insert");
        db.mark_calls_published("stamp-commit");
        db.set_last_commit("last-commit".into()).expect("commit");
        db.save_to_disk_sync().expect("save");
        drop(db);

        let booted = GraphDatabase::new(&path).expect("warm boot");
        assert_eq!(
            booted.calls_published_for().as_deref(),
            Some("stamp-commit")
        );
        assert_eq!(
            booted.get_last_commit().expect("last_commit").as_deref(),
            Some("last-commit")
        );
    }

    /// A state WITHOUT the stamp field — the bytes an older Lain wrote —
    /// loads cleanly and falls back to the pre-stamp inference (published
    /// for `last_commit`), so existing graphs are not stuck at `WarmingUp`
    /// on every warm boot. This is the old-format-load proof: no
    /// `PATH_FORMAT_VERSION` bump, no `lain reindex` required.
    #[test]
    fn a_pre_stamp_graph_loads_and_infers_publication_from_last_commit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("graph.bin");
        let (caller, callee) = caller_callee();

        let db = GraphDatabase::new(&path).expect("db");
        db.insert_nodes_batch(&[caller, callee]).expect("insert");
        db.mark_calls_published("commit-a");
        db.set_last_commit("commit-a".into()).expect("commit");

        // Rewrite the file in the pre-stamp wire layout, exactly as an
        // older Lain would have left it.
        let state = db.build_state();
        let bytes = persist::encode_pre_stamp_state_for_tests(
            state.graph,
            state.index_map,
            state.last_commit,
        )
        .expect("encode pre-stamp");
        std::fs::write(&path, &bytes).expect("write pre-stamp graph");
        drop(db);

        let booted = GraphDatabase::new(&path).expect("warm boot pre-stamp");
        assert_eq!(
            booted.calls_published_for().as_deref(),
            Some("commit-a"),
            "a pre-stamp graph must fall back to the last_commit inference, \
             not stay unpublished"
        );
        assert_eq!(booted.node_count(), 2);
    }
}

// ─── Task 9 — BFS depth-gate regression tests
//
//     The mutation harness reports 4 survivors in
//     `src/server/graph/mod.rs`, all on the same class:
//     `if current_depth >= max_depth { continue; }` (and the
//     `if next_depth >= min_depth` variant in `traverse`).
//     A mutation `>=` → `>` walks one extra hop. The cases
//     below pin a chain of length 3 and assert each BFS
//     returns exactly the nodes the depth window allows —
//     one more node would be a regression. The four BFS
//     variants covered: `traverse`, `subgraph_around`,
//     `bfs_from`, and the inner-`next_depth` check in
//     `traverse`.

#[cfg(test)]
mod bfs_depth_gate_tests {
    use super::*;
    use crate::schema::{GraphNode, NodeType};
    use std::collections::HashSet;

    /// Build a fresh graph with a linear chain
    ///   start -> a -> b -> c
    /// of `Module` nodes connected by `EdgeType::Calls`. Returns
    /// the `GraphDatabase` and the node ids in hop order. A
    /// 4-hop chain lets the `>=` vs `>` distinction on a
    /// `max_depth=2` cap actually matter (with a 3-hop chain
    /// the cap never fires).
    fn build_four_hop_chain(tag: &str) -> (GraphDatabase, [String; 4]) {
        let dir = std::env::temp_dir().join(format!("lain_bfs_depth_{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        let g = GraphDatabase::new(&dir).expect("graph");
        let mk = |name: &str, path: &str| {
            let mut n = GraphNode::new(NodeType::Module, name.into(), path.into());
            n.id = GraphNode::generate_id(
                &NodeType::Module,
                path,
                name,
                Some(1),
                &RepoNamespace::for_test(),
            );
            n
        };
        let start = mk("start", "src/start.rs");
        let a = mk("a", "src/a.rs");
        let b = mk("b", "src/b.rs");
        let c = mk("c", "src/c.rs");
        let ids = [start.id.clone(), a.id.clone(), b.id.clone(), c.id.clone()];
        g.insert_nodes_batch(&[start, a, b, c]).unwrap();
        let state = g.build_state();
        let s = state.index_map[&ids[0]];
        let ai = state.index_map[&ids[1]];
        let bi = state.index_map[&ids[2]];
        let ci = state.index_map[&ids[3]];
        let mut state = state;
        state.graph.add_edge(
            s,
            ai,
            GraphEdge::new(EdgeType::Calls, ids[0].clone(), ids[1].clone()),
        );
        state.graph.add_edge(
            ai,
            bi,
            GraphEdge::new(EdgeType::Calls, ids[1].clone(), ids[2].clone()),
        );
        state.graph.add_edge(
            bi,
            ci,
            GraphEdge::new(EdgeType::Calls, ids[2].clone(), ids[3].clone()),
        );
        std::fs::write(&g.persistence_path, persist::encode_state(&state).unwrap()).unwrap();
        g.load_from_disk().unwrap();
        (g, ids)
    }

    /// Shorter 3-hop chain for cases where the depth cap does
    /// not need to fire — used by the success-side assertions
    /// that pin the inclusion contract.
    fn build_three_hop_chain(tag: &str) -> (GraphDatabase, [String; 3]) {
        let dir = std::env::temp_dir().join(format!("lain_bfs_depth3_{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        let g = GraphDatabase::new(&dir).expect("graph");
        let mk = |name: &str, path: &str| {
            let mut n = GraphNode::new(NodeType::Module, name.into(), path.into());
            n.id = GraphNode::generate_id(
                &NodeType::Module,
                path,
                name,
                Some(1),
                &RepoNamespace::for_test(),
            );
            n
        };
        let start = mk("start", "src/start.rs");
        let a = mk("a", "src/a.rs");
        let b = mk("b", "src/b.rs");
        let ids = [start.id.clone(), a.id.clone(), b.id.clone()];
        g.insert_nodes_batch(&[start, a, b]).unwrap();
        let state = g.build_state();
        let s = state.index_map[&ids[0]];
        let ai = state.index_map[&ids[1]];
        let bi = state.index_map[&ids[2]];
        let mut state = state;
        state.graph.add_edge(
            s,
            ai,
            GraphEdge::new(EdgeType::Calls, ids[0].clone(), ids[1].clone()),
        );
        state.graph.add_edge(
            ai,
            bi,
            GraphEdge::new(EdgeType::Calls, ids[1].clone(), ids[2].clone()),
        );
        std::fs::write(&g.persistence_path, persist::encode_state(&state).unwrap()).unwrap();
        g.load_from_disk().unwrap();
        (g, ids)
    }

    #[test]
    fn bfs_from_max_depth_one_returns_one_neighbor_not_two() {
        // `bfs_from(start, 1)` should visit exactly the start's
        // direct neighbor (depth 1). The 3-hop chain's `b` is at
        // depth 2 and must NOT appear. A mutation `>=`→`>` would
        // walk one extra hop and return both `a` and `b`.
        let (g, ids) = build_three_hop_chain("bfs_from");
        let results = g.bfs_from(&ids[0], 1);
        let names: HashSet<String> = results.into_iter().map(|(n, _, _)| n.name).collect();
        assert_eq!(
            names,
            HashSet::from(["a".to_string()]),
            "max_depth=1 must return exactly one neighbor, got: {:?}",
            names
        );
    }

    #[test]
    fn bfs_from_max_depth_two_returns_both_neighbors() {
        // The positive counterpart: at max_depth=2 the BFS
        // returns both `a` (depth 1) and `b` (depth 2). This
        // pins the contract on the success side, so a future
        // mutation that breaks the depth cap from the other
        // direction (e.g. early termination) trips the test.
        let (g, ids) = build_three_hop_chain("bfs_from_pos");
        let results = g.bfs_from(&ids[0], 2);
        let names: HashSet<String> = results.into_iter().map(|(n, _, _)| n.name).collect();
        assert_eq!(
            names,
            HashSet::from(["a".to_string(), "b".to_string()]),
            "max_depth=2 must return both neighbors, got: {:?}",
            names
        );
    }

    #[test]
    fn traverse_with_range_one_two_does_not_walk_depth_three() {
        // `traverse(start, Calls, 1..2, Outgoing)` returns the
        // depth-1 and depth-2 nodes reachable from `start` —
        // `a` and `b` in a 4-hop chain. The depth-3 node
        // (`c`) must NOT appear. The relevant gate is line
        // 1258 (`current_depth >= max_depth`); mutated to
        // `>`, the BFS walks into `c` as well, and the
        // result is {a, b, c} instead of {a, b}.
        // (The start itself is never in the result because
        // the BFS only adds nodes reached via an edge.)
        let (g, ids) = build_four_hop_chain("traverse");
        let nodes = g
            .traverse(&ids[0], EdgeType::Calls, 1..2, Direction::Outgoing)
            .expect("traverse");
        let names: HashSet<String> = nodes.into_iter().map(|n| n.name).collect();
        assert_eq!(
            names,
            HashSet::from(["a".to_string(), "b".to_string()]),
            "traverse 1..2 must yield depth-1 and depth-2 only, got: {:?}",
            names
        );
    }

    #[test]
    fn traverse_with_range_one_four_includes_depth_three_node() {
        // Success side: range `1..4` returns all three
        // reachable nodes from `start` (a, b, c). With a
        // 4-hop chain, the depth cap (`max_depth = 4`)
        // does not fire — `c` is at depth 3 and 3 < 4.
        // This pins the inclusion contract so a
        // regression that drops the depth-3 node is caught.
        let (g, ids) = build_four_hop_chain("traverse_pos");
        let nodes = g
            .traverse(&ids[0], EdgeType::Calls, 1..4, Direction::Outgoing)
            .expect("traverse");
        let names: HashSet<String> = nodes.into_iter().map(|n| n.name).collect();
        assert_eq!(
            names,
            HashSet::from(["a".to_string(), "b".to_string(), "c".to_string()]),
            "traverse 1..4 must yield all three reachable nodes, got: {:?}",
            names
        );
    }

    #[test]
    fn traverse_with_range_two_three_returns_exactly_the_window() {
        // Min side of the window: `if next_depth >= min_depth`
        // (line 1281). Window [2,3] on the 4-node chain
        // start -> a -> b -> c must return exactly {b, c}.
        // Mutated to `>`, the node at exactly min_depth is
        // dropped and the walk returns one hop too few:
        // {c} instead of {b, c}.
        let (g, ids) = build_four_hop_chain("traverse_min");
        let nodes = g
            .traverse(&ids[0], EdgeType::Calls, 2..3, Direction::Outgoing)
            .expect("traverse");
        let names: HashSet<String> = nodes.into_iter().map(|n| n.name).collect();
        assert_eq!(
            names,
            HashSet::from(["b".to_string(), "c".to_string()]),
            "traverse 2..3 must yield exactly the depth-2 and depth-3 nodes, got: {:?}",
            names
        );
    }

    #[test]
    fn subgraph_around_radius_one_includes_only_one_hop() {
        // `subgraph_around(start, 1)` should include the center
        // plus 1-hop neighbors (2 nodes total). The relevant
        // gate is line 1343 (`current_depth >= radius`); mutated
        // to `>`, the BFS walks into the 2-hop node and
        // returns 3 nodes.
        let (g, ids) = build_three_hop_chain("subgraph");
        let sub = g.subgraph_around(&ids[0], 1).expect("subgraph");
        let names: HashSet<String> = sub.into_iter().map(|(n, _)| n.name).collect();
        assert_eq!(
            names,
            HashSet::from(["start".to_string(), "a".to_string()]),
            "radius=1 must include center + 1-hop only, got: {:?}",
            names
        );
    }

    #[test]
    fn subgraph_around_radius_two_includes_two_hops() {
        // Success side: radius=2 includes all 3 nodes. This
        // pins the success contract so a regression that
        // short-circuits early (e.g. on a different gate) is
        // caught.
        let (g, ids) = build_three_hop_chain("subgraph_pos");
        let sub = g.subgraph_around(&ids[0], 2).expect("subgraph");
        let names: HashSet<String> = sub.into_iter().map(|(n, _)| n.name).collect();
        assert_eq!(
            names,
            HashSet::from(["start".to_string(), "a".to_string(), "b".to_string()]),
            "radius=2 must include center + 2 hops, got: {:?}",
            names
        );
    }
}

#[cfg(test)]
mod survivor_pin_tests {
    //! Fixtures for the mutation survivors measured in
    //! `scripts/mutation-baseline.json` — each test pins one
    //! comparison so flipping its operator fails a test.

    use super::*;
    use crate::federation::contracts::model::{ContractFact, FieldReadFact, FieldReadOrigin};

    fn db(tag: &str) -> GraphDatabase {
        let tmp = std::env::temp_dir().join(format!("lain_survivor_{tag}"));
        let _ = std::fs::remove_dir_all(&tmp);
        GraphDatabase::new(&tmp).unwrap()
    }

    /// Line-range lookup: both boundaries of a symbol's span are
    /// inclusive, and a line outside the span matches nothing.
    #[test]
    fn location_range_boundaries_are_inclusive() {
        let g = db("loc_range");
        let mut span = GraphNode::new(NodeType::Function, "span".into(), "src/lines.rs".into());
        span.line_start = Some(1);
        span.line_end = Some(10);
        g.insert_nodes_batch(std::slice::from_ref(&span)).unwrap();

        assert!(
            g.get_node_at_location("src/lines.rs", 1).is_some(),
            "line_start == line must be inside the symbol"
        );
        assert!(
            g.get_node_at_location("src/lines.rs", 10).is_some(),
            "line_end == line must be inside the symbol"
        );
        assert!(
            g.get_node_at_location("src/lines.rs", 50).is_none(),
            "a symbol spanning 1..=10 must not match line 50"
        );
    }

    /// Linear Contains chain of `hops` edges out of `main`.
    /// Returns the database and the node ids in hop order.
    fn build_deep_chain(tag: &str, hops: usize) -> (GraphDatabase, Vec<String>) {
        let dir = std::env::temp_dir().join(format!("lain_survivor_chain_{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        let g = GraphDatabase::new(&dir).expect("graph");
        let mut ids = Vec::with_capacity(hops + 1);
        let mut nodes = Vec::with_capacity(hops + 1);
        for i in 0..=hops {
            let name = if i == 0 {
                "main".to_string()
            } else {
                format!("h{i}")
            };
            let n = GraphNode::new(NodeType::Function, name, format!("src/h{i}.rs"));
            ids.push(n.id.clone());
            nodes.push(n);
        }
        g.insert_nodes_batch(&nodes).unwrap();
        let edges: Vec<GraphEdge> = (0..hops)
            .map(|i| GraphEdge::new(EdgeType::Contains, ids[i].clone(), ids[i + 1].clone()))
            .collect();
        g.insert_edges_batch(&edges).unwrap();
        (g, ids)
    }

    /// The BFS walks `Contains` children from `main`/`App`, stops at
    /// the depth-50 cap, and leaves anything past the cap unassigned.
    #[test]
    fn calculate_depths_caps_at_fifty_and_walks_contains_only() {
        let (g, ids) = build_deep_chain("cap", 50);
        g.calculate_depths().unwrap();
        let depth = |i: usize| g.get_node(&ids[i]).unwrap().unwrap().depth_from_main;

        assert_eq!(depth(0), Some(0), "the entry point seeds at depth 0");
        assert_eq!(
            depth(1),
            Some(1),
            "only Contains children are walked: the first hop is depth 1"
        );
        assert_eq!(depth(49), Some(49), "the chain walks up to the cap");
        assert_eq!(
            depth(50),
            None,
            "a node past the depth-50 cap stays unassigned"
        );
    }

    /// `find_entry_points` returns exactly the nodes named `main`
    /// or `App` — nothing else, neither name dropped.
    #[test]
    fn find_entry_points_is_exactly_main_and_app() {
        let g = db("entry_points");
        let nodes = ["main", "App", "other"]
            .iter()
            .enumerate()
            .map(|(i, name)| {
                GraphNode::new(NodeType::Function, (*name).into(), format!("src/f{i}.rs"))
            })
            .collect::<Vec<_>>();
        g.insert_nodes_batch(&nodes).unwrap();

        let mut found: Vec<String> = g
            .find_entry_points()
            .unwrap()
            .into_iter()
            .map(|n| n.name)
            .collect();
        found.sort();
        assert_eq!(
            found,
            vec!["App".to_string(), "main".to_string()],
            "only main and App are entry points"
        );
    }

    #[test]
    fn repo_scope_filters_names_without_pruning_cross_repo_edges() {
        let dir = tempfile::tempdir().unwrap();
        let graph = GraphDatabase::new(&dir.path().join("graph.bin")).unwrap();
        let repo = |name: &str| crate::federation::repo_id::RepoId::new(name).unwrap();
        let billing_id = crate::federation::repo_id::GlobalId::new(
            &repo("billing"),
            NodeType::Function,
            "src/lib.rs",
            "shared",
            Some(0),
        )
        .as_str()
        .to_string();
        let orders_id = crate::federation::repo_id::GlobalId::new(
            &repo("orders"),
            NodeType::Function,
            "src/lib.rs",
            "shared",
            Some(0),
        )
        .as_str()
        .to_string();
        let mut billing = GraphNode::new(NodeType::Function, "shared".into(), "src/lib.rs".into());
        billing.id = billing_id.clone();
        billing.repo_id = Some("billing".into());
        let mut orders = GraphNode::new(NodeType::Function, "shared".into(), "src/lib.rs".into());
        orders.id = orders_id.clone();
        orders.repo_id = Some("orders".into());
        graph.insert_nodes_batch(&[billing, orders]).unwrap();
        graph
            .insert_edges_batch(&[GraphEdge::new(
                EdgeType::Calls,
                billing_id,
                orders_id.clone(),
            )])
            .unwrap();

        let mut scoped = graph.clone();
        scoped.set_symbol_repo_scope("billing");
        let matches = scoped.find_all_nodes_by_name("shared");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].repo_id.as_deref(), Some("billing"));
        assert_eq!(scoped.all_edges().len(), 1);
        assert!(scoped.get_node(&orders_id).unwrap().is_some());
    }

    /// A `FieldRef` whose `FieldRead` was minted by the GraphQL
    /// consumer belongs to `GraphqlConsumerSensor`, not the
    /// `FieldAccessSensor` catch-all (and vice versa).
    #[test]
    fn field_read_origin_decides_field_ref_ownership() {
        let mk = |origin: FieldReadOrigin| {
            let mut n = GraphNode::new(
                NodeType::FieldRef,
                "customer_id".into(),
                "src/api.ts".into(),
            );
            n.contract = vec![ContractFact::FieldRead(FieldReadFact {
                chain: "customer_id".parse().unwrap(),
                exact: true,
                origin,
                operation: None,
            })];
            n
        };

        assert_eq!(
            sensor_owner_of(&mk(FieldReadOrigin::GraphqlConsumer)),
            Some(SensorOwner::GraphqlConsumerSensor),
            "graphql_consumer's FieldRef must not fall through to field_access"
        );
        assert_eq!(
            sensor_owner_of(&mk(FieldReadOrigin::FieldAccess)),
            Some(SensorOwner::FieldAccessSensor),
            "field_access's FieldRef keeps the catch-all owner"
        );
    }

    /// Re-scanning a file must restore every incoming edge captured
    /// from untouched files — one per edge type, not just the first.
    #[test]
    fn replace_restores_each_preserved_incoming_edge_type() {
        let g = db("replace_incoming");
        let caller = GraphNode::new(NodeType::Function, "caller".into(), "src/other.rs".into());
        let callee = GraphNode::new(NodeType::Function, "callee".into(), "src/probe.rs".into());
        let (caller_id, callee_id) = (caller.id.clone(), callee.id.clone());
        g.insert_nodes_batch(&[caller, callee.clone()]).unwrap();
        g.insert_edges_batch(&[
            GraphEdge::new(EdgeType::Calls, caller_id.clone(), callee_id.clone()),
            GraphEdge::new(EdgeType::Uses, caller_id, callee_id.clone()),
        ])
        .unwrap();

        g.replace_nodes_for_paths(&["src/probe.rs".to_string()], &[callee])
            .unwrap();

        let incoming = g.get_edges_to(&callee_id).unwrap();
        assert_eq!(
            incoming.len(),
            2,
            "both preserved incoming edge types must come back: {incoming:?}"
        );
        assert!(
            incoming.iter().any(|e| e.edge_type == EdgeType::Calls),
            "the Calls edge was not restored: {incoming:?}"
        );
        assert!(
            incoming.iter().any(|e| e.edge_type == EdgeType::Uses),
            "the Uses edge was not restored: {incoming:?}"
        );
    }

    /// One edge per (source, target, type): re-inserting the same
    /// triple is a no-op, a different type on the same pair is added.
    #[test]
    fn insert_edges_batch_dedups_by_edge_type_only() {
        let g = db("batch_dedup");
        let a = GraphNode::new(NodeType::Function, "a".into(), "src/a.rs".into());
        let b = GraphNode::new(NodeType::Function, "b".into(), "src/b.rs".into());
        let (a_id, b_id) = (a.id.clone(), b.id.clone());
        g.insert_nodes_batch(&[a, b]).unwrap();

        g.insert_edges_batch(&[GraphEdge::new(EdgeType::Calls, a_id.clone(), b_id.clone())])
            .unwrap();
        assert_eq!(g.edge_count(), 1);

        g.insert_edges_batch(&[GraphEdge::new(EdgeType::Calls, a_id.clone(), b_id.clone())])
            .unwrap();
        assert_eq!(
            g.edge_count(),
            1,
            "re-inserting the same (pair, type) must not duplicate"
        );

        g.insert_edges_batch(&[GraphEdge::new(EdgeType::Contains, a_id, b_id)])
            .unwrap();
        assert_eq!(
            g.edge_count(),
            2,
            "a different edge type on the same pair must be added"
        );
    }

    /// `site` is in the dedup identity for the per-SITE leg types:
    /// two `Produces`/`Consumes` legs of the same (pair, type) must
    /// BOTH survive, or the second site's `SourceSite` is silently
    /// dropped. The identical leg (same site) still dedupes.
    #[test]
    fn insert_edges_batch_keeps_site_variants_on_the_same_pair() {
        use crate::federation::contracts::model::SourceSite;
        let g = db("batch_dedup_sites");
        let a = GraphNode::new(NodeType::Function, "a".into(), "src/a.rs".into());
        let b = GraphNode::new(NodeType::Topic, "kafka/t".into(), "src/a.rs".into());
        let (a_id, b_id) = (a.id.clone(), b.id.clone());
        g.insert_nodes_batch(&[a, b]).unwrap();

        let leg = |line: u32| {
            let mut e = GraphEdge::new(EdgeType::Produces, a_id.clone(), b_id.clone());
            e.site = Some(SourceSite {
                path: "src/a.rs".into(),
                line,
            });
            e
        };
        g.insert_edges_batch(&[leg(2)]).unwrap();
        g.insert_edges_batch(&[leg(3)]).unwrap();
        assert_eq!(
            g.edge_count(),
            2,
            "one edge per site: a second site's SourceSite must not be \
             collapsed into the first"
        );

        g.insert_edges_batch(&[leg(3)]).unwrap();
        assert_eq!(
            g.edge_count(),
            2,
            "the identical leg (same site) must still dedupe"
        );
    }

    /// Pair-scope for non-leg types is unchanged even when they carry
    /// a `site`: the SQL sensor's `ReadsTable`/`WritesTable` contract
    /// is ONE edge per `(function, table)` regardless of which
    /// statement's site landed on it
    /// (`tests/sql_tables.rs::d4_cte_subselect_join_emit_reads_to_every_table`).
    #[test]
    fn insert_edges_batch_collapses_site_variants_for_pair_scoped_types() {
        use crate::federation::contracts::model::SourceSite;
        let g = db("batch_dedup_pair_scope");
        let a = GraphNode::new(NodeType::Function, "a".into(), "src/a.rs".into());
        let b = GraphNode::new(NodeType::Table, "users".into(), "src/a.rs".into());
        let (a_id, b_id) = (a.id.clone(), b.id.clone());
        g.insert_nodes_batch(&[a, b]).unwrap();

        let leg = |line: u32| {
            let mut e = GraphEdge::new(EdgeType::ReadsTable, a_id.clone(), b_id.clone());
            e.site = Some(SourceSite {
                path: "src/a.rs".into(),
                line,
            });
            e
        };
        g.insert_edges_batch(&[leg(2)]).unwrap();
        g.insert_edges_batch(&[leg(3)]).unwrap();
        assert_eq!(
            g.edge_count(),
            1,
            "a pair-scoped type must still collapse across sites"
        );
    }

    /// `upsert_edge` is idempotent per (pair, type) and still admits
    /// a different type between the same two nodes.
    #[test]
    fn upsert_edge_is_idempotent_per_type_and_admits_other_types() {
        let g = db("upsert_types");
        let a = GraphNode::new(NodeType::Function, "a".into(), "src/a.rs".into());
        let b = GraphNode::new(NodeType::Function, "b".into(), "src/b.rs".into());
        let (a_id, b_id) = (a.id.clone(), b.id.clone());
        g.insert_nodes_batch(&[a, b]).unwrap();

        g.upsert_edge(GraphEdge::new(EdgeType::Calls, a_id.clone(), b_id.clone()))
            .unwrap();
        assert_eq!(g.edge_count(), 1);

        g.upsert_edge(GraphEdge::new(EdgeType::Calls, a_id.clone(), b_id.clone()))
            .unwrap();
        assert_eq!(
            g.edge_count(),
            1,
            "the same upsert twice must stay one edge"
        );

        g.upsert_edge(GraphEdge::new(EdgeType::Contains, a_id, b_id))
            .unwrap();
        assert_eq!(
            g.edge_count(),
            2,
            "a different edge type must not be treated as a duplicate"
        );
    }

    /// `upsert_edge` shares `same_edge_identity` with
    /// `insert_edges_batch` — WAL replay routes `UpsertEdge` through
    /// this method, so a looser key here would silently drop a per-site
    /// leg on every crash recovery.
    #[test]
    fn upsert_edge_keeps_site_variants_on_the_same_pair() {
        use crate::federation::contracts::model::SourceSite;
        let g = db("upsert_sites");
        let a = GraphNode::new(NodeType::Function, "a".into(), "src/a.rs".into());
        let b = GraphNode::new(NodeType::Topic, "kafka/t".into(), "src/a.rs".into());
        let (a_id, b_id) = (a.id.clone(), b.id.clone());
        g.insert_nodes_batch(&[a, b]).unwrap();

        let leg = |line: u32| {
            let mut e = GraphEdge::new(EdgeType::Produces, a_id.clone(), b_id.clone());
            e.site = Some(SourceSite {
                path: "src/a.rs".into(),
                line,
            });
            e
        };
        g.upsert_edge(leg(2)).unwrap();
        g.upsert_edge(leg(3)).unwrap();
        assert_eq!(
            g.edge_count(),
            2,
            "replay must keep both per-site legs on the same pair"
        );
        g.upsert_edge(leg(3)).unwrap();
        assert_eq!(g.edge_count(), 2, "the identical leg must still dedupe");
    }

    /// `find_path` reports the path it actually walked.
    #[test]
    fn find_path_returns_the_route_it_walked() {
        let g = db("find_path");
        let a = GraphNode::new(NodeType::Function, "a".into(), "src/a.rs".into());
        let b = GraphNode::new(NodeType::Function, "b".into(), "src/b.rs".into());
        let (a_id, b_id) = (a.id.clone(), b.id.clone());
        g.insert_nodes_batch(&[a, b]).unwrap();
        g.insert_edges_batch(&[GraphEdge::new(EdgeType::Calls, a_id.clone(), b_id.clone())])
            .unwrap();

        let path = g.find_path(&a_id, &b_id).unwrap();
        assert_eq!(path.len(), 2, "a direct call is a two-node path");
        assert_eq!(path[0].id, a_id, "the path starts at `from`");
        assert_eq!(path[1].id, b_id, "the path ends at `to`");
    }

    /// `calls_in` / `calls_out` count `Calls` edges only; the
    /// parallel `Uses` / `Imports` / `Contains` edges on the same
    /// nodes must not be counted.
    #[test]
    fn anchor_calls_counters_count_only_calls_edges() {
        let g = db("anchor_calls");
        let f = GraphNode::new(NodeType::Function, "f".into(), "src/f.rs".into());
        let callee = GraphNode::new(NodeType::Function, "g".into(), "src/g.rs".into());
        let x = GraphNode::new(NodeType::Function, "x".into(), "src/x.rs".into());
        let file = GraphNode::new(NodeType::File, "g.rs".into(), "src/g.rs".into());
        let (f_id, g_id) = (f.id.clone(), callee.id.clone());
        let (x_id, file_id) = (x.id.clone(), file.id.clone());
        g.insert_nodes_batch(&[f, callee, x, file]).unwrap();
        g.insert_edges_batch(&[
            // g: one Calls incoming, two wrong-type incoming.
            GraphEdge::new(EdgeType::Calls, f_id.clone(), g_id.clone()),
            GraphEdge::new(EdgeType::Uses, x_id.clone(), g_id.clone()),
            GraphEdge::new(EdgeType::Contains, file_id.clone(), g_id.clone()),
            // f: one Calls outgoing, two wrong-type outgoing.
            GraphEdge::new(EdgeType::Uses, f_id.clone(), x_id),
            GraphEdge::new(EdgeType::Imports, f_id.clone(), file_id),
        ])
        .unwrap();

        g.calculate_anchor_scores().unwrap();

        let f_node = g.get_node(&f_id).unwrap().unwrap();
        let g_node = g.get_node(&g_id).unwrap().unwrap();
        assert_eq!(f_node.calls_out, Some(1), "f calls exactly one callee");
        assert_eq!(g_node.calls_in, Some(1), "g has exactly one caller");
        assert_eq!(
            f_node.fan_out,
            Some(3),
            "fan_out counts every outgoing edge"
        );
        assert_eq!(g_node.fan_in, Some(3), "fan_in counts every incoming edge");
    }

    /// `incoming_calls` answers "who Calls this" — a non-Calls edge
    /// into the same node must be ignored.
    #[test]
    fn incoming_calls_lists_only_calls_callers() {
        let g = db("incoming_calls");
        let caller = GraphNode::new(NodeType::Function, "caller".into(), "src/caller.rs".into());
        let callee = GraphNode::new(NodeType::Function, "callee".into(), "src/callee.rs".into());
        let file = GraphNode::new(NodeType::File, "callee.rs".into(), "src/callee.rs".into());
        let (caller_id, callee_id) = (caller.id.clone(), callee.id.clone());
        let file_id = file.id.clone();
        g.insert_nodes_batch(&[caller, callee, file]).unwrap();
        g.insert_edges_batch(&[
            GraphEdge::new(EdgeType::Calls, caller_id.clone(), callee_id.clone()),
            GraphEdge::new(EdgeType::Contains, file_id, callee_id.clone()),
        ])
        .unwrap();

        assert_eq!(
            g.incoming_calls(&callee_id),
            vec![caller_id.clone()],
            "only the Calls source counts as a caller (Contains must be ignored)"
        );
    }

    /// `calls_http_pairs` reports `CallsHttp` edges only.
    #[test]
    fn calls_http_pairs_lists_only_callshttp_edges() {
        let g = db("calls_http");
        let route = GraphNode::new(NodeType::HttpRoute, "/users".into(), "src/r.rs".into());
        let handler = GraphNode::new(NodeType::Function, "list".into(), "src/h.rs".into());
        let (route_id, handler_id) = (route.id.clone(), handler.id.clone());
        g.insert_nodes_batch(&[route, handler]).unwrap();
        g.insert_edges_batch(&[
            GraphEdge::new(EdgeType::CallsHttp, route_id.clone(), handler_id.clone()),
            GraphEdge::new(EdgeType::Calls, handler_id.clone(), route_id.clone()),
        ])
        .unwrap();

        assert_eq!(
            g.calls_http_pairs(),
            vec![(route_id, handler_id)],
            "the plain Calls edge must not leak into the CallsHttp pair list"
        );
    }

    /// `get_file_node` finds the `File` node even when other node
    /// types share the path index entry.
    #[test]
    fn get_file_node_returns_the_file_node_among_siblings() {
        let g = db("file_node");
        let file = GraphNode::new(NodeType::File, "a.rs".into(), "src/a.rs".into());
        let symbol = GraphNode::new(NodeType::Function, "thing".into(), "src/a.rs".into());
        g.insert_nodes_batch(&[file, symbol]).unwrap();

        let found = g
            .get_file_node("src/a.rs")
            .expect("the path has a File node");
        assert_eq!(found.node_type, NodeType::File, "must be the File node");
        assert_eq!(found.name, "a.rs");
    }

    /// `has_references_from` needs an outgoing `Calls` or `Uses`
    /// edge — any other edge type is not a reference.
    #[test]
    fn has_references_from_requires_an_outgoing_calls_or_uses_edge() {
        let g = db("has_refs");
        let x = GraphNode::new(NodeType::Function, "x".into(), "src/x.rs".into());
        let z = GraphNode::new(NodeType::Function, "z".into(), "src/z.rs".into());
        let y = GraphNode::new(NodeType::Function, "y".into(), "src/y.rs".into());
        let w = GraphNode::new(NodeType::Function, "w".into(), "src/w.rs".into());
        let (x_id, z_id, y_id, w_id) = (x.id.clone(), z.id.clone(), y.id.clone(), w.id.clone());
        g.insert_nodes_batch(&[x, z, y, w]).unwrap();
        g.insert_edges_batch(&[
            GraphEdge::new(EdgeType::Calls, x_id.clone(), y_id.clone()),
            GraphEdge::new(EdgeType::Uses, z_id.clone(), y_id.clone()),
        ])
        .unwrap();

        assert!(
            g.has_references_from(&x_id),
            "an outgoing Calls edge is a reference"
        );
        assert!(
            g.has_references_from(&z_id),
            "an outgoing Uses edge is a reference"
        );
        assert!(
            !g.has_references_from(&w_id),
            "a node with no outgoing edges has no references"
        );
    }
}

/// #302: the co-change failure annotation must survive clones (the tool
/// context holds a clone taken at startup), be cleared by a later
/// successful pass, and be forgotten by `reset` (which wipes the edges
/// the next full build will regenerate).
#[cfg(test)]
mod cochange_failure_tests {
    use super::*;

    fn db(name: &str) -> GraphDatabase {
        let tmp = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&tmp);
        GraphDatabase::new(&tmp).unwrap()
    }

    #[test]
    fn failure_recorded_cleared_and_shared_across_clones() {
        let g = db("lain_test_cochange_failure");
        assert_eq!(g.cochange_failure(), None, "fresh graph has no failure");

        g.record_cochange_failure("git sensor wedged");
        assert_eq!(
            g.cochange_failure().as_deref(),
            Some("git sensor wedged"),
            "recorded failure must be readable"
        );

        let clone = g.clone();
        assert_eq!(
            clone.cochange_failure().as_deref(),
            Some("git sensor wedged"),
            "clones share the annotation (tool context holds a clone)"
        );

        clone.clear_cochange_failure();
        assert_eq!(
            g.cochange_failure(),
            None,
            "a successful pass (clear) is visible from every handle"
        );
    }

    #[test]
    fn reset_forgets_a_stale_failure() {
        let g = db("lain_test_cochange_failure_reset");
        g.record_cochange_failure("git sensor wedged");
        g.reset().unwrap();
        assert_eq!(
            g.cochange_failure(),
            None,
            "reset wipes edges and the stale failure with them"
        );
    }
}

#[cfg(test)]
mod mutant_kills {
    use super::*;
    use crate::server::ingest::scan::StaticFileRef;

    fn db() -> (tempfile::TempDir, GraphDatabase) {
        let dir = tempfile::tempdir().unwrap();
        let db = GraphDatabase::new(&dir.path().join("graph.bin")).unwrap();
        (dir, db)
    }

    fn node(id: &str, kind: NodeType, path: &str) -> GraphNode {
        let mut n = GraphNode::new(kind, id.into(), path.into());
        n.id = id.into();
        n
    }

    fn static_ref(file: &str, name: &str) -> StaticFileRef {
        StaticFileRef {
            file_path: file.into(),
            source_line: 1,
            target_name: name.into(),
            edge_type: EdgeType::Calls,
            foreign_receiver: false,
            self_receiver: false,
            qualifier: None,
        }
    }

    #[test]
    fn has_node_and_upsert_nodes_batch_see_inserted_nodes() {
        let (_dir, db) = db();
        assert!(!db.has_node("a"));
        db.upsert_nodes_batch(vec![node("a", NodeType::Function, "src/a.rs")])
            .unwrap();
        assert!(db.has_node("a"));
        assert!(!db.has_node("b"));
    }

    #[test]
    fn nodes_of_types_returns_only_the_requested_types() {
        let (_dir, db) = db();
        db.upsert_nodes_batch(vec![
            node("f", NodeType::Function, "src/a.rs"),
            node("file", NodeType::File, "src/a.rs"),
        ])
        .unwrap();
        let functions = db.nodes_of_types(&[NodeType::Function]);
        assert_eq!(functions.len(), 1);
        assert_eq!(functions[0].id, "f");
        assert!(db.nodes_of_types(&[]).is_empty());
    }

    #[test]
    fn a_retracted_sensor_node_stays_gone_after_reopen() {
        use crate::federation::contracts::model::{
            ContractFact, HttpMethod, ProviderFact, ProviderOrigin,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("graph.bin");
        let route = {
            let mut node = GraphNode::new(
                NodeType::HttpRoute,
                "GET /api/users".into(),
                "openapi.yaml".into(),
            );
            node.contract = vec![ContractFact::Provider(ProviderFact {
                method: HttpMethod::Get,
                template: "/api/users".into(),
                handler: None,
                operation_id: Some("listUsers".into()),
                origin: ProviderOrigin::OpenApi,
            })];
            node
        };
        {
            let db = GraphDatabase::new(&path).unwrap();
            db.replace_sensor_output(SensorOwner::OpenApiSensor, &[route], &[])
                .unwrap();
            db.save_to_disk_sync().unwrap();
            // Retract the route without saving: only the WAL records it.
            let removed = db
                .replace_sensor_output(SensorOwner::OpenApiSensor, &[], &[])
                .unwrap();
            assert_eq!(removed, 1);
        }
        let reopened = GraphDatabase::new(&path).unwrap();
        assert!(
            reopened.find_node_by_name("GET /api/users").is_none(),
            "the retraction must survive a restart"
        );
    }

    #[test]
    fn cached_static_refs_round_trip_and_update_only_when_present() {
        let (_dir, db) = db();
        assert!(db.get_cached_static_refs().is_none());
        // Updating without a cache does nothing.
        db.update_cached_static_refs(
            &HashSet::new(),
            &HashSet::new(),
            &[static_ref("src/a.rs", "f")],
        );
        assert!(db.get_cached_static_refs().is_none());

        db.set_cached_static_refs(vec![
            static_ref("src/a.rs", "f"),
            static_ref("src/b.rs", "g"),
            static_ref("src/c.rs", "h"),
        ]);
        assert_eq!(db.get_cached_static_refs().unwrap().len(), 3);

        // Rescan a.rs, keep b.rs tracked, and drop c.rs from the tracked set.
        let rescanned: HashSet<String> = ["src/a.rs".to_string()].into();
        let tracked: HashSet<String> = ["src/a.rs".to_string(), "src/b.rs".to_string()].into();
        db.update_cached_static_refs(&rescanned, &tracked, &[static_ref("src/a.rs", "f2")]);
        let refs = db.get_cached_static_refs().unwrap();
        let names: Vec<&str> = refs.iter().map(|r| r.target_name.as_str()).collect();
        assert!(names.contains(&"g"), "{names:?}");
        assert!(names.contains(&"f2"), "{names:?}");
        assert!(
            !names.contains(&"f"),
            "rescanned refs are replaced: {names:?}"
        );
        assert!(
            !names.contains(&"h"),
            "untracked refs are pruned: {names:?}"
        );
    }
}

#[cfg(test)]
mod index_build_stamp_tests {
    use super::*;

    #[test]
    fn a_saved_graph_is_stamped_with_the_build_that_wrote_it() {
        let dir = tempfile::tempdir().unwrap();
        let db = GraphDatabase::new(&dir.path().join("graph.bin")).unwrap();
        db.set_last_commit("abc".into()).unwrap();
        db.save_to_disk_sync().unwrap();
        let build = crate::server::build_info::INDEX_BUILD_ID;
        assert_eq!(db.stored_index_build().as_deref(), Some(build));
        assert!(db.was_written_by_build(build));
    }

    #[test]
    fn a_graph_stamped_by_another_build_is_not_this_build() {
        let dir = tempfile::tempdir().unwrap();
        let db = GraphDatabase::new(&dir.path().join("graph.bin")).unwrap();
        db.set_last_commit("abc".into()).unwrap();
        db.save_to_disk_sync().unwrap();
        assert!(!db.was_written_by_build("0.0.0-deadbeef"));
    }

    #[test]
    fn a_graph_without_a_stamp_is_not_this_build() {
        let dir = tempfile::tempdir().unwrap();
        let db = GraphDatabase::new(&dir.path().join("graph.bin")).unwrap();
        db.set_last_commit("abc".into()).unwrap();
        db.save_to_disk_sync().unwrap();
        std::fs::remove_file(db.index_build_stamp_path()).unwrap();
        assert!(!db.was_written_by_build(crate::server::build_info::INDEX_BUILD_ID));
    }
}
