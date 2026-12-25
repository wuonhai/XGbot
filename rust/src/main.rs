//! XGbot-Rust v0.3 CLI & Tokio/Axum Server Entrypoint.
//!
//! - Synchronous CLI commands (`grep`, `find`, `bench-fts`, `bench-redact`, `bench-sse`, `verify`)
//!   execute WITHOUT spinning up Tokio so cold startup stays ~3–4 ms!
//! - `serve` boots a tuned Tokio multi-thread runtime (`--workers N`, default 2) running Axum 0.8 +
//!   Hyper 1 (HTTP/1.1 Keep-Alive + HTTP/2 + real SSE) and the single-owner `BunnyActor`.

use std::env;
use std::net::SocketAddr;
use std::process::ExitCode;
use std::time::Instant;
use xgbot_rust::caps::HostCaps;
use xgbot_rust::security::redact_secrets_into;
use xgbot_rust::server::{AppState, ServerConfig, build_router};
use xgbot_rust::sse::parse_llm_sse_fast;
use xgbot_rust::store::Store;
use xgbot_rust::tools::{find_workspace, grep_workspace};
use xgbot_rust::verify::{
    verify_bunny_coalesce_and_gate_model, verify_bunny_verdict_gate_model,
    verify_tombstone_model, verify_turn_hitl_model,
};

fn print_usage() {
    println!(
        "xgbot-rust v0.3 (Tokio + Axum + Generational Vec Arena + Full MiniMax Bunny Persistence)\n\
         Commands:\n  \
           serve [--port N] [--cwd DIR] [--db PATH] [--web-dir DIR] [--workers N] [--coalesce-ms MS] [--api-key KEY]\n  \
           grep <pattern> <dir> [limit]\n  \
           find <dir> [filter]\n  \
           bench-fts <db_path> <num_docs> <query> [iters]\n  \
           bench-redact <iters>\n  \
           bench-sse <iters>\n  \
           verify"
    );
}

fn run_serve(caps: HostCaps, args: &[String]) -> ExitCode {
    let mut cfg = ServerConfig::default();
    let mut i = 1usize;
    while i < args.len() {
        match args[i].as_str() {
            "--port" if i + 1 < args.len() => {
                cfg.port = args[i + 1].parse().unwrap_or(3000);
                i += 2;
            }
            "--cwd" if i + 1 < args.len() => {
                cfg.cwd = args[i + 1].clone();
                i += 2;
            }
            "--db" if i + 1 < args.len() => {
                cfg.db_path = args[i + 1].clone();
                i += 2;
            }
            "--web-dir" if i + 1 < args.len() => {
                cfg.web_dir = args[i + 1].clone();
                i += 2;
            }
            "--provider" if i + 1 < args.len() => {
                cfg.provider = args[i + 1].clone();
                i += 2;
            }
            "--model" if i + 1 < args.len() => {
                cfg.model = args[i + 1].clone();
                i += 2;
            }
            "--api-key" if i + 1 < args.len() => {
                cfg.api_key = args[i + 1].clone();
                i += 2;
            }
            "--workers" if i + 1 < args.len() => {
                cfg.workers = args[i + 1].parse().unwrap_or(2).clamp(1, 16);
                i += 2;
            }
            "--coalesce-ms" if i + 1 < args.len() => {
                cfg.coalesce_ms = args[i + 1].parse().unwrap_or(2_000).clamp(10, 30_000);
                i += 2;
            }
            _ => i += 1,
        }
    }

    let mut builder = if cfg.workers == 1 {
        tokio::runtime::Builder::new_current_thread()
    } else {
        let mut b = tokio::runtime::Builder::new_multi_thread();
        b.worker_threads(cfg.workers);
        b
    };
    let rt = match builder
        .max_blocking_threads(4)
        .thread_stack_size(512 * 1024)
        .thread_name("xgbot-tokio")
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("failed to build tokio runtime: {e}");
            return ExitCode::FAILURE;
        }
    };

    rt.block_on(async move {
        let port = cfg.port;
        let web_dir = cfg.web_dir.clone();
        let workers = cfg.workers;
        let state = AppState::new(caps, cfg);
        let router = build_router(state);
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();

        let listener = match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => l,
            Err(e) => {
                eprintln!("xgbot-rust bind {addr} failed: {e}");
                return ExitCode::FAILURE;
            }
        };
        eprintln!(
            "xgbot-rust v0.3 listening on http://{addr} (tokio workers={workers}, vec-arena Bunny, sqlite3 WAL FTS5, web={web_dir})"
        );
        if let Err(e) = axum::serve(listener, router).await {
            eprintln!("xgbot-rust server error: {e}");
            return ExitCode::FAILURE;
        }
        ExitCode::SUCCESS
    })
}

