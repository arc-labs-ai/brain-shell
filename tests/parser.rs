//! Integration tests for the shared clap tree + tokenizer.

use brain_shell::parser::{
    parse_txn_id, tokenize_line, Cli, Command, KindArg, OutputFormatArg, TxnCommand,
};
use clap::Parser;

fn parse_argv(argv: &[&str]) -> Cli {
    let mut full = vec!["brain".to_string()];
    full.extend(argv.iter().map(|s| (*s).to_string()));
    Cli::try_parse_from(full).expect("parse should succeed")
}

#[test]
fn one_shot_encode_with_flags() {
    // Memory kind, salience, edges, and dedup are server-internal; the only
    // encode knobs are text + routing metadata.
    let cli = parse_argv(&["encode", "hello world", "--session", "7"]);
    match cli.subcommand {
        Some(Command::Encode(a)) => {
            assert_eq!(a.text.as_deref(), Some("hello world"));
            assert_eq!(a.session, Some(7));
        }
        other => panic!("expected Encode, got {other:?}"),
    }
}

#[test]
fn one_shot_recall_with_filters() {
    let cli = parse_argv(&[
        "recall",
        "auth rewrite",
        "--max-results",
        "5",
        "--filter-session",
        "1",
        "--filter-session",
        "2",
        "--filter-kind",
        "episodic",
    ]);
    match cli.subcommand {
        Some(Command::Recall(a)) => {
            assert_eq!(a.query, "auth rewrite");
            assert_eq!(a.max_results, 5);
            assert_eq!(a.filter_session, vec![1u64, 2]);
            assert_eq!(a.filter_kind, vec![KindArg::Episodic]);
            assert!(!a.include_text);
        }
        other => panic!("expected Recall, got {other:?}"),
    }
}

#[test]
fn one_shot_recall_include_text_flag() {
    let cli = parse_argv(&[
        "recall",
        "build breakage",
        "--max-results",
        "3",
        "--include-text",
    ]);
    match cli.subcommand {
        Some(Command::Recall(a)) => {
            assert_eq!(a.query, "build breakage");
            assert_eq!(a.max_results, 3);
            assert!(a.include_text);
        }
        other => panic!("expected Recall, got {other:?}"),
    }
}

#[test]
fn one_shot_link_with_edge_kind() {
    let cli = parse_argv(&[
        "link",
        "0xdeadbeef",
        "supports",
        "0xcafef00d",
        "--weight",
        "0.5",
    ]);
    match cli.subcommand {
        Some(Command::Link(a)) => {
            assert_eq!(a.src.0.raw(), 0xdeadbeef_u128);
            assert_eq!(a.tgt.0.raw(), 0xcafef00d_u128);
            assert!((a.weight - 0.5).abs() < 1e-6);
        }
        other => panic!("expected Link, got {other:?}"),
    }
}

#[test]
fn one_shot_txn_subcommands() {
    let begin = parse_argv(&["txn", "begin"]);
    assert!(matches!(
        begin.subcommand,
        Some(Command::Txn(TxnCommand::Begin { .. }))
    ));

    let id = "00112233445566778899aabbccddeeff";
    let commit = parse_argv(&["txn", "commit", id]);
    match commit.subcommand {
        Some(Command::Txn(TxnCommand::Commit { id: Some(got) })) => assert_eq!(got, id),
        other => panic!("expected txn commit with id, got {other:?}"),
    }

    // No id → the handler defaults to the session's active txn; the
    // parser just records that nothing was passed.
    let commit_no_id = parse_argv(&["txn", "commit"]);
    match commit_no_id.subcommand {
        Some(Command::Txn(TxnCommand::Commit { id: None })) => {}
        other => panic!("expected txn commit with no id, got {other:?}"),
    }
}

#[test]
fn one_shot_forget_decimal_id() {
    let cli = parse_argv(&["forget", "999", "--mode", "hard"]);
    match cli.subcommand {
        Some(Command::Forget(a)) => {
            assert_eq!(a.id.0.raw(), 999u128);
        }
        other => panic!("expected Forget, got {other:?}"),
    }
}

