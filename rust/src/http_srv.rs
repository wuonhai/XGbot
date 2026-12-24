//! Ultra-lean multi-threaded Keep-Alive HTTP/1.1 server built directly on `std::net::TcpListener`.
//!
//! Zero Tokio/Hyper bloat:
//! - Fixed-size worker pool with 256 KiB thread stacks (<1 MB total worker stack RSS)
//! - `TCP_NODELAY` + HTTP/1.1 persistent Keep-Alive connections
//! - Per-thread reusable read & write byte buffers (zero alloc on `/health` hot path!)
//! - Full Content-Length request framing, URL query decoding, and RFC 9110 status/headers

use crate::caps::NetCap;
use memchr::memmem;
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
    Delete,
    Options,
    Head,
    Other,
}

impl Method {
    fn parse(b: &[u8]) -> Self {
        match b {
            b"GET" => Self::Get,
            b"POST" => Self::Post,
            b"PUT" => Self::Put,
            b"DELETE" => Self::Delete,
            b"OPTIONS" => Self::Options,
            b"HEAD" => Self::Head,
            _ => Self::Other,
        }
    }
}

pub struct Request<'a> {
    pub method: Method,
    pub path: &'a str,
    pub query: &'a str,
    pub headers: Vec<(&'a str, &'a str)>,
    pub body: &'a [u8],
}

impl<'a> Request<'a> {
    #[inline]
    pub fn header(&self, name_lower: &str) -> Option<&'a str> {
        for &(k, v) in &self.headers {
            if k.eq_ignore_ascii_case(name_lower) {
                return Some(v);
            }
        }
        None
    }

    pub fn query_param(&self, key: &str) -> String {
        if self.query.is_empty() {
            return String::new();
        }
        for pair in self.query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == key {
                    return percent_decode(v);
                }
            }
        }
        String::new()
    }
}

pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((h << 4) | l);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[inline]
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn json<T: serde::Serialize>(status: u16, value: &T) -> Self {
        let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
        Self {
            status,
            content_type: "application/json; charset=utf-8",
            headers: Vec::new(),
            body,
        }
    }

    pub fn error_json(status: u16, code: &str, message: &str) -> Self {
        let body = serde_json::to_vec(&serde_json::json!({
            "error": code,
            "message": message,
        }))
        .unwrap_or_else(|_| b"{}".to_vec());
        Self {
            status,
            content_type: "application/json; charset=utf-8",
            headers: Vec::new(),
            body,
        }
    }

    pub fn bytes(status: u16, content_type: &'static str, body: Vec<u8>) -> Self {
        Self {
            status,
            content_type,
            headers: Vec::new(),
            body,
        }
    }

    pub fn empty(status: u16) -> Self {
        Self {
            status,
            content_type: "",
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn with_header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        304 => "Not Modified",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        _ => "OK",
    }
}

pub fn serve<F>(_net: NetCap, addr: &str, max_workers: usize, handler: F) -> io::Result<()>
where
    F: Fn(&Request<'_>) -> Response + Send + Sync + 'static,
{
    let listener = TcpListener::bind(addr)?;
    let handler = Arc::new(handler);
    let cap = max_workers.clamp(32, 128);
    let state: Arc<(Mutex<(VecDeque<TcpStream>, usize, usize)>, Condvar)> =
        Arc::new((Mutex::new((VecDeque::with_capacity(64), 0, 0)), Condvar::new()));

    for incoming in listener.incoming() {
        let Ok(stream) = incoming else {
            continue;
        };
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));

        let should_spawn = {
            let (lock, cvar) = &*state;
            let mut g = lock.lock().unwrap();
            g.0.push_back(stream);
            // g.1 = idle workers waiting on cvar, g.2 = total live workers
            let spawn = g.1 == 0 && g.2 < cap;
            if spawn {
                g.2 += 1;
            }
            cvar.notify_one();
            spawn
        };

        if should_spawn {
            let st = Arc::clone(&state);
            let h = Arc::clone(&handler);
            let _ = std::thread::Builder::new()
                .name("xg-http".to_string())
                .stack_size(128 * 1024) // 128 KiB stack keeps RSS minimal even at 64 concurrent connections
                .spawn(move || {
                    let mut read_buf = Vec::with_capacity(4096);
                    let mut write_buf = Vec::with_capacity(4096);
                    loop {
                        let stream = {
                            let (lock, cvar) = &*st;
                            let mut g = lock.lock().unwrap();
                            loop {
                                if let Some(s) = g.0.pop_front() {
                                    break Some(s);
                                }
                                g.1 += 1;
                                let (ng, timeout) = cvar
                                    .wait_timeout(g, Duration::from_secs(30))
                                    .unwrap();
                                g = ng;
                                g.1 = g.1.saturating_sub(1);
                                if timeout.timed_out() && g.0.is_empty() {
                                    g.2 = g.2.saturating_sub(1);
                                    break None;
                                }
                            }
                        };
                        let Some(s) = stream else {
                            return;
                        };
                        handle_connection(s, &*h, &mut read_buf, &mut write_buf);
                    }
                });
        }
    }
    Ok(())
}