/// Native Rust Tokio HTTP/1.1 Keep-Alive concurrency benchmark (eliminates Python GIL 2.5k RPS ceiling!).
fn run_bench_http(args: &[String]) -> ExitCode {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let port: u16 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(3000);
    let path = args.get(2).map(String::as_str).unwrap_or("/health").to_string();
    let total_reqs: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(20_000);
    let concurrency: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(32).clamp(1, 512);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async move {
        let per_worker = (total_reqs / concurrency).max(1);
        let req_bytes = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: keep-alive\r\n\r\n"
        )
        .into_bytes();
        let addr = format!("127.0.0.1:{port}");
        let t_all = Instant::now();
        let mut handles = Vec::with_capacity(concurrency);

        for _ in 0..concurrency {
            let addr_c = addr.clone();
            let req_c = req_bytes.clone();
            handles.push(tokio::spawn(async move {
                let mut lats_us = Vec::with_capacity(per_worker);
                let mut errors = 0usize;
                let mut stream_opt = tokio::net::TcpStream::connect(&addr_c).await.ok();
                if let Some(ref s) = stream_opt {
                    let _ = s.set_nodelay(true);
                }
                let mut buf = vec![0u8; 4096];

                for _ in 0..per_worker {
                    let t0 = Instant::now();
                    if stream_opt.is_none() {
                        stream_opt = tokio::net::TcpStream::connect(&addr_c).await.ok();
                        if let Some(ref s) = stream_opt {
                            let _ = s.set_nodelay(true);
                        }
                    }
                    let Some(stream) = stream_opt.as_mut() else {
                        errors += 1;
                        continue;
                    };
                    if stream.write_all(&req_c).await.is_err() {
                        errors += 1;
                        stream_opt = None;
                        continue;
                    }
                    // Read full HTTP/1.1 response (headers + Content-Length body)
                    let mut filled = 0usize;
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    let mut close_after = false;
                    let mut ok = false;
                    loop {
                        match stream.read(&mut buf[filled..]).await {
                            Ok(0) | Err(_) => {
                                stream_opt = None;
                                break;
                            }
                            Ok(n) => {
                                filled += n;
                                if header_end.is_none() {
                                    if let Some(pos) = buf[..filled].windows(4).position(|w| w == b"\r\n\r\n") {
                                        let hend = pos + 4;
                                        header_end = Some(hend);
                                        let hdr = std::str::from_utf8(&buf[..pos]).unwrap_or("");
                                        if hdr.starts_with("HTTP/1.1 200") || hdr.starts_with("HTTP/1.0 200") {
                                            ok = true;
                                        }
                                        for line in hdr.lines() {
                                            if let Some((k, v)) = line.split_once(':') {
                                                if k.trim().eq_ignore_ascii_case("content-length") {
                                                    content_len = v.trim().parse().unwrap_or(0);
                                                } else if k.trim().eq_ignore_ascii_case("connection")
                                                    && v.trim().eq_ignore_ascii_case("close")
                                                {
                                                    close_after = true;
                                                }
                                            }
                                        }
                                        if filled >= hend + content_len {
                                            break;
                                        }
                                    }
                                } else if let Some(hend) = header_end {
                                    if filled >= hend + content_len {
                                        break;
                                    }
                                }
                                if filled == buf.len() {
                                    buf.resize(buf.len() * 2, 0);
                                }
                            }
                        }
                    }
                    if close_after {
                        stream_opt = None;
                    }
                    if ok {
                        lats_us.push(t0.elapsed().as_micros() as u64);
                    } else {
                        errors += 1;
                    }
                }
                (lats_us, errors)
            }));
        }

        let mut all_lats = Vec::with_capacity(per_worker * concurrency);
        let mut total_errors = 0usize;
        for h in handles {
            if let Ok((mut l, e)) = h.await {
                all_lats.append(&mut l);
                total_errors += e;
            }
        }
        let elapsed_s = t_all.elapsed().as_secs_f64().max(0.0001);
        all_lats.sort_unstable();
        let n = all_lats.len();
        let rps = (n as f64) / elapsed_s;
        let pct = |p: f64| -> f64 {
            if n == 0 {
                0.0
            } else {
                let idx = ((n as f64) * p) as usize;
                (all_lats[idx.min(n - 1)] as f64) / 1000.0
            }
        };
        println!(
            "{{\"requests\":{n},\"concurrency\":{concurrency},\"errors\":{total_errors},\"rps\":{:.1},\"p50_ms\":{:.3},\"p95_ms\":{:.3},\"p99_ms\":{:.3}}}",
            rps,
            pct(0.50),
            pct(0.95),
            pct(0.99)
        );
    });
    ExitCode::SUCCESS
}

