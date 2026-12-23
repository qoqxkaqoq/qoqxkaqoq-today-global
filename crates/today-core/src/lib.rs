//! Today AI 双站共享协议实现。入口 crate 只传入选定的 `Region`。

mod account;
mod chat;
mod config;
mod errors;
mod http;
mod login;
mod models;
mod region;
mod usage;
mod util;

pub use region::Region;

use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};

/// 纯 wrapper：使用默认声明的上下文窗口，便于单测不触发 `settings.get`。
#[cfg(test)]
fn metadata(region: Region) -> Value {
    metadata_with_context(region, config::DEFAULT_CONTEXT_WINDOW)
}

fn metadata_with_context(region: Region, context_window: i64) -> Value {
    use sdk::error_rules::{attach, class};
    let metadata = json!({
        "id": region.id(), "label": region.label(), "order": region.order(),
        "capabilities": {
            "chat": true, "stateful": false, "refresh": true, "model_refresh": true,
            "usage": true, "checkin": false, "claims": false, "web_login": false,
            "sse_model_rewrite": true, "sse_strip_newline_chunks": false,
            "anonymous_default_session": false, "system_proxy_when_unset": true,
            "refresh_uses_account": true, "supports_default_model": true,
            "env_credentials": false
        },
        "login_methods": match region.login_kind() {
            "sms" => json!([{ "kind": "sms", "hint": "手机号验证码登录" }]),
            _ => json!([{ "kind": "browser", "button": "邮箱验证码登录", "browserMode": "none" }]),
        },
        "account_features": {
            "identifier": ["userId"], "expiry": ["expiresAt"],
            "long_lived": true, "usage": true, "credit_detail": true
        },
        "refusal_finishes": ["content_filter"],
        "refusal_markers": [],
        "default_models": region.fallback_models_with_context(context_window),
        "settings_schema": config::schema(region)
    });
    attach(
        metadata,
        vec![
            class("auth", &[401, 403], &[errors::CREDENTIAL_EXPIRED]),
            class("rate_limit", &[429], &[]),
            class("quota", &[402], &[]),
        ],
        vec![],
    )
}

/// `init` / `provider.info` 的运行时元数据：从配置读取 `contextWindow`。
fn runtime_metadata(region: Region) -> Result<Value> {
    let context_window = config::Config::context_window()?;
    Ok(metadata_with_context(region, context_window))
}

fn status(params: &Value) -> u16 {
    params["status"]
        .as_u64()
        .and_then(|status| u16::try_from(status).ok())
        .unwrap_or(502)
}

