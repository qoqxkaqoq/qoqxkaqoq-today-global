//! 会话映射 + 消息追加 + HTTP 轮询流 + 工具文本模拟。
//! 工具模式下必须把完整客户端历史放进 prompt，并只在结束时解析工具调用。

use agent2api_wasm_sdk::{self as sdk, json, tool_bridge::ToolBridge, Error, Result, Value};

use crate::{account, errors, http, models, util, Region};

const POLL_INTERVAL_MS: u64 = 700;
const RETRY_INTERVAL_MS: u64 = 1_400;
const IDLE_TIMEOUT_MS: i64 = 90_000;
const CHAT_TIMEOUT_MS: i64 = 30 * 60_000;
const SESSION_TTL_MS: i64 = 7 * 24 * 3_600_000;
const MAX_PROMPT_BYTES: usize = 1_000_000;
const MAX_TOOL_PROMPT_BYTES: usize = 8 * 1024 * 1024;
const MAX_HISTORY_FAILURES: u8 = 5;
const ANSWER_PART_TYPES: [&str; 3] = ["turn", "text", "markdown"];

fn text_of(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(pieces) => pieces
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .concat(),
        _ => String::new(),
    }
}

/// canonical 消息 → `(正文, 思考)`。`content.presentation === "thinking"` 归思考。
pub fn text_of_message(message: &Value) -> (String, String) {
    let mut answer = String::new();
    let mut thinking = String::new();
    let Some(parts) = message["body"]["parts"].as_array() else {
        return (answer, thinking);
    };
    for part in parts {
        let content = &part["content"];
        if !content.is_object() {
            continue;
        }
        let chunk = text_of(&content["text"]);
        if chunk.is_empty() {
            continue;
        }
        if content["presentation"] == "thinking" {
            thinking.push_str(&chunk);
        } else if ANSWER_PART_TYPES
            .iter()
            .any(|kind| part["messageType"] == *kind)
        {
            answer.push_str(&chunk);
        }
    }
    (answer, thinking)
}

/// 整条快照差分：`next` 比 `prev` 长则返回尾段。
pub fn delta_of(previous: &str, next: &str) -> Option<String> {
    if next.chars().count() <= previous.chars().count() {
        return None;
    }
    if let Some(stripped) = next.strip_prefix(previous) {
        return Some(stripped.to_string());
    }
    // 服务端改写了前文：按尾段补发，避免重复发送前缀。
    let skip = previous.chars().count();
    Some(next.chars().skip(skip).collect())
}

pub fn is_reply_to(message: &Value, client_message_id: &str) -> bool {
    if message["role"] != "assistant" || client_message_id.is_empty() {
        return false;
    }
    if message["originClientMessageId"].as_str() == Some(client_message_id) {
        return true;
    }
    message["originClientMessageIds"]
        .as_array()
        .is_some_and(|ids| ids.iter().any(|id| id.as_str() == Some(client_message_id)))
}

/// 判断历史项是否属于本轮回复：优先 `originClientMessageId`，其次在已知
/// `thread_id` 时按线程归属兜底（仅限 assistant，避免把用户消息当回复）。
fn is_turn_reply(message: &Value, client_message_id: &str, thread_id: &str) -> bool {
    if message["role"] != "assistant" {
        return false;
    }
    is_reply_to(message, client_message_id)
        || (!thread_id.is_empty() && message["threadId"].as_str() == Some(thread_id))
}

pub fn is_done(message: &Value) -> bool {
    message["isFinal"] == true
        || matches!(message["state"].as_str(), Some("completed" | "interrupted"))
}

fn is_failed(message: &Value) -> bool {
    matches!(message["state"].as_str(), Some("failed" | "error"))
}

