//! 上游错误分类与脱敏。对外错误先 `redact` 再返回，避免泄露 token / cookie。

use agent2api_wasm_sdk::{json, Error, Value};

use crate::{util, Region};

pub const CREDENTIAL_EXPIRED: &str = "today_credential_expired";

fn text_of(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

pub fn message(body: &Value) -> String {
    [
        body.pointer("/error/message"),
        body.get("message"),
        body.get("msg"),
        body.get("detail"),
        body.get("error"),
        body.pointer("/data/message"),
        body.pointer("/data/error/message"),
    ]
    .into_iter()
    .flatten()
    .find_map(text_of)
    .unwrap_or_else(|| "Today AI 上游错误".into())
    .chars()
    .take(4096)
    .collect()
}

/// 只接受数字业务码；短字符串码单独由 `safe_code` 处理。
pub fn upstream_code(body: &Value) -> Option<i64> {
    [
        body.pointer("/error/code"),
        body.get("code"),
        body.pointer("/data/code"),
    ]
    .into_iter()
    .flatten()
    .find_map(util::integer)
}

/// 上游明确返回的短 code（`^[A-Za-z0-9_.-]{1,128}$`）才允许透传。
pub fn safe_code(body: &Value) -> String {
    [
        body.pointer("/error/code"),
        body.get("code"),
        body.pointer("/data/code"),
    ]
    .into_iter()
    .flatten()
    .find_map(|value| match value {
        Value::String(_) => text_of(value),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    })
    .filter(|code| {
        !code.is_empty()
            && code.len() <= 128
            && code
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
    })
    .unwrap_or_default()
}

pub fn business_error(body: &Value) -> bool {
    body["success"] == false
        || body
            .get("error")
            .is_some_and(|error| !error.is_null() && error != &Value::Bool(false))
        || upstream_code(body).is_some_and(|code| code != 0)
}

fn quota_wording(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    [
        "insufficient",
        "quota",
        "credit",
        "balance",
        "limit",
        "exhaust",
        "payment required",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn prefix(region: Region, status: u16) -> String {
    format!("{} 上游返回 {}：", region.label(), status)
}

/// 幂等前缀：上游 message 里已有同名前缀（一次或多次）时先剥掉，最终只加一次。
fn prefixed(region: Region, status: u16, raw: &str) -> String {
    let prefix = prefix(region, status);
    let mut rest = raw.trim();
    while let Some(stripped) = rest.strip_prefix(prefix.as_str()) {
        rest = stripped.trim_start();
    }
    format!("{prefix}{}", rest.chars().take(1024).collect::<String>())
}

/// 区分「凭据失效」与「已登录但权限/套餐拒绝」。
///
/// 上游 403 可能是权限策略拒绝（如 `You do not have permission to perform this action.`
/// 或 `auth.forbidden`：套餐无权切某档、接口对客户端等级受限），此时 token 依然有效，
/// 绝不能当成 token 过期去续期、换号或阻断后续主会话对话。
fn token_rejected(status: u16, body: &Value, raw: &str) -> bool {
    if status == 401 {
        return true;
    }
    if status != 403 {
        return false;
    }
    let code = safe_code(body).to_ascii_lowercase();
    let lower = raw.to_ascii_lowercase();
    if ["permission", "forbidden", "not have permission"]
        .iter()
        .any(|marker| lower.contains(marker) || code.contains(marker))
    {
        return false;
    }
    [
        "token_expired",
        "token_invalid",
        "invalid_token",
        "session_expired",
        "session_invalid",
        "credential_expired",
    ]
    .iter()
    .any(|marker| code.contains(marker))
        || [
            "token expired",
            "token is expired",
            "expired token",
            "invalid token",
            "token invalid",
            "invalid authorization",
            "missing or invalid authorization",
            "session expired",
            "session is invalid",
            "authentication credentials were not provided",
        ]
        .iter()
        .any(|marker| lower.contains(marker))
}

pub fn classify(region: Region, status: u16, body: &Value) -> Value {
    let raw = message(body);
    let code = upstream_code(body);
    let (kind, mapped) = if token_rejected(status, body, &raw) {
        ("token_expired", status)
    } else if status == 429 {
        ("quota_limited", 429)
    } else if status == 402 || quota_wording(&raw) {
        ("quota_limited", if status == 402 { 402 } else { 429 })
    } else {
        (
            "fatal",
            match status {
                400 | 403 | 404 | 408 | 409 | 413 | 422 => status,
                500..=599 => status,
                _ => 502,
            },
        )
    };
    let message = prefixed(region, status, &raw);
    json!({
        "kind": kind, "status": mapped, "message": message,
        "upstream_code": code, "reset_at": Value::Null
    })
}

pub fn http_error(region: Region, status: u16, body: &Value) -> Error {
    let status = if (400..600).contains(&status) {
        status
    } else {
        502
    };
    let class = classify(region, status, body);
    let mapped = class["status"].as_u64().unwrap_or(502) as u16;
    let fallback = match class["kind"].as_str() {
        Some("token_expired") => "authentication_error",
        Some("quota_limited") if mapped == 402 => "payment_required",
        Some("quota_limited") => "rate_limit_error",
        _ if mapped == 403 => "permission_denied",
        _ if mapped == 400 || mapped == 422 => "invalid_request_error",
        _ if mapped == 404 => "not_found",
        _ if mapped == 413 => "request_too_large",
        _ => "upstream_error",
    };
    let reported = safe_code(body);
    let mut error = Error::http(
        mapped,
        class["message"].as_str().unwrap_or("Today AI 上游错误"),
    )
    .with_code(if reported.is_empty() {
        fallback
    } else {
        reported.as_str()
    });
    if class["kind"] == "token_expired" {
        error.code = Some(CREDENTIAL_EXPIRED.into());
    }
    error.upstream_code = class["upstream_code"].as_i64();
    error.reset_at = class["reset_at"].as_i64();
    error
}

pub fn event(error: &Error) -> Value {
    json!({
        "error": {
            "message": error.message, "status": error.status.unwrap_or(502),
            "type": error.code, "code": error.code,
            "upstream_code": error.upstream_code, "reset_at": error.reset_at
        }
    })
}

pub fn redact(error: &mut Error, secrets: &[&str]) {
    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
        error.message = error.message.replace(secret, "[凭据已隐藏]");
    }
    error.message = error.message.chars().take(4096).collect();
}

pub fn is_auth_failure(error: &Error) -> bool {
    matches!(error.status, Some(401)) || error.code.as_deref() == Some(CREDENTIAL_EXPIRED)
}

/// 宿主侧失败（超时、中止、能力被拒）需要单独处理，不能当作上游业务错误。
pub fn host_failure(error: &Error) -> bool {
    error.status.is_none()
        && matches!(
            error.code.as_deref(),
            Some(
                "forbidden"
                    | "aborted"
                    | "ABORT_ERR"
                    | "cancelled"
                    | "timeout"
                    | "network_timeout"
                    | "upstream_timeout"
                    | "plugin_unavailable"
                    | "plugin_resource_limit"
                    | "plugin_protocol_error"
            )
        )
}

pub fn transport_error(mut error: Error, region: Region) -> Error {
    if error.status.is_some() {
        return error;
    }
    error.message = format!(
        "{} 请求未能完成：{}；请检查网络、出口地区或 Agent2API 代理",
        region.label(),
        error.message
    );
    error.code = Some("upstream_error".into());
    error.status = Some(502);
    error
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_statuses_expire_the_token_but_permission_403_does_not() {
        let body = json!({"message":"insufficient quota"});
        assert_eq!(classify(Region::Cn, 401, &body)["kind"], "token_expired");

        // 权限/套餐拒绝的 403：保持 403，不标 CREDENTIAL_EXPIRED，不视为鉴权失败。
        let error = http_error(
            Region::Global,
            403,
            &json!({"detail":"You do not have permission to perform this action."}),
        );
        assert_eq!(error.status, Some(403));
        assert_eq!(error.code.as_deref(), Some("permission_denied"));
        assert!(!is_auth_failure(&error));
        assert!(error.message.contains("You do not have permission"));
        assert_eq!(
            classify(Region::Global, 403, &json!({"code":"auth.forbidden"}))["kind"],
            "fatal"
        );

        // 明确 token 失效的 403 仍识别为凭据过期。
        let expired = http_error(Region::Global, 403, &json!({"code":"auth.token_expired"}));
        assert_eq!(expired.code.as_deref(), Some(CREDENTIAL_EXPIRED));
        assert!(is_auth_failure(&expired));
        let invalid = http_error(
            Region::Global,
            403,
            &json!({"message":"Missing or invalid Authorization header"}),
        );
        assert!(is_auth_failure(&invalid));
    }

    #[test]
    fn quota_and_rate_limits_are_account_scoped_not_fatal() {
        let body = json!({"message":"insufficient credits"});
        assert_eq!(classify(Region::Cn, 402, &body)["kind"], "quota_limited");
        assert_eq!(
            http_error(Region::Cn, 402, &body).code.as_deref(),
            Some("payment_required")
        );
        assert_eq!(
            http_error(Region::Cn, 429, &json!({})).code.as_deref(),
            Some("rate_limit_error")
        );
    }

    #[test]
    fn only_short_upstream_codes_are_forwarded() {
        let error = http_error(Region::Cn, 400, &json!({"code":"INVALID_PHONE_NUMBER"}));
        assert_eq!(error.code.as_deref(), Some("INVALID_PHONE_NUMBER"));
        let error = http_error(
            Region::Cn,
            500,
            &json!({"code":"<html>very long error page body that must not become a code</html>"}),
        );
        assert_eq!(error.code.as_deref(), Some("upstream_error"));
        assert_eq!(error.status, Some(500));
    }

    #[test]
    fn upstream_prefix_is_added_once_and_never_nested() {
        let label = Region::Cn.label();
        let plain = classify(Region::Cn, 503, &json!({ "message": "服务不可用" }));
        assert_eq!(
            plain["message"],
            format!("{label} 上游返回 503：服务不可用")
        );

        // 上游已带一层前缀：不重复。
        let once = format!("{label} 上游返回 503：服务不可用");
        let body = json!({ "message": once });
        assert_eq!(classify(Region::Cn, 503, &body)["message"], once.as_str());

        // 嵌套两层前缀：折叠成一层。
        let nested = format!("{label} 上游返回 503：{label} 上游返回 503：服务不可用");
        let body = json!({ "message": nested });
        assert_eq!(classify(Region::Cn, 503, &body)["message"], once.as_str());

        // 只折叠与当前 region/status 一致的前缀。
        let other = format!("{} 上游返回 500：boom", Region::Cn.label());
        let body = json!({ "message": other });
        assert_eq!(
            classify(Region::Cn, 503, &body)["message"],
            format!("{label} 上游返回 503：{other}")
        );
    }

    #[test]
    fn redaction_removes_credentials_and_truncates() {
        let mut error = Error::http(401, format!("bad token secret-value {}", "x".repeat(5000)));
        redact(&mut error, &["secret-value"]);
        assert!(!error.message.contains("secret-value"));
        assert!(error.message.chars().count() <= 4096);
    }

    #[test]
    fn business_errors_are_detected_in_successful_http_responses() {
        assert!(business_error(&json!({"success":false,"message":"no"})));
        assert!(business_error(&json!({"code":1001,"message":"x"})));
        assert!(business_error(&json!({"error":{"message":"x"}})));
        assert!(!business_error(&json!({"success":true,"data":{}})));
    }
}
