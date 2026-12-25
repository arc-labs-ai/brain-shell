use brain_db_sdk::wire::types::{
    permissions, ActAs, TxnAbortRequest, TxnAbortResponse, TxnCommitRequest, TxnCommitResponse,
};
use brain_shell::parser::{OutputFormatArg, TxnCommand};
use brain_shell::session::Session;

use super::*;

#[tokio::test]
async fn terminal_commands_send_only_the_transaction_id_even_with_session_delegation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let active_id = [0x62; 16];
    let explicit_id = [0x83; 16];

    let peer = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        handshake(&mut sock).await;
        let mut buffer = Vec::new();

        let commit = read_frame(&mut sock, &mut buffer).await.unwrap();
        assert_eq!(commit.opcode, Opcode::TxnCommit.as_u16());
        let (_, used) = from_cbor_prefix::<RequestEnvelope>(&commit.payload).unwrap();
        assert_eq!(
            &commit.payload[used..],
            to_cbor_bytes(&TxnCommitRequest {
                txn_id: explicit_id,
                act_as: None
            }),
        );
        write_answer(
            &mut sock,
            Opcode::TxnCommitResp,
            &commit,
            &TxnCommitResponse {
                txn_id: explicit_id,
                committed_at_unix_nanos: 17,
                operations_applied: 2,
            },
        )
        .await;

        let abort = read_frame(&mut sock, &mut buffer).await.unwrap();
        assert_eq!(abort.opcode, Opcode::TxnAbort.as_u16());
        let (_, used) = from_cbor_prefix::<RequestEnvelope>(&abort.payload).unwrap();
        assert_eq!(
            &abort.payload[used..],
            to_cbor_bytes(&TxnAbortRequest {
                txn_id: active_id,
                act_as: None
            }),
        );
        write_answer(
            &mut sock,
            Opcode::TxnAbortResp,
            &abort,
            &TxnAbortResponse {
                txn_id: active_id,
                operations_discarded: 1,
            },
        )
        .await;
        let _ = read_frame(&mut sock, &mut buffer).await;
    });

    let client = BrainClient::connect(addr, Auth::Token(b"fixture-token".to_vec()))
        .await
        .unwrap();
    let mut session = Session::new(addr, OutputFormatArg::Json);
    session.active_txn = Some(active_id);
    session.act_as = Some(ActAs {
        namespace: "fixture".into(),
        space: "selected".into(),
        subject: "operator".into(),
        grant: permissions::ENCODE,
    });
    brain_shell::commands::txn::run(
        &client,
        &mut session,
        TxnCommand::Commit {
            id: Some("83".repeat(16)),
        },
    )
    .await
    .unwrap_or_else(|error| panic!("commit: {error}"));
    assert_eq!(session.active_txn, Some(active_id));

    brain_shell::commands::txn::run(&client, &mut session, TxnCommand::Abort { id: None })
        .await
        .unwrap_or_else(|error| panic!("abort: {error}"));
    assert_eq!(session.active_txn, None);

    drop(client);
    peer.await.unwrap();
}
