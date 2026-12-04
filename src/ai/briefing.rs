//! 「耳机里的日报」提炼 (issue #102, contract 取稿方式 A): ONE
//! `_a24/model/complete` call that turns the daemon-supplied blog items into
//! one-sentence broadcast lines.
//!
//! Sin90 never fetches the feed itself (sandboxed — no outbound HTTP); the
//! Agent24 daemon puts the day's items in the request body and this module
//! only distills them. The engine ladder (`ladder::plan`) collapses here to
//! its single `Model(Local)` step: the manifest is `local_only`
//! (`ports::MODEL_ACCESS`), so no `Executive` step is ever scheduled, and the
//! contract forbids a reflex fallback — invalid model output is an ERROR, not
//! a reason to read raw summaries aloud. Ports vocabulary (`ModelRequest`/
//! `ModelReply`/`ModelPort`) is reused verbatim, same as `summarize`.
//!
//! All limits are re-checked by the PROGRAM after parsing (a local model may
//! ignore the schema's `maxLength` hint): unknown/duplicate ids dropped,
//! over-long sentences dropped (never truncated), ≤ 10 `world` + ≤ 10 other
//! lines (≤ 20 total), ≤ 900 chars total (whole lines dropped from the END of
//! the non-world lines first, then from the end of the `world` lines).

use std::collections::HashSet;

use serde::Deserialize;
use serde_json::{json, Map, Value};

use super::ports::{
    Complexity, Engine, ModelFailure, ModelMessage, ModelPort, ModelReply, ModelRequest, Role,
};

// ------------------------------------------------------------------ limits

/// `items` cap on the generate REQUEST (the daemon sends at most 50).
pub const MAX_REQUEST_ITEMS: usize = 50;
/// `domain == "world"` marks world news (incl. finance): shorter sentences
/// and its own quota, always kept ahead of the other lines.
pub const WORLD_DOMAIN: &str = "world";
/// Per-sentence cap for `world` items, in chars (Unicode scalar values, not bytes).
pub const MAX_WORLD_SENTENCE_CHARS: usize = 30;
/// Per-sentence cap for all other items, in chars. Items WITHOUT a `domain`
/// count as non-world.
pub const MAX_SENTENCE_CHARS: usize = 50;
/// Cap on kept `world` lines in one briefing.
pub const MAX_WORLD_ITEMS: usize = 10;
/// Cap on kept non-world lines in one briefing.
pub const MAX_OTHER_ITEMS: usize = 10;
/// Cap on total lines kept in one briefing.
pub const MAX_BRIEFING_ITEMS: usize = 20;
/// Cap on the total chars of all kept sentences.
pub const MAX_TOTAL_CHARS: usize = 900;

// ------------------------------------------------------------------- input

/// How sure the source is about an item. Anything but these two exact
/// strings is a 400 at the HTTP layer (`Confidence::parse` returns `None`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confidence {
    Verified,
    Reported,
}

impl Confidence {
    /// The wire spellings are exactly `"verified"` / `"reported"`.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "verified" => Some(Self::Verified),
            "reported" => Some(Self::Reported),
            _ => None,
        }
    }
}

/// One feed item as the daemon hands it over (already day-filtered, `url`
/// absolute). `description` is the item's summary and may be null.
/// `one_liner`/`domain`/`confidence` are the optional fields the blog's
/// `get_daily_briefing` adds; `one_liner` is what the no-extract mode plays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BriefingItemInput {
    pub id: String,
    pub title: String,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub url: String,
    pub one_liner: Option<String>,
    pub domain: Option<String>,
    pub confidence: Option<Confidence>,
}

/// One selected line: the item's id, the sentence to broadcast, and the
/// item's `domain` (kept so the caps can treat `world` lines specially and
/// so `today` can hand it back to the panel).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BriefingLine {
    pub id: String,
    pub sentence: String,
    pub domain: Option<String>,
}

/// Request-level validation (contract: `items` ≤ 50; `id`/`title`/`url`
/// required and non-empty). Returns the first violation as a human-readable
/// message for the 400 response.
/// Per-field caps for one request item (chars). Generous: the blog's titles
/// are ≤20 and its `detail` ≤150; these only stop abuse, not normal input.
pub const MAX_TITLE_CHARS: usize = 200;
pub const MAX_DESCRIPTION_CHARS: usize = 2000;

