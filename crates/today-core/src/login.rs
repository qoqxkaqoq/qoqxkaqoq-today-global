//! 登录方式列表、国内站短信两步表单、国际站邮箱验证码交互两步。
//! 所有状态都绑定 `flow`，旧窗口不得轮询、提交或取消新流程。

use agent2api_wasm_sdk::{
    self as sdk, json,
    login::{sms as contract, Field, Interaction},
    state::{self, Scope, Snapshot},
    Error, Result, Value,
};

use crate::{account, errors, http, util, Region};

const SMS_KEY: &str = "today-sms";
const EMAIL_KEY: &str = "today-email-login";
const LOGIN_TTL_MS: i64 = 5 * 60_000;
const RESEND_MS: i64 = 60_000;

fn english(locale: &str) -> bool {
    locale == "en"
}

fn text(locale: &str, zh: &str, en: &str) -> String {
    if english(locale) {
        en.into()
    } else {
        zh.into()
    }
}

pub fn methods(region: Region, locale: &str) -> Value {
    let english = english(locale);
    let api_label = if english {
        "Paste Cookie or Bearer token"
    } else {
        "粘贴 Cookie 或 Bearer token"
    };
    let api_hint = if english {
        "Paste the better-auth session cookie from todayai.cn / today.ai, or a Bearer JWT. The plugin exchanges cookies for a short-lived token and renews it automatically."
    } else {
        "粘贴官方网页登录后的会话 Cookie（better-auth.session_token）或 Bearer token；插件会用 Cookie 自动换取并续期访问令牌。"
    };
    let api = json!({
        "methodIndex": 1, "type": "api", "label": api_label, "instructions": api_hint,
        "prompts": [{ "key": "credential", "type": "text", "label": if english { "Cookie / Bearer" } else { "Cookie / Bearer token" }, "secret": true }]
    });
    let primary = match region.login_kind() {
        "sms" => contract::method(
            0,
            if english {
                "Sign in with SMS code"
            } else {
                "手机验证码登录"
            },
            contract::Config {
                phone_label: text(locale, "手机号", "Phone number"),
                phone_placeholder: text(
                    locale,
                    "11 位大陆手机号",
                    "11-digit mainland China number",
                ),
                country_codes: vec![contract::CountryCode {
                    value: "86".into(),
                    label: "+86".into(),
                }],
                phone_min_length: 11,
                phone_max_length: 11,
                code_min_length: 6,
                code_max_length: 6,
                resend_after_seconds: 60,
                expires_after_seconds: 300,
            },
        ),
        _ => json!({
            "methodIndex": 0, "type": "oauth",
            "label": if english { "Sign in with email code" } else { "邮箱验证码登录" },
            "instructions": if english {
                "Enter your email, then the verification code sent by Today AI."
            } else {
                "输入邮箱后，填写 Today AI 发送的验证码完成登录。"
            },
            "prompts": [], "browserMode": "none", "manualCallback": false
        }),
    };
    json!({ "methods": [primary, api] })
}

fn flow(params: &Value) -> Result<&str> {
    params["flow"]
        .as_str()
        .filter(|flow| !flow.is_empty() && flow.len() <= 256)
        .ok_or_else(|| Error::http(400, "主程序未分配 Today AI 登录流程"))
}

fn require_flow(state: &Value, flow: &str) -> Result<()> {
    if state["flow"].as_str() != Some(flow) {
        return Err(
            Error::http(409, "Today AI 登录流程已变化，请使用最新登录窗口")
                .with_code("login_flow_changed"),
        );
    }
    Ok(())
}

fn load(key: &str) -> Result<Snapshot> {
    let snapshot = state::get(Scope::Login, key, 1)?;
    if !snapshot.compatible {
        return Err(Error::http(409, "Today AI 登录状态格式不兼容，请重新发起"));
    }
    Ok(snapshot)
}

fn save(key: &str, snapshot: &Snapshot, value: Value) -> Result<bool> {
    state::compare_exchange(Scope::Login, key, 1, snapshot.revision, value, LOGIN_TTL_MS)
}

fn replace(key: &str, snapshot: &Snapshot, value: Value) -> Result<()> {
    if !save(key, snapshot, value)? {
        return Err(Error::http(409, "Today AI 登录步骤已变化，请勿重复提交"));
    }
    Ok(())
}

