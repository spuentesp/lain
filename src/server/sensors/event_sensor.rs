//! Event sensor (§6.7, stretch goal).
//!
//! Detects message-bus and scheduler subscriptions / publications:
//!
//! - kafkajs / confluent-kafka (Node/TypeScript): `producer.send({ topic })`
//!   and `consumer.run({ topic })` / `consumer.subscribe({ topics: [..] })`.
//! - confluent_kafka (Python): `consumer.subscribe(["topic"])` — the
//!   literal topic list on the `subscribe` call.
//! - aiokafka (Python): `AIOKafkaProducer(...)`, `KafkaConsumer(...)`,
//!   `.send(topic=..., ...)`.
//! - rdkafka (Rust): `FutureProducer::send(record, ...)` where the
//!   `record` carries the topic name in its `topic` field, plus
//!   `StreamConsumer::subscribe(&[...])`.
//! - kafka-go (Go): `producer.SendMessage(&kafka.Message{Topic: "..."})`
//!   and `consumer.SubscribeTopics("...")`.
//! - pika (Python): `basic_publish(routing_key=...)`,
//!   `basic_consume(queue=...)`, `queue_declare(queue=...)` — mint
//!   `amqp/<queue>` topics (broker derived from the framework id).
//! - amqplib (Node/TS): `channel.publish(exchange, routingKey, ...)`
//!   and `channel.consume(queue, ...)` — same `amqp/<queue>` shape.
//! - Celery (Python): `@app.task` and `@shared_task` decorators make the
//!   decorated function a scheduled topic named after its qualified
//!   module path.
//! - NestJS (TypeScript): `@Cron('0 0 * * *')` decorator marks the
//!   following function as a scheduled topic.
//!
//! Each `(broker, topic)` pair mints ONE canonical `Topic` hub node per
//! repo (id anchored on [`TOPIC_ANCHOR`] with the label alone — no path,
//! no line) and each detected site hangs a `Produces` (publishers) or
//! `Consumes` (subscribers) edge with `SourceSite` provenance off that
//! hub. Topic names are extracted from string literals and same-file
//! `const` / `let` constant assignments (§6.7 "same-file constants").
//! Dynamic topic names are NOT silently invisible: a producer-side
//! dynamic name is dropped (no `(broker, name)` to anchor a hub on —
//! a hub with the sentinel would falsely advertise a provider that
//! never resolves); a consumer-side dynamic name emits a synthetic
//! per-site `Function` node carrying a `TopicConsumerFact` whose
//! `name` is [`TOPIC_DYNAMIC_SENTINEL`] (`<dynamic>`), and
//! `TopicDispatch` returns `Unresolved { reason: DynamicTopic, .. }`
//! for it — the joiner pushes that call onto
//! `coverage.unnormalized` next to the existing HTTP `Unnormalized`
//! arm. See `docs/protocol-coverage.md`, "Dynamic topic names".
//!
//! After site emission the sensor also walks payload schema files
//! (`*.avsc`, `*.schema.json`): each parses into a `Schema` node with
//! `Field` children (the same shape `grpc_provider_sensor` emits for
//! proto messages), and a schema that names an already-emitted topic
//! gets the `Topic → Schema` `PayloadSchema` edge that feeds the
//! payload arm of the contract join (`field_join.rs`).
//!
//! Adding another bus or job queue (MQTT, NATS, Redis, SQS, …) is a
//! detection-pattern addition only — the hub model is broker-generic
//! (`Topic { broker, name }`). The recipe, with a real pattern-entry
//! template and the tests to mirror, lives in
//! `docs/protocol-coverage.md` ("Recipe: adding a bus without new
//! design"), which also names the config-extraction follow-up.
//!
//! The sensor runs at phase 2 so `Topic` nodes exist before the
//! joiner binds consumer services to producer services (§7.7). It
//! publishes through `replace_sensor_output(EventSensor, …)` so a
//! rescan retracts only its own previous output (§6.1).

use crate::error::LainError;
use crate::federation::contracts::coverage::UnresolvedRecord;
use crate::federation::contracts::model::{
    ContractFact, QnxPayloadFact, QnxServerFact, QnxServerSite, SourceSite, UnresolvedReason,
};
use crate::graph::{graph_path, GraphDatabase, SensorOwner};
use crate::schema::{EdgeProvenance, EdgeType, GraphEdge, GraphNode, NodeType, RepoNamespace};
use crate::server::sensors::env_sensor::{self, EnvLookup, ScalarBindingIndex};
use crate::server::sensors::event_wrappers::{self, WrapperDef, WrapperIndex};
use crate::server::sensors::patterns::Patterns;
use crate::server::sensors::payload_schema::{
    parse_avro_schema, parse_c_structs, parse_json_schema,
};
use crate::server::sensors::qnx_c;
use crate::server::sensors::util::{self, Lang};
use crate::server::sensors::util_tokenize::strip_line_comment;
use crate::server::sensors::ScanReport;
use crate::server::sensors::SensorEntry;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

type TopicIdioms = (
    Vec<util::CompiledIdiom>,
    Vec<util::CompiledIdiom>,
    Vec<util::CompiledIdiom>,
);

/// Whole-file prefilters for one language's idioms (see [`util::IdiomGate`]):
/// `producers` gates the wrapper pre-pass, `all` gates site detection.
struct IdiomGates {
    producers: util::IdiomGate,
    all: util::IdiomGate,
}

/// A language's compiled idioms plus the gates built from them.
type LangIdioms = (Lang, TopicIdioms, IdiomGates);

#[cfg(test)]
thread_local! {
    static IDIOM_SET_COMPILE_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

const DEFAULT_BROKER: &str = "kafka";

/// Hub identity anchor — the `path` component of the hub's ID only.
/// A `Topic` hub's id is
/// `generate_id(Topic, TOPIC_ANCHOR, "{broker}/{topic}", None, ns)` —
/// the label alone — so every publish/subscribe site in the repo
/// converges on ONE node per `(broker, topic)`. Site provenance lives
/// on the `Produces`/`Consumes` edges (`site: SourceSite { path, line }`),
/// one edge per site. The node RECORD keeps `path` = a real site file
/// (see `emit_sites`): `prune_orphans` drops nodes whose path is not a
/// tracked file. `tests/event_hub_e2e.rs` pins this literal.
const TOPIC_ANCHOR: &str = "<topics>";

/// What the regex extractor finds in a single file. `topic` is the
/// literal name when extractable; `dynamic` means the topic arg is a
/// non-literal expression (`x`, `f()`, ...).
#[derive(Debug, Clone, PartialEq, Eq)]
struct DetectedSite {
    kind: SiteKind,
    topic: Option<String>,
    broker: String,
    line: u32,
    /// Set on the sites of the QNX message-passing idioms.
    qnx: Option<QnxSite>,
    /// Optional enclosing-symbol name resolved against the graph; only
    /// set when the sensor found one (`Function` / `Method` covering
    /// the line).
    owner_name: Option<String>,
}

/// What a QNX call does with its path.
#[derive(Debug, Clone, PartialEq, Eq)]
enum QnxSite {
    /// `resmgr_attach` or `name_attach`.
    Register {
        call: String,
        directory: bool,
        default_path: bool,
    },
    /// `name_open` or `open`: proves a dependency on the path, not a message.
    Connect,
    Send {
        payload_type: Option<String>,
    },
}

const QNX_SEND_IDIOM: &str = "qnx-msgsend";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SiteKind {
    Produces,
    Consumes,
    Scheduled,
}

// ─── Top-level sensor ────────────────────────────────────────────────

pub struct EventSensor;

// Topic events ride on the `EntryPoints` bucket so counts surface in
// `run_all` without growing the enum. Phase 2 (§6.7 / §7.7): needs the
// joiner's service table to know which repo a `Topic` belongs to.
impl crate::server::sensors::Sensor for EventSensor {
    fn name(&self) -> &'static str {
        "event"
    }
    fn count_field(&self) -> crate::server::sensors::SensorCountField {
        crate::server::sensors::SensorCountField::EntryPoints
    }
    fn phase(&self) -> u8 {
        2
    }
    fn scan(
        &self,
        graph: &GraphDatabase,
        root: &Path,
        namespace: &RepoNamespace,
    ) -> Result<usize, LainError> {
        scan_workspace_event(graph, root, namespace)
    }
    fn scan_with_report(
        &self,
        graph: &GraphDatabase,
        root: &Path,
        namespace: &RepoNamespace,
    ) -> Result<ScanReport, LainError> {
        scan_workspace_event_with_report(graph, root, namespace)
    }
}
inventory::submit!(SensorEntry(&EventSensor));

// ─── Workspace scan ──────────────────────────────────────────────────

pub fn scan_workspace_event(
    graph: &GraphDatabase,
    root: &Path,
    namespace: &RepoNamespace,
) -> Result<usize, LainError> {
    scan_workspace_event_with_report(graph, root, namespace).map(|r| r.emitted)
}

/// Like [`scan_workspace_event`], and also reports the producer sites whose
/// topic could not be resolved, as `UnresolvedReason::DynamicTopic`, for the
/// coverage ledger. Consumer sites are not counted here: they reach the
/// joiner through the dynamic-topic sentinel node and are reported there.
pub fn scan_workspace_event_with_report(
    graph: &GraphDatabase,
    root: &Path,
    namespace: &RepoNamespace,
) -> Result<ScanReport, LainError> {
    if graph.is_read_only() {
        return Ok(ScanReport::default());
    }

    // Load once per scan so every site uses the same repo-local patterns.
    let patterns = Patterns::with_overrides(root)?;
    let mut idioms: Vec<LangIdioms> = Vec::new();

    let mut all_nodes: Vec<GraphNode> = Vec::new();
    let mut all_edges: Vec<GraphEdge> = Vec::new();
    // Hub ids minted in this scan. One `Topic` node per (broker, topic)
    // per repo — pushed once no matter how many sites reference it
    // (per REPO scan, not per file: two files publishing one topic
    // share the hub).
    let mut emitted_topic_ids: BTreeSet<String> = BTreeSet::new();
    let mut producer_gaps = ProducerGaps::default();
    let mut qnx_servers: BTreeMap<String, QnxServerFact> = BTreeMap::new();
    let mut repo_headers: Option<BTreeSet<String>> = None;
    // The env sensor runs first (phase 0), so its scalar channel is populated.
    let env = env_sensor::scalar_bindings_for(root);
    let phase_started = std::time::Instant::now();
    let mut stage = SiteStageTimes::default();
    // Go package scope is read from every `.go` file before the site walk, so a
    // reference to another package's value resolves regardless of walk order.
    let go_files: Vec<(std::path::PathBuf, Arc<str>)> = util::scan_files(root, |p| {
        (p.extension().and_then(|e| e.to_str()) == Some("go")).then_some(())
    })
    .map(|(p, c, _)| (p, c))
    .collect();
    let go_scopes = go_constant_scopes(root, &go_files, &env);
    stage.go_scopes = phase_started.elapsed();
    // Wrappers are read in a pass of their own, so a call site in one file
    // resolves against a wrapper defined in any other file.
    let wrappers_started = std::time::Instant::now();
    let wrappers = collect_wrappers(root, &patterns, &mut idioms);
    stage.wrappers = wrappers_started.elapsed();
    let wrapper_gate = util::IdiomGate::for_literals(wrappers.keys().map(String::as_str));

    let mut header_structs = HeaderStructs::new();
    for (path, content, ext) in crate::server::sensors::util::scan_files(root, file_extension) {
        let ext = ext.as_str();
        let Some(lang) = ext_to_lang(ext) else {
            continue;
        };
        let index = topic_idioms_index(&mut idioms, &patterns, lang);
        // A file no idiom (and no wrapper name) can match yields no sites:
        // skip the per-line walk entirely.
        if !idioms[index].2.all.may_match(&content) && !wrapper_gate.may_match(&content) {
            stage.skipped += 1;
            continue;
        }
        stage.scanned += 1;
        let path_str = graph_path(root, &path);
        let t = std::time::Instant::now();
        let mut constants = collect_same_file_constants(&content, ext, &env);
        let mut headers = Vec::new();
        if lang == Lang::C {
            let known = repo_headers.get_or_insert_with(|| headers_of(root));
            headers = quoted_headers(&content, &path_str, root, known);
            for (_, text) in &headers {
                for (name, value) in collect_same_file_constants(text, "h", &env) {
                    constants.entry(name).or_insert(value);
                }
            }
        }
        let mut gaps = collect_env_gaps(&content, ext, &env);
        stage.constants += t.elapsed();
        if ext == "go" {
            if let Some(scope) = go_scopes.get(&dir_key(root, &path)) {
                for (key, value) in &scope.values {
                    constants
                        .entry(key.clone())
                        .or_insert_with(|| value.clone());
                }
                for (key, reason) in &scope.gaps {
                    gaps.entry(key.clone()).or_insert(*reason);
                }
            }
        }
        let mut unresolved_producers: Vec<(u32, Option<String>)> = Vec::new();
        let t = std::time::Instant::now();
        let sites = detect_sites(
            &content,
            ext,
            &constants,
            &idioms[index].1,
            &wrappers,
            &mut unresolved_producers,
        );
        stage.detect += t.elapsed();
        for (line, identifier) in unresolved_producers {
            let reason = identifier
                .as_ref()
                .and_then(|id| gaps.get(id))
                .copied()
                .unwrap_or(UnresolvedReason::DynamicTopic);
            producer_gaps.record(reason, format!("{path_str}:{line}"));
        }
        let t = std::time::Instant::now();
        let (mut nodes, edges) =
            emit_sites(&sites, &path_str, namespace, graph, &mut emitted_topic_ids);
        if sites.iter().any(|site| site.qnx.is_some()) {
            annotate_qnx(
                &sites,
                &content,
                &path_str,
                &headers,
                &mut header_structs,
                namespace,
                &mut nodes,
                &mut qnx_servers,
            );
        }
        stage.emit += t.elapsed();
        all_nodes.extend(nodes);
        all_edges.extend(edges);
    }

    // Deterministic hub path. A hub is minted at whichever site the
    // walk reaches first, but walk order is not stable — and both
    // `prune_orphans` (path-keyed) and the joiner's `assign_services`
    // (path-prefix keyed) read this field. Rewrite each hub's path to
    // the min `site.path` among its own `Produces`/`Consumes` legs:
    // deterministic, and still a real file the orphan sweep keeps.
    let mut hub_paths: BTreeMap<String, String> = BTreeMap::new();
    for e in &all_edges {
        if !matches!(e.edge_type, EdgeType::Produces | EdgeType::Consumes) {
            continue;
        }
        let Some(site) = &e.site else { continue };
        hub_paths
            .entry(e.target_id.clone())
            .and_modify(|p| {
                if site.path < *p {
                    *p = site.path.clone();
                }
            })
            .or_insert_with(|| site.path.clone());
    }
    // A QNX path belongs to its server, not to a client that sorts first.
    for (id, server) in &qnx_servers {
        if let Some(path) = server.sites.iter().map(|site| &site.path).min() {
            hub_paths.insert(id.clone(), path.clone());
        }
    }
    for n in &mut all_nodes {
        if n.node_type == NodeType::Topic {
            if let Some(p) = hub_paths.get(&n.id) {
                n.path = p.clone();
            }
        }
    }

    // A path that is only opened here has its server elsewhere. Left with a
    // `Provider` fact, two clients of one path would bind to each other.
    for n in &mut all_nodes {
        if n.node_type != NodeType::Topic || !n.name.starts_with("qnx/") {
            continue;
        }
        match qnx_servers.remove(&n.id) {
            Some(mut server) => {
                server.sites.sort();
                server.includes.sort();
                server.includes.dedup();
                n.contract.push(ContractFact::QnxServer(server));
            }
            None => n.contract.clear(),
        }
    }

    // Payload schemas ride the same EventSensor batch, scanned after
    // site emission so a schema's `topic` can bind to a `Topic` node
    // minted in this very scan.
    let t = std::time::Instant::now();
    scan_payload_schemas(&mut all_nodes, &mut all_edges, root, namespace);
    stage.payload_schemas = t.elapsed();

    let t = std::time::Instant::now();
    graph.replace_sensor_output(SensorOwner::EventSensor, &all_nodes, &all_edges)?;
    stage.replace = t.elapsed();
    tracing::info!(
        go_scopes_ms = stage.go_scopes.as_millis() as u64,
        wrappers_ms = stage.wrappers.as_millis() as u64,
        constants_ms = stage.constants.as_millis() as u64,
        detect_ms = stage.detect.as_millis() as u64,
        emit_ms = stage.emit.as_millis() as u64,
        payload_schemas_ms = stage.payload_schemas.as_millis() as u64,
        replace_ms = stage.replace.as_millis() as u64,
        files_scanned = stage.scanned,
        files_skipped = stage.skipped,
        "event sensor stages"
    );
    Ok(ScanReport {
        emitted: all_nodes.len(),
        error: None,
        unresolved: producer_gaps.into_records(),
    })
}

