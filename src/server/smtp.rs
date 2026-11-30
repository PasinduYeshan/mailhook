//! A sink SMTP server: accepts every message, never relays.

use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use super::mime::parse_mail;
use super::store::Store;
use crate::timefmt::now_nanos;

pub async fn run(ln: TcpListener, st: Arc<Store>) {
    crate::logln!(
        "smtp  listening on {}",
        ln.local_addr().map(|a| a.to_string()).unwrap_or_default()
    );
    loop {
        match ln.accept().await {
            Ok((conn, _)) => {
                let st = st.clone();
                tokio::spawn(async move {
                    let _ = tokio::time::timeout(Duration::from_secs(300), handle(conn, st)).await;
                });
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
}

fn extract_addr(s: &str) -> String {
    let s = s.trim();
    if let Some(i) = s.find('<') {
        if let Some(j) = s[i..].find('>') {
            if j > 0 {
                return s[i + 1..i + j].to_string();
            }
        }
    }
    s.to_string()
}

async fn handle(conn: TcpStream, st: Arc<Store>) -> std::io::Result<()> {
    let _ = conn.set_nodelay(true);
    let (r, mut w) = conn.into_split();
    let mut br = BufReader::new(r);
    w.write_all(b"220 mailhook SMTP ready\r\n").await?;

    let mut from = String::new();
    let mut rcpts: Vec<String> = Vec::new();
    let mut buf = Vec::with_capacity(256);
    loop {
        buf.clear();
        br.read_until(b'\n', &mut buf).await?;
        if buf.last() != Some(&b'\n') {
            return Ok(()); // EOF, possibly mid-line
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim_end_matches(['\r', '\n']);
        let upper = line.to_ascii_uppercase();

        if upper.starts_with("EHLO") || upper.starts_with("HELO") {
            w.write_all(b"250 OK\r\n").await?;
        } else if upper.starts_with("MAIL FROM:") {
            from = extract_addr(&line[10..]);
            w.write_all(b"250 OK\r\n").await?;
        } else if upper.starts_with("RCPT TO:") {
            rcpts.push(extract_addr(&line[8..]));
            w.write_all(b"250 OK\r\n").await?;
        } else if upper == "DATA" {
            w.write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                .await?;
            let Some(raw) = read_data(&mut br).await? else {
                return Ok(());
            };
            let id = st.new_id();
            let m = parse_mail(
                id.clone(),
                now_nanos(),
                std::mem::take(&mut from),
                std::mem::take(&mut rcpts),
                raw,
            );
            st.add_mail(m);
            w.write_all(format!("250 OK queued {id}\r\n").as_bytes())
                .await?;
        } else if upper == "RSET" {
            from.clear();
            rcpts.clear();
            w.write_all(b"250 OK\r\n").await?;
        } else if upper == "QUIT" {
            w.write_all(b"221 Bye\r\n").await?;
            return Ok(());
        } else {
            // NOOP and unknown verbs: accept and ignore — sink, not a real MTA.
            w.write_all(b"250 OK\r\n").await?;
        }
    }
}

/// Reads DATA up to the lone "." line, undoing RFC 5321 dot-stuffing.
async fn read_data<R: AsyncBufReadExt + Unpin>(br: &mut R) -> std::io::Result<Option<Vec<u8>>> {
    let mut out = Vec::with_capacity(4096);
    let mut line = Vec::with_capacity(256);
    loop {
        line.clear();
        br.read_until(b'\n', &mut line).await?;
        if line.last() != Some(&b'\n') {
            return Ok(None);
        }
        if line == b".\r\n" || line == b".\n" {
            return Ok(Some(out));
        }
        let start = if line.starts_with(b"..") { 1 } else { 0 };
        out.extend_from_slice(&line[start..]);
    }
}
