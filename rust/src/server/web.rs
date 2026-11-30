//! The webhook receiver and the Query API (which also serves the web UI).

use bytes::Bytes;
use futures_util::stream;
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Full, StreamBody};
use hyper::body::{Body as _, Frame, Incoming};
use hyper::header::{HeaderName, HeaderValue, CONTENT_TYPE, HOST};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::broadcast::error::RecvError;

use super::extract::{enrich_hook, parse_query};
use super::mime::{canonical_key, format_disposition};
use super::store::Store;
use super::Config;
use crate::model::{Hook, Rule};
use crate::timefmt::now_nanos;

type Body = UnsyncBoxBody<Bytes, Infallible>;
type Resp = Response<Body>;

const UI_HTML: &str = include_str!("../../../internal/server/ui.html");
const MAX_HOOK_BODY: usize = 5 << 20;

fn full(b: impl Into<Bytes>) -> Body {
    Full::new(b.into()).boxed_unsync()
}

fn respond(status: StatusCode, ctype: &str, body: impl Into<Bytes>) -> Resp {
    let mut r = Response::new(full(body));
    *r.status_mut() = status;
    if !ctype.is_empty() {
        r.headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_str(ctype).unwrap());
    }
    r
}

/// Go's http.Error.
fn error(status: StatusCode, msg: &str) -> Resp {
    let mut r = respond(status, "text/plain; charset=utf-8", format!("{msg}\n"));
    r.headers_mut().insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    r
}

fn not_found() -> Resp {
    error(StatusCode::NOT_FOUND, "404 page not found")
}

fn no_content() -> Resp {
    respond(StatusCode::NO_CONTENT, "", Bytes::new())
}

fn json<T: serde::Serialize + ?Sized>(v: &T) -> Resp {
    json_status(StatusCode::OK, v)
}

fn json_status<T: serde::Serialize + ?Sized>(status: StatusCode, v: &T) -> Resp {
    let mut buf = serde_json::to_vec(v).unwrap_or_default();
    buf.push(b'\n');
    respond(status, "application/json", buf)
}

/// A JSON array streamed in ~64 KiB chunks, so a large list is never held
/// whole in memory and the first bytes go out right away.
fn json_list<T: serde::Serialize + Send + Sync + 'static>(items: Vec<Arc<T>>) -> Resp {
    const CHUNK: usize = 64 * 1024;
    let chunks = stream::unfold((items, 0usize, false), |(items, mut i, done)| async move {
        if done {
            return None;
        }
        let mut buf = Vec::with_capacity(CHUNK + CHUNK / 4);
        if i == 0 {
            buf.push(b'[');
        }
        while i < items.len() && buf.len() < CHUNK {
            if i > 0 {
                buf.push(b',');
            }
            let _ = serde_json::to_writer(&mut buf, &*items[i]);
            i += 1;
        }
        let done = i >= items.len();
        if done {
            buf.extend_from_slice(b"]\n");
        }
        Some((
            Ok::<_, Infallible>(Frame::data(Bytes::from(buf))),
            (items, i, done),
        ))
    });
    let mut r = Response::new(StreamBody::new(chunks).boxed_unsync());
    r.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    r
}

/// Accepts connections forever, serving each with `handler`.
async fn serve<F, Fut>(ln: TcpListener, handler: F)
where
    F: Fn(Request<Incoming>, SocketAddr) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = Resp> + Send + 'static,
{
    loop {
        let (conn, peer) = match ln.accept().await {
            Ok(c) => c,
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
        };
        let _ = conn.set_nodelay(true);
        let handler = handler.clone();
        tokio::spawn(async move {
            let svc = service_fn(move |req| {
                let fut = handler(req, peer);
                async move { Ok::<_, Infallible>(fut.await) }
            });
            let _ = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(10))
                .title_case_headers(true)
                .serve_connection(TokioIo::new(conn), svc)
                .await;
        });
    }
}

// ---------------------------------------------------------------------------
// Webhook receiver
// ---------------------------------------------------------------------------

pub async fn run_hook(ln: TcpListener, st: Arc<Store>) {
    crate::logln!(
        "hook  listening on {}",
        ln.local_addr().map(|a| a.to_string()).unwrap_or_default()
    );
    serve(ln, move |req, peer| hook(req, peer, st.clone())).await
}