/// Wall time per stage of one event-sensor scan, logged once at the end so a
/// slow scan says which stage to look at.
#[derive(Default)]
struct SiteStageTimes {
    go_scopes: std::time::Duration,
    wrappers: std::time::Duration,
    constants: std::time::Duration,
    detect: std::time::Duration,
    emit: std::time::Duration,
    payload_schemas: std::time::Duration,
    replace: std::time::Duration,
    scanned: u64,
    skipped: u64,
}

/// Producer sites whose topic did not resolve, by the reason each earns: an
/// environment variable that is ambiguous or unmapped, or a dynamic topic.
/// Each reason keeps a count and the first few `path:line` ids, the same way
/// the SQL sensor keeps its unresolved samples.
#[derive(Default)]
struct ProducerGaps {
    by_reason: BTreeMap<UnresolvedReason, (usize, Vec<String>)>,
}

impl ProducerGaps {
    const MAX_SAMPLES: usize = 5;

    fn record(&mut self, reason: UnresolvedReason, site: String) {
        let (count, samples) = self.by_reason.entry(reason).or_default();
        *count += 1;
        if samples.len() < Self::MAX_SAMPLES {
            samples.push(site);
        }
    }

    fn into_records(self) -> Vec<UnresolvedRecord> {
        self.by_reason
            .into_iter()
            .map(|(reason, (count, sample_ids))| UnresolvedRecord {
                locations: None,
                reason,
                count,
                sample_ids,
            })
            .collect()
    }
}

// ─── Payload schemas (Avro / JSON Schema → Topic → Schema) ───────────

/// Whether the structs in `root`'s headers can be QNX messages: the code uses
/// QNX IPC, or there is no C code at all and the headers are shared with
/// repositories that do. Any other C project's structs are not contracts, and
/// a large one would add a node for each field of each of them.
fn may_hold_qnx_messages(root: &Path) -> bool {
    const QNX_HEADERS: [&str; 5] = [
        "<sys/neutrino.h>",
        "<sys/dispatch.h>",
        "<sys/iofunc.h>",
        "<sys/resmgr.h>",
        "<sys/iomsg.h>",
    ];
    let extension = |p: &Path| p.extension().and_then(|e| e.to_str().map(str::to_owned));
    let mut has_sources = false;
    let mut has_headers = false;
    for entry in util::walk_workspace(root) {
        match extension(entry.path()).as_deref() {
            Some("c" | "cc" | "cpp" | "cxx") => has_sources = true,
            Some("h") => has_headers = true,
            _ => {}
        }
    }
    has_headers
        && (!has_sources
            || util::scan_files(root, |p| {
                matches!(
                    extension(p).as_deref(),
                    Some("c" | "h" | "cc" | "cpp" | "cxx")
                )
                .then_some(())
            })
            .any(|(_, content, ())| QNX_HEADERS.iter().any(|h| content.contains(h))))
}

/// Walk the workspace for payload schema files (`*.avsc`,
/// `*.schema.json`, and C headers), parse them with the `payload_schema` parsers, and
/// emit the node set `grpc_provider_sensor.rs:180-250` emits for proto
/// messages: a `Schema` node carrying `ContractFact::Schema { direction:
/// Payload }`, one `Field` child per parsed field carrying
/// `ContractFact::Field`, and a `HasField` edge per field. When the
/// schema names a topic whose `Topic` node was already emitted in this
/// scan (`{DEFAULT_BROKER}/{topic}`), the `Topic → Schema`
/// `PayloadSchema` edge is minted too — without a `Topic` endpoint
/// there is no edge (`insert_edges_batch` would drop it silently,
/// `graph/mod.rs:1156`).
///
/// Everything is pushed into the caller's batch, which goes to a single
/// `replace_sensor_output(EventSensor, …)`: nodes are upserted before
/// edges there, so both endpoints of every edge materialize first. The
/// `Topic` lookup reads the pending batch (not the graph) because a
/// previous scan's `Topic` nodes are retracted in that same call —
/// binding to one would mint an edge toward a stale id.
///
/// Ownership: `derive_owner` routes `.avsc` / `*.schema.json` / `.h`
/// `Schema`/`Field` nodes to `SensorOwner::EventSensor`, so these
/// nodes are retracted with the rest of this sensor's output and every
/// `ContractFact` here stays single-owner (`sensors/AGENTS.md`).
fn scan_payload_schemas(
    nodes: &mut Vec<GraphNode>,
    edges: &mut Vec<GraphEdge>,
    root: &Path,
    namespace: &RepoNamespace,
) -> usize {
    use crate::federation::contracts::model::{ContractFact as CF, Direction};
    use std::ffi::OsStr;

    let with_c_structs = may_hold_qnx_messages(root);
    let is_payload_file = |p: &Path| {
        let is_avsc = p.extension() == Some(OsStr::new("avsc"));
        let is_header = with_c_structs && p.extension() == Some(OsStr::new("h"));
        let is_schema_json = p
            .file_name()
            .is_some_and(|n| n.to_string_lossy().ends_with(".schema.json"));
        (is_avsc || is_schema_json || is_header).then_some(())
    };

    let mut minted = 0;
    for (path, content, ()) in util::scan_files(root, is_payload_file) {
        let parsed = if path.extension() == Some(OsStr::new("avsc")) {
            parse_avro_schema(&content).into_iter().collect::<Vec<_>>()
        } else if path.extension() == Some(OsStr::new("h")) {
            parse_c_structs(&content)
        } else {
            parse_json_schema(&content).into_iter().collect::<Vec<_>>()
        };
        for ps in parsed {
            let path_str = graph_path(root, &path);
            let line = ps.fields.first().map_or(1, |f| f.line);
            let schema_id = GraphNode::generate_id(
                &NodeType::Schema,
                &path_str,
                &ps.name,
                Some(line),
                namespace,
            );
            let mut schema_node =
                GraphNode::new(NodeType::Schema, ps.name.clone(), path_str.clone());
            schema_node.id = schema_id.clone();
            schema_node.line_start = Some(line);
            schema_node.line_end = Some(line);
            schema_node.contract = vec![CF::Schema {
                direction: Direction::Payload,
            }];
            if let Some(layout) = ps.c_layout {
                schema_node.contract.push(CF::QnxStruct(layout));
            }
            nodes.push(schema_node);

            for f in &ps.fields {
                let field_name = f.path.to_string();
                let field_id = GraphNode::generate_id(
                    &NodeType::Field,
                    &path_str,
                    &field_name,
                    Some(f.line),
                    namespace,
                );
                let mut field_node = GraphNode::new(NodeType::Field, field_name, path_str.clone());
                field_node.id = field_id.clone();
                field_node.line_start = Some(f.line);
                field_node.line_end = Some(f.line);
                field_node.contract = vec![CF::Field(f.meta.clone())];
                nodes.push(field_node);
                edges.push(GraphEdge {
                    edge_type: EdgeType::HasField,
                    source_id: schema_id.clone(),
                    target_id: field_id,
                    weight: Some(1.0),
                    cross_repo: false,
                    provenance: Some(EdgeProvenance::Static {
                        source: crate::schema::StaticSource::Regex,
                    }),
                    site: None,
                    detail: None,
                });
            }

            if let Some(topic_name) = &ps.topic {
                let topic_label = format!("{DEFAULT_BROKER}/{topic_name}");
                // One hub per (broker, topic) per repo (`TOPIC_ANCHOR`), so
                // this is a single `PayloadSchema` edge — the fan-out over
                // per-site nodes is gone. The lookup reads the pending
                // batch (not the graph) because a previous scan's `Topic`
                // nodes are retracted in the same `replace_sensor_output`
                // call — binding to one would mint an edge toward a stale
                // id. Both endpoints are in this batch, so no edge dangles.
                if let Some(topic_id) = nodes
                    .iter()
                    .find(|n| n.node_type == NodeType::Topic && n.name == topic_label)
                    .map(|n| n.id.clone())
                {
                    edges.push(GraphEdge {
                        edge_type: EdgeType::PayloadSchema,
                        source_id: topic_id,
                        target_id: schema_id.clone(),
                        weight: Some(1.0),
                        cross_repo: false,
                        provenance: Some(EdgeProvenance::Static {
                            source: crate::schema::StaticSource::Regex,
                        }),
                        site: None,
                        detail: None,
                    });
                }
            }
            minted += 1;
        }
    }
    minted
}

// ─── Detection (regex-first, language-dispatched) ────────────────────

/// `const NAME = "value";` (TS / JS / Go), `NAME = "value"` at
/// module level (Python), and `[modifiers] Type NAME = "value";` (Java). Keys must be identifiers and values must be
/// string literals. Both single- and double-quoted forms are
/// supported.
fn collect_same_file_constants(
    content: &str,
    ext: &str,
    env: &ScalarBindingIndex,
) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    // C macros by name. `None` is a value that is not one string literal, or
    // that depends on the branch of an `#ifdef`.
    let mut macros: BTreeMap<String, Option<String>> = BTreeMap::new();
    for line in content.lines() {
        let trimmed = line.trim_start();
        if ext == "c" || ext == "h" {
            if let Some(definition) = trimmed.strip_prefix("#define ") {
                let mut parts = definition.trim_start().splitn(2, char::is_whitespace);
                if let (Some(name), Some(value)) = (parts.next(), parts.next()) {
                    let value = whole_literal(value);
                    macros
                        .entry(name.to_owned())
                        .and_modify(|known| {
                            if *known != value {
                                *known = None;
                            }
                        })
                        .or_insert(value);
                }
            }
            if trimmed.starts_with("static const char") {
                if let Some((lhs, rhs)) = trimmed.split_once('=') {
                    let name = lhs
                        .split_whitespace()
                        .last()
                        .unwrap_or("")
                        .trim_start_matches('*');
                    let name = name.split('[').next().unwrap_or(name);
                    if let Some(value) = whole_literal(rhs) {
                        if !name.is_empty() {
                            out.insert(name.to_owned(), value);
                        }
                    }
                }
            }
        }
        if trimmed.starts_with("//") || trimmed.starts_with('#') {
            continue;
        }
        let (lhs, rhs) = match trimmed.split_once('=') {
            Some(pair) => pair,
            None => continue,
        };
        let rhs = rhs.trim().trim_end_matches(';').trim();
        let Some(name) = constant_name(lhs, ext) else {
            continue;
        };
        // A literal is its own value. An environment read takes the value the
        // env channel resolved; a conflict yields no constant, and a missing
        // variable falls back to the literal default written in the code.
        let value = match extract_string_literal(rhs) {
            Some(v) => v,
            None => match env_fallback(rhs, env) {
                Some(v) => v,
                None => continue,
            },
        };
        out.insert(name, value);
    }
    out.extend(
        macros
            .into_iter()
            .filter_map(|(name, value)| Some((name, value?))),
    );
    out
}

/// The string `value` spells when one literal is all there is: `"/dev/" NAME`
/// is another path than `/dev/`.
fn whole_literal(value: &str) -> Option<String> {
    let literal = extract_string_literal(value.trim())?;
    let (_, rest) = value.split_once(&format!("\"{literal}\""))?;
    let rest = rest.trim_start();
    (rest.is_empty() || rest.starts_with([';', '/'])).then_some(literal)
}

/// Whether the path `m` read is a whole argument of `call`. The pattern stops
/// at the first literal or name of `"/dev/" NAME` and `paths[i]`.
fn is_whole_argument(m: &util::IdiomMatch, call: &str) -> bool {
    let quoted = m.literal.as_ref().map(|literal| format!("\"{literal}\""));
    let Some(spelled) = quoted.as_deref().or(m.identifier.as_deref()) else {
        return false;
    };
    let in_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    call.match_indices(spelled).any(|(at, _)| {
        !(quoted.is_none() && call[..at].ends_with(in_word))
            && call[at + spelled.len()..]
                .trim_start()
                .starts_with([',', ')'])
    })
}

/// Every C header of the repository, by graph path.
fn headers_of(root: &Path) -> BTreeSet<String> {
    util::walk_workspace(root)
        .filter(|entry| entry.path().extension().is_some_and(|e| e == "h"))
        .map(|entry| graph_path(root, entry.path()))
        .collect()
}

/// The repository's headers that the file at `path` includes with quotes, one
/// level deep, as `(graph path, text)`. A header next to the file comes first,
/// as in the compiler. The include directories are in a makefile this does not
/// read, so otherwise the header must be the only one the name fits.
fn quoted_headers(
    content: &str,
    path: &str,
    root: &Path,
    known: &BTreeSet<String>,
) -> Vec<(String, Arc<str>)> {
    let dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
    qnx_c::quoted_includes(content)
        .filter_map(|include| {
            let beside = without_dot_segments(&format!("{dir}/{include}"));
            let header = known.get(beside.trim_start_matches('/')).or_else(|| {
                let mut fits = known.iter().filter(|h| qnx_c::names_header(&include, h));
                fits.next().filter(|_| fits.next().is_none())
            })?;
            let text = util::read_cached_or_fs(root, &root.join(header))?;
            Some((header.clone(), text))
        })
        .collect()
}

/// `src/../include/a.h` is the file the graph knows as `include/a.h`.
fn without_dot_segments(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "." => {}
            ".." if parts.last().is_some_and(|last| *last != "..") => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    parts.join("/")
}

/// The header that declares each struct. This lets the join tell a client's
/// own copy from the provider's definition.
fn header_payload_types(
    headers: &[(String, Arc<str>)],
    parsed: &mut HeaderStructs,
) -> BTreeMap<String, String> {
    let mut types = BTreeMap::new();
    for (path, text) in headers {
        let names = parsed.entry(path.clone()).or_insert_with(|| {
            let structs = parse_c_structs(text);
            structs.into_iter().map(|schema| schema.name).collect()
        });
        for name in names {
            types.entry(name.clone()).or_insert_with(|| path.clone());
        }
    }
    types
}

/// The structs each header declares, by the header's graph path. Many files
/// include the same header, which is parsed once.
type HeaderStructs = BTreeMap<String, Vec<String>>;

/// The directory a file sits in, relative to the workspace root. Go packages
/// are directories, so this is the package scope.
fn dir_key(root: &Path, path: &Path) -> String {
    path.parent()
        .and_then(|p| p.strip_prefix(root).ok())
        .map(crate::server::path_util::posix_string)
        .unwrap_or_default()
}

/// One Go package's scope: the values its exported names resolve to, and the
/// names whose environment read the env channel cannot give a value.
#[derive(Debug, Clone, Default)]
struct GoScope {
    values: BTreeMap<String, String>,
    gaps: BTreeMap<String, UnresolvedReason>,
}

