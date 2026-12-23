//! 凭据导入、公开视图、稳定身份与 token 续期。敏感字段只存在于账号 `secret`。

use agent2api_wasm_sdk::{self as sdk, json, AccountLock, Error, Result, Value};

use crate::{errors, http, util, Region};

const REQUEST_REFRESH_LEAD_MS: i64 = 60_000;
pub const MAINTENANCE_REFRESH_LEAD_MS: i64 = 5 * 60_000;

pub fn access(secret: &Value) -> Result<String> {
    let token = secret["access_token"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    if util::valid_token(&token) {
        Ok(token)
    } else {
        Err(
            Error::http(401, "Today AI 账号缺少有效 access token，请重新登录")
                .with_code(errors::CREDENTIAL_EXPIRED),
        )
    }
}

pub fn refresh_cookie(secret: &Value) -> String {
    secret["refresh_token"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string()
}

pub fn expires_at(secret: &Value) -> i64 {
    util::integer(&secret["expires_at"])
        .or_else(|| util::integer(&secret["expiresAt"]))
        .filter(|expires| *expires > 0)
        .unwrap_or(0)
}

pub fn expiring(secret: &Value, lead_ms: i64) -> bool {
    let expires = expires_at(secret);
    expires == 0 || expires.saturating_sub(lead_ms.max(0)) <= sdk::now()
}

/// 当前账号必须属于本站点；`secret.region` 不一致视为账号已切换。
pub fn current(region: Region) -> Result<Value> {
    let record = sdk::account()?;
    if record["provider"].as_str() != Some(region.id())
        || record["id"].as_str().is_none_or(str::is_empty)
    {
        return Err(
            Error::http(409, "Today AI 当前账号不属于所选站点").with_code("account_changed")
        );
    }
    if let Some(saved) = record["secret"]["region"].as_str() {
        if saved != region.id() {
            return Err(
                Error::http(409, "Today AI 账号站点与插件不一致").with_code("account_changed")
            );
        }
    }
    access(&record["secret"])?;
    Ok(record)
}

pub fn unchanged(before: &Value) -> Result<()> {
    let after = sdk::account()?;
    let stable_changed = ["id", "provider", "identity"]
        .iter()
        .any(|key| before[*key] != after[*key])
        || before["secret"]["user_id"] != after["secret"]["user_id"]
        || before["secret"]["region"] != after["secret"]["region"];
    if stable_changed {
        return Err(
            Error::http(409, "Today AI 账号在操作期间已变化，请重新发起")
                .with_code("account_changed"),
        );
    }
    Ok(())
}

/// 稳定身份：`{region}-{user_id}`；不依赖会轮换的 token。
pub fn identity(region: Region, secret: &Value) -> Result<String> {
    let user_id = util::text(secret, &["user_id", "userId", "uid"]);
    if !user_id.is_empty() {
        return Ok(format!("{}-{user_id}", region.id()));
    }
    Err(Error::http(409, "Today AI 账号缺少稳定身份，请重新导入凭据").with_code("identity_missing"))
}

pub fn view(secret: &Value) -> Value {
    let raw_access = secret["access_token"].as_str().unwrap_or("");
    let refresh = refresh_cookie(secret);
    let user_id = util::text(secret, &["user_id", "userId", "uid"]);
    let email = util::text(secret, &["email"]);
    let mut name = util::text(secret, &["name", "nickname"]);
    let leaks_access = !raw_access.is_empty() && name.contains(raw_access);
    let leaks_refresh = !refresh.is_empty() && name.contains(&refresh);
    if name.is_empty() || leaks_access || leaks_refresh {
        name = format!("Today {}", util::token_tail(raw_access));
    }
    let access_valid = util::valid_token(raw_access);
    let refresh_valid = util::valid_token(&refresh);
    json!({
        "name": name, "uid": user_id, "userId": user_id,
        "email": util::mask_email(&email),
        "tokenTail": util::token_tail(raw_access), "expiresAt": expires_at(secret),
        "hasAccessToken": access_valid, "hasRefreshToken": refresh_valid,
        "hasSession": access_valid, "canRefresh": refresh_valid, "longLived": true
    })
}

/// 由 Bearer（及可选 Cookie）组装账号 secret；会调用 `/v1/users/me` 验证并取身份。
pub fn build(region: Region, token: &str, cookie: &str, expires: i64) -> Result<Value> {
    let probe = util::device_id(&format!("{}:{}", region.short(), util::token_tail(token)));
    let me = match http::me(region, token, &probe) {
        Ok(me) => me,
        Err(mut error) => {
            errors::redact(&mut error, &[token, cookie]);
            if errors::is_auth_failure(&error) {
                return Err(Error::http(
                    401,
                    if cookie.is_empty() {
                        "这个 Bearer token 无效或已过期"
                    } else {
                        "会话 cookie 无效或已过期"
                    },
                )
                .with_code(errors::CREDENTIAL_EXPIRED));
            }
            return Err(error);
        }
    };
    let user_id = util::text(&me, &["id", "userId", "uid"]);
    if user_id.is_empty() {
        return Err(Error::http(502, "Today AI 身份接口未返回用户 id").with_code("protocol_error"));
    }
    let name = util::text(&me, &["preferredName", "name"]);
    let email = util::text(&me["account"], &["email"]);
    let email = if email.is_empty() {
        util::text(&me, &["email"])
    } else {
        email
    };
    Ok(json!({
        "access_token": token,
        "refresh_token": cookie,
        "expires_at": if expires > 0 { expires } else { sdk::now() + 3_600_000 },
        "user_id": user_id,
        "name": name,
        "email": email,
        "region": region.id(),
        "device_id": util::device_id(&format!("{}:{user_id}", region.id()))
    }))
}

/// 粘贴的凭据（Cookie 或 Bearer）→ 已验证的账号 secret。
pub fn resolve(region: Region, raw: &str) -> Result<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Error::http(
            400,
            "请填写 Today AI 的 Cookie 或 Bearer token",
        ));
    }
    if util::looks_like_cookie(trimmed) {
        let cookie = util::normalize_cookie(trimmed);
        let (token, expires) = http::exchange_token(region, &cookie)?;
        return build(region, &token, &cookie, expires);
    }
    if !util::valid_token(trimmed) || trimmed.contains(char::is_whitespace) {
        return Err(Error::http(
            400,
            "Today AI 凭据格式无效，请粘贴 Cookie 或 Bearer token",
        ));
    }
    let expires = util::jwt_expiry_ms(trimmed).unwrap_or(0);
    build(region, trimmed, "", expires)
}

