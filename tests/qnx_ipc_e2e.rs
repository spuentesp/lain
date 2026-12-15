//! QNX message-passing contracts end to end, over the five-repository
//! fixture in `tests/fixtures/qnx/`: real git commits, real snapshots, and
//! the MCP tools an agent calls.

#[path = "support/contracts_snapshot_harness.rs"]
mod harness;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use lain::federation::config::{FederationConfig, RepoConfig, SourceConfig};
use lain::federation::contracts::config::ContractFederationConfig;
use lain::federation::contracts::index_cache::IndexCache;
use lain::federation::contracts::snapshots::manager::SnapshotManager;
use lain::server::mcp::contract_tools::analysis::diff_contracts_handle;
use lain::server::mcp::contract_tools::analysis::get_coverage_handle;
use lain::server::mcp::contract_tools::contracts::{
    get_qnx_ipc_map_handle, list_unresolved_handle,
};
use lain::server::mcp::handler::HandlerStatus;
use serde_json::{json, Value};

const REPOS: [&str; 5] = [
    "msg-contracts",
    "sensor-resmgr",
    "brake-client",
    "telemetry-client",
    "negative-cases",
];

struct Federation {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    manager: Arc<SnapshotManager>,
    config: Arc<ContractFederationConfig>,
    base: String,
}

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/qnx")
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=Lain Fixture",
            "-c",
            "user.email=fixture@lain.local",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.autocrlf=false",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn commit(dir: &Path, tag: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", tag]);
    git(dir, &["tag", tag]);
}

impl Federation {
    async fn new() -> Self {
        Self::of(&fixture_dir(), &REPOS).await
    }

    async fn of(fixture: &Path, names: &[&str]) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let mut yaml = String::from("services:\n");
        let mut repos = Vec::new();
        for repo in names {
            copy_tree(&fixture.join(repo), &root.join(repo));
            git(&root.join(repo), &["init", "-q"]);
            commit(&root.join(repo), "base");
            yaml.push_str(&format!(
                "  - name: {repo}\n    repo: {repo}\n    paths: []\n"
            ));
            repos.push(RepoConfig {
                packages: Vec::new(),
                index_timeout_secs: None,
                id: repo.to_string(),
                source: SourceConfig::WorkspaceDir {
                    path: root.join(repo),
                },
            });
        }
        std::fs::write(root.join("repos.yaml"), yaml).unwrap();
        let federation = FederationConfig {
            data_dir: root.join(".lain-data"),
            repos,
            ..FederationConfig::default()
        };
        let manager = SnapshotManager::with_cap(
            &federation.data_dir,
            IndexCache::new(&federation.data_dir),
            2,
        );
        manager.set_repo_source_resolver(SnapshotManager::resolver_from_config(&federation));
        let config = harness::contract_config(&root);
        let pins: BTreeMap<_, _> = names
            .iter()
            .map(|repo| (repo.to_string(), harness::rev_parse(&root, repo, "base")))
            .collect();
        let base = harness::prepare_ready(&manager, pins, None, config.clone()).await;
        Self {
            _tmp: tmp,
            root,
            manager,
            config,
            base,
        }
    }

    /// Commit `edit`'s changes to one repo and snapshot the federation there.
    async fn head(&self, repo: &str, tag: &str, edit: impl FnOnce(&Path)) -> String {
        let dir = self.root.join(repo);
        git(&dir, &["checkout", "-q", "base"]);
        edit(&dir);
        commit(&dir, tag);
        harness::derive_head(
            &self.manager,
            self.config.clone(),
            &self.root,
            &self.base,
            &[(repo, tag)],
        )
        .await
    }

    async fn map(&self, snapshot: &str) -> Value {
        let status = HandlerStatus::for_test();
        let ctx = harness::snapshot_ctx(&self.manager, &status);
        let out = get_qnx_ipc_map_handle(&ctx, json!({"snapshot": snapshot}))
            .await
            .unwrap();
        assert!(!out.is_error, "{:#}", out.structured);
        out.structured["data"].clone()
    }

    async fn diff(&self, head: &str) -> Vec<Value> {
        let status = HandlerStatus::for_test();
        let ctx = harness::snapshot_ctx(&self.manager, &status);
        let out = diff_contracts_handle(&ctx, json!({"base": self.base, "head": head, "cap": 100}))
            .await
            .unwrap();
        assert!(!out.is_error, "{:#}", out.structured);
        out.structured["data"]["changes"]
            .as_array()
            .unwrap()
            .clone()
    }
}

