//! 额度卡片：`/v1/pricing/status` + `/v1/pricing/resets`。
//! 读不到套餐状态时返回 `{error, credits: []}` 而不是整块报错。

use agent2api_wasm_sdk::{json, Result, Value};

use crate::{account, errors, http, models, util, Region};

fn clamp_percent(value: f64) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    (value.clamp(0.0, 100.0) * 10.0).round() / 10.0
}

/// `remainingPercentText`（如 "35%"）→ 已用百分比。
pub fn used_from_remaining(text: &str) -> Option<f64> {
    let start = text.find(|ch: char| ch.is_ascii_digit() || ch == '-')?;
    let tail = &text[start..];
    let end = tail
        .find(|ch: char| !(ch.is_ascii_digit() || ch == '.' || ch == '-'))
        .unwrap_or(tail.len());
    let number: f64 = tail[..end].trim().parse().ok()?;
    if !text[start + end..].contains('%') {
        return None;
    }
    Some(clamp_percent(100.0 - number))
}

pub fn is_exhausted(status: &Value) -> bool {
    let state = format!(
        "{} {}",
        util::text(status, &["serviceState"]),
        util::text(status, &["accessPhase"])
    )
    .to_ascii_lowercase();
    if ["exhaust", "limit", "blocked"]
        .iter()
        .any(|marker| state.contains(marker))
    {
        return true;
    }
    util::finite_number(&status["usage"]["usedPercent"]).is_some_and(|used| used >= 100.0)
}

/// 套餐状态 → `credits`（单位统一为 `%`）。
pub fn credits_from_status(status: &Value) -> Vec<Value> {
    let usage = &status["usage"];
    let mut credits: Vec<Value> = Vec::new();
    if let Some(progress) = util::finite_number(&usage["progress"]) {
        let title = util::text(usage, &["title"]);
        let mut credit = json!({
            "id": "usage", "name": if title.is_empty() { "用量".to_string() } else { title },
            "unit": "%", "used": clamp_percent(progress), "total": 100,
            "remain": clamp_percent(100.0 - progress), "snapshot": true, "primary": true
        });
        if let Some(text) = usage["progressText"]
            .as_str()
            .filter(|text| !text.trim().is_empty())
        {
            credit["display"] = json!(text.trim());
        }
        if let Some(at) = reset_at_ms(&usage["resetAt"]) {
            credit["resetAt"] = json!(at);
        }
        if usage["period"] == "monthly" {
            credit["span"] = json!(30 * 24 * 3600);
        }
        credits.push(credit);
    }
    let items = usage["breakdown"]["items"]
        .as_array()
        .or_else(|| usage["items"].as_array());
    for item in items.into_iter().flatten() {
        let Some(used) = util::finite_number(&item["usedPercent"]) else {
            continue;
        };
        let title = util::text(&item["display"], &["title"]);
        let key = util::text(item, &["key"]);
        let mut credit = json!({
            "id": if key.is_empty() { "breakdown".to_string() } else { key.clone() },
            "name": if title.is_empty() { key } else { title },
            "unit": "%", "used": clamp_percent(used), "total": 100,
            "remain": clamp_percent(100.0 - used), "snapshot": true, "aside": true
        });
        if let Some(text) = item["display"]["percentText"]
            .as_str()
            .filter(|text| !text.trim().is_empty())
        {
            credit["display"] = json!(text.trim());
        }
        credits.push(credit);
    }
    if credits.is_empty() {
        let label = util::text(&usage["display"], &["remainingLabel"]);
        let remaining = util::text(&usage["display"], &["remainingPercentText"]);
        let total_used = util::text(&usage["display"], &["totalUsedText"]);
        if let Some(used) = used_from_remaining(&remaining) {
            let mut credit = json!({
                "id": "remaining", "name": if label.is_empty() { "额度".to_string() } else { label },
                "unit": "%", "used": used, "total": 100,
                "remain": clamp_percent(100.0 - used), "snapshot": true, "primary": true
            });
            if !total_used.is_empty() {
                credit["display"] = json!(total_used);
            }
            credits.push(credit);
        }
    }
    if credits.is_empty() && is_exhausted(status) {
        credits.push(json!({
            "id": "exhausted", "name": "额度", "unit": "%", "used": 100, "total": 100,
            "remain": 0, "snapshot": true, "display": "已用尽", "primary": true
        }));
    }
    credits
}

