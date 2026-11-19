//! User-facing error card.
//!
//! Card-style renderer that mirrors the shape of [`super::encode`] so
//! every error in the shell reads the same way — top/bottom rules,
//! `✗ CATEGORY` badge + numeric code in the heading, labelled body
//! rows for message / details / retry hint. The caller passes the
//! wire `code: u16` (from `ClientError::Server.code` or 0 for
//! client-side failures) plus the message string; the renderer
//! looks the rest up.

use std::io::{self, Write};

use serde_json::{json, Value};

use crate::render::theme::Token;
use crate::render::{Render, RenderCtx};

/// Card width cap — matches `encode::CARD_MAX_WIDTH` so two cards
/// side-by-side line up.
const CARD_MAX_WIDTH: usize = 80;
/// Body indent + label column, matching the encode card.
const LABEL_COL_WIDTH: usize = 8;
const BODY_INDENT: &str = "  ";

/// User-facing error wrapper.
///
/// `code` is the wire numeric error code.
/// `0` means "client-side / no wire code" (e.g. connect refused,
/// pool closed) — the renderer hides the code row in that case.
/// `message` is the server's (or SDK's) human string.
///
/// `field` / `expected` / `actual` mirror the wire's `ErrorDetails`. They
/// matter most for `InvalidArgument` (0x0040), which absorbed nine
/// previously-dedicated validation codes: without `field`, an empty text,
/// an oversize text, a bad memory kind and a wrong-dimension vector all
/// render as the same unhelpful "invalid argument".
///
/// `retry_after_ms` surfaces when the server suggests a backoff.
pub struct RenderableError {
    pub code: u16,
    pub message: String,
    pub field: Option<String>,
    pub expected: Option<String>,
    pub actual: Option<String>,
    pub retry_after_ms: Option<u32>,
}

impl RenderableError {
    /// Helper: construct from a server frame.
    #[must_use]
    pub fn from_server(code: u16, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            field: None,
            expected: None,
            actual: None,
            retry_after_ms: None,
        }
    }

    /// Helper: client-side failure with no wire code.
    #[must_use]
    pub fn client_side(message: impl Into<String>) -> Self {
        Self {
            code: 0,
            message: message.into(),
            field: None,
            expected: None,
            actual: None,
            retry_after_ms: None,
        }
    }
}

impl Render for RenderableError {
    fn render_table(&self, ctx: &RenderCtx, w: &mut dyn Write) -> io::Result<()> {
        render_human(self, ctx, w)
    }

    fn render_wide(&self, ctx: &RenderCtx, w: &mut dyn Write) -> io::Result<()> {
        // Wide adds nothing today — errors are already compact.
        render_human(self, ctx, w)
    }

    fn render_json(&self, _ctx: &RenderCtx) -> Value {
        let info = code_info(self.code);
        json!({
            "code": self.code,
            "code_hex": format!("0x{:04x}", self.code),
            "name": info.name,
            "category": info.category,
            "retryable": info.retryable,
            "hint": info.hint,
            "message": self.message,
            "field": self.field,
            "expected": self.expected,
            "actual": self.actual,
            "retry_after_ms": self.retry_after_ms,
        })
    }
}