pub fn validate_request(
    date: &str,
    source: &str,
    items: &[BriefingItemInput],
) -> Result<(), String> {
    if crate::core::canonical_iso_date(date).is_none() {
        return Err(format!("date must be YYYY-MM-DD, got {date:?}"));
    }
    if source != "mushroom" {
        return Err(format!("unsupported source {source:?}"));
    }
    if items.len() > MAX_REQUEST_ITEMS {
        return Err(format!(
            "items must have at most {MAX_REQUEST_ITEMS} entries, got {}",
            items.len()
        ));
    }
    for it in items {
        if it.id.is_empty() {
            return Err("every item needs a non-empty id".to_string());
        }
        if it.title.is_empty() {
            return Err(format!("item {} needs a non-empty title", it.id));
        }
        if it.url.is_empty() {
            return Err(format!("item {} needs a non-empty url", it.id));
        }
        // Bound what one request can push into a single local model call and
        // into storage (PR #105 review N1). Counted in chars.
        for (field, value, cap) in [
            ("title", Some(it.title.as_str()), MAX_TITLE_CHARS),
            (
                "description",
                it.description.as_deref(),
                MAX_DESCRIPTION_CHARS,
            ),
            ("one_liner", it.one_liner.as_deref(), MAX_DESCRIPTION_CHARS),
        ] {
            if let Some(v) = value {
                let n = v.chars().count();
                if n > cap {
                    return Err(format!("item {}: {field} is {n} chars, max {cap}", it.id));
                }
            }
        }
    }
    Ok(())
}

// ------------------------------------------------------------- model step

const BRIEFING_SYSTEM_PROMPT: &str = "你是「耳机里的日报」的编辑，把给定的博客条目提炼成一条条一句话播报。\
规则：只保留与以下领域相关的条目——AI 编程 Agent、本地大模型、Agent 开发、以太坊研究；排除融资和营销稿；\
一条一句话，只说重点；保留原文的限定语，不要把「作者声称」说成「实测」。\
domain 为 \"world\" 的条目是世界要闻：默认保留、排在最前，每句不超过 30 字；其他条目每句不超过 50 字。\
只输出 JSON，格式为 {\"items\":[{\"id\":\"...\",\"sentence\":\"...\"}]}，items 按重要性排序（world 在前），id 必须来自输入条目，不要编造。";

/// `response_format`'s JSON schema: `{"items": [{"id", "sentence" ≤ 50}]}`,
/// `additionalProperties: false` at both levels. `maxLength` is a hint a
/// local model may not honor — [`select_lines`] re-checks
/// [`MAX_SENTENCE_CHARS`] itself regardless (same posture as
/// `summarize`'s own `MAX_NARRATIVE_CHARS` recheck).
#[must_use]
pub fn briefing_schema() -> Map<String, Value> {
    let schema = json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "items": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "id": {"type": "string"},
                        "sentence": {"type": "string", "maxLength": MAX_SENTENCE_CHARS}
                    },
                    "required": ["id", "sentence"]
                }
            }
        },
        "required": ["items"]
    });
    match schema {
        Value::Object(m) => m,
        _ => unreachable!("json!({{...}}) always builds a Value::Object"),
    }
}