fn reset_at_ms(value: &Value) -> Option<i64> {
    value
        .as_str()
        .and_then(util::rfc3339_ms)
        .or_else(|| util::integer(value).filter(|ms| *ms > 0))
}

/// 参考实现的 `plan` 对象：标题/副标题原样取 `status.display`。
fn plan_titles(status: &Value) -> (String, String) {
    (
        util::text(&status["display"], &["title"]),
        util::text(&status["display"], &["subtitle"]),
    )
}

/// 主卡片钱包/额度来源的展示名：有套餐名时带套餐前缀，否则退回“套餐额度”。
fn quota_display_name(plan_title: &str) -> String {
    if plan_title.is_empty() {
        "套餐额度".to_string()
    } else {
        format!("{plan_title} 额度")
    }
}

/// 主额度读数：只认解析层标记为 `primary` 的百分比额度。
/// 绝不把未知补成 0，也绝不把重置券当百分比。
fn primary_left(credits: &[Value]) -> Option<f64> {
    let credit = credits
        .iter()
        .find(|credit| credit["primary"] == true && credit["unit"] == "%")?;
    util::finite_number(&credit["remain"])
}

/// `credits` 的主额度 + 重置券 → SDK 标准 source 列表
/// （`id,label,provider,unit,remaining,used,total,unlimited[,resetAt]`）。
pub fn quota_sources(
    region: Region,
    credits: &[Value],
    plan_title: &str,
    resets: Option<f64>,
) -> Vec<Value> {
    let mut sources: Vec<Value> = Vec::new();
    if let Some(credit) = credits
        .iter()
        .find(|credit| credit["primary"] == true && credit["unit"] == "%")
    {
        let mut source = json!({
            "id": "usage",
            "label": quota_display_name(plan_title),
            "provider": region.id(),
            "unit": "%",
            "remaining": credit["remain"],
            "used": credit["used"],
            "total": 100,
            "unlimited": false
        });
        if !credit["resetAt"].is_null() {
            source["resetAt"] = credit["resetAt"].clone();
        }
        sources.push(source);
    }
    if let Some(count) = resets {
        sources.push(json!({
            "id": "resets", "label": "重置券", "provider": region.id(), "unit": "张",
            "remaining": count, "total": Value::Null, "used": Value::Null, "unlimited": false
        }));
    }
    sources
}

/// 对外 `credits`：只保留参考实现的两条摘要，分项明细留在解析层。
fn summary_credits(left: Option<f64>, resets: Option<f64>) -> Vec<Value> {
    let mut credits: Vec<Value> = Vec::new();
    if let Some(left) = left {
        credits.push(json!({ "name": "剩余额度", "remain": left, "unit": "%" }));
    }
    if let Some(count) = resets {
        credits.push(json!({ "name": "重置券", "remain": count, "unit": "张" }));
    }
    credits
}

/// 重置券数量：`/v1/pricing/resets` 的 `data.totalCount` 为主，兼容 `remaining`/`count`。
fn reset_count(resets: &Value) -> Option<f64> {
    ["totalCount", "remaining", "count"]
        .iter()
        .find_map(|key| util::finite_number(&resets[*key]))
        .filter(|count| *count >= 0.0)
}

pub fn report(region: Region, status: &Value, resets: Option<&Value>) -> Value {
    let until = ["entitlementEndsAt", "currentPeriodEndsAt", "trialEndsAt"]
        .iter()
        .filter_map(|key| status[*key].as_str())
        .find_map(util::rfc3339_ms);
    let subscription = util::text(status, &["subscriptionState"]).to_ascii_lowercase();
    let (plan_title, plan_subtitle) = plan_titles(status);
    // 解析层保留主额度与六分类分项；对外只按参考实现输出主额度 + 重置券。
    let parsed = credits_from_status(status);
    let left = primary_left(&parsed);
    let reset_count = resets.and_then(reset_count);
    let quota_sources = quota_sources(region, &parsed, &plan_title, reset_count);
    let mut value = json!({
        "provider": region.id(),
        "unit": "%",
        "plan": { "title": plan_title, "subtitle": plan_subtitle },
        "until": until,
        "renew": if subscription.contains("cancel") { "off" } else { "auto" },
        "credits": summary_credits(left, reset_count)
    });
    if let Some(count) = reset_count {
        value["resets"] = json!({ "count": count });
    }
    value["quotaSources"] = json!(quota_sources);
    // 旧宿主读 `sources` 明细；与新宿主 `quotaSources` 保持一致。
    value["sources"] = json!(quota_sources);
    // 主行读数仍取百分比额度（不是重置券）；没有可识别额度时省略，不伪造 0。
    if let Some(left) = left {
        value["totalLeft"] = json!(left);
        value["wallets"] = json!([{
            "type": "quota",
            "displayName": quota_display_name(&plan_title),
            "balance": left
        }]);
    }
    value
}

