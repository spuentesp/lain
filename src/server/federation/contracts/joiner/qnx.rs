//! Federation join for QNX message layouts: which struct definition a send
//! uses, and how it relates to the one the server was built from.
//!
//! The server side is settled by its own source. A definition in the server's
//! repository wins. Otherwise the server's `#include` lines name the header,
//! and that header must exist once in the federation. A type name on its own
//! is not evidence: two repositories can use one name for different structs.

use std::collections::{BTreeMap, BTreeSet};

use crate::federation::contracts::config::ContractFederationConfig;
use crate::federation::contracts::index::{
    ConsumerResolution, ConsumerTarget, EndpointId, QnxPayloadAssociation,
    QnxPayloadAssociationKind,
};
use crate::federation::contracts::model::{ContractFact, ContractKey, ServiceName};
use crate::federation::repo_id::GlobalId;
use crate::schema::{EdgeProvenance, GraphNode, NodeType, RouteMatch};
use crate::server::sensors::qnx_c::names_header;

use super::endpoints::{contract_key_for_provider, EndpointProviderRecord};
use super::BindsEdge;

const PREFIX_CONFIDENCE: f32 = 0.7;

pub(crate) struct QnxStructs<'a> {
    /// Definitions by type name.
    by_name: BTreeMap<&'a str, Vec<(&'a ServiceName, &'a GraphNode)>>,
    /// Headers the files that register each endpoint include.
    server_includes: BTreeMap<EndpointId, BTreeSet<&'a str>>,
    /// Endpoints that also answer for the paths below theirs.
    directories: BTreeSet<EndpointId>,
    /// Services that send each type: a copy there belongs to a client.
    senders: BTreeMap<&'a str, BTreeSet<&'a ServiceName>>,
}

impl<'a> QnxStructs<'a> {
    pub(crate) fn collect(
        nodes: &'a [GraphNode],
        assignments: &'a BTreeMap<String, ServiceName>,
        config: &ContractFederationConfig,
    ) -> Self {
        let mut out = Self {
            by_name: BTreeMap::new(),
            server_includes: BTreeMap::new(),
            directories: BTreeSet::new(),
            senders: BTreeMap::new(),
        };
        for node in nodes {
            let Some(service) = assignments.get(&node.id) else {
                continue;
            };
            for fact in &node.contract {
                match fact {
                    ContractFact::QnxStruct(layout) if node.node_type == NodeType::Schema => {
                        let aliases = layout.aliases.iter().map(String::as_str);
                        for name in std::iter::once(node.name.as_str()).chain(aliases) {
                            out.by_name.entry(name).or_default().push((service, node));
                        }
                    }
                    ContractFact::QnxServer(server) => {
                        if let Some((endpoint, _)) =
                            contract_key_for_provider(node, service, config)
                        {
                            if server.sites.iter().any(|site| site.directory) {
                                out.directories.insert(endpoint.clone());
                            }
                            out.server_includes
                                .entry(endpoint)
                                .or_default()
                                .extend(server.includes.iter().map(String::as_str));
                        }
                    }
                    ContractFact::QnxPayload(payload) => {
                        out.senders
                            .entry(payload.type_name.as_str())
                            .or_default()
                            .insert(service);
                    }
                    _ => {}
                }
            }
        }
        out
    }

    /// Whether the server of `endpoint` answers on `path`.
    pub(crate) fn serves(&self, endpoint: &EndpointId, path: &str) -> bool {
        let ContractKey::Topic { broker, name } = &endpoint.1 else {
            return false;
        };
        broker == "qnx"
            && (name == path || (self.directories.contains(endpoint) && path_covers(name, path)))
    }

    /// Bind a path nothing registers to the longest directory above it, as the
    /// process manager resolves it. Which servers run together is not in the
    /// source, so this is a heuristic, and two candidates bind nothing.
    pub(crate) fn bind_below_directory(
        &self,
        call_id: &GlobalId,
        own_service: &ServiceName,
        path: &str,
        endpoints: &BTreeMap<EndpointId, Vec<EndpointProviderRecord>>,
        binds: &mut Vec<BindsEdge>,
    ) -> Option<ConsumerResolution> {
        let length = |endpoint: &EndpointId| match &endpoint.1 {
            ContractKey::Topic { name, .. } => name.len(),
            _ => 0,
        };
        let above: Vec<_> = self
            .directories
            .iter()
            .filter(|endpoint| self.serves(endpoint, path))
            .collect();
        let longest = above.iter().map(|endpoint| length(endpoint)).max()?;
        let nearest: Vec<_> = above
            .into_iter()
            .filter(|endpoint| length(endpoint) == longest)
            .collect();
        let own = nearest.iter().find(|endpoint| endpoint.0 == *own_service);
        let (endpoint, target) = match (own, nearest.as_slice()) {
            (Some(own), _) => (*own, ConsumerTarget::Internal),
            (None, [endpoint]) => {
                let provenance = EdgeProvenance::Heuristic {
                    detector: "qnx_path_prefix".to_owned(),
                    confidence: PREFIX_CONFIDENCE,
                };
                binds.push(BindsEdge {
                    consumer: call_id.clone(),
                    provider: endpoints.get(*endpoint)?.first()?.id.clone(),
                    consumer_service: own_service.clone(),
                    provider_service: endpoint.0.clone(),
                    target_endpoint: (*endpoint).clone(),
                    provenance: provenance.clone(),
                    confidence: PREFIX_CONFIDENCE,
                    route_match: RouteMatch::Exact,
                    stripped_prefix: None,
                });
                let target = ConsumerTarget::Binds {
                    provenance,
                    confidence: PREFIX_CONFIDENCE,
                    route_match: RouteMatch::Exact,
                    stripped_prefix: None,
                };
                (*endpoint, target)
            }
            _ => return None,
        };
        Some(ConsumerResolution {
            call_id: call_id.clone(),
            service: own_service.clone(),
            target: Some(target),
            bound_endpoints: vec![endpoint.clone()],
            reads_complete: true,
        })
    }

