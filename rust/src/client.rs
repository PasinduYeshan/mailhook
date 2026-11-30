//! Blocking HTTP/1.1 client for the CLI: just enough for the local Query
//! API (Content-Length or chunked bodies, one request per connection).

use serde::de::DeserializeOwned;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;

use crate::daemon;
use crate::server::DEFAULT_API_ADDR;

const UNREACHABLE: &str = "api unreachable (is `mailhook start` running?)";

/// $MAILHOOK_API, else the running instance's address, else the default.
fn api_base() -> (String, String) {
    let url = match std::env::var("MAILHOOK_API") {
        Ok(v) if !v.is_empty() => v.trim_end_matches('/').to_string(),
        _ => match daemon::read_runtime() {
            Some(rt) => format!("http://{}", rt.api),
            None => format!("http://{DEFAULT_API_ADDR}"),
        },
    };
    let rest = url.strip_prefix("http://").unwrap_or(&url);
    match rest.find('/') {
        Some(i) => (rest[..i].to_string(), rest[i..].to_string()),
        None => (rest.to_string(), String::new()),
    }
}

enum Framing {
    Length(usize),
    Chunked { left: usize, done: bool },
    Eof,
}

pub struct Response {
    pub status: u16,
    pub status_line: String,
    reader: BufReader<TcpStream>,
    framing: Framing,
}

impl Read for Response {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &mut self.framing {
            Framing::Eof => self.reader.read(buf),
            Framing::Length(left) => {
                if *left == 0 {
                    return Ok(0);
                }
                let n = buf.len().min(*left);
                let got = self.reader.read(&mut buf[..n])?;
                *left -= got;
                Ok(got)
            }
            Framing::Chunked { left, done } => {
                if *done {
                    return Ok(0);
                }
                if *left == 0 {
                    let mut line = String::new();
                    if self.reader.read_line(&mut line)? == 0 {
                        return Ok(0);
                    }
                    let size = line.trim().split(';').next().unwrap_or("");
                    let size = usize::from_str_radix(size, 16).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "bad chunk size")
                    })?;
                    if size == 0 {
                        *done = true;
                        return Ok(0);
                    }
                    *left = size;
                }
                let n = buf.len().min(*left);
                let got = self.reader.read(&mut buf[..n])?;
                *left -= got;
                if *left == 0 {
                    let mut crlf = String::new();
                    self.reader.read_line(&mut crlf)?;
                }
                Ok(got)
            }
        }
    }
}

impl Response {
    pub fn body(mut self) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        self.read_to_end(&mut out).map_err(|e| e.to_string())?;
        Ok(out)
    }
}

pub fn request(method: &str, path: &str, body: Option<&[u8]>) -> Result<Response, String> {
    let (host, prefix) = api_base();
    let stream =
        TcpStream::connect(&host).map_err(|e| format!("{UNREACHABLE}: dial tcp {host}: {e}"))?;
    let mut w = stream.try_clone().map_err(|e| e.to_string())?;
    let mut head = format!("{method} {prefix}{path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nUser-Agent: mailhook-cli\r\n");
    if let Some(b) = body {
        head.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            b.len()
        ));
    }
    head.push_str("\r\n");
    w.write_all(head.as_bytes())
        .map_err(|e| format!("{UNREACHABLE}: {e}"))?;
    if let Some(b) = body {
        w.write_all(b).map_err(|e| format!("{UNREACHABLE}: {e}"))?;
    }

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| format!("{UNREACHABLE}: {e}"))?;
    let status_line = line
        .trim_end()
        .split_once(' ')
        .map(|x| x.1)
        .unwrap_or("")
        .to_string();
    let status: u16 = status_line
        .split(' ')
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or("api: malformed response")?;
    let mut framing = Framing::Eof;
    loop {
        line.clear();
        if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            break;
        }
        let l = line.trim_end();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            let v = v.trim();
            if k.eq_ignore_ascii_case("transfer-encoding") && v.eq_ignore_ascii_case("chunked") {
                framing = Framing::Chunked {
                    left: 0,
                    done: false,
                };
            } else if k.eq_ignore_ascii_case("content-length")
                && !matches!(framing, Framing::Chunked { .. })
            {
                framing = Framing::Length(v.parse().unwrap_or(0));
            }
        }
    }
    if status == 204 || status == 304 || method == "HEAD" {
        framing = Framing::Length(0);
    }
    Ok(Response {
        status,
        status_line,
        reader,
        framing,
    })
}

fn check(resp: &Response) -> Result<(), String> {
    match resp.status {
        404 => Err("not found".into()),
        s if s >= 400 => Err(format!("api: {}", resp.status_line)),
        _ => Ok(()),
    }
}

pub fn get_json<T: DeserializeOwned>(path: &str) -> Result<T, String> {
    let resp = request("GET", path, None)?;
    check(&resp)?;
    serde_json::from_slice(&resp.body()?).map_err(|e| e.to_string())
}

pub fn delete(path: &str) -> Result<(), String> {
    let resp = request("DELETE", path, None)?;
    check(&resp)
}

/// Streams a response line by line (used by `tail`).
pub fn stream_lines(path: &str) -> Result<impl Iterator<Item = io::Result<String>>, String> {
    let resp = request("GET", path, None)?;
    check(&resp)?;
    Ok(BufReader::new(resp).lines())
}
