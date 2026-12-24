//! One module per verb. Each `run` borrows the SDK [`BrainClient`],
//! mutates the [`Session`](crate::session::Session) where appropriate,
//! and returns a boxed [`Render`] for the dispatch loop to format.

pub mod dispatch;
pub mod encode;
pub mod entity;
pub mod forget;
pub mod info;
pub mod link;
pub mod plan;
pub mod reason;
pub mod recall;
pub mod relation;
pub mod schema;
pub mod statement;
pub mod subscribe;
pub mod txn;
pub mod typed_graph;
pub mod unlink;
pub mod use_space;

pub use dispatch::{deferred_verb_name, dispatch_command, Dispatched};

use brain_db_sdk::error::BrainError;
use brain_db_sdk::wire::types::ErrorCodeWire;

use crate::parser::{ColorMode, HyperlinkMode, OutputFormatArg};
use crate::render::term::{ColorMode as RenderColorMode, HyperlinkMode as RenderHyperlinkMode};
use crate::render::{OutputFormat, Render, RenderCtx, RenderableError, TermPolicy, Theme};

/// Boxed `Render` return for every verb — the dispatch loop owns the
/// buffer + format choice.
pub type Rendered = Box<dyn Render>;

/// Build the `RenderCtx` the renderer's dispatcher consumes.
///
/// Centralised so the one-shot dispatcher (and, later, the REPL loop)
/// don't drift on how they translate the shell's clap-flag enums into
/// the render layer's types. `color` / `hyperlinks` flow through
/// `TermPolicy::detect`, which reconciles them with NO_COLOR / CLICOLOR
/// / isatty.
#[must_use]
pub fn render_ctx(
    output: OutputFormatArg,
    color: ColorMode,
    hyperlinks: HyperlinkMode,
) -> RenderCtx {
    let render_color: RenderColorMode = color.into();
    let render_hyperlinks: RenderHyperlinkMode = hyperlinks.into();
    RenderCtx {
        policy: TermPolicy::detect(render_color, render_hyperlinks),
        theme: Theme::default(),
        format: OutputFormat::from(output),
    }
}

/// `true` when the server's response says the transaction we used is no
/// longer usable from this session — either the id was never created
/// (`TxnNotFound`) or it exists but is no longer Active
/// (`TransactionTimeout`). Both mean: discard the tracked active_txn and
/// warn the user.
///
/// Returns `false` for every other error, including
/// `IdempotencyConflict` (which is unrelated to txn lifetime).
#[must_use]
pub fn is_txn_terminal(err: &BrainError) -> bool {
    matches!(
        err,
        BrainError::Server { code, .. }
            if matches!(code, ErrorCodeWire::TxnNotFound | ErrorCodeWire::TransactionTimeout)
    )
}

/// Translate a [`BrainError`] into the renderer's card type. A
/// server-returned ERROR drives the heading off the wire `code`;
/// every client-side failure (I/O, frame/CBOR codec, protocol-sequence,
/// version mismatch, peer close, timeout) collapses to the client-side
/// card with code `0`.
#[must_use]
pub fn brain_error_to_renderable(err: &BrainError) -> RenderableError {
    match err {
        BrainError::Server {
            code,
            message,
            retry_after_ms,
            response,
            ..
        } => {
            let mut card = RenderableError::from_server(*code as u16, message.clone());
            card.retry_after_ms = *retry_after_ms;
            // `InvalidArgument` now stands in for nine codes that used to
            // have their own discriminant; `details.field` is the only
            // thing that says which argument was rejected. Dropping it
            // (as this function used to) collapses all nine into one
            // indistinguishable "invalid argument" card.
            if let Some(details) = response.details.as_ref() {
                card.field = details.field.clone();
                card.expected = details.expected.clone();
                card.actual = details.actual.clone();
            }
            card
        }
        _ => RenderableError::client_side(err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use brain_db_sdk::wire::types::{ErrorCategoryWire, ErrorDetails, ErrorResponse};

    #[test]
    fn server_error_carries_details_field_onto_the_card() {
        // Regression guard: this function used to discard `response`
        // entirely, so `details.field` never reached the screen. With
        // nine validation codes collapsed into `InvalidArgument`, that
        // made every one of them render as a bare "invalid argument".
        let code = ErrorCodeWire::InvalidArgument;
        let response = ErrorResponse {
            code,
            category: ErrorCategoryWire::Validation,
            message: "invalid argument".into(),
            details: Some(ErrorDetails {
                field: Some("text".into()),
                expected: Some("non-empty".into()),
                actual: Some("0 bytes".into()),
                lifecycle_reason: None,
            }),
            retry_after_ms: None,
        };
        let err = BrainError::Server {
            code,
            category: ErrorCategoryWire::Validation,
            message: "invalid argument".into(),
            retry_after_ms: None,
            envelope: None,
            response: Box::new(response),
        };
        let card = brain_error_to_renderable(&err);
        assert_eq!(card.field.as_deref(), Some("text"));
        assert_eq!(card.expected.as_deref(), Some("non-empty"));
        assert_eq!(card.actual.as_deref(), Some("0 bytes"));
    }

    #[test]
    fn server_error_without_details_leaves_the_rows_empty() {
        let code = ErrorCodeWire::MemoryNotFound;
        let err = BrainError::Server {
            code,
            category: ErrorCategoryWire::NotFound,
            message: "no such memory".into(),
            retry_after_ms: None,
            envelope: None,
            response: Box::new(ErrorResponse {
                code,
                category: ErrorCategoryWire::NotFound,
                message: "no such memory".into(),
                details: None,
                retry_after_ms: None,
            }),
        };
        let card = brain_error_to_renderable(&err);
        assert!(card.field.is_none());
        assert!(card.expected.is_none());
        assert!(card.actual.is_none());
    }

    #[test]
    fn retry_after_ms_reaches_the_card() {
        let code = ErrorCodeWire::RateLimited;
        let err = BrainError::Server {
            code,
            category: ErrorCategoryWire::ResourceExhausted,
            message: "slow down".into(),
            retry_after_ms: Some(250),
            envelope: None,
            response: Box::new(ErrorResponse {
                code,
                category: ErrorCategoryWire::ResourceExhausted,
                message: "slow down".into(),
                details: None,
                retry_after_ms: Some(250),
            }),
        };
        let card = brain_error_to_renderable(&err);
        assert_eq!(card.retry_after_ms, Some(250));
    }
}
