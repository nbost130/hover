//! Grant-only routing is scoped to a user run. Never touch probes, MCP,
//! background work, explicit API selections or global CLI credentials.
use super::*;
use crate::endpoint::{MESSAGES_MAX_OUTPUT, RESPONSES_MAX_OUTPUT};
use crate::settings::{data_dir, CodexPreset, Unbilled};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use sha2::{Digest, Sha256};
use std::future::Future;
use std::path::Path;
use time::OffsetDateTime;

tokio::task_local! { static ENABLED: bool; }
pub(crate) async fn scope<F: Future>(enabled: bool, work: F) -> F::Output {
    ENABLED.scope(enabled, work).await
}
pub(crate) fn route(p: &Prefs, mode: Mode, origin: Origin) -> bool {
    p.credit_routing
        && p.routes_subscriptions()
        && origin != Origin::Mcp
        && mode != Mode::Background
}
/// Why a credit call was not used. Fixed phrases only: provider error text can
/// carry account details and is never shown.
#[derive(Debug)]
struct Why(&'static str);
impl std::fmt::Display for Why {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
const NOT_VERIFIED: &str = "this API account is not verified";
fn reason(e: &anyhow::Error) -> &'static str {
    if let Some(why) = e.downcast_ref::<Why>() {
        return why.0;
    }
    if e.downcast_ref::<rusqlite::Error>().is_some() {
        return "the credit ledger is unavailable";
    }
    // Only the fixed wording of `settings::request` is matched.
    let message = e.to_string();
    let Some(rest) = message.strip_prefix("Credit API ") else {
        return "the credit route failed";
    };
    let status = rest
        .strip_prefix("returned ")
        .and_then(|s| s.split_whitespace().next());
    match status {
        Some("401" | "403") => "the API rejected the key",
        Some("402") => "the account has no credit left",
        Some("429") => "the API is rate limiting",
        Some(_) => "the API returned an error",
        None if rest == "timed out" => "the API timed out",
        None if rest == "could not connect" => "the API could not be reached",
        None => "the API reply was incomplete",
    }
}
/// The credit fallbacks of a finished run, as `route: reason` lines.
pub(crate) fn fallbacks(record: &Value) -> impl Iterator<Item = &str> {
    record["fallbacks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|line| {
            [OPENAI.label, ANTHROPIC.label]
                .iter()
                .any(|l| line.starts_with(l))
        })
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    Interactive,
    Desktop,
}
pub(super) fn active(p: &Prefs) -> Option<Route> {
    if p.local_only || !ENABLED.try_with(|v| *v).unwrap_or(false) {
        return None;
    }
    if p.vessel == Vessel::Codex && p.codex_preset == CodexPreset::SolFast {
        Some(Route::Desktop)
    } else if p.routes_subscriptions() {
        Some(Route::Interactive)
    } else {
        None
    }
}

// Integer nanodollars. Use full uncached prices even on cache hits.
// https://developers.openai.com/api/docs/models/gpt-4.1-mini
// https://platform.claude.com/docs/en/about-claude/pricing
const USD: i64 = 1_000_000_000;

