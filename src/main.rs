mod cache;
mod fleet;
mod git;
mod mcp;
mod parallel;
mod review;
mod setup;
mod storage;
mod workspace;

use std::{path::PathBuf, process::ExitCode};

use anyhow::Result;
use clap::{Parser, Subcommand};
use git::Checkout;
use serde_json::json;
use storage::{Optimize, Report, Storage, Volume};
use workspace::{Acquire, Expand, Release, Workspaces};

const BIN_NAME: &str = env!("CARGO_BIN_NAME");

#[derive(Parser)]
#[command(
    name = BIN_NAME,
    version = option_env!("INFOREST_RELEASE_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
    about
)]
struct Cli {
    /// Run against this repository or one of its linked worktrees.
    #[arg(short = 'C', default_value = ".", global = true)]
    directory: PathBuf,
    /// Parent directory for new checkouts (default: ~/.forest/worktrees).
    #[arg(long, env = "FOREST_WORKTREE_ROOT", global = true)]
    root: Option<PathBuf>,
    /// Print machine-readable results.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Set up local agent integrations (defaults to clients on PATH).
    Setup(setup::Setup),
    #[command(hide = true)]
    CodexHook,
    /// Manage the local registry of project roots and SSH aliases.
    #[command(subcommand)]
    Host(fleet::HostCommand),
    /// Find Git worktrees across registered project roots and SSH hosts.
    Fleet(fleet::Fleet),
    #[command(hide = true)]
    Scan(fleet::ScanArgs),
    #[command(hide = true)]
    Query(fleet::Query),
    /// List all Git worktrees, including ones created by other tools.
    List(fleet::List),
    /// Show local assignment counts, mean checkout times and cache hits.
    Stats,
    /// Measure working files and build output without changing any checkout.
    Storage(Storage),
    /// Preview storage pressure and idle Cargo cache candidates.
    Optimize(Optimize),
    /// Remove the verified rustc incremental sessions in one local preview plan.
    Reclaim(storage::Reclaim),
    /// Read a committed file, tree or diff without creating a worktree.
    Review(review::Review),
    /// Print shell exports for machine-wide dependency stores.
    Cache,
    /// Resume an assignment on another host; retain the original files.
    Move(workspace::Move),
    #[command(hide = true)]
    Receive,
    #[command(hide = true)]
    Refill { common: PathBuf, head: String },
    /// Prepare a small pool of full, detached worktrees for future assignments.
    Prewarm {
        #[command(flatten)]
        request: workspace::Prewarm,
        /// Stay in the foreground and refill the pool every five seconds.
        #[arg(long)]
        watch: bool,
        /// Manage automatic local refills for this user on this machine.
        #[arg(long, value_enum, conflicts_with_all = ["watch", "preview", "count", "base", "adaptive"])]
        auto: Option<workspace::Automatic>,
    },
    /// Reserve a branch in an isolated worktree and print its location.
    Acquire(Acquire),
    /// Look up an existing assignment without claiming or creating a checkout.
    Recover(workspace::Recover),
    /// Run a foreground command in an assigned checkout, then release it.
    Run(workspace::Run),
    /// Add directories to an assigned sparse worktree, or expand it with --all.
    Expand(Expand),
    /// End an assignment, keeping the checkout and all local files.
    Release(Release),
    /// Serve worktree tools over MCP on standard I/O.
    Mcp,
}

fn selection(checkout: &Checkout) -> String {
    match checkout {
        Checkout::Full => "full".into(),
        Checkout::Patterns => "sparse: custom patterns".into(),
        Checkout::Sparse { directories } if directories.is_empty() => "sparse: root files".into(),
        Checkout::Sparse { directories } => format!("sparse: {}", directories.join(", ")),
    }
}

fn size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    for unit in ["KiB", "MiB", "GiB"] {
        if value < 1024.0 {
            return format!("{value:.1} {unit}");
        }
        value /= 1024.0;
    }
    format!("{value:.1} TiB")
}

fn private_size(bytes: Option<u64>) -> String {
    bytes.map(size).unwrap_or_else(|| "unknown".into())
}

fn print_reuse(files: Option<u64>) {
    if let Some(files) = files {
        println!("  Reused private-byte estimates for {files} files");
    }
}

