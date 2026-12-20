use std::net::SocketAddr;

use pi_server::{build_router, parse_cli_args, AppState};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let Some(cli) =
        parse_cli_args().map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
    else {
        return Ok(());
    };

    let addr: SocketAddr = format!("{}:{}", cli.host, cli.port).parse()?;
    let state = AppState::new(cli.config);
    let cfg = state.config();
    let tools_count = cfg.build_base_tools().len();
    let skills_count = state.skills_result().skills.len();

    println!(
        "pi-server listening on http://{addr} (provider={}, model={}, api={}, base_url={}, thinking={:?}, context_window={}, max_tokens={}, tools={}, skills={}, sessions_dir={})",
        cfg.default_model.provider,
        cfg.default_model.id,
        cfg.default_model.api,
        cfg.default_model.base_url,
        cfg.default_thinking_level,
        cfg.default_model.context_window,
        cfg.default_model.max_tokens,
        tools_count,
        skills_count,
        cfg.sessions_dir.display(),
    );

    let router = build_router(state);
    let listener = TcpListener::bind(addr).await?;
    axum::serve(listener, router)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;

    Ok(())
}