/// The single model request: default rules in the system prompt, the items
/// (id/title/description/tags) as one JSON user message. `engine` is always
/// [`Engine::Local`] today (local_only manifest); the parameter stays so the
/// shape matches `summarize::build_summarize_request`'s.
#[must_use]
pub fn build_briefing_request(items: &[BriefingItemInput], engine: Engine) -> ModelRequest {
    let items_json: Vec<Value> = items
        .iter()
        .map(|it| {
            json!({
                "id": it.id,
                "title": it.title,
                "description": it.description,
                "tags": it.tags,
                "domain": it.domain,
            })
        })
        .collect();
    ModelRequest {
        messages: vec![
            ModelMessage {
                role: Role::System,
                content: BRIEFING_SYSTEM_PROMPT.to_string(),
            },
            ModelMessage {
                role: Role::User,
                content: json!({"items": items_json}).to_string(),
            },
        ],
        schema_name: "sin90_briefing",
        schema: briefing_schema(),
        max_tokens: 2048,
        complexity: if engine == Engine::Executive {
            Complexity::Complex
        } else {
            Complexity::Simple
        },
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelReplyItems {
    items: Vec<ModelReplyItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelReplyItem {
    id: String,
    sentence: String,
}

/// Tolerates ONE layer of a ```` ```json ```` (or bare ```` ``` ````) fence —
/// same convention `summarize::strip_json_fence` uses, kept as its own tiny
/// copy (a three-line fence-stripper is not worth sharing across files).
fn strip_json_fence(s: &str) -> &str {
    let t = s.trim();
    for prefix in ["```json", "```"] {
        if let Some(rest) = t.strip_prefix(prefix) {
            return rest.strip_suffix("```").unwrap_or(rest).trim();
        }
    }
    t
}

/// Strict parse of the model's reply. Any malformed JSON, unknown field, or
/// missing `items` is `Err("bad_output")` — the caller turns that into an
/// HTTP error, NEVER into a fallback that reads raw summaries.
pub fn parse_model_reply(text: &str) -> Result<Vec<ModelReplyItem>, &'static str> {
    let parsed: ModelReplyItems =
        serde_json::from_str(strip_json_fence(text)).map_err(|_| "bad_output")?;
    Ok(parsed.items)
}

/// Per-sentence char cap for a line, by domain: `world` lines get the
/// tighter [`MAX_WORLD_SENTENCE_CHARS`], everything else (including no
/// domain at all) gets [`MAX_SENTENCE_CHARS`].
fn sentence_cap(domain: Option<&str>) -> usize {
    if domain == Some(WORLD_DOMAIN) {
        MAX_WORLD_SENTENCE_CHARS
    } else {
        MAX_SENTENCE_CHARS
    }
}

/// Exact, case-sensitive match on `"world"` (the blog emits it lowercase;
/// `"World"` or `"world "` count as an ordinary domain with the 50-char cap).
fn is_world(domain: Option<&str>) -> bool {
    domain == Some(WORLD_DOMAIN)
}

/// The program-side enforcement of every briefing cap, applied identically in
/// BOTH modes (model distill and no-extract `general` passthrough). Order:
///
/// 1. Drop whole lines whose sentence exceeds the cap for their domain
///    (dropped, NEVER truncated).
/// 2. Cap the counts: ≤ [`MAX_WORLD_ITEMS`] world, ≤ [`MAX_OTHER_ITEMS`]
///    others, ≤ [`MAX_BRIEFING_ITEMS`] total — dropping from each end.
/// 3. While the total exceeds [`MAX_TOTAL_CHARS`], drop whole lines from the
///    END of the NON-world lines first, then from the end of the `world`
///    lines. (Counts before characters — see the comment in the body.)
///
/// Incoming order is otherwise preserved.
#[must_use]
pub fn enforce_limits(mut lines: Vec<BriefingLine>) -> Vec<BriefingLine> {
    lines.retain(|l| l.sentence.chars().count() <= sentence_cap(l.domain.as_deref()));

    while lines
        .iter()
        .filter(|l| is_world(l.domain.as_deref()))
        .count()
        > MAX_WORLD_ITEMS
    {
        let idx = lines
            .iter()
            .rposition(|l| is_world(l.domain.as_deref()))
            .expect("count > 0");
        lines.remove(idx);
    }
    while lines
        .iter()
        .filter(|l| !is_world(l.domain.as_deref()))
        .count()
        > MAX_OTHER_ITEMS
    {
        let idx = lines
            .iter()
            .rposition(|l| !is_world(l.domain.as_deref()))
            .expect("count > 0");
        lines.remove(idx);
    }
    while lines.len() > MAX_BRIEFING_ITEMS {
        lines.pop();
    }
    // Count caps first, then the character budget: trimming characters over a
    // list that still holds more than the capped number of items would drop
    // lines the caps keep (e.g. 14 world lines inflate the total and push out a
    // tech line that fits once world is capped to 10). With today's caps
    // (10×30 + 10×50 = 800) the 900-char budget is a safety net that only
    // binds if the caps are raised.
    let mut total: usize = lines.iter().map(|l| l.sentence.chars().count()).sum();
    while total > MAX_TOTAL_CHARS {
        // Non-world end first; if nothing but world lines remain, their end.
        let idx = lines
            .iter()
            .rposition(|l| !is_world(l.domain.as_deref()))
            .unwrap_or(lines.len() - 1);
        let dropped = lines.remove(idx);
        total -= dropped.sentence.chars().count();
    }

    lines
}

/// The program's recheck + selection over the parsed model reply, in the
/// model's importance order: drop ids not present in the request and
/// duplicate ids (first occurrence wins), attach each line its item's
/// `domain`, then run [`enforce_limits`].
#[must_use]
pub fn select_lines(
    replies: Vec<ModelReplyItem>,
    inputs: &[BriefingItemInput],
) -> Vec<BriefingLine> {
    let known: HashSet<&str> = inputs.iter().map(|i| i.id.as_str()).collect();
    let mut seen: HashSet<String> = HashSet::new();
    let mut lines: Vec<BriefingLine> = Vec::new();
    for r in replies {
        // Same rule as the no-extract mode: a blank sentence would play as
        // silence and slip under every character cap.
        if r.sentence.trim().is_empty() {
            continue;
        }
        if !known.contains(r.id.as_str()) || !seen.insert(r.id.clone()) {
            continue;
        }
        let domain = inputs
            .iter()
            .find(|i| i.id == r.id)
            .and_then(|i| i.domain.clone());
        lines.push(BriefingLine {
            id: r.id,
            sentence: r.sentence,
            domain,
        });
    }
    enforce_limits(lines)
}

/// The no-extract mode (request carries `general`): walk `general` IN ORDER
/// and use each item's own `one_liner` verbatim — no model call. Ids not
/// present in `inputs`, duplicates, and items without a `one_liner` are
/// skipped; the result then goes through the same [`enforce_limits`].
#[must_use]
pub fn general_lines(general: &[String], inputs: &[BriefingItemInput]) -> Vec<BriefingLine> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut lines: Vec<BriefingLine> = Vec::new();
    for id in general {
        if !seen.insert(id.as_str()) {
            continue;
        }
        let Some(it) = inputs.iter().find(|i| &i.id == id) else {
            continue;
        };
        // Empty / whitespace-only one_liner counts as missing: it would play as
        // silence and slip under every character cap.
        let Some(sentence) = it.one_liner.as_ref().filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        lines.push(BriefingLine {
            id: id.clone(),
            sentence: sentence.clone(),
            domain: it.domain.clone(),
        });
    }
    enforce_limits(lines)
}

/// The program-generated opening line: 「M 月 D 日，今天 N 条。」 (N = the
/// FINAL line count). `None` for a malformed date — the HTTP layer validates
/// `date` before this is ever called, so this is a defensive re-check.
#[must_use]
pub fn opening_sentence(date: &str, n: usize) -> Option<String> {
    let canonical = crate::core::canonical_iso_date(date)?;
    let mut parts = canonical.split('-');
    let _year = parts.next()?;
    let month: u32 = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    Some(format!("{month} 月 {day} 日，今天 {n} 条。"))
}

// ---------------------------------------------------------------- driver

/// Why a distill run produced no lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DistillError {
    /// The model call itself failed (transport/unavailable/…).
    Model(ModelFailure),
    /// The model answered but the reply was not valid JSON of the required
    /// shape. NO fallback — surfaced as an error per the contract.
    BadOutput,
}

