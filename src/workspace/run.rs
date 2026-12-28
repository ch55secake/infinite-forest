use std::{
    ffi::OsString,
    fs::File,
    io,
    os::{
        fd::AsRawFd,
        unix::process::{CommandExt, ExitStatusExt},
    },
    path::Path,
    process::{Command, ExitCode},
    sync::atomic::{AtomicI32, Ordering},
};

use anyhow::{Context, Result, ensure};
use clap::Args;
use uuid::Uuid;

use super::{Acquire, Release, Workspaces};
use crate::git;

#[derive(Args)]
pub struct Run {
    /// Local branch to reserve for the foreground command.
    branch: String,
    /// Starting revision for a new branch (default HEAD).
    #[arg(long, conflicts_with = "resume")]
    base: Option<String>,
    /// Use an existing assignment ID and release it when the command finishes.
    #[arg(long)]
    resume: Option<String>,
    /// Clone compatible Cargo debug caches from the calling checkout.
    #[arg(long, conflicts_with = "resume")]
    warm: bool,
    /// Executable and arguments, passed directly without a shell.
    #[arg(last = true, required = true, num_args = 1..)]
    command: Vec<OsString>,
}

const LOCK: &str = "infinite-forest-run.lock";

// All starts, releases and handoffs already hold the repository lock. Never
// wait for a running child under that lock, even on a same-session retry.
pub(super) fn check_stopped(admin: &Path) -> Result<()> {
    let path = admin.join(LOCK);
    if path.try_exists()? {
        File::open(path)?
            .try_lock()
            .context("foreground command is still running")?;
    }
    Ok(())
}

// The CLI supervises just one foreground process. Leave it in the terminal's
// process group for interactive input; also relay signals sent to us alone.
// A child can be running before spawn() returns. Until its PID is published,
// remember the first signal as a negative value in the same atomic slot.
static CHILD: AtomicI32 = AtomicI32::new(0);

extern "C" fn forward(signal: libc::c_int) {
    if let Err(pid) = CHILD.compare_exchange(0, -signal, Ordering::Relaxed, Ordering::Relaxed)
        && pid > 0
    {
        // SAFETY: kill is async-signal-safe and pid is a single child, never a group.
        unsafe { libc::kill(pid, signal) };
    }
}

impl Workspaces {
    pub fn run(&self, request: Run) -> Result<ExitCode> {
        let lock = self.repo.lock()?;
        let (path, assignment, session, admin) = if let Some(id) = &request.resume {
            let (tree, admin, record) = self.assigned(id)?;
            ensure!(
                !tree.locked && record.branch == request.branch,
                "assignment does not own this unlocked branch"
            );
            let writer = record.writer.context("no writer")?;
            (tree.path, writer.id, writer.session, admin)
        } else {
            let session = format!("run:{}", Uuid::new_v4());
            let claim = self.acquire_locked(
                Acquire {
                    branch: request.branch,
                    session: session.clone(),
                    base: request.base,
                    warm: request.warm,
                    no_copy_on_write: false,
                    sparse: None,
                },
                None,
                super::Client::Run,
            )?;
            let admin = self.repo.admin(&claim.path)?;
            (claim.path, claim.assignment, session, admin)
        };
        let lease = File::options()
            .create(true)
            .append(true)
            .open(admin.join(LOCK))?;
        lease
            .try_lock()
            .context("foreground command is still running")?;
        drop(lock);

        let mut command = Command::new(&request.command[0]);
        git::clear_environment(&mut command);
        command
            .args(&request.command[1..])
            .current_dir(&path)
            .env("PWD", &path)
            .env("FOREST_ASSIGNMENT", &assignment)
            .env("FOREST_SESSION", &session);
        let fd = lease.as_raw_fd();
        // SAFETY: install only async-signal-safe handlers. In the forked child
        // clear close-on-exec on this one FD so even a SIGKILL of the supervisor
        // can't make the checkout available while the command is still alive.
        unsafe {
            for signal in [libc::SIGINT, libc::SIGHUP, libc::SIGTERM, libc::SIGQUIT] {
                libc::signal(signal, forward as *const () as libc::sighandler_t);
            }
            command.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let release = || -> Result<()> {
            let _lock = self.repo.lock()?;
            // Unlock explicitly: a background helper might have inherited the FD.
            lease.unlock()?;
            self.release_locked(Release {
                assignment: assignment.clone(),
            })?;
            Ok(())
        };
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                if request.resume.is_none() {
                    release()?;
                }
                return Err(error)
                    .with_context(|| format!("cannot start {:?}", request.command[0]));
            }
        };
        let pending = CHILD.swap(child.id() as i32, Ordering::Relaxed);
        if pending < 0 {
            forward(-pending);
        }
        let result = child.wait();
        CHILD.store(0, Ordering::Relaxed);
        let status = result.context("could not confirm command exit; assignment retained")?;
        release().with_context(|| {
            format!("command exited ({status}); inspect assignment {assignment}")
        })?;
        let code = status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(1));
        Ok(ExitCode::from(code as u8))
    }
}
