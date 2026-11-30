//! RFC 5322 / MIME parsing for captured mail: headers, multipart trees,
//! transfer encodings, RFC 2047 encoded words and a few charsets.

use bytes::Bytes;
use std::collections::{BTreeMap, HashMap};

use super::extract::enrich_mail;
use crate::model::{Attachment, Mail};

/// Header fields in order, keys in Go's canonical form ("Content-Type").
pub type Fields = Vec<(String, String)>;

/// Deepest multipart nesting we follow; real mail stays far below this.
const MAX_DEPTH: u32 = 32;

pub fn parse_mail(id: String, time: i64, from: String, to: Vec<String>, raw: Vec<u8>) -> Mail {
    let mut m = Mail {
        id,
        time,
        from,
        to,
        ..Default::default()
    };
    let parsed = match read_header(&raw) {
        Ok((fields, off, _)) if !fields.is_empty() => Some((fields, off)),
        _ => None,
    };
    let Some((fields, off)) = parsed else {
        m.body = String::from_utf8_lossy(&raw).into_owned();
        m.text = m.body.clone();
        m.raw = raw;
        enrich_mail(&mut m);
        return m;
    };

    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (k, v) in &fields {
        grouped
            .entry(k.clone())
            .or_default()
            .push(decode_mime_header(v));
    }
    m.headers = grouped
        .into_iter()
        .map(|(k, v)| (k, v.join(", ")))
        .collect();
    m.subject = m.headers.get("Subject").cloned().unwrap_or_default();

    let (mt, params) = parse_media_type(get(&fields, "Content-Type"));
    collect_parts(&raw[off..], &fields, &mt, &params, &mut m, 0);

    if !m.text.is_empty() {
        m.body = m.text.clone();
    } else if !m.html.is_empty() {
        m.body = m.html.clone();
    }
    m.raw = raw;
    enrich_mail(&mut m);
    m
}

/// Walks one part, recursing into multipart trees. The first text/plain and
/// text/html bodies fill `text` / `html`; every other leaf is an attachment.
fn collect_parts(
    body: &[u8],
    hdr: &Fields,
    mt: &str,
    params: &HashMap<String, String>,
    m: &mut Mail,
    depth: u32,
) {
    if mt.starts_with("multipart/") {
        let boundary = params.get("boundary").map(String::as_str).unwrap_or("");
        if boundary.is_empty() || depth >= MAX_DEPTH {
            return;
        }
        for part in split_multipart(body, boundary) {
            let Ok((fields, off, eof)) = read_header(part) else {
                return;
            };
            if eof && !fields.is_empty() {
                return; // headers ran into the boundary: malformed part
            }
            let (smt, sparams) = parse_media_type(get(&fields, "Content-Type"));
            collect_parts(
                &part[off.min(part.len())..],
                &fields,
                &smt,
                &sparams,
                m,
                depth + 1,
            );
        }
        return;
    }

    let data = decode_transfer(get(hdr, "Content-Transfer-Encoding"), body);
    let (disp, dparams) = parse_media_type(get(hdr, "Content-Disposition"));
    let mut filename = dparams.get("filename").cloned().unwrap_or_default();
    if filename.is_empty() {
        filename = params.get("name").cloned().unwrap_or_default();
    }
    let filename = decode_mime_header(&filename);
    let is_body = disp != "attachment" && filename.is_empty();
    let charset = params.get("charset").map(String::as_str).unwrap_or("");

    if is_body && mt == "text/html" && m.html.is_empty() {
        m.html = text_of(&data, charset);
        return;
    }
    if is_body && (mt == "text/plain" || mt.is_empty()) && m.text.is_empty() {
        m.text = text_of(&data, charset);
        return;
    }
    let cid = get(hdr, "Content-Id");
    m.attachments.push(Attachment {
        index: m.parts.len(),
        filename,
        content_type: if mt.is_empty() {
            "text/plain".into()
        } else {
            mt.to_string()
        },
        size: data.len(),
        content_id: cid
            .trim_matches(|c| matches!(c, '<' | '>' | ' '))
            .to_string(),
        inline: disp == "inline" || (disp.is_empty() && !cid.is_empty()),
    });
    m.parts.push(Bytes::from(data));
}

