//! 全部上游 HTTP 调用。请求只落在 `wasm.json` 声明的精确 origins 内。

use agent2api_wasm_sdk::{self as sdk, http, json, Error, Result, Value};

use crate::{account, errors, util, Region};

pub const MAX_RESPONSE: usize = 4 * 1024 * 1024;
/// Today 单条 canonical 消息请求体硬限。
pub const BODY_LIMIT: usize = 1024 * 1024;
const REQUEST_TIMEOUT_MS: u64 = 30_000;

/// 仅用于国内站「参考 CN 协议」（Android 客户端）的 User-Agent。
pub const CN_UA: &str =
    "Today/1.28.2 Version/1.28.2 Build/3351 Device/(Android)(arm64; Android 16) NetType/WiFi";
/// 仅用于国内站参考 CN 协议的 Android 客户端能力声明。
pub const CN_CLIENT_CAPS: &str = "chat.brief_card.v1,chat.qa_cardflow_single.v1,chat.health_metric_card.v1,chat.automation_card.v1,chat.follow_up_recommendations.v1,chat.message_reactions.unicode.v1,chat.browser.v1,connectors.account_management.v1";
/// 国内站历史轮询固定取最近 16 条。
const CN_HISTORY_LIMIT_PATH: &str = "/v2/messages?limit=16";

pub struct Reply {
    pub status: u16,
    pub body: Value,
}

pub fn headers(region: Region, token: Option<&str>, device: &str, json_body: bool) -> Value {
    base_headers(
        region,
        token,
        device,
        json_body,
        crate::region::CLIENT_CAPABILITIES,
    )
}

pub fn model_headers(region: Region, token: &str, device: &str) -> Value {
    base_headers(
        region,
        Some(token),
        device,
        false,
        crate::region::MODEL_SERVICES_CAPABILITIES,
    )
}

fn base_headers(
    region: Region,
    token: Option<&str>,
    device: &str,
    json_body: bool,
    capabilities: &str,
) -> Value {
    let mut headers = json!({
        "accept": "application/json",
        "accept-language": region.accept_language(),
        "origin": region.web_base(),
        "referer": format!("{}/", region.web_base()),
        "x-app-version": crate::region::APP_VERSION,
        "x-client-capabilities": capabilities,
        "x-client-platform": crate::region::CLIENT_PLATFORM,
        "x-device-id": device,
        "x-timezone": region.timezone(),
        "user-agent": crate::region::USER_AGENT
    });
    if let Some(token) = token.filter(|token| !token.is_empty()) {
        headers["authorization"] = json!(format!("Bearer {token}"));
    }
    if json_body {
        headers["content-type"] = json!("application/json");
    }
    headers
}

/// 国内站参考 CN 协议的请求头（Android 客户端形状）。纯函数，不含 `x-device-id`。
pub fn android_headers(token: &str, user_id: &str, json_body: bool) -> Value {
    let mut headers = json!({
        "Accept": "application/json",
        "Authorization": format!("Bearer {token}"),
        "X-User-Id": user_id,
        "X-Client-Platform": "android",
        "X-Client-Capabilities": CN_CLIENT_CAPS,
        "User-Agent": CN_UA
    });
    if json_body {
        headers["Content-Type"] = json!("application/json");
    }
    headers
}

fn read(region: Region, response: http::Response, secrets: &[&str]) -> Result<Reply> {
    let status = response.status;
    let bytes = response
        .bytes(MAX_RESPONSE)
        .map_err(|error| errors::transport_error(error, region))?;
    let body = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => {
            let mut text = String::from_utf8_lossy(&bytes).to_string();
            for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
                text = text.replace(secret, "[凭据已隐藏]");
            }
            json!({ "message": text.chars().take(4096).collect::<String>() })
        }
    };
    Ok(Reply { status, body })
}

/// 发送请求并读取 JSON；不判断业务成功，由 `ok` 统一判定。
pub fn request_raw(
    region: Region,
    method: &str,
    url: &str,
    headers: Value,
    body: Option<&Value>,
    secrets: &[&str],
) -> Result<Reply> {
    if let Some(body) = body {
        if http::json_exceeds(body, BODY_LIMIT)? {
            return Err(Error::http(
                413,
                format!("{} 请求正文超过 Today 单条消息 1 MiB 上限", region.label()),
            )
            .with_code("plugin_request_too_large"));
        }
    }
    let response = http::open_timeout(method, url, headers, body, REQUEST_TIMEOUT_MS)
        .map_err(|error| errors::transport_error(error, region))?;
    read(region, response, secrets)
}

pub fn ok(region: Region, reply: Reply, secrets: &[&str]) -> Result<Value> {
    if !(200..300).contains(&reply.status) || errors::business_error(&reply.body) {
        let status = if (400..600).contains(&reply.status) {
            reply.status
        } else {
            502
        };
        let mut error = errors::http_error(region, status, &reply.body);
        errors::redact(&mut error, secrets);
        return Err(error);
    }
    Ok(reply.body)
}

