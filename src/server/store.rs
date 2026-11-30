//! In-memory ring buffers for captures, the rule list, and the event bus.

use bytes::Bytes;
use serde::Serialize;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, RwLock};
use tokio::sync::broadcast;

use crate::model::{Hook, Mail, Rule};
use crate::timefmt::now_nanos;

/// One NDJSON line for /tail. Captures have `op == false`; delete, clear and
/// change events only reach subscribers that ask for them (?ops=1).
pub struct Event {
    pub kind: &'static str,
    pub op: bool,
    pub line: Bytes,
}

#[derive(Default)]
struct Inner {
    mails: VecDeque<Arc<Mail>>,
    hooks: VecDeque<Arc<Hook>>,
    rules: Vec<Rule>,
}

pub struct Store {
    inner: RwLock<Inner>,
    cap: usize,
    tx: broadcast::Sender<Arc<Event>>,
    last_id: AtomicI64,
}

impl Store {
    pub fn new(cap: usize) -> Self {
        let (tx, _) = broadcast::channel(64);
        Store {
            inner: RwLock::default(),
            cap,
            tx,
            last_id: AtomicI64::new(0),
        }
    }

    /// Base-36 Unix nanoseconds, bumped so two captures never share an id.
    pub fn new_id(&self) -> String {
        let now = now_nanos();
        let mut last = self.last_id.load(Ordering::Relaxed);
        let id = loop {
            let next = now.max(last + 1);
            match self.last_id.compare_exchange_weak(
                last,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break next,
                Err(cur) => last = cur,
            }
        };
        base36(id as u64)
    }

    // --- mail ---

    pub fn add_mail(&self, m: Mail) {
        let m = Arc::new(m);
        {
            let mut g = self.inner.write().unwrap();
            g.mails.push_back(m.clone());
            while g.mails.len() > self.cap {
                g.mails.pop_front();
            }
        }
        self.publish("mail", &*m);
    }

    pub fn mail_list(&self) -> Vec<Arc<Mail>> {
        self.inner.read().unwrap().mails.iter().cloned().collect()
    }

    pub fn mail_by_id(&self, id: &str) -> Option<Arc<Mail>> {
        self.inner
            .read()
            .unwrap()
            .mails
            .iter()
            .rev()
            .find(|m| m.id == id)
            .cloned()
    }

    pub fn delete_mail(&self, id: &str) -> bool {
        let ok = {
            let mut g = self.inner.write().unwrap();
            match g.mails.iter().position(|m| m.id == id) {
                Some(i) => g.mails.remove(i).is_some(),
                None => false,
            }
        };
        if ok {
            self.publish_op("mail", "delete", id);
        }
        ok
    }

    pub fn clear_mails(&self) {
        self.inner.write().unwrap().mails.clear();
        self.publish_op("mail", "clear", "");
    }

    // --- hook ---

    pub fn add_hook(&self, h: Hook) {
        let h = Arc::new(h);
        {
            let mut g = self.inner.write().unwrap();
            g.hooks.push_back(h.clone());
            while g.hooks.len() > self.cap {
                g.hooks.pop_front();
            }
        }
        self.publish("hook", &*h);
    }

    pub fn hook_list(&self) -> Vec<Arc<Hook>> {
        self.inner.read().unwrap().hooks.iter().cloned().collect()
    }

    pub fn hook_by_id(&self, id: &str) -> Option<Arc<Hook>> {
        self.inner
            .read()
            .unwrap()
            .hooks
            .iter()
            .rev()
            .find(|h| h.id == id)
            .cloned()
    }

    pub fn delete_hook(&self, id: &str) -> bool {
        let ok = {
            let mut g = self.inner.write().unwrap();
            match g.hooks.iter().position(|h| h.id == id) {
                Some(i) => g.hooks.remove(i).is_some(),
                None => false,
            }
        };
        if ok {
            self.publish_op("hook", "delete", id);
        }
        ok
    }

    pub fn clear_hooks(&self) {
        self.inner.write().unwrap().hooks.clear();
        self.publish_op("hook", "clear", "");
    }

    // --- rule ---

