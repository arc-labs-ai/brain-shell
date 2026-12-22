//! RECALL result list renderer.
//!
//! The newtype wrap (`RecallResults(Vec<MemoryResult>)`) exists because
//! the orphan rule blocks `impl Render for Vec<...>`. The render form is
//! one stacked card per hit followed by an aggregate footer; the JSON
//! view is the bare array so downstream tools see the wire shape.

use std::io::{self, Write};

use brain_db_sdk::wire::types::{
    ClaimCurrencyWire, ClaimValueWire, EntityRefWire, HitClaim, MemoryResult, Modality, Polarity,
    PropertyCardinalityWire, RelationClassWire,
};
use serde_json::{json, Value};
use time::OffsetDateTime;

use crate::render::render::{
    fmt_hex_16, fmt_hex_16_bare, fmt_id, fmt_kind, fmt_short_id, fmt_uuid,
};
use crate::render::table::middle_truncate;
use crate::render::theme::Token;
use crate::render::{Render, RenderCtx};

/// Newtype around `Vec<MemoryResult>` so we can implement [`Render`]
/// without running into the orphan rule.
pub struct RecallResults(pub Vec<MemoryResult>);

impl Render for RecallResults {
    fn render_table(&self, ctx: &RenderCtx, w: &mut dyn Write) -> io::Result<()> {
        let results = &self.0;
        if results.is_empty() {
            return writeln!(w, "(no results)");
        }
        let policy = ctx.policy;
        let theme = &ctx.theme;
        // Header marks how the list is ordered: if any hit carries a
        // cross-encoder score the whole list was re-sorted by it
        // (⟳ reranked); otherwise it's the RRF fused order.
        let reranked = results.iter().any(|r| r.rerank_score.is_some());
        let header = if reranked {
            theme.paint(Token::Label, "⟳ reranked", policy)
        } else {
            theme.paint(Token::Muted, "RRF-only", policy)
        };
        writeln!(w, "{header}")?;
        for (idx, r) in results.iter().enumerate() {
            let kind_str = if r.consolidated_at_unix_nanos.is_some() {
                format!("{}†", fmt_kind(r.kind))
            } else {
                fmt_kind(r.kind).to_string()
            };
            let salience = if (r.salience_now - r.salience_initial).abs() < 0.001 {
                format!("sal={:.3}", r.salience_now)
            } else {
                let arrow = if r.salience_now < r.salience_initial {
                    "↓"
                } else {
                    "↑"
                };
                format!("sal={:.3}{arrow}{:.3}", r.salience_now, r.salience_initial)
            };
            let short = fmt_short_id(r.memory_id);
            let id_painted = theme.paint(Token::MemoryId, &short, policy).into_owned();
            // Primary column is the fused score — the actual rank key
            // (RRF, or the rerank logit when reranked). `confidence`
            // carries the fused value server-side. Semantic cosine
            // rides alongside as a secondary signal so a reader can
            // tell a strong-cosine hit from a strong-fused one.
            let score_painted = {
                let s = format!("score={:.4}", r.confidence);
                theme.paint(Token::Score, &s, policy).into_owned()
            };
            let mut meta: Vec<String> = vec![
                id_painted,
                kind_str,
                format!("sess={}", r.session_id),
                salience,
                score_painted,
                format!("sem={:.4}", r.similarity_score),
            ];
            // Owning space — first 8 hex of the space uuid. Only shown
            // when known (non-zero); it labels each hit's owner (the
            // server stamps every hit with its owning space). The zero
            // space is the anonymous owner and adds only noise.
            if r.space_id != [0u8; 16] {
                let short_space: String = fmt_hex_16_bare(&r.space_id).chars().take(8).collect();
                meta.push(format!("space={short_space}"));
            }
            // Cross-encoder relevance, only present when rerank scored
            // this hit. Surfacing it makes the re-sort auditable.
            if let Some(rr) = r.rerank_score {
                meta.push(format!("rr={rr:.4}"));
            }
            if r.edges_in_count > 0 || r.edges_out_count > 0 {
                meta.push(format!(
                    "edges={}in/{}out",
                    r.edges_in_count, r.edges_out_count
                ));
            }
            // Each hit names which of {semantic, lexical, graph}
            // ranked it in contributing_retrievers (empty for results
            // served from a transaction overlay). Surfacing the count
            // flags single-retriever hits — typically weak signal that
            // only one retriever ranked the row, so the user shouldn't
            // read fused-score ordering as authoritative for them.
            if !r.contributing_retrievers.is_empty() {
                meta.push(format!("retrievers={}", r.contributing_retrievers.len()));
            }
            if let Some(speaker) = &r.speaker {
                meta.push(format!("speaker={speaker}"));
            }
            writeln!(w, "#{}  {}", idx + 1, meta.join("  "))?;
            for member in &r.exchange {
                let marker = if member.matched { "[matched] " } else { "" };
                let id = fmt_short_id(member.memory_id);
                let speaker = member.speaker.as_deref().unwrap_or_default();
                let separator = if speaker.is_empty() { "" } else { ": " };
                let prefix_width = marker.len() + id.len() + speaker.len() + separator.len();
                let max = policy.width.saturating_sub(6 + prefix_width);
                writeln!(
                    w,
                    "    {marker}{id}  {speaker}{separator}{}",
                    middle_truncate(&member.text, max)
                )?;
            }
            if r.exchange.iter().all(|member| member.text.is_empty()) {
                let hint = theme.paint(
                    Token::Muted,
                    "(text not fetched — re-run with --include-text)",
                    policy,
                );
                writeln!(w, "    {hint}")?;
            }
            if !r.claims.is_empty() {
                let label = theme.paint(Token::Label, "    Claims:", policy);
                writeln!(w, "{label}")?;
                for claim in &r.claims {
                    let arrow = theme.paint(Token::Muted, "→", policy);
                    writeln!(w, "      {arrow} {}", claim_line(claim))?;
                }
            }
            // Per-hit outgoing edge list — only when --include-edges
            // populated `r.edges`. `Some(vec![])` means "we asked, got
            // none"; render the muted "no outgoing edges" line so the
            // user can tell apart "didn't ask" from "asked, empty".
            if let Some(edges) = &r.edges {
                if edges.is_empty() {
                    let hint = theme.paint(Token::Muted, "    (no outgoing edges)", policy);
                    writeln!(w, "{hint}")?;
                } else {
                    for e in edges {
                        let tgt = fmt_short_id(e.target);
                        let kind_label = format!("{:?}", e.kind);
                        let arrow = theme.paint(Token::Muted, "→", policy);
                        let line =
                            format!("    {arrow} {kind_label}  {tgt}  weight={:.3}", e.weight);
                        writeln!(w, "{line}")?;
                    }
                }
            }
            // Per-hit opaque-body enrichment — only when
            // --include-graph populated `r.graph`. `None` distinguishes
            // "didn't ask" / "memory wasn't extracted" from "asked, got
            // empty lists." Empty sub-vectors render as muted "(none)"
            // lines so a reader can tell the extraction ran but found
            // nothing of that kind.
            if let Some(graph) = &r.graph {
                if !graph.entities.is_empty() {
                    let label = theme.paint(Token::Label, "    Entities:", policy);
                    let names: Vec<String> = graph
                        .entities
                        .iter()
                        .map(|e| {
                            format!(
                                "{} ({})",
                                e.name.as_deref().unwrap_or("(unnamed)"),
                                e.type_qname
                            )
                        })
                        .collect();
                    writeln!(w, "{label} {}", names.join(" · "))?;
                }
                if !graph.statements.is_empty() {
                    let label = theme.paint(Token::Label, "    Statements:", policy);
                    writeln!(w, "{label}")?;
                    for s in &graph.statements {
                        let arrow = theme.paint(Token::Muted, "→", policy);
                        writeln!(
                            w,
                            "      {arrow} {} {} {} [{:.2}]",
                            s.subject_name.as_deref().unwrap_or("(unnamed)"),
                            s.predicate,
                            s.object_label.as_deref().unwrap_or("(unnamed)"),
                            s.confidence,
                        )?;
                    }
                }
                if !graph.relations.is_empty() {
                    let label = theme.paint(Token::Label, "    Relations:", policy);
                    writeln!(w, "{label}")?;
                    for rel in &graph.relations {
                        let arrow = theme.paint(Token::Muted, "→", policy);
                        writeln!(
                            w,
                            "      {} --{}{} {}",
                            rel.from_name.as_deref().unwrap_or("(unnamed)"),
                            rel.predicate,
                            arrow,
                            rel.to_name.as_deref().unwrap_or("(unnamed)"),
                        )?;
                    }
                }
                if graph.entities.is_empty()
                    && graph.statements.is_empty()
                    && graph.relations.is_empty()
                {
                    let hint = theme.paint(
                        Token::Muted,
                        "    (no knowledge enrichment — extractor produced no entities/statements/relations)",
                        policy,
                    );
                    writeln!(w, "{hint}")?;
                }
            }
            if idx + 1 < results.len() {
                writeln!(w)?;
            }
        }
        writeln!(w)?;
        let n = results.len();
        // Spread is computed over the rank key the list is actually
        // ordered by: the rerank logit when reranked, else the fused
        // score (`confidence`). A tight spread means the ranking
        // signal barely separated these hits.
        let rank_key = |r: &MemoryResult| r.rerank_score.unwrap_or(r.confidence);
        let score_spread = {
            let mut min = f32::INFINITY;
            let mut max = f32::NEG_INFINITY;
            for r in results {
                let k = rank_key(r);
                if k < min {
                    min = k;
                }
                if k > max {
                    max = k;
                }
            }
            max - min
        };
        if n >= 2 && score_spread < 0.001 {
            let warn = theme.paint(
                Token::Warn,
                "scores tightly clustered (Δ<0.001) — ranking may not be meaningful",
                policy,
            );
            writeln!(w, "{n} results  ·  {warn}")
        } else {
            writeln!(w, "{n} results")
        }
    }

