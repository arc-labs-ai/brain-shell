//! `forget` verb.

use brain_db_sdk::error::BrainError;
use brain_db_sdk::wire::types::ForgetRequest;
use brain_db_sdk::{BrainClient, CallOptions};

use crate::parser::{parse_txn_id, ForgetArgs};
use crate::session::Session;

use super::Rendered;

/// Send a `FORGET`. Uses `--txn` when given, else the session's active
/// txn. The response renders directly (`ForgetResponse` implements
/// `Render`).
pub async fn run(
    client: &BrainClient,
    session: &mut Session,
    args: ForgetArgs,
) -> Result<Rendered, BrainError> {
    let explicit_txn = match args.txn.as_deref() {
        Some(s) => Some(parse_txn_id(s).map_err(client_side)?),
        None => None,
    };
    let txn = session.effective_txn(explicit_txn);

    let request = ForgetRequest {
        act_as: session.effective_act_as(),
        memory_id: args.id.0.raw(),
        mode: args.mode.into_wire(),
        txn_id: txn,
    };
    let resp = client
        .forget(&request, &CallOptions::for_retry())
        .await?
        .value;
    Ok(Box::new(resp))
}

/// Wrap a shell-side validation failure as a `BrainError` the dispatch
/// loop renders as a client-side error card.
fn client_side(message: String) -> BrainError {
    BrainError::Protocol(message)
}
