//! Background lifecycle: spawns `mailhook serve`, keeps a pidfile and a
//! runtime file, and offers stop/status/logs.

use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::flags::{self, switch, Def};
use crate::server::{Config, DEFAULT_API_ADDR, DEFAULT_HOOK_ADDR, DEFAULT_SMTP_ADDR};

type Res = Result<(), String>;

fn state_dir() -> PathBuf {
    if let Ok(v) = std::env::var("MAILHOOK_DIR") {
        if !v.is_empty() {
            return v.into();
        }
    }
    let home = std::env::var("HOME").unwrap_or_default();
    Path::new(&home).join(".local/var/mailhook")
}

fn pid_file() -> PathBuf {
    state_dir().join("run/mailhook.pid")
}

fn runtime_file() -> PathBuf {
    state_dir().join("run/mailhook.json")
}

pub fn log_file() -> PathBuf {
    state_dir().join("log/mailhook.log")
}

/// The bound config of the running instance, written by `serve`.
#[derive(Serialize, Deserialize, Default)]
pub struct Runtime {
    pub pid: i32,
    pub smtp: String,
    pub hook: String,
    pub api: String,
    pub cap: usize,
}

impl Runtime {
    /// Turns the runtime back into serve flags.
    fn args(&self) -> Vec<String> {
        [
            "--smtp",
            &self.smtp,
            "--hook",
            &self.hook,
            "--api",
            &self.api,
            "--cap",
            &self.cap.to_string(),
        ]
        .map(String::from)
        .to_vec()
    }
}

pub fn write_runtime(cfg: &Config) -> std::io::Result<()> {
    fs::create_dir_all(runtime_file().parent().unwrap())?;
    let rt = Runtime {
        pid: std::process::id() as i32,
        smtp: cfg.smtp.clone(),
        hook: cfg.hook.clone(),
        api: cfg.api.clone(),
        cap: cfg.cap,
    };
    fs::write(runtime_file(), serde_json::to_vec(&rt).unwrap())
}

/// Deletes the runtime file if this process wrote it.
pub fn remove_runtime() {
    if read_runtime_file().is_some_and(|rt| rt.pid == std::process::id() as i32) {
        let _ = fs::remove_file(runtime_file());
    }
}

fn read_runtime_file() -> Option<Runtime> {
    serde_json::from_slice(&fs::read(runtime_file()).ok()?).ok()
}

/// The live instance's config, if one is running.
pub fn read_runtime() -> Option<Runtime> {
    read_runtime_file().filter(|rt| pid_alive(rt.pid))
}

fn read_pid() -> Option<i32> {
    fs::read_to_string(pid_file()).ok()?.trim().parse().ok()
}

fn pid_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks the process exists.
    pid > 0 && unsafe { libc::kill(pid, 0) } == 0
}

/// Whether pid is a live `mailhook serve`, guarding against a stale pidfile
/// whose pid was reused by something else.
fn is_serve(pid: i32) -> bool {
    if !pid_alive(pid) {
        return false;
    }
    let Ok(out) = Command::new("ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output()
    else {
        return false;
    };
    let s = String::from_utf8_lossy(&out.stdout);
    let f: Vec<&str> = s.split_whitespace().collect();
    f.len() > 1 && f[1] == "serve" && is_mailhook_bin(f[0])
}

/// Accepts renamed builds (mailhook-dev) and this binary's own name.
fn is_mailhook_bin(path: &str) -> bool {
    let base = Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(path);
    if base.contains("mailhook") {
        return true;
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy() == base))
        .unwrap_or(false)
}

/// The instance this state dir started, or 0.
fn own_pid() -> i32 {
    if let Some(pid) = read_pid().filter(|&p| is_serve(p)) {
        return pid;
    }
    read_runtime_file()
        .map(|rt| rt.pid)
        .filter(|&p| is_serve(p))
        .unwrap_or(0)
}

/// `mailhook serve` processes not owned by this state dir.
fn other_serves() -> Vec<i32> {
    let out = Command::new("pgrep")
        .args(["-f", " serve"])
        .output()
        .map(|o| o.stdout)
        .unwrap_or_default();
    let (own, me) = (own_pid(), std::process::id() as i32);
    String::from_utf8_lossy(&out)
        .split_whitespace()
        .filter_map(|l| l.parse().ok())
        .filter(|&p| p != own && p != me && is_serve(p))
        .collect()
}

