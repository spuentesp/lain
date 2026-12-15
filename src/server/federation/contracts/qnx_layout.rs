//! Message layout changes between two federation snapshots.
//!
//! QNX copies a message as raw bytes, so any difference in the ordered list
//! of fields and C types moves what the other side reads. There is one change
//! per struct and namespace path, split by what the clients need: a rebuild,
//! or a fix to a definition of their own that no longer matches.

use std::collections::{BTreeMap, BTreeSet};

use crate::federation::contracts::diff::Class;
use crate::federation::contracts::index::{
    ContractIndex, EndpointId, QnxPayloadAssociation, QnxPayloadAssociationKind,
};
use crate::federation::contracts::model::{ContractFact, QnxStructFact, QnxStructField};
use crate::federation::graph_backend::GraphBackend;
use crate::federation::repo_id::GlobalId;

/// One snapshot's contract index and graph.
#[derive(Clone, Copy)]
pub struct View<'a> {
    pub index: &'a ContractIndex,
    pub backend: &'a dyn GraphBackend,
}

#[derive(Debug, Clone)]
pub struct QnxLayoutChange {
    pub endpoint: EndpointId,
    pub struct_name: String,
    /// The server's definition: in the head, or in the base if it is gone.
    pub schema: GlobalId,
    pub old: Vec<QnxStructField>,
    pub new: Vec<QnxStructField>,
    pub conditional: bool,
    /// The sites keep a definition of their own that differs from `new`.
    pub definition_mismatch: bool,
    pub sites: Vec<(GlobalId, QnxPayloadAssociationKind)>,
}

impl QnxLayoutChange {
    /// A shared header is only a risk until the client is rebuilt. A client
    /// with its own different definition stays wrong after a rebuild, unless
    /// build flags decide what either layout really is.
    pub fn class(&self) -> Class {
        if self.definition_mismatch && !self.conditional {
            Class::Verified
        } else {
            Class::NeedsInvestigation
        }
    }

    /// The first field, in layout order, that is not what it was. Where a field
    /// went away it is that one, not the next field that took its place.
    pub fn first_difference(&self) -> Option<&QnxStructField> {
        let at = self
            .old
            .iter()
            .zip(&self.new)
            .take_while(|(old, new)| old == new)
            .count();
        let has = |fields: &[QnxStructField], field: &QnxStructField| {
            fields.iter().any(|other| other.path == field.path)
        };
        match (self.old.get(at), self.new.get(at)) {
            (Some(old), Some(new)) if has(&self.old, new) && !has(&self.new, old) => Some(old),
            (old, new) => new.or(old),
        }
    }

    /// Fields only went away: nothing was added, moved or retyped.
    pub fn only_removes(&self) -> bool {
        let mut old = self.old.iter();
        self.new.len() < self.old.len() && self.new.iter().all(|field| old.any(|o| o == field))
    }
}

/// `(endpoint, type name)` to the sends that carry the type there.
type Sends<'a> =
    BTreeMap<(&'a EndpointId, &'a str), Vec<(&'a GlobalId, &'a QnxPayloadAssociation)>>;

fn sends(index: &ContractIndex) -> Sends<'_> {
    let mut out: Sends<'_> = BTreeMap::new();
    for (site, associations) in &index.qnx_payloads {
        for association in associations {
            out.entry((&association.endpoint, association.type_name.as_str()))
                .or_default()
                .push((site, association));
        }
    }
    out
}

pub fn struct_layout(backend: &dyn GraphBackend, schema: &GlobalId) -> Option<QnxStructFact> {
    let node = backend.get_node(schema.as_str()).ok().flatten()?;
    node.contract.iter().find_map(|fact| match fact {
        ContractFact::QnxStruct(layout) => Some(layout.clone()),
        _ => None,
    })
}

/// The layout of the struct `schema` named in another snapshot. The header and
/// the type name identify it: an edit above it moves its line. With several
/// definitions, as under `#ifdef`, it is one that differs from `old`, if any.
fn same_struct(
    backend: &dyn GraphBackend,
    schema: &GlobalId,
    old: &QnxStructFact,
) -> Option<(QnxStructFact, GlobalId)> {
    let mut found: Vec<_> = backend
        .find_nodes_by_name(&schema.name()?)
        .ok()?
        .into_iter()
        .filter_map(|node| GlobalId::parse(&node.id).ok())
        .filter(|id| id.repo_id() == schema.repo_id() && id.path() == schema.path())
        .filter_map(|id| Some((struct_layout(backend, &id)?, id)))
        .collect();
    let several = found.len() > 1;
    let at = found
        .iter()
        .position(|(layout, _)| layout.fields != old.fields);
    let (mut layout, id) = (!found.is_empty()).then(|| found.swap_remove(at.unwrap_or(0)))?;
    layout.conditional |= several;
    Some((layout, id))
}

pub fn layout_changes(base: View<'_>, head: View<'_>) -> Vec<QnxLayoutChange> {
    let (base_sends, head_sends) = (sends(base.index), sends(head.index));
    let definition = |view: View<'_>, sends: &[(&GlobalId, &QnxPayloadAssociation)]| {
        sends.iter().find_map(|(_, association)| {
            let schema = association.schema.clone()?;
            Some((struct_layout(view.backend, &schema)?, schema))
        })
    };
    let mut out = Vec::new();
    for (key, before) in &base_sends {
        let Some((old, old_schema)) = definition(base, before) else {
            continue;
        };
        // No send of this type is left: the clients moved on.
        let Some(after) = head_sends.get(key) else {
            continue;
        };
        // The head may no longer say which definition the server uses, because
        // a second header fits. That does not delete the one it used.
        let known =
            definition(head, after).or_else(|| same_struct(head.backend, &old_schema, &old));
        let (new, schema) = known.unwrap_or_else(|| {
            let gone = QnxStructFact {
                aliases: Vec::new(),
                conditional: false,
                fields: Vec::new(),
            };
            (gone, old_schema)
        });
        if old.fields == new.fields {
            continue;
        }
        let mut groups: BTreeMap<bool, (bool, BTreeSet<_>)> = BTreeMap::new();
        for (site, association) in after {
            let local = (association.association == QnxPayloadAssociationKind::LocalCopy)
                .then(|| association.local_schema.as_ref())
                .flatten()
                .and_then(|local| struct_layout(head.backend, local));
            let mismatch = local.as_ref().is_some_and(|l| l.fields != new.fields);
            let group = groups.entry(mismatch).or_default();
            group.0 |= local.is_some_and(|l| l.conditional);
            group.1.insert(((*site).clone(), association.association));
        }
        for (definition_mismatch, (local_conditional, sites)) in groups {
            out.push(QnxLayoutChange {
                endpoint: key.0.clone(),
                struct_name: key.1.to_owned(),
                schema: schema.clone(),
                old: old.fields.clone(),
                new: new.fields.clone(),
                conditional: old.conditional || new.conditional || local_conditional,
                definition_mismatch,
                sites: sites.into_iter().collect(),
            });
        }
    }
    out
}
