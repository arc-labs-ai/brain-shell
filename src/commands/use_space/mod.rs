//! `use <space>` — set the session's delegated space.

use brain_db_sdk::error::BrainError;
use brain_db_sdk::wire::types::ActAs;
use brain_db_sdk::BrainClient;

use crate::parser::UseArgs;
use crate::render::AdHocTable;
use crate::session::Session;

use super::Rendered;

pub async fn run(
    client: &BrainClient,
    session: &mut Session,
    args: UseArgs,
) -> Result<Rendered, BrainError> {
    if args.clear {
        session.act_as = None;
        return Ok(status("(key's own space)"));
    }
    let Some(space) = args.space else {
        return Ok(status(
            session
                .act_as
                .as_ref()
                .map(|a| a.space.as_str())
                .unwrap_or("(none — requests use the key's own space)"),
        ));
    };
    if !client.connection().permissions.can_act_as {
        return Err(BrainError::Protocol("cannot use a delegated space: the connection principal lacks the ACT_AS permission (can_act_as). Use a key granted ACT_AS.".into()));
    }
    let Some(namespace) = session.url_namespace.clone() else {
        return Err(BrainError::Protocol("cannot use a delegated space: no namespace is known. Connect with a namespace-bearing URL such as brain://KEY@host:18080/<namespace>.".into()));
    };
    session.act_as = Some(ActAs {
        namespace,
        space: space.clone(),
        subject: String::new(),
        grant: 0,
    });
    Ok(status(&space))
}

fn status(value: &str) -> Rendered {
    Box::new(AdHocTable {
        headers: vec!["space".into()],
        rows: vec![vec![value.into()]],
    })
}
