//! User-facing subcommands (serve, mail, hook, rule, tail). Read commands
//! talk to the running daemon over HTTP.

use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::{Read, Write};

use crate::client;
use crate::daemon;
use crate::flags::{self, flag, switch, Def};
use crate::model::{Hook, Link, Mail, Rule};
use crate::server::{self, Config};
use crate::timefmt::local_hms;

type Res = Result<(), String>;

// ---------------------------------------------------------------------------
// Serve (foreground; `start` spawns this as the daemon)
// ---------------------------------------------------------------------------

static SERVE_FLAGS: &[Def] = &[
    flag(
        "smtp",
        server::DEFAULT_SMTP_ADDR,
        "SMTP listen address or port",
    ),
    flag(
        "hook",
        server::DEFAULT_HOOK_ADDR,
        "Webhook receiver listen address or port",
    ),
    flag(
        "api",
        server::DEFAULT_API_ADDR,
        "Query API listen address or port",
    ),
    flag("cap", "500", "Per-stream ring-buffer capacity"),
];

pub fn serve(args: &[String]) -> Res {
    let fs = flags::parse("serve", SERVE_FLAGS, args);
    if let Some(a) = fs.rest.first() {
        return Err(format!(
            "unexpected argument {a:?} (did you mean --smtp/--hook/--api {a}?)"
        ));
    }
    let cfg = Config {
        smtp: fs.str("smtp"),
        hook: fs.str("hook"),
        api: fs.str("api"),
        cap: fs.int("cap").max(0) as usize,
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let res = rt.block_on(server::run(cfg, |c| {
        if let Err(e) = daemon::write_runtime(c) {
            crate::logln!("warn: runtime file: {e}");
        }
    }));
    daemon::remove_runtime();
    res
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Aligns tab-separated cells like Go's tabwriter (padding 2, last cell free).
fn tabwrite(rows: &[Vec<String>]) -> Res {
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut widths = vec![0; cols];
    for r in rows {
        for (i, c) in r.iter().enumerate().take(r.len().saturating_sub(1)) {
            widths[i] = widths[i].max(c.chars().count());
        }
    }
    let mut out = String::new();
    for r in rows {
        for (i, c) in r.iter().enumerate() {
            out.push_str(c);
            if i + 1 < r.len() {
                out.push_str(&" ".repeat(widths[i] - c.chars().count() + 2));
            }
        }
        out.push('\n');
    }
    std::io::stdout()
        .write_all(out.as_bytes())
        .map_err(|e| e.to_string())
}

/// Shortens s to n chars, never splitting a UTF-8 sequence.
fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    if n <= 1 {
        return s.chars().take(n).collect();
    }
    s.chars().take(n - 1).collect::<String>() + "…"
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn or_star(s: &str) -> &str {
    if s.is_empty() {
        "*"
    } else {
        s
    }
}

fn print_json<T: serde::Serialize>(v: &T, pretty: bool) -> Res {
    let s = if pretty {
        serde_json::to_string_pretty(v)
    } else {
        serde_json::to_string(v)
    };
    println!("{}", s.map_err(|e| e.to_string())?);
    Ok(())
}

static LIST_FLAGS: &[Def] = &[switch("j", "JSON output")];

/// The capture named in args, or the newest one.
fn latest_or<T: DeserializeOwned>(list: &str, args: &[String]) -> Result<T, String> {
    if let Some(id) = args.first() {
        return client::get_json(&format!("{list}/{id}"));
    }
    let mut all: Vec<T> = client::get_json(list)?;
    all.pop().ok_or_else(|| "nothing captured yet".to_string())
}

/// Prints the first code, or every link URL, one per line.
fn print_extract(what: &str, codes: &[String], links: &[Link]) -> Res {
    if what == "code" {
        let c = codes.first().ok_or("no code found")?;
        println!("{c}");
        return Ok(());
    }
    if links.is_empty() {
        return Err("no links found".into());
    }
    for l in links {
        println!("{}", l.url);
    }
    Ok(())
}

fn need_id<'a>(args: &'a [String], usage: &str) -> Result<&'a str, String> {
    args.get(1)
        .map(String::as_str)
        .ok_or_else(|| format!("usage: {usage}"))
}

// ---------------------------------------------------------------------------
// Mail
// ---------------------------------------------------------------------------