fn render_human(e: &RenderableError, ctx: &RenderCtx, w: &mut dyn Write) -> io::Result<()> {
    let policy = ctx.policy;
    let theme = &ctx.theme;
    let width = policy.width.min(CARD_MAX_WIDTH);
    let info = code_info(e.code);

    // ── Top rule ──────────────────────────────────────────────────
    let rule = "─".repeat(width);
    writeln!(w, "{rule}")?;

    // ── Heading ──────────────────────────────────────────────────
    // `✗ CATEGORY` on the left; the wire code (decimal · hex) on
    // the right. Client-side errors hide the code cluster entirely.
    let badge_plain = format!("✗ {}", info.category.to_uppercase());
    let badge_painted = theme.paint(Token::Error, &badge_plain, policy).to_string();
    let (right_plain, right_painted) = if e.code == 0 {
        // No wire code — surface the short error name in muted text
        // so the heading still has a right cluster.
        let s = info.name.to_string();
        let painted = theme.paint(Token::Muted, &s, policy).to_string();
        (s, painted)
    } else {
        let plain = format!("code {} · 0x{:04x} · {}", e.code, e.code, info.name);
        let code_str = e.code.to_string();
        let hex_str = format!("0x{:04x}", e.code);
        let code_painted = theme.paint(Token::Value, &code_str, policy);
        let hex_painted = theme.paint(Token::Muted, &hex_str, policy);
        let name_painted = theme.paint(Token::Accent, info.name, policy);
        let painted = format!("code {code_painted} · {hex_painted} · {name_painted}");
        (plain, painted)
    };
    write_heading(
        w,
        width,
        &badge_plain,
        &badge_painted,
        &right_plain,
        &right_painted,
    )?;
    writeln!(w)?;

    // ── Body: message ────────────────────────────────────────────
    // Wrap the message into the card body's value column so a long
    // server diagnostic doesn't blow past the right rule. The first
    // visible line lands in the labelled row; continuation lines
    // are indented to the value column.
    let body_budget = width
        .saturating_sub(BODY_INDENT.len() + LABEL_COL_WIDTH + 2)
        .max(20);
    let wrapped = wrap_to_width(&e.message, body_budget);
    let mut lines = wrapped.into_iter();
    if let Some(first) = lines.next() {
        let painted = theme.paint(Token::Value, &first, policy);
        write_row(w, ctx, "message", &painted)?;
        let continuation_indent = " ".repeat(BODY_INDENT.len() + LABEL_COL_WIDTH + 2);
        for cont in lines {
            let painted = theme.paint(Token::Value, &cont, policy);
            writeln!(w, "{continuation_indent}{painted}")?;
        }
    }

    // ── Body: structured details ─────────────────────────────────
    // `field` is the single most useful thing on a validation refusal
    // now that `InvalidArgument` covers nine former codes — it is the
    // only thing that says *which* argument the server rejected. Give
    // it its own accented row rather than burying it in JSON.
    if let Some(field) = &e.field {
        let painted = theme.paint(Token::Accent, field, policy);
        write_row(w, ctx, "field", &painted)?;
    }
    if let Some(expected) = &e.expected {
        let painted = theme.paint(Token::Value, expected, policy);
        write_row(w, ctx, "expected", &painted)?;
    }
    if let Some(actual) = &e.actual {
        let painted = theme.paint(Token::Value, actual, policy);
        write_row(w, ctx, "actual", &painted)?;
    }

    // ── Body: retry verdict ─────────────────────────────────────
    // Map category → retryability and print one labelled row so the
    // operator sees the verdict at a glance; `retry_after_ms`, when
    // present, joins the same line.
    let (retry_glyph_token, retry_text) = if info.retryable {
        let mut s = "yes".to_string();
        if let Some(ms) = e.retry_after_ms {
            s.push_str(&format!(" — retry after {ms} ms"));
        } else {
            s.push_str(" — back off and retry");
        }
        (Token::Warn, s)
    } else if e.code == 0 {
        // Client-side errors have no retryability story; surface
        // whatever hint the variant carried.
        (Token::Muted, "n/a — client-side".to_string())
    } else {
        (Token::Error, "no — fix the input and resend".to_string())
    };
    let painted = theme.paint(retry_glyph_token, &retry_text, policy);
    write_row(w, ctx, "retry", &painted)?;

    // ── Body: operator hint ─────────────────────────────────────
    // Some refusals are actionable in a way the server's own message
    // doesn't spell out (register a credential; restart the process).
    // Wrap it like the message so it stays inside the card.
    if let Some(hint) = info.hint {
        let wrapped = wrap_to_width(hint, body_budget);
        let mut lines = wrapped.into_iter();
        if let Some(first) = lines.next() {
            let painted = theme.paint(Token::Warn, &first, policy);
            write_row(w, ctx, "hint", &painted)?;
            let continuation_indent = " ".repeat(BODY_INDENT.len() + LABEL_COL_WIDTH + 2);
            for cont in lines {
                let painted = theme.paint(Token::Warn, &cont, policy);
                writeln!(w, "{continuation_indent}{painted}")?;
            }
        }
    }

    // ── Bottom rule ──────────────────────────────────────────────
    writeln!(w, "{rule}")?;
    Ok(())
}