fn credential_text(params: &Value) -> Result<String> {
    let source = &params["source"];
    match source["kind"].as_str() {
        Some("manual") => {
            let payload = &source["payload"];
            let inputs = if payload["inputs"].is_object() {
                &payload["inputs"]
            } else {
                payload
            };
            let text = inputs["credential"]
                .as_str()
                .or_else(|| inputs["credentialText"].as_str())
                .or_else(|| inputs["cookie"].as_str())
                .or_else(|| inputs["token"].as_str())
                .or_else(|| payload.as_str())
                .unwrap_or("")
                .trim();
            if text.is_empty() {
                return Err(Error::http(
                    400,
                    "请填写 Today AI 的 Cookie 或 Bearer token",
                ));
            }
            Ok(text.to_string())
        }
        Some("file_text") => {
            let text = source["content"].as_str().unwrap_or("").trim();
            if text.is_empty() {
                return Err(Error::http(400, "凭据文件为空"));
            }
            if text.len() > 256 * 1024 {
                return Err(Error::http(400, "Today AI 凭据文本超过大小限制"));
            }
            Ok(text.to_string())
        }
        _ => Err(Error::http(
            400,
            "Today AI 请使用验证码登录，或粘贴 Cookie / Bearer token",
        )),
    }
}

pub fn normalized(region: Region, mut secret: Value, name: &str) -> Result<Value> {
    if !secret.is_object() {
        return Err(Error::http(400, "Today AI 凭据必须是 JSON 对象"));
    }
    access(&secret)?;
    secret["region"] = json!(region.id());
    if !name.is_empty() {
        let raw_access = secret["access_token"].as_str().unwrap_or("");
        let refresh = refresh_cookie(&secret);
        if name.chars().count() > 256
            || name.chars().any(char::is_control)
            || (!raw_access.is_empty() && name.contains(raw_access))
            || (!refresh.is_empty() && name.contains(&refresh))
        {
            return Err(Error::http(
                400,
                "Today AI 账号备注过长、包含控制字符或完整凭据",
            ));
        }
        secret["name"] = json!(name);
    }
    if util::text(&secret, &["device_id"]).is_empty() {
        let user_id = util::text(&secret, &["user_id"]);
        secret["device_id"] = json!(util::device_id(&format!("{}:{user_id}", region.id())));
    }
    let identity = identity(region, &secret)?;
    Ok(json!({
        "identity": identity, "public": view(&secret), "secret": secret, "desktop": false
    }))
}

pub fn normalize(region: Region, params: &Value) -> Result<Value> {
    let raw = credential_text(params)?;
    let secret = resolve(region, &raw)?;
    normalized(region, secret, util::text(params, &["name"]).as_str())
}

fn save_refreshed(current: &Value, mut next: Value) -> Result<String> {
    for _ in 0..2 {
        let latest = sdk::account()?;
        if latest["id"] != current["id"] || latest["provider"] != current["provider"] {
            return Err(
                Error::http(409, "Today AI 续期时账号已被替换").with_code("account_changed")
            );
        }
        for key in ["user_id", "name", "email", "region", "device_id"] {
            if next.get(key).is_none() && latest["secret"].get(key).is_some() {
                next[key] = latest["secret"][key].clone();
            }
        }
        if latest["secret"]["refresh_token"] != next["refresh_token"]
            && !expiring(&latest["secret"], REQUEST_REFRESH_LEAD_MS)
        {
            return access(&latest["secret"]);
        }
        next["region"] = latest["secret"]["region"].clone();
        let result = sdk::host(
            "account.update",
            json!({
                "expect": latest["secret"], "secret": next, "public": view(&next)
            }),
        )?;
        if result["updated"] == true {
            let confirmed = sdk::account()?;
            if confirmed["secret"]["access_token"] != next["access_token"] {
                return Err(
                    Error::http(409, "Today AI 新凭据保存结果未确认").with_code("account_changed")
                );
            }
            return access(&next);
        }
    }
    Err(Error::http(409, "Today AI 新凭据写回冲突，请重试").with_code("account_changed"))
}

