//! TDD integration tests for Codex-style `.xgbot/config.toml` provider & key management:
//! - Config discovery strictly uses `.xgbot/config.toml` (never `.pi/config.toml`)
//! - Supports both direct string `api_key` and environment variable `env_key` / `${VAR}`
//! - HTTP APIs NEVER expose plaintext API keys (only masked previews / env var names)
//! - Runtime hot-switching, edit-without-wiping-key, manual file reload, and dynamic key update on open sessions
use super::budget::run;
use super::recovery::{create, get};
use super::*;

#[test]
fn discovers_xgbot_config_toml_with_precedence_and_ignores_dot_pi() {
    let dir = tempdir().unwrap();
    let home = dir.path().join("home");
    let cwd = dir.path().join("workspace");
    fs::create_dir_all(home.join(".xgbot")).unwrap();
    fs::create_dir_all(cwd.join(".pi")).unwrap();

    // `.pi/config.toml` must be completely ignored so we never collide with upstream Pi CLI
    fs::write(
        cwd.join(".pi").join("config.toml"),
        r#"
model_provider = "pi_trap"
[model_providers.pi_trap]
provider = "openai"
api = "openai-completions"
base_url = "https://trap.example.com/v1"
model = "trap-model"
api_key = "sk-trap-0000"
"#,
    )
    .unwrap();

    // Global `~/.xgbot/config.toml`
    fs::write(
        home.join(".xgbot").join("config.toml"),
        r#"
model_provider = "global_ds"
thinking = "low"

[model_providers.global_ds]
name = "Global DeepSeek"
provider = "deepseek"
api = "anthropic-messages"
base_url = "https://global.example.com/anthropic"
model = "deepseek-global"
env_key = "CUSTOM_DS_KEY"
"#,
    )
    .unwrap();

    let mut env = HashMap::new();
    env.insert("USERPROFILE".into(), home.display().to_string());
    env.insert("CUSTOM_DS_KEY".into(), "env-resolved-secret".into());

    let parsed = parse_cli_args_with_env(["--cwd", cwd.to_str().unwrap()], &env)
        .unwrap()
        .unwrap();
    assert_eq!(parsed.config.default_model.id, "deepseek-global");
    assert_eq!(
        parsed.config.default_model.base_url,
        "https://global.example.com/anthropic"
    );
    assert_eq!(parsed.config.api_key.as_deref(), Some("env-resolved-secret"));
    assert_eq!(parsed.config.default_thinking_level, ThinkingLevel::Low);
    assert_eq!(
        parsed.config.config_path.as_deref(),
        Some(home.join(".xgbot").join("config.toml").as_path())
    );

    // Project-local `<cwd>/.xgbot/config.toml` overrides global `~/.xgbot/config.toml`
    fs::create_dir_all(cwd.join(".xgbot")).unwrap();
    fs::write(
        cwd.join(".xgbot").join("config.toml"),
        r#"
model_provider = "local_relay"
[model_providers.local_relay]
name = "Local Relay"
provider = "openai"
api = "openai-completions"
base_url = "https://local-relay.example.com/v1"
model = "gpt-local"
api_key = "sk-local-literal-1234"
"#,
    )
    .unwrap();
    let parsed_local = parse_cli_args_with_env(["--cwd", cwd.to_str().unwrap()], &env)
        .unwrap()
        .unwrap();
    assert_eq!(parsed_local.config.default_model.id, "gpt-local");
    assert_eq!(
        parsed_local.config.default_model.base_url,
        "https://local-relay.example.com/v1"
    );
    assert_eq!(
        parsed_local.config.api_key.as_deref(),
        Some("sk-local-literal-1234")
    );
    assert_eq!(
        parsed_local.config.config_path.as_deref(),
        Some(cwd.join(".xgbot").join("config.toml").as_path())
    );

    // Explicit CLI flag overrides `.xgbot/config.toml`
    let parsed_override = parse_cli_args_with_env(
        [
            "--cwd",
            cwd.to_str().unwrap(),
            "--model",
            "cli-override-model",
            "--api-key",
            "sk-cli-override",
        ],
        &env,
    )
    .unwrap()
    .unwrap();
    assert_eq!(parsed_override.config.default_model.id, "cli-override-model");
    assert_eq!(
        parsed_override.config.api_key.as_deref(),
        Some("sk-cli-override")
    );
}

