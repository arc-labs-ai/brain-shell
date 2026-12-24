//! `entity list [--type N] [--prefix P] [--limit N]` — paginated table.
//!
//! The wire op filters by a numeric `entity_type_id`, not a type qname:
//! the shell has no schema-side qname→id map, so `--type` here is the
//! numeric type id. A non-numeric value is rejected with a clear note
//! rather than silently ignored.

use brain_db_sdk::error::BrainError;
use brain_db_sdk::wire::types::{ActAs, EntityListRequest};
use brain_db_sdk::{BrainClient, CallOptions};

use crate::commands::typed_graph::id_to_string;
use crate::commands::Rendered;
use crate::parser::EntityListArgs;
use crate::render::AdHocTable;
use crate::session::Session;

pub async fn run(
    client: &BrainClient,
    session: &mut Session,
    args: EntityListArgs,
) -> Result<Rendered, BrainError> {
    let request = build_request(&args, session.effective_act_as())?;
    let items = client
        .list_entities(&request, &CallOptions::default())
        .await?
        .value;

    let rows: Vec<Vec<String>> = items
        .iter()
        .map(|item| {
            let e = &item.entity;
            vec![
                id_to_string(&e.entity_id),
                e.canonical_name.as_deref().unwrap_or("(unnamed)").into(),
                e.entity_type_id.to_string(),
                e.mention_count.to_string(),
            ]
        })
        .collect();

    Ok(Box::new(AdHocTable {
        headers: vec![
            "id".into(),
            "name".into(),
            "type_id".into(),
            "mentions".into(),
        ],
        rows,
    }))
}

/// Build the wire request from parsed args. `--type` must be a numeric
/// entity type id; `0` (the wire's "no filter" sentinel) is used when the
/// flag is absent.
fn build_request(
    args: &EntityListArgs,
    act_as: Option<ActAs>,
) -> Result<EntityListRequest, BrainError> {
    let entity_type_id = match &args.type_qname {
        None => 0,
        Some(s) => s.trim().parse::<u32>().map_err(|_| {
            BrainError::Protocol(format!(
                "entity list --type expects a numeric entity type id (no qname→id map in this build); got `{s}`"
            ))
        })?,
    };
    Ok(EntityListRequest {
        act_as,
        entity_type_id,
        name_prefix: args.prefix.clone().unwrap_or_default(),
        kind: String::new(),
        mention_count_min: 0,
        include_tombstoned: false,
        include_merged: false,
        limit: args.limit,
        cursor: Vec::new(),
    })
}

#[cfg(test)]
mod tests;
