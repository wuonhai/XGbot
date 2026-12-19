use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use mock_finance_cli::{
    fetch_tools_manifest, list_demo_accounts, open_db, run_execute, run_preview, CliError,
};
use serde_json::Value;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Channel {
    Web,
    Agent,
    Cli,
}

impl Channel {
    fn as_str(self) -> &'static str {
        match self {
            Channel::Web => "web",
            Channel::Agent => "agent",
            Channel::Cli => "cli",
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "mock-finance-cli",
    about = "Mock External Finance App CLI implementing the External App CLI Protocol (JSON-only stdout)"
)]
struct Cli {
    /// Path to SQLite database file (defaults to data/mock_finance.db)
    #[arg(long, global = true, env = "XGBOT_FINANCE_DB_PATH")]
    db: Option<PathBuf>,

    /// Actor user ID (e.g. u_cashier_01, u_accountant_01, u_lead_01, u_boss_01)
    #[arg(long, global = true)]
    actor: Option<String>,

    /// Accounting book ID override (defaults to actor's default book_longlin)
    #[arg(long, global = true)]
    book: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List demo actor accounts and their RBAC permissions
    Accounts,

    /// Output role-filtered CliToolsManifest for the given --actor
    Tools,

    /// Compute dry-run BeforeAfterPreview without mutating persistent DB state
    Preview {
        /// Tool name (snake_case)
        #[arg(long)]
        tool: String,

        /// JSON object arguments for the tool
        #[arg(long, default_value = "{}")]
        args: String,

        /// Optional expected optimistic-lock version
        #[arg(long = "expected-version")]
        expected_version: Option<u64>,

        /// Optional idempotency key to echo in preview
        #[arg(long = "idempotency-key")]
        idempotency_key: Option<String>,
    },

    /// Execute a read or write tool with RBAC, ACID transaction, optimistic locking, and audit logs
    #[command(alias = "exec")]
    Execute {
        /// Tool name (snake_case)
        #[arg(long)]
        tool: String,

        /// JSON object arguments for the tool
        #[arg(long, default_value = "{}")]
        args: String,

        /// Expected optimistic-lock version (returns exit code 2 on conflict)
        #[arg(long = "expected-version")]
        expected_version: Option<u64>,

        /// Idempotency key preventing duplicate writes on retry
        #[arg(long = "idempotency-key")]
        idempotency_key: Option<String>,

        /// Invocation channel recorded in audit_logs
        #[arg(long, value_enum, default_value_t = Channel::Cli)]
        channel: Channel,
    },
}

fn parse_args_json(raw: &str) -> Result<Value, CliError> {
    let val: Value = serde_json::from_str(raw)
        .map_err(|e| CliError::Validation(format!("无效的 --args JSON 参数: {e}")))?;
    if !val.is_object() {
        return Err(CliError::Validation(
            "--args 必须是 JSON 对象（例如 '{}'）".into(),
        ));
    }
    Ok(val)
}

fn require_actor(actor: &Option<String>) -> Result<&str, CliError> {
    actor
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CliError::Validation("缺少必填参数 --actor <id>".into()))
}

fn run(cli: Cli) -> Result<String, CliError> {
    let mut conn = open_db(cli.db.as_deref())?;
    let book_ref = cli.book.as_deref();

    match cli.command {
        Command::Accounts => {
            let accounts = list_demo_accounts(&conn)?;
            Ok(serde_json::to_string(&accounts)?)
        }
        Command::Tools => {
            let actor_id = require_actor(&cli.actor)?;
            let manifest = fetch_tools_manifest(&conn, actor_id, book_ref)?;
            Ok(serde_json::to_string(&manifest)?)
        }
        Command::Preview {
            tool,
            args,
            expected_version,
            idempotency_key,
        } => {
            let actor_id = require_actor(&cli.actor)?;
            let args_val = parse_args_json(&args)?;
            let preview = run_preview(
                &mut conn,
                actor_id,
                book_ref,
                &tool,
                &args_val,
                expected_version,
                idempotency_key.as_deref(),
            )?;
            Ok(serde_json::to_string(&preview)?)
        }
        Command::Execute {
            tool,
            args,
            expected_version,
            idempotency_key,
            channel,
        } => {
            let actor_id = require_actor(&cli.actor)?;
            let args_val = parse_args_json(&args)?;
            let resp = run_execute(
                &mut conn,
                actor_id,
                book_ref,
                &tool,
                &args_val,
                expected_version,
                idempotency_key.as_deref(),
                channel.as_str(),
            )?;
            Ok(serde_json::to_string(&resp)?)
        }
    }
}

fn main() {
    let cli = Cli::parse();
    match run(cli) {
        Ok(json_out) => {
            println!("{json_out}");
        }
        Err(err) => {
            let code = err.exit_code();
            let err_resp = err.to_execute_response();
            eprintln!("[mock-finance-cli] exit={code} error={err}");
            match serde_json::to_string(&err_resp) {
                Ok(s) => println!("{s}"),
                Err(_) => println!("{{\"ok\":false,\"error\":\"internal serialization error\"}}"),
            }
            std::process::exit(code);
        }
    }
}