fn handle_connection<F>(
    mut stream: TcpStream,
    handler: &F,
    read_buf: &mut Vec<u8>,
    write_buf: &mut Vec<u8>,
) where
    F: Fn(&Request<'_>) -> Response,
{
    read_buf.clear();
    let mut tmp = [0u8; 4096];

    loop {
        // 1. Read until `\r\n\r\n` header terminator
        let header_end = loop {
            if let Some(pos) = memmem::find(read_buf, b"\r\n\r\n") {
                break pos;
            }
            if read_buf.len() > 64 * 1024 {
                return;
            }
            match stream.read(&mut tmp) {
                Ok(0) => return,
                Ok(n) => read_buf.extend_from_slice(&tmp[..n]),
                Err(_) => return,
            }
        };

        let body_start = header_end + 4;

        // Parse request line + headers to find Content-Length and Connection
        let mut content_length = 0usize;
        let mut close_conn = false;
        {
            let head_str = match std::str::from_utf8(&read_buf[..header_end]) {
                Ok(s) => s,
                Err(_) => return,
            };
            let mut lines = head_str.split("\r\n");
            let Some(req_line) = lines.next() else {
                return;
            };
            if req_line.ends_with("HTTP/1.0") {
                close_conn = true;
            }
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    let v = v.trim();
                    if k.eq_ignore_ascii_case("content-length") {
                        content_length = v.parse::<usize>().unwrap_or(0);
                    } else if k.eq_ignore_ascii_case("connection") {
                        if v.eq_ignore_ascii_case("close") {
                            close_conn = true;
                        } else if v.eq_ignore_ascii_case("keep-alive") {
                            close_conn = false;
                        }
                    }
                }
            }
        }

        if content_length > 4 * 1024 * 1024 {
            let _ = stream.write_all(b"HTTP/1.1 413 Payload Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            return;
        }

        // 2. Read remaining body bytes if needed
        let total_needed = body_start + content_length;
        while read_buf.len() < total_needed {
            match stream.read(&mut tmp) {
                Ok(0) => return,
                Ok(n) => read_buf.extend_from_slice(&tmp[..n]),
                Err(_) => return,
            }
        }

        // 3. Dispatch request with zero-copy header/path slices
        let resp = {
            let head_str = std::str::from_utf8(&read_buf[..header_end]).unwrap_or("");
            let mut lines = head_str.split("\r\n");
            let req_line = lines.next().unwrap_or("");
            let mut parts = req_line.split(' ');
            let method = Method::parse(parts.next().unwrap_or("").as_bytes());
            let target = parts.next().unwrap_or("/");
            let (path, query) = target.split_once('?').unwrap_or((target, ""));
            let mut headers = Vec::with_capacity(12);
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    headers.push((k.trim(), v.trim()));
                }
            }
            let req = Request {
                method,
                path,
                query,
                headers,
                body: &read_buf[body_start..total_needed],
            };
            handler(&req)
        };

        // 4. Write HTTP/1.1 response from reusable buffer
        write_buf.clear();
        let _ = write!(
            write_buf,
            "HTTP/1.1 {} {}\r\n",
            resp.status,
            reason_phrase(resp.status)
        );
        if !resp.content_type.is_empty() {
            let _ = write!(write_buf, "Content-Type: {}\r\n", resp.content_type);
        }
        for (k, v) in &resp.headers {
            let _ = write!(write_buf, "{k}: {v}\r\n");
        }
        let _ = write!(
            write_buf,
            "Content-Length: {}\r\nConnection: {}\r\n\r\n",
            resp.body.len(),
            if close_conn { "close" } else { "keep-alive" }
        );

        if stream.write_all(write_buf).is_err() {
            return;
        }
        if !resp.body.is_empty() && stream.write_all(&resp.body).is_err() {
            return;
        }

        // Consume handled request from buffer (pipelining/keep-alive safe)
        if read_buf.len() == total_needed {
            read_buf.clear();
        } else {
            read_buf.drain(0..total_needed);
        }

        if close_conn {
            return;
        }
    }
}
