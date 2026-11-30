//! mailhook — local SMTP catcher + HTTP webhook inspector (Rust port).

mod cli;
mod client;
mod daemon;
mod flags;
mod model;
mod server;
mod timefmt;

/// Log line with Go's log.Ltime prefix ("15:04:05 ").
#[macro_export]
macro_rules! logln {
    ($($arg:tt)*) => {
        eprintln!("{} {}", $crate::timefmt::local_hms($crate::timefmt::now_nanos()), format!($($arg)*))
    };
}

const VERSION: &str = match option_env!("MAILHOOK_VERSION") {
    Some(v) => v,
    None => concat!("v", env!("CARGO_PKG_VERSION"), "-rust"),
};
const COMMIT: &str = match option_env!("MAILHOOK_COMMIT") {
    Some(v) => v,
    None => "none",
};
const DATE: &str = match option_env!("MAILHOOK_DATE") {
    Some(v) => v,
    None => "unknown",
};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let Some(cmd) = args.get(1) else {
        usage();
        std::process::exit(2);
    };
    let rest = &args[2..];
    let res = match cmd.as_str() {
        "serve" => cli::serve(rest),
        "start" => daemon::start(rest),
        "stop" => daemon::stop(rest),
        "restart" => daemon::restart(rest),
        "status" => daemon::status(rest),
        "logs" => daemon::logs(rest),
        "mail" => cli::mail(rest),
        "hook" => cli::hook(rest),
        "rule" => cli::rule(rest),
        "tail" => cli::tail(rest),
        "-v" | "--version" | "version" => {
            println!("mailhook {VERSION} (commit {COMMIT}, built {DATE})");
            return;
        }
        "-h" | "--help" | "help" => {
            usage();
            return;
        }
        _ => {
            usage();
            std::process::exit(2);
        }
    };
    if let Err(e) = res {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn usage() {
    eprintln!(
        "mailhook — local SMTP catcher + HTTP webhook inspector

Default ports:
  SMTP  127.0.0.1:7725
  HOOK  127.0.0.1:7790  (any HTTP method)
  API   127.0.0.1:7791
  UI    http://127.0.0.1:7791/

Daemon lifecycle:
  mailhook start   [serve flags]    start in background
  mailhook stop    [--all]          stop background daemon (--all: every instance)
  mailhook restart [serve flags]    stop then start (keeps current ports)
  mailhook status                   show pid, RSS, CPU, ports
  mailhook logs                     tail -f the daemon log
  mailhook serve   [flags]          run in foreground

Serve flags (address or bare port, e.g. --smtp 2525):
  --smtp ADDR  --hook ADDR  --api ADDR  --cap N

Inspection (talks to a running daemon over HTTP):
  mailhook mail  list  [-j] | show <id> | delete <id> | clear
  mailhook mail  code  [id]   first OTP-like code (default: newest mail)
  mailhook mail  links [id]   URLs in the body, one per line
  mailhook hook  list  [-j] | show <id> | code [id] | links [id] | delete <id> | clear
  mailhook rule  add   [-m METHOD] [-p PATH] [-s STATUS] [-b BODY]
                       [-H 'K: V']  [-d MS]  [-f FILE]
  mailhook rule  list  [-j] | show <id> | update <id> | delete <id> | clear
  mailhook tail        [-t mail|hook|all] [-j]

Other:
  mailhook version                  print version, commit and build date

Docs:
  README.md          install + quick start
  docs/cli.md        full CLI reference
  docs/api.md        HTTP API
  docs/rules.md      mock-response rules
  docs/integration.md  WSO2 IS pack integration"
    );
}
