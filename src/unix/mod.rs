#[allow(dead_code)]
mod render {
    use std::borrow::Cow;
    mod digest {
        include!("../shared/fence.rs");
    }
    pub(super) use digest::FenceTracker;
    include!("../shared/render.rs");
    #[cfg(test)]
    mod tests {
        use super::*;
        include!("../shared/render_tests.rs");
    }
}
mod code;
mod install;
mod mcp;
mod runner;
mod session;

use anyhow::{ensure, Result};
use clap::{Parser, Subcommand};
use runner::Job;
use std::io::{IsTerminal, Read, Write};
use tokio::signal::unix::{signal, SignalKind};
use tokio_util::sync::CancellationToken;

const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "-mac.1");

#[derive(Parser)]
#[command(name="fastsh", version=VERSION, about="Unofficial FastSh port for macOS")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Execute a /bin/sh script. Forward piped stdin by default.
    Run {
        cmd: String,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        timeout_ms: Option<u64>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        no_stdin: bool,
        /// Accepted for compatibility. No timing footer is printed.
        #[arg(short, long)]
        quiet: bool,
    },
    /// Run independent scripts in parallel in the specified directory.
    Batch {
        #[arg(required = true)]
        cmds: Vec<String>,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        timeout_ms: Option<u64>,
        #[arg(long)]
        max_concurrency: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// Serve run, run_batch and session over stdio.
    Mcp,
    /// Register this executable for one client.
    Install(install::Options),
    /// Remove this executable's matching client registration.
    Uninstall(install::Options),
    /// List declarations in explicit source files.
    Outline {
        #[arg(required = true)]
        files: Vec<String>,
        #[arg(short = 'n', long, default_value_t = 200)]
        max_lines: usize,
    },
    /// Select FILE:start-end[,start-end] or FILE#symbol.
    Slice {
        #[arg(required = true)]
        specs: Vec<String>,
        #[arg(short = 'C', long, default_value_t = 10)]
        context: usize,
        #[arg(short = 'N', long)]
        no_line_number: bool,
    },
    /// Fold repeated lines and build progress from UTF-8 stdin.
    Compact,
    /// Check command capture and exit status.
    Doctor,
}

pub fn main() -> Result<()> {
    let cli = Cli::parse();
    ensure!(
        std::env::var_os("FASTSH_ROOT").is_none(),
        "FASTSH_ROOT is unsupported on Unix; refusing to run without the requested fence"
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let code = runtime.block_on(async {
        let mut term = signal(SignalKind::terminate())?;
        let mut hup = signal(SignalKind::hangup())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        tokio::select! {
            result=execute(cli.command)=>result,
            _=term.recv()=>Ok(143),
            _=hup.recv()=>Ok(129),
            _=interrupt.recv()=>Ok(130),
        }
    });
    runtime.block_on(runner::shutdown());
    // Tokio stdin may have a blocking read outstanding when an MCP host sends SIGTERM.
    runtime.shutdown_timeout(std::time::Duration::from_millis(250));
    let code = code?;
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

async fn execute(command: Command) -> Result<i32> {
    let token = CancellationToken::new();
    match command {
        Command::Mcp => mcp::serve().await?,
        Command::Run {
            cmd,
            cwd,
            timeout_ms,
            json,
            no_stdin,
            ..
        } => {
            let job = Job {
                cmd,
                cwd,
                timeout_ms,
                env: None,
            };
            let out = runner::run(
                job,
                !no_stdin && !std::io::stdin().is_terminal(),
                token,
                4 * 1024 * 1024,
            )
            .await?;
            if json {
                println!("{}", serde_json::to_string(&out)?);
            } else {
                std::io::stdout().write_all(out.stdout.as_bytes())?;
                std::io::stdout().flush()?;
                eprint!("{}", out.stderr);
                if out.truncated {
                    eprintln!("fastsh: capture truncated");
                }
                if out.timed_out {
                    eprintln!("fastsh: timeout");
                }
            }
            return Ok(out.exit_code);
        }
        Command::Batch {
            cmds,
            cwd,
            timeout_ms,
            max_concurrency,
            json,
        } => {
            let jobs = cmds
                .into_iter()
                .map(|cmd| Job {
                    cmd,
                    cwd: cwd.clone(),
                    timeout_ms,
                    env: None,
                })
                .collect();
            let results = runner::batch(jobs, max_concurrency, token).await?;
            if json {
                println!("{}", serde_json::json!({"results":results}));
            } else {
                for (i, r) in results.iter().enumerate() {
                    println!("#{} {}", i + 1, r.text(false));
                }
            }
            return Ok(i32::from(results.iter().any(|r| r.exit_code != 0)));
        }
        Command::Install(opts) => install::apply(opts, true)?,
        Command::Uninstall(opts) => install::apply(opts, false)?,
        Command::Outline { files, max_lines } => code::outline(files, max_lines)?,
        Command::Slice {
            specs,
            context,
            no_line_number,
        } => code::slice(specs, context, !no_line_number)?,
        Command::Compact => {
            let mut text = String::new();
            std::io::stdin()
                .take(4 * 1024 * 1024 + 1)
                .read_to_string(&mut text)?;
            ensure!(text.len() <= 4 * 1024 * 1024, "compact input exceeds 4 MiB");
            print!("{}", render::fold_compact(&text));
        }
        Command::Doctor => {
            let job = Job {
                cmd: "printf ok; printf err >&2; exit 7".into(),
                timeout_ms: Some(5000),
                ..Default::default()
            };
            let out = runner::run(job, false, token, 1024).await?;
            ensure!(
                out.stdout == "ok" && out.stderr == "err" && out.exit_code == 7,
                "runner self-test failed"
            );
            println!(
                "fastsh-mac {VERSION} {} {} /bin/sh capture and exit status OK",
                std::env::consts::OS,
                std::env::consts::ARCH
            );
        }
    }
    Ok(0)
}