/// 面向 API 的 JSON 请求：自动附带客户端头、判定业务错误。
pub fn request_json(
    region: Region,
    method: &str,
    path: &str,
    token: &str,
    device: &str,
    body: Option<&Value>,
    model_services: bool,
) -> Result<Value> {
    let mut headers = if model_services {
        model_headers(region, token, device)
    } else {
        headers(region, Some(token), device, body.is_some())
    };
    if body.is_some() {
        headers["content-type"] = json!("application/json");
    }
    let reply = request_raw(region, method, &region.api(path), headers, body, &[token])?;
    ok(region, reply, &[token])
}

pub fn get(region: Region, path: &str, token: &str, device: &str) -> Result<Value> {
    request_json(region, "GET", path, token, device, None, false)
}

// ── 鉴权 ──────────────────────────────────────────────────────────────

/// Cookie → Bearer。国内站先 web 再 auth，国际站先 auth 再 web；
/// 401/403 继续尝试下一个地址，全部失败才判定 cookie 失效。
pub fn exchange_token(region: Region, cookie: &str) -> Result<(String, i64)> {
    let jar = cookie.trim();
    if jar.is_empty() || !jar.contains('=') {
        return Err(Error::http(400, "没有可用的会话 cookie").with_code(errors::CREDENTIAL_EXPIRED));
    }
    let body = json!({ "audience": region.audience(), "expiresIn": 3600 });
    let mut last: Option<Error> = None;
    for url in region.token_urls() {
        let headers = json!({
            "accept": "application/json",
            "content-type": "application/json",
            "accept-language": region.accept_language(),
            "origin": region.web_base(),
            "referer": format!("{}/", region.web_base()),
            "x-app-version": crate::region::APP_VERSION,
            "x-client-platform": crate::region::CLIENT_PLATFORM,
            "cookie": jar
        });
        let reply = match request_raw(region, "POST", &url, headers, Some(&body), &[jar]) {
            Ok(reply) => reply,
            Err(error) => {
                last = Some(error);
                continue;
            }
        };
        if matches!(reply.status, 401 | 403) {
            last = Some(
                Error::http(401, "会话 cookie 已失效，请重新登录")
                    .with_code(errors::CREDENTIAL_EXPIRED),
            );
            continue;
        }
        if !(200..300).contains(&reply.status) || errors::business_error(&reply.body) {
            let mut error = errors::http_error(
                region,
                if (400..600).contains(&reply.status) {
                    reply.status
                } else {
                    502
                },
                &reply.body,
            );
            errors::redact(&mut error, &[jar]);
            last = Some(error);
            continue;
        }
        let token = reply.body["token"]
            .as_str()
            .or_else(|| reply.body.pointer("/data/token").and_then(Value::as_str))
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(str::to_string);
        let Some(token) = token else {
            last =
                Some(Error::http(502, "Today AI 换票响应里没有 token").with_code("protocol_error"));
            continue;
        };
        let expires = reply.body["expiresAt"]
            .as_str()
            .or_else(|| {
                reply
                    .body
                    .pointer("/data/expiresAt")
                    .and_then(Value::as_str)
            })
            .and_then(util::rfc3339_ms)
            .or_else(|| util::jwt_expiry_ms(&token))
            .unwrap_or_else(|| sdk::now() + 3_600_000);
        return Ok((token, expires));
    }
    let mut error = last.unwrap_or_else(|| {
        Error::http(401, "Today AI 换取 token 失败").with_code(errors::CREDENTIAL_EXPIRED)
    });
    errors::redact(&mut error, &[jar]);
    if !errors::is_auth_failure(&error) && error.status == Some(502) {
        return Err(error);
    }
    Err(Error::http(401, "Today AI 会话 cookie 已失效，请重新登录")
        .with_code(errors::CREDENTIAL_EXPIRED))
}

fn auth_headers(region: Region) -> Value {
    json!({
        "accept": "application/json",
        "content-type": "application/json",
        "origin": region.web_base(),
        "referer": format!("{}/login", region.web_base()),
        "user-agent": crate::region::USER_AGENT
    })
}

fn otp_cookie(
    region: Region,
    reply: &Reply,
    response_headers: &[(String, String)],
) -> Result<String> {
    let mut cookie = util::cookie_from_headers(response_headers);
    if cookie.is_empty() {
        if let Some(token) = reply.body["token"]
            .as_str()
            .or_else(|| reply.body.pointer("/data/token").and_then(Value::as_str))
            .filter(|token| !token.is_empty())
        {
            cookie = format!("better-auth.session_token={token}");
        }
    }
    if cookie.is_empty() {
        return Err(Error::http(
            502,
            format!("{} 验证码已通过，但响应里没有会话 cookie", region.label()),
        )
        .with_code("protocol_error"));
    }
    Ok(cookie)
}

