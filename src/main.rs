//! One supervised process per client. Kernel locks are shared across the desktop.
mod browser;
mod cdp;
mod locks;
mod proxy;
mod x11;

use anyhow::{Context, Result, bail, ensure};
use std::{
    env,
    ffi::OsString,
    fs::{self, File},
    io::ErrorKind,
    os::unix::process::{CommandExt, ExitStatusExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

pub static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn runtime_dir() -> PathBuf {
    env::var_os("DESKTOP_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| "/tmp/desktop-runtime".into())
}

pub fn paused(runtime: &Path) -> bool {
    runtime.join("human-active").exists()
}

pub fn try_lock(path: &Path, shared: bool) -> Result<File> {
    let file = File::options()
        .create(true)
        .append(true)
        .read(true)
        .open(path)?;
    let result = if shared {
        file.try_lock_shared()
    } else {
        file.try_lock()
    };
    result.context("Desktop busy. Retry later.")?;
    Ok(file)
}

fn command(runtime: &Path, args: &[OsString]) -> Result<Command> {
    let mut command = Command::new(&args[0]);
    command
        .args(&args[1..])
        .process_group(0)
        .env("DISPLAY", ":1")
        .env("XAUTHORITY", runtime.join("Xauthority"))
        .env("XDG_RUNTIME_DIR", runtime)
        .env("XDG_SESSION_TYPE", "x11")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DBUS_SESSION_BUS_ADDRESS");
    match fs::read_to_string(runtime.join("cua-session")) {
        Ok(address) => {
            command.env("DBUS_SESSION_BUS_ADDRESS", address.trim_end());
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    Ok(command)
}

fn terminate(child: &mut Child) {
    if matches!(child.try_wait(), Ok(None)) {
        // SAFETY: the child is the leader of its own process group and hasn't been reaped.
        unsafe {
            libc::kill(-(child.id() as i32), libc::SIGKILL);
        }
        let _ = child.wait();
    }
}

/// If a foreground action is actively in flight when a human pauses the desktop,
/// signal the shared `cua-driver` daemon (verified via `/proc/<pid>/comm`) so
/// any mid-flight input stops immediately. Idle daemons are left running.
fn interrupt_active_daemon(runtime: &Path) {
    if !locks::fg_in_flight(runtime).unwrap_or(false) {
        return;
    }
    let Ok(raw) = fs::read_to_string(runtime.join("cua-driver.pid")) else {
        return;
    };
    let Ok(pid) = raw.trim().parse::<i32>() else {
        return;
    };
    if pid <= 1 {
        return;
    }
    let Ok(comm) = fs::read_to_string(format!("/proc/{pid}/comm")) else {
        return;
    };
    if !comm.trim().starts_with("cua-driver") {
        return;
    }
    // SAFETY: `pid` is verified > 1 and matches a running `cua-driver` process.
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
}

fn run(runtime: &Path, mut command: Command) -> Result<i32> {
    let _lock = locks::acquire_fg(runtime, locks::FG_WAIT)?;
    ensure!(!paused(runtime), "Desktop paused for human use.");
    let mut child = command.spawn()?;
    while !STOP.load(Ordering::Relaxed) && !paused(runtime) {
        if let Some(status) = child.try_wait()? {
            return Ok(status.code().unwrap_or(128 + status.signal().unwrap_or(1)));
        }
        thread::sleep(Duration::from_millis(75));
    }
    terminate(&mut child);
    bail!("Desktop input interrupted.")
}

fn launch(runtime: &Path, mode: &str, args: &[OsString]) -> Result<i32> {
    let mut command = command(runtime, args)?;
    if mode == "run" {
        return run(runtime, command);
    }
    let mut session = if mode == "browser" {
        let session = browser::BrowserSession::new(runtime)?;
        command.env("DESKTOP_PAGE_SCOPE", session.directory());
        Some(session)
    } else {
        None
    };
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let result = proxy::run(runtime, &mut child, session.as_mut());
    terminate(&mut child);
    if let Some(mut session) = session
        && let Err(error) = session.close(!paused(runtime))
    {
        eprintln!("Temporary page cleanup deferred: {error:#}");
    }
    result?;
    Ok(if STOP.load(Ordering::Relaxed) { 143 } else { 0 })
}

fn execute() -> Result<i32> {
    // SAFETY: the handler only stores to a lock-free atomic flag.
    unsafe {
        for signal in [libc::SIGTERM, libc::SIGINT] {
            ensure!(
                libc::signal(signal, stop as *const () as libc::sighandler_t) != libc::SIG_ERR,
                "Cannot install signal handler"
            );
        }
    }
    let runtime = runtime_dir();
    let args: Vec<_> = env::args_os().skip(1).collect();
    let action = args.first().and_then(|s| s.to_str()).unwrap_or("");
    let flag = runtime.join("human-active");
    match action {
        "run" | "mcp" | "browser" if args.len() > 1 => launch(&runtime, action, &args[1..]),
        "pause" | "resume" | "toggle" | "status" if args.len() == 1 => {
            if action == "pause" || (action == "toggle" && !paused(&runtime)) {
                File::create(&flag)?;
                interrupt_active_daemon(&runtime);
            } else if matches!(action, "resume" | "toggle")
                && let Err(error) = fs::remove_file(&flag)
                && error.kind() != ErrorKind::NotFound
            {
                return Err(error.into());
            }
            println!(
                "{}",
                if paused(&runtime) {
                    "paused"
                } else {
                    "running"
                }
            );
            Ok(0)
        }
        _ => bail!(
            "Usage: desktop-control pause|resume|toggle|status or desktop-control run|mcp|browser COMMAND [ARGS...]"
        ),
    }
}

fn main() {
    match execute() {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("desktop-control: {error:#}");
            std::process::exit(1);
        }
    }
}
