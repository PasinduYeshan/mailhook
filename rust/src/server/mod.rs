//! Runs the SMTP catcher, HTTP webhook receiver and Query API in one process.

pub mod extract;
pub mod mime;
pub mod smtp;
pub mod store;
pub mod web;

use std::sync::Arc;
use tokio::net::TcpListener;

// Defaults sit in the quiet 77xx block, below every OS ephemeral range and
// clear of common dev tools (Mailpit/MailHog 1025/8025, Couchbase 8091).
pub const DEFAULT_SMTP_ADDR: &str = "127.0.0.1:7725";
pub const DEFAULT_HOOK_ADDR: &str = "127.0.0.1:7790";
pub const DEFAULT_API_ADDR: &str = "127.0.0.1:7791";
pub const DEFAULT_CAP: usize = 500;

#[derive(Clone, Debug)]
pub struct Config {
    pub smtp: String,
    pub hook: String,
    pub api: String,
    pub cap: usize,
}

/// Turns a bare port ("2525") into "127.0.0.1:2525".
pub fn normalize_addr(s: &str) -> String {
    if !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()) {
        format!("127.0.0.1:{s}")
    } else {
        s.to_string()
    }
}

/// Binds all three listeners (failing fast on a busy port), calls
/// `on_ready` with the bound addresses, then serves until SIGINT/SIGTERM.
pub async fn run(mut cfg: Config, on_ready: impl FnOnce(&Config)) -> Result<(), String> {
    if cfg.cap == 0 {
        cfg.cap = DEFAULT_CAP;
    }
    let mut lns = Vec::new();
    for (name, addr) in [
        ("smtp", &mut cfg.smtp),
        ("hook", &mut cfg.hook),
        ("api", &mut cfg.api),
    ] {
        *addr = normalize_addr(addr);
        let ln = TcpListener::bind(addr.as_str()).await.map_err(|e| {
            format!("{name}: listen tcp {addr}: {e} (pick another with --{name} <port>)")
        })?;
        *addr = ln
            .local_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|_| addr.clone());
        lns.push(ln);
    }
    let st = Arc::new(store::Store::new(cfg.cap));
    on_ready(&cfg);

    let api = lns.pop().unwrap();
    let hook = lns.pop().unwrap();
    let smtp = lns.pop().unwrap();
    tokio::spawn(smtp::run(smtp, st.clone()));
    tokio::spawn(web::run_hook(hook, st.clone()));
    tokio::spawn(web::run_api(api, cfg.clone(), st));

    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
    let mut int = signal(SignalKind::interrupt()).map_err(|e| e.to_string())?;
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
    Ok(())
}
