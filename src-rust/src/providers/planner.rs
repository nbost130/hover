//! Only the incremental planner shares a CLI. The task-local slot belongs
//! to one agent loop, never the whole application or a voice conversation.
use super::*;
use std::{cell::RefCell, future::Future};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, ChildStdout},
};
const MAX_TURNS: usize = 6;

tokio::task_local! {
    static SLOT: RefCell<Option<Worker>>;
}

pub(crate) async fn scope<F: Future>(work: F) -> F::Output {
    SLOT.scope(RefCell::new(None), work).await
}
pub(super) fn active() -> bool {
    SLOT.try_with(|_| ()).is_ok()
}
pub(super) fn reset() {
    let _ = SLOT.try_with(|slot| slot.take());
}
pub(super) fn save(worker: Option<Worker>) {
    SLOT.with(|slot| slot.replace(worker));
}

pub(super) struct Worker {
    child: Child,
    reader: BufReader<ChildStdout>,
    _dir: tempfile::TempDir,
    window: WindowInfo,
    turns: usize,
    cost: f64,
}

impl Worker {
    fn reusable(&mut self, window: &WindowInfo) -> Result<bool> {
        Ok(self.window == *window && self.turns < MAX_TURNS && self.child.try_wait()?.is_none())
    }
    fn start(mut cmd: Command, p: &Prefs, window: &WindowInfo) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        claude_command(&mut cmd, p, true);
        let mut child = cmd.current_dir(dir.path()).kill_on_drop(true).spawn()?;
        let reader = BufReader::new(child.stdout.take().context("Missing CLI output")?);
        Ok(Self {
            child,
            reader,
            _dir: dir,
            window: window.clone(),
            turns: 0,
            cost: 0.,
        })
    }

    async fn turn(&mut self, text: &str) -> Result<Value> {
        let input = json!({"type":"user","message":{"role":"user","content":text}});
        let stdin = self.child.stdin.as_mut().context("Missing CLI input")?;
        stdin.write_all(format!("{input}\n").as_bytes()).await?;
        stdin.flush().await?;
        let mut bytes = Vec::new();
        let mut remaining = 4_194_304u64;
        loop {
            bytes.clear();
            let n = (&mut self.reader)
                .take(remaining + 1)
                .read_until(b'\n', &mut bytes)
                .await?;
            ensure!(n > 0, "Claude stream closed");
            ensure!(n as u64 <= remaining, "CLI response is too large");
            remaining -= n as u64;
            let mut event: Value =
                serde_json::from_slice(&bytes).context("Invalid Claude stream")?;
            if event["type"] == "result" {
                // Token counts are per turn, but cost accumulates for the process.
                if let Some(total) = event["total_cost_usd"].as_f64() {
                    event["total_cost_usd"] = json!((total - self.cost).max(0.));
                    self.cost = total;
                }
                self.turns += 1;
                return Ok(event);
            }
        }
    }
}

pub(super) async fn request(
    k: &Keys,
    p: &Prefs,
    window: &WindowInfo,
    text: &str,
) -> (Option<Worker>, Result<String>) {
    // Taking ownership before any await means a cancelled or losing planner
    // cannot leave a pending reply for a later turn. The run pins prefs/keys.
    let previous = SLOT.with(RefCell::take);
    let attempt = async {
        let account = accounts::Account::from_prefs("claude", p)?;
        account.authorize(k).await?;
        let mut worker = reuse_or_start(previous, window, || {
            Worker::start(account.command(k)?, p, window)
        })?;
        let event = worker.turn(text).await?;
        Ok::<_, anyhow::Error>((worker, event))
    };
    match timeout(Duration::from_secs(90), attempt).await {
        Ok(Ok((worker, event))) => (Some(worker), claude_answer(&event)),
        Ok(Err(e)) => {
            accounts::clear_auth_cache();
            (None, Err(e))
        }
        Err(_) => (None, Err(anyhow::anyhow!("Claude planner timed out"))),
    }
}