    fn render_json(&self, _ctx: &RenderCtx) -> Value {
        let items: Vec<Value> = self
            .0
            .iter()
            .map(|r| {
                json!({
                    "memory_id": fmt_id(r.memory_id),
                    "similarity_score": r.similarity_score,
                    "confidence": r.confidence,
                    "salience_now": r.salience_now,
                    "salience_initial": r.salience_initial,
                    "lsn": r.lsn,
                    "flags": r.flags,
                    "kind": fmt_kind(r.kind),
                    "space_id": fmt_uuid(&r.space_id),
                    "session_id": r.session_id,
                    "ingested_at": r.ingested_at,
                    "created_at": r.created_at,
                    "consolidated_at_unix_nanos": r.consolidated_at_unix_nanos,
                    "edges_out_count": r.edges_out_count,
                    "edges_in_count": r.edges_in_count,
                    "edges": r.edges.as_ref().map(|es| es.iter().map(|e| json!({
                        "target": fmt_id(e.target),
                        "kind": format!("{:?}", e.kind),
                        "weight": e.weight,
                    })).collect::<Vec<_>>()),
                    "graph": r.graph.as_ref().map(|g| json!({
                        "entities": g.entities.iter().map(|e| json!({
                            "id": fmt_hex_16(&e.id),
                            "name": e.name,
                            "type_qname": e.type_qname,
                        })).collect::<Vec<_>>(),
                        "statements": g.statements.iter().map(|s| json!({
                            "id": fmt_hex_16(&s.id),
                            "subject_name": s.subject_name,
                            "predicate": s.predicate,
                            "object_label": s.object_label,
                            "confidence": s.confidence,
                        })).collect::<Vec<_>>(),
                        "relations": g.relations.iter().map(|rel| json!({
                            "from_name": rel.from_name,
                            "predicate": rel.predicate,
                            "to_name": rel.to_name,
                        })).collect::<Vec<_>>(),
                    })),
                    "fused_score": r.fused_score,
                    "rerank_score": r.rerank_score,
                    "text": r.text,
                    "speaker": r.speaker,
                    "claims": r.claims.iter().map(claim_json).collect::<Vec<_>>(),
                    "exchange": r.exchange.iter().map(|member| json!({
                        "memory_id": fmt_id(member.memory_id),
                        "text": member.text,
                        "ingested_at": member.ingested_at,
                        "created_at": member.created_at,
                        "speaker": member.speaker,
                        "matched": member.matched,
                    })).collect::<Vec<_>>(),
                })
            })
            .collect();
        Value::Array(items)
    }
}