    pub fn add_rule(&self, mut r: Rule) -> Rule {
        r.id = self.new_id();
        r.created = now_nanos();
        if r.status == 0 {
            r.status = 200;
        }
        self.inner.write().unwrap().rules.push(r.clone());
        self.publish_op("rule", "change", "");
        r
    }

    pub fn update_rule(&self, mut r: Rule) -> bool {
        let ok = {
            let mut g = self.inner.write().unwrap();
            match g.rules.iter_mut().find(|e| e.id == r.id) {
                Some(existing) => {
                    r.created = existing.created;
                    if r.status == 0 {
                        r.status = 200;
                    }
                    *existing = r;
                    true
                }
                None => false,
            }
        };
        self.publish_op("rule", "change", "");
        ok
    }

    pub fn delete_rule(&self, id: &str) -> bool {
        let ok = {
            let mut g = self.inner.write().unwrap();
            match g.rules.iter().position(|r| r.id == id) {
                Some(i) => {
                    g.rules.remove(i);
                    true
                }
                None => false,
            }
        };
        self.publish_op("rule", "change", "");
        ok
    }

    pub fn clear_rules(&self) {
        self.inner.write().unwrap().rules.clear();
        self.publish_op("rule", "change", "");
    }

    pub fn rule_list(&self) -> Vec<Rule> {
        self.inner.read().unwrap().rules.clone()
    }

    pub fn rule_by_id(&self, id: &str) -> Option<Rule> {
        self.inner
            .read()
            .unwrap()
            .rules
            .iter()
            .find(|r| r.id == id)
            .cloned()
    }

    /// The newest rule matching method+path.
    pub fn match_rule(&self, method: &str, path: &str) -> Option<Rule> {
        let g = self.inner.read().unwrap();
        g.rules
            .iter()
            .rev()
            .find(|r| method_matches(&r.method, method) && path_matches(&r.path, path))
            .cloned()
    }

    // --- pub/sub ---

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<Event>> {
        self.tx.subscribe()
    }

    fn publish<T: Serialize>(&self, kind: &'static str, payload: &T) {
        // Nobody is tailing: skip the serialization entirely.
        if self.tx.receiver_count() == 0 {
            return;
        }
        let mut buf = Vec::with_capacity(512);
        buf.extend_from_slice(b"{\"kind\":\"");
        buf.extend_from_slice(kind.as_bytes());
        buf.extend_from_slice(b"\",\"data\":");
        if serde_json::to_writer(&mut buf, payload).is_err() {
            return;
        }
        buf.extend_from_slice(b"}\n");
        let _ = self.tx.send(Arc::new(Event {
            kind,
            op: false,
            line: buf.into(),
        }));
    }

    fn publish_op(&self, kind: &'static str, op: &str, id: &str) {
        if self.tx.receiver_count() == 0 {
            return;
        }
        let line =
            serde_json::json!({ "kind": kind, "op": op, "data": { "id": id } }).to_string() + "\n";
        let _ = self.tx.send(Arc::new(Event {
            kind,
            op: true,
            line: line.into(),
        }));
    }
}

fn method_matches(pattern: &str, actual: &str) -> bool {
    pattern.is_empty() || pattern == "*" || pattern.eq_ignore_ascii_case(actual)
}

fn path_matches(pattern: &str, actual: &str) -> bool {
    if pattern.is_empty() || pattern == "*" {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix("/*") {
        return actual == prefix
            || (actual.starts_with(prefix) && actual[prefix.len()..].starts_with('/'));
    }
    pattern == actual
}

fn base36(mut n: u64) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".into();
    }
    let mut out = Vec::new();
    while n > 0 {
        out.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rule_matching() {
        assert!(path_matches("/api/*", "/api"));
        assert!(path_matches("/api/*", "/api/x/y"));
        assert!(!path_matches("/api/*", "/apix"));
        assert!(method_matches("post", "POST"));
        assert!(method_matches("*", "GET"));
    }

    #[test]
    fn ids_are_unique() {
        let st = Store::new(10);
        let a = st.new_id();
        let b = st.new_id();
        assert_ne!(a, b);
        assert_eq!(base36(35), "z");
    }
}
