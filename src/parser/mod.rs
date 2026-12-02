//! Shared argv parser. The same `clap` tree drives both one-shot
//! argv and per-line REPL input.

pub mod command;
pub mod help_intent;
pub mod tokenize;

pub use help_intent::{detect_help_intent, HelpIntent};

pub use command::{
    format_txn_id, parse_server, parse_txn_id, Cli, ColorMode, Command, ConfigCommand, EdgeKindArg,
    EncodeArgs, EntityCommand, EntityListArgs, EntityNeighborsArgs, EntityResolveArgs,
    EntityShowArgs, ForgetArgs, ForgetModeArg, GenerateCompletionArgs, GlobalOpts, HyperlinkMode,
    KindArg, LinkArgs, MemoryIdArg, MentionCommand, MentionListArgs, OutputFormatArg, PlanArgs,
    PlanStrategyArg, ProfileCommand, ReasonArgs, RecallArgs, RelationCommand, RelationListArgs,
    SchemaCommand, SchemaGetArgs, SchemaListArgs, SchemaUploadArgs, SchemaValidateArgs,
    StatementCommand, StatementListArgs, StatementShowArgs, SubscribeArgs, TxnArgs, TxnCommand,
    UnlinkArgs, UseArgs,
};
pub use tokenize::{tokenize_line, TokenizeError};