pub fn query(region: Region) -> Result<Value> {
    let token = account::token(region, false)?;
    let device = models::device(region, &token)?;
    let status = match http::pricing_status(region, &token, &device) {
        Ok(status) => status,
        Err(mut error) => {
            errors::redact(&mut error, &[&token]);
            return Ok(
                json!({ "error": error.message, "credits": [], "quotaSources": [], "sources": [] }),
            );
        }
    };
    let resets = http::pricing_resets(region, &token, &device).unwrap_or(Value::Null);
    Ok(report(region, &status, Some(&resets)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status() -> Value {
        json!({
            "display": { "title": "pro" },
            "subscriptionState": "active",
            "currentPeriodEndsAt": "2026-02-01T00:00:00Z",
            "usage": {
                "title": "本月用量", "progress": 42.456, "progressText": "42%", "period": "monthly",
                "resetAt": "2026-02-01T00:00:00Z",
                "breakdown": { "items": [
                    { "key": "glm", "usedPercent": 80, "display": { "title": "GLM", "percentText": "80%" } },
                    { "key": "bad", "display": { "title": "无读数" } }
                ] },
                "display": { "remainingLabel": "剩余", "remainingPercentText": "35%", "totalUsedText": "65%" }
            }
        })
    }

    #[test]
    fn usage_card_matches_reference_summary_contract() {
        let report = report(Region::Cn, &status(), Some(&json!({ "remaining": 3 })));

        // 对外 credits 只保留“剩余额度 + 重置券”两条摘要。
        let credits = report["credits"].as_array().unwrap();
        assert_eq!(credits.len(), 2);
        assert_eq!(credits[0]["name"], "剩余额度");
        assert_eq!(credits[0]["remain"], 57.5);
        assert_eq!(credits[0]["unit"], "%");
        assert_eq!(credits[1]["name"], "重置券");
        assert_eq!(credits[1]["remain"], 3.0);
        assert_eq!(credits[1]["unit"], "张");

        // plan 是对象；套餐标题原样透传，不做大小写改写。
        assert_eq!(report["plan"]["title"], "pro");
        assert_eq!(report["plan"]["subtitle"], "");
        assert_eq!(report["renew"], "auto");
        assert_eq!(report["resets"]["count"], 3.0);

        let sources = report["quotaSources"].as_array().unwrap();
        assert_eq!(sources.len(), 2);
        assert_eq!(report["quotaSources"][0]["id"], "usage");
        assert_eq!(report["quotaSources"][0]["unit"], "%");
        assert_eq!(report["quotaSources"][0]["label"], "pro 额度");
        assert_eq!(report["quotaSources"][0]["provider"], "today");
        assert_eq!(report["quotaSources"][0]["unlimited"], false);
        assert_eq!(report["quotaSources"][0]["remaining"], 57.5);
        assert_eq!(report["quotaSources"][0]["used"], 42.5);
        assert_eq!(report["quotaSources"][0]["total"], 100);
        assert_eq!(report["quotaSources"][0]["resetAt"], 1_769_904_000_000_i64);
        assert_eq!(report["quotaSources"][1]["id"], "resets");
        assert_eq!(report["quotaSources"][1]["unit"], "张");
        assert_eq!(report["quotaSources"][1]["remaining"], 3.0);
        assert_eq!(report["sources"], report["quotaSources"]);

        assert_eq!(report["totalLeft"], 57.5);
        assert_eq!(report["wallets"][0]["type"], "quota");
        assert_eq!(report["wallets"][0]["displayName"], "pro 额度");
        assert_eq!(report["wallets"][0]["balance"], 57.5);
        assert_eq!(report["until"], 1_769_904_000_000_i64);

        // 解析层仍完整保留主额度 + 分项，只是不再对外展示 aside 明细。
        let parsed = credits_from_status(&status());
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0]["primary"], true);
        assert_eq!(parsed[0]["used"], 42.5);
        assert_eq!(parsed[0]["resetAt"], 1_769_904_000_000_i64);
        assert_eq!(parsed[0]["span"], 30 * 24 * 3600);
        assert_eq!(parsed[1]["aside"], true);
        assert_eq!(parsed[1]["id"], "glm");
        assert_eq!(parsed[1]["used"], 80.0);
    }

    #[test]
    fn remaining_text_is_used_only_without_numeric_readings() {
        let mut status = status();
        status["usage"]["progress"] = Value::Null;
        status["usage"]["breakdown"] = Value::Null;
        let parsed = credits_from_status(&status);
        assert_eq!(parsed[0]["primary"], true);
        assert_eq!(parsed[0]["used"], 65.0);
        assert_eq!(parsed[0]["display"], "65%");
        let report = report(Region::Cn, &status, None);
        assert_eq!(report["credits"][0]["name"], "剩余额度");
        assert_eq!(report["credits"][0]["remain"], 35.0);
        assert_eq!(report["totalLeft"], 35.0);
        assert_eq!(used_from_remaining("35%"), Some(65.0));
        assert_eq!(used_from_remaining("abc"), None);
        assert_eq!(used_from_remaining("35"), None);
    }

    #[test]
    fn exhausted_accounts_report_zero_remaining() {
        let status = json!({ "serviceState": "exhausted", "usage": {} });
        let report = report(Region::Cn, &status, None);
        assert_eq!(report["credits"][0]["name"], "剩余额度");
        assert_eq!(report["credits"][0]["remain"], 0.0);
        assert_eq!(report["credits"][0]["unit"], "%");
        assert_eq!(report["totalLeft"], 0.0);
        assert_eq!(report["plan"]["title"], "");
        assert_eq!(report["plan"]["subtitle"], "");
        let status = json!({ "usage": { "usedPercent": 100 } });
        assert!(is_exhausted(&status));
        assert!(!is_exhausted(&json!({ "usage": { "usedPercent": 10 } })));
    }

    #[test]
    fn cancelled_subscription_does_not_renew() {
        let mut status = status();
        status["subscriptionState"] = json!("cancelled");
        assert_eq!(report(Region::Cn, &status, None)["renew"], "off");
    }

    /// 截图场景：主额度已用 37%，五个分项 28/0/4/4/1，重置券 2 张。
    fn screenshot_status() -> Value {
        json!({
            "display": { "title": "Pro", "subtitle": "按月订阅" },
            "subscriptionState": "active",
            "usage": {
                "title": "本月用量", "progress": 37, "progressText": "37%", "period": "monthly",
                "resetAt": "2026-02-01T00:00:00Z",
                "breakdown": { "items": [
                    { "key": "glm", "usedPercent": 28, "display": { "title": "GLM", "percentText": "28%" } },
                    { "key": "kimi", "usedPercent": 0, "display": { "title": "Kimi", "percentText": "0%" } },
                    { "key": "deepseek", "usedPercent": 4, "display": { "title": "DeepSeek", "percentText": "4%" } },
                    { "key": "qwen", "usedPercent": 4, "display": { "title": "Qwen", "percentText": "4%" } },
                    { "key": "other", "usedPercent": 1, "display": { "title": "其他", "percentText": "1%" } }
                ] }
            }
        })
    }

    #[test]
    fn screenshot_card_shows_only_quota_and_resets_like_reference() {
        let report = report(
            Region::Cn,
            &screenshot_status(),
            Some(&json!({ "totalCount": 2 })),
        );

        // 主行读数：剩余百分比，不含重置券。
        assert_eq!(report["totalLeft"], 63.0);
        assert_eq!(report["unit"], "%");
        assert_eq!(report["wallets"][0]["type"], "quota");
        assert_eq!(report["wallets"][0]["displayName"], "Pro 额度");
        assert_eq!(report["wallets"][0]["balance"], 63.0);
        assert_eq!(report["plan"]["title"], "Pro");
        assert_eq!(report["plan"]["subtitle"], "按月订阅");

        // credits 只有两条摘要，六项分项不再外泄。
        let credits = report["credits"].as_array().unwrap();
        assert_eq!(credits.len(), 2);
        assert_eq!(credits[0]["name"], "剩余额度");
        assert_eq!(credits[0]["remain"], 63.0);
        assert_eq!(credits[0]["unit"], "%");
        assert_eq!(credits[1]["name"], "重置券");
        assert_eq!(credits[1]["remain"], 2.0);
        assert_eq!(credits[1]["unit"], "张");

        // sources/quotaSources 同样只有主额度 + 重置券。
        for key in ["sources", "quotaSources"] {
            let sources = report[key].as_array().unwrap();
            assert_eq!(sources.len(), 2, "{key} 只放主额度与重置券");
            assert_eq!(report[key][0]["id"], "usage");
            assert_eq!(report[key][0]["label"], "Pro 额度");
            assert_eq!(report[key][0]["provider"], "today");
            assert_eq!(report[key][0]["unit"], "%");
            assert_eq!(report[key][0]["remaining"], 63.0);
            assert_eq!(report[key][0]["used"], 37.0);
            assert_eq!(report[key][0]["total"], 100);
            assert_eq!(report[key][0]["unlimited"], false);
            assert_eq!(report[key][0]["resetAt"], 1_769_904_000_000_i64);
            assert_eq!(report[key][1]["id"], "resets");
            assert_eq!(report[key][1]["label"], "重置券");
            assert_eq!(report[key][1]["provider"], "today");
            assert_eq!(report[key][1]["unit"], "张");
            assert_eq!(report[key][1]["remaining"], 2.0);
            assert_eq!(report[key][1]["used"], Value::Null);
            assert_eq!(report[key][1]["total"], Value::Null);
            assert_eq!(report[key][1]["unlimited"], false);
        }
        assert_eq!(report["sources"], report["quotaSources"]);
        assert_eq!(report["resets"]["count"], 2.0);

        // 解析能力未丢失：内部仍是主额度 + 五个分项。
        let parsed = credits_from_status(&screenshot_status());
        assert_eq!(parsed.len(), 6);
        assert_eq!(parsed[0]["primary"], true);
        assert_eq!(parsed[0]["remain"], 63.0);
        assert!(parsed[1..].iter().all(|credit| credit["aside"] == true));
        assert_eq!(parsed[1]["id"], "glm");
        assert_eq!(parsed[1]["used"], 28.0);
        assert_eq!(parsed[2]["used"], 0.0);
        assert_eq!(parsed[5]["id"], "other");
        assert_eq!(parsed[5]["used"], 1.0);
    }

    #[test]
    fn resets_alone_do_not_fake_a_percent_total() {
        let report = report(
            Region::Cn,
            &json!({ "usage": {} }),
            Some(&json!({ "count": 4 })),
        );
        // 没有可识别主额度：totalLeft/wallets 省略，绝不补 0。
        assert!(report.get("totalLeft").is_none_or(Value::is_null));
        assert!(report.get("wallets").is_none_or(Value::is_null));
        // 只有重置券时仍展示一条重置券摘要与 source。
        assert_eq!(report["credits"].as_array().unwrap().len(), 1);
        assert_eq!(report["credits"][0]["name"], "重置券");
        assert_eq!(report["credits"][0]["remain"], 4.0);
        assert_eq!(report["credits"][0]["unit"], "张");
        assert_eq!(report["sources"].as_array().unwrap().len(), 1);
        assert_eq!(report["sources"][0]["id"], "resets");
        assert_eq!(report["sources"][0]["remaining"], 4.0);
        assert_eq!(report["sources"][0]["unit"], "张");
        assert_eq!(report["sources"][0]["label"], "重置券");
        assert_eq!(report["quotaSources"], report["sources"]);
    }

    #[test]
    fn global_region_uses_its_own_provider_id() {
        let report = report(Region::Global, &screenshot_status(), None);
        assert_eq!(report["provider"], "today-global");
        assert_eq!(report["quotaSources"][0]["provider"], "today-global");
        assert_eq!(report["sources"][0]["provider"], "today-global");
    }

    #[test]
    fn unknown_usage_is_not_faked_as_zero() {
        let report = report(Region::Cn, &json!({ "usage": {} }), None);
        assert!(report["credits"].as_array().unwrap().is_empty());
        assert!(report.get("totalLeft").is_none_or(Value::is_null));
        assert!(report.get("wallets").is_none_or(Value::is_null));
        assert!(report.get("resets").is_none_or(Value::is_null));
        assert!(report["quotaSources"].as_array().unwrap().is_empty());
        assert!(report["sources"].as_array().unwrap().is_empty());
        assert_eq!(report["plan"]["title"], "");
    }
}