fn field(key: &str, label: &str, secret: bool) -> Field {
    Field {
        key: key.into(),
        label: label.into(),
        kind: "text".into(),
        secret,
        optional: false,
        options: Vec::new(),
    }
}

fn finish(region: Region, cookie: &str) -> Result<Value> {
    let secret = account::resolve(region, cookie)?;
    account::normalized(region, secret, "")
}

// ── 国内站：短信两步 ──────────────────────────────────────────────────

fn sms_request(params: &Value) -> Result<contract::Request> {
    let request: contract::Request = serde_json::from_value(params["payload"].clone())
        .map_err(|_| Error::http(400, "Today AI 短信输入格式无效"))?;
    if request.method_index != 0 || request.country_code != "86" || !request.captcha.is_null() {
        return Err(Error::http(
            400,
            "Today AI 国内站仅支持 +86 手机号验证码登录",
        ));
    }
    Ok(request)
}

fn sms_phone(raw: &str) -> Result<String> {
    let phone = util::normalize_phone(raw);
    if phone.len() == 14 && phone.starts_with("+86") {
        return Ok(phone);
    }
    Err(Error::http(400, "请填写 11 位中国大陆手机号"))
}

fn sms_code(raw: &str) -> Result<String> {
    let code = raw.trim();
    if code.len() == 6 && code.bytes().all(|byte| byte.is_ascii_digit()) {
        return Ok(code.to_string());
    }
    Err(Error::http(400, "请填写 6 位数字验证码"))
}

pub fn sms_send(params: &Value) -> Result<Value> {
    let flow = flow(params)?;
    let request = sms_request(params)?;
    let phone = sms_phone(&request.phone)?;
    let before = load(SMS_KEY)?;
    let now = sdk::now();
    let retry_at = before.value["retryAt"].as_i64().unwrap_or(0);
    let saved_phone = before.value["phone"].as_str().unwrap_or("");
    if !saved_phone.is_empty()
        && saved_phone != phone
        && before.value["expiresAt"].as_i64().unwrap_or(0) > now
    {
        return Err(Error::http(
            400,
            "当前流程绑定了另一个手机号，请先取消后再切换",
        ));
    }
    if retry_at > now {
        let mut error =
            Error::http(429, "验证码发送过于频繁，请等待倒计时结束").with_code("sms_resend_wait");
        error.reset_at = Some(retry_at);
        return Err(error);
    }
    let working = json!({
        "flow": flow, "phase": "sending", "phone": phone,
        "retryAt": now + RESEND_MS, "expiresAt": now + LOGIN_TTL_MS
    });
    replace(SMS_KEY, &before, working)?;
    let reserved = load(SMS_KEY)?;
    require_flow(&reserved.value, flow)?;
    if reserved.value["phase"] != "sending" || reserved.value["phone"] != phone {
        return Err(Error::http(409, "Today AI 短信流程已变化，请重新发起"));
    }
    if let Err(mut error) = http::send_phone_otp(Region::Cn, &phone) {
        errors::redact(&mut error, &[&phone]);
        let retry_at = if error.status == Some(429) {
            now + RESEND_MS
        } else {
            0
        };
        let _ = save(
            SMS_KEY,
            &reserved,
            json!({ "flow": flow, "phase": "send_failed", "phone": phone, "retryAt": retry_at }),
        );
        return Err(error);
    }
    let ticket = util::random_hex(16)?;
    let sent = json!({
        "flow": flow, "phase": "sent", "phone": phone, "ticket": ticket,
        "retryAt": now + RESEND_MS, "expiresAt": sdk::now() + LOGIN_TTL_MS, "attempts": 0
    });
    replace(SMS_KEY, &reserved, sent)?;
    // ticket 不含手机号，只用于关联宿主与插件的同一条短信流程。
    Ok(contract::sent(json!({ "id": ticket }), 60, 300))
}

