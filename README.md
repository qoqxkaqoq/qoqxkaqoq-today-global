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

## 更新记录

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