/// Go package scope for every directory with `.go` files: its own exported
/// package-level names, plus those of every other package under
/// `package.Name` (the import alias a caller uses). A package name shared by
/// two directories is not qualified at all, so the reference stays unresolved.
fn go_constant_scopes(
    root: &Path,
    files: &[(std::path::PathBuf, Arc<str>)],
    env: &ScalarBindingIndex,
) -> BTreeMap<String, GoScope> {
    let mut own: BTreeMap<String, GoScope> = BTreeMap::new();
    for (path, content) in files {
        let dir = dir_key(root, path);
        let (values, gaps) = go_package_values(content, &dir, files, root, env);
        let scope = own.entry(dir).or_default();
        scope.values.extend(values);
        scope.gaps.extend(gaps);
    }
    let mut bases: BTreeMap<&str, usize> = BTreeMap::new();
    for dir in own.keys() {
        *bases
            .entry(dir.rsplit('/').next().unwrap_or(""))
            .or_default() += 1;
    }
    let mut qualified = GoScope::default();
    for (dir, scope) in &own {
        let base = dir.rsplit('/').next().unwrap_or("");
        if bases.get(base).copied().unwrap_or(0) != 1 {
            continue;
        }
        for (name, value) in &scope.values {
            qualified
                .values
                .insert(format!("{base}.{name}"), value.clone());
        }
        for (name, reason) in &scope.gaps {
            qualified.gaps.insert(format!("{base}.{name}"), *reason);
        }
    }
    own.into_iter()
        .map(|(dir, mut scope)| {
            for (key, value) in &qualified.values {
                scope
                    .values
                    .entry(key.clone())
                    .or_insert_with(|| value.clone());
            }
            for (key, reason) in &qualified.gaps {
                scope.gaps.entry(key.clone()).or_insert(*reason);
            }
            (dir, scope)
        })
        .collect()
}

/// Exported `Name = value` declarations in one Go file. A value is a string
/// literal, or a call to a function in the same package that returns one. A
/// call that reads the environment without a value is a gap, not a value.
fn go_package_values(
    content: &str,
    dir: &str,
    files: &[(std::path::PathBuf, Arc<str>)],
    root: &Path,
    env: &ScalarBindingIndex,
) -> (BTreeMap<String, String>, BTreeMap<String, UnresolvedReason>) {
    static DECL: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static CALL: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let decl = DECL.get_or_init(|| {
        regex::Regex::new(r"^\s*(?:var\s+)?([A-Z]\w*)\s*=\s*(.+?)\s*$").expect("go decl")
    });
    let call = CALL.get_or_init(|| regex::Regex::new(r"^([a-z_]\w*)\(\)$").expect("go call"));
    let mut values = BTreeMap::new();
    let mut gaps = BTreeMap::new();
    for line in content.lines() {
        let Some(c) = decl.captures(line) else {
            continue;
        };
        let name = c[1].to_string();
        let rhs = c[2].trim();
        if let Some(value) = extract_string_literal(rhs) {
            values.insert(name, value);
        } else if let Some(f) = call.captures(rhs) {
            match go_function_value(&f[1], dir, files, root, env) {
                Some(Ok(value)) => {
                    values.insert(name, value);
                }
                Some(Err(reason)) => {
                    gaps.insert(name, reason);
                }
                None => {}
            }
        }
    }
    (values, gaps)
}

/// What a Go function returns when it is a simple environment lookup with a
/// fallback. `None` when the function is not one. Otherwise the env channel's
/// value for the variable it reads; when the channel has none, the last string
/// literal the function returns. Failing both, the reason it cannot resolve.
fn go_function_value(
    name: &str,
    dir: &str,
    files: &[(std::path::PathBuf, Arc<str>)],
    root: &Path,
    env: &ScalarBindingIndex,
) -> Option<Result<String, UnresolvedReason>> {
    let header = format!("func {name}()");
    let body = files
        .iter()
        .filter(|(p, _)| dir_key(root, p) == dir)
        .find_map(|(_, content)| {
            let mut found = false;
            let mut body: Vec<&str> = Vec::new();
            for line in content.lines() {
                if !found {
                    found = line.starts_with(&header);
                    continue;
                }
                if line == "}" {
                    return Some(body.join("\n"));
                }
                body.push(line);
            }
            None
        })?;
    let (var, _) = env_sensor::env_read_in(&body)?;
    let fallback = body
        .lines()
        .filter_map(|l| l.trim().strip_prefix("return "))
        .filter_map(extract_string_literal)
        .next_back();
    Some(match env.lookup(&var) {
        EnvLookup::Resolved(value) => Ok(value),
        EnvLookup::Ambiguous => Err(UnresolvedReason::EnvAmbiguous),
        EnvLookup::Unmapped => fallback.ok_or(UnresolvedReason::EnvUnmapped),
    })
}

/// Constants whose environment read the env channel cannot give a value to,
/// with the reason: `EnvAmbiguous` when the sources disagree, `EnvUnmapped`
/// when no source names the variable and the code gives no default.
fn collect_env_gaps(
    content: &str,
    ext: &str,
    env: &ScalarBindingIndex,
) -> BTreeMap<String, UnresolvedReason> {
    let mut out: BTreeMap<String, UnresolvedReason> = BTreeMap::new();
    for line in content.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") || trimmed.starts_with('#') {
            continue;
        }
        let Some((lhs, rhs)) = trimmed.split_once('=') else {
            continue;
        };
        let rhs = rhs.trim().trim_end_matches(';').trim();
        let Some(name) = constant_name(lhs, ext) else {
            continue;
        };
        if extract_string_literal(rhs).is_some() {
            continue;
        }
        let Some((var, default)) = env_sensor::env_read_in(rhs) else {
            continue;
        };
        match env.lookup(&var) {
            EnvLookup::Resolved(_) => {}
            EnvLookup::Ambiguous => {
                out.insert(name, UnresolvedReason::EnvAmbiguous);
            }
            EnvLookup::Unmapped => {
                if default.is_none() {
                    out.insert(name, UnresolvedReason::EnvUnmapped);
                }
            }
        }
    }
    out
}

/// The name a constant declaration binds, by language. Returns `None` when the
/// left-hand side is not a plain declaration of an identifier.
fn constant_name(lhs: &str, ext: &str) -> Option<String> {
    let lhs = lhs.trim();
    let name = match ext {
        "py" => lhs.to_string(),
        "kt" | "kts" => lhs
            .split(':')
            .next()?
            .split_whitespace()
            .last()?
            .to_string(),
        "java" | "cs" => {
            // `[modifiers] Type NAME =`: the name is the last token.
            let tokens: Vec<&str> = lhs.split_whitespace().collect();
            if tokens.len() < 2 {
                return None;
            }
            tokens[tokens.len() - 1].to_string()
        }
        _ => lhs
            .strip_prefix("const ")
            .or_else(|| lhs.strip_prefix("let "))
            .or_else(|| lhs.strip_prefix("var "))?
            .trim()
            .to_string(),
    };
    (!name.is_empty() && is_ident(&name)).then_some(name)
}

/// The value of an environment read in `rhs`, as the env channel sees it, or
/// the literal default when the channel has no value for the variable.
fn env_fallback(rhs: &str, env: &ScalarBindingIndex) -> Option<String> {
    let (var, default) = env_sensor::env_read_in(rhs)?;
    match env.lookup(&var) {
        EnvLookup::Resolved(value) => Some(value),
        EnvLookup::Ambiguous => None,
        EnvLookup::Unmapped => default,
    }
}

fn extract_string_literal(s: &str) -> Option<String> {
    crate::server::sensors::util_tokenize::extract_string_literal(s, 0).map(|(_, lit)| lit)
}

fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn detect_sites(
    content: &str,
    ext: &str,
    constants: &BTreeMap<String, String>,
    idioms: &TopicIdioms,
    wrappers: &WrapperIndex,
    unresolved_producers: &mut Vec<(u32, Option<String>)>,
) -> Vec<DetectedSite> {
    let mut out: Vec<DetectedSite> = Vec::new();
    let (producers, consumers, scheduled) = idioms;
    let producers = applicable(producers, content);
    let consumers = applicable(consumers, content);
    let lang = ext_to_lang(ext);
    // A C call often spans lines, so its patterns read to the end of the call.
    let is_c = lang == Some(Lang::C);
    let c_file = is_c.then(|| qnx_c::CFile::new(content));
    let content = c_file.as_ref().map_or(content, |file| file.text());
    let lines: Vec<&str> = content.lines().collect();
    // File-scope path variables that the code can set to another path.
    let replaced = c_file.as_ref().map(|file| file.assigned_at_file_scope());
    let is_replaced = |m: &util::IdiomMatch| {
        m.identifier
            .as_ref()
            .zip(replaced.as_ref())
            .is_some_and(|(name, replaced)| replaced.contains(name))
    };
    // Connects to a path outside `/dev`, which is a file unless it gets messages.
    let mut maybe_files: BTreeSet<u32> = BTreeSet::new();
    for (idx, raw) in lines.iter().enumerate() {
        let line_num = idx as u32 + 1;
        let call = is_c.then(|| qnx_c::call_text(&lines, idx));
        let first_line_end = if is_c { raw.len() } else { usize::MAX };
        // Strip line comments. Without this, a commented-out
        // `producer.send({ topic: 'foo' })` would still match the
        // regex and emit a phantom Topic.
        let line = match &call {
            Some(call) => call.as_str(),
            None => strip_line_comment(raw),
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        for (m, line) in idiom_calls(&producers, line, line_num, first_line_end) {
            let mut resolved = resolve_idiom_capture(&m, constants);
            // A server usually keeps its path in a variable that an option can
            // replace. The path it starts with is its documented default.
            let is_qnx = m.broker.as_deref() == Some("qnx");
            let mut default_path = is_qnx && resolved.is_some() && is_replaced(&m);
            if is_qnx && !is_whole_argument(&m, line) {
                resolved = None;
            } else if let (None, true, Some(name)) = (&resolved, is_qnx, m.identifier.as_deref()) {
                if let Some((path, can_change)) = c_file
                    .as_ref()
                    .and_then(|file| file.local_string(name, line_num))
                {
                    resolved = Some(path);
                    default_path = can_change;
                }
            }
            // A producer whose topic cannot be resolved stays a `topic: None`
            // site: `emit_sites` drops it (no hub to anchor on). The scan counts
            // it into the coverage report, under the reason its identifier earns.
            let topic = resolved.map(|name| canonical_qnx_topic(&m, &name, line));
            if topic.is_none() {
                unresolved_producers.push((line_num, m.identifier.clone()));
            }
            out.push(DetectedSite {
                kind: SiteKind::Produces,
                topic,
                broker: broker_for(&m).into(),
                line: line_num,
                qnx: (m.broker.as_deref() == Some("qnx")).then(|| QnxSite::Register {
                    call: line[..line.find('(').unwrap_or(0)]
                        .rsplit(|c: char| !(c.is_alphanumeric() || c == '_'))
                        .next()
                        .unwrap_or_default()
                        .to_owned(),
                    directory: line.contains("_RESMGR_FLAG_DIR"),
                    default_path,
                }),
                owner_name: None,
            });
        }
        // A call to a wrapper with a literal topic is a producer site for
        // that topic. Its own producer line stays in `unresolved_producers`.
        if let Some(lang) = lang {
            for (broker, topic) in event_wrappers::wrapper_calls(line, lang, wrappers) {
                out.push(DetectedSite {
                    kind: SiteKind::Produces,
                    topic: Some(topic),
                    broker,
                    line: line_num,
                    qnx: None,
                    owner_name: None,
                });
            }
        }
        for (m, line) in idiom_calls(&consumers, line, line_num, first_line_end) {
            if m.framework_id == QNX_SEND_IDIOM {
                continue;
            }
            let mut resolved = resolve_idiom_capture(&m, constants);
            // Unlike a server's default, a path the client may replace before
            // it connects is not known.
            let is_qnx = m.broker.as_deref() == Some("qnx");
            if is_qnx && (!is_whole_argument(&m, line) || is_replaced(&m)) {
                resolved = None;
            } else if let (None, true, Some(name)) = (&resolved, is_qnx, m.identifier.as_deref()) {
                resolved = c_file
                    .as_ref()
                    .and_then(|file| file.local_string(name, line_num))
                    .and_then(|(path, can_change)| (!can_change).then_some(path));
            }
            if m.framework_id == "qnx-open-dev"
                && resolved
                    .as_deref()
                    .is_some_and(|path| !is_namespace_path(path))
            {
                maybe_files.insert(line_num);
            }
            match resolved {
                Some(value) => out.push(DetectedSite {
                    kind: SiteKind::Consumes,
                    topic: Some(canonical_qnx_topic(&m, &value, line)),
                    broker: broker_for(&m).into(),
                    line: line_num,
                    qnx: (m.broker.as_deref() == Some("qnx")).then_some(QnxSite::Connect),
                    owner_name: None,
                }),
                None => {
                    // Dynamic topic on the consumer side: the walker
                    // matched a subscribe/consume call but the topic
                    // arg could not be resolved (parameter, f-string,
                    // identifier without a same-file const, ...).
                    // `emit_sites` emits a synthetic per-site node
                    // carrying `TopicConsumerFact { name:
                    // TOPIC_DYNAMIC_SENTINEL, .. }` and the joiner
                    // surfaces it in `coverage.unnormalized` with
                    // `reason: DynamicTopic`. Producer-side dynamic
                    // topics are still dropped at `detect_sites` —
                    // there is no `(broker, name)` to anchor a hub on
                    // and a hub with the sentinel would falsely
                    // advertise a provider that never resolves.
                    out.push(DetectedSite {
                        kind: SiteKind::Consumes,
                        topic: None,
                        broker: broker_for(&m).into(),
                        line: line_num,
                        qnx: (m.broker.as_deref() == Some("qnx")).then_some(QnxSite::Connect),
                        owner_name: None,
                    });
                }
            }
        }
        for m in util::walk_idioms(scheduled, line, line_num) {
            // The walker returns the spec (or a Celery-marker
            // match with no spec). Project to `(topic, owner_name,
            // broker)` based on the framework id.
            let (topic, owner_name, broker) = schedule_value(&m, &lines, idx, ext, constants);
            out.push(DetectedSite {
                kind: SiteKind::Scheduled,
                topic,
                broker,
                line: line_num,
                qnx: None,
                owner_name,
            });
        }
    }
    if let Some(file) = &c_file {
        let sent_on = append_qnx_send_sites(file, &consumers, &mut out);
        out.retain(|site| {
            site.qnx != Some(QnxSite::Connect)
                || !maybe_files.contains(&site.line)
                || sent_on.contains(&site.line)
                || site.topic.as_deref().is_none_or(is_namespace_path)
        });
    }
    out
}

/// Add the `MsgSend*` sites. A send belongs to the path of the connection
/// `qnx_c` ties it to; any other send has an unknown path. Returns the lines of
/// the connections that messages are sent on.
fn append_qnx_send_sites(
    file: &qnx_c::CFile<'_>,
    consumers: &[util::CompiledIdiom],
    sites: &mut Vec<DetectedSite>,
) -> BTreeSet<u32> {
    let mut sent_on = BTreeSet::new();
    // Two connections on one line cannot be told apart by it.
    let mut paths: BTreeMap<u32, Option<String>> = BTreeMap::new();
    for site in sites
        .iter()
        .filter(|site| site.qnx == Some(QnxSite::Connect))
    {
        paths
            .entry(site.line)
            .and_modify(|path| {
                if *path != site.topic {
                    *path = None;
                }
            })
            .or_insert_with(|| site.topic.clone());
    }
    let is_send = |name: &str| {
        util::walk_idioms(consumers, &format!("{name}(_"), 0)
            .iter()
            .any(|m| m.framework_id == QNX_SEND_IDIOM)
    };
    for call in file.send_calls(&is_send, &|line| paths.contains_key(&line)) {
        sent_on.extend(call.connect_lines.iter().copied());
        let mut connected = call.connect_lines.iter().map(|line| &paths[line]);
        let path = connected.next().cloned().flatten();
        let one_path = connected.all(|other| *other == path);
        sites.push(DetectedSite {
            kind: SiteKind::Consumes,
            topic: path.filter(|_| one_path),
            broker: "qnx".to_owned(),
            line: call.line,
            qnx: Some(QnxSite::Send {
                payload_type: call.payload_type,
            }),
            owner_name: None,
        });
    }
    sent_on
}

/// The idiom matches that start before `end`, each with the text from the
/// match on: what follows a call on its line is not part of an earlier one.
fn idiom_calls<'l>(
    idioms: &[util::CompiledIdiom],
    line: &'l str,
    line_num: u32,
    end: usize,
) -> Vec<(util::IdiomMatch, &'l str)> {
    util::walk_idioms_at(idioms, line, line_num)
        .into_iter()
        .filter(|(start, _)| *start < end)
        .map(|(start, m)| {
            // Only the QNX rules read the text, and they want one call.
            let text = if m.broker.as_deref() == Some("qnx") {
                qnx_c::first_call(&line[start..])
            } else {
                line
            };
            (m, text)
        })
        .collect()
}