fn print_storage(report: Report) {
    for (id, volume) in report.volumes {
        print_volume(id, volume);
    }
    for row in report.worktrees {
        let branch = row.tree.branch.as_deref().unwrap_or("-");
        println!("{branch}\t{}", row.tree.path.display());
        if let Some(usage) = row.usage {
            print_reuse(usage.reused_files);
            println!(
                "  {} private · {} allocated · {} logical · {} files · {} skipped",
                private_size(usage.total.private_bytes),
                size(usage.total.allocated_bytes),
                size(usage.total.logical_bytes),
                usage.total.files,
                usage.skipped,
            );
            println!(
                "  tracked {} · untracked {} · other ignored {}",
                size(usage.tracked.allocated_bytes),
                size(usage.untracked.allocated_bytes),
                size(usage.ignored.allocated_bytes),
            );
            println!(
                "  Cargo estimates: cache {} · artifacts {} · activity: {}",
                size(usage.cargo_cache.allocated_bytes),
                size(usage.cargo_artifacts.allocated_bytes),
                usage.cargo_activity.label(),
            );
        } else if let Some(error) = row.error {
            println!("  {error}");
        }
    }
    println!(
        "Total measured: {} allocated (may include shared blocks)",
        size(report.total.allocated_bytes)
    );
}

fn print_volume(id: u64, volume: Volume) {
    println!(
        "Volume {id}: {} free · {} allocated",
        size(volume.free_bytes),
        size(volume.allocated_bytes),
    );
    if volume.excess_allocated_bytes > 0 {
        println!(
            "  {} over workspace budget",
            size(volume.excess_allocated_bytes)
        );
    }
    if volume.free_shortfall_bytes > 0 {
        println!(
            "  {} below minimum free space",
            size(volume.free_shortfall_bytes)
        );
    }
}

fn print_worktrees(entries: Vec<workspace::Entry>) {
    for item in entries {
        let tree = item.tree;
        let mut flags = Vec::new();
        if tree.primary {
            flags.push("primary");
        } else if item.pooled {
            flags.push("pooled");
        } else if item.managed {
            flags.push(item.session.as_deref().unwrap_or("available"));
        } else {
            flags.push("external");
        }
        if tree.locked {
            flags.push("locked");
        }
        if tree.missing {
            flags.push("missing");
        }
        if tree.prunable {
            flags.push("prunable");
        }
        let sparse;
        if let Some(checkout) = &item.checkout
            && !matches!(checkout, Checkout::Full)
        {
            sparse = selection(checkout);
            flags.push(&sparse);
        }
        let branch =
            tree.branch
                .as_deref()
                .unwrap_or(if tree.bare { "(bare)" } else { "(detached)" });
        println!("{branch}\t{}\t{}", flags.join(", "), tree.path.display());
    }
}

