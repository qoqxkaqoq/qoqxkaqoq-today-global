//! 插件设置：Today 网页版目录不返回上下文大小，这里只声明宿主要展示的
//! 上下文窗口（`contextWindow`），不会改变 Today 服务端限制。
//!
//! 纯解析函数 [`parse_context_window`] 不访问宿主；只有 [`Config::load`] 调用
//! `settings.get`，便于单元测试在无 host 环境下运行。

use agent2api_wasm_sdk::{json, settings, Error, Result, Value};

use crate::Region;

/// 默认声明值：50 万 tokens。Today 官方目录不提供上下文大小，此处只用于
/// 声明展示与请求规划，不代表网页版实测值。
pub const DEFAULT_CONTEXT_WINDOW: i64 = 500_000;
/// 与默认上下文配套的输出上限；模型行统一保留该原值。
pub const DEFAULT_MAX_OUTPUT_TOKENS: i64 = 32_000;
pub const MIN_CONTEXT_WINDOW: i64 = 1;
/// 1048576 tokens 的声明上限；只约束宿主展示，不代表网页版实测值。
pub const MAX_CONTEXT_WINDOW: i64 = 1_048_576;

pub struct Config {
    pub context_window: i64,
}

fn translated(zh: &str, en: &str) -> Value {
    json!({ "zh-CN": zh, "zh-Hant": zh, "en": en })
}

pub fn schema(region: Region) -> Value {
    json!({
        "version": 1,
        "title": translated(region.label(), region.label()),
        "description": translated(
            "只影响 Agent2API 侧展示和请求规划的模型上下文声明，不会提高 Today 网页版的服务端上限。",
            "Changes only the model context Agent2API displays and plans with; it does not raise the Today web service limit."
        ),
        "runtime_overrides": false,
        "fields": [json!({
            "key": "contextWindow",
            "label": translated(
                "声明的模型上下文窗口（tokens）",
                "Declared model context window (tokens)"
            ),
            "description": translated(
                "Today Web 模型目录不返回实际上下文大小；此值仅声明给 Agent2API，不会提高 Today 服务端限制，需按网页版实测调整。",
                "The Today web catalog does not expose the real context size; this value is declared to Agent2API only, does not raise the Today server limit, and should be tuned against real web usage."
            ),
            "type": "number",
            "default": DEFAULT_CONTEXT_WINDOW,
            "minimum": MIN_CONTEXT_WINDOW,
            "maximum": MAX_CONTEXT_WINDOW
        })]
    })
}

/// 纯解析：Null / 空字符串回落默认值，整数或可解析的整数字符串按原值，
/// 非整数、0、负数与超过 `MAX_CONTEXT_WINDOW` 的值一律拒绝。
pub fn parse_context_window(value: &Value) -> Result<i64> {
    let parsed = match value {
        Value::Null => DEFAULT_CONTEXT_WINDOW,
        Value::Number(number) => number
            .as_i64()
            .ok_or_else(|| Error::http(400, "Today AI 模型上下文必须是整数 tokens"))?,
        Value::String(raw) if raw.trim().is_empty() => DEFAULT_CONTEXT_WINDOW,
        Value::String(raw) => raw
            .trim()
            .parse::<i64>()
            .map_err(|_| Error::http(400, "Today AI 模型上下文必须是整数 tokens"))?,
        _ => return Err(Error::http(400, "Today AI 模型上下文必须是整数 tokens")),
    };
    if !(MIN_CONTEXT_WINDOW..=MAX_CONTEXT_WINDOW).contains(&parsed) {
        return Err(Error::http(
            400,
            "Today AI 模型上下文超出有效范围（1–1048576 tokens）",
        ));
    }
    Ok(parsed)
}

impl Config {
    /// 运行时入口：唯一读取 `settings.get` 的位置。
    pub fn load() -> Result<Self> {
        let context_window = parse_context_window(&settings::get("contextWindow")?)?;
        Ok(Self { context_window })
    }

    pub fn context_window() -> Result<i64> {
        Ok(Self::load()?.context_window)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_and_blank_strings_use_the_default() {
        assert_eq!(
            parse_context_window(&Value::Null).unwrap(),
            DEFAULT_CONTEXT_WINDOW
        );
        assert_eq!(
            parse_context_window(&json!("")).unwrap(),
            DEFAULT_CONTEXT_WINDOW
        );
        assert_eq!(
            parse_context_window(&json!("   ")).unwrap(),
            DEFAULT_CONTEXT_WINDOW
        );
        assert_eq!(DEFAULT_CONTEXT_WINDOW, 500_000);
        assert_eq!(DEFAULT_MAX_OUTPUT_TOKENS, 32_000);
    }

    #[test]
    fn integers_and_numeric_strings_are_accepted() {
        assert_eq!(parse_context_window(&json!(500_000)).unwrap(), 500_000);
        assert_eq!(parse_context_window(&json!(1)).unwrap(), MIN_CONTEXT_WINDOW);
        assert_eq!(
            parse_context_window(&json!(1_048_576)).unwrap(),
            MAX_CONTEXT_WINDOW
        );
        assert_eq!(parse_context_window(&json!("300000")).unwrap(), 300_000);
        assert_eq!(parse_context_window(&json!(" 131072 ")).unwrap(), 131_072);
    }

    #[test]
    fn invalid_values_are_rejected() {
        for value in [
            json!(0),
            json!(-1),
            json!(1_048_577),
            json!(1.5),
            json!("abc"),
            json!("0"),
            json!("-5"),
            json!("1048577"),
            json!(true),
            json!([1]),
            json!({"v": 1}),
        ] {
            assert!(
                parse_context_window(&value).is_err(),
                "should reject {value}"
            );
        }
    }

    #[test]
    fn schema_declares_the_number_field_and_limits() {
        let schema = schema(Region::Cn);
        let field = &schema["fields"][0];
        assert_eq!(field["key"], "contextWindow");
        assert_eq!(field["type"], "number");
        assert_eq!(field["default"], 500_000);
        assert_eq!(field["minimum"], 1);
        assert_eq!(field["maximum"], 1_048_576);
        let description = field["description"]["zh-CN"].as_str().unwrap();
        assert!(description.contains("不返回实际上下文"));
        assert!(description.contains("不会提高 Today 服务端限制"));
        assert_eq!(schema["runtime_overrides"], false);
        assert_eq!(schema["title"]["zh-CN"], Region::Cn.label());
    }
}
