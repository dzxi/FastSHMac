//! Every command owns a fresh process group. No process-wide cwd or env changes.
use anyhow::{ensure, Context, Result};
use futures::{stream, StreamExt};
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;
use std::{
    collections::BTreeMap,
    os::unix::process::ExitStatusExt,
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, ChildStdin, Command},
    sync::Notify,
    time::{sleep, timeout},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

// A single CLI invocation or MCP server owns these monitors. Give them a
// chance to reap their direct children even when the caller disappears.
static MONITORS: LazyLock<TaskTracker> = LazyLock::new(TaskTracker::new);
static SHUTDOWN: LazyLock<CancellationToken> = LazyLock::new(CancellationToken::new);

pub async fn shutdown() {
    SHUTDOWN.cancel();
    MONITORS.close();
    let _ = timeout(Duration::from_secs(2), MONITORS.wait()).await;
}

pub type Env = BTreeMap<String, String>;

#[derive(Default, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Job {
    pub cmd: String,
    pub cwd: Option<String>,
    pub timeout_ms: Option<u64>,
    /// Additional environment variables for this command only.
    pub env: Option<Env>,
}

#[derive(Default)]
pub struct Capture {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
    pub exit: Option<i32>,
    pub timed_out: bool,
}
#[derive(Default)]
pub struct Buffer {
    pub data: Mutex<Capture>,
    pub changed: Notify,
}

#[derive(Serialize, Default)]
pub struct Output {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub timed_out: bool,
    pub truncated: bool,
    pub elapsed_ms: u128,
}

impl Output {
    fn error(err: anyhow::Error) -> Self {
        Self {
            exit_code: 125,
            stderr: format!("{err:#}"),
            ..Default::default()
        }
    }

    pub fn text(&self, compact: bool) -> String {
        let fold = |s: &str| {
            if compact {
                super::render::fold_compact(s)
            } else {
                s.to_owned()
            }
        };
        let mut text = format!(
            "[exit {}{}{}]\n{}",
            self.exit_code,
            if self.timed_out { ", timeout" } else { "" },
            if self.truncated {
                ", capture truncated"
            } else {
                ""
            },
            fold(&self.stdout)
        );
        if !self.stderr.is_empty() {
            text.push_str("\n[stderr]\n");
            text.push_str(&fold(&self.stderr));
        }
        text
    }
}

struct Group(i32);
impl Drop for Group {
    fn drop(&mut self) {
        // SAFETY: process_group(0) made this child the leader, and the kernel
        // assigned a positive PID. A negative PID targets just this group.
        unsafe {
            libc::kill(-self.0, libc::SIGKILL);
        }
    }
}

pub struct Process {
    group: Group,
    child: Child,
    pub buffer: Arc<Buffer>,
}

pub enum Input {
    Closed,
    Inherit,
    Session,
}

