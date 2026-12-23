//! 纯函数：随机 id、JWT 过期时间、设备 id、Cookie / 手机号 / 邮箱规范化、RFC3339 解析。

use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};
use base64::{engine::general_purpose, Engine as _};
use sha2::{Digest, Sha256};

pub fn random_bytes(length: usize) -> Result<Vec<u8>> {
    if length == 0 || length > 1024 {
        return Err(Error::new("随机数长度无效"));
    }
    let value = sdk::host("random.bytes", json!({ "length": length }))?;
    general_purpose::STANDARD
        .decode(value.as_str().unwrap_or(""))
        .map_err(|_| Error::new("主程序随机数响应编码无效"))
}

pub fn random_hex(length: usize) -> Result<String> {
    Ok(random_bytes(length)?
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// RFC 4122 v4，用于 `clientMessageId` 与 part id。
pub fn uuid() -> Result<String> {
    let mut bytes = random_bytes(16)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    let trimmed = input.trim_end_matches('=');
    general_purpose::URL_SAFE_NO_PAD.decode(trimmed).ok()
}

/// JWT `exp`（秒）→ 毫秒；解析失败返回 `None`。
pub fn jwt_expiry_ms(token: &str) -> Option<i64> {
    let payload = token.split('.').nth(1)?;
    let decoded = base64url_decode(payload)?;
    let value: Value = serde_json::from_slice(&decoded).ok()?;
    value["exp"]
        .as_i64()
        .or_else(|| value["exp"].as_str()?.trim().parse().ok())
        .and_then(|exp| exp.checked_mul(1000))
}

/// 与官方 Web 客户端一致的稳定设备 id：`web_` + 由 sha256 派生的 UUID 形状。
pub fn device_id(seed: &str) -> String {
    let digest: String = Sha256::digest(seed.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!(
        "web_{}-{}-4{}-a{}-{}",
        &digest[0..8],
        &digest[8..12],
        &digest[13..16],
        &digest[17..20],
        &digest[20..32]
    )
}

/// 规范化粘贴的 Cookie（支持 `Cookie:` 前缀、多行、`__Secure-` 前缀）。
pub fn normalize_cookie(raw: &str) -> String {
    let mut text = raw.trim();
    if let Some(rest) = text.strip_prefix("Cookie:") {
        text = rest.trim();
    } else if let Some(rest) = text.strip_prefix("cookie:") {
        text = rest.trim();
    }
    let joined = text.replace(['\r', '\n'], "; ");
    joined
        .split(';')
        .map(str::trim)
        .filter(|part| part.contains('='))
        .collect::<Vec<_>>()
        .join("; ")
}

/// 像浏览器 Cookie jar 的输入才按 Cookie 处理。
pub fn looks_like_cookie(raw: &str) -> bool {
    let normalized = normalize_cookie(raw);
    if !normalized.contains('=') {
        return false;
    }
    let lower = normalized.to_ascii_lowercase();
    lower.contains("session_token") || lower.contains("better-auth") || lower.contains("session")
}

/// 11 位 → `+86…`；`+…` 6–15 位；`86…` 13 位；其余合法数字串加 `+`。
pub fn normalize_phone(raw: &str) -> String {
    let text: String = raw
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '-')
        .collect();
    if text.is_empty() {
        return String::new();
    }
    if let Some(rest) = text.strip_prefix('+') {
        return if digits(rest, 6, 15) {
            text
        } else {
            String::new()
        };
    }
    let all_digits = digits(&text, 6, 15);
    if text.len() == 11 && text.starts_with('1') && all_digits {
        return format!("+86{text}");
    }
    if text.len() == 13 && text.starts_with("86") && all_digits {
        return format!("+{text}");
    }
    if all_digits {
        return format!("+{text}");
    }
    String::new()
}

fn digits(text: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_digit())
}

pub fn normalize_email(raw: &str) -> String {
    let text = raw.trim().to_ascii_lowercase();
    let Some((local, domain)) = text.split_once('@') else {
        return String::new();
    };
    if local.is_empty()
        || domain.is_empty()
        || !domain.contains('.')
        || domain.starts_with('.')
        || domain.ends_with('.')
        || domain.contains("..")
        || text.chars().any(char::is_whitespace)
        || text.chars().any(char::is_control)
    {
        return String::new();
    }
    text
}

pub fn mask_email(email: &str) -> String {
    let Some((local, domain)) = email.split_once('@') else {
        return String::new();
    };
    match local.chars().next() {
        Some(first) => format!("{first}***@{domain}"),
        None => format!("***@{domain}"),
    }
}

pub fn token_tail(token: &str) -> String {
    if token.is_empty() {
        return String::new();
    }
    if token.chars().count() < 8 {
        return "****".into();
    }
    token
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

pub fn valid_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 16 * 1024
        && token.is_ascii()
        && token.bytes().all(|byte| (33..=126).contains(&byte))
}

/// OpenAI `content`（字符串或内容块数组）→ 纯文本。
pub fn content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(pieces) => pieces
            .iter()
            .filter_map(|piece| match piece {
                Value::String(text) => Some(text.clone()),
                Value::Object(_) if piece["type"] == "text" => {
                    piece["text"].as_str().map(str::to_string)
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .concat(),
        _ => String::new(),
    }
}

/// 请求里是否出现图片块（首版明确拒绝，不做半成品）。
pub fn has_image_block(content: &Value) -> bool {
    match content {
        Value::Array(pieces) => pieces.iter().any(|piece| {
            matches!(
                piece["type"].as_str(),
                Some("image_url" | "input_image" | "image")
            )
        }),
        _ => false,
    }
}

/// `days_from_civil`（Howard Hinnant），返回自 1970-01-01 的天数。
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_index = i64::from(month) + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month_index + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn parse_segment(text: &str, length: usize) -> Option<i64> {
    if text.len() != length || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// RFC3339 → 毫秒（不引入 chrono）。支持 `Z` 与 `±HH:MM`，忽略小数秒。
pub fn rfc3339_ms(text: &str) -> Option<i64> {
    let text = text.trim();
    let bytes = text.as_bytes();
    if !text.is_ascii()
        || bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T' && bytes[10] != b't'
    {
        return None;
    }
    let year = parse_segment(&text[0..4], 4)?;
    let month = u32::try_from(parse_segment(&text[5..7], 2)?).ok()?;
    let day = u32::try_from(parse_segment(&text[8..10], 2)?).ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let hour = parse_segment(&text[11..13], 2)?;
    let minute = parse_segment(&text[14..16], 2)?;
    let second = parse_segment(&text[17..19], 2)?;
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=60).contains(&second) {
        return None;
    }
    let mut offset_ms = 0_i64;
    let rest = &text[19..];
    let index = rest.find(['Z', 'z', '+', '-'])?;
    let zone = &rest[index..];
    if zone != "Z" && zone != "z" {
        if zone.len() != 6 || zone.as_bytes()[3] != b':' {
            return None;
        }
        let sign = if zone.starts_with('+') { 1 } else { -1 };
        let hours = parse_segment(&zone[1..3], 2)?;
        let minutes = parse_segment(&zone[4..6], 2)?;
        if hours > 23 || minutes > 59 {
            return None;
        }
        offset_ms = sign * (hours * 3600 + minutes * 60) * 1000;
    }
    let days = days_from_civil(year, month, day);
    Some((days * 86_400 + hour * 3600 + minute * 60 + second) * 1000 - offset_ms)
}

/// 多值 `Set-Cookie` → Cookie 请求头；忽略 `deleted` 与空值，同名后者覆盖。
pub fn cookie_from_headers(headers: &[(String, String)]) -> String {
    let mut jar: Vec<(String, String)> = Vec::new();
    for (name, value) in headers {
        if !name.eq_ignore_ascii_case("set-cookie") {
            continue;
        }
        let first = value.split(';').next().unwrap_or("").trim();
        let Some((key, val)) = first.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        if key.is_empty() || key.eq_ignore_ascii_case("max-age") {
            continue;
        }
        if val.is_empty() || val == "deleted" {
            jar.retain(|(existing, _)| existing != key);
            continue;
        }
        if let Some(slot) = jar.iter_mut().find(|(existing, _)| existing == key) {
            slot.1 = val.to_string();
        } else {
            jar.push((key.to_string(), val.to_string()));
        }
    }
    jar.iter()
        .map(|(key, val)| format!("{key}={val}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// JavaScript `encodeURIComponent` 的 UTF-8 百分号编码（游标含 `+`/`=` 时必须转义）。
pub fn encode_uri_component(raw: &str) -> String {
    let mut output = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            output.push(char::from(byte));
        } else {
            output.push_str(&format!("%{byte:02X}"));
        }
    }
    output
}

pub fn integer(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str()?.trim().parse().ok())
}

pub fn finite_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64().filter(|number| number.is_finite()),
        Value::String(raw) if !raw.trim().is_empty() => raw
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|number| number.is_finite()),
        _ => None,
    }
}

