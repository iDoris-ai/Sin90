//! Read the blog's daily issue through a kernel-provided client. The blog
//! already selects by date. Its `general` list does not opt the caller out
//! of distillation.

use std::future::Future;
use std::pin::Pin;

use serde::Deserialize;
use serde_json::json;

use super::briefing::{BriefingItemInput, Confidence, MAX_REQUEST_ITEMS};

const FEED_URL: &str = "https://blog.mushroom.cv/api/mcp";

pub trait FeedClient: Send + Sync {
    fn post_json(
        &self,
        url: &'static str,
        body: String,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + '_>>;
}

pub struct FetchedBriefing {
    pub items: Vec<BriefingItemInput>,
    pub missing: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct DailyBriefing {
    #[serde(default)]
    items: Vec<BriefingItem>,
    /// Blog `missing[]`. Each entry is `{domain}` or, in older payloads, a bare name.
    /// Only shown in the progress; read leniently so a malformed list never
    /// fails the briefing itself.
    missing: Option<Vec<serde_json::Value>>,
}

/// One entry from `get_daily_briefing`. Extra keys are ignored.
#[derive(Debug, Deserialize)]
struct BriefingItem {
    #[serde(default)]
    id: String,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    one_liner: Option<String>,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    source_url: String,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    confidence: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RpcEnvelope {
    result: Option<RpcResult>,
}

#[derive(Debug, Deserialize)]
struct RpcResult {
    #[serde(default, rename = "isError")]
    is_error: bool,
    #[serde(default)]
    content: Vec<RpcContent>,
}

#[derive(Debug, Deserialize)]
struct RpcContent {
    text: String,
}

fn missing_domains(entries: Option<Vec<serde_json::Value>>) -> Vec<String> {
    entries
        .unwrap_or_default()
        .iter()
        .filter_map(|entry| match entry {
            serde_json::Value::String(name) => Some(name.as_str()),
            serde_json::Value::Object(map) => map.get("domain").and_then(|domain| domain.as_str()),
            _ => None,
        })
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

pub async fn fetch_items(client: &dyn FeedClient, date: &str) -> Result<FetchedBriefing, String> {
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "get_daily_briefing",
            "arguments": { "date": date }
        }
    });
    let body = client.post_json(FEED_URL, request.to_string()).await?;
    parse_issue(&body)
}

fn parse_issue(body: &str) -> Result<FetchedBriefing, String> {
    let envelope: RpcEnvelope =
        serde_json::from_str(body).map_err(|_| "feed response was not JSON".to_owned())?;
    let Some(result) = envelope.result else {
        return Err("feed response had no text".to_owned());
    };
    // A tool error means the blog could not serve this issue (its window has
    // not closed yet, or the date is invalid). That is not an empty day.
    if result.is_error {
        return Err("the blog has no finished briefing for this date yet".to_owned());
    }
    let text = result
        .content
        .into_iter()
        .next()
        .map(|content| content.text)
        .ok_or_else(|| "feed response had no text".to_owned())?;
    let briefing: DailyBriefing =
        serde_json::from_str(&text).map_err(|_| "feed text was not a daily briefing".to_owned())?;
    let missing = missing_domains(briefing.missing);
    Ok(FetchedBriefing {
        items: select_items(briefing.items),
        missing,
    })
}

fn select_items(items: Vec<BriefingItem>) -> Vec<BriefingItemInput> {
    let mut seen = std::collections::HashSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(item.id.clone()))
        .filter_map(to_item)
        .take(MAX_REQUEST_ITEMS)
        .collect()
}

fn to_item(item: BriefingItem) -> Option<BriefingItemInput> {
    if item.id.is_empty() || item.title.is_empty() || !is_http_url(&item.source_url) {
        return None;
    }
    Some(BriefingItemInput {
        id: item.id,
        title: item.title,
        description: Some(item.detail.unwrap_or_default()),
        tags: item.tags.unwrap_or_default(),
        url: item.source_url,
        one_liner: item.one_liner,
        domain: item.domain,
        confidence: item.confidence.as_deref().and_then(Confidence::parse),
    })
}