pub fn sms_verify(params: &Value) -> Result<Value> {
    let flow = flow(params)?;
    let request = sms_request(params)?;
    let phone = sms_phone(&request.phone)?;
    let code = sms_code(&request.code)?;
    let before = load(SMS_KEY)?;
    require_flow(&before.value, flow)?;
    if before.value["phase"] != "sent"
        || before.value["expiresAt"].as_i64().unwrap_or(0) <= sdk::now()
    {
        return Err(Error::http(400, "验证码未发送、已使用或已过期，请重新获取"));
    }
    if before.value["phone"] != phone
        || request.ticket["id"] != before.value["ticket"]
        || request.ticket["id"].as_str().is_none_or(str::is_empty)
    {
        return Err(Error::http(400, "手机号或验证码票据不属于当前登录流程"));
    }
    let attempts = before.value["attempts"].as_u64().unwrap_or(0);
    if attempts >= 5 {
        return Err(Error::http(429, "验证码尝试次数过多，请重新获取"));
    }
    let mut working = before.value.clone();
    working["phase"] = json!("verifying");
    working["attempts"] = json!(attempts + 1);
    replace(SMS_KEY, &before, working)?;
    let reserved = load(SMS_KEY)?;
    if reserved.value["phase"] != "verifying" || reserved.value["ticket"] != before.value["ticket"]
    {
        return Err(Error::http(409, "Today AI 短信登录已取消，未保存凭据"));
    }
    let result = http::verify_phone_otp(Region::Cn, &phone, &code)
        .and_then(|cookie| finish(Region::Cn, &cookie));
    match result {
        Ok(account) => {
            replace(SMS_KEY, &reserved, json!({ "flow": flow, "phase": "done" }))?;
            Ok(account)
        }
        Err(mut error) => {
            errors::redact(&mut error, &[&phone, &code]);
            let value = if error.code.as_deref() == Some("today_otp_rejected") {
                let mut retry = before.value.clone();
                retry["attempts"] = json!(attempts + 1);
                retry
            } else {
                json!({ "flow": flow, "phase": "verify_failed", "retryAt": before.value["retryAt"] })
            };
            let _ = save(SMS_KEY, &reserved, value);
            Err(error)
        }
    }
}

pub fn sms_cancel(params: &Value) -> Result<Value> {
    let flow = flow(params)?;
    for _ in 0..3 {
        let snapshot = load(SMS_KEY)?;
        if snapshot.value.is_null() || snapshot.value["phase"].as_str().is_none() {
            return Ok(Value::Null);
        }
        require_flow(&snapshot.value, flow)?;
        if save(SMS_KEY, &snapshot, Value::Null)? {
            return Ok(Value::Null);
        }
    }
    Err(Error::http(409, "Today AI 短信状态仍在变化，请重试取消"))
}

// ── 国际站：邮箱验证码交互两步 ────────────────────────────────────────

fn interaction(locale: &str, step: &str, message: &str, fields: Vec<Field>) -> Interaction {
    Interaction {
        id: step.into(),
        title: text(locale, "Today AI 邮箱验证码登录", "Today AI email sign-in"),
        message: message.into(),
        fields,
        captcha: None,
    }
}

fn login_ui() -> Value {
    json!({
        "browserMode": "none", "manualCallback": false,
        "callbackInput": "url", "cookieCapture": null, "captureCallback": false
    })
}

pub fn start(region: Region, params: &Value) -> Result<Value> {
    if region.login_kind() != "email" {
        return Err(Error::http(
            400,
            "国内站请使用手机验证码登录或粘贴 Cookie / Bearer token",
        ));
    }
    let flow = flow(params)?;
    if params["payload"]
        .get("methodIndex")
        .is_some_and(|index| index.as_u64() != Some(0))
    {
        return Err(Error::http(400, "Today AI 手工凭据请通过账号表单提交"));
    }
    let locale = params["payload"]["locale"]
        .as_str()
        .unwrap_or("zh-CN")
        .to_string();
    let before = load(EMAIL_KEY)?;
    let now = sdk::now();
    if before.value["phase"].is_string()
        && before.value["deadline"].as_i64().unwrap_or(0) > now
        && before.value["flow"].as_str() == Some(flow)
    {
        let interaction = interaction(
            &locale,
            before.value["step"].as_str().unwrap_or(""),
            "",
            Vec::new(),
        );
        let mut started = sdk::login::start(flow, interaction);
        started["login_ui"] = login_ui();
        return Ok(started);
    }
    let step = util::random_hex(16)?;
    let value = json!({ "flow": flow, "phase": "email", "step": step, "locale": locale, "deadline": now + LOGIN_TTL_MS });
    replace(EMAIL_KEY, &before, value)?;
    let interaction = interaction(
        &locale,
        &step,
        &text(
            &locale,
            "请输入注册 Today AI 的邮箱地址",
            "Enter the email address registered with Today AI",
        ),
        vec![field("email", &text(&locale, "邮箱", "Email"), false)],
    );
    let mut started = sdk::login::start(flow, interaction);
    started["login_ui"] = login_ui();
    Ok(started)
}