pub fn mail(args: &[String]) -> Res {
    let Some(sub) = args.first() else {
        return Err(
            "usage: mailhook mail {list|show <id>|code [id]|links [id]|delete <id>|clear}".into(),
        );
    };
    match sub.as_str() {
        "list" | "ls" => {
            let fs = flags::parse("mail-list", LIST_FLAGS, &args[1..]);
            let mails: Vec<Mail> = client::get_json("/mail")?;
            if fs.bool("j") {
                return print_json(&mails, false);
            }
            let mut rows = vec![["ID", "TIME", "FROM", "TO", "SUBJECT"]
                .map(String::from)
                .to_vec()];
            for m in &mails {
                rows.push(vec![
                    m.id.clone(),
                    local_hms(m.time),
                    m.from.clone(),
                    m.to.join(","),
                    truncate(&m.subject, 60),
                ]);
            }
            tabwrite(&rows)
        }
        "code" | "links" => {
            let m: Mail = latest_or("/mail", &args[1..])?;
            print_extract(sub, &m.codes, &m.links)
        }
        "show" => {
            let id = need_id(args, "mailhook mail show <id>")?;
            print_json(&client::get_json::<Mail>(&format!("/mail/{id}"))?, true)
        }
        "delete" | "rm" => client::delete(&format!(
            "/mail/{}",
            need_id(args, "mailhook mail delete <id>")?
        )),
        "clear" => client::delete("/mail"),
        _ => Err(format!("unknown subcommand: {sub}")),
    }
}

// ---------------------------------------------------------------------------
// Hook
// ---------------------------------------------------------------------------

pub fn hook(args: &[String]) -> Res {
    let Some(sub) = args.first() else {
        return Err(
            "usage: mailhook hook {list|show <id>|code [id]|links [id]|delete <id>|clear}".into(),
        );
    };
    match sub.as_str() {
        "list" | "ls" => {
            let fs = flags::parse("hook-list", LIST_FLAGS, &args[1..]);
            let hooks: Vec<Hook> = client::get_json("/hook")?;
            if fs.bool("j") {
                return print_json(&hooks, false);
            }
            let mut rows = vec![
                ["ID", "TIME", "METHOD", "PATH", "STATUS", "BYTES", "MESSAGE"]
                    .map(String::from)
                    .to_vec(),
            ];
            for h in &hooks {
                let msg = match &h.sms {
                    Some(s) if !s.to.is_empty() => format!("{}: {}", s.to, s.text),
                    Some(s) => s.text.clone(),
                    None => String::new(),
                };
                rows.push(vec![
                    h.id.clone(),
                    local_hms(h.time),
                    h.method.clone(),
                    truncate(&h.path, 40),
                    h.status.to_string(),
                    h.body.len().to_string(),
                    truncate(&one_line(&msg), 60),
                ]);
            }
            tabwrite(&rows)
        }
        "code" | "links" => {
            let h: Hook = latest_or("/hook", &args[1..])?;
            print_extract(sub, &h.codes, &h.links)
        }
        "show" => {
            let id = need_id(args, "mailhook hook show <id>")?;
            print_json(&client::get_json::<Hook>(&format!("/hook/{id}"))?, true)
        }
        "delete" | "rm" => client::delete(&format!(
            "/hook/{}",
            need_id(args, "mailhook hook delete <id>")?
        )),
        "clear" => client::delete("/hook"),
        _ => Err(format!("unknown subcommand: {sub}")),
    }
}

// ---------------------------------------------------------------------------
// Rule
// ---------------------------------------------------------------------------

pub fn rule(args: &[String]) -> Res {
    let Some(sub) = args.first() else {
        return Err(
            "usage: mailhook rule {add|list|show <id>|update <id>|delete <id>|clear}".into(),
        );
    };
    match sub.as_str() {
        "add" => rule_write(&args[1..], None),
        "update" => {
            let id = need_id(args, "mailhook rule update <id> [flags]")?;
            rule_write(&args[2..], Some(id))
        }
        "list" | "ls" => {
            let fs = flags::parse("rule-list", LIST_FLAGS, &args[1..]);
            let rules: Vec<Rule> = client::get_json("/rule")?;
            if fs.bool("j") {
                return print_json(&rules, false);
            }
            let mut rows = vec![["ID", "METHOD", "PATH", "STATUS", "DELAY", "BODY"]
                .map(String::from)
                .to_vec()];
            for r in &rules {
                rows.push(vec![
                    r.id.clone(),
                    or_star(&r.method).to_string(),
                    or_star(&r.path).to_string(),
                    r.status.to_string(),
                    format!("{}ms", r.delay_ms),
                    truncate(&r.body, 50),
                ]);
            }
            tabwrite(&rows)
        }
        "show" => {
            let id = need_id(args, "mailhook rule show <id>")?;
            print_json(&client::get_json::<Rule>(&format!("/rule/{id}"))?, true)
        }
        "delete" | "rm" => client::delete(&format!(
            "/rule/{}",
            need_id(args, "mailhook rule delete <id>")?
        )),
        "clear" => client::delete("/rule"),
        _ => Err(format!("unknown subcommand: {sub}")),
    }
}

