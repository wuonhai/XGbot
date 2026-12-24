//! XGbot-Rust CLI & Server entrypoint (1:1 CLI parity with Blood for exact 3-way benchmarks).

use std::env;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;
use xgbot_rust::caps::HostCaps;
use xgbot_rust::http_srv;
use xgbot_rust::security::redact_secrets_into;
use xgbot_rust::server::{AppState, ServerConfig, dispatch};
use xgbot_rust::sse::parse_llm_sse_fast;
use xgbot_rust::store::Store;
use xgbot_rust::tools::{find_workspace, grep_workspace};
use xgbot_rust::verify::{verify_tombstone_model, verify_turn_hitl_model};

fn print_usage() {
    println!(
        "xgbot-rust (Rust Ultra zero-GC personal agent — Blood architecture ported)\n\
         Commands:\n  \
           serve [--port N] [--cwd DIR] [--db PATH] [--web-dir DIR]\n  \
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
            _ => i += 1,
        }
    }

    let port = cfg.port;
    let web_dir = cfg.web_dir.clone();
    let state = match AppState::new(caps, cfg) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("xgbot-rust db init failed: {e}");
            return ExitCode::FAILURE;
        }
    };

    let addr = format!("127.0.0.1:{port}");
    eprintln!("xgbot-rust listening on http://{addr} (zero-GC, sqlite3 FTS5 BM25, web={web_dir})");
    if let Err(e) = http_srv::serve(caps.net, &addr, 64, move |req| {
        let st = Arc::clone(&state);
        dispatch(&st, req)
    }) {
        eprintln!("xgbot-rust server error: {e}");
        return ExitCode::FAILURE;
    }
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
    let r1 = verify_turn_hitl_model();
    let r2 = verify_tombstone_model();
    println!(
        "{{\"models\":[{{\"name\":\"{}\",\"proved\":{},\"states\":{},\"transitions\":{}}},{{\"name\":\"{}\",\"proved\":{},\"states\":{},\"transitions\":{}}}]}}",
        r1.model_name, r1.proved, r1.states_explored, r1.transitions_checked,
        r2.model_name, r2.proved, r2.states_explored, r2.transitions_checked
    );
    if r1.proved && r2.proved {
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