#[tokio::test]
async fn providers_api_never_leaks_plaintext_persists_toml_switches_and_reloads() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let config_file = dir.path().join(".xgbot").join("config.toml");
    cfg.config_path = Some(config_file.clone());

    let s = spawn_test_server(cfg).await;
    let secret = "sk-super-secret-value-9988";

    // 1. Create a literal-key profile via PUT /providers/relay
    let put_resp = s
        .client
        .put(format!("{}/providers/relay", s.base_url))
        .json(&json!({
            "name": "中转站备用",
            "provider": "openai",
            "api": "openai-completions",
            "baseUrl": "https://relay.example.com/v1",
            "model": "gpt-5-mini",
            "keyMode": "literal",
            "envKey": null,
            "apiKey": secret,
            "contextWindow": 128000,
            "maxTokens": 16384,
            "setActive": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_resp.status(), 200);
    let put_text = put_resp.text().await.unwrap();
    assert!(
        !put_text.contains(secret),
        "PUT response must NEVER leak plaintext key: {put_text}"
    );
    let snap: Value = serde_json::from_str(&put_text).unwrap();
    assert_eq!(snap["activeId"], "relay");
    assert_eq!(snap["activeModel"], "gpt-5-mini");
    assert_eq!(snap["providers"][0]["keyMode"], "literal");
    assert_eq!(snap["providers"][0]["keyPreview"], "sk-••••9988");
    assert_eq!(snap["providers"][0]["keyConfigured"], true);

    // 2. Verify `.xgbot/config.toml` was persisted cleanly on disk
    let on_disk = fs::read_to_string(&config_file).unwrap();
    assert!(on_disk.contains("model_provider = \"relay\""));
    assert!(on_disk.contains("[model_providers.relay]"));
    assert!(on_disk.contains("base_url = \"https://relay.example.com/v1\""));

    // 3. GET /providers and GET /health must NEVER leak plaintext key
    let get_text = s
        .client
        .get(format!("{}/providers", s.base_url))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!get_text.contains(secret));
    let health = get(&s, "/health").await;
    assert_eq!(health["model"], "gpt-5-mini");
    assert_eq!(health["active_provider_id"], "relay");
    assert!(!health.to_string().contains(secret));

    // 4. Editing relay without re-entering apiKey preserves existing secret on disk
    let edit_resp = s
        .client
        .put(format!("{}/providers/relay", s.base_url))
        .json(&json!({
            "name": "中转站-已改名",
            "provider": "openai",
            "api": "openai-completions",
            "baseUrl": "https://relay2.example.com/v1",
            "model": "gpt-5",
            "keyMode": "literal",
            "envKey": null,
            "apiKey": null,
            "contextWindow": 128000,
            "maxTokens": 16384,
            "setActive": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(edit_resp.status(), 200);
    let edit_val: Value = edit_resp.json().await.unwrap();
    assert_eq!(edit_val["providers"][0]["keyPreview"], "sk-••••9988");
    assert!(fs::read_to_string(&config_file).unwrap().contains(secret));

    // 5. Add an env_key profile and hot-switch active to it
    let env_resp = s
        .client
        .put(format!("{}/providers/ds_env", s.base_url))
        .json(&json!({
            "name": "DeepSeek 环境变量",
            "provider": "deepseek",
            "api": "anthropic-messages",
            "baseUrl": "https://api.deepseek.com/anthropic",
            "model": "deepseek-flash",
            "keyMode": "env",
            "envKey": "DEEPSEEK_API_KEY",
            "apiKey": null,
            "contextWindow": 400000,
            "maxTokens": 128000,
            "setActive": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(env_resp.status(), 200);
    let sw = s
        .client
        .put(format!("{}/providers/active", s.base_url))
        .json(&json!({ "id": "ds_env" }))
        .send()
        .await
        .unwrap();
    assert_eq!(sw.status(), 200);
    assert_eq!(get(&s, "/health").await["model"], "deepseek-flash");

    // 6. Manual edit of `.xgbot/config.toml` + POST /providers/reload picks up changes live
    fs::write(
        &config_file,
        r#"
model_provider = "manual"
[model_providers.manual]
name = "手写配置"
provider = "anthropic"
api = "anthropic-messages"
base_url = "https://manual.example.com"
model = "claude-manual"
env_key = "ANTHROPIC_API_KEY"
"#,
    )
    .unwrap();
    let rel = s
        .client
        .post(format!("{}/providers/reload", s.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(rel.status(), 200);
    assert_eq!(get(&s, "/health").await["model"], "claude-manual");
    assert_eq!(
        get(&s, "/health").await["base_url"],
        "https://manual.example.com"
    );

    // 7. Reject invalid IDs, URLs, APIs, and env var names
    for (id, body) in [
        (
            "__proto__",
            json!({"provider":"openai","api":"openai-completions","baseUrl":"https://a.com","model":"m","keyMode":"none"}),
        ),
        (
            "bad_url",
            json!({"provider":"openai","api":"openai-completions","baseUrl":"ftp://a.com","model":"m","keyMode":"none"}),
        ),
        (
            "bad_api",
            json!({"provider":"openai","api":"unknown-proto","baseUrl":"https://a.com","model":"m","keyMode":"none"}),
        ),
        (
            "bad_env",
            json!({"provider":"openai","api":"openai-completions","baseUrl":"https://a.com","model":"m","keyMode":"env","envKey":"INVALID-VAR!"}),
        ),
    ] {
        let r = s
            .client
            .put(format!("{}/providers/{id}", s.base_url))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "should reject {id}: {body}");
    }

    faux.unregister();
}

#[tokio::test]
async fn open_session_dynamically_picks_up_rotated_api_key_without_restart() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let model = faux.get_model();
    let mut cfg = base_config(dir.path().into(), dir.path().join("sessions"), model.clone());
    cfg.config_path = Some(dir.path().join(".xgbot").join("config.toml"));
    cfg.api_key = None;

    let seen_keys = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let k1 = seen_keys.clone();
    let k2 = seen_keys.clone();
    faux.set_responses(vec![
        FauxResponseStep::from_sync(move |_ctx, opts, _, _| {
            k1.lock()
                .unwrap()
                .push(opts.and_then(|o| o.base.api_key.clone()));
            Ok(faux_assistant_text("first turn ok"))
        }),
        FauxResponseStep::from_sync(move |_ctx, opts, _, _| {
            k2.lock()
                .unwrap()
                .push(opts.and_then(|o| o.base.api_key.clone()));
            Ok(faux_assistant_text("second turn ok"))
        }),
    ]);

    let s = spawn_test_server(cfg).await;
    // Create session first with faux's custom API, then manage its key via ProviderStore
    let sid = create(&s).await["id"].as_str().unwrap().to_string();
    let path = format!("/sessions/{sid}");

    let upsert = |secret: &str| {
        s.client
            .put(format!("{}/providers/faux_prof", s.base_url))
            .json(&json!({
                "name": "Faux Profile",
                "provider": model.provider,
                "api": "openai-completions",
                "baseUrl": model.base_url,
                "model": model.id,
                "keyMode": "literal",
                "envKey": null,
                "apiKey": secret,
                "setActive": true
            }))
            .send()
    };
    assert_eq!(upsert("sk-first-key-1111").await.unwrap().status(), 200);
    run(&s, &path, "prompt", json!({"message": "turn 1"})).await;

    // Rotate the API key at runtime while the session is ALREADY OPEN (no server restart!)
    assert_eq!(upsert("sk-rotated-key-2222").await.unwrap().status(), 200);
    run(&s, &path, "prompt", json!({"message": "turn 2"})).await;

    let keys = seen_keys.lock().unwrap().clone();
    assert_eq!(
        keys,
        vec![
            Some("sk-first-key-1111".to_string()),
            Some("sk-rotated-key-2222".to_string())
        ]
    );
    faux.unregister();
}

#[tokio::test]
async fn provider_store_deepseek_key_enables_web_tools_per_session() {
    let dir = tempdir().unwrap();
    let cfg_path = dir.path().join(".xgbot").join("config.toml");
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    cfg.config_path = Some(cfg_path);
    cfg.api_key = None;
    cfg.enable_web_tools = false;

    let s = spawn_test_server(cfg).await;

    // Register a DeepSeek profile with a literal key via ProviderStore
    let up = s
        .client
        .put(format!("{}/providers/ds_live", s.base_url))
        .json(&json!({
            "name": "DeepSeek Live",
            "provider": "deepseek",
            "api": "anthropic-messages",
            "baseUrl": "https://api.deepseek.com/anthropic",
            "model": "deepseek-flash",
            "keyMode": "literal",
            "envKey": null,
            "apiKey": "sk-web-tools-key-9999",
            "setActive": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(up.status(), 200);

    // /health reports web_tools_ready=true even though global enable_web_tools=false
    let health = get(&s, "/health").await;
    assert_eq!(health["web_tools_enabled"], false);
    assert_eq!(health["web_tools_ready"], true);

    // Per-session enableWebTools=true activates web_search & web_fetch and persists across GET
    let created: Value = s
        .client
        .post(format!("{}/sessions", s.base_url))
        .json(&json!({ "enableWebTools": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created["enableWebTools"], true);
    let sid = created["id"].as_str().unwrap();
    let detail = get(&s, &format!("/sessions/{sid}")).await;
    assert_eq!(detail["enableWebTools"], true);

    // Per-session enableWebTools=false stays disabled
    let created_off: Value = s
        .client
        .post(format!("{}/sessions", s.base_url))
        .json(&json!({ "enableWebTools": false }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created_off["enableWebTools"], false);
    faux.unregister();
}