/// Whether an `open` path can name a resource manager. A relative path may,
/// so it is kept and reported as unresolved. Other absolute paths are files.
fn is_namespace_path(path: &str) -> bool {
    let local = path
        .strip_prefix("/net/")
        .and_then(|rest| rest.find('/').map(|at| &rest[at..]))
        .unwrap_or(path);
    local.starts_with("/dev/") || !path.starts_with('/')
}

fn canonical_qnx_topic(m: &util::IdiomMatch, value: &str, line: &str) -> String {
    if m.broker.as_deref() != Some("qnx") {
        return value.to_owned();
    }
    if matches!(m.framework_id.as_str(), "qnx-name-attach" | "qnx-name-open") {
        let global =
            line.contains("NAME_FLAG_ATTACH_GLOBAL") || line.contains("NAME_FLAG_OPEN_GLOBAL");
        return format!(
            "/dev/name/{}/{value}",
            if global { "global" } else { "local" }
        );
    }
    let mut normalized = String::with_capacity(value.len());
    let mut previous_slash = false;
    for character in value.chars() {
        if character == '/' {
            if !previous_slash {
                normalized.push(character);
            }
            previous_slash = true;
        } else {
            normalized.push(character);
            previous_slash = false;
        }
    }
    if normalized.len() > 1 {
        while normalized.ends_with('/') {
            normalized.pop();
        }
    }
    normalized
}

/// The idioms that apply to a file. An entry with `requires` applies only to
/// files that contain its marker (the Go client's import path, say), so a bare
/// `Topic:` field elsewhere is not read as a producer.
fn applicable(idioms: &[util::CompiledIdiom], content: &str) -> Vec<util::CompiledIdiom> {
    idioms
        .iter()
        .filter(|i| {
            let any = |r: &str| r.split('|').any(|marker| content.contains(marker));
            i.requires.as_deref().is_none_or(any)
        })
        .cloned()
        .collect()
}

/// The index of `lang`'s topic idioms in `idioms`, compiling them on first use.
fn topic_idioms_index(idioms: &mut Vec<LangIdioms>, patterns: &Patterns, lang: Lang) -> usize {
    idioms
        .iter()
        .position(|(cached_lang, ..)| *cached_lang == lang)
        .unwrap_or_else(|| {
            #[cfg(test)]
            IDIOM_SET_COMPILE_COUNT.with(|count| count.set(count.get() + 1));
            let set = util::topic_idioms_for(patterns, lang);
            let gates = IdiomGates {
                producers: util::IdiomGate::new(&[&set.0]),
                all: util::IdiomGate::new(&[&set.0, &set.1, &set.2]),
            };
            idioms.push((lang, set, gates));
            idioms.len() - 1
        })
}

/// Read every wrapper in the repo. A name defined more than once is dropped:
/// two `publish` wrappers cannot both be the target of one call.
fn collect_wrappers(
    root: &Path,
    patterns: &Patterns,
    idioms: &mut Vec<LangIdioms>,
) -> WrapperIndex {
    let mut found: BTreeMap<String, Vec<WrapperDef>> = BTreeMap::new();
    for (_path, content, ext) in util::scan_files(root, file_extension) {
        let Some(lang) = ext_to_lang(&ext) else {
            continue;
        };
        let index = topic_idioms_index(idioms, patterns, lang);
        if !idioms[index].2.producers.may_match(&content) {
            continue;
        }
        let producers = applicable(&idioms[index].1 .0, &content);
        for (name, def) in
            event_wrappers::wrappers_in_file(&content, lang, &producers, DEFAULT_BROKER)
        {
            found.entry(name).or_default().push(def);
        }
    }
    found
        .into_iter()
        .filter_map(|(name, mut defs)| (defs.len() == 1).then(|| (name, defs.remove(0))))
        .collect()
}

/// The extension of a path, empty when it has none. Every file is walked, and
/// `ext_to_lang` picks the ones an event walker handles.
fn file_extension(p: &Path) -> Option<String> {
    Some(
        p.extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_string(),
    )
}

/// Broker label for a produce/consume idiom match. The AMQP clients
/// (`pika*` in Python, `amqplib*` in TS/JS) mint `amqp/<queue>`
/// topics; every other framework keeps the `kafka/` default. Mirrors
/// `schedule_value`'s framework→value mapping: the `framework_id`
/// carries which YAML entry matched, so the broker follows the
/// framework, never the filename. The joiner's `default_broker_for`
/// parses the prefix back into `ContractKey::Topic { broker, .. }`
/// (`joiner/endpoints.rs:224`), so no joiner change is needed.
fn broker_for(m: &util::IdiomMatch) -> &str {
    m.broker.as_deref().unwrap_or(DEFAULT_BROKER)
}

/// Map a file extension to the Tier-1 `Lang` the walker uses for
/// per-language idiom selection. Returns `None` for extensions no
/// event-sensor walker handles (the caller skips them).
fn ext_to_lang(ext: &str) -> Option<Lang> {
    match ext {
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => Some(Lang::TsJs),
        "py" => Some(Lang::Python),
        "rs" => Some(Lang::Rust),
        "cs" => Some(Lang::CSharp),
        "kt" | "kts" => Some(Lang::Kotlin),
        "go" => Some(Lang::Go),
        "rb" => Some(Lang::Ruby),
        "java" => Some(Lang::Java),
        "c" | "h" => Some(Lang::C),
        _ => None,
    }
}

/// Resolve the walker's capture to a topic name. The walker
/// tracks which slot (`literal` vs `identifier`) matched; the
/// caller (event_sensor) interprets them per the pre-Tier-1
/// rules:
/// - `literal` set: the source had a quoted string, the value
///   is the literal contents. Use as-is.
/// - `identifier` set: the source had a bare identifier (e.g.
///   `topic: TOPIC_NAME`); try to resolve it against the
///   same-file constants table. If the constant is missing,
///   return `None` (a dynamic topic). On the consumer side the
///   emitter falls through to the dynamic-topic path: a synthetic
///   per-site node carrying `TopicConsumerFact { name:
///   TOPIC_DYNAMIC_SENTINEL, .. }`, which the joiner surfaces in
///   `coverage.unnormalized` with `reason: DynamicTopic`. The
///   producer side stays a pure drop — there is no
///   `(broker, name)` to anchor a hub on.
fn resolve_idiom_capture(
    m: &util::IdiomMatch,
    constants: &BTreeMap<String, String>,
) -> Option<String> {
    if let Some(lit) = m.literal.as_deref() {
        return Some(lit.to_string());
    }
    if let Some(ident) = m.identifier.as_deref() {
        if let Some(resolved) = constants.get(ident) {
            return Some(resolved.clone());
        }
        // Bare identifier that doesn't resolve to a constant:
        // a dynamic topic. The original Rust detector's
        // `extract_object_property_identifier` + `resolve_topic_name`
        // chain returned `None` here too, and the emitter's
        // `site.topic.clone() → match None → continue` filtered
        // it out. Tier 1 preserves that behaviour: a
        // `producer.send({ topic: <bare> })` where `<bare>` is
        // not a same-file constant emits no Topic node.
        return None;
    }
    None
}

/// Project a `Scheduled` walker match into the `(topic, owner_name,
/// broker)` triple the emitter expects. The exact behaviour depends
/// on the framework:
/// - NestJS `@Cron('spec')` — the spec is the topic; the function
///   name is the owner. The walker captured the spec; the
///   lookahead finds the function name.
/// - Celery `@app.task` / `@shared_task` — no spec; the topic is
///   the function name. The walker captured `None` for the spec;
///   the lookahead finds the function name.
///
/// The Celery case is the one with no spec — when the walker
/// yields a match with no `literal` slot, we fall back to the
/// function-lookahead populating the topic.
fn schedule_value(
    m: &util::IdiomMatch,
    lines: &[&str],
    idx: usize,
    ext: &str,
    _constants: &BTreeMap<String, String>,
) -> (Option<String>, Option<String>, String) {
    let spec = m.literal.clone();
    // Lookahead for the decorated function (5 lines, stop at the
    // next decorator / function-decl / blank-line skip). The
    // shape of the function declaration varies by language.
    let owner_name = lookahead_for_function(lines, idx + 1, ext);
    let (broker, topic) = match m.framework_id.as_str() {
        "celery-task" => ("celery".to_string(), owner_name.clone().or(spec)),
        // NestJS `@Cron` and any other `Scheduled` entry the YAML
        // grows in the future.
        _ => (
            "schedule".to_string(),
            spec.clone().or_else(|| owner_name.clone()),
        ),
    };
    (topic, owner_name, broker)
}

/// Look at the next few lines after a `@decorator` and return
/// the name of the function the decorator decorates. Stops at a
/// blank line, a non-blank non-decorator non-function line, or
/// the next decorator. Returns `None` if the lookahead cannot
/// resolve a function name.
fn lookahead_for_function(lines: &[&str], start: usize, ext: &str) -> Option<String> {
    for ahead in lines.iter().skip(start).take(5) {
        let ahead = ahead.trim();
        if ahead.is_empty() {
            continue;
        }
        // The comment marker depends on the language. Mirrors
        // the per-language dispatch in `detect_sites`.
        if (ext == "py" && ahead.starts_with('#')) || (ext != "py" && ahead.starts_with("//")) {
            continue;
        }
        // Another decorator stacked on the same function (`@allow_writer()`
        // under `@app.task`) is not the function: look past it.
        if ahead.starts_with('@') {
            continue;
        }
        let name = match ext {
            "py" => {
                if ahead.starts_with("def ") || ahead.starts_with("async def ") {
                    parse_def_name(ahead)
                } else {
                    return None;
                }
            }
            _ => {
                if ahead.starts_with("function ")
                    || ahead.starts_with("async function ")
                    || ahead.starts_with("export ")
                {
                    parse_function_name(ahead)
                } else {
                    return None;
                }
            }
        };
        return name;
    }
    None
}

// ─── Per-language string extractors ───────────────────────────────────
//
// The pre-Tier-1 `event_sensor` carried ~200 lines of bespoke
// per-language extractors (kafkajs / aiokafka / rdkafka / kafka-go /
// Celery / NestJS). Tier 1 collapsed all of them into
// `frameworks.yaml` regexes consumed by the generic walker in
// `crate::server::sensors::util::walk_idioms`. The only
// per-language helper still needed is the function-lookahead
// (the language's "function declaration" shape), which lives in
// `lookahead_for_function` and the two `parse_function_name` /
// `parse_def_name` helpers below.

/// Parse `function foo(…)` / `async function foo(…)` /
/// `export function foo(…)` / `export const foo = …` /
/// `function $foo(…)` to extract the name.
fn parse_function_name(line: &str) -> Option<String> {
    let after = line
        .trim_start_matches("export ")
        .trim_start_matches("async function")
        .trim_start_matches("function")
        .trim_start();
    let name: String = after
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '$')
        .collect();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