// ---------------------------------------------------------------------------
// Headers
// ---------------------------------------------------------------------------

/// First value of `key` (canonical form), or "".
pub fn get<'a>(fields: &'a Fields, key: &str) -> &'a str {
    fields
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .unwrap_or("")
}

fn is_token_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c)
}

/// Go's textproto.CanonicalMIMEHeaderKey.
pub fn canonical_key(k: &str) -> String {
    if k.is_empty() || !k.bytes().all(is_token_byte) {
        return k.to_string();
    }
    let mut upper = true;
    k.chars()
        .map(|c| {
            let out = if upper {
                c.to_ascii_uppercase()
            } else {
                c.to_ascii_lowercase()
            };
            upper = c == '-';
            out
        })
        .collect()
}

fn trim_ws(b: &[u8]) -> &[u8] {
    let s = b
        .iter()
        .position(|c| !matches!(c, b' ' | b'\t'))
        .unwrap_or(b.len());
    let e = b
        .iter()
        .rposition(|c| !matches!(c, b' ' | b'\t' | b'\r'))
        .map_or(s, |i| i + 1);
    &b[s..e.max(s)]
}

/// Reads a header block. Returns the fields, the body offset and whether
/// the input ended before the blank line. Errors on malformed lines.
fn read_header(data: &[u8]) -> Result<(Fields, usize, bool), ()> {
    let mut fields: Vec<(String, Vec<u8>)> = Vec::new();
    let mut pos = 0;
    loop {
        if pos >= data.len() {
            return Ok((finish(fields), data.len(), true));
        }
        let end = data[pos..]
            .iter()
            .position(|&c| c == b'\n')
            .map_or(data.len(), |i| pos + i);
        let mut line = &data[pos..end];
        if line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        let next = (end + 1).min(data.len());
        if line.is_empty() {
            return Ok((finish(fields), next, false));
        }
        if matches!(line[0], b' ' | b'\t') {
            let Some((_, v)) = fields.last_mut() else {
                return Err(());
            };
            let cont = trim_ws(line);
            if !cont.is_empty() {
                if !v.is_empty() {
                    v.push(b' ');
                }
                v.extend_from_slice(cont);
            }
        } else {
            let colon = line.iter().position(|&c| c == b':').ok_or(())?;
            let key = String::from_utf8_lossy(trim_ws(&line[..colon])).into_owned();
            if key.contains([' ', '\t']) {
                return Err(());
            }
            if !key.is_empty() {
                fields.push((canonical_key(&key), trim_ws(&line[colon + 1..]).to_vec()));
            }
        }
        pos = next;
    }
}

fn finish(fields: Vec<(String, Vec<u8>)>) -> Fields {
    fields
        .into_iter()
        .map(|(k, v)| (k, String::from_utf8_lossy(&v).into_owned()))
        .collect()
}