/// 面向 auth 域的登录请求；返回原始 Reply 与多值响应头。
fn auth_request(
    region: Region,
    path: &str,
    body: &Value,
    secret: &str,
) -> Result<(Reply, Vec<(String, String)>)> {
    let url = region.auth(path);
    if http::json_exceeds(body, 64 * 1024)? {
        return Err(Error::http(400, "登录请求格式无效"));
    }
    let response = http::open_timeout(
        "POST",
        &url,
        auth_headers(region),
        Some(body),
        REQUEST_TIMEOUT_MS,
    )
    .map_err(|error| errors::transport_error(error, region))?;
    let headers = response.headers_raw.clone();
    let reply = read(region, response, &[secret])?;
    Ok((reply, headers))
}

pub fn send_phone_otp(region: Region, phone: &str) -> Result<()> {
    let (reply, _) = auth_request(
        region,
        "/api/auth/phone-number/send-otp",
        &json!({ "phoneNumber": phone }),
        phone,
    )?;
    if reply.status == 429 {
        let mut error =
            Error::http(429, "验证码发送过于频繁，请稍后再试").with_code("sms_resend_wait");
        error.reset_at = Some(sdk::now() + 60_000);
        return Err(error);
    }
    ok(region, reply, &[phone]).map(|_| ())
}

pub fn verify_phone_otp(region: Region, phone: &str, code: &str) -> Result<String> {
    let (reply, headers) = auth_request(
        region,
        "/api/auth/phone-number/verify",
        &json!({ "phoneNumber": phone, "code": code }),
        code,
    )?;
    if reply.status >= 400 {
        let mut error = errors::http_error(region, reply.status, &reply.body);
        errors::redact(&mut error, &[phone, code]);
        if matches!(reply.status, 400 | 401 | 403 | 422) {
            error.code = Some("today_otp_rejected".into());
        }
        return Err(error);
    }
    otp_cookie(region, &reply, &headers)
}

pub fn send_email_otp(region: Region, email: &str) -> Result<()> {
    let (reply, _) = auth_request(
        region,
        "/api/auth/email-otp/send-verification-otp",
        &json!({ "email": email, "type": "sign-in" }),
        email,
    )?;
    if reply.status == 429 {
        let mut error =
            Error::http(429, "验证码发送过于频繁，请稍后再试").with_code("sms_resend_wait");
        error.reset_at = Some(sdk::now() + 60_000);
        return Err(error);
    }
    ok(region, reply, &[email]).map(|_| ())
}

pub fn verify_email_otp(region: Region, email: &str, otp: &str) -> Result<String> {
    let (reply, headers) = auth_request(
        region,
        "/api/auth/sign-in/email-otp",
        &json!({ "email": email, "otp": otp }),
        otp,
    )?;
    if reply.status >= 400 {
        let mut error = errors::http_error(region, reply.status, &reply.body);
        errors::redact(&mut error, &[email, otp]);
        if matches!(reply.status, 400 | 401 | 403 | 422) {
            error.code = Some("today_otp_rejected".into());
        }
        return Err(error);
    }
    otp_cookie(region, &reply, &headers)
}

// ── 账号 ──────────────────────────────────────────────────────────────

pub fn me(region: Region, token: &str, device: &str) -> Result<Value> {
    let payload = get(region, "/v1/users/me", token, device)?;
    Ok(if payload["data"].is_object() {
        payload["data"].clone()
    } else {
        payload
    })
}

pub fn register_device(region: Region, token: &str, device: &str) -> Result<String> {
    let body = json!({
        "name": "Today Web",
        "clientPlatform": crate::region::CLIENT_PLATFORM,
        "clientType": "web-dashboard",
        "platform": "web",
        "version": crate::region::APP_VERSION,
        "notificationEnabled": false,
        "clientMachineId": device
    });
    let payload = request_json(
        region,
        "POST",
        "/registry/devices",
        token,
        device,
        Some(&body),
        false,
    )?;
    payload["device"]["id"]
        .as_str()
        .or_else(|| payload.pointer("/data/device/id").and_then(Value::as_str))
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            Error::http(502, "Today AI 设备注册响应里没有 device.id").with_code("protocol_error")
        })
}

// ── 套餐 / 额度 / 模型档位 ────────────────────────────────────────────

pub fn pricing_status(region: Region, token: &str, device: &str) -> Result<Value> {
    let payload = get(region, "/v1/pricing/status", token, device)?;
    let data = &payload["data"];
    Ok(if data["status"].is_object() {
        data["status"].clone()
    } else {
        data.clone()
    })
}

/// `/v1/pricing/status` 里的模型档位（`modelOptions`）。
///
/// 常见位置是 `data.status.modelOptions`；兼容 `data.modelOptions`
/// （`/v1/pricing/model-option` 的返回形状）与裸 `modelOptions`。
pub fn pricing_model_options(region: Region, token: &str, device: &str) -> Result<Value> {
    let payload = get(region, "/v1/pricing/status", token, device)?;
    Ok(model_options_from_payload(&payload))
}

/// 纯解析：从 `/v1/pricing/status` 响应里挑出 `modelOptions`。
pub fn model_options_from_payload(payload: &Value) -> Value {
    let data = &payload["data"];
    for candidate in [
        &data["status"]["modelOptions"],
        &data["modelOptions"],
        &payload["modelOptions"],
    ] {
        if candidate.is_object() {
            return candidate.clone();
        }
    }
    Value::Null
}

