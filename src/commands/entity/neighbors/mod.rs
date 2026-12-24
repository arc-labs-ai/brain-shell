//! `entity neighbors <id> [--depth N]` — termtree neighborhood.
//!
//! Builds a one-hop tree rooted at the entity from its outgoing and
//! incoming relations. Deeper traversal would need a per-hop fan-out the
//! wire ops don't batch, so `--depth` is accepted but only the first hop is
//! materialized; the root label notes the requested depth. Far-side labels
//! are entity ids — the relation views carry no canonical name.

use brain_db_sdk::error::BrainError;
use brain_db_sdk::wire::types::{
    RelationListFromRequest, RelationListToRequest, ValidityFilterWire,
};
use brain_db_sdk::{BrainClient, CallOptions};

use crate::commands::typed_graph::{id_to_string, parse_wire_id};
use crate::commands::Rendered;
use crate::parser::EntityNeighborsArgs;
use crate::render::{GraphNode, GraphTree};
use crate::session::Session;

pub async fn run(
    client: &BrainClient,
    session: &mut Session,
    args: EntityNeighborsArgs,
) -> Result<Rendered, BrainError> {
    let root_id = parse_wire_id(&args.id, "entity id")?;

    let out = client
        .list_relations_from(
            &RelationListFromRequest {
                act_as: session.effective_act_as(),
                from_entity: root_id,
                relation_type_filter: String::new(),
                label_filter: String::new(),
                validity: ValidityFilterWire::Any,
                include_superseded: false,
                include_tombstoned: false,
                limit: 100,
                cursor: Vec::new(),
            },
            &CallOptions::default(),
        )
        .await?
        .value;
    let into = client
        .list_relations_to(
            &RelationListToRequest {
                act_as: session.effective_act_as(),
                to_entity: root_id,
                relation_type_filter: String::new(),
                label_filter: String::new(),
                validity: ValidityFilterWire::Any,
                include_superseded: false,
                include_tombstoned: false,
                limit: 100,
                cursor: Vec::new(),
            },
            &CallOptions::default(),
        )
        .await?
        .value;

    let mut children: Vec<GraphNode> = Vec::with_capacity(out.len() + into.len());
    for r in &out {
        children.push(GraphNode {
            label: format!(
                "--[{}]--> {}",
                r.identity.relation_type,
                id_to_string(&r.to_entity)
            ),
            children: Vec::new(),
        });
    }
    for r in &into {
        children.push(GraphNode {
            label: format!(
                "{} --[{}]-->",
                id_to_string(&r.from_entity),
                r.identity.relation_type
            ),
            children: Vec::new(),
        });
    }
    if children.is_empty() {
        children.push(GraphNode {
            label: "(no relations)".into(),
            children: Vec::new(),
        });
    }

    let root = GraphNode {
        label: format!("{}  (depth {})", id_to_string(&root_id), args.depth),
        children,
    };
    Ok(Box::new(GraphTree(root)))
}