static RULE_FLAGS: &[Def] = &[
    flag("m", "POST", "HTTP method to match (or '*' for any)"),
    flag("p", "", "path to match (e.g. /sms/send, /api/* or '*')"),
    flag("s", "200", "response status code"),
    flag("b", "", "response body (raw string)"),
    flag("d", "0", "response delay in milliseconds"),
    flag("f", "", "read full rule JSON from file ('-' for stdin)"),
    flag("H", "", "response header 'Key: Value' (repeatable)"),
];

/// Handles both `rule add` and `rule update <id>`.
fn rule_write(args: &[String], id: Option<&str>) -> Res {
    let fs = flags::parse("rule-write", RULE_FLAGS, args);
    let file = fs.str("f");
    let rule = if !file.is_empty() {
        let mut buf = Vec::new();
        let read = if file == "-" {
            std::io::stdin().read_to_end(&mut buf)
        } else {
            std::fs::File::open(&file).and_then(|mut f| f.read_to_end(&mut buf))
        };
        read.map_err(|e| e.to_string())?;
        let mut it = serde_json::Deserializer::from_slice(&buf).into_iter::<Rule>();
        it.next()
            .ok_or("bad rule file: EOF")?
            .map_err(|e| format!("bad rule file: {e}"))?
    } else {
        let mut headers = BTreeMap::new();
        for h in fs.all("H") {
            let (k, v) = h
                .split_once(':')
                .ok_or_else(|| format!("bad header (need 'Key: Value'): {h}"))?;
            headers.insert(k.trim().to_string(), v.trim().to_string());
        }
        Rule {
            method: fs.str("m"),
            path: fs.str("p"),
            status: fs.int("s"),
            body: fs.str("b"),
            delay_ms: fs.int("d"),
            headers,
            ..Default::default()
        }
    };
    if rule.path.is_empty() {
        return Err("rule path is required (use '-p \"*\"' for any path)".into());
    }
    // The server sets id and created; send only what a client would.
    let mut payload = serde_json::to_value(&rule).map_err(|e| e.to_string())?;
    if let Some(o) = payload.as_object_mut() {
        o.remove("id");
        o.remove("created");
    }
    let body = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    let resp = match id {
        None => client::request("POST", "/rule", Some(&body))?,
        Some(id) => client::request("PUT", &format!("/rule/{id}"), Some(&body))?,
    };
    if resp.status == 404 {
        return Err("not found".into());
    }
    let status = resp.status;
    let status_line = resp.status_line.clone();
    let out = resp.body()?;
    if status >= 400 {
        return Err(format!(
            "api {}: {}",
            status_line,
            String::from_utf8_lossy(&out).trim()
        ));
    }
    std::io::stdout().write_all(&out).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Live tail
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct Event {
    kind: String,
    data: Box<serde_json::value::RawValue>,
}

static TAIL_FLAGS: &[Def] = &[
    flag("t", "all", "filter: mail | hook | all"),
    switch("j", "raw NDJSON (no human formatting)"),
];

pub fn tail(args: &[String]) -> Res {
    let fs = flags::parse("tail", TAIL_FLAGS, args);
    let raw = fs.bool("j");
    let mut out = std::io::stdout();
    for line in client::stream_lines(&format!("/tail?kind={}", fs.str("t")))? {
        let line = line.map_err(|e| e.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        let e: Event = serde_json::from_str(&line).map_err(|e| e.to_string())?;
        if raw {
            let _ = writeln!(out, "{}", e.data.get());
            let _ = out.flush();
            continue;
        }
        match e.kind.as_str() {
            "mail" => {
                let Ok(m) = serde_json::from_str::<Mail>(e.data.get()) else {
                    continue;
                };
                let _ = writeln!(
                    out,
                    "[{}] MAIL {}  {} → {}  {}",
                    local_hms(m.time),
                    m.id,
                    m.from,
                    m.to.join(","),
                    truncate(&m.subject, 60)
                );
            }
            "hook" => {
                let Ok(h) = serde_json::from_str::<Hook>(e.data.get()) else {
                    continue;
                };
                let _ = writeln!(
                    out,
                    "[{}] HOOK {}  {} {}  ({}B)",
                    local_hms(h.time),
                    h.id,
                    h.method,
                    h.path,
                    h.body.len()
                );
            }
            _ => {}
        }
        let _ = out.flush();
    }
    Ok(())
}