#[test]
fn one_shot_subscribe_with_collect() {
    let cli = parse_argv(&["subscribe", "--collect", "5", "--session", "1"]);
    match cli.subcommand {
        Some(Command::Subscribe(a)) => {
            assert_eq!(a.collect, Some(5));
            assert_eq!(a.session, vec![1u64]);
        }
        other => panic!("expected Subscribe, got {other:?}"),
    }
}

#[test]
fn one_shot_subscribe_without_collect_is_streaming_mode() {
    // Bare `subscribe` must parse — collect is optional now (live
    // streaming is the default).
    let cli = parse_argv(&["subscribe"]);
    match cli.subcommand {
        Some(Command::Subscribe(a)) => {
            assert_eq!(a.collect, None);
            assert!(a.session.is_empty());
            assert!(a.kind.is_empty());
            assert_eq!(a.from_cursor, None);
        }
        other => panic!("expected Subscribe, got {other:?}"),
    }
}

#[test]
fn one_shot_subscribe_streaming_with_filter() {
    let cli = parse_argv(&["subscribe", "--session", "7", "--kind", "semantic"]);
    match cli.subcommand {
        Some(Command::Subscribe(a)) => {
            assert_eq!(a.collect, None);
            assert_eq!(a.session, vec![7u64]);
            assert_eq!(a.kind.len(), 1);
        }
        other => panic!("expected Subscribe, got {other:?}"),
    }
}

#[test]
fn global_output_flag_recognised() {
    let cli = parse_argv(&["--output", "json", "encode", "hi"]);
    assert_eq!(cli.global.output, Some(OutputFormatArg::Json));
}

#[test]
fn global_token_flag_is_captured() {
    // Regression guard: `--token` must reach `global.token` (it was once
    // parsed-and-ignored). The connect path turns a non-empty value into
    // Token auth. An explicit flag overrides the `BRAIN_TOKEN` env, so
    // this assertion is independent of the ambient environment.
    let cli = parse_argv(&["--token", "s3cret", "recall", "q"]);
    assert_eq!(cli.global.token.as_deref(), Some("s3cret"));
}

#[test]
fn repl_line_tokenises_and_parses() {
    // `encode "hello world" --session 7` typed at the REPL.
    let toks = tokenize_line(r#"encode "hello world" --session 7"#).expect("tokenize");
    let mut argv = vec!["brain".to_string()];
    argv.extend(toks);
    let cli = Cli::try_parse_from(argv).expect("parse");
    match cli.subcommand {
        Some(Command::Encode(a)) => {
            assert_eq!(a.text.as_deref(), Some("hello world"));
            assert_eq!(a.session, Some(7));
        }
        other => panic!("expected Encode, got {other:?}"),
    }
}

#[test]
fn round_trip_one_shot_and_repl_identical() {
    // Same conceptual command via two paths produces equivalent Cli values.
    let one_shot = parse_argv(&["recall", "x", "--max-results", "3"]);
    let toks = tokenize_line(r#"recall "x" --max-results 3"#).unwrap();
    let mut argv = vec!["brain".to_string()];
    argv.extend(toks);
    let repl_side = Cli::try_parse_from(argv).expect("parse");
    let (a, b) = match (one_shot.subcommand, repl_side.subcommand) {
        (Some(Command::Recall(a)), Some(Command::Recall(b))) => (a, b),
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(a.query, b.query);
    assert_eq!(a.max_results, b.max_results);
}

#[test]
fn tokenise_handles_quoted_with_spaces() {
    let toks = tokenize_line(r#"recall "two words" --max-results 5"#).unwrap();
    assert_eq!(toks, vec!["recall", "two words", "--max-results", "5"]);
}

#[test]
fn tokenise_escape_sequences() {
    let toks = tokenize_line(r#"encode "tab\there" --session 5"#).unwrap();
    assert_eq!(toks, vec!["encode", "tab\there", "--session", "5"]);
}

#[test]
fn parse_txn_id_round_trip() {
    let s = "0xdeadbeefcafef00ddeadbeefcafef00d";
    let bytes = parse_txn_id(s).expect("parse");
    assert_eq!(bytes[0], 0xde);
    assert_eq!(bytes[15], 0x0d);
}