/// Everything that differs between the two credit routes. Model names and
/// prices live here and nowhere else in the routing code.
struct Rate {
    provider: &'static str,
    label: &'static str,
    vessel: Vessel,
    model: &'static str,
    /// Nanodollars per token.
    input: i64,
    output: i64,
    /// The output cap the request is sent with.
    max_output: i64,
    /// Headroom required before a call: the entire context and capped output,
    /// or the fixed synthetic fixture (text only, <=64 KiB plus protocol).
    hold: i64,
    bench_hold: i64,
}
const OPENAI: Rate = Rate {
    provider: "openai",
    label: "GPT-4.1 mini · OpenAI API",
    vessel: Vessel::Openai,
    model: "gpt-4.1-mini",
    input: 400,
    output: 1600,
    max_output: RESPONSES_MAX_OUTPUT,
    hold: 500_000_000,
    bench_hold: 40_000_000,
};
const ANTHROPIC: Rate = Rate {
    provider: "anthropic",
    label: "Sonnet 4.6 · Claude API",
    vessel: Vessel::Anthropic,
    model: "claude-sonnet-4-6",
    input: 3000,
    output: 15000,
    max_output: MESSAGES_MAX_OUTPUT,
    hold: 4 * USD,
    bench_hold: 300_000_000,
};
const WINDOW: i64 = 31 * 86400;
// Generous bounds for tokens that are not in the prompt text.
const FRAMING_TOKENS: i64 = 2_000;
const IMAGE_TOKENS: i64 = 10_000;
fn ledger() -> PathBuf {
    data_dir().join("credit-routing.sqlite")
}
fn now() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}
fn open(path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(Duration::from_millis(100))?;
    Ok(db)
}
#[cfg(test)]
fn initialize(db: &Connection) -> Result<()> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS approvals(provider TEXT PRIMARY KEY, binding BLOB NOT NULL);
    CREATE TABLE IF NOT EXISTS calls(id INTEGER PRIMARY KEY, provider TEXT NOT NULL, at INTEGER NOT NULL,
    amount INTEGER NOT NULL CHECK(amount>=0), bench INTEGER NOT NULL, pending INTEGER NOT NULL);
    CREATE INDEX IF NOT EXISTS by_time ON calls(provider, at);")?;
    Ok(())
}
impl Route {
    fn rate(self) -> &'static Rate {
        match self {
            Self::Interactive => &OPENAI,
            Self::Desktop => &ANTHROPIC,
        }
    }
    pub(crate) fn name(self) -> &'static str {
        self.rate().provider
    }
    pub(super) fn label(self) -> &'static str {
        self.rate().label
    }
    /// Keeps why this route was passed over, for the run's trace.
    pub(super) fn passed_over(self, e: &anyhow::Error) {
        let why = format!("{}, using subscription", reason(e));
        crate::trace::fallback(self.label(), &why);
    }
    pub(super) fn prefs(self) -> Prefs {
        let rate = self.rate();
        let mut prefs = Prefs {
            vessel: rate.vessel,
            ..Prefs::default()
        };
        match self {
            Self::Interactive => prefs.openai_model = rate.model.into(),
            Self::Desktop => prefs.anthropic_model = rate.model.into(),
        }
        prefs
    }
    fn binding(self, k: &Keys) -> Result<Vec<u8>> {
        ensure!(
            matches!(k.sources().get(self.name()), Some(&"vault" | &"home")),
            Why("no saved key")
        );
        Ok(Sha256::digest(k.need(self.name())?.as_bytes()).to_vec())
    }
    fn price(self, usage: &Value) -> Option<i64> {
        let field = |key: &str| i64::try_from(usage[key].as_u64()?).ok();
        let mut input = field("input_tokens")?;
        let output = field("output_tokens")?;
        if self == Self::Desktop {
            for key in ["cache_read_input_tokens", "cache_creation_input_tokens"] {
                if !usage[key].is_null() {
                    input = input.checked_add(field(key)?)?;
                }
            }
        }
        if input == 0 || output == 0 {
            return None;
        }
        let rate = self.rate();
        input
            .checked_mul(rate.input)?
            .checked_add(output.checked_mul(rate.output)?)
    }
    fn hold(self, bench: bool) -> i64 {
        if bench {
            self.rate().bench_hold
        } else {
            self.rate().hold
        }
    }
    /// The most this one request can cost: a token is at least one byte of
    /// prompt, and the output is capped.
    fn ceiling(self, text: &str, image: bool, bench: bool) -> i64 {
        let rate = self.rate();
        let input = (text.len() as i64)
            .saturating_add(FRAMING_TOKENS)
            .saturating_add(if image { IMAGE_TOKENS } else { 0 });
        input
            .saturating_mul(rate.input)
            .saturating_add(rate.max_output * rate.output)
            .min(self.hold(bench))
    }
    /// Admits a call only with headroom for the full hold, and records
    /// `charge`, what stays in the ledger if nothing more is ever learned.
    fn reserve(
        self,
        db: &mut Connection,
        binding: &[u8],
        bench: bool,
        at: i64,
        charge: i64,
    ) -> Result<i64> {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !bench {
            let approved: Option<Vec<u8>> = tx
                .query_row(
                    "SELECT binding FROM approvals WHERE provider=?",
                    [self.name()],
                    |r| r.get(0),
                )
                .optional()?;
            ensure!(approved.as_deref() == Some(binding), Why(NOT_VERIFIED));
        }
        let (all, tests, recent): (i64, i64, i64) = tx.query_row(
            "SELECT coalesce(sum(amount),0),coalesce(sum(amount*bench),0),
            count(*) FILTER (WHERE pending=1 AND at>?3) FROM calls WHERE provider=?1 AND at>=?2",
            params![self.name(), at - WINDOW, at - 60],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let hold = self.hold(bench);
        ensure!(
            recent == 0,
            Why("an earlier credit call did not finish, waiting a minute")
        );
        ensure!(
            all <= 90 * USD - hold && (!bench || tests <= USD - hold),
            Why("the local credit limit is reached")
        );
        tx.execute(
            "INSERT INTO calls(provider,at,amount,bench,pending) VALUES(?,?,?,?,1)",
            params![self.name(), at, charge, bench],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(id)
    }
    pub(crate) async fn call(
        self,
        http: &Client,
        k: &Keys,
        text: &str,
        image: Option<&str>,
        structured: bool,
        bench: bool,
    ) -> Result<String> {
        ensure!(
            !bench || (cfg!(test) && text.len() <= 65536 && image.is_none()),
            "Invalid fixture"
        );
        let binding = self.binding(k)?;
        let prefs = self.prefs();
        let target = crate::endpoint::Target::new(&prefs, k)?;
        let charge = self.ceiling(text, image.is_some(), bench);
        let request = target.credit_request(http, text, image, structured);
        let (answer, amount) = self
            .metered(&ledger(), &binding, bench, charge, request)
            .await?;
        crate::meter::record(
            "credit",
            json!({"provider":self.name(),"usd":amount as f64/USD as f64,"benchmark":bench}),
        );
        answer.context(Why("the API reply was unusable"))
    }
    /// Runs one request against the ledger. Its row is written as `charge`
    /// before anything is sent, never as the hold, so a timeout, a cancel, an
    /// error or a dead process leaves that and nothing more. It only goes down
    /// when the provider reports usage or cannot have billed the request.
    /// An unsettled row stays pending, which pauses this route for a minute.
    async fn metered(
        self,
        path: &Path,
        binding: &[u8],
        bench: bool,
        charge: i64,
        request: impl Future<Output = Result<(Result<String>, Value)>>,
    ) -> Result<(Result<String>, i64)> {
        let mut db = open(path).context(Why(NOT_VERIFIED))?;
        let id = self.reserve(&mut db, binding, bench, now(), charge)?;
        drop(db);
        let (answer, usage) = match request.await {
            Ok(reply) => reply,
            Err(e) => {
                if e.is::<Unbilled>() {
                    // If this write fails the charge stays, the safe side.
                    let _ = self.settle(path, id, 0, true);
                }
                return Err(e);
            }
        };
        let amount = self
            .price(&usage)
            .context(Why("the API reported no usage"))?;
        // Record what the provider reports, even when it is more than expected.
        self.settle(path, id, amount, false)?;
        ensure!(
            amount <= self.hold(bench),
            Why("the API reported more usage than expected")
        );
        Ok((answer, amount))
    }
    fn settle(self, path: &Path, id: i64, amount: i64, pending: bool) -> Result<()> {
        ensure!(
            open(path)?.execute(
                "UPDATE calls SET amount=?,pending=? WHERE id=? AND provider=? AND pending=1",
                params![amount, pending, id, self.name()]
            )? == 1,
            "Missing reservation"
        );
        Ok(())
    }
    #[cfg(test)]
    pub(crate) fn setup(self) -> Result<()> {
        crate::settings::private_dir(&data_dir())?;
        initialize(&Connection::open(ledger())?)
    }
    #[cfg(test)]
    pub(crate) fn approve(self, k: &Keys) -> Result<()> {
        open(&ledger())?.execute(
            "INSERT OR REPLACE INTO approvals VALUES(?,?)",
            params![self.name(), self.binding(k)?],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holds_survive_reopen_and_block_overspend_until_outside_window() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("usage.sqlite");
        let mut db = Connection::open(&path)?;
        initialize(&db)?;
        let r = Route::Interactive;
        let h = r.hold(false);
        assert!(r.reserve(&mut db, b"a", false, 0, h).is_err());
        for provider in ["openai", "anthropic"] {
            db.execute("INSERT INTO approvals VALUES(?,?)", params![provider, b"a"])?;
        }
        assert!(r.reserve(&mut db, b"changed", false, 0, h).is_err());
        db.execute(
            "INSERT INTO calls(provider,at,amount,bench,pending) VALUES('openai',0,?,0,0)",
            [90 * USD - r.hold(false)],
        )?;
        r.reserve(&mut db, b"a", false, 0, h)?;
        drop(db);
        let mut db = Connection::open(path)?;
        assert!(r.reserve(&mut db, b"a", false, WINDOW, h).is_err());
        Route::Desktop.reserve(&mut db, b"a", false, 1, Route::Desktop.hold(false))?;
        r.reserve(&mut db, b"a", false, WINDOW + 1, h)?;
        Ok(())
    }
    #[test]
    fn synthetic_spend_is_limited_even_after_timeouts() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        initialize(&db)?;
        let r = Route::Desktop;
        let h = r.hold(true);
        r.reserve(&mut db, b"a", true, 0, h)?;
        assert!(r.reserve(&mut db, b"a", true, 1, h).is_err());
        r.reserve(&mut db, b"a", true, 61, h)?;
        r.reserve(&mut db, b"a", true, 122, h)?;
        assert!(r.reserve(&mut db, b"a", true, 183, h).is_err());
        Ok(())
    }
    /// A fresh approved ledger, one request through it, and the row it leaves.
    async fn row_after(
        request: impl Future<Output = Result<(Result<String>, Value)>>,
        wait: Duration,
    ) -> Result<(i64, bool)> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("usage.sqlite");
        let db = Connection::open(&path)?;
        initialize(&db)?;
        db.execute("INSERT INTO approvals VALUES('anthropic',?)", [b"a"])?;
        let route = Route::Desktop;
        let charge = route.ceiling("prompt", false, false);
        // A timeout here drops the call, as Stop and a planner deadline do.
        let _ =
            tokio::time::timeout(wait, route.metered(&path, b"a", false, charge, request)).await;
        // Reopened, as after the process exits.
        Ok(
            Connection::open(&path)?.query_row("SELECT amount,pending FROM calls", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?,
        )
    }

    #[tokio::test]
    async fn a_call_without_usage_keeps_its_ceiling_and_never_the_hold() -> Result<()> {
        type Reply = Result<(Result<String>, Value)>;
        let route = Route::Desktop;
        let ceiling = route.ceiling("prompt", false, false);
        assert!(ceiling * 20 < route.hold(false));
        let wait = Duration::from_secs(5);
        let failed = |why: &'static str| async move { Reply::Err(anyhow::anyhow!(why)) };
        let replied = |usage: Value| async move { Reply::Ok((Ok("ok".into()), usage)) };

        // May have been charged: timeout, broken reply, no usage, cancel.
        for why in ["Credit API timed out", "Credit API incomplete reply"] {
            assert_eq!(row_after(failed(why), wait).await?, (ceiling, true));
        }
        assert_eq!(row_after(replied(json!({})), wait).await?, (ceiling, true));
        let hung = std::future::pending::<Reply>();
        let cancelled = row_after(hung, Duration::from_millis(50)).await?;
        assert_eq!(cancelled, (ceiling, true));

        // Cannot have been charged: the hold goes, the pause stays.
        let refused = async {
            let marker = Unbilled("Credit API returned 429".into());
            Reply::Err(anyhow::Error::msg(marker))
        };
        assert_eq!(row_after(refused, wait).await?, (0, true));

        // Usage settles exactly, also when it is more than the hold.
        let usage = json!({"input_tokens":1000,"output_tokens":100});
        assert_eq!(row_after(replied(usage), wait).await?, (4_500_000, false));
        let usage = json!({"input_tokens":2_000_000,"output_tokens":1});
        assert!(route.price(&usage).unwrap() > route.hold(false));
        assert_eq!(
            row_after(replied(usage.clone()), wait).await?,
            (route.price(&usage).unwrap(), false)
        );
        Ok(())
    }

    #[test]
    fn the_ceiling_covers_the_worst_reply_and_stops_at_the_hold() {
        for route in [Route::Interactive, Route::Desktop] {
            let rate = route.rate();
            let text = "é".repeat(10_000);
            let worst = json!({"input_tokens":text.len(),"output_tokens":rate.max_output});
            assert!(route.ceiling(&text, false, false) >= route.price(&worst).unwrap());
            assert!(route.ceiling(&text, true, false) > route.ceiling(&text, false, false));
            let huge = "a".repeat(4_000_000);
            assert_eq!(route.ceiling(&huge, false, false), route.hold(false));
        }
    }

    #[tokio::test]
    async fn only_refused_or_undelivered_requests_are_unbilled() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let http = Client::builder().no_proxy().build()?;
        for (status, unbilled) in [(401, true), (429, true), (500, false), (529, false)] {
            let server = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let url = format!("http://{}", server.local_addr()?);
            let serve = async {
                let (mut socket, _) = server.accept().await?;
                let _ = socket.read(&mut [0; 4096]).await?;
                let reply = format!("HTTP/1.1 {status} X\r\ncontent-length: 0\r\n\r\n");
                socket.write_all(reply.as_bytes()).await?;
                anyhow::Ok(())
            };
            let (served, got) = tokio::join!(
                serve,
                crate::settings::request(http.post(url), "Credit API")
            );
            served?;
            assert_eq!(got.unwrap_err().is::<Unbilled>(), unbilled, "{status}");
        }
        // Nothing listens here, so nothing was delivered.
        let closed = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?;
        let got = crate::settings::request(http.post(format!("http://{closed}")), "Credit API");
        assert!(got.await.unwrap_err().is::<Unbilled>());
        Ok(())
    }

    #[tokio::test]
    async fn the_reason_for_a_fallback_is_kept_as_a_fixed_phrase() -> Result<()> {
        let trace = std::sync::Arc::new(crate::trace::Trace::default());
        let route = Route::Desktop;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("usage.sqlite");
        crate::trace::scope(trace.clone(), async {
            // No saved key: stops before the ledger or any request.
            let http = Client::new();
            let keys = Keys::default();
            let got = route.call(&http, &keys, "x", None, true, false);
            route.passed_over(&got.await.unwrap_err());
            let nothing = || std::future::pending::<Result<(Result<String>, Value)>>();
            // No ledger yet, then a ledger with no approval.
            let got = route.metered(&path, b"a", false, 1, nothing()).await;
            route.passed_over(&got.unwrap_err());
            let db = Connection::open(&path)?;
            initialize(&db)?;
            let got = route.metered(&path, b"a", false, 1, nothing()).await;
            route.passed_over(&got.unwrap_err());
            db.execute("INSERT INTO approvals VALUES('anthropic',?)", [b"a"])?;
            for error in [
                "Credit API timed out",
                "Credit API returned 429 Too Many Requests. Rate limited, try again later",
                "Credit API returned 400 Bad Request. org-1234 is over its balance",
                "surprise from account org-1234",
            ] {
                route.passed_over(&anyhow::anyhow!(error));
            }
            db.execute(
                "INSERT INTO calls(provider,at,amount,bench,pending) VALUES('anthropic',?,?,0,0)",
                params![now(), 90 * USD],
            )?;
            let got = route.metered(&path, b"a", false, 1, nothing()).await;
            route.passed_over(&got.unwrap_err());
            anyhow::Ok(())
        })
        .await?;
        let record = trace.summary();
        let kept: Vec<_> = fallbacks(&record).collect();
        let expected = [
            "no saved key",
            "this API account is not verified",
            "the API timed out",
            "the API is rate limiting",
            "the API returned an error",
            "the credit route failed",
            "the local credit limit is reached",
        ]
        .map(|why| format!("Sonnet 4.6 · Claude API: {why}, using subscription"));
        assert_eq!(kept, expected);
        assert!(!record.to_string().contains("org-1234"));
        Ok(())
    }

    #[test]
    fn one_table_names_and_prices_both_routes() {
        for (route, rate) in [(Route::Interactive, &OPENAI), (Route::Desktop, &ANTHROPIC)] {
            assert_eq!(route.name(), rate.provider);
            assert_eq!(route.label(), rate.label);
            assert!(route.prefs().executor().contains(rate.model));
            let usage = json!({"input_tokens":7,"output_tokens":3});
            assert_eq!(route.price(&usage), Some(7 * rate.input + 3 * rate.output));
        }
        // The values the table replaced.
        assert_eq!(OPENAI.model, "gpt-4.1-mini");
        assert_eq!(ANTHROPIC.model, "claude-sonnet-4-6");
        assert_eq!((OPENAI.input, OPENAI.output), (400, 1600));
        assert_eq!((ANTHROPIC.input, ANTHROPIC.output), (3000, 15000));
        assert_eq!((OPENAI.hold, OPENAI.bench_hold), (500_000_000, 40_000_000));
        assert_eq!(
            (ANTHROPIC.hold, ANTHROPIC.bench_hold),
            (4 * USD, 300_000_000)
        );
        // No model name or price is written a second time outside the table.
        let code = include_str!("credits.rs");
        let code = code.split("#[cfg(test)]\nmod tests").next().unwrap();
        for literal in [
            r#""gpt-4.1-mini""#,
            r#""claude-sonnet-4-6""#,
            "15000",
            "1600,",
        ] {
            assert_eq!(code.matches(literal).count(), 1, "{literal}");
        }
    }
    #[test]
    fn usage_requires_complete_positive_counts() {
        let usage = json!({"input_tokens":1000,"output_tokens":100});
        assert_eq!(Route::Interactive.price(&usage), Some(560000));
        assert_eq!(Route::Desktop.price(&usage), Some(4500000));
        for bad in [
            json!({}),
            json!({"input_tokens":0,"output_tokens":1}),
            json!({"input_tokens":i64::MAX,"output_tokens":1}),
        ] {
            assert!(Route::Desktop.price(&bad).is_none());
        }
    }
    #[tokio::test]
    async fn subscription_fallback_and_api_scope_are_separate() {
        let p = Prefs {
            vessel: Vessel::Claude,
            claude_model: "sonnet".into(),
            subscription_routing: true,
            credit_routing: true,
            ..Default::default()
        };
        assert_eq!(active(&p), None);
        assert!(!route(&p, Mode::Background, Origin::Local));
        assert!(!route(&p, Mode::Drive, Origin::Mcp));
        let sol = p.routed_codex(CodexPreset::SolFast).unwrap();
        assert!(!route(&sol, Mode::Drive, Origin::Local));
        scope(route(&p, Mode::Drive, Origin::Voice), async {
            assert_eq!(active(&p), Some(Route::Interactive));
            assert_eq!(active(&sol), Some(Route::Desktop));
            assert_eq!(
                active(&Prefs {
                    local_only: true,
                    ..p.clone()
                }),
                None
            );
            assert!(Route::Interactive.binding(&Keys::default()).is_err());
        })
        .await;
        assert_eq!(active(&p), None);
    }
}
