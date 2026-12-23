//! 双站常量。所有域名、请求头与登录方式只从这里取，业务代码不得硬编码域名。

use agent2api_wasm_sdk::{json, Value};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Region {
    Cn,
    Global,
}

// 官方 Windows PC 桌面客户端标识（解包官方安装包 v1.31.1 核对）：
// Electron 主进程拦截器对 API 请求强制设置 X-App-Version=1.31.1、X-Client-Platform=windows-client，
// UA 由 createDesktopUserAgent 拼接（Chrome 内核 + TodayDesktop/<版本> + TodayPlatform/Windows）。
pub const APP_VERSION: &str = "1.31.1";
pub const CLIENT_PLATFORM: &str = "windows-client";
pub const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/150.0.7871.250 Safari/537.36 TodayDesktop/1.31.1 TodayPlatform/Windows";
/// 官方桌面端页面所在的本地回环 origin（CDP 抓包实测 Origin/Referer 原值，非外网网页域名）。
pub const DESKTOP_ORIGIN: &str = "http://today-desktop.localhost";
pub const DESKTOP_REFERER: &str = "http://today-desktop.localhost/";

/// 与线上官方 Web 客户端对齐的能力声明（含 `pricing.model_options.v2`）。
/// 未声明 `pricing.model_options.v2` 时，`/v1/pricing/status` 只回 v1 兼容占位
/// （`options` 常为 `null`），且部分模型/定价接口会按旧客户端策略拒绝请求。
pub const CLIENT_CAPABILITIES: &str = "chat.automation_card.v1,chat.brief_card.v1,chat.browser.v1,chat.external_app_card.v3,chat.connector_automation_card.v1,chat.connector_auth_card.v1,chat.follow_up_recommendations.v1,chat.qa_single_select.immediate.v1,chat.qa_cardflow_single.v1,chat.message_actions.v1,chat.message_reactions.unicode.v1,chat.phone_call.v1,chat.typing_activity.v1,chat.vault_form.v1,chat.vault_form.v2,chat.vault_form.credential.v1,chat.vault_form.generic.v1,connectors.account_management.v1,phone_call.live.v1,phone_call.timeline.v1,pricing.cn_alipay_monthly_upgrade.v1,pricing.cn_usage_locked_recovery.v1,pricing.model_options.v2,pricing.pro_plus.v1,pricing.usage_breakdown_tags.v1,ideas.connector_guidance.v1,settings.connect_agents.v1";

/// `/v1/model-services/*` 端点附带的能力声明（必须含 `pricing.model_options.v2`）。
pub const MODEL_SERVICES_CAPABILITIES: &str = CLIENT_CAPABILITIES;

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

    /// 是否使用 `/v1/model-services/*` 目录与切档。
    /// 国际站此前报 503 是因为请求头未声明 `pricing.model_options.v2`；
    /// 补齐网页版能力声明与 Origin/Referer 后，`/v1/model-services/catalog`
    /// 和 `/v1/model-services/selection` 在国际站可用，失败时仍会回退 pricing。
    pub fn model_services_supported(self) -> bool {
        true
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
    fn model_services_supported_for_both_sites() {
        assert!(Region::Cn.model_services_supported());
        assert!(Region::Global.model_services_supported());
        assert!(CLIENT_CAPABILITIES.contains("pricing.model_options.v2"));
        assert!(MODEL_SERVICES_CAPABILITIES.contains("pricing.model_options.v2"));
    }

    #[test]
    fn user_agent_and_platform_match_official_pc_desktop() {
        assert_eq!(APP_VERSION, "1.31.1");
        assert_eq!(CLIENT_PLATFORM, "windows-client");
        assert_eq!(DESKTOP_ORIGIN, "http://today-desktop.localhost");
        assert_eq!(DESKTOP_REFERER, "http://today-desktop.localhost/");
        assert_eq!(CLIENT_CAPABILITIES, MODEL_SERVICES_CAPABILITIES);
        assert_eq!(CLIENT_CAPABILITIES.split(',').count(), 27);
        assert_eq!(
            USER_AGENT,
            format!(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/150.0.7871.250 Safari/537.36 TodayDesktop/{APP_VERSION} TodayPlatform/Windows"
            )
        );
    }
}