fn join_pids(pids: &[i32]) -> String {
    pids.iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// SIGTERM, wait for exit, fall back to SIGKILL.
fn terminate(pid: i32) {
    // SAFETY: plain kill(2) calls on a pid we checked is a mailhook serve.
    unsafe { libc::kill(pid, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    unsafe { libc::kill(pid, libc::SIGKILL) };
    // SIGKILL skips serve's own cleanup.
    if read_runtime_file().is_some_and(|rt| rt.pid == pid) {
        let _ = fs::remove_file(runtime_file());
    }
}

pub fn start(args: &[String]) -> Res {
    let pid = own_pid();
    if pid != 0 {
        println!("mailhook already running (pid {pid})");
        if !args.is_empty() {
            println!("  use `mailhook restart [flags]` to change ports");
        }
        return Ok(());
    }
    let err = |e: std::io::Error| e.to_string();
    fs::create_dir_all(pid_file().parent().unwrap()).map_err(err)?;
    fs::create_dir_all(log_file().parent().unwrap()).map_err(err)?;
    let mut lf = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_file())
        .map_err(err)?;
    let log_start = lf.seek(SeekFrom::End(0)).map_err(err)?;

    let exe = std::env::current_exe().map_err(err)?;
    let mut cmd = Command::new(exe);
    cmd.arg("serve")
        .args(args)
        .stdin(Stdio::null())
        .stdout(lf.try_clone().map_err(err)?)
        .stderr(lf.try_clone().map_err(err)?);
    // SAFETY: setsid is async-signal-safe; it detaches the daemon from our terminal.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| format!("spawn failed: {e}"))?;
    let pid = child.id() as i32;
    fs::write(pid_file(), format!("{pid}\n")).map_err(err)?;

    // Wait until serve reports its bound ports, or dies trying.
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            let _ = fs::remove_file(pid_file());
            let mut msg = log_since(log_start);
            let others = other_serves();
            if !others.is_empty() {
                msg += &format!(
                    "\nother mailhook serve process(es) running: {} (`mailhook stop --all` stops them)",
                    join_pids(&others)
                );
            }
            return Err(format!("daemon died on startup:\n{msg}"));
        }
        if read_runtime().is_some_and(|rt| rt.pid == pid) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    println!("mailhook started (pid {pid})");
    print_ports();
    println!("  log   {}", log_file().display());
    Ok(())
}

fn log_since(offset: u64) -> String {
    let Ok(mut f) = fs::File::open(log_file()) else {
        return "  (no log)".into();
    };
    let _ = f.seek(SeekFrom::Start(offset));
    let mut s = String::new();
    let _ = f.read_to_string(&mut s);
    s.trim().to_string()
}

fn print_ports() {
    let rt = read_runtime().unwrap_or_else(|| Runtime {
        smtp: DEFAULT_SMTP_ADDR.into(),
        hook: DEFAULT_HOOK_ADDR.into(),
        api: DEFAULT_API_ADDR.into(),
        ..Default::default()
    });
    println!("  SMTP  {}", rt.smtp);
    println!("  HOOK  {}  (any HTTP method)", rt.hook);
    println!("  API   {}", rt.api);
    println!("  UI    http://{}/", rt.api);
}

static STOP_FLAGS: &[Def] = &[switch("all", "also stop other mailhook serve processes")];

/// Stops only the instance this state dir started; --all also stops every
/// other `mailhook serve` process.
pub fn stop(args: &[String]) -> Res {
    let all = flags::parse("stop", STOP_FLAGS, args).bool("all");
    let others = other_serves();
    let mut stopped = false;
    let pid = own_pid();
    if pid != 0 {
        terminate(pid);
        println!("mailhook stopped (pid {pid})");
        stopped = true;
    }
    let _ = fs::remove_file(pid_file());
    if all {
        for pid in &others {
            terminate(*pid);
            println!("stopped other instance (pid {pid})");
        }
    } else if !others.is_empty() {
        println!(
            "left {} other mailhook serve process(es) running (pids: {}); use `mailhook stop --all` to stop them",
            others.len(),
            join_pids(&others)
        );
    }
    if !stopped && (others.is_empty() || !all) {
        println!("mailhook not running");
    }
    Ok(())
}

/// Keeps the running instance's ports unless flags override them.
pub fn restart(args: &[String]) -> Res {
    let mut all = read_runtime().map(|rt| rt.args()).unwrap_or_default();
    all.extend_from_slice(args);
    let _ = stop(&[]);
    start(&all)
}

pub fn status(_args: &[String]) -> Res {
    let others = other_serves();
    let pid = own_pid();
    if pid == 0 {
        println!("mailhook: stopped");
    } else {
        println!("mailhook: running (pid {pid})");
        if let Ok(out) = Command::new("ps")
            .args(["-o", "rss=,%cpu=", "-p", &pid.to_string()])
            .output()
        {
            let s = String::from_utf8_lossy(&out.stdout);
            let f: Vec<&str> = s.split_whitespace().collect();
            if f.len() >= 2 {
                let rss: f64 = f[0].parse().unwrap_or(0.0);
                println!("  RSS {:.1} MB · CPU {}%", rss / 1024.0, f[1]);
            }
        }
        print_ports();
        println!("  log  {}", log_file().display());
    }
    if !others.is_empty() {
        println!(
            "other mailhook serve process(es): {} (`mailhook stop --all` stops them)",
            join_pids(&others)
        );
    }
    Ok(())
}

pub fn logs(_args: &[String]) -> Res {
    let f = log_file();
    if !f.exists() {
        return Err(format!("no log file at {}", f.display()));
    }
    let e = Command::new("tail").arg("-f").arg(&f).exec();
    Err(format!("exec tail: {e}"))
}
