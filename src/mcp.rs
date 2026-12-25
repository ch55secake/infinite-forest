use anyhow::Result;
use rmcp::{
    ServiceExt, handler::server::wrapper::Parameters, model::CallToolResult, tool, tool_router,
    transport::stdio,
};
use serde::Serialize;
use serde_json::json;

use crate::workspace::{Acquire, Release, Workspaces};

pub fn serve(workspaces: Workspaces) -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let server = Server(workspaces).serve(stdio()).await?;
            server.waiting().await?;
            Ok(())
        })
}

#[derive(Clone)]
struct Server(Workspaces);

// Git and file locks are blocking. Keep the stdio transport responsive.
async fn respond<T: Serialize>(
    call: impl FnOnce() -> Result<T> + Send + 'static,
) -> CallToolResult {
    match tokio::task::spawn_blocking(move || match call() {
        Ok(value) => CallToolResult::structured(json!(value)),
        Err(err) => CallToolResult::structured_error(json!({"error":format!("{err:#}")})),
    })
    .await
    {
        Ok(result) => result,
        Err(_) => CallToolResult::structured_error(json!({"error":"workspace worker stopped"})),
    }
}

#[tool_router(server_handler)]
impl Server {
    #[tool(
        description = "List this repository's Git worktrees, including checkouts created by other tools."
    )]
    async fn inspect(&self) -> CallToolResult {
        let repo = self.0.clone();
        respond(move || repo.inspect()).await
    }

    #[tool(
        description = "Reserve a linked worktree for one session. Use the returned path as your working directory. Reuse the same session ID on retries."
    )]
    async fn acquire(&self, Parameters(request): Parameters<Acquire>) -> CallToolResult {
        let repo = self.0.clone();
        respond(move || repo.acquire(request)).await
    }

    #[tool(
        description = "Release the assignment ID returned by acquire. Keeps the worktree, branch and edits."
    )]
    async fn release(&self, Parameters(request): Parameters<Release>) -> CallToolResult {
        let repo = self.0.clone();
        respond(move || repo.release(request)).await
    }
}