/// Parse `def foo(…)` / `async def foo(…)` to extract the name.
fn parse_def_name(line: &str) -> Option<String> {
    let after = line
        .trim_start_matches("async def")
        .trim_start_matches("def")
        .trim_start();
    let name: String = after
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

// ─── Emission ────────────────────────────────────────────────────────

/// Emit the canonical `Topic` hub (one node per `(broker, topic)` per
/// repo) plus one `Produces`/`Consumes` edge per site — the edge's
/// `site` field is the per-site provenance.
///
/// Edge-source invariant: the source is either an already-indexed
/// enclosing symbol, or the per-site synthetic node that the consumer
/// block below emits — never a third, unmaterialized id.
/// `insert_edges_batch` drops an edge whose endpoints aren't in the
/// graph (`graph/mod.rs:1156`), so an unmaterialized source does not
/// fail loudly: the edge simply vanishes.
fn emit_sites(
    sites: &[DetectedSite],
    graph_path: &str,
    namespace: &RepoNamespace,
    graph: &GraphDatabase,
    emitted_topic_ids: &mut BTreeSet<String>,
) -> (Vec<GraphNode>, Vec<GraphEdge>) {
    use crate::federation::contracts::model::{
        ContractFact as CF, TopicConsumerFact, TopicConsumerKind,
    };

    let mut nodes: Vec<GraphNode> = Vec::new();
    let mut edges: Vec<GraphEdge> = Vec::new();

    for site in sites {
        // The discriminator for the "dynamic topic" path. Producer
        // sites with a non-literal name stay dropped (we have no `Topic`
        // hub to hang the `Produces` edge off — `prune_orphans` would
        // kill a hub without a real site path anyway). Consumer sites
        // with a non-literal name ARE recorded: a subscriber whose
        // topic argument is dynamic is a coverage gap the operator
        // cannot see otherwise, and the synthetic per-site node below
        // carries a `ContractFact::TopicConsumer` with the dynamic
        // sentinel as its `name`. `TopicDispatch` recognises the
        // sentinel and returns
        // `Unresolved { reason: DynamicTopic, target_service: None }`,
        // which the joiner pushes onto `coverage.unnormalized` — see
        // `joiner/mod.rs:390` (the `Unnormalized` arm) and the new
        // sibling arm for `DynamicTopic`. The `Produces` side stays a
        // pure drop, same as today.
        let dynamic_topic =
            site.topic.is_none() && matches!(site.kind, SiteKind::Consumes | SiteKind::Scheduled);
        let topic_name = match site.topic.clone() {
            Some(n) => n,
            None if !dynamic_topic => continue,
            None => crate::server::sensors::util::TOPIC_DYNAMIC_SENTINEL.to_string(),
        };

        // One canonical hub per (broker, name) per repo: identity is
        // the label alone (id anchored on `TOPIC_ANCHOR`, no line), so
        // every site — in this file or any other — converges on the
        // same node. The scan-scoped set pushes the node once; a hub
        // already emitted contributes only the site's edge below.
        //
        // Skipped for the dynamic-topic case: there is no real
        // `(broker, name)` to anchor on, and a hub with the
        // `TOPIC_DYNAMIC_SENTINEL` name would falsely advertise a
        // provider that never resolves. The synthetic per-site node
        // below is still emitted so the `TopicConsumerFact` reaches
        // the joiner.
        let topic_label = format!("{}/{}", site.broker, topic_name);
        let topic_id = if dynamic_topic {
            String::new()
        } else {
            GraphNode::generate_id(
                &NodeType::Topic,
                TOPIC_ANCHOR,
                &topic_label,
                None,
                namespace,
            )
        };
        if !dynamic_topic && emitted_topic_ids.insert(topic_id.clone()) {
            // `path` is a real site file, NOT the id anchor:
            // `prune_orphans` (ingestion orphan sweep) drops every node
            // whose `path` is not a git-tracked file, and a dropped hub
            // takes its `Produces`/`Consumes` edges with it. Same
            // convention as `sql_sensor`'s `Table` nodes (file-anchored
            // record, line-less id). The scan-wide pass in
            // `scan_workspace_event` then rewrites it to the MIN site
            // path among the hub's legs so it does not depend on walk
            // order. `line_start` stays `None` like the id — the site
            // lines live on the edges' `site` field.
            let mut node =
                GraphNode::new(NodeType::Topic, topic_label.clone(), graph_path.to_string());
            node.id = topic_id.clone();
            node.contract = vec![CF::Provider(
                crate::federation::contracts::model::ProviderFact {
                    method: crate::federation::contracts::model::HttpMethod::Any,
                    template: topic_name.clone(),
                    handler: None,
                    operation_id: None,
                    origin: crate::federation::contracts::model::ProviderOrigin::Code,
                },
            )];
            nodes.push(node);
        }

        // The synthetic per-site node. Two jobs, and it is emitted when
        // either one needs it (the block below):
        //
        // 1. Edge anchor — the `Produces`/`Consumes` edge source when
        //    no enclosing function is indexed. `insert_edges_batch`
        //    drops an edge whose endpoints aren't in the graph
        //    (`graph/mod.rs:1156`) without failing, so an unmaterialized
        //    source makes the edge vanish rather than error.
        // 2. Fact carrier for subscription sites.
        //
        // When a symbol IS indexed the edge rides the symbol instead —
        // that is what kept peer sensors' edges alive (see
        // `util::SQL_READ_PREFIX`) — and a producer site then needs
        // neither job, so no node is emitted for it.
        let id_name = format!(
            "{}{graph_path}:{}",
            crate::server::sensors::util::TOPIC_READ_PREFIX,
            site.line
        );
        let site_node_id = GraphNode::generate_id(
            &NodeType::Function,
            graph_path,
            &id_name,
            Some(site.line),
            namespace,
        );

        // Edge source: the enclosing function when one is indexed (so
        // call-chain traversal is unchanged), else the site's own
        // synthetic node — which we materialize below, so the edge
        // never dangles.
        let source_id =
            crate::server::sensors::util::enclosing_symbol(graph, graph_path, site.line)
                .map(|sym| sym.id.clone())
                .unwrap_or_else(|| site_node_id.clone());

        let edge_type = match site.kind {
            SiteKind::Produces => EdgeType::Produces,
            SiteKind::Consumes | SiteKind::Scheduled => EdgeType::Consumes,
        };

        // Dynamic-topic case has no hub to hang the edge on — the
        // synthetic per-site node carries the `TopicConsumerFact`, and
        // `TopicDispatch` decides the verdict from the sentinel. Skip
        // the edge emission here; without a `target_id`, the edge
        // would dangle and `insert_edges_batch` would drop it silently.
        if !dynamic_topic {
            edges.push(GraphEdge {
                edge_type,
                source_id: source_id.clone(),
                target_id: topic_id.clone(),
                weight: Some(1.0),
                cross_repo: false,
                provenance: Some(EdgeProvenance::Static {
                    source: crate::schema::StaticSource::Regex,
                }),
                site: Some(SourceSite {
                    path: graph_path.to_string(),
                    line: site.line,
                }),
                detail: None,
            });
        }

        // Emit the synthetic node when it is either the edge anchor or
        // the fact carrier. A producer site whose enclosing function IS
        // indexed needs neither — its edge rides the symbol — so no
        // node is emitted for it.
        let is_subscription = matches!(site.kind, SiteKind::Consumes | SiteKind::Scheduled);
        let is_edge_anchor = source_id == site_node_id;
        if !is_subscription && !is_edge_anchor {
            continue;
        }
        // ONLY subscription sites carry a fact. A `Produces` site is
        // not a subscriber — emitting one puts a false consumer in
        // `ContractIndex`, and false consumers hide real ones.
        let fact = is_subscription.then(|| {
            let kind = match site.kind {
                SiteKind::Scheduled => TopicConsumerKind::Scheduled,
                SiteKind::Consumes if site.qnx == Some(QnxSite::Connect) => {
                    TopicConsumerKind::QnxConnect
                }
                SiteKind::Consumes if matches!(site.qnx, Some(QnxSite::Send { .. })) => {
                    TopicConsumerKind::QnxSend
                }
                _ => TopicConsumerKind::Subscription,
            };
            CF::TopicConsumer(TopicConsumerFact {
                broker: site.broker.clone(),
                name: topic_name.clone(),
                kind,
            })
        });
        // Two sites on one physical line share the synthetic node
        // (`topic-read:<path>:<line>`). `GraphNode.contract` is a list,
        // so each subscription records its own fact and none of them is
        // lost; a `Produces` site contributes none at all and the node
        // exists purely as the edge anchor. An exact duplicate is not
        // appended twice — one site repeating the same topic must not
        // double-count the consumer.
        if let Some(existing) = nodes.iter_mut().find(|n| n.id == site_node_id) {
            if let Some(f) = fact {
                if !existing.contract.contains(&f) {
                    existing.contract.push(f);
                }
            }
        } else {
            let mut consumer_node = crate::server::sensors::util::synthetic_site_node(
                id_name, graph_path, site.line, namespace,
            );
            if let Some(f) = fact {
                consumer_node.contract.push(f);
            }
            nodes.push(consumer_node);
        }
    }

    (nodes, edges)
}

/// Record what only the whole file shows: the payload type of each send, on
/// its site node, and the registrations, per hub id in `servers`.
fn annotate_qnx(
    sites: &[DetectedSite],
    content: &str,
    path_str: &str,
    headers: &[(String, Arc<str>)],
    parsed: &mut HeaderStructs,
    namespace: &RepoNamespace,
    nodes: &mut [GraphNode],
    servers: &mut BTreeMap<String, QnxServerFact>,
) {
    let includes = qnx_c::includes(content);
    let headers = header_payload_types(headers, parsed);
    for site in sites {
        let Some(topic) = &site.topic else { continue };
        match &site.qnx {
            Some(QnxSite::Register {
                call,
                directory,
                default_path,
            }) => {
                let hub = GraphNode::generate_id(
                    &NodeType::Topic,
                    TOPIC_ANCHOR,
                    &format!("{}/{topic}", site.broker),
                    None,
                    namespace,
                );
                let server = servers.entry(hub).or_default();
                server.sites.push(QnxServerSite {
                    path: path_str.to_owned(),
                    line: site.line,
                    call: call.clone(),
                    directory: *directory,
                    default_path: *default_path,
                });
                server.includes.extend(includes.iter().cloned());
            }
            Some(QnxSite::Send {
                payload_type: Some(type_name),
            }) => {
                let name = format!("{}{path_str}:{}", util::TOPIC_READ_PREFIX, site.line);
                let Some(node) = nodes.iter_mut().find(|node| node.name == name) else {
                    continue;
                };
                node.contract.push(ContractFact::QnxPayload(QnxPayloadFact {
                    broker: site.broker.clone(),
                    topic: topic.clone(),
                    type_name: type_name.clone(),
                    header: headers.get(type_name).cloned(),
                    includes: includes.clone(),
                }));
            }
            _ => {}
        }
    }
}

// ─── Tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    // ─── IdiomGate: the prefilter may only ever err toward "yes" ────────

    const GATE_CORPUS: &[&str] = &[
        "producer.send({ topic: 'orders', messages: [] })\n",
        "await consumer.subscribe({ topic: 'orders' })\n",
        "producer.send(\"orders\", value)\n",
        "@shared_task\ndef nightly():\n    pass\n",
        "@app.task\ndef work():\n    pass\n",
        "cron.schedule('0 0 1 * *', report);\n",
        "kafkaTemplate.send(\"orders\", payload);\n",
        "@KafkaListener(topics = \"orders\")\nvoid on(String m) {}\n",
        "def add(a, b):\n    return a + b\n",
        "const x = 1;\nfunction f() { return x; }\n",
        "package main\nfunc main() {}\n",
        "",
    ];
    const GATE_EXTS: &[&str] = &["py", "ts", "js", "go", "java", "rb", "kt", "cs", "rs"];

    #[test]
    fn qnx_c_registration_and_open_share_exact_path_hub() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("sensor_paths.h"),
            "#define SENSOR_PATH \"/dev//sensor/\"\ntypedef struct { int type; char value[8]; } sensor_msg_t;\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("sensor.c"),
            "#include <sys/neutrino.h>\n#include \"sensor_paths.h\"\nvoid start(void) {\n resmgr_attach(dpp, NULL, SENSOR_PATH, 0, 0, NULL, NULL, NULL);\n sensor_msg_t msg;\n int fd = open(\"/dev/sensor\", 0);\n MsgSend(fd, &msg, sizeof(msg), NULL, 0);\n}\n",
        )
        .unwrap();
        let graph = empty_db();
        let namespace = RepoNamespace::for_test();
        scan_workspace_event(&graph, dir.path(), &namespace).unwrap();
        let hub = graph
            .get_all_nodes()
            .into_iter()
            .find(|node| node.node_type == NodeType::Topic && node.name == "qnx//dev/sensor")
            .expect("canonical QNX path hub");
        let edges = graph.all_edges();
        assert!(edges
            .iter()
            .any(|edge| edge.edge_type == EdgeType::Produces && edge.target_id == hub.id));
        assert!(edges
            .iter()
            .any(|edge| edge.edge_type == EdgeType::Consumes && edge.target_id == hub.id));
        assert_eq!(
            edges
                .iter()
                .filter(|edge| edge.edge_type == EdgeType::Consumes && edge.target_id == hub.id)
                .count(),
            2,
            "connection and send must be separate consumer sites"
        );
        let consumer_kinds: Vec<_> = graph
            .get_all_nodes()
            .into_iter()
            .flat_map(|node| node.contract)
            .filter_map(|fact| match fact {
                ContractFact::TopicConsumer(consumer) => Some(consumer.kind),
                _ => None,
            })
            .collect();
        use crate::federation::contracts::model::TopicConsumerKind;
        assert!(consumer_kinds.contains(&TopicConsumerKind::QnxConnect));
        assert!(consumer_kinds.contains(&TopicConsumerKind::QnxSend));
        assert!(graph.get_all_nodes().iter().any(|node| {
            node.contract.iter().any(|fact| {
                matches!(
                    fact,
                    ContractFact::QnxPayload(payload)
                        if payload.type_name == "sensor_msg_t"
                            && payload.topic == "/dev/sensor"
                            && payload.header.as_deref() == Some("sensor_paths.h")
                )
            })
        }));
        let fields: Vec<_> = graph
            .get_all_nodes()
            .into_iter()
            .filter(|node| {
                node.node_type == NodeType::Field && node.path.ends_with("sensor_paths.h")
            })
            .map(|node| node.name)
            .collect();
        assert_eq!(fields, vec!["type", "value"]);
    }

    #[test]
    fn qnx_name_service_paths_use_local_and_global_namespaces() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("names.c"),
            "void start(void) {\n name_attach(NULL, \"brake\", 0);\n name_open(\"brake\", NAME_FLAG_OPEN_GLOBAL);\n}\n",
        )
        .unwrap();
        let graph = empty_db();
        let namespace = RepoNamespace::for_test();
        scan_workspace_event(&graph, dir.path(), &namespace).unwrap();
        let hubs: Vec<_> = graph
            .get_all_nodes()
            .into_iter()
            .filter(|node| node.node_type == NodeType::Topic)
            .map(|node| node.name)
            .collect();
        assert!(
            hubs.contains(&"qnx//dev/name/local/brake".to_owned()),
            "{hubs:?}"
        );
        assert!(
            hubs.contains(&"qnx//dev/name/global/brake".to_owned()),
            "{hubs:?}"
        );
    }

    #[test]
    fn qnx_path_that_is_only_opened_here_has_no_server_here() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("client.c"),
            "#include <sys/neutrino.h>\nvoid f(void) { int fd = open(\"/dev/sensor\", 0); }\n",
        )
        .unwrap();
        let graph = empty_db();
        scan_workspace_event(&graph, dir.path(), &RepoNamespace::for_test()).unwrap();
        let hub = graph
            .get_all_nodes()
            .into_iter()
            .find(|node| node.node_type == NodeType::Topic)
            .unwrap();
        assert!(hub.contract.is_empty(), "{:?}", hub.contract);
    }

    #[test]
    fn c_structs_are_contracts_only_where_qnx_code_can_use_them() {
        let schemas = |source: Option<&str>| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(
                dir.path().join("msg.h"),
                "typedef struct { int a; } msg_t;\n",
            )
            .unwrap();
            if let Some(source) = source {
                std::fs::write(dir.path().join("main.c"), source).unwrap();
            }
            let graph = empty_db();
            scan_workspace_event(&graph, dir.path(), &RepoNamespace::for_test()).unwrap();
            graph
                .get_all_nodes()
                .iter()
                .filter(|node| node.node_type == NodeType::Schema)
                .count()
        };
        assert_eq!(schemas(Some("#include <sys/dispatch.h>\n")), 1);
        assert_eq!(schemas(None), 1, "a header-only repository shares messages");
        assert_eq!(schemas(Some("#include <stdio.h>\n")), 0);
    }

    /// The topic names after scanning a client that opens `SENSOR_PATH`, with
    /// `files` beside it. The repository is `repo/` inside a larger directory.
    fn topics_with(include: &str, files: &[(&str, &str)]) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let source = format!(
            "#include <sys/neutrino.h>\n#include \"{include}\"\nvoid f(void) {{ open(SENSOR_PATH, 0); }}\n"
        );
        for (path, text) in files.iter().chain(&[("repo/src/main.c", source.as_str())]) {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let graph = empty_db();
        scan_workspace_event(&graph, &dir.path().join("repo"), &RepoNamespace::for_test()).unwrap();
        graph
            .get_all_nodes()
            .into_iter()
            .filter(|node| node.node_type == NodeType::Topic)
            .map(|node| node.name)
            .collect()
    }

    /// Projects pass `-Iinclude`, so the header is not next to the source.
    #[test]
    fn a_quoted_header_is_found_in_the_repositorys_include_directory() {
        let a = "#define SENSOR_PATH \"/dev/a\"\n";
        let b = "#define SENSOR_PATH \"/dev/b\"\n";
        assert_eq!(
            topics_with("paths.h", &[("repo/include/paths.h", a)]),
            ["qnx//dev/a"]
        );
        assert_eq!(
            topics_with(
                "paths.h",
                &[("repo/include/paths.h", a), ("repo/src/paths.h", b)]
            ),
            ["qnx//dev/b"],
            "the directory of the source comes first"
        );
        assert!(
            topics_with("paths.h", &[("repo/x/paths.h", a), ("repo/y/paths.h", b)]).is_empty(),
            "which one the build uses is unknown"
        );
    }

    #[test]
    fn an_include_is_not_followed_out_of_the_repository() {
        let secret = "#define SENSOR_PATH \"/dev/secret\"\n";
        assert!(topics_with("../../outside.h", &[("outside.h", secret)]).is_empty());
    }

    /// `open` is ordinary file I/O in a program that makes no QNX kernel calls.
    #[test]
    fn open_outside_qnx_code_is_not_an_ipc_contract() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("linux.c"),
            "#include <fcntl.h>\nvoid f(char *p) { open(p, 0); open(\"/dev/null\", 0); }\n",
        )
        .unwrap();
        let graph = empty_db();
        scan_workspace_event(&graph, dir.path(), &RepoNamespace::for_test()).unwrap();
        assert!(graph.get_all_nodes().is_empty());
    }

    #[test]
    fn qnx_registration_records_each_call_and_the_headers_around_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("server.c"),
            "#include \"msg.h\"\n/* name_attach(NULL, \"old\", 0); */\nvoid f(void) {\n  if (resmgr_attach(dpp,\n        &attr,\n        \"/dev/a\", 0, 0, 0, 0, 0) == -1) return;\n  name_attach(NULL, \"b\", 0); name_attach(NULL, \"c\", NAME_FLAG_ATTACH_GLOBAL);\n}\n",
        )
        .unwrap();
        let graph = empty_db();
        scan_workspace_event(&graph, dir.path(), &RepoNamespace::for_test()).unwrap();
        let mut servers: Vec<_> = graph
            .get_all_nodes()
            .into_iter()
            .flat_map(|node| {
                let name = node.name;
                node.contract
                    .into_iter()
                    .filter_map(move |fact| match fact {
                        ContractFact::QnxServer(s) => Some((name.clone(), s)),
                        _ => None,
                    })
            })
            .map(|(name, s)| (name, s.sites[0].line, s.sites[0].call.clone(), s.includes))
            .collect();
        servers.sort();
        let includes = vec!["msg.h".to_owned()];
        assert_eq!(
            servers,
            [
                (
                    "qnx//dev/a".to_owned(),
                    4,
                    "resmgr_attach".to_owned(),
                    includes.clone()
                ),
                (
                    "qnx//dev/name/global/c".to_owned(),
                    7,
                    "name_attach".to_owned(),
                    includes.clone()
                ),
                (
                    "qnx//dev/name/local/b".to_owned(),
                    7,
                    "name_attach".to_owned(),
                    includes
                ),
            ]
        );
    }

    #[test]
    fn qnx_runtime_built_client_path_is_unresolved_without_a_hub() {
        use crate::federation::contracts::model::{ContractFact, TopicConsumerFact};
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("client.c"),
            "#include <sys/neutrino.h>\nint connect_path(const char *path) { return open(path, 0); }\n",
        )
        .unwrap();
        let graph = empty_db();
        scan_workspace_event(&graph, dir.path(), &RepoNamespace::for_test()).unwrap();
        assert!(graph
            .get_all_nodes()
            .iter()
            .all(|node| node.node_type != NodeType::Topic));
        assert!(graph.get_all_nodes().iter().any(|node| {
            node.contract.iter().any(|fact| matches!(
                fact,
                ContractFact::TopicConsumer(TopicConsumerFact { broker, name, .. })
                    if broker == "qnx" && name == crate::server::sensors::util::TOPIC_DYNAMIC_SENTINEL
            ))
        }));
    }

    #[test]
    fn qnx_open_constant_for_regular_file_is_not_an_ipc_contract() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("client.c"),
            "#include <sys/neutrino.h>\n#define CONFIG_PATH \"/etc/device.conf\"\nvoid read_config(void) { int fd = open(CONFIG_PATH, 0); }\n",
        )
        .unwrap();
        let graph = empty_db();
        scan_workspace_event(&graph, dir.path(), &RepoNamespace::for_test()).unwrap();
        assert!(graph
            .get_all_nodes()
            .iter()
            .all(|node| node.node_type != NodeType::Topic));
        assert!(!graph.get_all_nodes().iter().any(|node| {
            node.contract.iter().any(|fact| {
                matches!(
                    fact,
                    ContractFact::TopicConsumer(consumer) if consumer.broker == "qnx"
                )
            })
        }));
    }

    #[test]
    fn qnx_send_on_untracked_coid_is_kept_as_dynamic_consumer() {
        use crate::federation::contracts::model::TopicConsumerFact;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("client.c"),
            "#include <sys/neutrino.h>\nvoid send_message(int coid) { MsgSend(coid, NULL, 0, NULL, 0); }\n",
        )
        .unwrap();
        let graph = empty_db();
        scan_workspace_event(&graph, dir.path(), &RepoNamespace::for_test()).unwrap();
        assert!(graph
            .get_all_nodes()
            .iter()
            .all(|node| node.node_type != NodeType::Topic));
        assert!(graph.get_all_nodes().iter().any(|node| {
            node.contract.iter().any(|fact| matches!(
                fact,
                ContractFact::TopicConsumer(TopicConsumerFact { broker, name, kind })
                    if broker == "qnx"
                        && name == crate::server::sensors::util::TOPIC_DYNAMIC_SENTINEL
                        && kind == &crate::federation::contracts::model::TopicConsumerKind::QnxSend
            ))
        }));
    }

    /// Every QNX client site of `source`, as `line kind path` (`?` when the
    /// path is unknown), and every server path, with `*` for a default.
    fn qnx_sites(source: &str) -> (Vec<String>, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("a.c"),
            format!("#include <sys/neutrino.h>\n{source}"),
        )
        .unwrap();
        let graph = empty_db();
        scan_workspace_event(&graph, dir.path(), &RepoNamespace::for_test()).unwrap();
        let (mut clients, mut servers) = (Vec::new(), Vec::new());
        for node in graph.get_all_nodes() {
            for fact in &node.contract {
                match fact {
                    ContractFact::TopicConsumer(c) => {
                        let dynamic =
                            c.name == crate::server::sensors::util::TOPIC_DYNAMIC_SENTINEL;
                        let path = if dynamic { "?" } else { c.name.as_str() };
                        let line = node.line_start.unwrap_or_default();
                        clients.push(format!("{line} {:?} {path}", c.kind));
                    }
                    ContractFact::QnxServer(s) => servers.extend(s.sites.iter().map(|site| {
                        let star = if site.default_path { "*" } else { "" };
                        format!("{}{star}", node.name.trim_start_matches("qnx/"))
                    })),
                    _ => {}
                }
            }
        }
        clients.sort();
        servers.sort();
        (clients, servers)
    }

    #[test]
    fn a_path_glued_from_parts_is_not_its_first_part() {
        let (clients, servers) = qnx_sites(
            "#define NAME \"gpio\"\n#define PATH \"/dev/\" NAME\nvoid f(void) {\n open(\"/dev/\" NAME, 0);\n open(PATH, 0);\n open(\"/dev/a\" \"b\", 0);\n resmgr_attach(d, 0, \"/dev/\" NAME, 0, 0, 0, 0, 0);\n}\n",
        );
        assert_eq!(
            clients,
            ["5 QnxConnect ?", "6 QnxConnect ?", "7 QnxConnect ?"]
        );
        assert!(servers.is_empty(), "{servers:?}");
    }

    #[test]
    fn a_file_scope_path_the_code_can_replace_is_only_a_default() {
        let file = |other: &str| {
            qnx_sites(&format!(
                "static const char *path = \"/dev/a\";\nvoid f(void) {{\n open(path, 0);\n resmgr_attach(d, 0, path, 0, 0, 0, 0, 0);\n}}\n{other}\n"
            ))
        };
        let known = (
            vec!["4 QnxConnect /dev/a".to_owned()],
            vec!["/dev/a".to_owned()],
        );
        assert_eq!(file(""), known);
        assert_eq!(
            file("void g(void) { const char *path; path = other(); }"),
            known,
            "a local variable of the same name is another one"
        );
        assert_eq!(
            file("void g(char *o) { path = o; }"),
            (
                vec!["4 QnxConnect ?".to_owned()],
                vec!["/dev/a*".to_owned()]
            )
        );
    }

    #[test]
    fn a_macro_with_two_values_names_no_path() {
        let source = |second: &str| {
            qnx_sites(&format!(
                "#ifdef X\n#define P \"/dev/a\"\n#else\n#define P \"{second}\"\n#endif\nvoid f(void) {{ open(P, 0); }}\n"
            ))
            .0
        };
        assert_eq!(source("/dev/b"), ["7 QnxConnect ?"]);
        assert_eq!(source("/dev/a"), ["7 QnxConnect /dev/a"]);
    }

    #[test]
    fn two_connections_on_one_line_leave_a_send_unknown() {
        let (clients, _) = qnx_sites(
            "void f(void) {\n int a = open(\"/dev/a\", 0), b = open(\"/dev/b\", 0);\n MsgSend(a, 0, 0, 0, 0);\n}\n",
        );
        assert_eq!(
            clients,
            ["3 QnxConnect /dev/a", "3 QnxConnect /dev/b", "4 QnxSend ?"]
        );
    }

    /// Outside `/dev` a path may be a file. A message sent to it says it is not.
    #[test]
    fn a_path_outside_dev_counts_when_messages_are_sent_to_it() {
        let (clients, _) = qnx_sites(
            "void f(void) {\n int a = open(\"/vehicle/speed\", 0);\n MsgSend(a, 0, 0, 0, 0);\n int b = open(\"/etc/conf\", 0);\n}\n",
        );
        assert_eq!(
            clients,
            ["3 QnxConnect /vehicle/speed", "4 QnxSend /vehicle/speed"]
        );
    }

    #[test]
    fn a_hub_sits_where_its_server_is() {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in [
            (
                "client/a.c",
                "#include <sys/neutrino.h>\nvoid f(void) { open(\"/dev/a\", 0); }\n",
            ),
            (
                "server/b.c",
                "void f(void) { resmgr_attach(d, 0, \"/dev/a\", 0, 0, 0, 0, 0); }\n",
            ),
        ] {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let graph = empty_db();
        scan_workspace_event(&graph, dir.path(), &RepoNamespace::for_test()).unwrap();
        let hub = graph
            .get_all_nodes()
            .into_iter()
            .find(|node| node.node_type == NodeType::Topic)
            .unwrap();
        assert_eq!(hub.path, "server/b.c");
    }

    fn gate_fixture(ext: &str) -> (Lang, TopicIdioms, IdiomGates) {
        let dir = tempfile::tempdir().unwrap();
        let patterns = Patterns::with_overrides(dir.path()).unwrap();
        let lang = ext_to_lang(ext).unwrap();
        let mut idioms: Vec<LangIdioms> = Vec::new();
        let i = topic_idioms_index(&mut idioms, &patterns, lang);
        idioms.swap_remove(i)
    }

    #[test]
    fn idiom_gate_never_hides_a_site_the_line_walk_would_find() {
        let mut positives = 0;
        for ext in GATE_EXTS {
            let (_, idioms, gates) = gate_fixture(ext);
            for content in GATE_CORPUS {
                let mut unresolved = Vec::new();
                let sites = detect_sites(
                    content,
                    ext,
                    &BTreeMap::new(),
                    &idioms,
                    &WrapperIndex::new(),
                    &mut unresolved,
                );
                if !gates.all.may_match(content) {
                    assert!(
                        sites.is_empty() && unresolved.is_empty(),
                        "gate hid a site: ext={ext} content={content:?}"
                    );
                } else if !sites.is_empty() {
                    positives += 1;
                }
            }
        }
        assert!(positives > 0, "corpus must exercise at least one real site");
    }

    #[test]
    fn idiom_gate_skips_a_file_with_no_candidates() {
        let (_, _, gates) = gate_fixture("py");
        assert!(!gates.all.may_match("def add(a, b):\n    return a + b\n"));
        assert!(!gates.producers.may_match(""));
    }

    #[test]
    fn idiom_gate_always_passes_crlf_files() {
        let (_, _, gates) = gate_fixture("py");
        assert!(gates
            .all
            .may_match("def add(a, b):\r\n    return a + b\r\n"));
    }

    #[test]
    fn literal_gate_matches_wrapper_names_anywhere() {
        let gate = util::IdiomGate::for_literals(["publish_order", "emit.event"]);
        assert!(gate.may_match("x = publish_order(1)\n"));
        assert!(gate.may_match("emit.event(2)\n"));
        assert!(
            !gate.may_match("emitXevent(2)\n"),
            "names are escaped, not regexes"
        );
        assert!(!util::IdiomGate::for_literals(std::iter::empty()).may_match("anything"));
    }

    /// Throwaway timing harness: `LAIN_SENSOR_SANITY_ROOT=<repo> cargo test
    /// --lib sensor_stage_timing -- --ignored --nocapture`. Runs the sensor
    /// over a real checkout on an empty graph and prints the stage log line.
    #[test]
    #[ignore]
    fn sensor_stage_timing_over_a_real_checkout() {
        let Ok(root) = std::env::var("LAIN_SENSOR_SANITY_ROOT") else {
            return;
        };
        let root = std::path::PathBuf::from(root);
        let _ = tracing_subscriber::fmt()
            .with_test_writer()
            .with_ansi(false)
            .try_init();
        let tmp = tempfile::tempdir().unwrap();
        let g = GraphDatabase::new(&tmp.path().join("db.bin")).unwrap();
        let started = std::time::Instant::now();
        let report = util::with_workspace_scan_cache(&root, || {
            scan_workspace_event_with_report(&g, &root, &RepoNamespace::for_test())
        })
        .unwrap();
        use std::hash::{Hash, Hasher};
        let mut ids: Vec<String> = g.get_all_nodes().into_iter().map(|n| n.id).collect();
        ids.sort();
        let mut h = std::collections::hash_map::DefaultHasher::new();
        ids.hash(&mut h);
        let unresolved: usize = report.unresolved.iter().map(|u| u.count).sum();
        println!(
            "event sensor total {:?}, emitted {}, unresolved {}, node-id fingerprint {:016x}",
            started.elapsed(),
            report.emitted,
            unresolved,
            h.finish()
        );
    }

    use super::*;
    use crate::federation::contracts::model::ContractFact;
    use crate::schema::{GraphNode, NodeType, RepoNamespace};

    fn empty_db() -> GraphDatabase {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("graph.bin");
        GraphDatabase::new(&path).unwrap()
    }

    fn write_cwd_file(name: &str, content: &str) -> std::path::PathBuf {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(name);
        std::fs::write(&p, content).unwrap();
        p
    }

    #[test]
    fn workspace_compiles_event_idioms_once_per_language_and_reloads_on_rescan() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..16 {
            std::fs::write(
                dir.path().join(format!("producer{index}.ts")),
                format!("producer.send({{ topic: 'orders.{index}' }});"),
            )
            .unwrap();
        }
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        IDIOM_SET_COMPILE_COUNT.with(|count| count.set(0));
        scan_workspace_event(&graph, dir.path(), &ns).unwrap();
        assert_eq!(IDIOM_SET_COMPILE_COUNT.with(|count| count.get()), 1);
        assert_eq!(
            graph
                .all_nodes()
                .iter()
                .filter(|n| n.node_type == NodeType::Topic)
                .count(),
            16
        );
        std::fs::write(dir.path().join("producer0.ts"), "// removed producer").unwrap();
        IDIOM_SET_COMPILE_COUNT.with(|count| count.set(0));
        scan_workspace_event(&graph, dir.path(), &ns).unwrap();
        assert_eq!(IDIOM_SET_COMPILE_COUNT.with(|count| count.get()), 1);
        assert_eq!(
            graph
                .all_nodes()
                .iter()
                .filter(|n| n.node_type == NodeType::Topic)
                .count(),
            15
        );
    }

    #[test]
    fn escaped_backslash_before_comment_does_not_emit_phantom_topic() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("producer.ts"),
            r#"const path = "C:\\"; // producer.send({ topic: 'ghost' });
