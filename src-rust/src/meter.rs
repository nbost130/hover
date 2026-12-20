//! A local usage log: one JSON line per paid call or voice session in
//! `usage.jsonl`. It holds counts only, never prompts, replies, addresses or
//! keys. It is separate from the store's `usage` table on purpose: that table
//! feeds the daily Decision 2 budget, and these figures must not spend it.
//! Nothing is written until `enable` runs, so tests and tools leave no file.
use serde_json::{json, Value};
use std::{
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::Instant,
};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

static LOG: OnceLock<Mutex<PathBuf>> = OnceLock::new();

pub fn enable(dir: &Path) {
    let _ = LOG.set(Mutex::new(dir.join("usage.jsonl")));
}

/// Metering must never fail or delay a task, so a write error is dropped.
pub fn record(service: &str, fields: Value) {
    if let Some(path) = LOG.get().and_then(|log| log.lock().ok()) {
        let _ = append(&path, service, fields);
    }
}

fn append(path: &Path, service: &str, fields: Value) -> std::io::Result<()> {
    let at = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_default();
    let mut line = json!({"at":at,"service":service});
    if let (Some(line), Value::Object(fields)) = (line.as_object_mut(), fields) {
        line.extend(fields);
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)?
        .write_all(format!("{line}\n").as_bytes())
}

/// Token counts from a Claude CLI result. `api_usd` is what the same call
/// would cost on the API. A subscription is not billed for it.
pub fn claude(result: &Value) -> Value {
    let count = |name: &str| result["usage"][name].as_u64().unwrap_or(0);
    json!({
        "input":count("input_tokens"),
        "cache_write":count("cache_creation_input_tokens"),
        "cache_read":count("cache_read_input_tokens"),
        "output":count("output_tokens"),
        "api_usd":result["total_cost_usd"].as_f64(),
    })
}

/// Credits for one Firecrawl reply, or `None` when the reply is only a status
/// check or another page of a crawl that has already been counted.
pub fn firecrawl(op: &str, reply: &Value) -> Option<Value> {
    let name = op.split(['/', '?']).next().unwrap_or(op);
    if name == "crawl" && (op.contains('?') || reply["status"] != "completed") {
        return None;
    }
    Some(json!({"op":name,"credits":reply["creditsUsed"].as_u64()}))
}

/// Records the length of a connected voice session when it is dropped, which
/// covers hang-up, errors, timeouts and quitting the app.
pub struct Session {
    service: &'static str,
    started: Instant,
}
impl Session {
    pub fn start(service: &'static str) -> Self {
        Self {
            service,
            started: Instant::now(),
        }
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        record(
            "voice",
            json!({"provider":self.service,"seconds":self.started.elapsed().as_secs()}),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_results_keep_counts_and_drop_the_reply() {
        let v = claude(
            &json!({"result":"private reply","total_cost_usd":0.0125,"usage":{
            "input_tokens":2,"cache_creation_input_tokens":3109,"cache_read_input_tokens":649,"output_tokens":4}}),
        );
        assert_eq!(
            v,
            json!({"input":2,"cache_write":3109,"cache_read":649,"output":4,"api_usd":0.0125})
        );
    }

    #[test]
    fn a_crawl_is_counted_once_and_unreported_credits_stay_unknown() {
        let done = json!({"status":"completed","creditsUsed":7});
        assert_eq!(firecrawl("crawl", &json!({"id":"a"})), None);
        assert_eq!(
            firecrawl("crawl/a", &json!({"status":"scraping","creditsUsed":3})),
            None
        );
        assert_eq!(
            firecrawl("crawl/a", &done),
            Some(json!({"op":"crawl","credits":7}))
        );
        assert_eq!(firecrawl("crawl/a?skip=5", &done), None);
        assert_eq!(
            firecrawl("search", &json!({"creditsUsed":2})),
            Some(json!({"op":"search","credits":2}))
        );
        assert_eq!(
            firecrawl("scrape", &json!({"data":{}})),
            Some(json!({"op":"scrape","credits":null}))
        );
    }

    #[test]
    fn lines_append_and_the_file_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.jsonl");
        append(&path, "voice", json!({"seconds":12})).unwrap();
        append(&path, "firecrawl", json!({"credits":2})).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let rows: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["service"], "voice");
        assert_eq!(rows[0]["seconds"], 12);
        assert!(rows[1]["at"].as_str().unwrap().ends_with('Z'));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}