/// Place `badge` flush left and `right` flush against `width`, with
/// space-padding between. Pads against the *plain* (escape-stripped)
/// strings so ANSI escapes don't throw off the column math.
fn write_heading(
    w: &mut dyn Write,
    width: usize,
    badge_plain: &str,
    badge_painted: &str,
    right_plain: &str,
    right_painted: &str,
) -> io::Result<()> {
    let indent = BODY_INDENT.len();
    let badge_w = badge_plain.chars().count();
    let right_w = right_plain.chars().count();
    let gap = width
        .saturating_sub(indent)
        .saturating_sub(badge_w)
        .saturating_sub(right_w)
        .max(2);
    let spaces = " ".repeat(gap);
    writeln!(w, "{BODY_INDENT}{badge_painted}{spaces}{right_painted}")
}

fn write_row(w: &mut dyn Write, ctx: &RenderCtx, label: &str, value: &str) -> io::Result<()> {
    let painted = ctx.theme.paint(Token::Label, label, ctx.policy);
    let pad = LABEL_COL_WIDTH.saturating_sub(label.chars().count());
    let spaces = " ".repeat(pad);
    writeln!(w, "{BODY_INDENT}{painted}{spaces}  {value}")
}

// ─── Wire-code → category / name / retryability lookup ─────────────────────

struct CodeInfo {
    name: &'static str,
    category: &'static str,
    retryable: bool,
    /// One line of operator guidance for codes where the server's message
    /// alone does not say what to *do*. `None` for the majority.
    hint: Option<&'static str>,
}

/// Operator guidance per wire code. Separate from [`code_info`] so the
/// big lookup stays a flat name/category/retryable table.
fn code_hint(code: u16) -> Option<&'static str> {
    match code {
        // BYOK is mandatory per namespace: no credential, no extraction,
        // so the very first write into a fresh namespace fails here.
        0x0066 => Some(
            "this namespace has no LLM credential, and extraction + HyPE cannot run without one. \
             Register one with LLM_CREDENTIAL_PUT for this namespace, then resend the write.",
        ),
        // `brain` is reserved for the system's own vocabulary.
        0x0030 => Some(
            "if you were writing into the `brain` namespace: that name is reserved for the \
             system's own schema — user data requires a real namespace.",
        ),
        // The one code where retrying is actively harmful.
        0x00A0 => Some(
            "the shard's write-ahead log has latched. Retrying will not clear it — \
             restart the brain server process, then resend.",
        ),
        0x0040 => Some("see the `field` row above for the argument the server rejected."),
        _ => None,
    }
}