fn failure_reason(message: &Value) -> String {
    let detail = match &message["error"] {
        Value::String(text) => text.trim().to_string(),
        Value::Object(_) => message["error"]["message"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string(),
        _ => message["failureReason"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string(),
    };
    if detail.is_empty() {
        "Today AI 服务端返回失败状态".into()
    } else {
        detail.chars().take(1024).collect()
    }
}

/// 校验消息并生成单条 prompt。出现图片块直接拒绝，不做半成品。
fn prompt_from_messages(messages: &[Value], include_system: bool) -> Result<String> {
    let mut system: Vec<String> = Vec::new();
    let mut last_user: Option<String> = None;
    let mut flat: Vec<String> = Vec::new();
    for message in messages {
        let content = &message["content"];
        if util::has_image_block(content) {
            return Err(
                Error::http(400, "当前插件版本不支持图片附件").with_code("unsupported_parameter")
            );
        }
        let text = util::content_text(content).trim().to_string();
        if text.is_empty() {
            continue;
        }
        let role = message["role"].as_str().unwrap_or("user");
        flat.push(format!("{role}: {text}"));
        if role == "user" {
            last_user = Some(text);
        } else if role == "system" || role == "developer" {
            system.push(text);
        }
    }
    let mut picked = match last_user {
        Some(text) => text,
        None => flat.join("\n\n"),
    };
    if include_system && !system.is_empty() {
        picked = format!("{}\n\n{picked}", system.join("\n\n"));
    }
    if picked.trim().is_empty() {
        return Err(Error::http(400, "没有可发送的用户文本"));
    }
    Ok(picked)
}

struct Output {
    id: String,
    model: String,
    created: i64,
    started: bool,
}

impl Output {
    fn new(model: &str, id: &str) -> Self {
        Self {
            id: id.to_string(),
            model: model.to_string(),
            created: sdk::now() / 1000,
            started: false,
        }
    }

    fn chunk(&self, delta: Value, finish: Option<&str>) -> Value {
        json!({
            "id": self.id, "object": "chat.completion.chunk", "created": self.created,
            "model": self.model,
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }]
        })
    }

    fn emit(&mut self, delta: Value, finish: Option<&str>) -> Result<()> {
        if !self.started {
            sdk::stream_head(200)?;
            self.started = true;
            sdk::stream_event(&self.chunk(json!({ "role": "assistant", "content": "" }), None))?;
        }
        sdk::stream_event(&self.chunk(delta, finish))
    }
}

#[derive(Default)]
struct Snapshot {
    answer: String,
    thinking: String,
}

impl Snapshot {
    fn apply(&mut self, message: &Value) -> (Option<String>, Option<String>) {
        let (answer, thinking) = text_of_message(message);
        let thinking_delta = delta_of(&self.thinking, &thinking);
        self.thinking = thinking;
        let answer_delta = delta_of(&self.answer, &answer);
        if answer_delta.is_some() {
            self.answer = answer;
        }
        (thinking_delta, answer_delta)
    }
}

fn mapping_key(region: Region, account_id: &str, session: &str) -> String {
    format!("today:{}:{account_id}:{session}", region.id())
}

fn invalid_model(requested: &str) -> Error {
    Error::http(
        400,
        format!("模型 {requested} 不在 Today AI 当前账号的档位表里，请刷新模型列表后重试"),
    )
    .with_code("unknown_model")
}