/// An entity by its name, else its UUID.
fn entity_name(entity: &EntityRefWire) -> String {
    entity.name.clone().unwrap_or_else(|| fmt_uuid(&entity.id))
}

/// A claim value as text: an entity's name, a literal, a quantity range
/// with its unit, a stated time.
fn claim_value(value: &ClaimValueWire) -> String {
    match value {
        ClaimValueWire::Entity { entity, .. } => entity_name(entity),
        ClaimValueWire::Literal { text } => text.clone(),
        ClaimValueWire::Quantity { value, high, unit } => {
            let amount = match high {
                Some(high) => format!("{value}–{high}"),
                None => value.clone(),
            };
            match unit {
                Some(unit) => format!("{amount} {unit}"),
                None => amount,
            }
        }
        ClaimValueWire::Time { stated } => stated.clone(),
    }
}

/// The UTC day of a unix-nanosecond instant.
fn event_day(nanos: u64) -> Option<String> {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(nanos))
        .ok()
        .map(|at| at.date().to_string())
}

/// A wire enum's snake_case name.
fn wire_name<T: serde::Serialize>(value: T) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(name)) => name,
        _ => String::new(),
    }
}

/// One claim as a line: `holder · relation · value`, the relation prefixed
/// `not` when the source denies it, then in brackets a modality other than
/// actual, a currency other than current and the event day.
fn claim_line(claim: &HitClaim) -> String {
    let holder = claim
        .holder
        .as_ref()
        .map_or_else(|| claim.subject_text.clone(), entity_name);
    let relation = match claim.polarity {
        Polarity::Negative => format!("not {}", claim.relation.label),
        Polarity::Positive => claim.relation.label.clone(),
    };
    let mut marks = Vec::new();
    if claim.modality != Modality::Actual {
        marks.push(wire_name(claim.modality));
    }
    if claim.currency != ClaimCurrencyWire::Current {
        marks.push(wire_name(claim.currency));
    }
    if let Some(day) = claim.event_at_unix_nanos.and_then(event_day) {
        marks.push(day);
    }
    let value = claim_value(&claim.value);
    if marks.is_empty() {
        format!("{holder} · {relation} · {value}")
    } else {
        format!("{holder} · {relation} · {value} [{}]", marks.join(", "))
    }
}