fn print_scan(scan: fleet::Scan) {
    if scan.repositories.is_empty() && scan.unavailable.is_empty() {
        println!("  No matching repositories.");
    }
    for project in scan.repositories {
        let origin = project.origin.as_deref().unwrap_or("(no network origin)");
        println!("  {origin}\t{}", project.repository.display());
        print_worktrees(project.worktrees);
        for problem in project.unavailable {
            println!(
                "  Unavailable: {}\t{}\t{}",
                problem.branch.as_deref().unwrap_or("-"),
                problem.path.display(),
                problem.error
            );
        }
    }
    for problem in scan.unavailable {
        println!(
            "  Unavailable: {}\t{}",
            problem.path.display(),
            problem.error
        );
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    if let Command::Prewarm {
        auto: Some(action), ..
    } = cli.command
    {
        action.configure(cli.json)?;
        return Ok(ExitCode::SUCCESS);
    }
    if let Command::Fleet(request) = cli.command {
        let report = request.inspect(&cli.directory)?;
        if cli.json {
            println!("{}", serde_json::to_string(&report)?);
        } else {
            report.print(print_scan);
        }
        return Ok(ExitCode::SUCCESS);
    }
    if let Command::Scan(request) = cli.command {
        println!("{}", serde_json::to_string(&request.run()?)?);
        return Ok(ExitCode::SUCCESS);
    }
    if let Command::Query(request) = cli.command {
        println!("{}", request.run()?);
        return Ok(ExitCode::SUCCESS);
    }
    if let Command::Host(request) = cli.command {
        request.run(cli.json)?;
        return Ok(ExitCode::SUCCESS);
    }
    if let Command::Setup(request) = cli.command {
        request.install(cli.json)?;
        return Ok(ExitCode::SUCCESS);
    }
    if matches!(cli.command, Command::CodexHook) {
        workspace::codex::hook()?;
        return Ok(ExitCode::SUCCESS);
    }
    if matches!(cli.command, Command::Cache) {
        let vars = cache::environment()?;
        if cli.json {
            println!("{}", serde_json::to_string(&vars)?);
        } else {
            for (key, value) in vars {
                println!("export {key}={}", fleet::quote(&value));
            }
        }
        return Ok(ExitCode::SUCCESS);
    }
    let workspaces = Workspaces::open(&cli.directory, cli.root)?;
    match cli.command {
        Command::Setup(_)
        | Command::CodexHook
        | Command::Host(_)
        | Command::Fleet(_)
        | Command::Scan(_)
        | Command::Query(_)
        | Command::Cache => {
            unreachable!()
        }
        Command::Stats => {
            let stats = workspaces.stats()?;
            if cli.json {
                println!("{}", serde_json::to_string(&stats)?);
            } else if stats.is_empty() {
                println!("No assignments recorded yet.");
            } else {
                println!("client\tassignments\tmean ms\tpooled\treused\tcloned\tcargo hits");
                for (client, row) in stats {
                    let mean = row.checkout_us as f64 / row.assignments.max(1) as f64 / 1000.0;
                    println!(
                        "{client:?}\t{}\t{mean:.1}\t{}\t{}\t{}\t{}",
                        row.assignments, row.prewarmed, row.reused, row.cloned, row.cargo_hits
                    );
                }
            }
        }
        Command::Run(request) => {
            anyhow::ensure!(
                !cli.json,
                "run passes through the command's output; omit --json"
            );
            return workspaces.run(request);
        }
        Command::Move(request) => {
            let receipt = workspaces.move_to(request)?;
            if cli.json {
                println!("{}", serde_json::to_string(&receipt)?);
            } else {
                println!("{}", receipt.path.display());
                eprintln!("Remote assignment: {}", receipt.assignment);
            }
        }
        Command::Receive => println!("{}", serde_json::to_string(&workspaces.receive()?)?),
        Command::Review(request) => {
            let review = workspaces.review(request)?;
            if cli.json {
                println!("{}", serde_json::to_string(&review)?);
            } else {
                print!("{}", review.content);
            }
        }
        Command::Optimize(request) => {
            let overrides = request.overrides();
            let report = workspaces.optimize(request)?;
            if cli.json {
                println!("{}", serde_json::to_string(&report)?);
            } else {
                report.print(|preview| {
                    print_reuse(preview.reused_files);
                    for (id, volume) in preview.volumes {
                        print_volume(id, volume);
                    }
                    if preview.candidates.is_empty() {
                        println!("No idle cache candidates.");
                    }
                    for item in preview.candidates {
                        println!(
                            "Review Cargo cache on volume {}: {} private · {} allocated\t{}",
                            item.device,
                            private_size(item.cache.private_bytes),
                            size(item.cache.allocated_bytes),
                            item.path.display()
                        );
                        if let Some(plan) = item.reclaim {
                            print!(
                                "  {} rustc sessions · {} private · {} allocated: {BIN_NAME} reclaim {}",
                                plan.sessions,
                                private_size(plan.size.private_bytes),
                                size(plan.size.allocated_bytes),
                                plan.id
                            );
                            for option in &overrides {
                                print!(" {option}");
                            }
                            println!();
                        } else if let Some(reason) = item.protected {
                            println!("  Protected: {reason}");
                        }
                    }
                    for path in preview.unavailable {
                        println!("Unavailable: {}", path.display());
                    }
                });
            }
        }
        Command::Reclaim(request) => {
            let result = workspaces.reclaim(request)?;
            if cli.json {
                println!("{}", serde_json::to_string(&result)?);
            } else {
                println!(
                    "Removed {} rustc sessions ({} allocated) from {}",
                    result.removed.sessions,
                    size(result.removed.size.allocated_bytes),
                    result.path.display()
                );
                let change = result.free_after.abs_diff(result.free_before);
                let sign = if result.free_after < result.free_before {
                    "-"
                } else {
                    "+"
                };
                println!(
                    "Volume free space: {} before · {} after ({sign}{})",
                    size(result.free_before),
                    size(result.free_after),
                    size(change)
                );
            }
        }
        Command::List(request) => {
            let entries = workspaces.inspect(request)?;
            if cli.json {
                println!("{}", serde_json::to_string(&entries)?);
            } else {
                entries.print(|entries| print_worktrees(entries.worktrees));
            }
        }
        Command::Storage(request) => {
            let report = workspaces.storage(request)?;
            if cli.json {
                println!("{}", serde_json::to_string(&report)?);
            } else {
                report.print(print_storage);
            }
        }
        Command::Refill { common, head } => workspaces.background_refill(&common, head)?,
        Command::Prewarm { request, watch, .. } => {
            let mut last = None;
            loop {
                let mut pool = workspaces.prewarm(&request)?;
                if last.as_ref() != Some(&pool) {
                    if cli.json {
                        println!("{}", serde_json::to_string(&pool)?);
                    } else {
                        if let Some(demand) = &pool.adaptive {
                            println!(
                                "Target {} of {} · {} starts in 30 min ({} hits) · {} in 2 min",
                                pool.requested,
                                demand.limit,
                                demand.recent,
                                demand.hits,
                                demand.burst
                            );
                        }
                        if let Some(planned) = pool.planned {
                            println!("Would create {planned} checkouts.");
                        }
                        for path in &pool.would_refresh {
                            println!("Would refresh {}", path.display());
                        }
                        for path in &pool.refreshed {
                            println!("Refreshed {}", path.display());
                        }
                        println!(
                            "{} ready at {} ({} new)",
                            pool.ready.len(),
                            pool.head,
                            pool.created
                        );
                        for path in &pool.ready {
                            println!("{}", path.display());
                        }
                        for path in &pool.unavailable {
                            if !pool.would_refresh.contains(path) {
                                eprintln!("Skipped: {}", path.display());
                            }
                        }
                        if let Some(reason) = &pool.paused {
                            eprintln!("Adaptive refill paused: {reason}.");
                        } else if pool.ready.len()
                            + pool.would_refresh.len()
                            + pool.planned.unwrap_or(0)
                            < pool.requested
                        {
                            eprintln!("Pool below target. Slots may have been claimed or skipped.");
                        }
                    }
                }
                if !watch {
                    break;
                }
                pool.created = 0;
                pool.refreshed.clear();
                last = Some(pool);
                std::thread::sleep(std::time::Duration::from_secs(5));
            }
        }
        Command::Acquire(request) => {
            let claim = workspaces.acquire(request, workspace::Client::Cli)?;
            if cli.json {
                println!("{}", serde_json::to_string(&claim)?);
            } else {
                println!("{}", claim.path.display());
                if claim.prewarmed {
                    eprintln!("Assigned a prewarmed checkout.");
                }
                match claim.warm {
                    Some(cache::Warm::Cloned(stats)) => eprintln!(
                        "Cargo cache: {} files ({} logical)",
                        stats.files,
                        size(stats.logical_bytes)
                    ),
                    Some(cache::Warm::Cold(reason)) => eprintln!("Cold checkout: {reason}"),
                    None => {}
                }
                if let Some(source) = claim.cloned.source {
                    eprintln!(
                        "Copy-on-write: {} files ({} logical) from {}",
                        claim.cloned.files,
                        size(claim.cloned.logical_bytes),
                        source.display()
                    );
                }
                if !matches!(claim.checkout, Checkout::Full) {
                    eprintln!("{}", selection(&claim.checkout));
                    if matches!(claim.checkout, Checkout::Sparse { .. }) {
                        eprintln!(
                            "To add directories: {BIN_NAME} expand {} <dir>...",
                            claim.assignment
                        );
                    }
                }
                eprintln!("To release: {BIN_NAME} release {}", claim.assignment);
            }
        }
        Command::Recover(request) => {
            let claim = workspaces.recover(request)?;
            if cli.json {
                println!("{}", serde_json::to_string(&claim)?);
            } else {
                println!("{}", claim.path.display());
                eprintln!("To release: {BIN_NAME} release {}", claim.assignment);
            }
        }
        Command::Expand(request) => {
            let expanded = workspaces.expand(request)?;
            if cli.json {
                println!("{}", serde_json::to_string(&expanded)?);
            } else {
                println!(
                    "{}\t{}",
                    selection(&expanded.checkout),
                    expanded.path.display()
                );
            }
        }
        Command::Release(request) => {
            let released = workspaces.release(request)?;
            if cli.json {
                println!("{}", serde_json::to_string(&released)?);
            } else {
                println!("Released assignment. Kept {}", released.path.display());
            }
        }
        Command::Mcp => mcp::serve(workspaces)?,
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let json = cli.json;
    let error = match run(cli) {
        Ok(code) => return code,
        Err(error) => error,
    };
    if json {
        eprintln!("{}", json!({"error": format!("{error:#}")}));
    } else {
        eprintln!("{BIN_NAME}: {error:#}");
    }
    ExitCode::FAILURE
}
