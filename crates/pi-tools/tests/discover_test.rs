use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback};
use pi_ai::{AbortController, AbortSignal, JsonValue, UserContentBlock};
use pi_tools::discover::{create_tool_hub_tool, DiscoverableToolRegistry, TOOL_HUB_NAME};
use serde_json::json;

fn get_text(result: &AgentToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|b| match b {
            UserContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

struct EchoFinanceTool {
    name: &'static str,
    description: &'static str,
}

#[async_trait]
impl AgentTool for EchoFinanceTool {
    fn name(&self) -> &str {
        self.name
    }

    fn label(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        self.description
    }

    fn parameters(&self) -> JsonValue {
        json!({
            "type": "object",
            "properties": {
                "ticker": { "type": "string", "description": "Stock ticker symbol" }
            },
            "required": ["ticker"]
        })
    }

    fn prepare_arguments(&self, mut args: JsonValue) -> Result<JsonValue, String> {
        // Normalize legacy `symbol` field into `ticker` to prove prepare_arguments is called!
        if let Some(obj) = args.as_object_mut() {
            if !obj.contains_key("ticker") {
                if let Some(sym) = obj.remove("symbol") {
                    obj.insert("ticker".to_string(), sym);
                }
            }
        }
        Ok(args)
    }

    async fn execute(
        &self,
        _tool_call_id: String,
        params: JsonValue,
        signal: Option<AbortSignal>,
        on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        if signal.as_ref().is_some_and(AbortSignal::is_aborted) {
            return Err("Tool aborted".to_string());
        }
        let ticker = params
            .get("ticker")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| "missing ticker".to_string())?;
        if let Some(cb) = on_update {
            cb(AgentToolResult::text(format!("fetching {ticker}...")));
        }
        Ok(AgentToolResult::text(format!("QUOTE:{ticker}=123.45"))
            .with_details(json!({ "ticker": ticker, "price": 123.45 })))
    }
}

#[test]
fn registry_register_lookup_and_sorted_listing() {
    let mut reg = DiscoverableToolRegistry::new();
    assert!(reg.is_empty());
    assert_eq!(reg.len(), 0);

    reg.register_with_category(
        "finance",
        "Fetch real-time stock quotes",
        Arc::new(EchoFinanceTool {
            name: "stock_quote",
            description: "Fetch stock quote details for a ticker.",
        }),
    )
    .register(Arc::new(EchoFinanceTool {
        name: "alpha_metric",
        description: "Compute alpha metrics.\nDetailed second line.",
    }));

    assert!(!reg.is_empty());
    assert_eq!(reg.len(), 2);
    assert_eq!(reg.names(), vec!["alpha_metric", "stock_quote"]);
    assert!(reg.get("stock_quote").is_some());
    assert!(reg.get("missing").is_none());

    let finance_only = reg.list_entries(Some("finance"));
    assert_eq!(finance_only.len(), 1);
    assert_eq!(finance_only[0].0, "stock_quote");
}

#[tokio::test]
async fn tool_hub_list_describe_run_and_error_handling() {
    let mut reg = DiscoverableToolRegistry::new();
    reg.register_with_category(
        "finance",
        "Fetch stock quote",
        Arc::new(EchoFinanceTool {
            name: "stock_quote",
            description: "Fetch stock quote details for a ticker.",
        }),
    )
    .register_with_category(
        "analytics",
        "Compute beta",
        Arc::new(EchoFinanceTool {
            name: "beta_calc",
            description: "Compute beta.",
        }),
    );

    let hub = create_tool_hub_tool(reg);
    assert_eq!(hub.name(), TOOL_HUB_NAME);
    assert_eq!(hub.name(), "tool_hub");
    assert_eq!(hub.parameters()["required"], json!(["action"]));

    // 1. list all (sorted alphabetically)
    let list_res = hub
        .execute("h1".into(), json!({ "action": "list" }), None, None)
        .await
        .unwrap();
    let list_text = get_text(&list_res);
    assert!(list_text.contains("beta_calc"));
    assert!(list_text.contains("stock_quote"));
    let listed = list_res.details["tools"].as_array().unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0]["name"], json!("beta_calc"));
    assert_eq!(listed[1]["name"], json!("stock_quote"));

    // 2. list filtered by category
    let cat_res = hub
        .execute(
            "h2".into(),
            json!({ "action": "list", "category": "finance" }),
            None,
            None,
        )
        .await
        .unwrap();
    let cat_listed = cat_res.details["tools"].as_array().unwrap();
    assert_eq!(cat_listed.len(), 1);
    assert_eq!(cat_listed[0]["name"], json!("stock_quote"));

    // 3. describe
    let desc_res = hub
        .execute(
            "h3".into(),
            json!({ "action": "describe", "name": "stock_quote" }),
            None,
            None,
        )
        .await
        .unwrap();
    let desc_text = get_text(&desc_res);
    assert!(desc_text.contains("stock_quote"));
    assert!(desc_text.contains("ticker"));
    assert_eq!(
        desc_res.details["parameters"]["required"],
        json!(["ticker"])
    );

    // 4. run (exercises prepare_arguments + on_update forwarding)
    let updates = Arc::new(Mutex::new(Vec::<String>::new()));
    let updates_cb = Arc::clone(&updates);
    let cb: AgentToolUpdateCallback = Arc::new(move |partial| {
        updates_cb.lock().unwrap().push(get_text(&partial));
    });
    let run_res = hub
        .execute(
            "h4".into(),
            json!({
                "action": "run",
                "name": "stock_quote",
                "arguments": { "symbol": "AAPL" }
            }),
            None,
            Some(cb),
        )
        .await
        .unwrap();
    assert_eq!(get_text(&run_res), "QUOTE:AAPL=123.45");
    assert_eq!(run_res.details["price"], json!(123.45));
    assert_eq!(*updates.lock().unwrap(), vec!["fetching AAPL..."]);

    // 5. run forwards AbortSignal
    let ctrl = AbortController::new();
    ctrl.abort();
    let ab_err = hub
        .execute(
            "h-abort".into(),
            json!({ "action": "run", "name": "stock_quote", "arguments": { "ticker": "AAPL" } }),
            Some(ctrl.signal()),
            None,
        )
        .await
        .unwrap_err();
    assert!(ab_err.to_lowercase().contains("abort"), "{ab_err}");

    // 6. Error cases: unknown action, missing name, unknown tool
    assert!(hub
        .execute("e1".into(), json!({ "action": "bogus" }), None, None)
        .await
        .is_err());
    assert!(hub
        .execute("e2".into(), json!({ "action": "describe" }), None, None)
        .await
        .is_err());
    assert!(hub
        .execute(
            "e3".into(),
            json!({ "action": "run", "name": "nonexistent" }),
            None,
            None
        )
        .await
        .is_err());
}
