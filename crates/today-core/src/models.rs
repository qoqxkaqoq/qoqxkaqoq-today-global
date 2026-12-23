//! 模型目录：优先 v2 model-services，空或不可用时回退 v1 pricing/status。
//! 目录缓存是全局的（固定 SDK rev 没有账号级目录辅助），多账号共用清单。

use std::collections::HashSet;

use agent2api_wasm_sdk::{
    self as sdk, json,
    state::{self, Scope},
    Error, Result, Value,
};

use crate::{
    account,
    config::{Config, DEFAULT_CONTEXT_WINDOW, DEFAULT_MAX_OUTPUT_TOKENS},
    errors, http, util, Region,
};

const TTL_MS: i64 = 10 * 60_000;
const SELECTION_TTL_MS: i64 = 7 * 24 * 3_600_000;

fn selection_key(region: Region) -> String {
    format!("today-selection:{}", region.id())
}

fn device_key(region: Region) -> String {
    format!("today-device:{}", region.id())
}

/// `model.glm-5.4` → `glm-5.4`。
pub fn slug(option_id: &str) -> String {
    let trimmed = option_id.trim();
    match trimmed.find('.') {
        Some(index) if index > 0 => trimmed[index + 1..].to_string(),
        _ => trimmed.to_string(),
    }
}

/// 兼容 `{success, data}` 包裹与直接返回 data 两种形状。
fn unwrap_data(payload: &Value) -> Value {
    if payload["data"].is_object() {
        payload["data"].clone()
    } else {
        payload.clone()
    }
}

/// 构造单个模型行：`maxInputTokens` 取统一声明的上下文，`maxOutputTokens` 保留原值。
fn row(
    id: &str,
    name: &str,
    option_id: &str,
    provider_id: &str,
    disabled: bool,
    context_window: i64,
) -> Value {
    json!({
        "id": id, "name": name, "optionId": option_id, "providerId": provider_id,
        "supportsToolCall": true, "supportsReasoning": true, "supportsImages": false,
        "maxInputTokens": context_window, "maxOutputTokens": DEFAULT_MAX_OUTPUT_TOKENS,
        "disabled": disabled
    })
}

/// 纯 helper：把统一 `contextWindow` 应用到单个模型行，输出上限保持不变。
fn apply_context(model: &mut Value, context_window: i64) {
    if model.is_object() {
        model["maxInputTokens"] = json!(context_window);
    }
}

/// 纯 helper：把统一 `contextWindow` 应用到 `{ models: [...] }` 列表。
fn with_context(mut list: Value, context_window: i64) -> Value {
    if list.is_object() {
        if let Some(models) = list["models"].as_array_mut() {
            for model in models {
                apply_context(model, context_window);
            }
        }
    }
    list
}

/// 纯 helper：把 `context_window` 应用到解析结果的全部模型行。
fn catalog_with_context(catalog: Catalog, context_window: i64) -> Catalog {
    if context_window == DEFAULT_CONTEXT_WINDOW {
        return catalog;
    }
    Catalog {
        models: catalog
            .models
            .into_iter()
            .map(|mut model| {
                apply_context(&mut model, context_window);
                model
            })
            .collect(),
        ..catalog
    }
}

fn clean(raw: &str) -> String {
    raw.trim().chars().take(256).collect()
}

pub struct Catalog {
    pub models: Vec<Value>,
    pub selected: String,
    pub source: &'static str,
}