    /// The definition the server of `endpoint` uses for `type_name`.
    pub(crate) fn server_definition(
        &self,
        endpoint: &EndpointId,
        type_name: &str,
    ) -> Option<&'a GraphNode> {
        let all = self.by_name.get(type_name)?;
        let includes = self.server_includes.get(endpoint)?;
        let included = |node: &GraphNode| includes.iter().any(|i| names_header(i, &node.path));
        let own: Vec<_> = all.iter().filter(|(s, _)| **s == endpoint.0).collect();
        if !own.is_empty() {
            return single(own.iter().map(|(_, n)| *n).filter(|n| included(n)))
                .or_else(|| single(own.iter().map(|(_, n)| *n)));
        }
        let elsewhere: Vec<_> = all.iter().filter(|(_, n)| included(n)).collect();
        single(elsewhere.iter().map(|(_, n)| *n)).or_else(|| {
            let senders = self.senders.get(type_name);
            single(
                elsewhere
                    .iter()
                    .filter(|(s, _)| senders.is_none_or(|senders| !senders.contains(s)))
                    .map(|(_, n)| *n),
            )
        })
    }

    /// The definition in the client's own service, when it has one.
    fn client_definition(
        &self,
        service: &ServiceName,
        type_name: &str,
        header: Option<&str>,
    ) -> Option<&'a GraphNode> {
        let own = || {
            self.by_name
                .get(type_name)
                .into_iter()
                .flatten()
                .filter(|(s, _)| *s == service)
                .map(|(_, n)| *n)
        };
        match header {
            Some(header) => single(own().filter(|n| n.path == header)),
            None => single(own()),
        }
    }

    /// How every send's payload type relates to the server's definition.
    pub(crate) fn associate(
        &self,
        nodes: &[GraphNode],
        assignments: &BTreeMap<String, ServiceName>,
        consumers: &BTreeMap<GlobalId, Vec<ConsumerResolution>>,
    ) -> BTreeMap<GlobalId, Vec<QnxPayloadAssociation>> {
        let mut out: BTreeMap<GlobalId, Vec<QnxPayloadAssociation>> = BTreeMap::new();
        for node in nodes {
            let (Ok(id), Some(service)) = (GlobalId::parse(&node.id), assignments.get(&node.id))
            else {
                continue;
            };
            for fact in &node.contract {
                let ContractFact::QnxPayload(payload) = fact else {
                    continue;
                };
                let endpoints: BTreeSet<&EndpointId> = consumers
                    .get(&id)
                    .into_iter()
                    .flatten()
                    .flat_map(|resolution| &resolution.bound_endpoints)
                    .filter(|endpoint| self.serves(endpoint, &payload.topic))
                    .collect();
                for endpoint in endpoints {
                    let server = self.server_definition(endpoint, &payload.type_name);
                    let local = self.client_definition(
                        service,
                        &payload.type_name,
                        payload.header.as_deref(),
                    );
                    let association = match (server, local) {
                        (Some(server), Some(local)) if server.id == local.id => {
                            QnxPayloadAssociationKind::Shared
                        }
                        (Some(_), Some(_)) => QnxPayloadAssociationKind::LocalCopy,
                        (Some(server), None)
                            if payload
                                .includes
                                .iter()
                                .any(|include| names_header(include, &server.path)) =>
                        {
                            QnxPayloadAssociationKind::Shared
                        }
                        _ => QnxPayloadAssociationKind::Unresolved,
                    };
                    let resolved = association != QnxPayloadAssociationKind::Unresolved;
                    let parse = |node: &GraphNode| GlobalId::parse(&node.id).ok();
                    out.entry(id.clone())
                        .or_default()
                        .push(QnxPayloadAssociation {
                            endpoint: endpoint.clone(),
                            type_name: payload.type_name.clone(),
                            schema: server.filter(|_| resolved).and_then(parse),
                            local_schema: local.and_then(parse),
                            association,
                        });
                }
            }
        }
        out
    }
}

/// Whether `path` is `registered` or lies below it.
pub(crate) fn path_covers(registered: &str, path: &str) -> bool {
    path.strip_prefix(registered)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn single<'n>(mut nodes: impl Iterator<Item = &'n GraphNode>) -> Option<&'n GraphNode> {
    let first = nodes.next()?;
    nodes.next().is_none().then_some(first)
}