fn entity_json(entity: &EntityRefWire) -> Value {
    json!({
        "id": fmt_uuid(&entity.id),
        "name": entity.name,
        "kind": entity.kind,
    })
}

/// A claim in the HTTP recall shape: relation tagged by `class`, value by
/// `type`, ids as UUID and decimal strings.
fn claim_json(claim: &HitClaim) -> Value {
    let relation = match claim.relation.class {
        RelationClassWire::Property(cardinality) => json!({
            "class": "property",
            "label": claim.relation.label,
            "cardinality": match cardinality {
                PropertyCardinalityWire::One => "one",
                PropertyCardinalityWire::Many => "many",
            },
        }),
        class => json!({ "class": wire_name(class), "label": claim.relation.label }),
    };
    let value = match &claim.value {
        ClaimValueWire::Entity { entity, classes } => json!({
            "type": "entity",
            "entity": entity_json(entity),
            "classes": &classes[..],
        }),
        ClaimValueWire::Literal { text } => json!({ "type": "literal", "text": text }),
        ClaimValueWire::Quantity { value, high, unit } => {
            json!({ "type": "quantity", "value": value, "high": high, "unit": unit })
        }
        ClaimValueWire::Time { stated } => json!({ "type": "time", "stated": stated }),
    };
    json!({
        "holder": claim.holder.as_ref().map(entity_json),
        "subject_text": claim.subject_text,
        "relation": relation,
        "value": value,
        "polarity": claim.polarity,
        "modality": claim.modality,
        "kind": claim.kind,
        "event_at_unix_nanos": claim.event_at_unix_nanos,
        "currency": claim.currency,
        "sources": {
            "count": claim.sources.count(),
            "first": claim.sources.first().iter().map(|source| json!({
                "memory_id": fmt_id(source.memory_id),
                "session_ordinal": source.session_ordinal,
            })).collect::<Vec<_>>(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::format::OutputFormat;
    use crate::render::theme::Theme;
    use crate::render::TermPolicy;
    use brain_db_sdk::wire::types::{
        Capped, ClaimKindWire, ClaimRelationWire, ClaimSourceWire, ClaimSources, ExchangeMember,
        Known, MemoryKindWire, MemoryLifecycleWire, MemoryPipelineWire, UnknownReason,
    };

    /// Pack a `(shard, slot, version)` triple into a `WireMemoryId`,
    /// matching the server's `MemoryId::pack` bit layout.
    fn pack_memory_id(shard: u16, slot: u64, version: u32) -> u128 {
        ((shard as u128) << 112) | ((slot as u128) << 64) | ((version as u128) << 32)
    }

    fn member(memory_id: u128, text: &str, matched: bool) -> ExchangeMember {
        ExchangeMember {
            memory_id,
            text: text.into(),
            created_at: None,
            promoted_assertion: None,
            ingested_at: 1,
            speaker: None,
            attachments: Vec::new(),
            matched,
        }
    }

    fn make_hit(text: &str, score: f32) -> MemoryResult {
        MemoryResult {
            speaker: None,
            memory_id: pack_memory_id(2, 17, 1),
            text: text.into(),
            attachments: Vec::new(),
            claims: Capped::default(),
            matched_question: None,
            exchange: vec![member(pack_memory_id(2, 17, 1), text, true)],
            similarity_score: score,
            confidence: score,
            salience_now: 0.5,
            kind: MemoryKindWire::Episodic,
            space_id: [0u8; 16],
            session_id: 0,
            session_ordinal: None,
            lifecycle: MemoryLifecycleWire::Current,
            counts: Known::Unknown {
                reason: UnknownReason::Unavailable,
            },
            pipeline: MemoryPipelineWire::Settled,
            ingested_at: 1,
            edges: None,
            contributing_retrievers: Vec::new(),
            fused_score: 0.0,
            rerank_score: None,
            salience_initial: 0.5,
            lsn: 0,
            flags: 0,
            consolidated_at_unix_nanos: None,
            created_at: None,
            promoted_assertion: None,
            edges_out_count: 0,
            edges_in_count: 0,
            graph: None,
        }
    }

    fn claim(label: &str, value: ClaimValueWire) -> HitClaim {
        HitClaim {
            holder: Some(EntityRefWire {
                id: [1u8; 16],
                name: Some("Ana".into()),
                kind: Some("person".into()),
            }),
            subject_text: "Ana".into(),
            relation: ClaimRelationWire {
                label: label.into(),
                class: RelationClassWire::Sense,
            },
            value,
            polarity: Polarity::Positive,
            modality: Modality::Actual,
            kind: ClaimKindWire::State,
            event_at_unix_nanos: None,
            currency: ClaimCurrencyWire::Current,
            sources: ClaimSources::new(
                1,
                Capped::new(vec![ClaimSourceWire {
                    memory_id: pack_memory_id(2, 17, 1),
                    session_ordinal: Some(3),
                }])
                .unwrap(),
            )
            .unwrap(),
        }
    }

    fn ctx() -> RenderCtx {
        RenderCtx {
            policy: TermPolicy::plain(),
            theme: Theme::default(),
            format: OutputFormat::Table,
        }
    }

    #[test]
    fn empty_renders_no_results_marker() {
        let r = RecallResults(vec![]);
        let mut buf = Vec::new();
        r.render_table(&ctx(), &mut buf).unwrap();
        assert!(String::from_utf8(buf).unwrap().contains("(no results)"));
    }

    #[test]
    fn renders_single_hit() {
        let mut hit = make_hit("the quick brown fox", 0.91);
        hit.exchange
            .insert(0, member(pack_memory_id(2, 16, 1), "earlier turn", false));
        let r = RecallResults(vec![hit]);
        let mut buf = Vec::new();
        r.render_table(&ctx(), &mut buf).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert!(s.contains("s2/m17/v1"));
        // Primary score is the fused value (confidence); semantic
        // cosine rides as the secondary `sem=` column.
        assert!(s.contains("score=0.9100"));
        assert!(s.contains("sem=0.9100"));
        // RRF-only hit (no rerank score) → RRF-only header, no rr=.
        assert!(s.contains("RRF-only"), "expected RRF-only header: {s}");
        assert!(!s.contains("rr="), "RRF-only hit should not show rr=: {s}");
        let earlier = s
            .find("s2/m16/v1  earlier turn")
            .expect("earlier source turn");
        let matched = s
            .find("[matched] s2/m17/v1  the quick brown fox")
            .expect("matched source turn");
        assert!(earlier < matched);
        assert!(s.contains("1 results"));
    }

    #[test]
    fn reranked_hit_shows_rr_column_and_header() {
        let mut hit = make_hit("the exact phrase", 0.40);
        // Fused score (confidence) and cosine differ from the rerank
        // logit so each column is distinguishable.
        hit.confidence = 0.0164;
        hit.similarity_score = 0.40;
        hit.rerank_score = Some(7.25);
        let r = RecallResults(vec![hit]);
        let mut buf = Vec::new();
        r.render_table(&ctx(), &mut buf).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert!(s.contains("⟳ reranked"), "expected reranked header: {s}");
        assert!(s.contains("score=0.0164"), "fused primary column: {s}");
        assert!(s.contains("sem=0.4000"), "secondary cosine column: {s}");
        assert!(s.contains("rr=7.2500"), "rerank column: {s}");
    }

    #[test]
    fn shows_agent_token_only_when_known() {
        // Zero space (anonymous) → no space= token.
        let r = RecallResults(vec![make_hit("anon", 0.9)]);
        let mut buf = Vec::new();
        r.render_table(&ctx(), &mut buf).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert!(
            !s.contains("space="),
            "zero space should not render token: {s}"
        );

        // Known space → first 8 hex of the uuid rides on the line.
        let mut hit = make_hit("owned", 0.9);
        hit.space_id = [0xab, 0xcd, 0xef, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let r = RecallResults(vec![hit]);
        let mut buf = Vec::new();
        r.render_table(&ctx(), &mut buf).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert!(s.contains("space=abcdef01"), "expected space token: {s}");
    }

    #[test]
    fn flags_clustered_scores() {
        // Two hits with identical scores → footer warns about ranking.
        let r = RecallResults(vec![make_hit("a", 0.5), make_hit("b", 0.5)]);
        let mut buf = Vec::new();
        r.render_table(&ctx(), &mut buf).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert!(s.contains("tightly clustered"), "missing cluster warn: {s}");
    }

    #[test]
    fn narrow_width_truncates_text() {
        let mut policy = TermPolicy::plain();
        policy.width = 40;
        let ctx = RenderCtx {
            policy,
            theme: Theme::default(),
            format: OutputFormat::Table,
        };
        let long = "x".repeat(200);
        let r = RecallResults(vec![make_hit(&long, 0.9)]);
        let mut buf = Vec::new();
        r.render_table(&ctx, &mut buf).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert!(s.contains('…'), "should middle-truncate: {s}");
    }

    #[test]
    fn empty_retrievers_omits_column() {
        // Empty contributing_retrievers (e.g. a transaction overlay
        // hit) → no retrievers=N column. Keeps the row tight when the
        // per-retriever breakdown isn't available.
        let r = RecallResults(vec![make_hit("overlay hit", 0.9)]);
        let mut buf = Vec::new();
        r.render_table(&ctx(), &mut buf).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert!(
            !s.contains("retrievers="),
            "row with no retriever breakdown should not show retrievers count: {s}"
        );
    }

    #[test]
    fn multi_retriever_hit_shows_count() {
        // Non-empty contributing_retrievers → retrievers=N column.
        // A single-retriever hit (count=1) is the signal that a row
        // only matched one of the three retrievers.
        use brain_db_sdk::wire::types::RetrieverNameWire;
        let mut hit = make_hit("single-retriever hit", 0.9);
        hit.contributing_retrievers = vec![RetrieverNameWire::Semantic];
        let r = RecallResults(vec![hit]);
        let mut buf = Vec::new();
        r.render_table(&ctx(), &mut buf).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert!(s.contains("retrievers=1"), "expected retrievers=1: {s}");

        // Multi-retriever consensus.
        let mut hit = make_hit("strong hit", 0.9);
        hit.contributing_retrievers = vec![RetrieverNameWire::Semantic, RetrieverNameWire::Lexical];
        let r = RecallResults(vec![hit]);
        let mut buf = Vec::new();
        r.render_table(&ctx(), &mut buf).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert!(s.contains("retrievers=2"), "expected retrievers=2: {s}");
    }

    #[test]
    fn json_view_is_array_of_objects() {
        let r = RecallResults(vec![make_hit("hi", 0.91)]);
        let v = r.render_json(&ctx());
        let arr = v.as_array().expect("array");
        assert_eq!(arr.len(), 1);
        let s = arr[0]["similarity_score"].as_f64().unwrap();
        assert!((s - 0.91).abs() < 1e-4);
        assert_eq!(arr[0]["kind"], "episodic");
    }
    #[test]
    fn claims_render_as_lines_with_their_qualifiers() {
        let mut hit = make_hit("Ana does not like coffee", 0.9);
        let mut denied = claim(
            "like",
            ClaimValueWire::Literal {
                text: "coffee".into(),
            },
        );
        denied.polarity = Polarity::Negative;
        let mut ran = claim(
            "ran",
            ClaimValueWire::Quantity {
                value: "5".into(),
                high: Some("10".into()),
                unit: Some("km".into()),
            },
        );
        ran.modality = Modality::Intended;
        ran.event_at_unix_nanos = Some(1_797_062_406_000_000_000);
        let mut moved = claim(
            "moved",
            ClaimValueWire::Time {
                stated: "2025-03".into(),
            },
        );
        moved.holder = None;
        moved.subject_text = "the team".into();
        moved.currency = ClaimCurrencyWire::Ended;
        let pet = claim(
            "has",
            ClaimValueWire::Entity {
                entity: EntityRefWire {
                    id: [2u8; 16],
                    name: Some("Rex".into()),
                    kind: None,
                },
                classes: Capped::new(vec!["dog".into()]).unwrap(),
            },
        );
        hit.claims = Capped::new(vec![denied, ran, moved, pet]).unwrap();
        let r = RecallResults(vec![hit]);
        let mut buf = Vec::new();
        r.render_table(&ctx(), &mut buf).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert!(s.contains("Claims:"), "claims label: {s}");
        assert!(s.contains("→ Ana · not like · coffee\n"), "{s}");
        assert!(
            s.contains("→ Ana · ran · 5–10 km [intended, 2026-12-12]"),
            "{s}"
        );
        assert!(s.contains("→ the team · moved · 2025-03 [ended]"), "{s}");
        assert!(s.contains("→ Ana · has · Rex\n"), "{s}");
    }

    #[test]
    fn hit_without_claims_renders_no_claims_label() {
        let r = RecallResults(vec![make_hit("plain", 0.9)]);
        let mut buf = Vec::new();
        r.render_table(&ctx(), &mut buf).unwrap();
        assert!(!String::from_utf8(buf).unwrap().contains("Claims:"));
    }

    #[test]
    fn json_claims_take_the_http_recall_shape() {
        let mut hit = make_hit("Ana has Rex", 0.9);
        let mut weight = claim(
            "weighs",
            ClaimValueWire::Quantity {
                value: "12".into(),
                high: None,
                unit: None,
            },
        );
        weight.relation.class = RelationClassWire::Property(PropertyCardinalityWire::One);
        weight.currency = ClaimCurrencyWire::Superseded;
        hit.claims = Capped::new(vec![weight]).unwrap();
        let v = RecallResults(vec![hit]).render_json(&ctx());
        let claim = &v[0]["claims"][0];
        assert_eq!(
            claim["relation"],
            json!({ "class": "property", "label": "weighs", "cardinality": "one" })
        );
        assert_eq!(
            claim["value"],
            json!({ "type": "quantity", "value": "12", "high": null, "unit": null })
        );
        assert_eq!(claim["holder"]["name"], "Ana");
        assert_eq!(claim["polarity"], "positive");
        assert_eq!(claim["modality"], "actual");
        assert_eq!(claim["kind"], "state");
        assert_eq!(claim["currency"], "superseded");
        assert_eq!(claim["sources"]["count"], 1);
        assert_eq!(claim["sources"]["first"][0]["session_ordinal"], 3);
        assert_eq!(v[0]["salience_now"], json!(0.5));
        assert!(v[0].get("access_count").is_none());
        assert!(v[0].get("matched_statements").is_none());
    }
}