producer.send({ topic: 'orders.created' });
"#,
        )
        .unwrap();
        let graph = empty_db();
        scan_workspace_event(&graph, dir.path(), &RepoNamespace::for_test()).unwrap();
        let topics: Vec<_> = graph
            .get_all_nodes()
            .into_iter()
            .filter(|n| n.node_type == NodeType::Topic)
            .map(|n| n.name)
            .collect();
        assert_eq!(topics, vec!["kafka/orders.created".to_string()]);
    }

    /// kafkajs `producer.send({ topic: 'orders.created' })` must emit
    /// a `Topic` node plus a `Produces` edge.
    #[test]
    fn kafkajs_producer_emits_produces_edge() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("orders.ts"),
            "async function publish() {\n  await producer.send({ topic: 'orders.created', messages: [] });\n}\n",
        )
        .unwrap();
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        let n = scan_workspace_event(&graph, dir.path(), &ns).unwrap();
        assert!(n >= 1, "expected at least 1 node, got {n}");

        let topics: Vec<_> = graph
            .get_all_nodes()
            .into_iter()
            .filter(|n| n.node_type == NodeType::Topic)
            .collect();
        assert!(
            topics.iter().any(|t| t.name == "kafka/orders.created"),
            "expected Topic kafka/orders.created, got {:?}",
            topics.iter().map(|t| &t.name).collect::<Vec<_>>()
        );

        let produces: Vec<_> = graph
            .all_edges()
            .into_iter()
            .filter(|e| e.edge_type == EdgeType::Produces)
            .collect();
        assert!(!produces.is_empty(), "expected at least one Produces edge");
    }

    /// kafkajs consumer: `consumer.run({ topics: ['orders.created'] })`.
    #[test]
    fn kafkajs_consumer_emits_consumes_edge() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("billing.ts"),
            "async function start() {\n  await consumer.run({ topics: ['orders.created'], eachMessage: handler });\n}\n",
        )
        .unwrap();
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        scan_workspace_event(&graph, dir.path(), &ns).unwrap();

        let consumes: Vec<_> = graph
            .all_edges()
            .into_iter()
            .filter(|e| e.edge_type == EdgeType::Consumes)
            .collect();
        assert!(!consumes.is_empty());
        let topics: Vec<_> = graph
            .get_all_nodes()
            .into_iter()
            .filter(|n| n.node_type == NodeType::Topic)
            .collect();
        assert!(
            topics.iter().any(|t| t.name == "kafka/orders.created"),
            "expected kafka/orders.created"
        );
    }

    /// aiokafka producer: `await producer.send_and_wait('orders.created', payload)`.
    #[test]
    fn aiokafka_producer_emits_produces_edge() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("orders.py"),
            "async def publish(producer):\n    await producer.send_and_wait('orders.created', payload)\n",
        )
        .unwrap();
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        scan_workspace_event(&graph, dir.path(), &ns).unwrap();

        let topics: Vec<_> = graph
            .get_all_nodes()
            .into_iter()
            .filter(|n| n.node_type == NodeType::Topic)
            .collect();
        assert!(
            topics.iter().any(|t| t.name == "kafka/orders.created"),
            "got {:?}",
            topics.iter().map(|t| &t.name).collect::<Vec<_>>()
        );
    }

    /// confluent_kafka (Python) `consumer.subscribe(["order.events"])`
    /// — the enterprise-mesh notify-worker shape. The constructor
    /// `Consumer({...})` carries no topic; the literal topic list on
    /// `subscribe` is the only evidence, and it must yield a
    /// `Consumes` edge on `kafka/<topic>`.
    #[test]
    fn confluent_kafka_subscribe_emits_consumes_edge() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("worker.py"),
            "from confluent_kafka import Consumer\n\n\
             CONSUMER_CONFIG = {\"group.id\": \"notify-worker\", \"bootstrap.servers\": \"kafka:9092\"}\n\n\
             def build_consumer():\n\
             \x20   consumer = Consumer(CONSUMER_CONFIG)\n\
             \x20   consumer.subscribe([\"order.events\"])\n\
             \x20   return consumer\n",
        )
        .unwrap();
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        scan_workspace_event(&graph, dir.path(), &ns).unwrap();

        let topics: Vec<_> = graph
            .get_all_nodes()
            .into_iter()
            .filter(|n| n.node_type == NodeType::Topic)
            .collect();
        assert!(
            topics.iter().any(|t| t.name == "kafka/order.events"),
            "confluent_kafka subscribe([...]) must emit Topic kafka/order.events; \
             got {:?}",
            topics.iter().map(|t| &t.name).collect::<Vec<_>>()
        );
        let consumes = graph
            .all_edges()
            .into_iter()
            .filter(|e| e.edge_type == EdgeType::Consumes)
            .count();
        assert!(consumes >= 1, "expected at least one Consumes edge");
        let fact_carrier = graph.get_all_nodes().into_iter().find(|n| {
            n.contract
                .iter()
                .any(|f| matches!(f, ContractFact::TopicConsumer(t) if t.name == "order.events"))
        });
        assert!(
            fact_carrier.is_some(),
            "a TopicConsumer fact for order.events must be recorded"
        );
    }

    /// pika (Python AMQP) `ch.basic_consume(queue=...)` must mint a
    /// typed `amqp/<queue>` topic — NOT `kafka/<queue>`. Before the
    /// AMQP patterns existed this shape produced zero sensor facts
    /// (the enterprise fixture's ledger-svc blind spot); the anchor
    /// miner's heuristic queue anchor is not a sensor edge.
    #[test]
    fn pika_basic_consume_emits_amqp_consumes_edge() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("ledger.py"),
            "import pika\n\
             ch = conn.channel()\n\
             ch.queue_bind(queue=\"order-events\", exchange=\"x\")\n\
             ch.basic_consume(queue=\"order-events\", on_message_callback=cb)\n",
        )
        .unwrap();
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        scan_workspace_event(&graph, dir.path(), &ns).unwrap();

        let topic = graph
            .get_all_nodes()
            .into_iter()
            .find(|n| n.node_type == NodeType::Topic && n.name == "amqp/order-events")
            .expect("amqp topic node (NOT kafka/order-events)");
        assert!(
            graph
                .all_edges()
                .iter()
                .any(|e| e.edge_type == EdgeType::Consumes && e.target_id == topic.id),
            "pika basic_consume must emit a Consumes edge to the amqp topic"
        );
    }

    /// `ch.basic_consume(queue=QUEUE_NAME)` where `QUEUE_NAME` is a
    /// bare identifier without a same-file `const` (or imported
    /// from another module — the constants table is per-file).
    /// The walker yields `IdiomMatch { literal: None, identifier:
    /// Some("QUEUE_NAME") }`, `resolve_idiom_capture` returns `None`
    /// because the constants table does not name it, and the
    /// emitter falls through to the dynamic-topic path: a
    /// synthetic per-site `Function` node carrying a
    /// `TopicConsumerFact` whose `name` is `TOPIC_DYNAMIC_SENTINEL`,
    /// no `Topic` hub (the literal-name form would have produced
    /// `amqp/<QUEUE_NAME>`, but there is no `QUEUE_NAME` to anchor
    /// on). Pinned end-to-end through the sensor — the joiner test
    /// `topic_join_dynamic_sentinel_is_unnormalized` exercises the
    /// dispatch path with a hand-built node, not the walker.
    #[test]
    fn dynamic_topic_on_consumer_emits_sentinel_synthetic_node_and_no_topic_hub() {
        use crate::federation::contracts::model::{
            ContractFact, TopicConsumerFact, TopicConsumerKind,
        };
        use crate::server::sensors::util::TOPIC_DYNAMIC_SENTINEL;
        let dir = tempfile::tempdir().unwrap();
        // `QUEUE_NAME` is a bare identifier with no same-file const
        // — the constants table has no entry for it, so
        // `resolve_idiom_capture` returns `None` for the consumer
        // walker.
        std::fs::write(
            dir.path().join("ledger.py"),
            "import pika\n\
             ch = conn.channel()\n\
             ch.basic_consume(queue=QUEUE_NAME, on_message_callback=cb)\n",
        )
        .unwrap();
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        scan_workspace_event(&graph, dir.path(), &ns).unwrap();

        let topic_nodes: Vec<_> = graph
            .get_all_nodes()
            .into_iter()
            .filter(|n| n.node_type == NodeType::Topic)
            .collect();
        assert!(
            topic_nodes.is_empty(),
            "a dynamic-topic consumer must NOT mint a Topic hub (no broker/name to anchor); got {topic_nodes:?}"
        );

        let synthetic: Vec<_> = graph
            .get_all_nodes()
            .into_iter()
            .filter(|n| {
                n.node_type == NodeType::Function
                    && n.name.starts_with(crate::server::sensors::util::TOPIC_READ_PREFIX)
                    && n.contract.iter().any(|f| {
                        matches!(f, ContractFact::TopicConsumer(TopicConsumerFact { name, broker: b, .. })
                            if name == TOPIC_DYNAMIC_SENTINEL && b == "amqp")
                    })
            })
            .collect();
        assert_eq!(
            synthetic.len(),
            1,
            "the consumer-side dynamic topic must emit exactly one synthetic per-site node carrying the sentinel fact; got {synthetic:?}"
        );
        // Exactly one fact on the node (the subscription).
        let contract = &synthetic[0].contract;
        assert_eq!(
            contract.len(),
            1,
            "the sentinel fact is the only contract fact on the synthetic node; got {contract:?}"
        );
        match &contract[0] {
            ContractFact::TopicConsumer(TopicConsumerFact { broker, name, kind }) => {
                assert_eq!(broker, "amqp", "pika broker label, not kafka");
                assert_eq!(name, TOPIC_DYNAMIC_SENTINEL);
                assert!(
                    matches!(kind, TopicConsumerKind::Subscription),
                    "basic_consume is a subscription"
                );
            }
            other => panic!("expected TopicConsumer with sentinel, got {other:?}"),
        }
    }

    /// pika `channel.queue_bind(queue=..., exchange=..., routing_key=...)`
    /// alone must mint a typed `amqp/<queue>` topic + Consumes edge.
    /// This is the acceptance fixtures' ONLY AMQP idiom (enterprise_
    /// {scale,mesh}'s ledger-svc binds its queue and never calls
    /// `basic_consume` / `basic_publish` / `queue_declare`), so an
    /// unrecognised `queue_bind` leaves the repo with zero sensor
    /// facts.
    #[test]
    fn pika_queue_bind_emits_amqp_consumes_edge() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("ledger.py"),
            "import pika\n\
             ch = conn.channel()\n\
             ch.queue_bind(queue=\"order-events\", exchange=\"platform\", routing_key=\"order-events\")\n",
        )
        .unwrap();
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        scan_workspace_event(&graph, dir.path(), &ns).unwrap();

        let topic = graph
            .get_all_nodes()
            .into_iter()
            .find(|n| n.node_type == NodeType::Topic && n.name == "amqp/order-events")
            .expect("queue_bind must mint the amqp topic node (NOT kafka/order-events)");
        assert!(
            graph
                .all_edges()
                .iter()
                .any(|e| e.edge_type == EdgeType::Consumes && e.target_id == topic.id),
            "pika queue_bind must emit a Consumes edge to the amqp topic"
        );
    }

    /// The broker label comes from the matched framework id, not from
    /// the filename or the DEFAULT_BROKER constant: a pika-shaped
    /// Python file mints `amqp/<queue>` while the aiokafka idiom in a
    /// sibling file still mints `kafka/<topic>`.
    #[test]
    fn broker_derives_from_framework_not_filename() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/a.py"),
            "ch.basic_publish(exchange='x', routing_key='q1', body=b)\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("src/b.py"), "producer.send('t1', msg)\n").unwrap();
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        scan_workspace_event(&graph, dir.path(), &ns).unwrap();

        let names: Vec<String> = graph
            .get_all_nodes()
            .into_iter()
            .filter(|n| n.node_type == NodeType::Topic)
            .map(|n| n.name)
            .collect();
        assert!(
            names.iter().any(|n| n == "amqp/q1"),
            "pika publish -> amqp/q1; got {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "kafka/t1"),
            "kafka send -> kafka/t1; got {names:?}"
        );
    }

    /// aiokafka `KafkaConsumer('orders.created')` constructor pattern.
    #[test]
    fn aiokafka_consumer_constructor_emits_consumes_edge() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("billing.py"),
            "def start():\n    consumer = KafkaConsumer('orders.created', bootstrap_servers='localhost:9092')\n",
        )
        .unwrap();
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        scan_workspace_event(&graph, dir.path(), &ns).unwrap();

        let consumes = graph
            .all_edges()
            .into_iter()
            .filter(|e| e.edge_type == EdgeType::Consumes)
            .count();
        assert!(consumes >= 1);
    }

    /// A pure producer must NOT emit a `TopicConsumer` fact. It
    /// produces; claiming it subscribes is a false consumer in
    /// `ContractIndex` — and false consumers are the noise that hides
    /// real ones.
    #[test]
    fn a_producer_site_emits_no_topic_consumer_fact() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("orders.ts"),
            "async function publish() {\n  await producer.send({ topic: 'orders.created', messages: [] });\n}\n",
        )
        .unwrap();
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        scan_workspace_event(&graph, dir.path(), &ns).unwrap();

        let consumers = graph
            .get_all_nodes()
            .into_iter()
            .filter(|n| {
                n.contract
                    .iter()
                    .any(|f| matches!(f, ContractFact::TopicConsumer(_)))
            })
            .count();
        assert_eq!(
            consumers, 0,
            "a producer site must not emit a TopicConsumer fact — it produces, \
             it does not subscribe"
        );
    }

    /// Two defects share one cause: the consumer-fact block runs for
    /// every site kind and de-dupes on `source_id`.
    ///
    /// 1. A producer site registers `TopicConsumer` for the topic it
    ///    *produces* — a false consumer in `ContractIndex`.
    /// 2. When the enclosing symbol is indexed, both sites share one
    ///    `source_id`, so the first site's fact wins the de-dupe and
    ///    the other site's real topic is **dropped** — a discovered
    ///    consumer disappearing, this codebase's worst failure.
    ///
    /// Minted explicitly (no tree-sitter indexer in `scan_workspace_event`)
    /// so case 2 is actually exercised.
    #[test]
    fn a_function_that_produces_and_consumes_keeps_the_consumer_fact() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("relay.py"),
            "def relay():\n    producer.send(topic='orders.created', value={})\n    c1 = KafkaConsumer('orders.shipped')\n    c2 = KafkaConsumer('orders.delivered')\n",
        )
        .unwrap();
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        let mut fn_node = GraphNode::new(NodeType::Function, "relay".into(), "relay.py".into());
        fn_node.line_start = Some(1);
        fn_node.line_end = Some(4);
        fn_node.id = GraphNode::generate_id(&NodeType::Function, "relay.py", "relay", Some(1), &ns);
        graph.upsert_node(fn_node).expect("insert enclosing symbol");

        scan_workspace_event(&graph, dir.path(), &ns).unwrap();

        let consumed: Vec<String> = graph
            .get_all_nodes()
            .into_iter()
            .flat_map(|n| {
                n.contract
                    .iter()
                    .filter_map(|f| match f {
                        ContractFact::TopicConsumer(t) => Some(t.name.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        assert!(
            !consumed.contains(&"orders.created".to_string()),
            "a producer must not register as a consumer of its own topic — \
             got {consumed:?}"
        );
        assert!(
            consumed.contains(&"orders.shipped".to_string()),
            "the orders.shipped consumer fact was dropped — got {consumed:?}"
        );
        assert!(
            consumed.contains(&"orders.delivered".to_string()),
            "a second topic site in the same function lost its fact to the \
             source_id de-dupe — got {consumed:?}"
        );
    }

    /// Two topic sites on ONE physical line share the synthetic node
    /// (`topic-read:<path>:<line>`), and `GraphNode.contract` holds a
    /// single fact — so at most one of them can be recorded. But which
    /// one must not depend on the order the regex walk happened to see
    /// them in: a `Produces` site processed first used to claim the
    /// de-dupe slot with NO fact, and the real consumer on the same
    /// line then lost its fact entirely.
    #[test]
    fn a_consumer_fact_is_never_lost_to_a_same_line_producer() {
        for (label, line) in [
            (
                "producer first",
                "    producer.send(topic='orders.created', value={}); c = KafkaConsumer('orders.shipped')\n",
            ),
            (
                "consumer first",
                "    c = KafkaConsumer('orders.shipped'); producer.send(topic='orders.created', value={})\n",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("relay.py"), format!("def relay():\n{line}")).unwrap();
            let graph = empty_db();
            let ns = RepoNamespace::for_test();
            scan_workspace_event(&graph, dir.path(), &ns).unwrap();

            let consumed: Vec<String> = graph
                .get_all_nodes()
                .into_iter()
                .flat_map(|n| {
                n.contract
                .iter()
                .filter_map(|f| match f {
                    ContractFact::TopicConsumer(t) => Some(t.name.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
            })
                .collect();
            assert!(
                consumed.contains(&"orders.shipped".to_string()),
                "{label}: the consumer's fact must survive sharing a line \
                 with a producer — got {consumed:?}"
            );
        }
    }

    /// The point of `contract` being a list: two subscriptions to
    /// different topics on one physical line share the synthetic node
    /// (`topic-read:<path>:<line>`), and each must be recorded. When
    /// `contract` held a single fact the second topic's consumer
    /// vanished — a discovered consumer silently disappearing.
    #[test]
    fn two_subscriptions_on_one_line_are_both_recorded() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("relay.py"),
            "def relay():\n    c = KafkaConsumer('orders.shipped'); d = KafkaConsumer('orders.delivered')\n",
        )
        .unwrap();
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        scan_workspace_event(&graph, dir.path(), &ns).unwrap();

        let consumed: Vec<String> = graph
            .get_all_nodes()
            .into_iter()
            .flat_map(|n| n.contract)
            .filter_map(|f| match f {
                ContractFact::TopicConsumer(t) => Some(t.name),
                _ => None,
            })
            .collect();
        assert!(
            consumed.contains(&"orders.shipped".to_string()),
            "first subscription lost: {consumed:?}"
        );
        assert!(
            consumed.contains(&"orders.delivered".to_string()),
            "second subscription on the same line must not be dropped — got {consumed:?}"
        );
    }

    /// Celery `@app.task` decorator emits a scheduled topic.
    #[test]
    fn celery_task_emits_scheduled_topic() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("tasks.py"),
            "@app.task\ndef process_order(order_id):\n    pass\n",
        )
        .unwrap();
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        scan_workspace_event(&graph, dir.path(), &ns).unwrap();

        let topics: Vec<_> = graph
            .get_all_nodes()
            .into_iter()
            .filter(|n| n.node_type == NodeType::Topic)
            .collect();
        assert!(!topics.is_empty(), "expected at least one scheduled Topic");
    }

    /// A Celery task with another decorator stacked under `@app.task` is still
    /// named after its function. Before this, the lookahead stopped at the
    /// second decorator, so the task had no name and became a dynamic consumer.
    #[test]
    fn celery_task_under_a_stacked_decorator_keeps_its_function_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("tasks.py"),
            "@app.task\n@allow_writer()\ndef recalculate_order(order_id):\n    pass\n",
        )
        .unwrap();
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        scan_workspace_event(&graph, dir.path(), &ns).unwrap();

        let names: Vec<String> = graph
            .get_all_nodes()
            .into_iter()
            .filter(|n| n.node_type == NodeType::Topic)
            .map(|n| n.name)
            .collect();
        assert!(
            names.contains(&"celery/recalculate_order".to_string()),
            "got {names:?}"
        );
    }

    /// NestJS `@Cron('0 0 * * *')` emits a scheduled topic.
    #[test]
    fn nestjs_cron_emits_scheduled_topic() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("scheduler.ts"),
            "@Cron('0 0 * * *')\nasync function rollup() {}\n",
        )
        .unwrap();
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        scan_workspace_event(&graph, dir.path(), &ns).unwrap();

        let topics: Vec<_> = graph
            .get_all_nodes()
            .into_iter()
            .filter(|n| n.node_type == NodeType::Topic)
            .collect();
        assert!(!topics.is_empty(), "expected at least one scheduled Topic");
    }

    /// kafka-go: `producer.SendMessage(&kafka.Message{Topic: "orders.created"})`.
    #[test]
    fn kafka_go_producer_emits_produces_edge() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("orders.go"),
            "func publish(w *kafka.Writer) error {\n    return w.SendMessages(&kafka.Message{Topic: \"orders.created\", Value: []byte(\"x\")})\n}\n",
        )
        .unwrap();
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        scan_workspace_event(&graph, dir.path(), &ns).unwrap();

        let topics: Vec<_> = graph
            .get_all_nodes()
            .into_iter()
            .filter(|n| n.node_type == NodeType::Topic)
            .collect();
        assert!(
            topics.iter().any(|t| t.name == "kafka/orders.created"),
            "got {:?}",
            topics.iter().map(|t| &t.name).collect::<Vec<_>>()
        );
    }

    const SQS_WRAPPER: &str = "import boto3\nc = boto3.client(\"sqs\")\n\ndef publish(queue_name, payload):\n    c.send_message(QueueUrl=queue_name, MessageBody=payload)\n";

    fn topic_names(graph: &GraphDatabase) -> Vec<String> {
        graph
            .get_all_nodes()
            .into_iter()
            .filter(|n| n.node_type == NodeType::Topic)
            .map(|n| n.name)
            .collect()
    }

    /// A wrapper whose topic is a parameter of its SDK call: the literal
    /// passed at a call site in another file is the producer's topic.
    #[test]
    fn wrapper_call_site_in_another_file_resolves_its_literal_topic() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("sqs.py"), SQS_WRAPPER).unwrap();
        std::fs::write(
            dir.path().join("checkout.py"),
            "from sqs import publish\n\ndef place(order):\n    publish(\"orders-created\", order)\n",
        )
        .unwrap();
        let graph = empty_db();
        scan_workspace_event(&graph, dir.path(), &RepoNamespace::for_test()).unwrap();
        assert!(
            topic_names(&graph).contains(&"sqs/orders-created".to_string()),
            "got {:?}",
            topic_names(&graph)
        );
    }

    /// A non-literal argument at the wrapper's position names no topic.
    #[test]
    fn wrapper_call_site_with_a_variable_topic_names_no_topic() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("sqs.py"), SQS_WRAPPER).unwrap();
        std::fs::write(
            dir.path().join("checkout.py"),
            "from sqs import publish\n\ndef place(order):\n    publish(order.queue, order)\n",
        )
        .unwrap();
        let graph = empty_db();
        scan_workspace_event(&graph, dir.path(), &RepoNamespace::for_test()).unwrap();
        assert!(
            topic_names(&graph).is_empty(),
            "got {:?}",
            topic_names(&graph)
        );
    }

    /// Two wrappers with one name are ambiguous, so neither expands.
    #[test]
    fn a_wrapper_name_defined_twice_is_not_expanded() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("sqs.py"), SQS_WRAPPER).unwrap();
        std::fs::write(dir.path().join("sns.py"), SQS_WRAPPER).unwrap();
        std::fs::write(
            dir.path().join("checkout.py"),
            "from sqs import publish\n\ndef place(order):\n    publish(\"orders-created\", order)\n",
        )
        .unwrap();
        let graph = empty_db();
        scan_workspace_event(&graph, dir.path(), &RepoNamespace::for_test()).unwrap();
        assert!(
            topic_names(&graph).is_empty(),
            "got {:?}",
            topic_names(&graph)
        );
    }

    /// `task.delay(...)` enqueues the Celery task the `@app.task` consumer names,
    /// so the call is a producer of the same `celery/<name>` hub.
    #[test]
    fn celery_delay_call_produces_the_task_topic() {
        let caller = "from tasks import set_order_search\n\ndef place(order):\n    set_order_search.delay(order.id)\n";
        let idioms = util::topic_idioms_for(Patterns::patterns(), Lang::Python);
        let mut unresolved = Vec::new();
        let sites = detect_sites(
            caller,
            "py",
            &BTreeMap::new(),
            &idioms,
            &WrapperIndex::new(),
            &mut unresolved,
        );
        let produced: Vec<&DetectedSite> = sites
            .iter()
            .filter(|s| s.kind == SiteKind::Produces)
            .collect();
        assert_eq!(produced.len(), 1, "{sites:?}");
        assert_eq!(produced[0].topic.as_deref(), Some("set_order_search"));
        assert_eq!(produced[0].broker, "celery");
    }

    /// rdkafka: `FutureRecord::to("orders.created")` is the canonical
    /// publish shape. The detector pulls the topic name out of the
    /// first argument.
    #[test]
    fn rdkafka_producer_emits_produces_edge() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("orders.rs"),
            "fn publish(p: FutureProducer) {\n    let record = FutureRecord::to(\"orders.created\").payload(b\"x\");\n    p.send(record, Duration::from_secs(1));\n}\n",
        )
        .unwrap();
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        scan_workspace_event(&graph, dir.path(), &ns).unwrap();

        let topics: Vec<_> = graph
            .get_all_nodes()
            .into_iter()
            .filter(|n| n.node_type == NodeType::Topic)
            .collect();
        assert!(
            topics.iter().any(|t| t.name == "kafka/orders.created"),
            "rdkafka FutureRecord::to must emit a Topic; got {:?}",
            topics.iter().map(|t| &t.name).collect::<Vec<_>>()
        );
    }

    /// Same-file constants: `const FOO = 'orders.created';`
    /// then `producer.send({ topic: FOO })` resolves to `orders.created`.
    #[test]
    fn ts_constant_topic_name_is_resolved() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("orders.ts"),
            "const TOPIC_NAME = 'orders.created';\nasync function publish() {\n  await producer.send({ topic: TOPIC_NAME, messages: [] });\n}\n",
        )
        .unwrap();
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        scan_workspace_event(&graph, dir.path(), &ns).unwrap();

        let topics: Vec<_> = graph
            .get_all_nodes()
            .into_iter()
            .filter(|n| n.node_type == NodeType::Topic)
            .collect();
        assert!(
            topics.iter().any(|t| t.name == "kafka/orders.created"),
            "TOPIC_NAME constant must resolve; got {:?}",
            topics.iter().map(|t| &t.name).collect::<Vec<_>>()
        );
    }

    /// Dynamic topic arg (`topic: variable`) is dropped silently —
    /// no Topic node is emitted (nothing else records the call today).
    #[test]
    fn dynamic_topic_arg_does_not_emit_topic_node() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("orders.ts"),
            "async function publish(topic) {\n  await producer.send({ topic: topic, messages: [] });\n}\n",
        )
        .unwrap();
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        scan_workspace_event(&graph, dir.path(), &ns).unwrap();

        let topics = graph
            .get_all_nodes()
            .into_iter()
            .filter(|n| n.node_type == NodeType::Topic)
            .count();
        assert_eq!(topics, 0, "dynamic topic must not emit a Topic node");
    }

    /// `replace_sensor_output` retracts prior output: a second scan
    /// after the source is changed must not leave stale nodes behind.
    #[test]
    fn rescan_retracts_stale_topic_nodes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("a.ts"),
            "producer.send({ topic: 'orders.created' });\n",
        )
        .unwrap();
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        scan_workspace_event(&graph, dir.path(), &ns).unwrap();
        assert!(
            graph
                .get_all_nodes()
                .into_iter()
                .any(|n| n.node_type == NodeType::Topic),
            "first scan should produce a Topic"
        );

        // Rewrite the file with a different topic.
        std::fs::write(
            dir.path().join("a.ts"),
            "producer.send({ topic: 'orders.updated' });\n",
        )
        .unwrap();
        scan_workspace_event(&graph, dir.path(), &ns).unwrap();
        let names: Vec<_> = graph
            .get_all_nodes()
            .into_iter()
            .filter(|n| n.node_type == NodeType::Topic)
            .map(|n| n.name)
            .collect();
        assert!(
            !names.iter().any(|n| n == "kafka/orders.created"),
            "stale Topic must be retracted; got {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "kafka/orders.updated"),
            "new Topic must be present; got {names:?}"
        );
    }

    /// A file with no event-side surface must not emit any Topic or
    /// Produces/Consumes edge.
    #[test]
    fn benign_file_emits_no_topic() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.md"), "# nothing to see here\n").unwrap();
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        let n = scan_workspace_event(&graph, dir.path(), &ns).unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn extract_string_literal_handles_double_and_single_quotes() {
        assert_eq!(
            extract_string_literal("\"orders.created\","),
            Some("orders.created".into())
        );
        assert_eq!(
            extract_string_literal("'orders.created'"),
            Some("orders.created".into())
        );
        assert_eq!(extract_string_literal("foo"), None);
    }

    #[test]
    fn collect_constants_extracts_const_and_let() {
        let src = "const A = 'foo';\nlet B = \"bar\";\nconst c = 'baz';\n";
        let constants = collect_same_file_constants(src, "ts", &ScalarBindingIndex::default());
        assert_eq!(constants.get("A"), Some(&"foo".to_string()));
        assert_eq!(constants.get("B"), Some(&"bar".to_string()));
        assert_eq!(constants.get("c"), Some(&"baz".to_string()));
    }

    #[test]
    fn collect_constants_for_python_module_level_assignments() {
        let src = "TOPIC = \"orders.created\"\n";
        let constants = collect_same_file_constants(src, "py", &ScalarBindingIndex::default());
        assert_eq!(constants.get("TOPIC"), Some(&"orders.created".to_string()));
    }

    // Ensure the read/scan helpers don't emit anything for a file
    // whose only AST-level input is a comment or an unrelated string.
    #[test]
    fn negative_coverage_only_comments_do_not_match() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("a.ts"),
            "// producer.send({ topic: 'orders.created' })\n",
        )
        .unwrap();
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        scan_workspace_event(&graph, dir.path(), &ns).unwrap();
        let topics = graph
            .get_all_nodes()
            .into_iter()
            .filter(|n| n.node_type == NodeType::Topic)
            .count();
        assert_eq!(topics, 0, "commented-out code must not emit Topics");
    }

    /// An Avro schema that names a topic bound to an already-emitted
    /// `Topic` must produce the full payload node set — `Schema` +
    /// `Field` + `HasField` (mirroring `grpc_provider_sensor`'s proto
    /// message output) — plus the `Topic → Schema` `PayloadSchema`
    /// edge. The topic comes from a producer site in the same scan, so
    /// the edge endpoint is materialized in the same sensor batch.
    #[test]
    fn avro_schema_with_topic_emits_payload_schema_edge() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("schemas")).unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("schemas/order.avsc"),
            r#"{
        "type": "record", "name": "Order", "topic": "order.events",
        "fields": [{"name": "customer_id", "type": "string"}]
    }"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/producer.py"),
            "producer.send('order.events', msg)\n",
        )
        .unwrap();
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        scan_workspace_event(&graph, dir.path(), &ns).unwrap();

        let schema = graph
            .get_all_nodes()
            .into_iter()
            .find(|n| n.node_type == NodeType::Schema && n.name.contains("Order"))
            .expect("schema node");
        let topic = graph
            .get_all_nodes()
            .into_iter()
            .find(|n| n.node_type == NodeType::Topic && n.name.ends_with("order.events"))
            .expect("topic node");
        assert!(
            graph.all_edges().iter().any(|e| {
                e.edge_type == EdgeType::PayloadSchema
                    && e.source_id == topic.id
                    && e.target_id == schema.id
            }),
            "Topic -> PayloadSchema edge missing"
        );
        let field = graph
            .get_all_nodes()
            .into_iter()
            .find(|n| n.node_type == NodeType::Field && n.name == "customer_id")
            .expect("field node");
        assert!(
            graph.all_edges().iter().any(|e| {
                e.edge_type == EdgeType::HasField
                    && e.source_id == schema.id
                    && e.target_id == field.id
            }),
            "Schema -> HasField -> Field edge missing"
        );
    }

    /// A schema with no `topic` still emits its `Schema` node — the
    /// payload definition is real — but no `PayloadSchema` edge: with
    /// no `Topic` node there is nothing to bind, and `insert_edges_batch`
    /// would silently drop a dangling edge anyway (`graph/mod.rs:1156`).
    #[test]
    fn avro_schema_without_topic_emits_schema_but_no_payload_edge() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("schemas")).unwrap();
        std::fs::write(
            dir.path().join("schemas/audit.avsc"),
            r#"{
        "type": "record", "name": "Audit",
        "fields": [{"name": "actor", "type": "string"}]
    }"#,
        )
        .unwrap();
        let graph = empty_db();
        let ns = RepoNamespace::for_test();
        scan_workspace_event(&graph, dir.path(), &ns).unwrap();

        assert!(
            graph
                .get_all_nodes()
                .into_iter()
                .any(|n| n.node_type == NodeType::Schema && n.name.contains("Audit")),
            "the Audit schema node must be emitted even without a topic"
        );
        assert!(
            !graph
                .all_edges()
                .iter()
                .any(|e| e.edge_type == EdgeType::PayloadSchema),
            "no topic -> nothing to bind; a dangling PayloadSchema edge would lie"
        );
    }

    // Silence unused-import warnings when the file is compiled in a
    // subset of feature flags.
    #[allow(dead_code)]
    fn _silence_unused(_g: &GraphDatabase) {
        let _ = write_cwd_file;
        let _n = GraphNode::new(NodeType::Topic, "x".into(), "y".into());
    }
}