/// Map a wire error code to its short name, broad
/// category, and the default retry verdict. Unknown codes get a
/// generic `("Unknown", "Internal", false)` triple — clients still
/// see the raw number in the card so support diagnostics work.
fn code_info(code: u16) -> CodeInfo {
    let (name, category, retryable) = match code {
        // Protocol — all non-retryable client bugs
        0x0001 => ("BadMagic", "Protocol", false),
        0x0002 => ("BadHeaderCrc", "Protocol", false),
        0x0003 => ("BadPayloadCrc", "Protocol", false),
        0x0004 => ("BadOpcode", "Protocol", false),
        0x0005 => ("BadVersion", "Protocol", false),
        0x0006 => ("BadFrame", "Protocol", false),
        0x0007 => ("OversizePayload", "Protocol", false),
        0x0008 => ("ReservedFieldNonZero", "Protocol", false),
        0x000A => ("MalformedRkyv", "Protocol", false),
        // Connection / handshake
        0x0020 => ("VersionNotSupported", "Authentication", false),
        0x0021 => ("NoSuchAuthMethod", "Authentication", false),
        0x0022 => ("Unauthenticated", "Authentication", false),
        0x0023 => ("NotAuthenticated", "Authentication", false),
        0x0024 => ("AuthBackendUnavailable", "Authentication", true),
        0x0025 => ("SessionExpired", "Authentication", false),
        // Authorization
        0x0030 => ("PermissionDenied", "Authorization", false),
        0x0031 => ("AdminPermissionRequired", "Authorization", false),
        0x0032 => ("WrongShard", "Authorization", false),
        // Validation
        // `InvalidArgument` is now the single code for every field-level
        // rejection the server used to spell with its own discriminant
        // (empty/oversize text, a client-supplied memory kind, a malformed
        // vector, a mismatched model fingerprint, an out-of-range budget).
        // The offending field arrives in `details.field` — the card's
        // `field` row is what makes this code readable.
        0x0040 => ("InvalidArgument", "Validation", false),
        0x0044 => ("BadSessionId", "Validation", false),
        0x004B => ("PredicateNotInSchema", "Validation", false),
        0x004C => ("RelationTypeNotInSchema", "Validation", false),
        // Not found
        0x0050 => ("MemoryNotFound", "NotFound", false),
        0x0051 => ("SessionNotFound", "NotFound", false),
        0x0052 => ("SubscriptionNotFound", "NotFound", false),
        0x0053 => ("SnapshotNotFound", "NotFound", false),
        0x0054 => ("TxnNotFound", "NotFound", false),
        // Conflict
        0x0060 => ("IdempotencyConflict", "Conflict", false),
        0x0061 => ("TransactionConflict", "Conflict", false),
        0x0062 => ("TxnExpired", "Conflict", false),
        0x0063 => ("StreamIdInUse", "Conflict", false),
        0x0064 => ("SubscriptionLsnTooOld", "Conflict", false),
        0x0065 => ("CardinalityViolation", "Conflict", false),
        0x0066 => ("LlmCredentialMissing", "Conflict", false),
        // Resource exhausted — retryable after backoff
        0x0070 => ("OutOfSlots", "ResourceExhausted", true),
        0x0071 => ("OutOfDisk", "ResourceExhausted", true),
        0x0072 => ("OutOfMemory", "ResourceExhausted", true),
        0x0073 => ("RateLimited", "ResourceExhausted", true),
        0x0074 => ("StreamLimitExceeded", "ResourceExhausted", true),
        0x0076 => ("TransactionLimitExceeded", "ResourceExhausted", true),
        // Internal — retry once
        0x0080 => ("Internal", "Internal", true),
        0x0081 => ("StorageError", "Internal", true),
        0x0082 => ("IndexError", "Internal", true),
        0x0083 => ("EmbeddingError", "Internal", true),
        0x0084 => ("MetadataError", "Internal", true),
        // Unavailable — retry per retry_after_ms
        0x0090 => ("ShardUnavailable", "Unavailable", true),
        0x0091 => ("Overloaded", "Unavailable", true),
        0x0092 => ("Restarting", "Unavailable", true),
        0x0093 => ("Maintenance", "Unavailable", true),
        0x0095 => ("LlmCredentialUnavailable", "Unavailable", true),
        // Operator intervention — the process is wedged in a way no amount
        // of client retrying can clear. Deliberately NOT retryable: the
        // shard's write-ahead log has latched and only restarting the
        // server process releases it.
        0x00A0 => ("ShardStorageFaulted", "OperatorIntervention", false),
        // Client-side / unknown
        0 => ("ClientError", "Client", false),
        // A code this build has never heard of. We deliberately do NOT
        // claim it is retryable: advising a retry on an unknown failure is
        // how a script ends up in a hot loop against a wedged server. The
        // card prints the raw number so support can look it up.
        _ => ("Unknown", "Internal", false),
    };
    CodeInfo {
        name,
        category,
        retryable,
        hint: code_hint(code),
    }
}