/// Go's mime.ParseMediaType, leniently: lowercased type and parameter
/// names, quoted values, and RFC 2231 extended / continued parameters.
pub fn parse_media_type(v: &str) -> (String, HashMap<String, String>) {
    let (base, mut rest) = match v.find(';') {
        Some(i) => (&v[..i], &v[i..]),
        None => (v, ""),
    };
    let mt = base.trim().to_ascii_lowercase();
    let mut raw: Vec<(String, String)> = Vec::new();
    loop {
        rest = rest.trim_start_matches(|c: char| c == ';' || c.is_ascii_whitespace());
        if rest.is_empty() {
            break;
        }
        let Some(eq) = rest.find('=') else { break };
        let key = rest[..eq].trim().to_ascii_lowercase();
        rest = rest[eq + 1..].trim_start();
        let val = if let Some(q) = rest.strip_prefix('"') {
            let mut out = String::new();
            let mut chars = q.char_indices();
            let mut consumed = q.len();
            while let Some((i, c)) = chars.next() {
                match c {
                    '\\' => {
                        if let Some((_, n)) = chars.next() {
                            out.push(n);
                        }
                    }
                    '"' => {
                        consumed = i + 1;
                        break;
                    }
                    _ => out.push(c),
                }
            }
            rest = &q[consumed..];
            out
        } else {
            let end = rest.find(';').unwrap_or(rest.len());
            let val = rest[..end].trim().to_string();
            rest = &rest[end..];
            val
        };
        if !key.is_empty() {
            raw.push((key, val));
        }
    }

    let mut params = HashMap::new();
    let mut ext = HashMap::new();
    let mut cont: HashMap<String, Vec<(u32, bool, String)>> = HashMap::new();
    for (k, v) in raw {
        let (name, encoded) = match k.strip_suffix('*') {
            Some(n) => (n.to_string(), true),
            None => (k.clone(), false),
        };
        if let Some((b, n)) = name.split_once('*') {
            if let Ok(n) = n.parse::<u32>() {
                cont.entry(b.to_string()).or_default().push((n, encoded, v));
                continue;
            }
        }
        if encoded {
            ext.insert(name, decode_2231(&v, true));
        } else {
            params.entry(name).or_insert(v);
        }
    }
    for (name, mut segs) in cont {
        segs.sort_by_key(|s| s.0);
        let mut charset = String::new();
        let mut buf = Vec::new();
        for (i, (n, enc, v)) in segs.iter().enumerate() {
            if *n as usize != i {
                break;
            }
            if *enc {
                let mut v = v.as_str();
                if i == 0 {
                    let mut it = v.splitn(3, '\'');
                    if let (Some(cs), Some(_), Some(rest)) = (it.next(), it.next(), it.next()) {
                        charset = cs.to_string();
                        v = rest;
                    }
                }
                buf.extend(pct_decode(v));
            } else {
                buf.extend_from_slice(v.as_bytes());
            }
        }
        params.insert(name, to_utf8(&buf, &charset));
    }
    params.extend(ext);
    (mt, params)
}

fn pct_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

/// RFC 2231 `charset'lang'percent-encoded` value.
fn decode_2231(v: &str, with_charset: bool) -> String {
    let mut it = v.splitn(3, '\'');
    match (with_charset, it.next(), it.next(), it.next()) {
        (true, Some(cs), Some(_), Some(rest)) => to_utf8(&pct_decode(rest), cs),
        _ => to_utf8(&pct_decode(v), ""),
    }
}