fn hub<'a>(map: &'a Value, name: &str) -> &'a Value {
    map["hubs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|hub| hub["name"] == json!(name))
        .unwrap_or_else(|| panic!("no hub {name}: {map:#}"))
}

/// `(repo, line, site_kind, association)` for each client of a hub.
fn clients(hub: &Value) -> BTreeSet<(String, u64, String, String)> {
    let text = |v: &Value| v.as_str().unwrap_or("-").to_string();
    hub["clients"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                text(&c["repo"]),
                c["line"].as_u64().unwrap_or(0),
                text(&c["site_kind"]),
                text(&c["association"]),
            )
        })
        .collect()
}

fn client(repo: &str, line: u64, kind: &str, association: &str) -> (String, u64, String, String) {
    (repo.into(), line, kind.into(), association.into())
}

fn line_of(repo: &str, needle: &str) -> u64 {
    let text = std::fs::read_to_string(fixture_dir().join(repo).join("src/main.c")).unwrap();
    text.lines().position(|l| l.contains(needle)).unwrap() as u64 + 1
}

#[tokio::test]
async fn the_map_lists_every_fixture_contract_and_nothing_else() {
    let fed = Federation::new().await;
    let map = fed.map(&fed.base).await;

    let names: Vec<_> = map["hubs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["/dev/name/local/brake", "/dev/sensor"], "{map:#}");

    for (name, call) in [
        ("/dev/sensor", "resmgr_attach(dpp"),
        ("/dev/name/local/brake", "name_attach(NULL"),
    ] {
        let servers = hub(&map, name)["servers"].as_array().unwrap();
        assert_eq!(servers.len(), 1, "{map:#}");
        assert_eq!(servers[0]["repo"], json!("sensor-resmgr"));
        assert_eq!(servers[0]["path"], json!("src/main.c"));
        assert_eq!(servers[0]["line"], json!(line_of("sensor-resmgr", call)));
        assert_eq!(
            hub(&map, name)["payload"][0]["defined_in"],
            json!("msg-contracts/include/sensor_msg.h")
        );
        assert_eq!(
            hub(&map, name)["payload"][0]["fields"],
            json!([
                {"path": "hdr.type", "type": "uint16_t"},
                {"path": "hdr.subtype", "type": "uint16_t"},
                {"path": "value", "type": "uint32_t"},
            ])
        );
    }
    assert_eq!(
        clients(hub(&map, "/dev/sensor")),
        BTreeSet::from([
            client(
                "brake-client",
                line_of("brake-client", "open("),
                "connect",
                "-"
            ),
            client(
                "brake-client",
                line_of("brake-client", "MsgSend(fd"),
                "send",
                "shared"
            ),
        ])
    );
    assert_eq!(
        clients(hub(&map, "/dev/name/local/brake")),
        BTreeSet::from([
            client(
                "telemetry-client",
                line_of("telemetry-client", "name_open("),
                "connect",
                "-"
            ),
            client(
                "telemetry-client",
                line_of("telemetry-client", "MsgSend(coid"),
                "send",
                "local_copy"
            ),
        ])
    );

    let unresolved: BTreeSet<_> = map["unresolved"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| {
            (
                u["repo"].as_str().unwrap().to_string(),
                u["line"].as_u64().unwrap(),
                u["reason"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        unresolved,
        BTreeSet::from([
            (
                "telemetry-client".into(),
                line_of("telemetry-client", "open(argv"),
                "DynamicTopic".into()
            ),
            (
                "negative-cases".into(),
                line_of("negative-cases", "MsgSend(coid"),
                "DynamicTopic".into()
            ),
            (
                "negative-cases".into(),
                line_of("negative-cases", "/dev/sensor/raw"),
                "NoMatch".into()
            ),
            (
                "negative-cases".into(),
                line_of("negative-cases", "open(\"sensor\""),
                "RelativePath".into()
            ),
            (
                "negative-cases".into(),
                line_of("negative-cases", "/net/node2"),
                "RemoteNode".into()
            ),
        ]),
        "{map:#}"
    );
}

#[tokio::test]
async fn inserting_a_field_reports_one_layout_change_and_one_definition_mismatch() {
    let fed = Federation::new().await;
    let head = fed
        .head("msg-contracts", "insert-flags", |dir| {
            copy_tree(
                &fixture_dir().join("scenarios/insert-flags/msg-contracts"),
                dir,
            )
        })
        .await;
    let changes = fed.diff(&head).await;
    assert_eq!(changes.len(), 2, "{changes:#?}");
    let find = |what: &str| {
        changes
            .iter()
            .find(|c| c["qnx"]["change"] == json!(what))
            .unwrap_or_else(|| panic!("no {what}: {changes:#?}"))
    };

    let layout = find("LayoutChanged");
    assert_eq!(layout["kind"], json!("FieldTypeChanged"));
    assert_eq!(
        layout["endpoint"],
        json!({"service": "sensor-resmgr", "key": "topic:qnx//dev/sensor"})
    );
    assert_eq!(layout["class"], json!("NeedsInvestigation"));
    assert_eq!(layout["impact"]["class"], json!("NeedsInvestigation"));
    assert_eq!(
        layout["qnx"],
        json!({
            "change": "LayoutChanged",
            "struct": "sensor_msg_t",
            "header": "msg-contracts/include/sensor_msg.h",
            "fields_old": ["hdr.type", "hdr.subtype", "value"],
            "fields_new": ["hdr.type", "hdr.subtype", "flags", "value"],
            "conditional": false,
            "sites": [{
                "repo": "brake-client",
                "path": "src/main.c",
                "line": line_of("brake-client", "MsgSend(fd"),
                "site_kind": "send",
                "association": "shared",
            }],
        })
    );

    let mismatch = find("DefinitionMismatch");
    assert_eq!(
        mismatch["endpoint"],
        json!({"service": "sensor-resmgr", "key": "topic:qnx//dev/name/local/brake"})
    );
    assert_eq!(mismatch["class"], json!("Verified"));
    assert_eq!(mismatch["impact"]["class"], json!("Verified"));
    assert_eq!(
        mismatch["qnx"]["sites"],
        json!([{
            "repo": "telemetry-client",
            "path": "src/main.c",
            "line": line_of("telemetry-client", "MsgSend(coid"),
            "site_kind": "send",
            "association": "local_copy",
        }])
    );
}

/// The field names stay the same, only the bytes move: a narrower integer,
/// a swap, and a longer array are all layout changes.
#[tokio::test]
async fn changes_that_keep_field_names_are_still_layout_changes() {
    let fed = Federation::new().await;
    let edits: [(&str, &str, &str); 5] = [
        ("retype", "uint32_t value;", "uint16_t value;"),
        (
            "reorder",
            "        uint16_t type;\n        uint16_t subtype;",
            "        uint16_t subtype;\n        uint16_t type;",
        ),
        ("array", "uint32_t value;", "uint32_t value[2];"),
        // The old bytes keep their offsets, but `sizeof` grows and the server
        // may reject the old length, so it is still reported.
        (
            "append",
            "uint32_t value;",
            "uint32_t value;\n    uint32_t crc;",
        ),
        ("remove", "        uint16_t subtype;\n", ""),
    ];
    for (tag, from, to) in edits {
        let head = fed
            .head("msg-contracts", tag, |dir| {
                let header = dir.join("include/sensor_msg.h");
                let text = std::fs::read_to_string(&header).unwrap();
                assert!(text.contains(from), "{tag}: fixture text moved");
                std::fs::write(&header, text.replace(from, to)).unwrap();
            })
            .await;
        let changes = fed.diff(&head).await;
        let kinds: BTreeSet<_> = changes
            .iter()
            .map(|c| c["qnx"]["change"].as_str().unwrap_or("-").to_string())
            .collect();
        assert_eq!(
            kinds,
            BTreeSet::from([
                "DefinitionMismatch".to_string(),
                "LayoutChanged".to_string()
            ]),
            "{tag}: {changes:#?}"
        );
        let generic = if tag == "remove" {
            "FieldRemoved"
        } else {
            "FieldTypeChanged"
        };
        for change in &changes {
            assert_eq!(change["kind"], json!(generic), "{tag}: {change:#}");
        }
    }
}

/// Rewrite the shared header of the message contracts.
fn edit_header(dir: &Path, from: &str, to: &str) {
    let header = dir.join("include/sensor_msg.h");
    let text = std::fs::read_to_string(&header).unwrap();
    assert!(text.contains(from));
    std::fs::write(&header, text.replace(from, to)).unwrap();
}

#[tokio::test]
async fn a_removed_field_is_the_one_the_change_names() {
    let fed = Federation::new().await;
    let head = fed
        .head("msg-contracts", "no-subtype", |dir| {
            edit_header(dir, "        uint16_t subtype;\n", "")
        })
        .await;
    let changes = fed.diff(&head).await;
    assert_eq!(changes.len(), 2, "{changes:#?}");
    for change in &changes {
        assert_eq!(change["kind"], json!("FieldRemoved"), "{change:#}");
        assert_eq!(change["field"], json!("hdr.subtype"), "{change:#}");
        assert_eq!(change["from"], json!("uint16_t"), "{change:#}");
        assert_eq!(change["to"], json!(""), "{change:#}");
    }
}

/// Two definitions under `#ifdef` do not delete the struct: which one applies
/// depends on the build.
#[tokio::test]
async fn a_second_ifdef_variant_is_a_conditional_change() {
    let fed = Federation::new().await;
    let head = fed
        .head("msg-contracts", "variant", |dir| {
            edit_header(
                dir,
                "typedef struct sensor_msg {",
                "#ifdef WIDE\ntypedef struct sensor_msg {\n    uint64_t wide;\n} sensor_msg_t;\n#else\ntypedef struct sensor_msg {",
            );
            edit_header(dir, "} sensor_msg_t;\n\n#endif", "} sensor_msg_t;\n#endif\n\n#endif");
        })
        .await;
    let changes = fed.diff(&head).await;
    assert!(!changes.is_empty());
    for change in &changes {
        assert_eq!(change["qnx"]["fields_new"], json!(["wide"]), "{change:#}");
        assert_eq!(change["qnx"]["conditional"], json!(true), "{change:#}");
        assert_eq!(change["class"], json!("NeedsInvestigation"), "{change:#}");
    }
}

#[tokio::test]
async fn a_client_may_name_the_struct_by_its_tag() {
    let fed = Federation::new().await;
    let head = fed
        .head("brake-client", "tag", |dir| {
            let source = dir.join("src/main.c");
            let text = std::fs::read_to_string(&source).unwrap();
            std::fs::write(
                &source,
                text.replace("sensor_msg_t msg", "struct sensor_msg msg"),
            )
            .unwrap();
        })
        .await;
    let map = fed.map(&head).await;
    assert!(
        clients(hub(&map, "/dev/sensor")).contains(&client(
            "brake-client",
            line_of("brake-client", "MsgSend(fd"),
            "send",
            "shared"
        )),
        "{map:#}"
    );
}

#[tokio::test]
async fn the_filters_of_the_map_apply_to_the_unresolved_sites() {
    let fed = Federation::new().await;
    let unresolved = async |filter: Value| {
        let status = HandlerStatus::for_test();
        let ctx = harness::snapshot_ctx(&fed.manager, &status);
        let mut args = filter;
        args["snapshot"] = json!(fed.base);
        let out = get_qnx_ipc_map_handle(&ctx, args).await.unwrap();
        let reasons: Vec<_> = out.structured["data"]["unresolved"]
            .as_array()
            .unwrap()
            .iter()
            .map(|u| u["reason"].as_str().unwrap().to_owned())
            .collect();
        reasons
    };
    assert_eq!(
        unresolved(json!({"repo": "telemetry-client"})).await,
        ["DynamicTopic"]
    );
    let mut other = unresolved(json!({"path_prefix": "/dev/other"})).await;
    other.sort();
    assert_eq!(
        other,
        ["DynamicTopic", "DynamicTopic", "RelativePath", "RemoteNode"],
        "a path that is known and is another one is left out"
    );
}

/// Every project calls its buildfile much the same.
#[tokio::test]
async fn an_image_lists_the_entries_of_its_own_repository() {
    let fixture = tempfile::tempdir().unwrap();
    copy_tree(&fixture_dir(), fixture.path());
    let image = |repo: &str, text: &str| {
        std::fs::write(fixture.path().join(repo).join("image.build"), text).unwrap();
    };
    image(
        "brake-client",
        "[+script] startup = {\n waitfor /dev/sensor\n}\nbrake-client\n",
    );
    image("telemetry-client", "telemetry-client\n");
    let fed = Federation::of(fixture.path(), &REPOS).await;
    let map = fed.map(&fed.base).await;
    let targets: Vec<_> = hub(&map, "/dev/sensor")["image"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["target"].as_str().unwrap())
        .collect();
    assert_eq!(targets, ["brake-client"], "{map:#}");
}

/// An unresolved call may go to the path that changed, so nothing says that
/// every client was found.
#[tokio::test]
async fn a_layout_change_with_unresolved_calls_is_not_complete() {
    let fed = Federation::new().await;
    let head = fed
        .head("msg-contracts", "flags", |dir| {
            edit_header(
                dir,
                "    uint32_t value;",
                "    uint32_t flags;\n    uint32_t value;",
            )
        })
        .await;
    let status = HandlerStatus::for_test();
    let ctx = harness::snapshot_ctx(&fed.manager, &status);
    let out = diff_contracts_handle(&ctx, json!({"base": fed.base, "head": head, "cap": 100}))
        .await
        .unwrap();
    assert_eq!(
        out.structured["data"]["coverage"]["complete"],
        json!(false),
        "{:#}",
        out.structured["data"]["coverage"]
    );
}

/// Only text that is not layout changed, so there is nothing to report.
#[tokio::test]
async fn a_comment_in_the_header_is_not_a_layout_change() {
    let fed = Federation::new().await;
    let head = fed
        .head("msg-contracts", "comment", |dir| {
            let header = dir.join("include/sensor_msg.h");
            let text = std::fs::read_to_string(&header).unwrap();
            std::fs::write(
                &header,
                text.replace("/* The layout", "/*\n * Note.\n * The layout"),
            )
            .unwrap();
        })
        .await;
    let changes = fed.diff(&head).await;
    assert!(changes.is_empty(), "{changes:#?}");
}

/// A second header that fits the server's `#include` leaves its definition
/// unknown. The known header still says what changed: here, nothing.
#[tokio::test]
async fn a_second_candidate_header_does_not_look_like_removed_fields() {
    let fed = Federation::new().await;
    let second = |dir: &Path| {
        std::fs::create_dir_all(dir.join("legacy")).unwrap();
        std::fs::copy(
            dir.join("include/sensor_msg.h"),
            dir.join("legacy/sensor_msg.h"),
        )
        .unwrap();
    };
    let head = fed.head("msg-contracts", "second", second).await;
    let changes = fed.diff(&head).await;
    assert!(changes.is_empty(), "{changes:#?}");

    let head = fed
        .head("msg-contracts", "second-and-flags", |dir| {
            second(dir);
            copy_tree(
                &fixture_dir().join("scenarios/insert-flags/msg-contracts"),
                dir,
            );
        })
        .await;
    let changes = fed.diff(&head).await;
    assert!(!changes.is_empty());
    for change in &changes {
        assert_eq!(
            change["qnx"]["fields_new"],
            json!(["hdr.type", "hdr.subtype", "flags", "value"]),
            "{change:#}"
        );
    }
}

/// With the header gone there is no layout left to agree on.
#[tokio::test]
async fn deleting_the_struct_removes_every_field() {
    let fed = Federation::new().await;
    let head = fed
        .head("msg-contracts", "gone", |dir| {
            std::fs::write(dir.join("include/sensor_msg.h"), "#include <stdint.h>\n").unwrap();
        })
        .await;
    let changes = fed.diff(&head).await;
    assert!(!changes.is_empty());
    for change in &changes {
        assert_eq!(change["kind"], json!("FieldRemoved"), "{change:#}");
        assert_eq!(change["qnx"]["fields_new"], json!([]), "{change:#}");
    }
}

/// The shapes of QNX's own Raspberry Pi projects: a directory server whose path
/// is an option's default, and a client in another repository with a vendored
/// header, a file-scope handle and a `void *` send helper.
#[tokio::test]
async fn a_vendored_header_behind_a_send_helper_is_tied_to_a_directory_server() {
    let fixture = fixture_dir().with_file_name("qnx-directory");
    let fed = Federation::of(&fixture, &["led-server", "led-samples"]).await;
    let map = fed.map(&fed.base).await;
    let led = hub(&map, "/dev/led");
    let source = std::fs::read_to_string(fixture.join("led-samples/common/led.c")).unwrap();
    let line = |needle: &str| {
        let at = source.lines().position(|l| l.contains(needle)).unwrap();
        at as u64 + 1
    };
    assert_eq!(led["servers"][0]["directory"], json!(true), "{led:#}");
    assert_eq!(led["servers"][0]["default_path"], json!(true), "{led:#}");
    assert_eq!(
        clients(led),
        BTreeSet::from([
            client("led-samples", line("open("), "connect", "-"),
            client("led-samples", line("MsgSend("), "send", "-"),
            client("led-samples", line("|| led_send("), "send", "local_copy"),
            client("led-samples", 3, "waitfor", "-"),
        ]),
        "{led:#}"
    );
    for site in led["clients"].as_array().unwrap() {
        let exact = site["site_kind"] == json!("waitfor");
        let (binding, opens) = if exact {
            ("exact", "/dev/led")
        } else {
            ("prefix", "/dev/led/msg")
        };
        assert_eq!(site["binding"], json!(binding), "{site:#}");
        assert_eq!(site["opens"], json!(opens), "{site:#}");
    }
    assert_eq!(map["unresolved"], json!([]), "{map:#}");

    let head = fed
        .head("led-server", "insert", |dir| {
            let header = dir.join("public/sys/led.h");
            let text = std::fs::read_to_string(&header).unwrap();
            let edited = text.replace("unsigned pin;", "unsigned flags;\n    unsigned pin;");
            std::fs::write(&header, edited).unwrap();
        })
        .await;
    let changes = fed.diff(&head).await;
    assert_eq!(changes.len(), 1, "{changes:#?}");
    assert_eq!(changes[0]["qnx"]["change"], json!("DefinitionMismatch"));
    assert_eq!(changes[0]["class"], json!("Verified"));
    assert_eq!(
        changes[0]["qnx"]["sites"][0]["line"],
        json!(line("|| led_send("))
    );
}

/// The general tools must not hide what the QNX map reports as unknown.
#[tokio::test]
async fn unresolved_sites_reach_the_general_tools_and_the_coverage() {
    let fed = Federation::new().await;
    let status = HandlerStatus::for_test();
    let ctx = harness::snapshot_ctx(&fed.manager, &status);
    let args = json!({"snapshot": fed.base});
    let listed = list_unresolved_handle(&ctx, args.clone()).await.unwrap();
    let sites: BTreeSet<_> = listed.structured["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            (
                item["consumer"]["repo"].as_str().unwrap().to_string(),
                item["reason"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    let site = |repo: &str, reason: &str| (repo.to_string(), reason.to_string());
    assert_eq!(
        sites,
        BTreeSet::from([
            site("negative-cases", "dynamic_topic"),
            site("negative-cases", "no_match"),
            site("negative-cases", "relative_path"),
            site("negative-cases", "remote_node"),
            site("telemetry-client", "dynamic_topic"),
        ]),
        "{:#}",
        listed.structured
    );
    let coverage = get_coverage_handle(&ctx, args).await.unwrap();
    assert_eq!(
        coverage.structured["data"]["unnormalized"]
            .as_array()
            .map(Vec::len),
        Some(4),
        "{:#}",
        coverage.structured
    );
}

/// Commit and snapshot ids differ per run; nothing else may.
fn without_ids(value: &mut Value) {
    match value {
        Value::Object(map) => map.values_mut().for_each(without_ids),
        Value::Array(items) => items.iter_mut().for_each(without_ids),
        Value::String(text) => {
            let is_id = |word: &str| {
                word.starts_with("snap_")
                    || (word.len() == 40 && word.bytes().all(|b| b.is_ascii_hexdigit()))
            };
            let words: Vec<String> = text
                .split_inclusive(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .map(|part| {
                    let word =
                        part.trim_end_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '_'));
                    if is_id(word) {
                        format!("<id>{}", &part[word.len()..])
                    } else {
                        part.to_owned()
                    }
                })
                .collect();
            *text = words.concat();
        }
        _ => {}
    }
}

/// The checked-in output that the docs, Parallax and the QEMU comparison use.
/// After an intended change: `UPDATE_QNX_GOLDEN=1 cargo test --test qnx_ipc_e2e`.
#[tokio::test]
async fn the_output_matches_the_checked_in_golden() {
    let fed = Federation::new().await;
    let head = fed
        .head("msg-contracts", "insert-flags", |dir| {
            copy_tree(
                &fixture_dir().join("scenarios/insert-flags/msg-contracts"),
                dir,
            )
        })
        .await;
    let mut actual = json!({
        "get_qnx_ipc_map": fed.map(&fed.base).await,
        "diff_contracts": fed.diff(&head).await,
    });
    without_ids(&mut actual);
    let path = fixture_dir().join("golden.json");
    if std::env::var_os("UPDATE_QNX_GOLDEN").is_some() {
        let text = serde_json::to_string_pretty(&actual).unwrap();
        std::fs::write(&path, format!("{text}\n")).unwrap();
    }
    let golden: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(actual, golden);
}
