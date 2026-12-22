//! A small host using the normal pi-server CLI and one trusted extension.
use pi_server::{
    build_router, parse_cli_args, Decision, Extension, Invocation, ServerEvent, SessionHooks,
};
use tokio::net::TcpListener;

struct Review {
    session_id: String,
}

impl SessionHooks for Review {
    fn prompt_context(&self, _: &str) -> Option<String> {
        Some("Explain the intended change before requesting approval.".into())
    }

    fn guard(&self, call: &Invocation<'_>) -> Decision {
        match call.name {
            "write" | "edit" | "shell" | "bash" | "zsh" | "powershell" => Decision::Confirm,
            _ => Decision::Allow,
        }
    }

    fn on_event(&self, event: &ServerEvent) {
        if let ServerEvent::Lifecycle("run_end", cursor) = event {
            println!("session={} status={}", self.session_id, cursor["status"]);
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let Some(cli) = parse_cli_args().map_err(std::io::Error::other)? else {
        return Ok(());
    };
    let review = Extension::new("review", "1").on_session(|info| Review {
        session_id: info.id.to_owned(),
    });
    let listener = TcpListener::bind((cli.host.as_str(), cli.port)).await?;
    let state = cli.into_state([review])?;
    println!("Listening on http://{}", listener.local_addr()?);
    axum::serve(listener, build_router(state)).await?;
    Ok(())
}