/// v2 目录：`/v1/model-services/catalog` + `/selection` + 自定义模型配置。
/// 纯解析，上下文取默认声明值；运行时由 [`catalog_with_context`] 覆盖。
pub fn from_model_services(
    catalog: &Value,
    selection: &Value,
    custom: &[Value],
) -> Option<Catalog> {
    let data = unwrap_data(catalog);
    let sel = unwrap_data(selection);
    let context_window = DEFAULT_CONTEXT_WINDOW;
    let official = data["official"]["items"].as_array()?;
    let mut selected = clean(sel["selection"]["optionId"].as_str().unwrap_or(""));
    let mut models: Vec<Value> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut seen_options: HashSet<String> = HashSet::new();
    for item in official {
        let option_id = clean(
            item["optionId"]
                .as_str()
                .or_else(|| item["id"].as_str())
                .unwrap_or(""),
        );
        // 官方目录只收 `model.*` 档位，忽略 `mode.fast` 等非模型选项。
        if !option_id.starts_with("model.") || !seen_options.insert(option_id.clone()) {
            continue;
        }
        let id = slug(&option_id);
        if id.is_empty() || !seen_ids.insert(id.clone()) {
            continue;
        }
        let title = clean(
            item["name"]
                .as_str()
                .or_else(|| item["display"]["title"].as_str())
                .unwrap_or(""),
        );
        let tags = item["tags"]
            .as_array()
            .map(|tags| {
                tags.iter()
                    .filter_map(|tag| tag["text"].as_str())
                    .map(clean)
                    .filter(|tag| !tag.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · ")
            })
            .unwrap_or_default();
        let name = if title.is_empty() {
            id.clone()
        } else if tags.is_empty() {
            title
        } else {
            format!("{title}（{tags}）")
        };
        models.push(row(
            &id,
            &name,
            &option_id,
            "",
            item["disabled"] == true,
            context_window,
        ));
    }
    for config in custom {
        let provider_id = clean(config["provider"]["providerId"].as_str().unwrap_or(""));
        let provider_name = clean(config["provider"]["name"].as_str().unwrap_or(""));
        let Some(list) = config["models"].as_array() else {
            continue;
        };
        for model in list {
            let option_id = clean(model["optionId"].as_str().unwrap_or(""));
            if option_id.is_empty() || !seen_options.insert(option_id.clone()) {
                continue;
            }
            let model_id = clean(model["modelId"].as_str().unwrap_or(""));
            let mut id = if model_id.is_empty() {
                slug(&option_id)
            } else {
                model_id
            };
            if id.is_empty() || !seen_ids.insert(id.clone()) {
                id = slug(&option_id);
                if id.is_empty() || !seen_ids.insert(id.clone()) {
                    continue;
                }
            }
            if model["isSelected"] == true && selected.is_empty() {
                selected = option_id.clone();
            }
            let title = clean(model["name"].as_str().unwrap_or(&id));
            let name = if provider_name.is_empty() {
                title
            } else {
                format!("{title}（{provider_name}）")
            };
            models.push(row(
                &id,
                &name,
                &option_id,
                &provider_id,
                false,
                context_window,
            ));
        }
    }
    if models.is_empty() {
        return None;
    }
    if selected.is_empty() {
        if let Some(first) = models.iter().find(|model| model["disabled"] != true) {
            selected = first["optionId"].as_str().unwrap_or("").to_string();
        }
    }
    Some(Catalog {
        models,
        selected,
        source: "model-services",
    })
}

/// 同 [`from_model_services`]，但用运行时声明的 `context_window` 覆盖全部模型行。
fn from_model_services_with_context(
    catalog: &Value,
    selection: &Value,
    custom: &[Value],
    context_window: i64,
) -> Option<Catalog> {
    from_model_services(catalog, selection, custom)
        .map(|catalog| catalog_with_context(catalog, context_window))
}

/// v1 兜底：`/v1/pricing/status` 的 `modelOptions`（国际站 `options` 可能为 null）。
/// 纯解析，上下文统一取默认声明值；运行时再由 [`from_status_with_context`] 覆盖。
#[cfg(test)]
pub fn from_status(payload: &Value) -> Option<Catalog> {
    from_status_with_context(payload, DEFAULT_CONTEXT_WINDOW)
}

fn from_status_with_context(payload: &Value, context_window: i64) -> Option<Catalog> {
    // 既接受整份 pricing/status（`modelOptions` 在里面），也直接接受 modelOptions。
    let options = if payload["modelOptions"].is_object() {
        &payload["modelOptions"]
    } else {
        payload
    };
    if !options.is_object() {
        return None;
    }
    let selected = clean(options["selectedOptionId"].as_str().unwrap_or(""));
    let mut models: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let raw_list = options["options"]
        .as_array()
        .or_else(|| options["availableOptions"].as_array());
    if let Some(list) = raw_list {
        for option in list {
            let option_id = clean(
                option["id"]
                    .as_str()
                    .or_else(|| option["optionId"].as_str())
                    .unwrap_or(""),
            );
            let id = slug(&option_id);
            if id.is_empty() || option_id.is_empty() || !seen.insert(id.clone()) {
                continue;
            }
            let title = clean(option["display"]["title"].as_str().unwrap_or(""));
            let subtitle = clean(option["display"]["subtitle"].as_str().unwrap_or(""));
            let name = match (title.is_empty(), subtitle.is_empty()) {
                (true, _) => id.clone(),
                (false, true) => format!("{title}（{id}）"),
                (false, false) => format!("{title}（{subtitle}）"),
            };
            models.push(row(
                &id,
                &name,
                &option_id,
                "",
                option["disabled"] == true,
                context_window,
            ));
        }
    }
    if models.is_empty() && !selected.is_empty() {
        let id = slug(&selected);
        if !id.is_empty() && seen.insert(id.clone()) {
            let title = clean(options["display"]["title"].as_str().unwrap_or(""));
            let name = if title.is_empty() || title.eq_ignore_ascii_case("model") {
                id.clone()
            } else {
                format!("{title} ({id})")
            };
            models.push(row(&id, &name, &selected, "", false, context_window));
        }
    }
    if models.is_empty() {
        return None;
    }
    Some(Catalog {
        models,
        selected,
        source: "pricing",
    })
}

fn remember(region: Region, catalog: &Catalog) -> Result<()> {
    let snapshot = state::get(Scope::Account, &selection_key(region), 1)?;
    if !snapshot.compatible {
        return Err(Error::http(
            409,
            "Today AI 模型目录状态格式不兼容，请重新刷新",
        ));
    }
    let value = json!({
        "selected": catalog.selected, "source": catalog.source,
        "fetchedAt": sdk::now(), "region": region.id()
    });
    state::compare_exchange(
        Scope::Account,
        &selection_key(region),
        1,
        snapshot.revision,
        value,
        SELECTION_TTL_MS,
    )?;
    Ok(())
}

fn remembered(region: Region) -> Value {
    state::get(Scope::Account, &selection_key(region), 1)
        .map(|snapshot| snapshot.value)
        .unwrap_or(Value::Null)
}

pub fn selected(region: Region) -> (String, &'static str) {
    let saved = remembered(region);
    let source = if region == Region::Global {
        // 国际站统一走 model-services 档位，忽略历史缓存里的 pricing 标记。
        "model-services"
    } else if region.model_services_supported() {
        match saved["source"].as_str() {
            Some("pricing") => "pricing",
            _ => "model-services",
        }
    } else {
        "pricing"
    };
    (saved["selected"].as_str().unwrap_or("").to_string(), source)
}

/// 注册过的设备 id 缓存在账号状态里；缺失或站点不符时重新注册。
pub fn device(region: Region, token: &str) -> Result<String> {
    let record = account::current(region)?;
    let fallback = util::text(&record["secret"], &["device_id"]);
    let saved = state::get(Scope::Account, &device_key(region), 1)
        .map(|snapshot| snapshot.value)
        .unwrap_or(Value::Null);
    if saved["region"].as_str() == Some(region.id()) {
        if let Some(id) = saved["id"].as_str().filter(|id| !id.is_empty()) {
            return Ok(id.to_string());
        }
    }
    let machine = if fallback.is_empty() {
        util::device_id(region.id())
    } else {
        fallback
    };
    // 国际站没有 `/registry/devices`：`x-device-id` 只需稳定，本地生成即可，
    // 避免每次对话都白发一个必然 404 的注册请求。
    if !region.device_registry_supported() {
        return Ok(machine);
    }
    match http::register_device(region, token, &machine) {
        Ok(id) => {
            let snapshot = state::get(Scope::Account, &device_key(region), 1)?;
            if snapshot.compatible {
                let _ = state::compare_exchange(
                    Scope::Account,
                    &device_key(region),
                    1,
                    snapshot.revision,
                    json!({ "id": id, "region": region.id() }),
                    0,
                );
            }
            Ok(id)
        }
        // 注册失败时保留机器 id，轮询与发送仍可兜底。
        Err(_) => Ok(machine),
    }
}

fn load_with_context(
    region: Region,
    token: &str,
    device: &str,
    context_window: i64,
) -> Result<Catalog> {
    let from_pricing = || -> Result<Catalog> {
        let options = http::pricing_model_options(region, token, device)?;
        from_status_with_context(&options, context_window).ok_or_else(|| {
            Error::http(502, "Today AI 模型目录为空").with_code("protocol_error")
        })
    };
    // model-services 优先（请求头含 pricing.model_options.v2）；国际站若仍不可用则回退 pricing。
    if !region.model_services_supported() {
        return from_pricing();
    }
    let custom = http::custom_model_configs(region, token, device).unwrap_or_default();
    let v2 = http::model_services_catalog(region, token, device).map(|catalog| {
        let selection =
            http::model_services_selection(region, token, device).unwrap_or(Value::Null);
        from_model_services_with_context(&catalog, &selection, &custom, context_window)
    });
    match v2 {
        Ok(Some(catalog)) => Ok(catalog),
        Ok(None) => from_pricing(),
        Err(error) if errors::is_auth_failure(&error) => Err(error),
        Err(error) if errors::host_failure(&error) => Err(error),
        Err(_) => from_pricing(),
    }
}

fn outcome(mut list: Value, refreshed: bool, message: Option<String>) -> Value {
    list["refreshed"] = json!(refreshed);
    list["count"] = json!(list["models"].as_array().map(Vec::len).unwrap_or(0));
    if let Some(message) = message {
        list["message"] = json!(message);
    }
    list
}

fn fallback_list_with_context(region: Region, context_window: i64) -> Value {
    json!({
        "models": region.fallback_models_with_context(context_window),
        "meta": { "remote": false, "refreshed_at": 0, "region": region.id() }
    })
}

/// 宿主缓存按 region 隔离：另一站点的缓存不能当成本站目录。
pub fn cached(region: Region) -> Result<Value> {
    let context_window = Config::context_window()?;
    cached_with_context(region, context_window)
}

fn cached_with_context(region: Region, context_window: i64) -> Result<Value> {
    let cached = sdk::catalog::cached()?;
    if cached["models"]
        .as_array()
        .is_some_and(|models| !models.is_empty())
        && cached["meta"].is_object()
        && (cached["meta"]["region"].is_null() || cached["meta"]["region"] == region.id())
    {
        return Ok(with_context(cached, context_window));
    }
    Ok(fallback_list_with_context(region, context_window))
}

pub fn refresh(region: Region, params: &Value) -> Result<Value> {
    let context_window = Config::context_window()?;
    refresh_with_context(region, params, context_window)
}

fn refresh_with_context(region: Region, params: &Value, context_window: i64) -> Result<Value> {
    let previous = cached_with_context(region, context_window)?;
    if !params["force"].as_bool().unwrap_or(false) {
        let age = sdk::now().saturating_sub(previous["meta"]["refreshed_at"].as_i64().unwrap_or(0));
        if previous["meta"]["remote"] == true
            && previous["meta"]["region"] == region.id()
            && (0..TTL_MS).contains(&age)
        {
            return Ok(outcome(previous, false, None));
        }
    }
    let token = match account::token(region, false) {
        Ok(token) => token,
        Err(error) => {
            return Ok(outcome(
                previous,
                false,
                Some(format!(
                    "添加 Today AI 账号后可刷新在线模型目录：{}",
                    error.message
                )),
            ))
        }
    };
    let device = device(region, &token)?;
    match load_with_context(region, &token, &device, context_window) {
        Ok(catalog) => {
            remember(region, &catalog)?;
            let mut list = sdk::catalog::refreshed(catalog.models);
            list["meta"]["region"] = json!(region.id());
            Ok(outcome(with_context(list, context_window), true, None))
        }
        Err(mut error) => {
            errors::redact(&mut error, &[&token]);
            Ok(outcome(
                previous,
                false,
                Some(format!(
                    "Today AI 在线目录刷新失败，已保留当前清单：{}",
                    error.message
                )),
            ))
        }
    }
}

pub fn current(region: Region) -> Result<Value> {
    let context_window = Config::context_window()?;
    current_with_context(region, context_window)
}

fn current_with_context(region: Region, context_window: i64) -> Result<Value> {
    let cached = cached_with_context(region, context_window)?;
    if cached["meta"]["remote"] == true {
        return Ok(cached);
    }
    let token = account::token(region, false)?;
    let device = device(region, &token)?;
    let catalog = load_with_context(region, &token, &device, context_window)?;
    remember(region, &catalog)?;
    Ok(with_context(
        sdk::catalog::refreshed(catalog.models),
        context_window,
    ))
}

/// 解析请求里的模型：slug / 原始 optionId / 带前缀（`today/glm-5.4`）/ `default`、`balanced`、`auto`。
pub fn resolve(models: &[Value], selected: &str, requested: &str) -> Option<Value> {
    let raw = requested.trim();
    let bare = raw.rsplit('/').next().unwrap_or(raw).to_ascii_lowercase();
    if matches!(bare.as_str(), "default" | "balanced" | "auto" | "today") {
        if !selected.is_empty() {
            if let Some(model) = models
                .iter()
                .find(|model| model["optionId"].as_str() == Some(selected))
            {
                return Some(model.clone());
            }
        }
        return models
            .iter()
            .find(|model| model["disabled"] != true)
            .cloned();
    }
    if let Some(model) = models.iter().find(|model| {
        model["id"]
            .as_str()
            .is_some_and(|id| id.eq_ignore_ascii_case(&bare))
            || model["optionId"]
                .as_str()
                .is_some_and(|id| id.eq_ignore_ascii_case(&bare))
    }) {
        return Some(model.clone());
    }
    if raw.starts_with("model.") || raw.starts_with("custom.") || raw.starts_with("mode.") {
        return Some(row(&slug(raw), raw, raw, "", false, DEFAULT_CONTEXT_WINDOW));
    }
    None
}

/// 切档：获取账号锁后执行。调用方若需把「切档 + 发消息入队」放进同一把锁，
/// 请自行获取 `AccountLock` 并调用 [`select_locked`]，避免重入死锁。
pub fn select(
    region: Region,
    token: &str,
    device: &str,
    model: &Value,
    source: &str,
) -> Result<()> {
    let _lock = sdk::AccountLock::acquire()?;
    select_locked(region, token, device, model, source)
}

/// 已在账号锁内执行的切档。
///
/// 国际站策略（实测上游确认）：
/// - 切档前用 `GET /v1/model-services/selection` 核对上游**真实选中**档位，而非盲信本地缓存；
///   只有上游当前已等于目标 optionId 才跳过 PUT。
/// - 切档走 `PUT /v1/model-services/selection`，绝不回退免费账号必 403 的 `pricing/model-option`。
/// - 切档失败或复核不一致直接报错返回，绝不静默用默认模型（如 DeepSeek）冒充目标模型回答。
fn cache_selected(region: Region, option_id: &str, source: &str) {
    let mut value = remembered(region);
    if !value.is_object() {
        value = json!({});
    }
    value["selected"] = json!(option_id);
    value["source"] = json!(source);
    value["region"] = json!(region.id());
    value["fetchedAt"] = json!(sdk::now());
    if let Ok(snapshot) = state::get(Scope::Account, &selection_key(region), 1) {
        let _ = state::compare_exchange(
            Scope::Account,
            &selection_key(region),
            1,
            snapshot.revision,
            value,
            SELECTION_TTL_MS,
        );
    }
}

pub fn select_locked(
    region: Region,
    token: &str,
    device: &str,
    model: &Value,
    source: &str,
) -> Result<()> {
    let option_id = model["optionId"].as_str().unwrap_or("").trim().to_string();
    let provider_id = model["providerId"].as_str().unwrap_or("").trim().to_string();
    if option_id.is_empty() {
        return Ok(());
    }

    if region == Region::Global {
        match http::current_model_services_option(region, token, device) {
            Ok(Some(current)) if current == option_id => {
                cache_selected(region, &option_id, "model-services");
                return Ok(());
            }
            Ok(_) => {}
            Err(error) if errors::is_auth_failure(&error) || errors::host_failure(&error) => {
                return Err(error);
            }
            Err(_) => {}
        }
        http::put_model_services_selection(region, token, device, &option_id, &provider_id)
            .map_err(|error| {
                if error.status.is_some() {
                    Error::http(
                        error.status.unwrap_or(502),
                        format!("切换国际站模型档位到 {option_id} 被拒绝或失败：{}", error.message),
                    )
                    .with_code(error.code.unwrap_or_else(|| "model_select_failed".to_string()))
                } else {
                    error
                }
            })?;
        // PUT 后复核一次上游真实选中项，确保档位确实切过去了再发消息。
        if let Ok(Some(current)) = http::current_model_services_option(region, token, device) {
            if current != option_id {
                return Err(
                    Error::http(502, format!("切档未生效：期望 {option_id}，上游仍为 {current}"))
                        .with_code("option_mismatch"),
                );
            }
        }
        cache_selected(region, &option_id, "model-services");
        return Ok(());
    }

    // 国内站保持原有切档与尽力而为策略不变。
    let (selected_id, _) = selected(region);
    if selected_id == option_id {
        return Ok(());
    }
    let result = if source == "pricing" || !region.model_services_supported() {
        if provider_id.is_empty() {
            http::put_model_option(region, token, device, &option_id).or_else(|error| {
                fallback_status(error, &|| {
                    http::put_model_services_selection(region, token, device, &option_id, &provider_id)
                })
            })
        } else {
            // pricing 档位不接受自定义 provider：跳过切换，沿用账号当前档位。
            Ok(())
        }
    } else {
        http::put_model_services_selection(region, token, device, &option_id, &provider_id).or_else(
            |error| {
                fallback_status(error, &|| {
                    http::put_model_option(region, token, device, &option_id)
                })
            },
        )
    };
    if let Err(error) = result {
        if errors::is_auth_failure(&error) || errors::host_failure(&error) {
            return Err(error);
        }
        return Ok(());
    }
    let mut value = remembered(region);
    if !value.is_object() {
        value = json!({});
    }
    value["selected"] = json!(option_id);
    value["source"] = json!(source);
    value["region"] = json!(region.id());
    if let Ok(snapshot) = state::get(Scope::Account, &selection_key(region), 1) {
        let _ = state::compare_exchange(
            Scope::Account,
            &selection_key(region),
            1,
            snapshot.revision,
            value,
            SELECTION_TTL_MS,
        );
    }
    Ok(())
}

fn fallback_status(error: Error, retry: &dyn Fn() -> Result<()>) -> Result<()> {
    if matches!(error.status, Some(400 | 404 | 405 | 422 | 501)) {
        retry()
    } else {
        Err(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog_payload() -> Value {
        json!({"data":{"official":{"items":[
            {"optionId":"model.glm-5.4","name":"GLM-5.4","tags":[{"text":"旗舰"}]},
            {"optionId":"model.glm-5.4","name":"重复"},
            {"optionId":"model.glm-4.6","name":"GLM-4.6","disabled":true}
        ]}}})
    }

    #[test]
    fn official_models_are_deduplicated_and_slugged() {
        let catalog = from_model_services(&catalog_payload(), &json!({}), &[]).unwrap();
        assert_eq!(catalog.models.len(), 2);
        assert_eq!(catalog.models[0]["id"], "glm-5.4");
        assert_eq!(catalog.models[0]["optionId"], "model.glm-5.4");
        assert!(catalog.models[0]["name"].as_str().unwrap().contains("旗舰"));
        assert_eq!(catalog.models[1]["disabled"], true);
        // 没有选中项时取第一个未禁用模型。
        assert_eq!(catalog.selected, "model.glm-5.4");
        assert_eq!(catalog.source, "model-services");
    }

    #[test]
    fn selection_and_custom_models_are_merged() {
        let selection = json!({"data":{"selection":{"optionId":"model.glm-4.6"}}});
        let custom = vec![
            json!({"provider":{"providerId":"openai","name":"OpenAI"},"models":[
                {"optionId":"custom.gpt","modelId":"gpt-x","name":"GPT X","isSelected":false}
            ]}),
        ];
        let catalog = from_model_services(&catalog_payload(), &selection, &custom).unwrap();
        assert_eq!(catalog.selected, "model.glm-4.6");
        assert_eq!(catalog.models[2]["id"], "gpt-x");
        assert_eq!(catalog.models[2]["providerId"], "openai");
        assert!(catalog.models[2]["name"]
            .as_str()
            .unwrap()
            .contains("OpenAI"));
    }

    #[test]
    fn v1_status_fallback_handles_null_options() {
        let status = json!({"modelOptions":{"selectedOptionId":"model.glm-5","options":null}});
        let catalog = from_status(&status).unwrap();
        assert_eq!(catalog.models.len(), 1);
        assert_eq!(catalog.models[0]["id"], "glm-5");
        assert_eq!(catalog.selected, "model.glm-5");
        assert_eq!(catalog.source, "pricing");
        assert!(from_status(&json!({"modelOptions":{"options":null}})).is_none());
        assert!(from_status(&json!({})).is_none());
        let status = json!({"modelOptions":{"selectedOptionId":"model.a","options":[
            {"id":"model.a","display":{"title":"A","subtitle":"fast"}},{"id":"model.a"}
        ]}});
        let catalog = from_status(&status).unwrap();
        assert_eq!(catalog.models.len(), 1);
        assert_eq!(catalog.models[0]["name"], "A（fast）");
    }

    #[test]
    fn v2_pricing_catalog_uses_the_selected_option_when_options_are_null() {
        // 国际站 schemaVersion 2：options 固定为 null，只能用 selectedOptionId。
        let status = json!({"schemaVersion":2,"selectedOptionId":"model.glm-5.3","options":null});
        let catalog = from_status(&status).unwrap();
        assert_eq!(catalog.source, "pricing");
        assert_eq!(catalog.models.len(), 1);
        assert_eq!(catalog.models[0]["optionId"], "model.glm-5.3");
        assert_eq!(catalog.selected, "model.glm-5.3");
        assert!(from_status(
            &json!({"schemaVersion":2,"selectedOptionId":null,"options":null})
        )
        .is_none());
    }

    #[test]
    fn resolve_accepts_slug_option_id_prefix_and_aliases() {
        let catalog = from_model_services(
            &catalog_payload(),
            &json!({"data":{"selection":{"optionId":"model.glm-4.6"}}}),
            &[],
        )
        .unwrap();
        let models = &catalog.models;
        assert_eq!(
            resolve(models, &catalog.selected, "glm-5.4").unwrap()["optionId"],
            "model.glm-5.4"
        );
        assert_eq!(
            resolve(models, &catalog.selected, "model.glm-5.4").unwrap()["id"],
            "glm-5.4"
        );
        assert_eq!(
            resolve(models, &catalog.selected, "today/glm-5.4").unwrap()["id"],
            "glm-5.4"
        );
        assert_eq!(
            resolve(models, &catalog.selected, "today-global/GLM-4.6").unwrap()["optionId"],
            "model.glm-4.6"
        );
        assert_eq!(
            resolve(models, &catalog.selected, "default").unwrap()["optionId"],
            "model.glm-4.6"
        );
        assert_eq!(
            resolve(models, &catalog.selected, "auto").unwrap()["optionId"],
            "model.glm-4.6"
        );
        assert_eq!(
            resolve(models, "", "balanced").unwrap()["optionId"],
            "model.glm-5.4"
        );
        assert!(resolve(models, &catalog.selected, "unknown-model").is_none());
        assert_eq!(
            resolve(models, "", "model.custom-x").unwrap()["optionId"],
            "model.custom-x"
        );
    }

    #[test]
    fn slug_strips_only_the_first_prefix() {
        assert_eq!(slug("model.glm-5.4"), "glm-5.4");
        assert_eq!(slug("custom.a.b"), "a.b");
        assert_eq!(slug("plain"), "plain");
        assert_eq!(slug(""), "");
    }

    #[test]
    fn default_parse_uses_the_declared_context_and_keeps_output() {
        let catalog = from_model_services(&catalog_payload(), &json!({}), &[]).unwrap();
        for model in &catalog.models {
            assert_eq!(model["maxInputTokens"], DEFAULT_CONTEXT_WINDOW);
            assert_eq!(model["maxOutputTokens"], DEFAULT_MAX_OUTPUT_TOKENS);
        }
        let catalog = from_status(
            &json!({"modelOptions":{"selectedOptionId":"model.glm-5.4","options":[
                {"id":"model.glm-5.4","display":{"title":"GLM-5.4"}}
            ]}}),
        )
        .unwrap();
        assert_eq!(catalog.models[0]["maxInputTokens"], DEFAULT_CONTEXT_WINDOW);
        assert_eq!(
            catalog.models[0]["maxOutputTokens"],
            DEFAULT_MAX_OUTPUT_TOKENS
        );
    }

    #[test]
    fn explicit_context_applies_to_v2_v1_and_custom_rows() {
        let custom = vec![json!({
            "provider":{"providerId":"openai","name":"OpenAI"},
            "models":[{"optionId":"custom.gpt","modelId":"gpt-x","name":"GPT X"}]
        })];
        let custom_context = 512_000;
        let v2 = from_model_services_with_context(
            &catalog_payload(),
            &json!({}),
            &custom,
            custom_context,
        )
        .unwrap();
        // 官方与自定义行都使用同一显式配置，输出上限保持不变。
        for model in &v2.models {
            assert_eq!(model["maxInputTokens"], custom_context);
            assert_eq!(model["maxOutputTokens"], DEFAULT_MAX_OUTPUT_TOKENS);
        }
        let v1 = from_status_with_context(
            &json!({"modelOptions":{"selectedOptionId":"model.glm-5.4","options":[
                {"id":"model.glm-5.4","display":{"title":"GLM-5.4"}},
                {"id":"model.minimax-m4","display":{"title":"MiniMax M4"}}
            ]}}),
            custom_context,
        )
        .unwrap();
        for model in &v1.models {
            assert_eq!(model["maxInputTokens"], custom_context);
            assert_eq!(model["maxOutputTokens"], DEFAULT_MAX_OUTPUT_TOKENS);
        }
        // 无官方条目、仅自定义模型时同样使用显式配置。
        let only_custom = from_model_services_with_context(
            &json!({"data":{"official":{"items":[]}}}),
            &json!({}),
            &custom,
            custom_context,
        )
        .unwrap();
        assert_eq!(only_custom.models.len(), 1);
        assert_eq!(only_custom.models[0]["maxInputTokens"], custom_context);
        assert_eq!(
            only_custom.models[0]["maxOutputTokens"],
            DEFAULT_MAX_OUTPUT_TOKENS
        );
    }

    #[test]
    fn with_context_rewrites_lists_but_not_output_limits() {
        let list = json!({
            "models": [
                json!({"id":"a","maxInputTokens":200_000,"maxOutputTokens":32_000}),
                json!({"id":"b","maxInputTokens":1_048_576,"maxOutputTokens":128_000})
            ],
            "meta": {"remote": false}
        });
        let updated = with_context(list, 300_000);
        let models = updated["models"].as_array().unwrap();
        assert_eq!(models[0]["maxInputTokens"], 300_000);
        assert_eq!(models[0]["maxOutputTokens"], 32_000);
        assert_eq!(models[1]["maxInputTokens"], 300_000);
        assert_eq!(models[1]["maxOutputTokens"], 128_000);
        assert_eq!(updated["meta"], json!({"remote": false}));
        // 非对象/无 models 的输入原样返回。
        assert_eq!(with_context(json!(null), 300_000), json!(null));
        assert_eq!(
            with_context(json!({"models": []}), 300_000),
            json!({"models": []})
        );
    }

    #[test]
    fn fallback_list_uses_the_supplied_context() {
        let list = fallback_list_with_context(Region::Cn, 400_000);
        assert_eq!(list["models"][0]["maxInputTokens"], 400_000);
        assert_eq!(
            list["models"][0]["maxOutputTokens"],
            DEFAULT_MAX_OUTPUT_TOKENS
        );
        assert_eq!(list["meta"]["remote"], false);
    }
}
