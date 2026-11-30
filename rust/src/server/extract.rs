//! Pulls one-time codes, links and SMS fields out of captures.

use regex::Regex;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::LazyLock;

use crate::model::{Hook, Link, Mail, Sms};

const MAX_LINKS: usize = 50;

/// Compiles a pattern written in Go RE2 syntax with Go's ASCII meaning of
/// `\b`, `\s`, `\w` and `\D` (Rust's are Unicode-aware by default).
fn re(p: &str) -> Regex {
    let p = p
        .replace(r"\b", r"(?-u:\b)")
        .replace(r"\s", r"[\t\n\f\r ]")
        .replace(r"\w", "[0-9A-Za-z_]")
        .replace(r"\D", "[^0-9]");
    Regex::new(&p).expect("valid regex")
}

macro_rules! lazy_re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| re($pat));
    };
}

lazy_re!(
    RE_DROP,
    r#"(?is)<!--.*?-->|<(?:script|style|head|title)\b[^>]*>.*?</(?:script|style|head|title)\s*>"#
);
lazy_re!(
    RE_BLOCK,
    r"(?i)<(?:br|/?p|/?div|/?tr|/?h[1-6]|/?li|/?table|/?blockquote)\b[^>]*>"
);
lazy_re!(RE_TAG, r"(?s)<[^>]*>");
lazy_re!(RE_ANCHOR, r"(?is)<a\b([^>]*)>(.*?)</a\s*>");
lazy_re!(
    RE_HREF,
    r#"(?is)\bhref\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'>]+))"#
);
lazy_re!(RE_URL, r#"(?i)\bhttps?://[^\s<>"'`]+"#);
lazy_re!(RE_HSPACE, r"[ \t\f\v\r\x{00a0}]+");
lazy_re!(
    RE_CODE_KW,
    r"(?i)\b(?:code|otp|pin|passcode|password|one[- ]?time|verification|verify|token)\D{0,40}?\b([0-9]{3}[- ][0-9]{3}|[0-9]{4,10})\b"
);
lazy_re!(RE_CODE_SIX, r"\b([0-9]{6})\b");
lazy_re!(
    RE_XML_TEXT,
    r"(?is)<(?:[\w.-]+:)?([\w.-]+)\b[^>]*>([^<]*)</"
);
lazy_re!(RE_FORMISH, r"^[^=&\s]+=[^&\s]*(?:&[^=&\s]+=[^&\s]*)*$");

fn unescape_html(s: &str) -> String {
    html_escape::decode_html_entities(s).into_owned()
}

/// Reduces an HTML document to readable plain text.
pub fn html_to_text(s: &str) -> String {
    let s = RE_DROP.replace_all(s, " ");
    let s = RE_BLOCK.replace_all(&s, "\n");
    let s = RE_TAG.replace_all(&s, "");
    let s = unescape_html(&s);
    let mut out: Vec<String> = Vec::new();
    let mut blank = false;
    for ln in s.split('\n') {
        let ln = RE_HSPACE.replace_all(ln, " ");
        let ln = ln.trim();
        if ln.is_empty() {
            blank = !out.is_empty();
            continue;
        }
        if blank {
            out.push(String::new());
            blank = false;
        }
        out.push(ln.to_string());
    }
    out.join("\n")
}

fn collapse(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Drops punctuation that usually ends a sentence, not a URL.
fn trim_url(mut u: &str) -> &str {
    loop {
        let mut t = u.trim_end_matches(|c| ".,;:!?'\"".contains(c));
        if t.ends_with(')') && !t.contains('(') {
            t = &t[..t.len() - 1];
        }
        if t.ends_with(']') && !t.contains('[') {
            t = &t[..t.len() - 1];
        }
        if t == u {
            return u;
        }
        u = t;
    }
}

#[derive(Default)]
struct LinkSet {
    links: Vec<Link>,
    seen: HashMap<String, usize>,
}

impl LinkSet {
    fn add(&mut self, u: &str, text: &str) {
        let u = u.trim();
        if u.is_empty() || u.starts_with('#') || self.links.len() >= MAX_LINKS {
            return;
        }
        let low = u.to_lowercase();
        if ["javascript:", "cid:", "data:", "about:"]
            .iter()
            .any(|p| low.starts_with(p))
        {
            return;
        }
        let text = if text == u || text == u.strip_prefix("mailto:").unwrap_or(u) {
            ""
        } else {
            text
        };
        if let Some(&i) = self.seen.get(u) {
            if self.links[i].text.is_empty() {
                self.links[i].text = text.to_string();
            }
            return;
        }
        self.seen.insert(u.to_string(), self.links.len());
        self.links.push(Link {
            url: u.to_string(),
            text: text.to_string(),
        });
    }

    fn add_text(&mut self, s: &str) {
        for m in RE_URL.find_iter(s) {
            self.add(trim_url(m.as_str()), "");
        }
    }
}

/// Anchors from `html`, then bare URLs from its text and from `texts`.
pub fn extract_links(html: &str, texts: &[&str]) -> Vec<Link> {
    let mut ls = LinkSet::default();
    if !html.is_empty() {
        let clean = RE_DROP.replace_all(html, " ");
        for m in RE_ANCHOR.captures_iter(&clean) {
            let Some(h) = RE_HREF.captures(&m[1]) else {
                continue;
            };
            let href: String = (1..=3)
                .filter_map(|i| h.get(i))
                .map(|g| g.as_str())
                .collect();
            ls.add(&unescape_html(&href), &collapse(&html_to_text(&m[2])));
        }
        ls.add_text(&html_to_text(html));
    }
    for t in texts {
        ls.add_text(t);
    }
    ls.links
}

/// Likely one-time codes, preferring numbers near words such as "code" or
/// "OTP"; URLs are ignored.
pub fn extract_codes(text: &str) -> Vec<String> {
    let text = RE_URL.replace_all(text, " ");
    fn add(codes: &mut Vec<String>, c: &str) {
        if codes.len() < 3 && !codes.iter().any(|x| x == c) {
            codes.push(c.to_string());
        }
    }
    let mut codes: Vec<String> = Vec::new();
    for m in RE_CODE_KW.captures_iter(&text) {
        add(&mut codes, &m[1]);
    }
    if codes.is_empty() {
        for m in RE_CODE_SIX.captures_iter(&text) {
            add(&mut codes, &m[1]);
        }
    }
    codes
}

// ---------------------------------------------------------------------------
// SMS detection for webhooks
// ---------------------------------------------------------------------------

const SMS_TEXT_KEYS: &[&str] = &[
    "text",
    "message",
    "msg",
    "body",
    "content",
    "sms",
    "smstext",
    "smsbody",
    "messagetext",
    "messagebody",
    "textmessage",
];
const SMS_TO_KEYS: &[&str] = &[
    "to",
    "recipient",
    "recipients",
    "phone",
    "phonenumber",
    "mobile",
    "mobilenumber",
    "msisdn",
    "destination",
    "destinations",
    "number",
    "receiver",
    "tonumber",
    "dest",
];
const SMS_FROM_KEYS: &[&str] = &[
    "from",
    "sender",
    "senderid",
    "source",
    "originator",
    "fromnumber",
];

fn norm_key(k: &str) -> String {
    k.to_lowercase()
        .chars()
        .filter(|c| !matches!(c, '_' | '-' | ' '))
        .collect()
}

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn phone_value(v: &Value) -> Option<String> {
    if let Some(s) = scalar(v) {
        return Some(s);
    }
    let arr = v.as_array()?;
    let parts = arr.iter().map(scalar).collect::<Option<Vec<_>>>()?;
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// Breadth-first search for the best-ranked key whose value `accept` takes,
/// so top-level fields win over nested ones.
fn find_key(root: &Value, keys: &[&str], accept: fn(&Value) -> Option<String>) -> String {
    let mut level: Vec<&Value> = vec![root];
    let mut depth = 0;
    while !level.is_empty() && depth < 8 {
        let mut best: Option<String> = None;
        let mut best_rank = keys.len();
        let mut next: Vec<&Value> = Vec::new();
        for v in &level {
            match v {
                Value::Object(m) => {
                    // serde_json's Map is a BTreeMap: keys come sorted, like Go's sort.Strings.
                    for (k, val) in m {
                        let nk = norm_key(k);
                        if let Some(r) = keys.iter().position(|x| *x == nk) {
                            if r < best_rank {
                                if let Some(s) = accept(val) {
                                    best = Some(s);
                                    best_rank = r;
                                }
                            }
                        }
                        next.push(val);
                    }
                }
                Value::Array(a) => next.extend(a.iter()),
                _ => {}
            }
        }
        if let Some(b) = best.filter(|b| !b.is_empty()) {
            return b;
        }
        level = next;
        depth += 1;
    }
    String::new()
}

fn sms_from_map(m: &Value) -> Option<Sms> {
    let text = find_key(m, SMS_TEXT_KEYS, scalar);
    if text.is_empty() {
        return None;
    }
    Some(Sms {
        text,
        to: find_key(m, SMS_TO_KEYS, phone_value),
        from: find_key(m, SMS_FROM_KEYS, scalar),
    })
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Like Go's url.QueryUnescape: '+' is a space, bad escapes fail.
pub fn query_unescape(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                let hi = hex_val(*b.get(i + 1)?)?;
                let lo = hex_val(*b.get(i + 2)?)?;
                out.push(hi << 4 | lo);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

/// Like Go's url.ParseQuery, keeping the first value per key. The flag is
/// false when any pair failed to parse.
pub fn parse_query(q: &str) -> (Map<String, Value>, bool) {
    let mut m = Map::new();
    let mut ok = true;
    for part in q.split('&') {
        if part.is_empty() {
            continue;
        }
        if part.contains(';') {
            ok = false;
            continue;
        }
        let (k, v) = part.split_once('=').unwrap_or((part, ""));
        let (Some(k), Some(v)) = (query_unescape(k), query_unescape(v)) else {
            ok = false;
            continue;
        };
        m.entry(k).or_insert(Value::String(v));
    }
    (m, ok)
}

/// Treats a short, printable body as the message itself.
fn plain_sms(b: &str, valid_utf8: bool) -> Option<Sms> {
    if b.len() > 2000 || !valid_utf8 {
        return None;
    }
    if b.chars()
        .any(|r| r < '\u{20}' && !matches!(r, '\n' | '\r' | '\t'))
    {
        return None;
    }
    Some(Sms {
        text: b.to_string(),
        ..Default::default()
    })
}

/// Guesses the message text, recipient and sender of a webhook from JSON,
/// form, XML or plain-text bodies, then the query string.
pub fn extract_sms(content_type: &str, body: &str, query: &str, valid_utf8: bool) -> Option<Sms> {
    let b = body.trim();
    let ct = content_type.to_lowercase();
    let mut sms = if b.is_empty() {
        None
    } else if b.starts_with('{') || b.starts_with('[') {
        match serde_json::from_str::<Value>(b) {
            Ok(v @ Value::Object(_)) => sms_from_map(&v),
            Ok(v) => {
                let mut m = Map::new();
                m.insert("_".into(), v);
                sms_from_map(&Value::Object(m))
            }
            Err(_) => plain_sms(b, valid_utf8),
        }
    } else if RE_FORMISH.is_match(b) {
        match parse_query(b) {
            (m, true) => sms_from_map(&Value::Object(m)),
            _ => None,
        }
    } else if ct.contains("x-www-form-urlencoded") {
        plain_sms(b, valid_utf8) // e.g. curl -d 'text' without a key
    } else if b.starts_with('<') {
        let mut m = Map::new();
        for x in RE_XML_TEXT.captures_iter(b) {
            let t = unescape_html(&x[2]);
            let t = t.trim();
            if !t.is_empty() && !m.contains_key(&x[1]) {
                m.insert(x[1].to_string(), Value::String(t.to_string()));
            }
        }
        sms_from_map(&Value::Object(m))
    } else {
        plain_sms(b, valid_utf8)
    };
    let (q, ok) = parse_query(query);
    if ok && !q.is_empty() {
        let q = Value::Object(q);
        match sms.as_mut() {
            None => sms = sms_from_map(&q),
            Some(s) => {
                if s.to.is_empty() {
                    s.to = find_key(&q, SMS_TO_KEYS, phone_value);
                }
                if s.from.is_empty() {
                    s.from = find_key(&q, SMS_FROM_KEYS, scalar);
                }
            }
        }
    }
    sms
}

/// Fills the derived SMS, links and codes fields.
pub fn enrich_hook(h: &mut Hook, body_valid_utf8: bool) {
    let ct = h
        .headers
        .get("Content-Type")
        .and_then(|v| v.first())
        .map(String::as_str)
        .unwrap_or("");
    h.sms = extract_sms(ct, &h.body, &h.query, body_valid_utf8);
    if let Some(sms) = &h.sms {
        h.links = extract_links("", &[&sms.text]);
        h.codes = extract_codes(&sms.text);
        return;
    }
    let q = query_unescape(&h.query).unwrap_or_default();
    let body = if h.body.contains("\\/") {
        h.body.replace("\\/", "/")
    } else {
        h.body.clone()
    };
    h.links = extract_links("", &[&body, &q]);
}

/// Fills the derived links and codes fields.
pub fn enrich_mail(m: &mut Mail) {
    let text = if m.text.is_empty() && !m.html.is_empty() {
        html_to_text(&m.html)
    } else {
        m.text.clone()
    };
    m.links = extract_links(&m.html, &[&m.text]);
    m.codes = extract_codes(&format!("{}\n{}", m.subject, text));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes() {
        let cases: &[(&str, &str, &[&str])] = &[
            ("sms", "Your verification code is: 175117. It expires in 2 minutes.", &["175117"]),
            ("dashed", "Your code is 123-456", &["123-456"]),
            ("subject", "OTP 482913\nCode: 482913", &["482913"]),
            (
                "far keyword",
                "Use the following code to complete your verification:\n622681\nThis code will expire in 2 minutes.",
                &["622681"],
            ),
            ("accented", "Votre code de vérification est : 384021", &["384021"]),
            ("bare six digits", "just some text 555123", &["555123"]),
            ("ignores urls", "Reset: https://x.test/reset?code=998877 now", &[]),
            ("ignores long numbers", "Call +94771234567 for your code", &[]),
            ("no code", "Nightly build #4521 passed", &[]),
        ];
        for (name, text, want) in cases {
            assert_eq!(extract_codes(text), want.to_vec(), "{name}");
        }
    }

    #[test]
    fn links() {
        let link = "https://localhost:8190/gate/invite?applicationId=1&executionId=2&inviteToken=3";
        let esc = link.replace('&', "&amp;");
        let body = format!(
            "<p><a href=\"{esc}\" style=\"x\">\n      Reset Password\n    </a></p><p><a href='{esc}'>{esc}</a></p>\n\
             \t<a href=\"#top\">top</a><a href=\"javascript:alert(1)\">x</a><img src=\"cid:logo\">\n\
             \t<a href=\"mailto:help@x.test\">help@x.test</a>\n\
             \t<p>Docs at https://docs.x.test/page. Thanks</p>"
        );
        let got = extract_links(&body, &["see https://other.x.test/a)"]);
        let l = |u: &str, t: &str| Link {
            url: u.into(),
            text: t.into(),
        };
        assert_eq!(
            got,
            vec![
                l(link, "Reset Password"),
                l("mailto:help@x.test", ""),
                l("https://docs.x.test/page", ""),
                l("https://other.x.test/a", ""),
            ]
        );
    }

    #[test]
    fn html_text() {
        let s = "<html><head><title>T</title><style>p{}</style></head><body><h2>Hi&nbsp;there</h2>\n<p>Line   one<br>two</p><!-- c --></body></html>";
        assert_eq!(html_to_text(s), "Hi there\n\nLine one\ntwo");
    }

    #[test]
    fn sms() {
        let s = |to: &str, from: &str, text: &str| {
            Some(Sms {
                to: to.into(),
                from: from.into(),
                text: text.into(),
            })
        };
        let cases: Vec<(&str, &str, &str, &str, Option<Sms>)> = vec![
            ("plain mislabelled json", "application/json", "Your verification code is: 175117.", "",
                s("", "", "Your verification code is: 175117.")),
            ("json", "application/json", r#"{"to":"+94771234567","body":"Your OTP is 482913"}"#, "",
                s("+94771234567", "", "Your OTP is 482913")),
            ("wso2 custom", "application/json", r#"{"content":"code 739201","to":"+9477","from":"WSO2IS"}"#, "",
                s("+9477", "WSO2IS", "code 739201")),
            ("twilio form", "application/x-www-form-urlencoded",
                "To=%2B94771234567&From=%2B15005550006&Body=Your+code+is+582014", "",
                s("+94771234567", "+15005550006", "Your code is 582014")),
            ("numeric to", "application/json", r#"{"from":"WSO2","to":94771234567,"text":"hi"}"#, "",
                s("94771234567", "WSO2", "hi")),
            ("infobip nested", "application/json",
                r#"{"messages":[{"destinations":[{"to":"41793026727"}],"from":"InfoSMS","text":"hello"}]}"#, "",
                s("41793026727", "InfoSMS", "hello")),
            ("recipients array", "", r#"{"recipients":["+1","+2"],"message":"m"}"#, "", s("+1, +2", "", "m")),
            ("query", "", "", "to=94771234567&msg=Your%20code%20is%20901122",
                s("94771234567", "", "Your code is 901122")),
            ("xml", "text/xml",
                "<Envelope><Body><Notify><To>+9477</To><Message>Login code 246810</Message></Notify></Body></Envelope>", "",
                s("+9477", "", "Login code 246810")),
            ("generic event", "application/json", r#"{"event":"user.created","data":{"id":"u-1","email":"a@b.c"}}"#, "", None),
            ("curl -d text", "application/x-www-form-urlencoded", "Your code is 424242", "", s("", "", "Your code is 424242")),
            ("empty", "", "", "", None),
            ("binary", "application/octet-stream", "\x00\x01\x02", "", None),
        ];
        for (name, ct, body, query, want) in cases {
            assert_eq!(extract_sms(ct, body, query, true), want, "{name}");
        }
    }
}