/// Reads at most `limit` bytes of the body; the rest is dropped.
async fn read_limited(mut body: Incoming, limit: usize) -> Vec<u8> {
    let cap = body
        .size_hint()
        .exact()
        .map_or(0, |n| (n as usize).min(limit));
    let mut out = Vec::with_capacity(cap);
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else { break };
        if let Ok(data) = frame.into_data() {
            let room = limit - out.len();
            out.extend_from_slice(&data[..data.len().min(room)]);
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

fn percent_decode_path(p: &str) -> String {
    if !p.contains('%') {
        return p.to_string();
    }
    let b = p.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (
                (b[i + 1] as char).to_digit(16),
                (b[i + 2] as char).to_digit(16),
            ) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn hook(req: Request<Incoming>, peer: SocketAddr, st: Arc<Store>) -> Resp {
    let (parts, body) = req.into_parts();
    let raw = read_limited(body, MAX_HOOK_BODY).await;
    let (body, valid) = match String::from_utf8(raw) {
        Ok(s) => (s, true),
        Err(e) => (String::from_utf8_lossy(e.as_bytes()).into_owned(), false),
    };
    let mut headers: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, value) in &parts.headers {
        if name == HOST {
            continue;
        }
        headers
            .entry(canonical_key(name.as_str()))
            .or_default()
            .push(String::from_utf8_lossy(value.as_bytes()).into_owned());
    }
    let method = parts.method.as_str().to_string();
    let path = percent_decode_path(parts.uri.path());
    let mut h = Hook {
        id: st.new_id(),
        time: now_nanos(),
        method,
        path,
        query: parts.uri.query().unwrap_or("").to_string(),
        headers,
        body,
        remote: peer.to_string(),
        status: 200,
        ..Default::default()
    };
    enrich_hook(&mut h, valid);

    // Beeceptor-style: a matching rule supplies the response.
    let rule = st.match_rule(&h.method, &h.path);
    if let Some(r) = &rule {
        h.rule = r.id.clone();
        if r.status != 0 {
            h.status = r.status;
        }
    }
    let id = h.id.clone();
    let status = h.status;
    st.add_hook(h);

    let Some(rule) = rule else {
        let mut r = respond(
            StatusCode::OK,
            "application/json",
            format!("{{\"id\":\"{id}\",\"received\":true}}\n"),
        );
        r.headers_mut()
            .insert("x-mailhook-id", HeaderValue::from_str(&id).unwrap());
        return r;
    };
    if rule.delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(rule.delay_ms as u64)).await;
    }
    let mut r = Response::new(full(rule.body.clone()));
    *r.status_mut() = StatusCode::from_u16(status as u16).unwrap_or(StatusCode::OK);
    let hm = r.headers_mut();
    for (k, v) in &rule.headers {
        if let (Ok(k), Ok(v)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            hm.insert(k, v);
        }
    }
    if !hm.contains_key(CONTENT_TYPE) && !rule.body.is_empty() {
        let t = rule.body.trim();
        let ct = if t.starts_with('{') || t.starts_with('[') {
            "application/json"
        } else {
            "text/plain; charset=utf-8"
        };
        hm.insert(CONTENT_TYPE, HeaderValue::from_static(ct));
    }
    hm.insert("x-mailhook-id", HeaderValue::from_str(&id).unwrap());
    if let Ok(v) = HeaderValue::from_str(&rule.id) {
        hm.insert("x-mailhook-rule", v);
    }
    r
}

// ---------------------------------------------------------------------------
// Query API
// ---------------------------------------------------------------------------

struct Api {
    st: Arc<Store>,
    page: Bytes,
}

/// Swaps a wildcard host for loopback so the address is dialable.
fn local_addr(addr: &str) -> String {
    match addr.parse::<SocketAddr>() {
        Ok(mut a) if a.ip().is_unspecified() => {
            a.set_ip([127, 0, 0, 1].into());
            a.to_string()
        }
        _ => addr.to_string(),
    }
}

fn port_of(addr: &str) -> String {
    addr.rsplit_once(':')
        .map_or(addr.to_string(), |(_, p)| format!(":{p}"))
}

pub async fn run_api(ln: TcpListener, cfg: Config, st: Arc<Store>) {
    crate::logln!(
        "api   listening on {}",
        ln.local_addr().map(|a| a.to_string()).unwrap_or_default()
    );
    let page = UI_HTML
        .replace("{{SMTP}}", &port_of(&cfg.smtp))
        .replace("{{HOOK}}", &port_of(&cfg.hook))
        .replace("{{API}}", &port_of(&cfg.api))
        .replace("{{SMTP_ADDR}}", &local_addr(&cfg.smtp))
        .replace("{{HOOK_URL}}", &format!("http://{}", local_addr(&cfg.hook)))
        .replace("{{CAP}}", &cfg.cap.to_string());
    let api = Arc::new(Api {
        st,
        page: Bytes::from(page),
    });
    serve(ln, move |req, _| api_route(req, api.clone())).await
}

#[allow(clippy::result_large_err)] // the error is a ready response, built once
async fn read_rule(req: Request<Incoming>) -> Result<Rule, Resp> {
    let body = req
        .into_body()
        .collect()
        .await
        .map(|b| b.to_bytes())
        .unwrap_or_default();
    // Like Go's json.Decoder: decode the first value, ignore anything after.
    let mut it = serde_json::Deserializer::from_slice(&body).into_iter::<Rule>();
    match it.next() {
        Some(Ok(r)) => Ok(r),
        Some(Err(e)) => Err(error(StatusCode::BAD_REQUEST, &format!("bad json: {e}"))),
        None => Err(error(StatusCode::BAD_REQUEST, "bad json: EOF")),
    }
}