pub fn submit(region: Region, params: &Value) -> Result<Value> {
    let flow = flow(params)?;
    let before = load(EMAIL_KEY)?;
    require_flow(&before.value, flow)?;
    let locale = before.value["locale"]
        .as_str()
        .unwrap_or("zh-CN")
        .to_string();
    if before.value["deadline"]
        .as_i64()
        .is_none_or(|deadline| deadline <= sdk::now())
    {
        replace(EMAIL_KEY, &before, Value::Null)?;
        return Ok(
            json!({ "state": "failed", "message": text(&locale, "Today AI 登录已过期，请重新发起", "Today AI sign-in expired, please start again") }),
        );
    }
    if params["interaction"] != before.value["step"] {
        return Err(Error::http(409, "Today AI 登录步骤已变化，请刷新表单"));
    }
    match before.value["phase"].as_str() {
        Some("email") => {
            let email = util::normalize_email(params["inputs"]["email"].as_str().unwrap_or(""));
            if email.is_empty() {
                return Err(Error::http(400, "请填写有效邮箱地址"));
            }
            let step = util::random_hex(16)?;
            let next = json!({
                "flow": flow, "phase": "code", "step": step, "email": email,
                "locale": locale, "deadline": before.value["deadline"], "attempts": 0
            });
            replace(EMAIL_KEY, &before, next)?;
            let reserved = load(EMAIL_KEY)?;
            if let Err(mut error) = http::send_email_otp(region, &email) {
                errors::redact(&mut error, &[&email]);
                replace(
                    EMAIL_KEY,
                    &reserved,
                    json!({ "flow": flow, "phase": "email", "step": before.value["step"], "locale": locale, "deadline": before.value["deadline"] }),
                )?;
                return Err(error);
            }
            let interaction = interaction(
                &locale,
                &step,
                &text(
                    &locale,
                    "验证码已发送，请填写 6 位验证码",
                    "A verification code was sent; enter the 6-digit code",
                ),
                vec![field("code", &text(&locale, "验证码", "Code"), true)],
            );
            Ok(sdk::login::pending(Some(interaction)))
        }
        Some("code") => {
            let email = before.value["email"].as_str().unwrap_or("").to_string();
            let code = params["inputs"]["code"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_string();
            if code.len() != 6 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(Error::http(400, "请填写 6 位数字验证码"));
            }
            let attempts = before.value["attempts"].as_u64().unwrap_or(0);
            if attempts >= 5 {
                replace(EMAIL_KEY, &before, Value::Null)?;
                return Ok(
                    json!({ "state": "failed", "message": text(&locale, "验证码尝试次数过多，请重新发起登录", "Too many code attempts, please start again") }),
                );
            }
            let mut working = before.value.clone();
            working["attempts"] = json!(attempts + 1);
            replace(EMAIL_KEY, &before, working)?;
            let reserved = load(EMAIL_KEY)?;
            match http::verify_email_otp(region, &email, &code)
                .and_then(|cookie| finish(region, &cookie))
            {
                Ok(account) => {
                    replace(EMAIL_KEY, &reserved, Value::Null)?;
                    Ok(sdk::login::done(account))
                }
                Err(mut error) => {
                    errors::redact(&mut error, &[&email, &code]);
                    if error.code.as_deref() == Some("today_otp_rejected") {
                        let interaction = interaction(
                            &locale,
                            before.value["step"].as_str().unwrap_or(""),
                            &text(
                                &locale,
                                "验证码不正确，请重试",
                                "That code was rejected, please try again",
                            ),
                            vec![field("code", &text(&locale, "验证码", "Code"), true)],
                        );
                        return Ok(sdk::login::pending(Some(interaction)));
                    }
                    replace(EMAIL_KEY, &reserved, Value::Null)?;
                    Ok(json!({ "state": "failed", "message": error.message }))
                }
            }
        }
        _ => Err(Error::http(
            409,
            "Today AI 登录流程不在可提交的步骤，请重新发起",
        )),
    }
}