pub fn text(value: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| {
            value
                .get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phone_numbers_are_normalized_with_country_code() {
        assert_eq!(normalize_phone("13800138000"), "+8613800138000");
        assert_eq!(normalize_phone("+8613800138000"), "+8613800138000");
        assert_eq!(normalize_phone("8613800138000"), "+8613800138000");
        assert_eq!(normalize_phone("+1 415 555-0100"), "+14155550100");
        assert_eq!(normalize_phone("12345"), "");
        assert_eq!(normalize_phone("1380013800a"), "");
        assert_eq!(normalize_phone(""), "");
    }

    #[test]
    fn cookies_accept_prefix_newlines_and_secure_names() {
        assert_eq!(
            normalize_cookie("Cookie: better-auth.session_token=abc; Path=/"),
            "better-auth.session_token=abc; Path=/"
        );
        assert_eq!(
            normalize_cookie("a=1\n__Secure-better-auth.session_token=x"),
            "a=1; __Secure-better-auth.session_token=x"
        );
        assert!(looks_like_cookie("__Secure-better-auth.session_token=abc"));
        assert!(!looks_like_cookie("eyJhbGciOi.eyJzdWIu.c2ln"));
    }

    #[test]
    fn device_id_is_stable_and_uuid_shaped() {
        let first = device_id("today:user-1");
        assert_eq!(first, device_id("today:user-1"));
        assert_ne!(first, device_id("today:user-2"));
        assert!(first.starts_with("web_"));
        assert!(first.contains("-4"));
        assert_eq!(first.len(), "web_".len() + 36);
    }

    #[test]
    fn jwt_expiry_reads_exp_in_seconds() {
        let header = general_purpose::URL_SAFE_NO_PAD.encode(b"{\"alg\":\"none\"}");
        let payload = general_purpose::URL_SAFE_NO_PAD.encode(b"{\"exp\":1767225600}");
        assert_eq!(
            jwt_expiry_ms(&format!("{header}.{payload}.sig")),
            Some(1_767_225_600_000)
        );
        assert_eq!(jwt_expiry_ms("not-a-jwt"), None);
    }

    #[test]
    fn rfc3339_parses_utc_offsets_and_epoch() {
        assert_eq!(rfc3339_ms("2026-01-01T00:00:00Z"), Some(1_767_225_600_000));
        assert_eq!(rfc3339_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            rfc3339_ms("2026-01-01T08:00:00+08:00"),
            Some(1_767_225_600_000)
        );
        assert_eq!(
            rfc3339_ms("2026-01-01T00:00:00.123Z"),
            Some(1_767_225_600_000)
        );
        assert_eq!(rfc3339_ms("2026-13-01T00:00:00Z"), None);
        assert_eq!(rfc3339_ms("yesterday"), None);
    }

    #[test]
    fn set_cookie_headers_are_merged_without_deleted_values() {
        let headers = vec![
            (
                "set-cookie".into(),
                "better-auth.session_token=abc; Path=/; HttpOnly".into(),
            ),
            ("Set-Cookie".into(), "other=1; Max-Age=3600".into()),
            ("set-cookie".into(), "other=deleted; Path=/".into()),
            ("set-cookie".into(), "broken".into()),
            ("content-type".into(), "application/json".into()),
        ];
        assert_eq!(
            cookie_from_headers(&headers),
            "better-auth.session_token=abc"
        );
    }

    #[test]
    fn cursor_characters_are_percent_encoded() {
        assert_eq!(encode_uri_component("a+b=c/ d"), "a%2Bb%3Dc%2F%20d");
    }

    #[test]
    fn emails_are_lowercased_and_masked() {
        assert_eq!(normalize_email(" A@B.COM "), "a@b.com");
        assert_eq!(normalize_email("no-at-sign"), "");
        assert_eq!(mask_email("someone@example.com"), "s***@example.com");
        assert_eq!(mask_email("a@example.com"), "a***@example.com");
    }

    #[test]
    fn openai_content_blocks_are_flattened() {
        assert_eq!(content_text(&json!("hi")), "hi");
        assert_eq!(
            content_text(&json!([{"type":"text","text":"a"},{"type":"image_url"}])),
            "a"
        );
        assert!(has_image_block(
            &json!([{"type":"image_url","image_url":{"url":"x"}}])
        ));
        assert!(!has_image_block(&json!("plain")));
    }
}