/// Word-wrap `text` to lines no longer than `budget` chars. Breaks
/// on whitespace; single tokens longer than `budget` land alone on
/// their own line uncut (we'd rather overflow than slice a token
/// like a long hex id).
fn wrap_to_width(text: &str, budget: usize) -> Vec<String> {
    if budget == 0 || text.is_empty() {
        return vec![text.to_string()];
    }
    let mut out: Vec<String> = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        let projected = if current.is_empty() {
            word.chars().count()
        } else {
            current.chars().count() + 1 + word.chars().count()
        };
        if projected <= budget {
            if !current.is_empty() {
                current.push(' ');
            }
            current.push_str(word);
        } else {
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
            current.push_str(word);
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::format::OutputFormat;
    use crate::render::theme::Theme;
    use crate::render::TermPolicy;

    fn ctx(format: OutputFormat) -> RenderCtx {
        RenderCtx {
            policy: TermPolicy::plain(),
            theme: Theme::default(),
            format,
        }
    }

    fn render(e: &RenderableError) -> String {
        let mut buf = Vec::new();
        e.render_table(&ctx(OutputFormat::Table), &mut buf).unwrap();
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn idempotency_conflict_renders_friendly_card() {
        let e = RenderableError::from_server(
            0x0060,
            "encode request_id replay with different params: request_id=22222222",
        );
        let s = render(&e);
        assert!(s.contains("✗ CONFLICT"), "badge: {s}");
        assert!(s.contains("code 96"), "decimal code: {s}");
        assert!(s.contains("0x0060"), "hex code: {s}");
        assert!(s.contains("IdempotencyConflict"), "name: {s}");
        assert!(s.contains("message"), "message label: {s}");
        assert!(s.contains("retry"), "retry row: {s}");
        assert!(
            s.contains("no — fix the input"),
            "retry verdict for non-retryable: {s}"
        );
        // Top + bottom rules.
        let lines: Vec<&str> = s.lines().collect();
        assert!(
            lines.first().is_some_and(|l| l.chars().all(|c| c == '─')),
            "missing top rule: {s}"
        );
        assert!(
            lines.last().is_some_and(|l| l.chars().all(|c| c == '─')),
            "missing bottom rule: {s}"
        );
    }

    #[test]
    fn invalid_argument_renders_validation_card() {
        let e = RenderableError::from_server(
            0x0040,
            "kind: consolidated memories are produced by background workers, not by direct encode. Use --kind episodic or --kind semantic.",
        );
        let s = render(&e);
        assert!(s.contains("✗ VALIDATION"), "badge: {s}");
        assert!(s.contains("InvalidArgument"), "name: {s}");
        assert!(s.contains("consolidated memories"), "message body: {s}");
        // Long message should wrap rather than blow past the right rule.
        let body_lines: Vec<&str> = s.lines().filter(|l| l.contains("--kind")).collect();
        for line in body_lines {
            assert!(
                line.chars().count() <= CARD_MAX_WIDTH + 4,
                "body line over budget: {line:?}"
            );
        }
    }

    #[test]
    fn rate_limited_renders_retryable_card_with_hint() {
        let mut e = RenderableError::from_server(0x0073, "slow down");
        e.retry_after_ms = Some(500);
        let s = render(&e);
        assert!(s.contains("✗ RESOURCEEXHAUSTED"), "badge: {s}");
        assert!(s.contains("RateLimited"), "name: {s}");
        assert!(
            s.contains("yes — retry after 500 ms"),
            "retry hint missing: {s}"
        );
    }

    #[test]
    fn client_side_error_hides_code_block() {
        let e = RenderableError::client_side("connect failed: connection refused");
        let s = render(&e);
        assert!(s.contains("✗ CLIENT"), "badge: {s}");
        assert!(
            !s.contains("0x0000"),
            "client side should not show hex code: {s}"
        );
        assert!(
            s.contains("n/a — client-side"),
            "retry row should mark client-side: {s}"
        );
    }

    #[test]
    fn json_carries_code_name_category_and_retryable() {
        let e = RenderableError::from_server(0x0060, "boom");
        let v = e.render_json(&ctx(OutputFormat::Json));
        assert_eq!(v["code"], 0x0060);
        assert_eq!(v["code_hex"], "0x0060");
        assert_eq!(v["name"], "IdempotencyConflict");
        assert_eq!(v["category"], "Conflict");
        assert_eq!(v["retryable"], false);
        assert_eq!(v["message"], "boom");
    }

    #[test]
    fn shard_storage_faulted_is_not_retryable_and_says_restart() {
        // 0x00A0 is the one code where a retry loop is actively harmful:
        // the WAL has latched and only a process restart clears it. Before
        // this code existed it fell through to the unknown arm and the card
        // told the operator to back off and retry — forever.
        let e = RenderableError::from_server(0x00A0, "shard storage faulted");
        let s = render(&e);
        assert!(s.contains("✗ OPERATORINTERVENTION"), "badge: {s}");
        assert!(s.contains("ShardStorageFaulted"), "name: {s}");
        assert!(
            s.contains("no — fix the input and resend"),
            "must not advise a retry: {s}"
        );
        assert!(s.contains("restart the brain server process"), "hint: {s}");
    }

    #[test]
    fn missing_llm_credential_explains_byok() {
        // BYOK is mandatory per namespace, so this is the first thing a new
        // user hits. The server's message alone doesn't say what to run.
        let e = RenderableError::from_server(0x0066, "no llm credential for namespace");
        let s = render(&e);
        assert!(s.contains("✗ CONFLICT"), "badge: {s}");
        assert!(s.contains("LlmCredentialMissing"), "name: {s}");
        assert!(s.contains("LLM_CREDENTIAL_PUT"), "hint names the verb: {s}");
    }

    #[test]
    fn permission_denied_mentions_the_reserved_namespace() {
        let e = RenderableError::from_server(0x0030, "user data requires a real namespace");
        let s = render(&e);
        assert!(s.contains("PermissionDenied"), "name: {s}");
        assert!(s.contains("reserved"), "hint: {s}");
    }

    #[test]
    fn unknown_code_does_not_claim_to_be_retryable() {
        // Codes this build predates must not be advertised as retryable —
        // that is how a script hot-loops against a wedged server.
        let e = RenderableError::from_server(0xEEEE, "something new");
        let s = render(&e);
        assert!(s.contains("Unknown"), "name: {s}");
        assert!(
            !s.contains("back off and retry"),
            "must not advise retry: {s}"
        );
    }

    #[test]
    fn deleted_codes_are_no_longer_named() {
        // These thirteen discriminants were removed from the wire contract.
        // A stale arm here would print a confident name for a code the
        // server can no longer send.
        for code in [
            0x0009u16, 0x000B, 0x0041, 0x0042, 0x0043, 0x0045, 0x0046, 0x0047, 0x0048, 0x0049,
            0x004A, 0x0075, 0x0120,
        ] {
            let info = code_info(code);
            assert_eq!(
                info.name, "Unknown",
                "deleted code 0x{code:04x} still has a name: {}",
                info.name
            );
        }
    }

    #[test]
    fn invalid_argument_names_the_rejected_field() {
        // The nine former codes (TextEmpty, TextTooLarge, BadMemoryKind,
        // MalformedVector, BadModelFingerprint, BudgetTooLarge,
        // TopKOutOfRange, …) all arrive as 0x0040 now. `field` is the only
        // thing that tells them apart, so it has to be on the card.
        let mut e = RenderableError::from_server(0x0040, "invalid argument");
        e.field = Some("text".into());
        e.expected = Some("1..=262144 bytes".into());
        e.actual = Some("0 bytes".into());
        let s = render(&e);
        assert!(s.contains("field"), "field label: {s}");
        assert!(s.contains("text"), "field value: {s}");
        assert!(s.contains("expected"), "expected label: {s}");
        assert!(s.contains("1..=262144 bytes"), "expected value: {s}");
        assert!(s.contains("actual"), "actual label: {s}");
        assert!(s.contains("0 bytes"), "actual value: {s}");
    }

    #[test]
    fn details_rows_are_omitted_when_absent() {
        let e = RenderableError::from_server(0x0060, "boom");
        let s = render(&e);
        assert!(!s.contains("field"), "no empty field row: {s}");
        assert!(!s.contains("expected"), "no empty expected row: {s}");
    }

    #[test]
    fn json_carries_the_structured_details() {
        let mut e = RenderableError::from_server(0x0040, "invalid argument");
        e.field = Some("embedding".into());
        e.actual = Some("dim=512".into());
        let v = e.render_json(&ctx(OutputFormat::Json));
        assert_eq!(v["field"], "embedding");
        assert_eq!(v["actual"], "dim=512");
        assert!(v["expected"].is_null(), "absent expected stays null");
    }
}