pub fn handle(region: Region, method: &str, params: Value) -> Result<Value> {
    match method {
        "init" => Ok(json!([runtime_metadata(region)?])),
        "ping" => Ok(json!(true)),
        "provider.info" => runtime_metadata(region),
        "admin.action" if params["action"] == "auth.methods" => Ok(login::methods(
            region,
            params["payload"]["locale"].as_str().unwrap_or("zh-CN"),
        )),
        "admin.action"
            if matches!(
                params["action"].as_str(),
                Some("login.sms.send" | "login.sms-send")
            ) =>
        {
            login::sms_send(&params)
        }
        "login.sms.send" => login::sms_send(&params),
        "admin.action"
            if matches!(
                params["action"].as_str(),
                Some("login.sms.verify" | "login.sms-verify")
            ) =>
        {
            login::sms_verify(&params)
        }
        "login.sms.verify" => login::sms_verify(&params),
        "account.normalize" => account::normalize(region, &params),
        "account.view" => Ok(account::view(&params["secret"])),
        "account.identity" => Ok(json!(account::identity(region, &params["secret"])?)),
        "token.ensure" => account::token(region, false).map(|token| json!(token)),
        "token.refresh" => account::token(region, true).map(|token| json!(token)),
        "token.expiring" => account::due(
            region,
            sdk::expiring_lead(&params, account::MAINTENANCE_REFRESH_LEAD_MS),
        )
        .map(|due| json!(due)),
        "login.start" => login::start(region, &params),
        "login.submit" => login::submit(region, &params),
        "login.poll" => login::poll(region, &params),
        "login.cancel" => login::cancel_all(region, &params),
        "models.list" => models::cached(region),
        "models.refresh" => models::refresh(region, &params),
        "usage.query" => usage::query(region),
        "conversation" => {
            chat::forward(region, params)?;
            Ok(Value::Null)
        }
        "classify" => Ok(errors::classify(region, status(&params), &params["body"])),
        "is_error_response" => Ok(json!(
            status(&params) >= 400 || errors::business_error(&params["body"])
        )),
        "error.policy" => Ok(json!({ "stop": false })),
        "retry.decision" => Ok(json!({ "action": "default" })),
        "retry_advice" => Ok(Value::Null),
        "cooldown_models" => Ok(json!({ "models": [] })),
        "refusal_markers" => Ok(json!({ "finishes": ["content_filter"], "markers": [] })),
        "reasoning_patch" => Ok(json!({
            "action": "skip",
            "reason": "Today AI 在 conversation 中按账号当前档位输出思考内容，不单独改写 reasoning 参数"
        })),
        "images.capabilities" => Ok(json!({ "generation": false, "editing": false })),
        _ => Err(Error::unsupported()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_declares_only_supported_login_and_error_classes() {
        let cn = metadata(Region::Cn);
        assert_eq!(cn["login_methods"][0]["kind"], "sms");
        assert_eq!(cn["capabilities"]["checkin"], false);
        assert_eq!(cn["capabilities"]["web_login"], false);
        assert_eq!(cn["default_models"][0]["id"], "today");
        let classes = cn["error_classifications"].as_array().unwrap();
        let auth = classes
            .iter()
            .find(|class| class["kind"] == "auth")
            .expect("auth class");
        assert!(auth["codes"]
            .as_array()
            .unwrap()
            .contains(&json!(errors::CREDENTIAL_EXPIRED)));
        let global = metadata(Region::Global);
        assert_eq!(global["id"], "today-global");
        assert_eq!(global["login_methods"][0]["kind"], "browser");
    }

    #[test]
    fn metadata_declares_settings_schema_for_context_window() {
        let schema = &metadata(Region::Cn)["settings_schema"];
        assert_eq!(schema["version"], 1);
        assert_eq!(schema["fields"][0]["key"], "contextWindow");
        assert_eq!(schema["fields"][0]["type"], "number");
        assert_eq!(
            schema["fields"][0]["default"],
            config::DEFAULT_CONTEXT_WINDOW
        );
        // 顶层不能出现 SDK Schema 不认识的 region 字段。
        assert!(schema.get("region").is_none());
    }

    #[test]
    fn metadata_with_context_uses_the_configured_value_for_fallback_models() {
        let default = metadata_with_context(Region::Cn, config::DEFAULT_CONTEXT_WINDOW);
        assert_eq!(
            default["default_models"][0]["maxInputTokens"],
            config::DEFAULT_CONTEXT_WINDOW
        );
        let custom = metadata_with_context(Region::Global, 640_000);
        assert_eq!(custom["default_models"][0]["maxInputTokens"], 640_000);
        assert_eq!(
            custom["default_models"][0]["maxOutputTokens"],
            config::DEFAULT_MAX_OUTPUT_TOKENS
        );
        let global = metadata(Region::Global);
        assert_eq!(global["id"], "today-global");
        assert_eq!(global["login_methods"][0]["kind"], "browser");
    }

    #[test]
    fn fixed_host_contracts_are_stable() {
        assert_eq!(handle(Region::Cn, "ping", json!({})).unwrap(), json!(true));
        assert_eq!(
            handle(Region::Cn, "error.policy", json!({})).unwrap(),
            json!({ "stop": false })
        );
        assert_eq!(
            handle(Region::Cn, "retry.decision", json!({})).unwrap(),
            json!({ "action": "default" })
        );
        assert_eq!(
            handle(Region::Cn, "cooldown_models", json!({})).unwrap(),
            json!({ "models": [] })
        );
        assert_eq!(
            handle(Region::Cn, "images.capabilities", json!({})).unwrap(),
            json!({ "generation": false, "editing": false })
        );
        assert_eq!(
            handle(Region::Cn, "unknown", json!({})).unwrap_err().status,
            None
        );
    }

    #[test]
    fn classify_and_error_detection_follow_upstream_statuses() {
        let class = handle(
            Region::Cn,
            "classify",
            json!({ "status": 401, "body": { "message": "expired" } }),
        )
        .unwrap();
        assert_eq!(class["kind"], "token_expired");
        assert_eq!(
            handle(
                Region::Cn,
                "is_error_response",
                json!({ "status": 200, "body": { "success": false } })
            )
            .unwrap(),
            json!(true)
        );
        assert_eq!(
            handle(
                Region::Cn,
                "is_error_response",
                json!({ "status": 200, "body": { "success": true } })
            )
            .unwrap(),
            json!(false)
        );
    }
}