impl Process {
    pub fn spawn(job: &Job, input: Input) -> Result<Self> {
        ensure!(!SHUTDOWN.is_cancelled(), "runner shutting down");
        ensure!(!job.cmd.trim().is_empty(), "empty command");
        let mut cmd = Command::new("/bin/sh");
        if let Some(cwd) = &job.cwd {
            cmd.current_dir(cwd);
        }
        if let Some(env) = &job.env {
            for (key, value) in env {
                ensure!(
                    !key.is_empty() && !key.contains(['=', '\0']) && !value.contains('\0'),
                    "invalid environment"
                );
                cmd.env(key, value);
            }
        }
        // Shell functions keep pipelines, redirects and quoting in the system
        // shell. No edits to startup files and no shadowing of BSD utilities.
        let exe = std::env::current_exe()?;
        let exe = exe
            .to_str()
            .context("fastsh executable path must be UTF-8")?
            .replace('\'', "'\\''");
        let mut script = String::new();
        let disabled = std::env::var("FASTSH_NO_BUILTIN").unwrap_or_default();
        for name in ["slice", "outline", "compact"] {
            if !disabled.split(',').any(|s| s.trim() == name) {
                script.push_str(&format!("{name}() {{ '{exe}' {name} \"$@\"; }}\n"));
            }
        }
        script.push_str(&job.cmd);
        let child = cmd
            .arg("-c")
            .arg(script)
            .stdin(match input {
                Input::Closed => Stdio::null(),
                Input::Inherit => Stdio::inherit(),
                Input::Session => Stdio::piped(),
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .context("launch /bin/sh (check cwd and environment)")?;
        Ok(Self {
            group: Group(child.id().unwrap() as i32),
            child,
            buffer: Arc::default(),
        })
    }
    pub fn stdin(&mut self) -> ChildStdin {
        self.child.stdin.take().unwrap()
    }

    pub fn supervise(
        self,
        limit: usize,
        ms: Option<u64>,
        stop: CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        MONITORS.spawn(self.monitor(limit, ms, stop))
    }

    async fn monitor(mut self, limit: usize, ms: Option<u64>, stop: CancellationToken) {
        let out = self.child.stdout.take().unwrap();
        let err = self.child.stderr.take().unwrap();
        let drains = async {
            tokio::try_join!(
                drain(out, &self.buffer, false, limit),
                drain(err, &self.buffer, true, limit)
            )?;
            Ok::<_, std::io::Error>(())
        };
        tokio::pin!(drains);
        let mut finished = None;
        let mut expired = false;
        let deadline = async {
            match ms {
                Some(ms) if ms > 0 => sleep(Duration::from_millis(ms)).await,
                _ => std::future::pending().await,
            }
        };
        tokio::pin!(deadline);
        let status = loop {
            tokio::select! {
                s = self.child.wait() => break Some(s),
                _ = &mut deadline => { expired = true; break None; },
                _ = stop.cancelled() => break None,
                _ = SHUTDOWN.cancelled() => break None,
                res = &mut drains, if finished.is_none() => {
                    finished = Some(res);
                    if matches!(finished, Some(Err(_))) {break None;}
                }
            }
        };
        // Also discard helpers on successful shell exit. Escaped descendants
        // can keep a pipe open, so never rely on EOF to finish this command.
        drop(self.group);
        let code = match status {
            Some(Ok(s)) => s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(0)),
            Some(Err(_)) => 125,
            None => {
                let _ = self.child.wait().await;
                if expired {
                    124
                } else if stop.is_cancelled() {
                    130
                } else {
                    125
                }
            }
        };
        let drained = match finished {
            Some(r) => r.is_ok(),
            None => matches!(
                timeout(Duration::from_millis(150), &mut drains).await,
                Ok(Ok(()))
            ),
        };
        let mut data = self.buffer.data.lock().unwrap();
        data.exit = Some(code);
        data.timed_out = expired;
        data.truncated |= !drained;
        self.buffer.changed.notify_one();
    }
}

async fn drain(
    mut pipe: impl AsyncRead + Unpin,
    buffer: &Buffer,
    stderr: bool,
    limit: usize,
) -> std::io::Result<()> {
    let mut bytes = [0; 16384];
    loop {
        let n = pipe.read(&mut bytes).await?;
        if n == 0 {
            return Ok(());
        }
        let mut data = buffer.data.lock().unwrap();
        let dst = if stderr {
            &mut data.stderr
        } else {
            &mut data.stdout
        };
        let keep = n.min(limit.saturating_sub(dst.len()));
        dst.extend_from_slice(&bytes[..keep]);
        data.truncated |= n > keep;
        buffer.changed.notify_one();
    }
}

pub async fn run(job: Job, inherit: bool, stop: CancellationToken, limit: usize) -> Result<Output> {
    let start = Instant::now();
    ensure!(!stop.is_cancelled(), "request cancelled");
    let process = Process::spawn(
        &job,
        if inherit {
            Input::Inherit
        } else {
            Input::Closed
        },
    )?;
    let buffer = process.buffer.clone();
    let child_stop = stop.child_token();
    let _cancel_on_drop = child_stop.clone().drop_guard();
    process.supervise(limit, job.timeout_ms, child_stop).await?;
    let data = buffer.data.lock().unwrap();
    Ok(Output {
        stdout: String::from_utf8_lossy(&data.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&data.stderr).into_owned(),
        exit_code: data.exit.unwrap(),
        truncated: data.truncated,
        timed_out: data.timed_out,
        elapsed_ms: start.elapsed().as_millis(),
    })
}

pub async fn batch(
    jobs: Vec<Job>,
    concurrency: Option<usize>,
    stop: CancellationToken,
) -> Result<Vec<Output>> {
    ensure!((1..=64).contains(&jobs.len()), "expected 1 to 64 jobs");
    let n = concurrency.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map_or(2, usize::from)
            .min(32)
    });
    ensure!((1..=32).contains(&n), "max_concurrency must be 1 to 32");
    let limit = (8 * 1024 * 1024 / jobs.len()).min(1024 * 1024);
    let mut results = stream::iter(jobs.into_iter().enumerate())
        .map(|(i, job)| {
            let token = stop.clone();
            async move {
                (
                    i,
                    run(job, false, token, limit)
                        .await
                        .unwrap_or_else(Output::error),
                )
            }
        })
        .buffer_unordered(n)
        .collect::<Vec<_>>()
        .await;
    results.sort_unstable_by_key(|(i, _)| *i);
    Ok(results.into_iter().map(|(_, o)| o).collect())
}