fn run_grep(caps: HostCaps, args: &[String]) -> ExitCode {
    if args.len() < 3 {
        eprintln!("usage: xgbot-rust grep <pattern> <dir> [limit]");
        return ExitCode::from(2);
    }
    let pat = &args[1];
    let dir = &args[2];
    let lim = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(500);
    let t0 = Instant::now();
    match grep_workspace(caps.fs, dir, pat, lim) {
        Ok(matches) => {
            let elapsed_us = t0.elapsed().as_micros() as u64;
            println!("{{\"count\":{},\"elapsed_us\":{elapsed_us}}}", matches.len());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("grep error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run_find(caps: HostCaps, args: &[String]) -> ExitCode {
    if args.len() < 2 {
        eprintln!("usage: xgbot-rust find <dir> [filter]");
        return ExitCode::from(2);
    }
    let dir = &args[1];
    let needle = args.get(2).map(String::as_str).unwrap_or("");
    let t0 = Instant::now();
    let files = find_workspace(caps.fs, dir, needle, 10_000);
    let elapsed_us = t0.elapsed().as_micros() as u64;
    println!("{{\"count\":{},\"elapsed_us\":{elapsed_us}}}", files.len());
    ExitCode::SUCCESS
}

fn run_bench_fts(caps: HostCaps, args: &[String]) -> ExitCode {
    let db_path = args.get(1).map(String::as_str).unwrap_or("/tmp/xgbot_rust_fts.db");
    let num_docs: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(2000);
    let query = args.get(3).map(String::as_str).unwrap_or("settlement merchant alpha");
    let iters: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(100);

    let mut store = match Store::open(caps.fs, db_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("db open failed: {e}");
            return ExitCode::FAILURE;
        }
    };

    let t_idx0 = Instant::now();
    if num_docs > 0 {
        let mut rows = Vec::with_capacity(num_docs);
        for i in 0..num_docs {
            let sid = format!("sess-{}", i / 20);
            let txt = if i % 250 == 7 {
                format!("Turn {i}: Q4 settlement fee audit for merchant alpha net payout 3008 CNY rate 6 percent")
            } else {
                format!("Turn {i}: routine workspace check compiling module {i} with latency telemetry and status ok")
            };
            rows.push((sid, "assistant", txt, 1_735_000_000_000i64 + i as i64));
        }
        if let Err(e) = store.bulk_index_transcripts(&rows) {
            eprintln!("bulk index failed: {e}");
            return ExitCode::FAILURE;
        }
    }
    let idx_us = t_idx0.elapsed().as_micros() as u64;

    let t_q0 = Instant::now();
    let mut total_hits = 0usize;
    for _ in 0..iters {
        if let Ok(hits) = store.search_transcripts(query, 8) {
            total_hits += hits.len();
        }
    }
    let q_total_us = t_q0.elapsed().as_micros() as u64;
    let q_avg_us = if iters > 0 { q_total_us / iters as u64 } else { 0 };
    store.close();
    println!(
        "{{\"docs\":{num_docs},\"index_us\":{idx_us},\"iters\":{iters},\"total_hits\":{total_hits},\"query_total_us\":{q_total_us},\"query_avg_us\":{q_avg_us}}}"
    );
    ExitCode::SUCCESS
}

fn run_bench_redact(args: &[String]) -> ExitCode {
    let iters: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(50_000);
    let sample = "Tool output: Authorization: Bearer abcdefghijklmnopqrstuvwxyz1234567890 key=sk-proj-1234567890abcdef123456 custom=my-configured-provider-secret-9876 done.";
    let secrets = ["my-configured-provider-secret-9876"];
    let mut out = Vec::with_capacity(256);
    let t0 = Instant::now();
    let mut acc = 0usize;
    for _ in 0..iters {
        out.clear();
        if redact_secrets_into(std::hint::black_box(sample), &secrets, &mut out) {
            acc += out.len();
        }
    }
    let elapsed_us = t0.elapsed().as_micros() as u64;
    println!("{{\"iters\":{iters},\"elapsed_us\":{elapsed_us},\"checksum\":{acc}}}");
    ExitCode::SUCCESS
}

fn run_bench_sse(args: &[String]) -> ExitCode {
    let iters: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(50_000);
    let payload = r#"{"id":"chatcmpl-1","choices":[{"index":0,"delta":{"content":"Platform fee updated to 6%","reasoning_content":"compute"},"finish_reason":"stop"}],"usage":{"prompt_tokens":120,"completion_tokens":240}}"#;
    let t0 = Instant::now();
    let mut acc = 0u64;
    for _ in 0..iters {
        let d = parse_llm_sse_fast(std::hint::black_box(payload));
        acc += d.text.len() as u64 + d.output_tokens;
    }
    let elapsed_us = t0.elapsed().as_micros() as u64;
    println!("{{\"iters\":{iters},\"elapsed_us\":{elapsed_us},\"checksum\":{acc}}}");
    ExitCode::SUCCESS
}

fn run_verify() -> ExitCode {
    let reports = [
        verify_turn_hitl_model(),
        verify_tombstone_model(),
        verify_bunny_coalesce_and_gate_model(),
        verify_bunny_verdict_gate_model(),
    ];
    let items: Vec<String> = reports
        .iter()
        .map(|r| {
            format!(
                "{{\"name\":\"{}\",\"proved\":{},\"states\":{},\"transitions\":{}}}",
                r.model_name, r.proved, r.states_explored, r.transitions_checked
            )
        })
        .collect();
    println!("{{\"models\":[{}]}}", items.join(","));
    if reports.iter().all(|r| r.proved) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn main() -> ExitCode {
    let caps = HostCaps::root();
    let args: Vec<String> = env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("serve");
    match cmd {
        "serve" => run_serve(caps, &args),
        "bench-http" => run_bench_http(&args),
        "grep" => run_grep(caps, &args),
        "find" => run_find(caps, &args),
        "bench-fts" => run_bench_fts(caps, &args),
        "bench-redact" => run_bench_redact(&args),
        "bench-sse" => run_bench_sse(&args),
        "verify" => run_verify(),
        _ => {
            print_usage();
            ExitCode::SUCCESS
        }
    }
}
