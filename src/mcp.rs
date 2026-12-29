use anyhow::Result;
use rmcp::{
    ServiceExt, handler::server::wrapper::Parameters, model::CallToolResult, tool, tool_router,
    transport::stdio,
};
use serde::Serialize;
use serde_json::json;

use crate::workspace::{Acquire, Expand, Release, Workspaces};
use crate::{
    cache,
    fleet::List,
    review::Review,
    storage::{Optimize, Storage},
};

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
        description = "Resume a managed branch on a configured SSH host, including staged, unstaged and nonignored untracked files. Release the local assignment after verification."
    )]
    async fn move_worktree(
        &self,
        Parameters(request): Parameters<crate::workspace::Move>,
    ) -> CallToolResult {
        let repo = self.0.clone();
        respond(move || repo.move_to(request)).await
    }

    #[tool(
        description = "List this repository's Git worktrees, including checkouts created by other tools."
    )]
    async fn inspect(&self, Parameters(request): Parameters<List>) -> CallToolResult {
        let repo = self.0.clone();
        respond(move || repo.inspect(request)).await
    }

    #[tool(
        description = "Find live Git worktrees by exact branch, GitHub PR or active session across registered project roots and SSH hosts. Set local to true to skip SSH. Discovery never assigns a checkout."
    )]
    async fn fleet(&self, Parameters(request): Parameters<crate::fleet::Fleet>) -> CallToolResult {
        let repo = self.0.clone();
        respond(move || repo.fleet(request)).await
    }

    #[tool(description = "Read a committed file, list a tree or show a diff without a checkout.")]
    async fn review(&self, Parameters(request): Parameters<Review>) -> CallToolResult {
        let repo = self.0.clone();
        respond(move || repo.review(request)).await
    }

    #[tool(description = "Get environment variables for shared native dependency caches.")]
    async fn cache(&self) -> CallToolResult {
        respond(cache::environment).await
    }

    #[tool(
        description = "Preview per-volume budgets and idle cache candidates. A reclaim.id identifies verified rustc incremental sessions. Never deletes files."
    )]
    async fn optimize(&self, Parameters(request): Parameters<Optimize>) -> CallToolResult {
        let repo = self.0.clone();
        respond(move || repo.optimize(request)).await
    }

    #[tool(
        description = "Delete only the rustc incremental sessions in one local optimize preview's reclaim.id. Repeat any budget overrides. Rechecks limits, ownership and locks. Keeps the Git worktree and final artifacts."
    )]
    async fn reclaim(
        &self,
        Parameters(request): Parameters<crate::storage::Reclaim>,
    ) -> CallToolResult {
        let repo = self.0.clone();
        respond(move || repo.reclaim(request)).await
    }

    #[tool(
        description = "Top up full detached worktrees at a commit. Defaults to two at HEAD. Set adaptive to size by local demand and preview to plan without changes."
    )]
    async fn prewarm(
        &self,
        Parameters(request): Parameters<crate::workspace::Prewarm>,
    ) -> CallToolResult {
        let repo = self.0.clone();
        respond(move || repo.prewarm(&request)).await
    }

    #[tool(
        description = "Measure files in Git worktrees without modifying them. Optionally filter by branch. Allocated bytes can include shared blocks and are not reclaimable-space estimates."
    )]
    async fn storage(&self, Parameters(request): Parameters<Storage>) -> CallToolResult {
        let repo = self.0.clone();
        respond(move || repo.storage(request)).await
    }

    #[tool(
        description = "Reserve a linked worktree. New checkouts use copy-on-write when available. Set sparse to a list of directories, or [] for root files only. Use the returned path and retry with the same session ID."
    )]
    async fn acquire(&self, Parameters(request): Parameters<Acquire>) -> CallToolResult {
        let repo = self.0.clone();
        respond(move || repo.acquire(request, crate::workspace::Client::Mcp)).await
    }

    #[tool(
        description = "Recover a current path and assignment for the original branch and session. Never creates or reserves a checkout."
    )]
    async fn recover(
        &self,
        Parameters(request): Parameters<crate::workspace::Recover>,
    ) -> CallToolResult {
        let repo = self.0.clone();
        respond(move || repo.recover(request)).await
    }

    #[tool(
        description = "Grow an assigned sparse checkout in place. Supply directories to add, or all: true for the full checkout."
    )]
    async fn expand(&self, Parameters(request): Parameters<Expand>) -> CallToolResult {
        let repo = self.0.clone();
        respond(move || repo.expand(request)).await
    }

    #[tool(
        description = "Release the assignment ID returned by acquire. Keeps the worktree, branch and edits."
    )]
    async fn release(&self, Parameters(request): Parameters<Release>) -> CallToolResult {
        let repo = self.0.clone();
        respond(move || repo.release(request)).await
    }
}