async fn api_route(req: Request<Incoming>, api: Arc<Api>) -> Resp {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let segs: Vec<&str> = path[1.min(path.len())..].split('/').collect();
    let get = method == Method::GET || method == Method::HEAD;
    let del = method == Method::DELETE;
    let st = &api.st;
    let not_allowed = || error(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed");

    match segs.as_slice() {
        [""] | ["ui"] if get => {
            let mut r = respond(StatusCode::OK, "text/html; charset=utf-8", api.page.clone());
            r.headers_mut()
                .insert("cache-control", HeaderValue::from_static("no-store"));
            r
        }
        ["healthz"] if get => respond(StatusCode::OK, "text/plain; charset=utf-8", "ok\n"),

        ["mail"] if get => json_list(st.mail_list()),
        ["mail"] if del => {
            st.clear_mails();
            no_content()
        }
        ["mail", id] if get => st.mail_by_id(id).map_or_else(not_found, |m| json(&*m)),
        ["mail", id] if del => {
            if st.delete_mail(id) {
                no_content()
            } else {
                not_found()
            }
        }
        ["mail", id, "eml"] if get => match st.mail_by_id(id) {
            Some(m) => {
                let mut r = respond(StatusCode::OK, "message/rfc822", m.raw.clone());
                let disp = format_disposition("attachment", &format!("{}.eml", m.id));
                r.headers_mut()
                    .insert("content-disposition", HeaderValue::from_str(&disp).unwrap());
                r
            }
            None => not_found(),
        },
        ["mail", id, "part", n] if get => {
            let m = st.mail_by_id(id);
            let n = n.parse::<usize>().ok();
            let (Some(m), Some(n)) = (m, n) else {
                return not_found();
            };
            if n >= m.parts.len() {
                return not_found();
            }
            let a = &m.attachments[n];
            let download = req
                .uri()
                .query()
                .is_some_and(|q| parse_query(q).0.contains_key("download"));
            let mut disp = if download { "attachment" } else { "inline" }.to_string();
            if !a.filename.is_empty() {
                disp = format_disposition(&disp, &a.filename);
            }
            let mut r = respond(StatusCode::OK, "", m.parts[n].clone());
            let hm = r.headers_mut();
            if let Ok(v) = HeaderValue::from_str(&a.content_type) {
                hm.insert(CONTENT_TYPE, v);
            }
            if let Ok(v) = HeaderValue::from_str(&disp) {
                hm.insert("content-disposition", v);
            }
            // Parts come from untrusted mail: never let them run script on this origin.
            hm.insert(
                "content-security-policy",
                HeaderValue::from_static("sandbox"),
            );
            hm.insert(
                "x-content-type-options",
                HeaderValue::from_static("nosniff"),
            );
            r
        }

        ["hook"] if get => json_list(st.hook_list()),
        ["hook"] if del => {
            st.clear_hooks();
            no_content()
        }
        ["hook", id] if get => st.hook_by_id(id).map_or_else(not_found, |h| json(&*h)),
        ["hook", id] if del => {
            if st.delete_hook(id) {
                no_content()
            } else {
                not_found()
            }
        }

        ["rule"] if get => json(&st.rule_list()),
        ["rule"] if method == Method::POST => match read_rule(req).await {
            Ok(r) if r.path.is_empty() => error(
                StatusCode::BAD_REQUEST,
                r#"rule.path is required (use "*" for any)"#,
            ),
            Ok(r) => json_status(StatusCode::CREATED, &st.add_rule(r)),
            Err(resp) => resp,
        },
        ["rule"] if del => {
            st.clear_rules();
            no_content()
        }
        ["rule", id] if get => st.rule_by_id(id).map_or_else(not_found, |r| json(&r)),
        ["rule", id] if method == Method::PUT => {
            let id = id.to_string();
            match read_rule(req).await {
                Ok(mut r) => {
                    r.id = id.clone();
                    if !st.update_rule(r) {
                        return not_found();
                    }
                    json(&st.rule_by_id(&id))
                }
                Err(resp) => resp,
            }
        }
        ["rule", id] if del => {
            if st.delete_rule(id) {
                no_content()
            } else {
                not_found()
            }
        }

        ["tail"] if get => tail(req.uri().query().unwrap_or(""), st),

        ["" | "ui" | "healthz" | "mail" | "hook" | "rule" | "tail"]
        | ["mail" | "hook" | "rule", _]
        | ["mail", _, "eml"]
        | ["mail", _, "part", _] => not_allowed(),
        _ => not_found(),
    }
}

/// Live NDJSON stream of captures (and, with ops=1, deletes/clears/changes).
fn tail(query: &str, st: &Store) -> Resp {
    let (q, _) = parse_query(query);
    let kind = q
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let ops = q.get("ops").and_then(|v| v.as_str()) == Some("1");
    let rx = st.subscribe();
    let events = stream::unfold(rx, move |mut rx| {
        let kind = kind.clone();
        async move {
            loop {
                match rx.recv().await {
                    Ok(e) => {
                        if (e.op && !ops) || (!kind.is_empty() && kind != "all" && kind != e.kind) {
                            continue;
                        }
                        return Some((Ok::<_, Infallible>(Frame::data(e.line.clone())), rx));
                    }
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => return None,
                }
            }
        }
    });
    let mut r = Response::new(StreamBody::new(events).boxed_unsync());
    r.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-ndjson"),
    );
    r
}
