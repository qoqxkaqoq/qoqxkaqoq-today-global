//! 双站常量。所有域名、请求头与登录方式只从这里取，业务代码不得硬编码域名。

use agent2api_wasm_sdk::{json, Value};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Region {
    Cn,
    Global,
}

pub const APP_VERSION: &str = "2.0.0";
pub const CLIENT_PLATFORM: &str = "web";
pub const USER_AGENT: &str = "TodayDesktop/1.24.0 (web)";

/// 与官方 Web 客户端对齐的基础能力声明；不含 `pricing.model_options.v2`，
/// 以便 `/v1/pricing/status` 继续返回 v1 兼容目录作为兜底。
pub const CLIENT_CAPABILITIES: &str = "chat.automation_card.v1,chat.brief_card.v1,chat.browser.v1,chat.connector_automation_card.v1,chat.connector_auth_card.v1,chat.follow_up_recommendations.v1,chat.qa_single_select.immediate.v1,chat.qa_cardflow_single.v1,chat.message_reactions.unicode.v1,connectors.account_management.v1,pricing.cn_usage_locked_recovery.v1";

/// `/v1/model-services/*` 端点附带的能力声明。
pub const MODEL_SERVICES_CAPABILITIES: &str = "chat.automation_card.v1,chat.brief_card.v1,chat.browser.v1,chat.connector_automation_card.v1,chat.connector_auth_card.v1,chat.follow_up_recommendations.v1,chat.qa_single_select.immediate.v1,chat.qa_cardflow_single.v1,chat.message_reactions.unicode.v1,connectors.account_management.v1,pricing.cn_usage_locked_recovery.v1,pricing.model_options.v2";

impl Region {
    pub fn id(self) -> &'static str {
        match self {
            Self::Cn => "today",
            Self::Global => "today-global",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Cn => "Today AI（国内站）",
            Self::Global => "Today AI（国际站）",
        }
    }

    pub fn short(self) -> &'static str {
        match self {
            Self::Cn => "国内站",
            Self::Global => "国际站",
        }
    }

    pub fn order(self) -> u64 {
        match self {
            Self::Cn => 41,
            Self::Global => 42,
        }
    }

    pub fn api_base(self) -> &'static str {
        match self {
            Self::Cn => "https://api.todayai.cn",
            Self::Global => "https://api.today.ai",
        }
    }

    pub fn web_base(self) -> &'static str {
        match self {
            Self::Cn => "https://todayai.cn",
            Self::Global => "https://today.ai",
        }
    }

    pub fn auth_base(self) -> &'static str {
        match self {
            Self::Cn => "https://auth.todayai.cn",
            Self::Global => "https://auth.today.ai",
        }
    }

    pub fn audience(self) -> &'static str {
        match self {
            Self::Cn => "https://api.todayai.cn",
            Self::Global => "https://api.today.ai",
        }
    }

    pub fn origins(self) -> [&'static str; 3] {
        match self {
            Self::Cn => [
                "https://api.todayai.cn",
                "https://auth.todayai.cn",
                "https://todayai.cn",
            ],
            Self::Global => [
                "https://api.today.ai",
                "https://auth.today.ai",
                "https://today.ai",
            ],
        }
    }

    /// Cookie 换 Bearer 的尝试顺序：国内站 web → auth，国际站 auth → web。
    pub fn token_urls(self) -> [String; 2] {
        let web = format!("{}/api/token", self.web_base());
        let auth = format!("{}/api/token", self.auth_base());
        match self {
            Self::Cn => [web, auth],
            Self::Global => [auth, web],
        }
    }

    pub fn accept_language(self) -> &'static str {
        match self {
            Self::Cn => "zh-CN,zh;q=0.9,en;q=0.8",
            Self::Global => "en-US,en;q=0.9",
        }
    }

    pub fn timezone(self) -> &'static str {
        match self {
            Self::Cn => "Asia/Shanghai",
            Self::Global => "UTC",
        }
    }

    /// 国内站手机验证码；国际站邮箱验证码。
    pub fn login_kind(self) -> &'static str {
        match self {
            Self::Cn => "sms",
            Self::Global => "email",
        }
    }

    /// 是否使用 `/v1/model-services/*` 目录。国际站网页端只带
    /// `/v1/pricing/*` 档位，`/v1/model-services/*` 目前会返回 503
    /// “Model services are temporarily unavailable”，因此国际站直连 pricing。
    pub fn model_services_supported(self) -> bool {
        matches!(self, Self::Cn)
    }

    /// 是否有设备注册端点（`/registry/devices`）。国际站网页端没有该端点，
    /// `x-device-id` 用本地稳定 id 即可。
    pub fn device_registry_supported(self) -> bool {
        matches!(self, Self::Cn)
    }

    pub fn api(&self, path: &str) -> String {
        format!("{}{path}", self.api_base())
    }

    pub fn auth(&self, path: &str) -> String {
        format!("{}{path}", self.auth_base())
    }

    /// 未登录或拉目录失败时的静态兜底：指向账号当前档位，不伪造具体模型名。
    /// 纯函数，上下文取默认声明值；运行时用 [`Self::fallback_model_with_context`]。
    pub fn fallback_model(self) -> Value {
        self.fallback_model_with_context(crate::config::DEFAULT_CONTEXT_WINDOW)
    }

    pub fn fallback_model_with_context(self, context_window: i64) -> Value {
        json!({
            "id": "today",
            "name": format!("{}（账号当前档位）", self.label()),
            "optionId": "",
            "providerId": "",
            "supportsToolCall": true,
            "supportsReasoning": true,
            "supportsImages": false,
            "maxInputTokens": context_window,
            "maxOutputTokens": crate::config::DEFAULT_MAX_OUTPUT_TOKENS,
            "disabled": false
        })
    }

    pub fn fallback_models(self) -> Vec<Value> {
        vec![self.fallback_model()]
    }

    pub fn fallback_models_with_context(self, context_window: i64) -> Vec<Value> {
        vec![self.fallback_model_with_context(context_window)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_order_differs_between_sites() {
        let cn = Region::Cn.token_urls();
        assert_eq!(cn[0], "https://todayai.cn/api/token");
        assert_eq!(cn[1], "https://auth.todayai.cn/api/token");
        let global = Region::Global.token_urls();
        assert_eq!(global[0], "https://auth.today.ai/api/token");
        assert_eq!(global[1], "https://today.ai/api/token");
    }

    #[test]
    fn every_token_url_stays_inside_the_declared_origins() {
        for region in [Region::Cn, Region::Global] {
            for url in region.token_urls() {
                assert!(
                    region
                        .origins()
                        .iter()
                        .any(|origin| url.starts_with(&format!("{origin}/"))),
                    "{url}"
                );
            }
        }
    }

    #[test]
    fn fallback_model_is_the_account_tier_not_a_fake_model() {
        let model = Region::Cn.fallback_model();
        assert_eq!(model["id"], "today");
        assert_eq!(model["optionId"], "");
        assert_eq!(model["supportsImages"], false);
    }

    #[test]
    fn model_services_and_device_registry_are_cn_only() {
        assert!(Region::Cn.model_services_supported());
        assert!(!Region::Global.model_services_supported());
        assert!(Region::Cn.device_registry_supported());
        assert!(!Region::Global.device_registry_supported());
    }
}