/// A successful distill: the kept lines plus the model name to record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Distilled {
    pub lines: Vec<BriefingLine>,
    pub model_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DistillOutcome {
    Matched(Distilled),
    /// The model answered validly but every id was unknown/duplicate or
    /// every sentence over-long — nothing survived selection.
    NothingMatched,
}

/// ONE `_a24/model/complete` call (the local_only ladder's only model step)
/// over `items`, which must be non-empty — an empty request never reaches
/// the model (`no_new_items` is decided by the caller before this runs).
pub async fn distill<M: ModelPort>(
    items: &[BriefingItemInput],
    model: &M,
) -> Result<DistillOutcome, DistillError> {
    debug_assert!(!items.is_empty(), "empty request must not call the model");
    let req = build_briefing_request(items, Engine::Local);
    let reply: ModelReply = model.complete(req).await.map_err(DistillError::Model)?;
    let parsed = parse_model_reply(&reply.text).map_err(|_| DistillError::BadOutput)?;
    let lines = select_lines(parsed, items);
    if lines.is_empty() {
        Ok(DistillOutcome::NothingMatched)
    } else {
        Ok(DistillOutcome::Matched(Distilled {
            lines,
            model_id: reply.model_id,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::ports::ServedTier;
    use std::future::Future;
    use std::sync::{Arc, Mutex};

    /// A `ModelPort` that always returns the SAME canned reply/failure and
    /// counts its calls — same shape `ladder`'s own `StubModel` uses.
    struct StubModel {
        result: Result<ModelReply, ModelFailure>,
        calls: Arc<Mutex<u32>>,
    }
    impl StubModel {
        fn new(result: Result<ModelReply, ModelFailure>) -> Self {
            Self {
                result,
                calls: Arc::default(),
            }
        }
        fn calls(&self) -> u32 {
            *self.calls.lock().unwrap()
        }
    }
    impl ModelPort for StubModel {
        fn complete(
            &self,
            _req: ModelRequest,
        ) -> impl Future<Output = Result<ModelReply, ModelFailure>> + Send {
            *self.calls.lock().unwrap() += 1;
            let r = self.result.clone();
            async move { r }
        }
    }

    fn ok_reply(text: &str) -> ModelReply {
        ModelReply {
            text: text.to_string(),
            model_id: Some("test-model".into()),
            tier: ServedTier::Local,
            prompt_tokens: Some(10),
            completion_tokens: Some(5),
        }
    }

    fn input(id: &str) -> BriefingItemInput {
        BriefingItemInput {
            id: id.to_string(),
            title: format!("{id} 标题"),
            description: Some(format!("{id} 摘要")),
            tags: vec!["mcp".into()],
            url: format!("https://blog.mushroom.cv/blog/{id}/"),
            one_liner: None,
            domain: None,
            confidence: None,
        }
    }

    fn input_with(id: &str, one_liner: Option<&str>, domain: Option<&str>) -> BriefingItemInput {
        let mut it = input(id);
        it.one_liner = one_liner.map(str::to_string);
        it.domain = domain.map(str::to_string);
        it
    }

    fn inputs(ids: &[&str]) -> Vec<BriefingItemInput> {
        ids.iter().map(|id| input(id)).collect()
    }

    fn reply_items(pairs: &[(&str, &str)]) -> Vec<ModelReplyItem> {
        pairs
            .iter()
            .map(|(id, sentence)| ModelReplyItem {
                id: id.to_string(),
                sentence: sentence.to_string(),
            })
            .collect()
    }

    /// Caps run before the character budget: 14 world lines must not push a
    /// tech line out before world is capped to 10 (10×30 + 10×50 = 800 fits).
    #[test]
    fn excess_world_lines_do_not_evict_tech_lines_that_fit() {
        let mut lines = Vec::new();
        for i in 0..14 {
            lines.push(line(&format!("w{i}"), &"世".repeat(30), Some("world")));
        }
        for i in 0..10 {
            lines.push(line(&format!("t{i}"), &"科".repeat(50), Some("agent")));
        }
        let kept = enforce_limits(lines);
        let world = kept
            .iter()
            .filter(|l| l.domain.as_deref() == Some("world"))
            .count();
        let tech = kept.len() - world;
        assert_eq!((world, tech), (10, 10));
        assert_eq!(kept.last().unwrap().id, "t9");
    }

    #[test]
    fn blank_one_liners_are_skipped_in_no_extract_mode() {
        let inputs = vec![
            input_with("a", Some("   "), None),
            input_with("b", Some(""), Some("world")),
            input_with("c", Some("真的一句话。"), None),
        ];
        let general = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let ids: Vec<String> = general_lines(&general, &inputs)
            .into_iter()
            .map(|l| l.id)
            .collect();
        assert_eq!(ids, ["c"]);
    }

    #[test]
    fn blank_sentences_from_the_model_are_dropped() {
        let inputs = vec![
            input_with("a", None, None),
            input_with("b", None, None),
            input_with("c", None, None),
        ];
        let replies = vec![
            ModelReplyItem {
                id: "a".into(),
                sentence: "   ".into(),
            },
            ModelReplyItem {
                id: "b".into(),
                sentence: "".into(),
            },
            ModelReplyItem {
                id: "c".into(),
                sentence: "一句真话。".into(),
            },
        ];
        let ids: Vec<String> = select_lines(replies, &inputs)
            .into_iter()
            .map(|l| l.id)
            .collect();
        assert_eq!(ids, ["c"]);
    }

    #[test]
    fn oversized_fields_are_rejected() {
        let mut it = input_with("a", None, None);
        it.title = "标".repeat(MAX_TITLE_CHARS + 1);
        assert!(validate_request("2026-12-04", "mushroom", &[it])
            .unwrap_err()
            .contains("title"));
        let mut it = input_with("a", None, None);
        it.description = Some("述".repeat(MAX_DESCRIPTION_CHARS + 1));
        assert!(validate_request("2026-12-04", "mushroom", &[it])
            .unwrap_err()
            .contains("description"));
        let mut it = input_with("a", None, None);
        it.title = "标".repeat(MAX_TITLE_CHARS);
        assert!(validate_request("2026-12-04", "mushroom", &[it]).is_ok());
    }

    fn line(id: &str, sentence: &str, domain: Option<&str>) -> BriefingLine {
        BriefingLine {
            id: id.to_string(),
            sentence: sentence.to_string(),
            domain: domain.map(str::to_string),
        }
    }

    // ---- validate_request --------------------------------------------------

    #[test]
    fn briefing_validate_request_accepts_a_well_formed_request() {
        let items = inputs(&["a", "b"]);
        assert!(validate_request("2026-12-04", "mushroom", &items).is_ok());
        assert!(validate_request("2026-12-04", "mushroom", &[]).is_ok());
    }

    #[test]
    fn briefing_validate_request_rejects_bad_date_source_count_and_missing_fields() {
        let items = inputs(&["a"]);
        assert!(validate_request("2026-13-40", "mushroom", &items).is_err());
        assert!(validate_request("2026-12-4", "mushroom", &items).is_err());
        assert!(validate_request("2026-12-04", "other", &items).is_err());

        let many: Vec<BriefingItemInput> = (0..51).map(|i| input(&format!("i{i}"))).collect();
        assert!(validate_request("2026-12-04", "mushroom", &many).is_err());
        let exactly_50: Vec<BriefingItemInput> = (0..50).map(|i| input(&format!("i{i}"))).collect();
        assert!(validate_request("2026-12-04", "mushroom", &exactly_50).is_ok());

        let mut no_title = input("a");
        no_title.title = String::new();
        assert!(validate_request("2026-12-04", "mushroom", &[no_title]).is_err());
        let mut no_url = input("a");
        no_url.url = String::new();
        assert!(validate_request("2026-12-04", "mushroom", &[no_url]).is_err());
        let mut no_id = input("a");
        no_id.id = String::new();
        assert!(validate_request("2026-12-04", "mushroom", &[no_id]).is_err());
    }

    // ---- Confidence ----------------------------------------------------------

    #[test]
    fn briefing_confidence_accepts_only_verified_and_reported() {
        assert_eq!(Confidence::parse("verified"), Some(Confidence::Verified));
        assert_eq!(Confidence::parse("reported"), Some(Confidence::Reported));
        assert_eq!(Confidence::parse("guessed"), None);
        assert_eq!(Confidence::parse("Verified"), None);
        assert_eq!(Confidence::parse(""), None);
    }

    // ---- parse_model_reply ---------------------------------------------------

    #[test]
    fn briefing_parse_model_reply_tolerates_one_json_fence() {
        let wrapped = "```json\n{\"items\":[{\"id\":\"a\",\"sentence\":\"一句话。\"}]}\n```";
        let parsed = parse_model_reply(wrapped).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, "a");
    }

    #[test]
    fn briefing_parse_model_reply_rejects_invalid_json_and_unknown_fields() {
        assert_eq!(parse_model_reply("not json"), Err("bad_output"));
        assert_eq!(
            parse_model_reply("{\"items\": []} extra"),
            Err("bad_output")
        );
        assert_eq!(
            parse_model_reply("{\"items\": [], \"extra\": 1}"),
            Err("bad_output")
        );
        assert_eq!(
            parse_model_reply("{\"items\": [{\"id\": \"a\", \"sentence\": \"x\", \"e\": 1}]}"),
            Err("bad_output")
        );
        assert_eq!(parse_model_reply("{\"other\": []}"), Err("bad_output"));
    }

    // ---- select_lines --------------------------------------------------------

    #[test]
    fn briefing_select_lines_drops_unknown_and_duplicate_ids() {
        let items = inputs(&["a", "b"]);
        let replies = reply_items(&[
            ("a", "甲。"),
            ("no-such", "不存在。"),
            ("b", "乙。"),
            ("a", "重复的甲。"),
        ]);
        let lines = select_lines(replies, &items);
        assert_eq!(
            lines,
            vec![line("a", "甲。", None), line("b", "乙。", None),]
        );
    }

    #[test]
    fn briefing_select_lines_drops_overlong_sentences_without_truncating() {
        let items = inputs(&["a", "b"]);
        let long = "长".repeat(MAX_SENTENCE_CHARS + 1);
        let at_limit = "好".repeat(MAX_SENTENCE_CHARS);
        let replies = reply_items(&[("a", &long), ("b", &at_limit)]);
        let lines = select_lines(replies, &items);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].id, "b");
        assert_eq!(lines[0].sentence.chars().count(), MAX_SENTENCE_CHARS);
    }

    #[test]
    fn briefing_select_lines_caps_non_world_at_ten_keeping_importance_order() {
        let ids: Vec<String> = (0..15).map(|i| format!("i{i}")).collect();
        let items: Vec<BriefingItemInput> = ids.iter().map(|id| input(id)).collect();
        let replies: Vec<ModelReplyItem> = ids
            .iter()
            .map(|id| ModelReplyItem {
                id: id.clone(),
                sentence: "一条。".into(),
            })
            .collect();
        let lines = select_lines(replies, &items);
        assert_eq!(lines.len(), MAX_OTHER_ITEMS);
        assert_eq!(lines[0].id, "i0");
        assert_eq!(lines[9].id, "i9");
    }

    // ---- enforce_limits ------------------------------------------------------

    #[test]
    fn briefing_limits_world_sentences_capped_at_30_others_at_50() {
        let world_over = "界".repeat(MAX_WORLD_SENTENCE_CHARS + 1);
        let world_at = "闻".repeat(MAX_WORLD_SENTENCE_CHARS);
        let other_over = "普".repeat(MAX_SENTENCE_CHARS + 1);
        let other_at = "通".repeat(MAX_SENTENCE_CHARS);
        let lines = vec![
            line("w1", &world_over, Some("world")),
            line("w2", &world_at, Some("world")),
            line("o1", &other_over, None),
            line("o2", &other_at, Some("tech")),
        ];
        let kept = enforce_limits(lines);
        let ids: Vec<&str> = kept.iter().map(|l| l.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["w2", "o2"],
            "over-long lines dropped whole, never truncated"
        );
        assert_eq!(kept[0].sentence.chars().count(), MAX_WORLD_SENTENCE_CHARS);
        assert_eq!(kept[1].sentence.chars().count(), MAX_SENTENCE_CHARS);
    }

    #[test]
    fn briefing_limits_world_and_other_each_capped_at_ten_total_twenty() {
        let mut lines = Vec::new();
        for i in 0..12 {
            lines.push(line(&format!("w{i}"), "世。", Some("world")));
        }
        for i in 0..12 {
            lines.push(line(&format!("o{i}"), "普。", None));
        }
        let kept = enforce_limits(lines);
        assert_eq!(kept.len(), MAX_BRIEFING_ITEMS);
        assert_eq!(
            kept.iter()
                .filter(|l| l.domain.as_deref() == Some("world"))
                .count(),
            MAX_WORLD_ITEMS
        );
        assert_eq!(
            kept.iter()
                .filter(|l| l.domain.as_deref() != Some("world"))
                .count(),
            MAX_OTHER_ITEMS
        );
        // Dropped from each end: the FIRST ten of each kind survive.
        assert_eq!(kept[0].id, "w0");
        assert_eq!(kept[9].id, "w9");
        assert_eq!(kept[10].id, "o0");
        assert_eq!(kept[19].id, "o9");
    }

    #[test]
    fn briefing_limits_total_char_cap_trims_non_world_end_before_world_end() {
        // 10 world lines of 30 chars (300) + 13 non-world lines of 50 chars
        // (650) = 950 > 900: whole non-world lines must be dropped from the
        // END until ≤ 900 — the world lines must NOT be touched by the char
        // trim (the later count cap is what trims non-world down to 10).
        let world_sentence = "闻".repeat(MAX_WORLD_SENTENCE_CHARS);
        let other_sentence = "普".repeat(MAX_SENTENCE_CHARS);
        let mut lines = Vec::new();
        for i in 0..10 {
            lines.push(line(&format!("w{i}"), &world_sentence, Some("world")));
        }
        for i in 0..13 {
            lines.push(line(&format!("o{i}"), &other_sentence, None));
        }
        let kept = enforce_limits(lines);
        assert_eq!(kept.len(), MAX_BRIEFING_ITEMS);
        assert_eq!(
            kept.iter()
                .filter(|l| l.domain.as_deref() == Some("world"))
                .count(),
            MAX_WORLD_ITEMS,
            "world lines survive the 900-char trim"
        );
        let others: Vec<&str> = kept
            .iter()
            .filter(|l| l.domain.as_deref() != Some("world"))
            .map(|l| l.id.as_str())
            .collect();
        assert_eq!(
            others,
            vec!["o0", "o1", "o2", "o3", "o4", "o5", "o6", "o7", "o8", "o9"]
        );
        let total: usize = kept.iter().map(|l| l.sentence.chars().count()).sum();
        assert!(total <= MAX_TOTAL_CHARS, "total {total}");
    }

    // ---- general_lines (no-extract mode) -------------------------------------

    #[test]
    fn briefing_general_lines_follows_general_order_and_uses_one_liner_verbatim() {
        let items = vec![
            input_with("a", Some("甲的一句话。"), None),
            input_with("b", Some("乙的一句话。"), Some("world")),
            input_with("c", Some("丙的一句话。"), None),
        ];
        let general: Vec<String> = vec!["c".into(), "b".into(), "a".into()];
        let lines = general_lines(&general, &items);
        assert_eq!(
            lines,
            vec![
                line("c", "丙的一句话。", None),
                line("b", "乙的一句话。", Some("world")),
                line("a", "甲的一句话。", None),
            ]
        );
    }

    #[test]
    fn briefing_general_lines_skips_unknown_ids_missing_one_liner_and_duplicates() {
        let items = vec![
            input_with("a", Some("甲。"), None),
            input_with("b", None, None), // no one_liner -> skipped
        ];
        let general: Vec<String> = vec!["ghost".into(), "b".into(), "a".into(), "a".into()];
        let lines = general_lines(&general, &items);
        assert_eq!(lines, vec![line("a", "甲。", None)]);
    }

    #[test]
    fn briefing_general_lines_applies_the_same_limits() {
        // A world one_liner over 30 chars is dropped even in no-extract mode.
        let long_world = "界".repeat(MAX_WORLD_SENTENCE_CHARS + 1);
        let items = vec![
            input_with("w", Some(&long_world), Some("world")),
            input_with("a", Some("甲。"), None),
        ];
        let general: Vec<String> = vec!["w".into(), "a".into()];
        let lines = general_lines(&general, &items);
        assert_eq!(lines, vec![line("a", "甲。", None)]);
    }

    // ---- opening_sentence ----------------------------------------------------

    #[test]
    fn briefing_opening_sentence_formats_month_day_without_leading_zeros() {
        assert_eq!(
            opening_sentence("2026-12-04", 3).as_deref(),
            Some("12 月 4 日，今天 3 条。")
        );
        assert_eq!(
            opening_sentence("2026-01-09", 0).as_deref(),
            Some("1 月 9 日，今天 0 条。")
        );
        assert_eq!(opening_sentence("2026-13-40", 1), None);
    }

    // ---- distill driver ------------------------------------------------------

    #[tokio::test]
    async fn briefing_distill_one_model_call_and_model_id_recorded() {
        let model = StubModel::new(Ok(ok_reply(
            r#"{"items":[{"id":"b","sentence":"乙。"},{"id":"a","sentence":"甲。"}]}"#,
        )));
        let outcome = distill(&inputs(&["a", "b"]), &model).await.unwrap();
        assert_eq!(model.calls(), 1, "exactly one _a24/model/complete call");
        let DistillOutcome::Matched(d) = outcome else {
            panic!("expected Matched, got {outcome:?}");
        };
        assert_eq!(d.model_id.as_deref(), Some("test-model"));
        assert_eq!(d.lines[0].id, "b", "model's importance order is kept");
    }

    #[tokio::test]
    async fn briefing_distill_all_filtered_out_is_nothing_matched_not_an_error() {
        let model = StubModel::new(Ok(ok_reply(
            r#"{"items":[{"id":"ghost","sentence":"不存在。"}]}"#,
        )));
        let outcome = distill(&inputs(&["a"]), &model).await.unwrap();
        assert_eq!(outcome, DistillOutcome::NothingMatched);
        assert_eq!(model.calls(), 1);
    }

    #[tokio::test]
    async fn briefing_distill_invalid_json_is_bad_output_no_fallback() {
        let model = StubModel::new(Ok(ok_reply("我不是 JSON。")));
        let err = distill(&inputs(&["a"]), &model).await.unwrap_err();
        assert_eq!(err, DistillError::BadOutput);
    }

    #[tokio::test]
    async fn briefing_distill_model_failure_is_model_error() {
        let model = StubModel::new(Err(ModelFailure::Unavailable {
            retryable: true,
            cause: crate::ai::ports::UnavailableCause::NoProvider,
        }));
        let err = distill(&inputs(&["a"]), &model).await.unwrap_err();
        assert!(matches!(
            err,
            DistillError::Model(ModelFailure::Unavailable { .. })
        ));
    }
}