fn poll_timeout(message: &str) -> Error {
    Error::http(504, message).with_code("upstream_timeout")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Dispatch {
    Reference,
    Task,
}

/// 国内站走参考实现的 legacy 消息接口；国际站保持原有 task 会话流程。
fn dispatch(region: Region) -> Dispatch {
    match region {
        Region::Cn => Dispatch::Reference,
        Region::Global => Dispatch::Task,
    }
}

pub fn forward(region: Region, params: Value) -> Result<()> {
    match dispatch(region) {
        Dispatch::Reference => forward_cn(region, params),
        Dispatch::Task => forward_global(region, params),
    }
}

fn forward_global(region: Region, mut params: Value) -> Result<()> {
    let token = account::token(region, false)?;
    let record = account::current(region)?;
    if sdk::account_disabled(&record) {
        return Err(Error::http(409, "Today AI 账号已停用").with_code("account_disabled"));
    }
    let session = params["session"]
        .as_str()
        .map(str::trim)
        .filter(|session| !session.is_empty() && session.len() <= 512)
        .map(str::to_string)
        .unwrap_or_default();
    let body = sdk::take_body(&mut params).unwrap_or(Value::Null);
    drop(params);
    if !body.is_object() {
        return Err(Error::http(400, "Today AI 请求体必须是 JSON 对象"));
    }
    if body["n"].is_number() && body["n"].as_u64() != Some(1) {
        return Err(Error::http(
            400,
            "Today AI 一次只支持一个候选回复（n 必须为 1）",
        ));
    }
    let messages = body["messages"]
        .as_array()
        .ok_or_else(|| Error::http(400, "Today AI 请求缺少 messages 数组"))?;
    if messages.is_empty() {
        return Err(Error::http(400, "Today AI 请求的 messages 不能为空"));
    }
    let requested = body["model"]
        .as_str()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .unwrap_or("default")
        .to_string();
    let bridge = ToolBridge::new(&body)?;
    let account_id = record["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .unwrap_or_default();
    let key = (!session.is_empty() && !account_id.is_empty())
        .then(|| mapping_key(region, &account_id, &session));
    let known = match &key {
        Some(key) if !bridge.active() => {
            let saved = sdk::session_get(key)?;
            saved.is_object().then_some(saved)
        }
        _ => None,
    };
    let known_conversation = known
        .as_ref()
        .and_then(|item| item["conversationId"].as_str())
        .filter(|id| !id.is_empty())
        .unwrap_or("");
    let known_task = known
        .as_ref()
        .and_then(|item| item["taskId"].as_str())
        .unwrap_or("");
    let first_turn = known.is_none();
    let prompt = if bridge.active() {
        let history = serde_json::to_string(&body["messages"])
            .map_err(|_| Error::http(400, "Today AI 消息序列化失败"))?;
        let prompt = format!("{}{history}", bridge.instruction());
        if prompt.len() > MAX_TOOL_PROMPT_BYTES {
            return Err(Error::http(413, "Today AI 工具上下文超过 8 MiB 上限")
                .with_code("plugin_request_too_large"));
        }
        prompt
    } else {
        prompt_from_messages(messages, first_turn)?
    };
    if prompt.len() > MAX_PROMPT_BYTES && !bridge.active() {
        return Err(
            Error::http(413, "Today AI 单条消息超过 1 MiB 上限，请缩短上下文")
                .with_code("plugin_request_too_large"),
        );
    }

    let catalog = models::current(region)?;
    let list = catalog["models"].as_array().cloned().unwrap_or_default();
    let (selected, source) = models::selected(region);
    let model =
        models::resolve(&list, &selected, &requested).ok_or_else(|| invalid_model(&requested))?;
    let device = models::device(region, &token)?;
    models::select(region, &token, &device, &model, source)?;
    account::unchanged(&record)?;

    let client_message_id = util::uuid()?;
    let canonical = json!({ "parts": [{ "id": util::uuid()?, "type": "text", "text": prompt }] });
    let accepted = if !known_conversation.is_empty() {
        match http::append_message(
            region,
            &token,
            &device,
            &client_message_id,
            &canonical,
            known_conversation,
            known_task,
        ) {
            Ok(accepted) => accepted,
            // 会话可能已被删除：清掉映射后回退主会话发送一次。
            Err(error) if matches!(error.status, Some(400 | 404)) => {
                if let Some(key) = &key {
                    let _ = sdk::session_remove(key);
                }
                http::append_message(
                    region,
                    &token,
                    &device,
                    &client_message_id,
                    &canonical,
                    "",
                    "",
                )?
            }
            Err(error) => return Err(error),
        }
    } else {
        http::append_message(
            region,
            &token,
            &device,
            &client_message_id,
            &canonical,
            "",
            "",
        )?
    };
    let mut conversation_id = accepted.conversation_id.clone();
    let thread_id = accepted.thread_id.clone();
    if let Some(key) = &key {
        let _ = sdk::session_put(
            key,
            json!({
                "conversationId": conversation_id, "threadId": thread_id, "taskId": accepted.task_id,
                "systemSent": true, "createdAt": sdk::now()
            }),
            SESSION_TTL_MS,
        );
    }

    let chat_id = format!("chatcmpl-{}", &util::uuid()?.replace('-', "")[..32]);
    let mut output = Output::new(&requested, &chat_id);
    let mut snapshot = Snapshot::default();
    let mut cursor: Option<String> = None;
    let mut failures: u8 = 0;
    let started_at = sdk::now();
    let mut last_progress = started_at;
    let result = (|| -> Result<Option<Value>> {
        loop {
            let now = sdk::now();
            if now.saturating_sub(started_at) > CHAT_TIMEOUT_MS {
                return Err(poll_timeout("Today AI 回复超过 30 分钟仍未结束"));
            }
            if now.saturating_sub(last_progress) > IDLE_TIMEOUT_MS {
                return Err(poll_timeout(
                    "等待 Today AI 回复超过 90 秒没有新进展（上游可能仍在生成）",
                ));
            }
            let page = match http::history(
                region,
                &token,
                &device,
                &conversation_id,
                cursor.as_deref(),
                50,
            ) {
                Ok(page) => {
                    failures = 0;
                    page
                }
                Err(error) if errors::is_auth_failure(&error) => return Err(error),
                Err(error)
                    if errors::host_failure(&error)
                        || error
                            .status
                            .is_some_and(|status| status >= 500 || status == 429) =>
                {
                    failures = failures.saturating_add(1);
                    if failures > MAX_HISTORY_FAILURES {
                        return Err(error);
                    }
                    sdk::sleep(RETRY_INTERVAL_MS)?;
                    continue;
                }
                Err(error) => return Err(error),
            };
            // 从返回的消息里补齐真实 conversationId（首页拉主会话后回填，后续按会话精确查）。
            if conversation_id.is_empty() {
                if let Some(real) = page
                    .items
                    .iter()
                    .filter(|item| item["role"] == "assistant")
                    .filter(|item| {
                        is_reply_to(item, &client_message_id)
                            || (!thread_id.is_empty()
                                && item["threadId"].as_str() == Some(thread_id.as_str()))
                    })
                    .find_map(|item| item["conversationId"].as_str().filter(|id| !id.is_empty()))
                {
                    conversation_id = real.to_string();
                    cursor = None;
                    if let Some(key) = &key {
                        let _ = sdk::session_put(
                            key,
                            json!({
                                "conversationId": conversation_id, "threadId": thread_id,
                                "taskId": accepted.task_id,
                                "systemSent": true, "createdAt": sdk::now()
                            }),
                            SESSION_TTL_MS,
                        );
                    }
                    continue;
                }
            }
            let mut finished: Option<Value> = None;
            for message in &page.items {
                if !is_turn_reply(message, &client_message_id, &thread_id) {
                    continue;
                }
                if is_failed(message) {
                    return Err(Error::http(
                        502,
                        format!("Today AI 生成失败：{}", failure_reason(message)),
                    )
                    .with_code("upstream_error"));
                }
                let (thinking_delta, answer_delta) = snapshot.apply(message);
                if let Some(delta) = thinking_delta {
                    output.emit(json!({ "reasoning_content": delta }), None)?;
                    last_progress = sdk::now();
                }
                if let Some(delta) = answer_delta {
                    last_progress = sdk::now();
                    // 工具模式的正文含 marker JSON，不能边生成边发给客户端。
                    if !bridge.active() {
                        output.emit(json!({ "content": delta }), None)?;
                    }
                }
                if is_done(message) {
                    finished = Some(message.clone());
                    break;
                }
            }
            if finished.is_some() {
                return Ok(finished);
            }
            if let Some(next) = page.next_cursor {
                cursor = Some(next);
            } else if let Some(last) = page.items.last().and_then(|item| item["cursor"].as_str()) {
                cursor = Some(last.to_string());
            }
            sdk::sleep(POLL_INTERVAL_MS)?;
        }
    })();
    account::unchanged(&record)?;
    match result {
        Ok(_) => {}
        Err(mut error) => return finish_error(&mut output, &mut error, &[&token]),
    }
    finish_reply(&mut output, &bridge, &snapshot.answer, &token, true)
}

/// 国内站走 legacy main-chat：发送一条消息后轮询 /v2/messages 历史。
fn forward_cn(region: Region, mut params: Value) -> Result<()> {
    let token = account::token(region, false)?;
    let record = account::current(region)?;
    if sdk::account_disabled(&record) {
        return Err(Error::http(409, "Today AI 账号已停用").with_code("account_disabled"));
    }
    let user_id = util::text(&record["secret"], &["user_id", "userId", "uid"]);
    if user_id.is_empty() {
        return Err(
            Error::http(409, "Today AI 账号缺少稳定身份，请重新导入凭据")
                .with_code("identity_missing"),
        );
    }
    let body = sdk::take_body(&mut params).unwrap_or(Value::Null);
    drop(params);
    if !body.is_object() {
        return Err(Error::http(400, "Today AI 请求体必须是 JSON 对象"));
    }
    if body["n"].is_number() && body["n"].as_u64() != Some(1) {
        return Err(Error::http(
            400,
            "Today AI 一次只支持一个候选回复（n 必须为 1）",
        ));
    }
    let messages = body["messages"]
        .as_array()
        .ok_or_else(|| Error::http(400, "Today AI 请求缺少 messages 数组"))?;
    if messages.is_empty() {
        return Err(Error::http(400, "Today AI 请求的 messages 不能为空"));
    }
    let requested = body["model"]
        .as_str()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .unwrap_or("default")
        .to_string();
    let bridge = ToolBridge::new(&body)?;
    let prompt = if bridge.active() {
        let history = serde_json::to_string(&body["messages"])
            .map_err(|_| Error::http(400, "Today AI 消息序列化失败"))?;
        let prompt = format!("{}{history}", bridge.instruction());
        if prompt.len() > MAX_TOOL_PROMPT_BYTES {
            return Err(Error::http(413, "Today AI 工具上下文超过 8 MiB 上限")
                .with_code("plugin_request_too_large"));
        }
        prompt
    } else {
        prompt_from_messages(messages, true)?
    };
    if prompt.len() > MAX_PROMPT_BYTES && !bridge.active() {
        return Err(
            Error::http(413, "Today AI 单条消息超过 1 MiB 上限，请缩短上下文")
                .with_code("plugin_request_too_large"),
        );
    }

    let catalog = models::current(region)?;
    let list = catalog["models"].as_array().cloned().unwrap_or_default();
    let (selected, source) = models::selected(region);
    let model =
        models::resolve(&list, &selected, &requested).ok_or_else(|| invalid_model(&requested))?;
    // 基线在切换模型前取得；发送前必须成功。
    let baseline = http::history_cn(&token, &user_id, "")?.latest_created;
    // 官方档位走 Android 协议，不需要设备；自定义模型或 v1 兜底再注册 Web 设备。
    let device =
        if source == "model-services" && model["providerId"].as_str().unwrap_or("").is_empty() {
            String::new()
        } else {
            models::device(region, &token)?
        };
    let source = if model["providerId"].as_str().unwrap_or("").is_empty() {
        "model-services"
    } else {
        source
    };
    models::select(region, &token, &device, &model, source)?;
    account::unchanged(&record)?;

    let client_message_id = util::uuid()?;
    let canonical = json!({ "parts": [{ "id": util::uuid()?, "type": "text", "text": prompt }] });
    http::send_main_cn(&token, &user_id, &client_message_id, &canonical)?;

    let chat_id = format!("chatcmpl-{}", &util::uuid()?.replace('-', "")[..32]);
    let mut output = Output::new(&requested, &chat_id);
    let started_at = sdk::now();
    let result = (|| -> Result<String> {
        loop {
            let now = sdk::now();
            if now.saturating_sub(started_at) > CHAT_TIMEOUT_MS {
                return Err(poll_timeout("Today AI 回复超过 30 分钟仍未结束"));
            }
            if now.saturating_sub(started_at) > IDLE_TIMEOUT_MS {
                return Err(poll_timeout(
                    "等待 Today AI 回复超过 90 秒没有新进展（上游可能仍在生成）",
                ));
            }
            let history = http::history_cn(&token, &user_id, &baseline)?;
            if !history.reply.trim().is_empty() {
                return Ok(history.reply);
            }
            if sdk::now().saturating_sub(started_at) > IDLE_TIMEOUT_MS {
                return Err(poll_timeout(
                    "等待 Today AI 回复超过 90 秒没有新进展（上游可能仍在生成）",
                ));
            }
            sdk::sleep(POLL_INTERVAL_MS)?;
        }
    })();
    account::unchanged(&record)?;
    let reply = match result {
        Ok(reply) => reply,
        Err(mut error) => return finish_error(&mut output, &mut error, &[&token]),
    };
    finish_reply(&mut output, &bridge, &reply, &token, false)
}

/// 输出最终回复：工具模式解析工具调用，普通文本输出 content/stop/[DONE]。
fn finish_reply(
    output: &mut Output,
    bridge: &ToolBridge,
    reply: &str,
    token: &str,
    streamed: bool,
) -> Result<()> {
    if bridge.active() {
        let message = match bridge.message(reply) {
            Ok(message) => message,
            Err(mut error) => return finish_error(output, &mut error, &[token]),
        };
        if let Some(calls) = message["tool_calls"].as_array() {
            let calls: Vec<Value> = calls
                .iter()
                .enumerate()
                .map(|(index, call)| {
                    let mut call = call.clone();
                    call["index"] = json!(index);
                    call
                })
                .collect();
            output.emit(json!({ "tool_calls": calls }), None)?;
            output.emit(json!({}), Some("tool_calls"))?;
        } else {
            if reply.trim().is_empty() {
                return finish_error(
                    output,
                    &mut Error::http(502, "Today AI 返回了空回复").with_code("protocol_error"),
                    &[token],
                );
            }
            output.emit(json!({ "content": message["content"] }), None)?;
            output.emit(json!({}), Some("stop"))?;
        }
    } else {
        if reply.trim().is_empty() {
            return finish_error(
                output,
                &mut Error::http(502, "Today AI 返回了空回复").with_code("protocol_error"),
                &[token],
            );
        }
        if !streamed {
            output.emit(json!({ "content": reply }), None)?;
        }
        output.emit(json!({}), Some("stop"))?;
    }
    sdk::stream_bytes(b"data: [DONE]\n\n")?;
    Ok(())
}

fn finish_error(output: &mut Output, error: &mut Error, secrets: &[&str]) -> Result<()> {
    errors::redact(error, secrets);
    if output.started {
        sdk::stream_event(&errors::event(error))?;
    }
    Err(error.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(state: &str, parts: Value) -> Value {
        json!({
            "role": "assistant", "state": state, "isFinal": state == "completed",
            "originClientMessageId": "cm-1", "body": { "parts": parts }
        })
    }

    #[test]
    fn thinking_and_answer_are_split_from_canonical_parts() {
        let message = message(
            "completed",
            json!([
                { "messageType": "turn", "content": { "text": ["He", "llo"] } },
                { "messageType": "turn", "content": { "text": "world", "presentation": "thinking" } },
                { "messageType": "other", "content": { "text": "ignored" } }
            ]),
        );
        let (answer, thinking) = text_of_message(&message);
        assert_eq!(answer, "Hello");
        assert_eq!(thinking, "world");
    }

    #[test]
    fn snapshot_diff_appends_only_the_tail() {
        assert_eq!(delta_of("", "abc").as_deref(), Some("abc"));
        assert_eq!(delta_of("abc", "abcdef").as_deref(), Some("def"));
        assert_eq!(delta_of("abcdef", "abc"), None);
        assert_eq!(delta_of("abc", "xyz!").as_deref(), Some("!"));
        let mut snapshot = Snapshot::default();
        let first = message(
            "in_progress",
            json!([{ "messageType": "text", "content": { "text": "ab" } }]),
        );
        assert_eq!(snapshot.apply(&first).1.as_deref(), Some("ab"));
        let second = message(
            "in_progress",
            json!([{ "messageType": "text", "content": { "text": "abcd" } }]),
        );
        assert_eq!(snapshot.apply(&second).1.as_deref(), Some("cd"));
        assert_eq!(snapshot.answer, "abcd");
    }

    #[test]
    fn global_history_fallback_matches_thread_for_assistant_only() {
        // originClientMessageId 缺失时按 threadId 兜底，且绝不匹配 user 消息。
        let mut msg = message("in_progress", json!([]));
        msg["originClientMessageId"] = Value::Null;
        msg["threadId"] = json!("th-1");
        assert!(is_turn_reply(&msg, "cm-new", "th-1"));
        assert!(!is_turn_reply(&msg, "cm-new", "th-other"));
        msg["role"] = json!("user");
        assert!(!is_turn_reply(&msg, "cm-new", "th-1"));
    }

    #[test]
    fn reply_matching_and_completion_follow_client_message_ids() {
        let mut reply = message("in_progress", json!([]));
        assert!(is_reply_to(&reply, "cm-1"));
        assert!(!is_reply_to(&reply, "cm-2"));
        reply["originClientMessageId"] = Value::Null;
        reply["originClientMessageIds"] = json!(["other", "cm-1"]);
        assert!(is_reply_to(&reply, "cm-1"));
        reply["role"] = json!("user");
        assert!(!is_reply_to(&reply, "cm-1"));
        assert!(!is_done(&reply));
        reply["state"] = json!("interrupted");
        assert!(is_done(&reply));
        reply["state"] = json!("failed");
        assert!(is_failed(&reply));
    }

    #[test]
    fn prompt_uses_last_user_text_and_optional_system_prefix() {
        let messages = vec![
            json!({ "role": "system", "content": "be brief" }),
            json!({ "role": "user", "content": "first" }),
            json!({ "role": "assistant", "content": "ok" }),
            json!({ "role": "user", "content": [{ "type": "text", "text": "second" }] }),
        ];
        assert_eq!(prompt_from_messages(&messages, false).unwrap(), "second");
        assert_eq!(
            prompt_from_messages(&messages, true).unwrap(),
            "be brief\n\nsecond"
        );
        let flat = vec![json!({ "role": "assistant", "content": "only" })];
        assert_eq!(
            prompt_from_messages(&flat, false).unwrap(),
            "assistant: only"
        );
        assert!(
            prompt_from_messages(&[json!({ "role": "user", "content": "  " })], false).is_err()
        );
    }

    #[test]
    fn image_blocks_are_rejected_before_any_upload() {
        let messages = vec![json!({ "role": "user", "content": [
            { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } }
        ] })];
        let error = prompt_from_messages(&messages, false).unwrap_err();
        assert_eq!(error.status, Some(400));
        assert_eq!(error.code.as_deref(), Some("unsupported_parameter"));
    }

    #[test]
    fn region_dispatch_uses_reference_for_cn_and_task_for_global() {
        assert_eq!(dispatch(Region::Cn), Dispatch::Reference);
        assert_eq!(dispatch(Region::Global), Dispatch::Task);
    }

    #[test]
    fn chunks_carry_openai_shape_and_tool_indexes() {
        let output = Output::new("glm-5.4", "chatcmpl-test");
        assert!(output.id.starts_with("chatcmpl-"));
        let chunk = output.chunk(json!({ "content": "x" }), None);
        assert_eq!(chunk["object"], "chat.completion.chunk");
        assert_eq!(chunk["model"], "glm-5.4");
        assert_eq!(chunk["choices"][0]["delta"]["content"], "x");
        assert!(chunk["choices"][0]["finish_reason"].is_null());
        let done = output.chunk(json!({}), Some("tool_calls"));
        assert_eq!(done["choices"][0]["finish_reason"], "tool_calls");
    }
}