/// Cookie 可重复使用，但仍用账号锁 + CAS 写回避免并发续期互相覆盖。
pub fn token(region: Region, force: bool) -> Result<String> {
    let before = current(region)?;
    if !force && !expiring(&before["secret"], REQUEST_REFRESH_LEAD_MS) {
        return access(&before["secret"]);
    }
    let cookie = refresh_cookie(&before["secret"]);
    if cookie.is_empty() {
        // 没有可续期的 cookie：access 仍有效就继续用，否则要求重新登录。
        if expires_at(&before["secret"]) > sdk::now() {
            return access(&before["secret"]);
        }
        return Err(Error::http(
            401,
            "Today AI 登录已过期且没有可续期的会话 cookie，请重新登录",
        )
        .with_code(errors::CREDENTIAL_EXPIRED));
    }
    let _lock = AccountLock::acquire()?;
    let current = current(region)?;
    if current["secret"] != before["secret"]
        && !expiring(&current["secret"], REQUEST_REFRESH_LEAD_MS)
    {
        return access(&current["secret"]);
    }
    let (token, expires) = match http::exchange_token(region, &cookie) {
        Ok(result) => result,
        Err(mut error) => {
            errors::redact(&mut error, &[&cookie]);
            return Err(error);
        }
    };
    let mut next = current["secret"].clone();
    next["access_token"] = json!(token);
    next["expires_at"] = json!(expires);
    let result = save_refreshed(&current, next);
    match result {
        Ok(token) => Ok(token),
        Err(mut error) => {
            errors::redact(&mut error, &[&token, &cookie]);
            Err(error)
        }
    }
}

pub fn due(region: Region, lead_ms: i64) -> Result<bool> {
    let record = current(region)?;
    Ok(expiring(&record["secret"], lead_ms) && !refresh_cookie(&record["secret"]).is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_never_depends_on_rotating_tokens() {
        let mut secret = json!({"user_id":"user-1","region":"today"});
        let before = identity(Region::Cn, &secret).unwrap();
        secret["access_token"] = json!("rotated");
        secret["refresh_token"] = json!("rotated");
        assert_eq!(identity(Region::Cn, &secret).unwrap(), before);
        assert_eq!(
            identity(Region::Global, &secret).unwrap(),
            "today-global-user-1"
        );
        let error = identity(Region::Cn, &json!({"access_token":"x"})).unwrap_err();
        assert_eq!(error.code.as_deref(), Some("identity_missing"));
    }

    #[test]
    fn public_view_never_exposes_credentials() {
        let secret = json!({
            "access_token": "access-secret-token", "refresh_token": "better-auth.session_token=refresh-secret",
            "expires_at": 123, "user_id": "user-1", "email": "someone@example.com"
        });
        let public = view(&secret).to_string();
        assert!(!public.contains("access-secret-token"));
        assert!(!public.contains("refresh-secret"));
        assert!(public.contains("s***@example.com"));
        assert!(!public.contains("someone@"));
        assert!(!public.contains("\"email\":\"\""));
    }

    #[test]
    fn credential_names_containing_tokens_are_replaced() {
        let secret = json!({
            "access_token": "abcdefgh123456", "refresh_token": "xy", "name": "user-xy"
        });
        let public = view(&secret).to_string();
        assert!(!public.contains("user-xy"));
        assert!(!public.contains("abcdefgh123456"));
    }

    #[test]
    fn manual_and_file_sources_are_accepted_but_binary_is_not() {
        let params = json!({"source":{"kind":"manual","payload":{"inputs":{"credential":"abc"}}}});
        assert_eq!(credential_text(&params).unwrap(), "abc");
        let params = json!({"source":{"kind":"file_text","content":" abc\n"}});
        assert_eq!(credential_text(&params).unwrap(), "abc");
        let params = json!({"source":{"kind":"file_base64"}});
        assert!(credential_text(&params).is_err());
        let params = json!({"source":{"kind":"manual","payload":{"inputs":{}}}});
        assert!(credential_text(&params).is_err());
    }

    #[test]
    fn normalized_secret_rejects_non_objects_and_keeps_identity() {
        let error = normalized(Region::Cn, json!("not-an-object"), "").unwrap_err();
        assert_eq!(error.status, Some(400));
        let secret = json!({"access_token":"tok","user_id":"user-1"});
        let account = normalized(Region::Cn, secret, "备注").unwrap();
        assert_eq!(account["identity"], "today-user-1");
        assert_eq!(account["secret"]["region"], "today");
        assert!(account["secret"]["device_id"]
            .as_str()
            .unwrap()
            .starts_with("web_"));
        assert_eq!(account["desktop"], false);
    }
}
