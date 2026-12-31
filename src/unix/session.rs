use super::runner::{Buffer, Env, Input, Job, Process};
use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{io::AsyncWriteExt, process::ChildStdin, time::timeout};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Start,
    Read,
    Write,
    List,
    Kill,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Args {
    action: Action,
    id: Option<String>,
    cmd: Option<String>,
    cwd: Option<String>,
    env: Option<Env>,
    /// Exact input including any newline.
    input: Option<String>,
    /// Wait for output if empty (milliseconds).
    wait_ms: Option<u64>,
    /// Only "@exit" is supported. Wait up to timeout_ms, then return the current state.
    wait_for: Option<String>,
    timeout_ms: Option<u64>,
    pub max_output_bytes: Option<usize>,
}

struct Session {
    stop: CancellationToken,
    buffer: Arc<Buffer>,
    consumer: tokio::sync::Mutex<Option<ChildStdin>>,
}
impl Drop for Session {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}
#[derive(Default)]
pub struct Sessions {
    next: AtomicU64,
    live: Mutex<BTreeMap<String, Arc<Session>>>,
}

impl Sessions {
    pub async fn call(&self, args: Args, cancel: CancellationToken) -> Result<String> {
        use Action::*;
        ensure!(
            args.wait_for.as_deref().is_none_or(|w| w == "@exit"),
            "only wait_for=@exit is supported"
        );
        let until_exit = args.wait_for.is_some();
        let wait = if until_exit {
            args.timeout_ms.unwrap_or(10000)
        } else {
            args.wait_ms.unwrap_or(0)
        };
        let wait = Duration::from_millis(wait.min(170000));
        let (id, session) = {
            let mut all = self.live.lock().unwrap();
            match args.action {
                List => {
                    return Ok(if all.is_empty() {
                        "no sessions".into()
                    } else {
                        all.iter()
                            .map(|(id, s)| {
                                let status = s.buffer.data.lock().unwrap().exit;
                                format!(
                                    "{id}: {}",
                                    status.map_or("running".to_string(), |c| format!("exit {c}"))
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                }
                Start => {
                    ensure!(
                        all.len() < 16,
                        "session limit reached; kill a session first"
                    );
                    let job = Job {
                        cmd: args.cmd.context("start requires cmd")?,
                        cwd: args.cwd,
                        env: args.env,
                        timeout_ms: None,
                    };
                    let mut process = Process::spawn(&job, Input::Session)?;
                    let session = Arc::new(Session {
                        stop: CancellationToken::new(),
                        buffer: process.buffer.clone(),
                        consumer: tokio::sync::Mutex::new(Some(process.stdin())),
                    });
                    tokio::spawn(process.monitor(512 * 1024, None, session.stop.clone()));
                    let id = format!("s{}", self.next.fetch_add(1, Ordering::Relaxed) + 1);
                    all.insert(id.clone(), session.clone());
                    (id, session)
                }
                Kill => {
                    let id = args.id.context("kill requires id")?;
                    let session = all.remove(&id).context("unknown session")?;
                    session.stop.cancel();
                    (id, session)
                }
                _ => {
                    let id = args.id.context("session id required")?;
                    let session = all.get(&id).context("unknown session")?.clone();
                    (id, session)
                }
            }
        };
        if matches!(args.action, Kill) {
            session.wait(true, Duration::from_secs(2)).await;
            return Ok(format!("session {id} removed"));
        }
        let consume = async {
            let mut consumer = session.consumer.lock().await;
            if matches!(args.action, Write) {
                let input = args.input.context("write requires input")?;
                // A partial/cancelled write invalidates stdin. Do not append another
                // command to an unknown prefix.
                let mut stdin = consumer.take().context("session stdin closed")?;
                timeout(Duration::from_secs(2), stdin.write_all(input.as_bytes()))
                    .await
                    .context("write stalled; stdin closed")??;
                *consumer = Some(stdin);
            }
            session.wait(until_exit, wait).await;
            let mut data = session.buffer.data.lock().unwrap();
            let status = data.exit.map_or("running".into(), |n| format!("exit {n}"));
            let mut text = format!(
                "session {id} [{status}{}]\n{}",
                if data.truncated {
                    ", capture truncated"
                } else {
                    ""
                },
                String::from_utf8_lossy(&data.stdout)
            );
            if !data.stderr.is_empty() {
                text.push_str("\n[stderr]\n");
                text.push_str(&String::from_utf8_lossy(&data.stderr));
            }
            data.stdout.clear();
            data.stderr.clear();
            data.truncated = false;
            Ok(text)
        };
        tokio::select! {
            biased;
            _=cancel.cancelled()=>{
                if matches!(args.action,Start) {self.live.lock().unwrap().remove(&id);}
                bail!("request cancelled")
            },
            _=session.stop.cancelled()=>bail!("session removed"),
            answer=consume=>answer,
        }
    }
}

impl Session {
    async fn wait(&self, until_exit: bool, duration: Duration) {
        let _ = timeout(duration, async {
            loop {
                {
                    let data = self.buffer.data.lock().unwrap();
                    if data.exit.is_some()
                        || (!until_exit && (!data.stdout.is_empty() || !data.stderr.is_empty()))
                    {
                        break;
                    }
                }
                self.buffer.changed.notified().await;
            }
        })
        .await;
    }
}
