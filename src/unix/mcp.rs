use super::{
    render,
    runner::{self, Env, Job},
    session,
};
use anyhow::{bail, Result};
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
    schemars,
    service::RequestContext,
    tool, tool_handler, tool_router, RoleServer, ServerHandler, ServiceExt,
};
use serde::Deserialize;
use std::sync::Arc;
use tokio::sync::Semaphore;

include!("../shared/schema.rs");

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct RunArgs {
    cmd: String,
    cwd: Option<String>,
    timeout_ms: Option<u64>,
    env: Option<Env>,
    /// Fold repetitive logs and successful tests.
    compact: Option<bool>,
    max_output_bytes: Option<usize>,
}
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct RunBatchArgs {
    /// Independent shell commands. Supply either cmds or jobs.
    cmds: Option<Vec<String>>,
    /// Independent commands with optional per-command cwd, timeout_ms and env.
    jobs: Option<Vec<Job>>,
    cwd: Option<String>,
    timeout_ms: Option<u64>,
    max_concurrency: Option<usize>,
    max_output_bytes: Option<usize>,
    compact: Option<bool>,
}

#[derive(Clone)]
struct FastshMcp {
    tool_router: ToolRouter<Self>,
    sessions: Arc<session::Sessions>,
    slots: Arc<Semaphore>,
}

fn reply(result: Result<(String, bool)>, max: Option<usize>, default: usize) -> CallToolResult {
    let (mut text, failed) = result.unwrap_or_else(|err| (format!("{err:#}"), true));
    let cap = max.unwrap_or_else(|| render::configured_max_output_bytes(default));
    if cap > 0 && text.len() > cap {
        text = render::BudgetFrame {
            header: "",
            body: &text,
            footer: "\n[output truncated]",
        }
        .render(cap, render::CutMode::Head);
    }
    let blocks = vec![ContentBlock::text(render::cap_strict_envelope(text, cap))];
    if failed {
        CallToolResult::error(blocks)
    } else {
        CallToolResult::success(blocks)
    }
}

#[tool_router]
impl FastshMcp {
    #[tool(
        description = "Execute a noninteractive /bin/sh script. Includes outline FILE, slice FILE:1-20 or FILE#symbol and compact. Use session for persistent commands."
    )]
    async fn run(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(args): Parameters<RunArgs>,
    ) -> CallToolResult {
        let result = async {
            let _permit = self
                .slots
                .try_acquire()
                .map_err(|_| anyhow::anyhow!("server busy"))?;
            let job = Job {
                cmd: args.cmd,
                cwd: args.cwd,
                timeout_ms: args.timeout_ms,
                env: args.env,
            };
            let output = runner::run(job, false, ctx.ct, 4 * 1024 * 1024).await?;
            Ok((
                output.text(args.compact.unwrap_or_default()),
                output.exit_code != 0,
            ))
        }
        .await;
        reply(
            result,
            args.max_output_bytes,
            render::DEFAULT_RUN_MAX_OUTPUT_BYTES,
        )
    }

    #[tool(
        description = "Run 1-64 independent commands in parallel and return results in input order."
    )]
    async fn run_batch(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(args): Parameters<RunBatchArgs>,
    ) -> CallToolResult {
        let result = async {
            let _permit = self
                .slots
                .try_acquire()
                .map_err(|_| anyhow::anyhow!("server busy"))?;
            let mut jobs = match (args.cmds, args.jobs) {
                (Some(cmds), None) => cmds
                    .into_iter()
                    .map(|cmd| Job {
                        cmd,
                        ..Default::default()
                    })
                    .collect(),
                (None, Some(jobs)) => jobs,
                _ => bail!("provide exactly one of cmds or jobs"),
            };
            for job in &mut jobs {
                job.cwd = job.cwd.take().or_else(|| args.cwd.clone());
                job.timeout_ms = job.timeout_ms.or(args.timeout_ms);
            }
            let results = runner::batch(jobs, args.max_concurrency, ctx.ct).await?;
            let cap = args.max_output_bytes.unwrap_or_else(|| {
                render::configured_max_output_bytes(render::DEFAULT_BATCH_MAX_OUTPUT_BYTES)
            });
            let share = cap / results.len();
            let mut text = String::new();
            for (i, result) in results.iter().enumerate() {
                let body = format!(
                    "#{} {}\n",
                    i + 1,
                    result.text(args.compact.unwrap_or_default())
                );
                if cap != 0 && body.len() > share {
                    text.push_str(
                        &render::BudgetFrame {
                            header: "",
                            body: &body,
                            footer: "\n[truncated]\n",
                        }
                        .render(share, render::CutMode::Head),
                    );
                } else {
                    text.push_str(&body);
                }
            }
            Ok((text, results.iter().any(|o| o.exit_code != 0)))
        }
        .await;
        reply(
            result,
            args.max_output_bytes,
            render::DEFAULT_BATCH_MAX_OUTPUT_BYTES,
        )
    }

    #[tool(
        description = "Manage background commands with pipes (no PTY). Start, read, write, list or kill. Kill releases the slot even after exit. Reads consume buffered output."
    )]
    async fn session(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(args): Parameters<session::Args>,
    ) -> CallToolResult {
        let cap = args.max_output_bytes;
        reply(
            self.sessions.call(args, ctx.ct).await.map(|s| (s, false)),
            cap,
            render::DEFAULT_RUN_MAX_OUTPUT_BYTES,
        )
    }
}

#[tool_handler(router=self.tool_router)]
impl ServerHandler for FastshMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("fastsh-mac",super::VERSION))
            .with_instructions("Unofficial FastSh port. Commands run as your user via /bin/sh without a sandbox. Independent batch jobs only. No network-specific tools.")
    }
}

pub async fn serve() -> Result<()> {
    let mut tool_router = FastshMcp::tool_router();
    let mut meta = rmcp::model::JsonObject::new();
    meta.insert("anthropic/alwaysLoad".into(), true.into());
    for route in tool_router.map.values_mut() {
        route.attr = route
            .attr
            .clone()
            .with_meta(rmcp::model::MetaObject(meta.clone()));
        route.attr.input_schema = Arc::new(plain_input_schema(&route.attr.input_schema));
    }
    let service = FastshMcp {
        tool_router,
        sessions: Arc::default(),
        slots: Arc::new(Semaphore::new(8)),
    }
    .serve(rmcp::transport::stdio_pipes())
    .await?;
    service.waiting().await?;
    Ok(())
}
