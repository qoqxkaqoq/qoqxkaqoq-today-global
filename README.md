# qoqxkaqoq-today-global

Agent2API 第三方提供商插件：**Today AI 国际站**（today.ai）。

- 插件 ID：`qoqxkaqoq-today-global`
- Provider ID：`today-global`
- 协议：`protocol: 1` / `abi: 1`
- 许可证：AGPL-3.0-only
- 作者 / 维护者：`qoqxkaqoq`（https://github.com/qoqxkaqoq）

## 安装

1. Agent2API → 插件 → 更多操作 → **从 GitHub 仓库安装**，输入 `qoqxkaqoq/qoqxkaqoq-today-global`；
2. 或从 [Releases](https://github.com/qoqxkaqoq/qoqxkaqoq-today-global/releases) 下载 `qoqxkaqoq-today-global-<version>-wasm32-unknown-unknown.zip`，用「从文件安装」；
3. 也可以直接依赖 GitHub 标签自动收录（仓库已带 `agent2api-plugin` Topic）。

安装后到账号页添加「Today AI 国际站」账号，再在模型管理页刷新上游模型目录。

## 仓库结构

| 路径 | 说明 |
| --- | --- |
| `pack.json` | 根目录插件清单（自动收录要求位于仓库根目录） |
| `wasm.json` | 根目录 WASM 能力与联网来源清单 |
| `src/lib.rs` | 插件入口，固定选择站点区域 |
| `crates/today-core` | 双站共享协议实现 |
| `assets/`、`licenses/` | 图标与许可文本 |
| `scripts/pack.mjs`、`scripts/verify.mjs` | 打包与校验脚本（零依赖） |

## 从源码构建

需要 Rust stable + `wasm32-unknown-unknown` 目标、Node.js 20+。

```bash
node scripts/pack.mjs root      # 构建并生成 dist/<id>-<version>-wasm32-unknown-unknown.zip 与 .sha256
node scripts/verify.mjs dist/<id>-<version>-wasm32-unknown-unknown.zip
```

## 权限说明

联网来源与所需宿主能力见 `wasm.json`。插件不读取本地目录，不携带 UI。

## 接口渠道归属

两站统一采用**官方 Windows PC 桌面渠道**（解包官方桌面版安装包 `v1.31.1` 核对实现，并用真实账号实测）：

- **请求头来源验证**：解包官方安装包源码 + 隔离启动官方桌面版用 CDP 抓取 `requestWillBeSentExtraInfo`（网络栈最终发出的真实请求头）双重核对一致。
- **统一 PC 桌面请求头**：`X-Client-Platform: windows-client`、`X-App-Version: 1.31.1`、`User-Agent: Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/150.0.7871.250 Safari/537.36 TodayDesktop/1.31.1 TodayPlatform/Windows`、完整能力头（含 `pricing.model_options.v2`），`Origin: http://today-desktop.localhost`、`Referer: http://today-desktop.localhost/`（本地回环域，经 CDP 线上抓包逐字确认），`X-Client-Capabilities` 统一使用桌面端唯一 718 字符能力串。Cookie 换 token（`/api/token`）亦使用同一 UA、平台头与回环 Origin，验证码登录请求使用同一 UA。
- **使用的接口（桌面端与网页版共用）**：OTP 登录 `/api/auth/*`、Cookie 换 token `/api/token`、`GET /v1/users/me`、`GET /v1/pricing/status`、`GET /v1/model-services/catalog`、`GET /v1/model-services/selection`、`PUT /v1/model-services/selection`（请求体 `{optionId, providerId?}`，桌面渠道实测 200）、`POST /v1/messages`（`new_task` 独立任务会话）、`GET /v1/conversations/messages`。
- **设备标识**：`X-Device-Id` 使用本地稳定 `web_<uuid>`。官方桌面端的 `/registry/devices` 注册仅用于其 WebSocket 长连接在线设备标识，本插件走 HTTP 轮询、不开 WebSocket，故不调用，且不复用 Android 渠道头。

## 更新记录

### 0.1.5
- **统一对齐官方 Windows PC 桌面渠道身份**（依据官方安装包解包源码）：API 请求 `X-Client-Platform` 统一为 `windows-client`、`X-App-Version` 为 `1.31.1`、`User-Agent` 为官方桌面端完整 UA（`...Chrome/150.0.7871.250 Safari/537.36 TodayDesktop/1.31.1 TodayPlatform/Windows`），`Origin`/`Referer` 对齐桌面端本地回环域 `http://today-desktop.localhost`，全链路（含 `/api/token` 换票）UA、平台头与回环 Origin 保持一致。
- 清理内部残留的 Android 渠道分支与 `/registry/devices` 注册死代码，模型目录、查档、切档全部统一走桌面端/网页版共用的 `/v1/model-services/*`（切档请求体 `{optionId}`），设备标识统一本地稳定 `web_<uuid>`。

### 0.1.4
- 国际站恢复独立任务会话（`target: { type: "new_task", surface: "task_panel" }`）发送首轮消息：实测主会话 `isMainChat: true` 会把并发请求合并进同一上下文，导致并发探针返回同一份文本且串成默认模型（如选 GPT-6 Luna 指纹测出 DeepSeek）；独立任务会话相互隔离，实测 GPT-6 Luna 指纹准确识别为 `gpt-6-luna`。
- 修复发消息 202 响应解析：响应字段平铺在顶层（无 `data` 包裹），原解析漏读顶层 `canonicalMessage.conversationId`/`taskId`；现已兼容并正确提取独立会话 ID。
- 切档防串台与真实核对：把「切档 + 发消息入队」放进同一把账号锁（`AccountLock`）内串行执行；切档前查询上游 `GET /v1/model-services/selection` 真实选中项（不再盲信本地缓存跳过 PUT），PUT 后校验回显并复核上游档位；切档失败明确报错，不再静默用其它模型冒充回答，也不回退免费号必 403 的 `pricing/model-option`。
- 轮询与完成判断修正：不再把 `paging.nextCursor`（向旧翻页游标）误作增量 `after` 游标（改为每次拉最新 50 条按 `originClientMessageId` 精确匹配，杜绝并发串答案）；严格以 `isFinal == true` 判断整轮完成（忽略 `state=completed, isFinal=false` 的中间片段），最终一次性输出干净完整正文；国际站无进展超时放宽到 150 秒。

### 0.1.3

- 修复国际站报 403「You do not have permission to perform this action.」：
  - 请求头对齐线上官方网页端：`X-Client-Capabilities` 完整声明（含
    `pricing.model_options.v2`），API 请求附带 `Origin` / `Referer`。
    未声明 `pricing.model_options.v2` 时 `/v1/pricing/status` 只回 v1 占位目录。
  - 恢复国际站 `/v1/model-services/catalog` 与 `/v1/model-services/selection`
    （此前 0.1.2 因缺能力头拿到 503 而误判废弃，改走免费账号无权访问的
    `PUT /v1/pricing/model-option` 才导致 403）。`model-services` 失败时回退
    带 v2 能力头的 pricing 目录；官方目录过滤 `mode.*` 等非模型选项。
  - 修复 `PUT /v1/model-services/selection` 漏发 `Content-Type: application/json`。
  - 区分「凭据失效」与「权限/套餐拒绝」：权限类 403（如 `permission denied`、
    `auth.forbidden`）不再误判为 `token_expired` / `CREDENTIAL_EXPIRED`，不触发
    误续期或换号；切档的权限/可用性失败保持尽力而为，不阻断主会话对话。
  - 修正会话标识与轮询：不再把 `threadId` 冒充 `conversationId` 拼入
    `?conversationId=`（会触发对象权限 403）。首次/无真实会话 ID 时走主会话
    `isMainChat: true` 发送与 `?isMainChat=true` 拉取，按 `originClientMessageId`
    或 `threadId` 匹配回复，并自动回填真实 `conversationId` 供后续轮次精确复用。
  - 上游错误解析兼容 DRF 风格 `{"detail": ...}` 字段。

### 0.1.2

- 修复国际站对话报 502「Today AI 未返回会话标识」：today.ai 网页端新版
  `POST /v1/messages` 把 `threadId` / `messageId` 直接放在 `data` 顶层，
  `conversationId` 可选，旧解析只读 `data.canonicalMessage` 会误判为空。
  现在按 `conversationId → threadId` 取会话标识，追加消息时优先沿用已知会话。
- 修复国际站报 503「Model services are temporarily unavailable」：
  国际站网页端只使用 `/v1/pricing/*` 档位，`/v1/model-services/*` 已不可用。
  国际站改为直连 pricing 目录与 `PUT /v1/pricing/model-option`，不再请求
  model-services；切档失败（除鉴权/宿主错误）不再阻断整场对话。
- 国际站不再调用不存在的 `/registry/devices`，`x-device-id` 本地稳定生成。