/// Go's mime.FormatMediaType for a single filename parameter.
pub fn format_disposition(t: &str, filename: &str) -> String {
    if filename.is_ascii() {
        if !filename.is_empty() && filename.bytes().all(is_token_byte) {
            return format!("{t}; filename={filename}");
        }
        let q = filename.replace('\\', "\\\\").replace('"', "\\\"");
        return format!("{t}; filename=\"{q}\"");
    }
    let mut out = format!("{t}; filename*=utf-8''");
    for c in filename.bytes() {
        if is_token_byte(c) && !matches!(c, b'*' | b'\'' | b'%') {
            out.push(c as char);
        } else {
            out.push_str(&format!("%{c:02X}"));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Multipart and transfer encodings
// ---------------------------------------------------------------------------

/// Splits a multipart body into its parts (headers + content each). The
/// line break before a delimiter belongs to the delimiter.
fn split_multipart<'a>(body: &'a [u8], boundary: &str) -> Vec<&'a [u8]> {
    let dash = format!("--{boundary}");
    let close = format!("--{boundary}--");
    let mut parts = Vec::new();
    let mut cur: Option<usize> = None;
    let mut pos = 0;
    while pos < body.len() {
        let end = body[pos..]
            .iter()
            .position(|&c| c == b'\n')
            .map_or(body.len(), |i| pos + i);
        let next = (end + 1).min(body.len());
        let line = &body[pos..end];
        let t = &line[..line
            .iter()
            .rposition(|c| !matches!(c, b' ' | b'\t' | b'\r'))
            .map_or(0, |i| i + 1)];
        let is_close = t == close.as_bytes();
        if is_close || t == dash.as_bytes() {
            if let Some(s) = cur {
                let mut e = pos;
                if e > s && body[e - 1] == b'\n' {
                    e -= 1;
                    if e > s && body[e - 1] == b'\r' {
                        e -= 1;
                    }
                }
                parts.push(&body[s..e]);
            }
            if is_close {
                return parts;
            }
            cur = Some(next);
        }
        pos = next;
    }
    if let Some(s) = cur {
        parts.push(&body[s.min(body.len())..]);
    }
    parts
}

fn hex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

pub fn decode_transfer(enc: &str, body: &[u8]) -> Vec<u8> {
    match enc.trim().to_ascii_lowercase().as_str() {
        "quoted-printable" => decode_qp(body),
        "base64" => {
            let cleaned: Vec<u8> = body
                .iter()
                .copied()
                .filter(|c| !matches!(c, b'\n' | b'\r' | b' ' | b'\t'))
                .collect();
            decode_base64(&cleaned).unwrap_or_else(|| body.to_vec())
        }
        _ => body.to_vec(),
    }
}

/// Lenient quoted-printable: soft breaks, =XX escapes, trailing whitespace
/// dropped, stray '=' kept literally.
fn decode_qp(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    for line in b.split_inclusive(|&c| c == b'\n') {
        let (content, eol): (&[u8], &[u8]) = if line.ends_with(b"\r\n") {
            (&line[..line.len() - 2], b"\r\n")
        } else if line.ends_with(b"\n") {
            (&line[..line.len() - 1], b"\n")
        } else {
            (line, b"")
        };
        let content = &content[..content
            .iter()
            .rposition(|c| !matches!(c, b' ' | b'\t' | b'\r'))
            .map_or(0, |i| i + 1)];
        let (content, soft) = match content.strip_suffix(b"=") {
            Some(c) => (c, true),
            None => (content, false),
        };
        let mut i = 0;
        while i < content.len() {
            if content[i] == b'=' {
                if let (Some(h), Some(l)) = (
                    content.get(i + 1).and_then(|&c| hex(c)),
                    content.get(i + 2).and_then(|&c| hex(c)),
                ) {
                    out.push(h << 4 | l);
                    i += 3;
                    continue;
                }
            }
            out.push(content[i]);
            i += 1;
        }
        if !soft {
            out.extend_from_slice(eol);
        }
    }
    out
}

/// Standard base64 with or without padding; trailing bits are ignored.
fn decode_base64(s: &[u8]) -> Option<Vec<u8>> {
    let s = &s[..s.iter().rposition(|&c| c != b'=').map_or(0, |i| i + 1)];
    if s.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits = 0;
    for &c in s {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32;
        acc = acc << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// RFC 2047 encoded words
// ---------------------------------------------------------------------------

fn decode_word(enc: u8, text: &str) -> Option<Vec<u8>> {
    match enc {
        b'B' | b'b' => decode_base64(text.as_bytes()),
        b'Q' | b'q' => {
            let b = text.as_bytes();
            let mut out = Vec::with_capacity(b.len());
            let mut i = 0;
            while i < b.len() {
                match b[i] {
                    b'_' => out.push(b' '),
                    b'=' => {
                        out.push(hex(*b.get(i + 1)?)? << 4 | hex(*b.get(i + 2)?)?);
                        i += 2;
                    }
                    c => out.push(c),
                }
                i += 1;
            }
            Some(out)
        }
        _ => None,
    }
}

/// Decodes `=?charset?B|Q?...?=` words like Go's mime.WordDecoder. An
/// unsupported charset leaves the whole header as it was.
pub fn decode_mime_header(s: &str) -> String {
    if !s.contains("=?") {
        return s.to_string();
    }
    let mut out = String::new();
    let mut rest = s;
    let mut between = false;
    loop {
        let Some(start) = rest.find("=?") else {
            out.push_str(rest);
            break;
        };
        let mut cur = start + 2;
        let Some(i) = rest[cur..].find('?') else {
            out.push_str(rest);
            break;
        };
        let charset = &rest[cur..cur + i];
        cur += i + 1;
        let bytes = rest.as_bytes();
        let literal = |out: &mut String, rest: &mut &str, between: &mut bool| {
            out.push_str(&rest[..start + 2]);
            *rest = &rest[start + 2..];
            *between = false;
        };
        if bytes.len() < cur + 3 {
            out.push_str(rest);
            break;
        }
        let enc = bytes[cur];
        if !enc.is_ascii() || bytes[cur + 1] != b'?' {
            literal(&mut out, &mut rest, &mut between);
            continue;
        }
        cur += 2;
        let Some(j) = rest[cur..].find("?=") else {
            out.push_str(rest);
            break;
        };
        let text = &rest[cur..cur + j];
        let end = cur + j + 2;
        let Some(content) = decode_word(enc, text) else {
            literal(&mut out, &mut rest, &mut between);
            continue;
        };
        let gap = &rest[..start];
        if !between || gap.chars().any(|c| !matches!(c, ' ' | '\t' | '\r' | '\n')) {
            out.push_str(gap);
        }
        if !known_charset(charset) {
            return s.to_string();
        }
        out.push_str(&to_utf8(&content, charset));
        rest = &rest[end..];
        between = true;
    }
    out
}

// ---------------------------------------------------------------------------
// Charsets: UTF-8, ASCII, Latin-1, Latin-9, Windows-1252
// ---------------------------------------------------------------------------

const CP1252: [char; 32] = [
    '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž', '\u{8f}',
    '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}', 'ž', 'Ÿ',
];

fn latin9(c: u8) -> Option<char> {
    Some(match c {
        0xa4 => '€',
        0xa6 => 'Š',
        0xa8 => 'š',
        0xb4 => 'Ž',
        0xb8 => 'ž',
        0xbc => 'Œ',
        0xbd => 'œ',
        0xbe => 'Ÿ',
        _ => return None,
    })
}

fn norm_charset(cs: &str) -> String {
    cs.trim_matches(|c| matches!(c, '"' | '\'' | ' '))
        .to_lowercase()
        .chars()
        .filter(|c| !matches!(c, '-' | '_' | ' '))
        .collect()
}

fn known_charset(cs: &str) -> bool {
    matches!(
        norm_charset(cs).as_str(),
        "" | "utf8"
            | "usascii"
            | "ascii"
            | "iso88591"
            | "latin1"
            | "l1"
            | "iso885915"
            | "latin9"
            | "windows1252"
            | "cp1252"
            | "xuserdefined"
    )
}

/// Converts `b` from charset `cs`. Unknown charsets pass through, with
/// invalid UTF-8 read as Windows-1252, the usual mislabelled case.
pub fn to_utf8(b: &[u8], cs: &str) -> String {
    let mut n = norm_charset(cs);
    if matches!(n.as_str(), "" | "utf8" | "usascii" | "ascii") {
        if let Ok(s) = std::str::from_utf8(b) {
            return s.to_string();
        }
        n = "windows1252".into();
    }
    if !known_charset(&n) {
        if let Ok(s) = std::str::from_utf8(b) {
            return s.to_string();
        }
    }
    let l9 = matches!(n.as_str(), "iso885915" | "latin9");
    let latin = l9 || matches!(n.as_str(), "iso88591" | "latin1" | "l1");
    let mut sb = String::with_capacity(b.len() + b.len() / 4);
    for &c in b {
        if c < 0x80 {
            sb.push(c as char);
        } else if let Some(ch) = l9.then(|| latin9(c)).flatten() {
            sb.push(ch);
        } else if c < 0xa0 && !latin {
            sb.push(CP1252[(c - 0x80) as usize]);
        } else {
            sb.push(c as char);
        }
    }
    sb
}

/// Decodes a text part's bytes using its charset parameter.
fn text_of(b: &[u8], charset: &str) -> String {
    to_utf8(b.strip_prefix(b"\xef\xbb\xbf").unwrap_or(b), charset)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crlf(s: &str) -> Vec<u8> {
        s.replace('\n', "\r\n").into_bytes()
    }

    fn parse(raw: Vec<u8>) -> Mail {
        parse_mail("id".into(), 0, "a@x".into(), vec!["b@x".into()], raw)
    }

    #[test]
    fn latin1_quoted_printable() {
        let m = parse(crlf(
            "From: =?iso-8859-1?q?Syst=E8me?= <noreply@example.fr>\n\
             To: zoe@example.fr\n\
             Subject: =?iso-8859-1?q?V=E9rification?=\n\
             Content-Type: text/plain; charset=ISO-8859-1\n\
             Content-Transfer-Encoding: quoted-printable\n\
             \n\
             Bonjour Zo=EB, votre code est : 384021\n",
        ));
        assert_eq!(m.subject, "Vérification");
        assert_eq!(m.headers["From"], "Système <noreply@example.fr>");
        assert!(m.text.contains("Bonjour Zoë"), "{}", m.text);
        assert_eq!(m.codes, vec!["384021"]);
    }

    #[test]
    fn multipart() {
        let m = parse(crlf(
            "From: billing@shop.test\nTo: dave@example.com\nSubject: Invoice\nMIME-Version: 1.0\n\
             Content-Type: multipart/mixed; boundary=\"OUT\"\n\n\
             --OUT\nContent-Type: multipart/related; boundary=\"REL\"\n\n\
             --REL\nContent-Type: multipart/alternative; boundary=\"ALT\"\n\n\
             --ALT\nContent-Type: text/plain; charset=utf-8\n\nPay at https://shop.test/pay/42\n\
             --ALT\nContent-Type: text/html; charset=utf-8\nContent-Transfer-Encoding: base64\n\n\
             PHA+PGltZyBzcmM9ImNpZDpsb2dvQHNob3AiPiA8YSBocmVmPSJodHRwczovL3Nob3AudGVzdC9w\n\
             YXkvNDIiPlBheSBub3c8L2E+PC9wPg==\n\
             --ALT--\n\
             --REL\nContent-Type: image/png\nContent-ID: <logo@shop>\nContent-Transfer-Encoding: base64\n\n\
             iVBORw0KGgo=\n\
             --REL--\n\
             --OUT\nContent-Type: application/pdf; name=\"inv.pdf\"\n\
             Content-Disposition: attachment; filename=\"inv.pdf\"\nContent-Transfer-Encoding: base64\n\n\
             JVBERi0xLjQ=\n\
             --OUT--\n",
        ));
        assert_eq!(m.text, "Pay at https://shop.test/pay/42");
        assert!(m.html.contains("cid:logo@shop"), "{}", m.html);
        assert_eq!(m.attachments.len(), 2, "{:?}", m.attachments);
        let (img, pdf) = (&m.attachments[0], &m.attachments[1]);
        assert_eq!(
            (
                img.content_id.as_str(),
                img.inline,
                img.content_type.as_str(),
                img.size
            ),
            ("logo@shop", true, "image/png", 8)
        );
        assert_eq!((pdf.filename.as_str(), pdf.inline), ("inv.pdf", false));
        assert_eq!(&m.parts[1][..], b"%PDF-1.4");
        assert_eq!(m.links.len(), 1);
        assert_eq!(
            (m.links[0].url.as_str(), m.links[0].text.as_str()),
            ("https://shop.test/pay/42", "Pay now")
        );
    }

    #[test]
    fn without_headers() {
        let m = parse(b"just some text with code 555123\r\n".to_vec());
        assert!(!m.body.is_empty() && !m.text.is_empty());
        assert_eq!(m.codes.len(), 1);
    }

    #[test]
    fn charsets() {
        assert_eq!(to_utf8(b"caf\xe9", "ISO-8859-1"), "café");
        assert_eq!(to_utf8(b"\x80 \x93x\x94", "windows-1252"), "€ “x”");
        assert_eq!(to_utf8(b"\xa4", "iso-8859-15"), "€");
        assert_eq!(to_utf8("café".as_bytes(), "utf-8"), "café");
        assert_eq!(to_utf8(b"caf\xe9", ""), "café");
    }

    #[test]
    fn media_types_and_words() {
        let (t, p) = parse_media_type("Attachment; FileName*=UTF-8''%E2%82%AC%20rates.pdf");
        assert_eq!(
            (t.as_str(), p["filename"].as_str()),
            ("attachment", "€ rates.pdf")
        );
        assert_eq!(
            decode_mime_header("=?utf-8?b?SGk=?= =?utf-8?q?_there?="),
            "Hi there"
        );
        assert_eq!(decode_mime_header("=?koi8-r?q?x?="), "=?koi8-r?q?x?=");
        assert_eq!(
            format_disposition("attachment", "a b.pdf"),
            "attachment; filename=\"a b.pdf\""
        );
    }
}
