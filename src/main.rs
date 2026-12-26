mod git;
mod mcp;
mod workspace;

use std::{path::PathBuf, process::ExitCode};

use anyhow::Result;
use clap::{Parser, Subcommand};
use serde_json::json;
use workspace::{Acquire, Release, Workspaces};

const BIN_NAME: &str = env!("CARGO_BIN_NAME");

#[derive(Parser)]
#[command(name = BIN_NAME, version, about)]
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
    /// List all Git worktrees, including ones created by other tools.
    List,
    /// Reserve a branch in an isolated worktree and print its location.
    Acquire(Acquire),
    /// End an assignment, keeping the checkout and all local files.
    Release(Release),
    /// Serve inspect, acquire and release over MCP on standard I/O.
    Mcp,
}

fn run(cli: Cli) -> Result<()> {
    let workspaces = Workspaces::open(&cli.directory, cli.root)?;
    match cli.command {
        Command::List => {
            let entries = workspaces.inspect()?;
            if cli.json {
                println!("{}", serde_json::to_string(&entries)?);
            } else {
                for item in entries.worktrees {
                    let tree = item.tree;
                    let mut flags = Vec::new();
                    if tree.primary {
                        flags.push("primary");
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
                    let branch = tree.branch.as_deref().unwrap_or(if tree.bare {
                        "(bare)"
                    } else {
                        "(detached)"
                    });
                    println!("{branch}\t{}\t{}", flags.join(", "), tree.path.display());
                }
            }
        }
        Command::Acquire(request) => {
            let claim = workspaces.acquire(request)?;
            if cli.json {
                println!("{}", serde_json::to_string(&claim)?);
            } else {
                println!("{}", claim.path.display());
                eprintln!("To release: {BIN_NAME} release {}", claim.assignment);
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
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let json = cli.json;
    if let Err(error) = run(cli) {
        if json {
            eprintln!("{}", json!({"error": format!("{error:#}")}));
        } else {
            eprintln!("{BIN_NAME}: {error:#}");
        }
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