fn is_http_url(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn briefing_item(
        id: &str,
        domain: Option<&str>,
        url: &str,
        confidence: Option<&str>,
    ) -> BriefingItem {
        BriefingItem {
            id: id.to_owned(),
            domain: domain.map(str::to_owned),
            title: format!("title {id}"),
            one_liner: Some(format!("line {id}")),
            detail: Some("detail".to_owned()),
            source_url: url.to_owned(),
            tags: Some(vec!["news".to_owned()]),
            confidence: confidence.map(str::to_owned),
        }
    }

    #[test]
    fn select_keeps_blog_order_drops_bad_rows_and_stops_at_50() {
        let mut items = vec![
            briefing_item(
                "world",
                Some("world"),
                "https://example.com/world",
                Some("verified"),
            ),
            briefing_item(
                "tech",
                Some("tech"),
                "http://example.com/tech",
                Some("reported"),
            ),
            briefing_item(
                "world",
                Some("world"),
                "https://example.com/dup",
                Some("verified"),
            ),
            briefing_item(
                "ftp",
                Some("world"),
                "ftp://example.com/x",
                Some("verified"),
            ),
            briefing_item("rel", Some("world"), "/blog/rel/", Some("verified")),
        ];
        let mut empty_id = briefing_item("", Some("world"), "https://example.com/empty", None);
        empty_id.id.clear();
        empty_id.title = "empty".to_owned();
        items.push(empty_id);
        let mut empty_title =
            briefing_item("notitle", Some("world"), "https://example.com/t", None);
        empty_title.title.clear();
        items.push(empty_title);
        for n in 0..60 {
            items.push(briefing_item(
                &format!("n{n}"),
                Some("tech"),
                &format!("https://example.com/n{n}"),
                Some("verified"),
            ));
        }
        let selected = select_items(items);
        assert_eq!(selected.len(), 50);
        assert_eq!(selected[0].id, "world");
        assert_eq!(selected[0].domain.as_deref(), Some("world"));
        assert_eq!(selected[0].url, "https://example.com/world");
        assert_eq!(selected[0].confidence, Some(Confidence::Verified));
        assert_eq!(selected[0].description.as_deref(), Some("detail"));
        assert_eq!(selected[0].tags, ["news"]);
        assert_eq!(selected[0].one_liner.as_deref(), Some("line world"));
        assert_eq!(selected[1].confidence, Some(Confidence::Reported));
        assert_eq!(selected[1].id, "tech");
        assert_eq!(selected[1].url, "http://example.com/tech");
        assert!(selected
            .iter()
            .all(|item| item.id != "ftp" && item.id != "rel"));
        assert_eq!(selected.last().unwrap().id, "n47");
    }

    #[test]
    fn an_illegal_confidence_is_omitted_and_an_id_is_sent_once() {
        let mut odd = briefing_item("ok", Some("world"), "https://example.com/ok", Some("high"));
        odd.one_liner = None;
        odd.domain = None;
        odd.detail = None;
        odd.tags = None;
        let again = briefing_item(
            "ok",
            Some("world"),
            "https://example.com/again",
            Some("verified"),
        );
        let selected = select_items(vec![odd, again]);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id, "ok");
        assert!(selected[0].confidence.is_none());
        assert!(selected[0].one_liner.is_none());
        assert!(selected[0].domain.is_none());
        assert_eq!(selected[0].description.as_deref(), Some(""));
        assert!(selected[0].tags.is_empty());
    }

    #[test]
    fn a_malformed_missing_list_does_not_fail_the_briefing() {
        for (missing, expected) in [
            (json!(null), vec![]),
            (
                json!([{ "domain": 5 }, " local-llm ", 7, {"domain":" "}, {"domain":"world"}]),
                vec!["local-llm", "world"],
            ),
        ] {
            let text = json!({
                "items": [{"id":"w1","title":"标题","source_url":"https://example.com/w1"}],
                "missing": missing
            });
            let body = json!({"result":{"content":[{"text": text.to_string()}]}});
            let issue = parse_issue(&body.to_string()).unwrap();
            assert_eq!(issue.items.len(), 1);
            assert_eq!(issue.missing, expected);
        }
    }
}