fn reuse_or_start(
    previous: Option<Worker>,
    window: &WindowInfo,
    start: impl FnOnce() -> Result<Worker>,
) -> Result<Worker> {
    if let Some(mut worker) = previous {
        if worker.reusable(window)? {
            return Ok(worker);
        }
    }
    start()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn fixture(window: &WindowInfo, script: &str) -> Worker {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        Worker::start(cmd, &Prefs::default(), window).unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stream_isolated_by_run_window_and_turn_limit() {
        let window = WindowInfo {
            id: 1,
            pid: 2,
            ..Default::default()
        };
        let script = r#"n=0
        while read -r line; do
            n=$((n+1))
            echo '{"type":"system"}'
            printf '{"type":"result","result":"ok","total_cost_usd":%s}\n' "$n"
        done"#;
        scope(async {
            let mut worker = fixture(&window, script);
            for _ in 0..MAX_TURNS {
                assert!(worker.reusable(&window).unwrap());
                assert!(!worker
                    .reusable(&WindowInfo {
                        id: 3,
                        ..window.clone()
                    })
                    .unwrap());
                let result = worker.turn("hello").await.unwrap();
                assert_eq!(result["result"], "ok");
                assert_eq!(result["total_cost_usd"], 1.);
            }
            assert!(!worker.reusable(&window).unwrap());
            save(Some(worker));
            scope(async {
                assert!(SLOT.with(|s| s.borrow().is_none()));
            })
            .await;
            reset();
            assert!(SLOT.with(|s| s.borrow().is_none()));
        })
        .await;
        assert!(!active());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exited_worker_is_replaced_and_cancelled_reply_cannot_be_reused() {
        let window = WindowInfo::default();
        let mut dead = fixture(&window, "exit 0");
        dead.child.wait().await.unwrap();
        let worker = reuse_or_start(Some(dead), &window, || {
            Ok(fixture(&window, "read -r first; read -r second"))
        })
        .unwrap();
        let dir = worker._dir.path().to_owned();
        scope(async {
            save(Some(worker));
            let pending = async {
                let mut w = SLOT.with(RefCell::take).unwrap();
                w.turn("one").await.unwrap();
                save(Some(w));
            };
            assert!(timeout(Duration::from_millis(50), pending).await.is_err());
            assert!(SLOT.with(|s| s.borrow().is_none()));
            assert!(!dir.exists());
        })
        .await;
    }
    #[tokio::test]
    #[ignore = "Uses the signed-in Claude subscription with synthetic controls only"]
    async fn benchmark_claude_planner() -> Result<()> {
        let k = Keys::default();
        let p = Prefs {
            vessel: Vessel::Claude,
            ..Prefs::default()
        };
        let http = crate::settings::http();
        accounts::Account::from_prefs("claude", &p)?
            .authorize(&k)
            .await?;
        let planning = PlanningContext::default();
        let mut history = vec![];
        let mut times = [Vec::new(), Vec::new()];
        let mut correct = [0; 2];
        let mut reused = 0;
        let mut retries = 0;
        let goal = BENCH_GOAL;
        scope(async {
            for turn in 0..6 {
                let index = (turn * 53 + 12) % 160;
                let f = benchmark_frame(turn, index)?;
                // Alternate which transport goes first for each identical screen.
                for mode in [turn % 2, 1 - turn % 2] {
                    let start = Instant::now();
                    let mv = if mode == 1 {
                        next_step(&http, &k, &p, goal, &history, Some(&f), &planning).await?
                    } else {
                        let prompt = next_step_prompt(goal, &history, f.summary(), &planning);
                        let raw = generate(&http, &k, &p, &prompt, None, true).await?;
                        serde_json::from_value(object(&raw)?)?
                    };
                    let ms = start.elapsed().as_millis();
                    if mode == 1 {
                        let turns = SLOT.with(|s| s.borrow().as_ref().map(|w| w.turns));
                        reused += usize::from(turns.is_some_and(|n| n > 1));
                        retries += usize::from(turns.is_none());
                    }
                    let ok = matches!(mv,AgentMove::Click{target:Some(id),double:false,..} if id==f.targets[index].id);
                    correct[mode] += usize::from(ok);
                    times[mode].push(ms);
                    println!("mode={mode} turn={turn} ms={ms} correct={ok}");
                }
                history.push(format!("Sent once: Click Stage {}. Control changed.",turn+1));
            }
            Ok::<_,anyhow::Error>(())
        }).await?;
        println!("fresh then persistent: correct={correct:?} times={times:?} reused={reused} retries={retries}");
        assert!(reused > 0);
        assert_eq!(correct, [6, 6]);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "uses Claude and Codex subscriptions on synthetic controls"]
    async fn benchmark_subscription_routes() -> Result<()> {
        let p = Prefs {
            vessel: Vessel::Claude,
            claude_model: "sonnet".into(),
            subscription_routing: true,
            ..Default::default()
        };
        let sol = p
            .routed_codex(crate::settings::CodexPreset::SolFast)
            .unwrap();
        let http = crate::settings::http();
        let keys = Keys::default();
        let mut history = vec![];
        let mut correct = [0; 2];
        for turn in 0..6 {
            let index = (turn * 53 + 12) % 160;
            let f = benchmark_frame(turn, index)?;
            for mode in [turn % 2, 1 - turn % 2] {
                let prefs = [&p, &sol][mode];
                let start = Instant::now();
                let mv = timeout(
                    Duration::from_secs(18),
                    next_step(
                        &http,
                        &keys,
                        prefs,
                        BENCH_GOAL,
                        &history,
                        Some(&f),
                        &PlanningContext::default(),
                    ),
                )
                .await;
                let mv = match mv {
                    Ok(Ok(mv)) => mv,
                    other => {
                        let reason = if other.is_err() {
                            "timeout"
                        } else {
                            "unusable reply"
                        };
                        println!(
                            "{} turn={turn} ms={} correct=false {reason}",
                            prefs.executor(),
                            start.elapsed().as_millis()
                        );
                        continue;
                    }
                };
                let ok = matches!(mv,AgentMove::Click{target:Some(id),double:false,..} if id==f.targets[index].id);
                println!(
                    "{} turn={turn} ms={} correct={ok}",
                    prefs.executor(),
                    start.elapsed().as_millis()
                );
                correct[mode] += usize::from(ok);
            }
            history.push(format!(
                "Sent once: Click Stage {}. Control changed.",
                turn + 1
            ));
        }
        assert_eq!(correct, [6, 6]);
        Ok(())
    }
    const BENCH_GOAL: &str =
        "Click Stage 1 then Stage 2 then Stage 3 then Stage 4 then Stage 5 then Stage 6 in order.";

    #[tokio::test]
    #[ignore = "live grant-only keys, $1/provider maximum, enables successful accounts"]
    async fn benchmark_credit_routes() -> Result<()> {
        use super::credits::Route;
        let http = crate::settings::http();
        let mut passed = 0;
        let only = std::env::var("HOVER_BENCH_PROVIDER").ok();
        for route in [Route::Interactive, Route::Desktop] {
            let name = route.name();
            if only.as_deref().is_some_and(|selected| selected != name) {
                continue;
            }
            if let Some(path) = std::env::var_os(format!("HOVER_{name}_KEY_FILE")) {
                let key = std::fs::read_to_string(path)?;
                Keys::save_credit_key(name, key.trim())?;
            }
            let keys = Keys::credit_keys();
            if !keys.present(name) {
                println!("{name}: no saved key");
                continue;
            }
            route.setup()?;
            let mut history = vec![];
            let mut times = vec![];
            let goal = BENCH_GOAL;
            for turn in 0..6 {
                let index = (turn * 53 + 12) % 160;
                let f = benchmark_frame(turn, index)?;
                let prompt =
                    next_step_prompt(goal, &history, f.summary(), &PlanningContext::default());
                let start = Instant::now();
                let raw = match crate::trace::labelled(
                    "next step",
                    route.call(&http, &keys, &prompt, None, true, true),
                )
                .await
                {
                    Ok(raw) => raw,
                    Err(e) => {
                        println!("{name} failed: {e}");
                        break;
                    }
                };
                let ms = start.elapsed().as_millis();
                let mv = object(&raw)
                    .ok()
                    .and_then(|v| serde_json::from_value::<AgentMove>(v).ok());
                let ok = matches!(&mv,Some(AgentMove::Click{target:Some(id),double:false,..}) if id==&f.targets[index].id);
                println!("{name} turn={turn} ms={ms} correct={ok}");
                if !ok {
                    println!(
                        "Failure category: {}",
                        match mv {
                            None if object(&raw).is_err() => "invalid JSON",
                            None => "invalid action schema",
                            Some(AgentMove::Click { target: None, .. }) => "missing target",
                            Some(AgentMove::Click { .. }) => "wrong target or click count",
                            Some(_) => "unexpected action",
                        }
                    );
                    break;
                }
                times.push(ms);
                history.push(format!(
                    "Sent once: Click Stage {}. Control changed.",
                    turn + 1
                ));
            }
            if times.len() == 6 {
                route.approve(&keys)?;
                passed += 1;
            }
        }
        ensure!(
            passed == if only.is_some() { 1 } else { 2 },
            "Some API routes remain unverified"
        );
        Ok(())
    }

    fn benchmark_frame(turn: usize, index: usize) -> Result<Frame> {
        let mut f = Frame {
            window: WindowInfo {
                pid: 1,
                id: 7,
                app: "Reports".into(),
                title: "Dashboard".into(),
                bounds: Rect {
                    x: 0.,
                    y: 0.,
                    w: 1200.,
                    h: 800.,
                },
            },
            ..Default::default()
        };
        for i in 0..160 {
            f.targets.push(Target {
                label: if i == index {
                    format!("Stage {}", turn + 1)
                } else {
                    format!("Report {i}")
                },
                role: "button".into(),
                context: "Report tools".into(),
                rect: Rect {
                    x: (i % 10) as f64 * 100.,
                    y: (i / 10) as f64 * 40.,
                    w: 80.,
                    h: 24.,
                },
                ..Default::default()
            });
        }
        f.index()?;
        Ok(f)
    }
}