pub fn pricing_resets(region: Region, token: &str, device: &str) -> Result<Value> {
    let payload = get(region, "/v1/pricing/resets", token, device)?;
    Ok(payload["data"].clone())
}

pub fn model_services_catalog(region: Region, token: &str, device: &str) -> Result<Value> {
    if !region.model_services_supported() {
        return Err(model_services_unsupported(region));
    }
    // 国内站参考 CN 协议：Android 头 + X-User-Id 才返回与 App 一致的官方目录。
    if region == Region::Cn {
        let user_id = current_user_id(region)?;
        return cn_request("GET", "/v1/model-services/catalog", token, &user_id, None);
    }
    request_json(
        region,
        "GET",
        "/v1/model-services/catalog",
        token,
        device,
        None,
        true,
    )
}

pub fn model_services_selection(region: Region, token: &str, device: &str) -> Result<Value> {
    if !region.model_services_supported() {
        return Err(model_services_unsupported(region));
    }
    request_json(
        region,
        "GET",
        "/v1/model-services/selection",
        token,
        device,
        None,
        true,
    )
}

fn model_services_unsupported(region: Region) -> Error {
    Error::http(
        501,
        format!("{} 不提供 model-services 接口", region.label()),
    )
    .with_code("unsupported")
}

/// 自定义模型配置列表，最多拉 5 页。国际站目录只取官方档位，不请求自定义配置。
pub fn custom_model_configs(region: Region, token: &str, device: &str) -> Result<Vec<Value>> {
    if region != Region::Cn {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..5 {
        let path = match &cursor {
            Some(cursor) => format!(
                "/v1/model-services/custom-models/configs?limit=20&cursor={}",
                util::encode_uri_component(cursor)
            ),
            None => "/v1/model-services/custom-models/configs?limit=20".to_string(),
        };
        let payload = request_json(region, "GET", &path, token, device, None, true)?;
        let data = payload["data"].clone();
        if let Some(rows) = data["items"].as_array() {
            items.extend(rows.iter().cloned());
        }
        let next = data["paging"]["nextCursor"].as_str().map(str::to_string);
        if data["paging"]["hasMore"] != true {
            break;
        }
        match next {
            Some(next) if !next.is_empty() && cursor.as_deref() != Some(next.as_str()) => {
                cursor = Some(next)
            }
            _ => break,
        }
    }
    Ok(items)
}

/// 官方档位切换请求体。国内站官方模型（`providerId` 为空）必须声明 `type: "official"`；
/// 其它站点与自定义 provider 维持旧形状，不猜测 custom type。
fn selection_body(region: Region, option_id: &str, provider_id: &str) -> Value {
    if region == Region::Cn && provider_id.is_empty() {
        return json!({ "type": "official", "optionId": option_id });
    }
    let mut body = json!({ "optionId": option_id });
    if !provider_id.is_empty() {
        body["providerId"] = json!(provider_id);
    }
    body
}

/// 国内站官方档位切换：Android 头 + `{type:"official",optionId}`，`user_id` 取自账号 secret。
fn put_selection_cn(token: &str, user_id: &str, option_id: &str) -> Result<()> {
    let body = selection_body(Region::Cn, option_id, "");
    cn_request(
        "PUT",
        "/v1/model-services/selection",
        token,
        user_id,
        Some(&body),
    )
    .map(|_| ())
}

/// 账号 secret 里的稳定用户 id（`user_id` / `userId` / `uid`）。
pub fn current_user_id(region: Region) -> Result<String> {
    let record = account::current(region)?;
    let user_id = util::text(&record["secret"], &["user_id", "userId", "uid"]);
    if user_id.is_empty() {
        return Err(
            Error::http(409, "Today AI 账号缺少用户 id，无法按官方协议切换模型")
                .with_code("identity_missing"),
        );
    }
    Ok(user_id)
}

pub fn put_model_services_selection(
    region: Region,
    token: &str,
    device: &str,
    option_id: &str,
    provider_id: &str,
) -> Result<()> {
    if !region.model_services_supported() {
        return Err(model_services_unsupported(region));
    }
    if region == Region::Cn && provider_id.is_empty() {
        let user_id = current_user_id(region)?;
        return put_selection_cn(token, &user_id, option_id);
    }
    let reply = request_json(
        region,
        "PUT",
        "/v1/model-services/selection",
        token,
        device,
        Some(&selection_body(region, option_id, provider_id)),
        true,
    )?;
    // 国际站 200 响应会回显 data.selection.optionId；若回显与目标不一致，视为未切换。
    if let Some(returned) = reply
        .pointer("/data/selection/optionId")
        .and_then(Value::as_str)
        .or_else(|| reply.pointer("/selection/optionId").and_then(Value::as_str))
    {
        if !returned.trim().is_empty() && returned.trim() != option_id {
            return Err(Error::http(
                502,
                format!("上游模型切档未生效：期望 {option_id}，实际仍为 {returned}"),
            )
            .with_code("option_mismatch"));
        }
    }
    Ok(())
}

/// 读取上游当前真实选中的官方档位 `optionId`（避免本地缓存与上游不一致导致跳过切档）。
pub fn current_model_services_option(
    region: Region,
    token: &str,
    device: &str,
) -> Result<Option<String>> {
    let payload = model_services_selection(region, token, device)?;
    Ok(payload
        .pointer("/data/selection/optionId")
        .and_then(Value::as_str)
        .or_else(|| payload.pointer("/selection/optionId").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string))
}

pub fn put_model_option(region: Region, token: &str, device: &str, option_id: &str) -> Result<()> {
    request_json(
        region,
        "PUT",
        "/v1/pricing/model-option",
        token,
        device,
        Some(&json!({ "optionId": option_id })),
        false,
    )
    .map(|_| ())
}

// ── 会话 ──────────────────────────────────────────────────────────────

#[derive(Debug)]
pub struct Accepted {
    /// 真实会话 ID（响应未返回时为空字符串，绝不拿 threadId 冒充）。
    pub conversation_id: String,
    pub thread_id: String,
    pub task_id: String,
}

/// 发送一条 canonical 消息。
/// `conversation_id` 非空时追加到既有独立会话，否则新建独立任务会话
/// （`target: { type: "new_task", surface: "task_panel" }`）。
/// 注意：不能用主会话 `isMainChat: true` 跑并发请求——上游会把同一主会话里的多条
/// 并发消息合并进同一上下文，导致多个请求返回同一份回复、且模型路由串台。
#[allow(clippy::too_many_arguments)]
pub fn append_message(
    region: Region,
    token: &str,
    device: &str,
    client_message_id: &str,
    body: &Value,
    conversation_id: &str,
    task_id: &str,
) -> Result<Accepted> {
    let mut request = json!({ "clientMessageId": client_message_id, "body": body });
    if conversation_id.is_empty() {
        request["target"] = json!({ "type": "new_task", "surface": "task_panel" });
    } else {
        request["isMainChat"] = json!(false);
        request["conversationId"] = json!(conversation_id);
        if !task_id.is_empty() {
            request["taskId"] = json!(task_id);
        }
    }
    let payload = request_json(
        region,
        "POST",
        "/v1/messages",
        token,
        device,
        Some(&request),
        false,
    )?;
    accepted(&payload, conversation_id, task_id)
}

/// 从 `/v1/messages` 响应取真实会话、线程与任务标识。
///
/// 新版上游常在 `data` 顶层返回 `{threadId, messageId}`（无 `conversationId` 或
/// `canonicalMessage`）。`threadId` 是线程标识而非 `conversationId`：只有响应明确给出
/// `conversationId` 时才作为会话查询参数使用；只有 `threadId` 时应拉主会话历史后按
/// `threadId` / `originClientMessageId` 匹配，避免拿错参数触发上游 403 权限拒绝。
pub fn accepted(payload: &Value, known_conversation: &str, known_task: &str) -> Result<Accepted> {
    // 202 响应直接平铺在顶层（{threadId, canonicalMessage, taskId, ...}），
    // 部分接口则用 `{data: {...}}` 包裹；两种形状都要正确解出 canonicalMessage。
    let data = if payload["data"].is_object() {
        &payload["data"]
    } else {
        payload
    };
    let canonical = &data["canonicalMessage"];
    let conversation_id = pick_text(&[
        data["conversationId"].as_str(),
        canonical["conversationId"].as_str(),
        data["message"]["conversationId"].as_str(),
        payload["conversationId"].as_str(),
        Some(known_conversation),
    ])
    .unwrap_or_default();
    let thread_id = pick_text(&[
        data["threadId"].as_str(),
        canonical["threadId"].as_str(),
        data["message"]["threadId"].as_str(),
        payload["threadId"].as_str(),
    ])
    .unwrap_or_default();
    if conversation_id.is_empty() && thread_id.is_empty() {
        return Err(Error::http(
            502,
            "Today AI 未返回会话标识（conversationId/threadId），无法继续轮询",
        )
        .with_code("protocol_error"));
    }
    let task_id = pick_text(&[
        canonical["taskId"].as_str(),
        data["taskId"].as_str(),
        data["message"]["taskId"].as_str(),
        payload["taskId"].as_str(),
        Some(known_task),
    ])
    .unwrap_or_default();
    Ok(Accepted {
        conversation_id,
        thread_id,
        task_id,
    })
}

fn pick_text(values: &[Option<&str>]) -> Option<String> {
    values
        .iter()
        .copied()
        .flatten()
        .map(str::trim)
        .find(|value| !value.is_empty())
        .map(str::to_string)
}

pub struct Page {
    pub items: Vec<Value>,
}

/// 历史读取；`after` 游标可能含 `+`/`=`，必须 URL 转义。
/// 有真实 `conversation_id` 时按会话查，否则拉主会话（`isMainChat=true`）。
pub fn history(
    region: Region,
    token: &str,
    device: &str,
    conversation_id: &str,
    after: Option<&str>,
    limit: usize,
) -> Result<Page> {
    let mut path = if conversation_id.is_empty() {
        format!("/v1/conversations/messages?isMainChat=true&limit={limit}")
    } else {
        format!(
            "/v1/conversations/messages?conversationId={}&limit={limit}",
            util::encode_uri_component(conversation_id)
        )
    };
    if let Some(after) = after.filter(|after| !after.is_empty()) {
        path.push_str("&after=");
        path.push_str(&util::encode_uri_component(after));
    }
    let payload = request_json(region, "GET", &path, token, device, None, false)?;
    let data = payload["data"].clone();
    let items = data["items"]
        .as_array()
        .or_else(|| data["messages"].as_array())
        .cloned()
        .unwrap_or_default();
    Ok(Page { items })
}

// ── 国内站参考 CN 协议（Android 客户端） ────────────────────────────────
//
// 国内站 App 走的是另一套简化协议：`POST /v1/messages` 主会话发送后，
// 轮询 `GET /v2/messages?limit=16` 取最新 assistant 文本（上游无 SSE）。
// 该协议只在 `Region::Cn` 生效，其它站点仍走 canonical 会话流程。

/// 内部：国内站 CN 协议请求。域名只经 `Region::Cn.api`，token 只作为脱敏密钥，
/// 响应统一交给 `ok` 判定 2xx + 业务成功。
fn cn_request(
    method: &str,
    path: &str,
    token: &str,
    user_id: &str,
    body: Option<&Value>,
) -> Result<Value> {
    let reply = request_raw(
        Region::Cn,
        method,
        &Region::Cn.api(path),
        android_headers(token, user_id, body.is_some()),
        body,
        &[token],
    )?;
    ok(Region::Cn, reply, &[token])
}

/// 主会话发送请求体：`{isMainChat:true, clientMessageId, body}`。
fn main_request_body(client_message_id: &str, body: &Value) -> Value {
    json!({
        "isMainChat": true,
        "clientMessageId": client_message_id,
        "body": body
    })
}

/// 国内站主会话发送；上游只回 202，不解析 conversationId。
pub fn send_main_cn(
    token: &str,
    user_id: &str,
    client_message_id: &str,
    body: &Value,
) -> Result<()> {
    let request = main_request_body(client_message_id, body);
    cn_request("POST", "/v1/messages", token, user_id, Some(&request)).map(|_| ())
}

/// 国内站历史轮询结果：`latest_created` 为观察到的最大 `createdAt`（无则沿用基线），
/// `reply` 为基线之后最新的一条非空 assistant 文本。
pub struct LegacyHistory {
    pub latest_created: String,
    pub reply: String,
}

/// 单条 history entry 的文本：`messages[].content.text` 优先，回落 `content.markdown`，多段换行连接。
fn entry_text(entry: &Value) -> String {
    let mut out = String::new();
    if let Some(messages) = entry["messages"].as_array() {
        for part in messages {
            let content = &part["content"];
            let text = content["text"]
                .as_str()
                .or_else(|| content["markdown"].as_str())
                .unwrap_or("");
            if !text.is_empty() {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
        }
    }
    out.trim().to_string()
}

/// 纯解析：`data[]` 里更新 `latest_created`，并挑基线之后最新的非空 assistant 文本。
fn parse_history(payload: &Value, baseline: &str) -> LegacyHistory {
    let rows = payload["data"].as_array().cloned().unwrap_or_default();
    let mut latest_created = baseline.to_string();
    let mut reply = String::new();
    let mut best_created = String::new();
    for entry in &rows {
        let created = entry["createdAt"].as_str().unwrap_or("");
        if created > latest_created.as_str() {
            latest_created = created.to_string();
        }
        if entry["role"].as_str() != Some("assistant") {
            continue;
        }
        if !baseline.is_empty() && created <= baseline {
            continue;
        }
        let text = entry_text(entry);
        if !text.is_empty() && created >= best_created.as_str() {
            best_created = created.to_string();
            reply = text;
        }
    }
    LegacyHistory {
        latest_created,
        reply,
    }
}

/// 国内站拉历史：`GET /v2/messages?limit=16`。
pub fn history_cn(token: &str, user_id: &str, baseline: &str) -> Result<LegacyHistory> {
    let payload = cn_request("GET", CN_HISTORY_LIMIT_PATH, token, user_id, None)?;
    Ok(parse_history(&payload, baseline))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exchange_failures_only_end_in_credential_expired() {
        let error = exchange_token(Region::Cn, "").unwrap_err();
        assert_eq!(error.status, Some(400));
        let error = exchange_token(Region::Cn, "not-a-cookie").unwrap_err();
        assert_eq!(error.code.as_deref(), Some(errors::CREDENTIAL_EXPIRED));
    }

    #[test]
    fn history_path_escapes_cursor_and_conversation() {
        let region = Region::Cn;
        let cursor = "a+b=c/ d";
        let path = format!(
            "/v1/conversations/messages?conversationId={}&limit=50&after={}",
            util::encode_uri_component("conv/1"),
            util::encode_uri_component(cursor)
        );
        assert_eq!(
            region.api(&path),
            "https://api.todayai.cn/v1/conversations/messages?conversationId=conv%2F1&limit=50&after=a%2Bb%3Dc%2F%20d"
        );
    }

    #[test]
    fn history_uses_is_main_chat_when_conversation_missing() {
        // 纯构造校验：无 conversationId 时查询主会话，不拼 threadId 到 conversationId。
        let conv = "";
        let path = if conv.is_empty() {
            format!("/v1/conversations/messages?isMainChat=true&limit={}", 50)
        } else {
            format!(
                "/v1/conversations/messages?conversationId={}&limit={}",
                util::encode_uri_component(conv),
                50
            )
        };
        assert_eq!(
            Region::Global.api(&path),
            "https://api.today.ai/v1/conversations/messages?isMainChat=true&limit=50"
        );
    }

    #[test]
    fn android_headers_match_the_cn_android_client_and_carry_no_device_id() {
        let headers = android_headers("tok", "user-1", true);
        assert_eq!(headers["Accept"], "application/json");
        assert_eq!(headers["Authorization"], "Bearer tok");
        assert_eq!(headers["X-User-Id"], "user-1");
        assert_eq!(headers["X-Client-Platform"], "android");
        assert_eq!(headers["X-Client-Capabilities"], CN_CLIENT_CAPS);
        assert_eq!(headers["User-Agent"], CN_UA);
        assert_eq!(headers["Content-Type"], "application/json");
        assert!(headers.get("x-device-id").is_none());
        assert!(headers.get("X-Device-Id").is_none());
        let keys = headers.as_object().unwrap();
        assert_eq!(keys.len(), 7);

        let get_headers = android_headers("tok", "user-1", false);
        assert!(get_headers.get("Content-Type").is_none());
        assert_eq!(get_headers.as_object().unwrap().len(), 6);
    }

    #[test]
    fn main_request_body_has_the_exact_cn_shape() {
        let body = json!({ "parts": [{ "id": "part_text", "type": "text", "text": "hi" }] });
        let request = main_request_body("cm-1", &body);
        assert_eq!(request["isMainChat"], true);
        assert_eq!(request["clientMessageId"], "cm-1");
        assert_eq!(request["body"], body);
        assert_eq!(request.as_object().unwrap().len(), 3);
        assert!(request.get("conversationId").is_none());
        assert!(request.get("taskId").is_none());
    }

    #[test]
    fn history_parsing_respects_baseline_role_text_and_latest() {
        let payload = json!({ "data": [
            {
                "role": "assistant", "createdAt": "2026-01-01T00:00:00Z",
                "messages": [{ "content": { "text": "too old" } }]
            },
            {
                "role": "user", "createdAt": "2026-01-02T00:00:00Z",
                "messages": [{ "content": { "text": "user text" } }]
            },
            {
                "role": "assistant", "createdAt": "2026-01-03T00:00:00Z",
                "messages": [
                    { "content": { "text": "first" } },
                    { "content": { "markdown": "**second**" } },
                    { "content": {} }
                ]
            },
            {
                "role": "assistant", "createdAt": "2026-01-02T12:00:00Z",
                "messages": [{ "content": { "text": "older" } }]
            }
        ]});
        let parsed = parse_history(&payload, "2026-01-01T12:00:00Z");
        assert_eq!(parsed.latest_created, "2026-01-03T00:00:00Z");
        assert_eq!(parsed.reply, "first\n**second**");
    }

    #[test]
    fn history_parsing_falls_back_to_baseline_and_skips_empty_text() {
        let payload = json!({ "data": [
            { "role": "assistant", "createdAt": "2026-01-01T00:00:00Z", "messages": [] },
            { "role": "assistant", "createdAt": "2026-01-02T00:00:00Z",
              "messages": [{ "content": { "text": "   " } }] }
        ]});
        let parsed = parse_history(&payload, "2026-01-01T00:00:00Z");
        assert_eq!(parsed.reply, "");
        assert_eq!(parsed.latest_created, "2026-01-02T00:00:00Z");

        let empty = parse_history(&json!({}), "baseline");
        assert_eq!(empty.latest_created, "baseline");
        assert_eq!(empty.reply, "");
    }

    #[test]
    fn model_options_parser_accepts_all_wrapper_shapes() {
        let nested = json!({"data":{"status":{"plan":"pro","modelOptions":{
            "selectedOptionId":"model.glm-5.3","options":[
                {"id":"model.glm-5.3","display":{"title":"GLM 5.3"}}
            ]
        }}}});
        let options = model_options_from_payload(&nested);
        assert_eq!(options["selectedOptionId"], "model.glm-5.3");
        assert_eq!(options["options"].as_array().unwrap().len(), 1);

        let flat = json!({"data":{"modelOptions":{"selectedOptionId":"model.glm-5.3"}}});
        assert_eq!(
            model_options_from_payload(&flat)["selectedOptionId"],
            "model.glm-5.3"
        );

        let bare = json!({"modelOptions":{"schemaVersion":2}});
        assert_eq!(model_options_from_payload(&bare)["schemaVersion"], 2);

        assert!(model_options_from_payload(&json!({"data":{"status":{}}}))
            .is_null());
    }

    #[test]
    fn accepted_reads_flat_thread_and_legacy_canonical_shapes() {
        // 国际站新版：data 顶层只有 threadId/messageId 时，不拿 threadId 冒充 conversationId。
        let flat = accepted(
            &json!({"success":true,"code":"common.ok","data":{
                "threadId":"thread-1","messageId":"msg-1","isDuplicate":false
            }}),
            "",
            "",
        )
        .unwrap();
        assert_eq!(flat.conversation_id, "");
        assert_eq!(flat.thread_id, "thread-1");
        assert_eq!(flat.task_id, "");

        // conversationId 优先，taskId 可选。
        let flat = accepted(
            &json!({"data":{"threadId":"thread-1","conversationId":"conv-1","taskId":"task-1"}}),
            "",
            "",
        )
        .unwrap();
        assert_eq!(flat.conversation_id, "conv-1");
        assert_eq!(flat.thread_id, "thread-1");
        assert_eq!(flat.task_id, "task-1");

        // 旧版：只在 canonicalMessage 里返回。
        let legacy = accepted(
            &json!({"data":{"canonicalMessage":{
                "conversationId":"conv-2","taskId":"task-2","threadId":"th-2"
            }}}),
            "",
            "",
        )
        .unwrap();
        assert_eq!(legacy.conversation_id, "conv-2");
        assert_eq!(legacy.thread_id, "th-2");
        assert_eq!(legacy.task_id, "task-2");
    }

    #[test]
    fn accepted_keeps_the_known_conversation_before_a_new_thread() {
        // 追加消息时已知会话，响应只回 threadId：保留真实会话 ID，同时记录 threadId。
        let reuse = accepted(
            &json!({"data":{"threadId":"thread-9","taskId":"task-9"}}),
            "conv-known",
            "task-known",
        )
        .unwrap();
        assert_eq!(reuse.conversation_id, "conv-known");
        assert_eq!(reuse.thread_id, "thread-9");
        assert_eq!(reuse.task_id, "task-9");
    }

    #[test]
    fn accepted_reads_top_level_202_shape_with_canonical_conversation() {
        // 国际站实测 202 响应：字段直接在顶层（无 data 包裹），canonicalMessage 在顶层。
        let payload = json!({
            "threadId": "01a2-thread", "messageId": "01a2-msg", "isDuplicate": false,
            "canonicalMessage": {
                "id": "01a2-msg", "conversationId": "conv-task-1", "threadId": "01a2-thread",
                "taskId": "task-1", "role": "user", "state": "completed", "isFinal": true
            },
            "taskId": "task-1"
        });
        let got = accepted(&payload, "", "").unwrap();
        assert_eq!(got.conversation_id, "conv-task-1");
        assert_eq!(got.thread_id, "01a2-thread");
        assert_eq!(got.task_id, "task-1");
    }

    #[test]
    fn accepted_fails_without_any_identifier() {
        let error = accepted(&json!({"data":{"messageId":"msg-1"}}), "", "").unwrap_err();
        assert_eq!(error.status, Some(502));
        assert_eq!(error.code.as_deref(), Some("protocol_error"));
        assert!(error.message.contains("conversationId/threadId"));
        let error = accepted(&json!({"data":null}), "", "").unwrap_err();
        assert_eq!(error.status, Some(502));
    }

    #[test]
    fn model_services_support_and_global_custom_models() {
        assert!(Region::Global.model_services_supported());
        // 国际站只读官方档位目录，不拉自定义模型配置（纯本地短路，不发请求）。
        assert!(custom_model_configs(Region::Global, "tok", "dev")
            .unwrap()
            .is_empty());
        let headers = headers(Region::Global, Some("tok"), "web_dev", true);
        assert!(headers["x-client-capabilities"]
            .as_str()
            .unwrap()
            .contains("pricing.model_options.v2"));
        assert_eq!(headers["origin"], "https://today.ai");
        assert_eq!(headers["referer"], "https://today.ai/");
    }

    #[test]
    fn official_cn_selection_body_declares_type_but_others_do_not() {
        let official = selection_body(Region::Cn, "model.glm-5.4", "");
        assert_eq!(official["type"], "official");
        assert_eq!(official["optionId"], "model.glm-5.4");
        assert_eq!(official.as_object().unwrap().len(), 2);

        let custom = selection_body(Region::Cn, "custom.x", "provider-1");
        assert!(custom.get("type").is_none());
        assert_eq!(custom["providerId"], "provider-1");

        let global = selection_body(Region::Global, "model.glm-5.4", "");
        assert!(global.get("type").is_none());
        assert_eq!(global["optionId"], "model.glm-5.4");
    }
}
