//! Static image and startup facts from QNX mkifs buildfiles.

use crate::error::LainError;
use crate::federation::contracts::deployment::{parse_qnx_buildfile, parse_qnx_start_script};
use crate::federation::contracts::model::{
    ContractFact, QnxImageEntryFact, QnxWaitForFact, TopicConsumerFact, TopicConsumerKind,
};
use crate::graph::{GraphDatabase, SensorOwner};
use crate::schema::{GraphNode, NodeType, RepoNamespace};
use std::path::{Path, PathBuf};

/// Read mkifs `.build` files, and the `post_start` script parts that
/// `mkqnximage` puts into an image, and emit per-line image facts.
pub fn scan_workspace_qnx_buildfiles(
    graph: &GraphDatabase,
    root: &Path,
    namespace: &RepoNamespace,
) -> Result<usize, LainError> {
    if graph.is_read_only() {
        return Ok(0);
    }
    let mut nodes = Vec::new();
    for (path, content, ()) in crate::server::sensors::util::scan_files(root, |path| {
        let is_build = path.extension().is_some_and(|ext| ext == "build");
        (is_build || is_start_script(path)).then_some(())
    }) {
        let buildfile = repo_path(root, &path);
        // Meson and NAnt (XML) use the same extension.
        if buildfile.ends_with("meson.build") || content.trim_start().starts_with('<') {
            continue;
        }
        let parsed = if is_start_script(&path) {
            parse_qnx_start_script(&content)
        } else {
            parse_qnx_buildfile(&content)
        };
        for entry in parsed.entries {
            let name = format!("qnx-image:{}", entry.target);
            let mut node = GraphNode::new(NodeType::Function, name.clone(), buildfile.clone());
            node.id = GraphNode::generate_id(
                &NodeType::Function,
                &buildfile,
                &name,
                Some(entry.line),
                namespace,
            );
            node.line_start = Some(entry.line);
            node.line_end = Some(entry.line);
            node.contract = vec![ContractFact::QnxImageEntry(QnxImageEntryFact {
                target: entry.target,
                buildfile: buildfile.clone(),
                line: entry.line,
            })];
            nodes.push(node);
        }
        for wait in parsed.waits {
            let name = format!("qnx-waitfor:{}:{}", wait.path, wait.line);
            let mut node = GraphNode::new(NodeType::Function, name.clone(), buildfile.clone());
            node.id = GraphNode::generate_id(
                &NodeType::Function,
                &buildfile,
                &name,
                Some(wait.line),
                namespace,
            );
            node.line_start = Some(wait.line);
            node.line_end = Some(wait.line);
            let qnx_path = normalize_path(&wait.path);
            node.contract = vec![
                ContractFact::QnxWaitFor(QnxWaitForFact {
                    path: qnx_path.clone(),
                    binary: wait.binary,
                    buildfile: buildfile.clone(),
                    line: wait.line,
                }),
                ContractFact::TopicConsumer(TopicConsumerFact {
                    broker: "qnx".to_owned(),
                    name: qnx_path,
                    kind: TopicConsumerKind::QnxWaitFor,
                }),
            ];
            nodes.push(node);
        }
    }
    let count = nodes.len();
    graph.replace_sensor_output(SensorOwner::QnxBuildfileSensor, &nodes, &[])?;
    Ok(count)
}

/// `post_start.custom`, `post_start.~10.hardware`: a `mkqnximage` snippet.
fn is_start_script(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("post_start."))
}

fn normalize_path(path: &str) -> String {
    if !path.starts_with('/') {
        return path.to_owned();
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        if !part.is_empty() && part != "." {
            parts.push(part);
        }
    }
    format!("/{}", parts.join("/"))
}

fn repo_path(root: &Path, path: &PathBuf) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

crate::server::sensors::register_sensor!(
    QnxBuildfileSensor,
    "qnx_buildfile",
    QnxBuildfiles,
    0,
    scan_workspace_qnx_buildfiles
);

pub struct QnxBuildfileSensor;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_removed_from_the_buildfile_leaves_the_graph() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("image.build");
        let graph = GraphDatabase::new(&dir.path().join("graph")).unwrap();
        let scan = || {
            scan_workspace_qnx_buildfiles(&graph, dir.path(), &RepoNamespace::for_test()).unwrap()
        };
        std::fs::write(&file, "/bin/a = a\n/bin/b = b\n").unwrap();
        assert_eq!(scan(), 2);
        std::fs::write(&file, "/bin/a = a\n").unwrap();
        assert_eq!(scan(), 1);
        assert_eq!(graph.get_all_nodes().len(), 1);
    }

    /// Meson and NAnt name their files `.build` too.
    #[test]
    fn another_build_systems_file_is_not_an_image() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("meson.build"), "project('a', 'c')\nx = 1\n").unwrap();
        std::fs::write(dir.path().join("default.build"), "<project>\n</project>\n").unwrap();
        let graph = GraphDatabase::new(&dir.path().join("graph")).unwrap();
        let emitted =
            scan_workspace_qnx_buildfiles(&graph, dir.path(), &RepoNamespace::for_test()).unwrap();
        assert_eq!(emitted, 0);
    }

    #[test]
    fn buildfile_scan_emits_image_and_waitfor_facts() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("image.build"),
            "[type=link] /bin/server = ${ROOT}/bin/server\n[+script] startup = {\n waitfor /dev//sensor 10\n /bin/client\n}\n",
        )
        .unwrap();
        let graph = GraphDatabase::new(&dir.path().join("graph")).unwrap();
        let emitted =
            scan_workspace_qnx_buildfiles(&graph, dir.path(), &RepoNamespace::for_test()).unwrap();
        assert_eq!(emitted, 2);
        let nodes = graph.get_all_nodes();
        assert!(nodes.iter().any(|node| node.contract.iter().any(|fact| {
            matches!(fact, ContractFact::QnxImageEntry(entry) if entry.target == "/bin/server")
        })));
        assert!(nodes.iter().any(|node| node.contract.iter().any(|fact| {
            matches!(fact, ContractFact::QnxWaitFor(wait)
                if wait.path == "/dev/sensor" && wait.binary.as_deref() == Some("/bin/client"))
        })));
    }
}