pub fn poll(_region: Region, params: &Value) -> Result<Value> {
    let flow = flow(params)?;
    let snapshot = load(EMAIL_KEY)?;
    let locale = snapshot.value["locale"]
        .as_str()
        .unwrap_or("zh-CN")
        .to_string();
    if !snapshot.value["phase"].is_string() {
        return Ok(
            json!({ "state": "failed", "message": text(&locale, "Today AI 登录已取消，请重新发起", "Today AI sign-in was cancelled, please start again") }),
        );
    }
    require_flow(&snapshot.value, flow)?;
    if snapshot.value["deadline"]
        .as_i64()
        .is_none_or(|deadline| deadline <= sdk::now())
    {
        replace(EMAIL_KEY, &snapshot, Value::Null)?;
        return Ok(
            json!({ "state": "failed", "message": text(&locale, "Today AI 登录已过期，请重新发起", "Today AI sign-in expired, please start again") }),
        );
    }
    let phase = snapshot.value["phase"].as_str().unwrap_or("");
    let fields = if phase == "email" {
        vec![field("email", &text(&locale, "邮箱", "Email"), false)]
    } else {
        vec![field("code", &text(&locale, "验证码", "Code"), true)]
    };
    let interaction = interaction(
        &locale,
        snapshot.value["step"].as_str().unwrap_or(""),
        "",
        fields,
    );
    Ok(sdk::login::pending(Some(interaction)))
}

pub fn cancel(params: &Value) -> Result<Value> {
    let flow = flow(params)?;
    let snapshot = load(EMAIL_KEY)?;
    if snapshot.value.is_object() {
        require_flow(&snapshot.value, flow)?;
        replace(EMAIL_KEY, &snapshot, Value::Null)?;
    }
    Ok(Value::Null)
}

/// 两种登录状态都按 flow 清理；空状态直接视为已取消。
pub fn cancel_all(_region: Region, params: &Value) -> Result<Value> {
    sms_cancel(params)?;
    cancel(params)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sms_methods_only_exist_for_the_china_site() {
        let cn = methods(Region::Cn, "zh-CN");
        assert_eq!(cn["methods"][0]["type"], "sms");
        assert_eq!(cn["methods"][0]["sms"]["countryCodes"][0]["value"], "86");
        assert_eq!(cn["methods"][1]["type"], "api");
        let global = methods(Region::Global, "en");
        assert_eq!(global["methods"][0]["type"], "oauth");
        assert_eq!(global["methods"][0]["browserMode"], "none");
        assert_eq!(global["methods"][1]["type"], "api");
        assert!(!global.to_string().contains("\"sms\""));
    }

    #[test]
    fn methods_do_not_publish_internal_state() {
        let rendered = methods(Region::Cn, "zh-CN").to_string();
        assert!(!rendered.contains("ticket"));
        assert!(!rendered.contains("today-sms"));
    }

    #[test]
    fn phone_and_code_inputs_are_validated() {
        assert_eq!(sms_phone("13800138000").unwrap(), "+8613800138000");
        assert_eq!(sms_phone("+86 138-0013-8000").unwrap(), "+8613800138000");
        assert!(sms_phone("23456789001").is_err());
        assert!(sms_phone("").is_err());
        assert_eq!(sms_code(" 123456 ").unwrap(), "123456");
        assert!(sms_code("12345").is_err());
        assert!(sms_code("12345a").is_err());
    }

    #[test]
    fn steps_are_bound_to_their_flow() {
        let state = json!({"flow":"new-flow"});
        assert!(require_flow(&state, "new-flow").is_ok());
        let error = require_flow(&state, "old-flow").unwrap_err();
        assert_eq!(error.code.as_deref(), Some("login_flow_changed"));
        let params = json!({"flow":"f","payload":{"methodIndex":1,"phone":"13800138000","countryCode":"86"}});
        assert!(sms_request(&params).is_err());
        let params = json!({"flow":"f","payload":{"methodIndex":0,"phone":"13800138000","countryCode":"+1"}});
        assert!(sms_request(&params).is_err());
    }
}
