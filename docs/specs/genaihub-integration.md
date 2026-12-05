# GenAI Hub 接入（Entra ID 认证）Spec

- 状态：**已实施（2026-12-05）**，M0 实测结论见 §9
- 目标：在现有「OpenAI 兼容 + 静态 API Key」的 LLM 配置之外，新增 **Volvo GenAI Hub** 提供商，支持用 Entra ID（AAD）账号自动取 token、自动续期，并从模型目录选择模型
- 参考：
  - `genaihub-platform` 技能文档（网关地址、scope、`gaih-*` 部署名、参数坑）
  - `alickjoe/smoke-test` 的 `src/emsp_smoke/auth.py`（Playwright 自动完成 Entra 登录：隐藏 WebAuthn、走「Use my password」、TOTP 兜底）
- 涉及模块：后端 llm/skills 路由、`llm_agent_service` / `llm_service`、SQLite、新增 `genaihub` 服务；前端 LLM 配置页；Docker / 桌面运行时打包

---

## 1. 背景

### 1.1 现状（2026-12-05 核实）

LLM 调用分散在 4 处，全部写死同一种协议：

| 位置 | 用途 | 请求方式 |
|---|---|---|
| `services/llm_agent_service.py` `run_agent_stream` | AI 查询（流式 + tool calling） | `POST {api_base}/chat/completions`，`Authorization: Bearer {api_key}`，`max_tokens`，`temperature` |
| `services/llm_service.py` `execute_nl_query` | 旧的单轮 NL→SQL | 同上（非流式） |
| `routers/llm.py` `test_llm_config` | 连通性测试 | 同上，`max_tokens: 5` |
| `routers/skills.py` `enhance_prompt` | 提示词增强 | 同上 |

`llm_configs` 表只有 `api_base / api_key / model / temperature / max_tokens`，`api_key` 用 Fernet 加密存储。

### 1.2 GenAI Hub 与现状的差异

| 维度 | 现有 OpenAI 兼容 | GenAI Hub |
|---|---|---|
| 认证 | 静态 API Key | Entra ID access token（约 1 小时过期，需要续期） |
| Base URL | 用户填写 | 由环境决定：`https://api-gw.genaihub.{qa,prd}.volvogroup.net` |
| 路径 | `{api_base}/chat/completions` | `gaih-*` → `/openai/v1/chat/completions`；on-prem 纯名 → `/onprem/v1/chat/completions` |
| 模型名 | 任意 | 必须用部署名 `gaih-*`（on-prem 用纯名），填原始名会报 `400 Model 'X' is not supported` |
| 输出长度参数 | `max_tokens` | GPT-5/6 系列**只接受** `max_completion_tokens` |
| 模型列表 | 无 | `GET /modelcatalog/deployments`（`/openai/v1/models` 是 404） |

### 1.3 认证方式与 smoke-test 的关系

- **ROPC**（用户名 + 密码直接换 token）最简单，但如果账号被条件访问 / MFA 拦截（`AADSTS50076` / `50079` / `53003`），就无法使用。
- smoke-test 验证过一条稳定的**浏览器登录路径**：无头浏览器隐藏 WebAuthn → AAD 放弃 passkey → 「Sign in another way → Use my password」→ 必要时用 TOTP 填验证码。
- smoke-test 拿到的是 Web 应用会话，不能直接用于 GenAI Hub。因此本 spec 用 **Device Code Flow** 获取 GenAI Hub token，再用 Playwright 复用 smoke-test 的登录逻辑，自动完成 `https://microsoft.com/devicelogin` 页面上的登录。这样不需要注册 redirect URI，也避开了 PKCE 的 `AADSTS50011`。
- 两种方式都会申请 `offline_access` 拿到 **refresh token**，后续续期只用 refresh token 静默刷新。**浏览器只在首次登录或 refresh token 失效时运行**，不会每小时都开一次。

### 1.4 已确认的范围决策（2026-12-05）

| # | 决策 | 结论 |
|---|---|---|
| D1 | 认证方式 | **ROPC** + **Device Code + Playwright 自动登录**（不做 SPN、不做手动 device code） |
| D2 | Claude | **本期只支持 OpenAI 兼容模型**（GPT / DeepSeek / Kimi / Phi / Mistral / on-prem）；`gaih-claude-*` 在目录中隐藏，手填时拒绝 |
| D3 | 环境预设 | **QA、PROD**（CEP/VCN 网络），不做 UAT 和 External |
| D4 | 凭据存储 | 与现有 `api_key` 一致，**Fernet 加密存 SQLite**，在 UI 中填写 |
| D5 | Playwright 部署 | **可选依赖**：桌面版用系统 Edge（`channel="msedge"`），Docker 镜像内装 Chromium |
| D6 | 模型目录 | 配置页从 `/modelcatalog/deployments` 拉下拉列表，并校验命名 |

**非目标**：Claude / Anthropic Messages 协议适配、SPN、UAT/External 环境、订阅 key（`Ocp-Apim-Subscription-Key`）、embeddings 等非 chat API、VS Code BYOK 代理。

---

## 2. 用户可见行为

### 2.1 配置表单

「新增 / 编辑 LLM 配置」弹窗顶部新增 **提供商** 单选：

- **OpenAI 兼容**（默认，现有表单保持不变）
- **Volvo GenAI Hub**，选中后表单变为：

| 字段 | 说明 |
|---|---|
| 名称 | 同现有 |
| 环境 | `QA` / `PROD`，只读显示对应 base URL |
| 登录方式 | `用户名 + 密码（ROPC）` / `浏览器自动登录（Device Code）` |
| 账号 | `xxx@volvo.com` |
| 密码 | 密码框；编辑时留空表示不修改（与现有 api_key 一致） |
| TOTP 密钥 | 仅「浏览器自动登录」显示，可选；支持 base32 或 `otpauth://` URI；留空表示不修改 |
| 模型 | 下拉（可搜索，也可自由输入）。点「登录并加载模型」后，从目录填充 |
| Temperature / Max tokens / 设为默认 | 同现有 |

隐藏 API Base / API Key 输入框。

### 2.2 登录与状态

- 「登录并加载模型」：用当前表单里的凭据登录（表单留空的密码 / TOTP 回退到已保存值），成功后填充模型下拉，并缓存 token。浏览器方式通常需要 15–60 秒，按钮显示 loading 和「正在登录 Entra ID…」。
- 配置卡片（`LLMConfigCard`）对 GenAI Hub 配置显示：`环境 · 账号 · 登录方式`，以及登录状态徽标：`已登录（token 剩余 xx 分钟）` / `未登录` / `登录失败：<错误码说明>`。卡片上有「重新登录」「退出登录」按钮。
- 「测试连接」沿用现有按钮，GenAI Hub 配置会先确保 token 可用，再发一个最小 chat 请求。
- AI 查询过程中 token 过期：后台自动续期，用户无感；续期失败时 SSE 推送 `error` 事件，提示「GenAI Hub 登录已失效，请在 AI 配置页重新登录」，并给出错误码。

### 2.3 模型下拉内容

来自 `/modelcatalog/deployments`，过滤规则：

- 保留：chat 类部署（`gaih-*`，以及 on-prem 纯名模型）
- 隐藏：`gaih-claude-*`（D2）、embeddings（`*embedding*`）、`*codex*`（需要走 `/responses`）、目录标记为已弃用的部署
- 选项文本：`部署名（模型名 / 类型）`；on-prem 模型加「On-prem」标签

手动输入的模型名校验规则：`gaih-claude-*` 直接拒绝；其他名字给出 warning（不在目录中），但不阻止保存（目录可能有延迟）。

---

## 3. 数据模型

### 3.1 `llm_configs` 新增列（`init_db` 中 `ALTER TABLE … ADD COLUMN`，沿用现有 try/except 迁移写法）

```sql
provider        TEXT NOT NULL DEFAULT 'openai_compatible',  -- 'openai_compatible' | 'genaihub'
genaihub_env    TEXT,                                       -- 'qa' | 'prd'
auth_mode       TEXT,                                       -- 'ropc' | 'device_browser'
aad_username    TEXT,
aad_password    TEXT,                                       -- Fernet 加密
aad_totp_secret TEXT                                        -- Fernet 加密，可空
```

- GenAI Hub 配置的 `api_key` 存空串（列是 NOT NULL，SQLite 无法改约束）；`api_base` 由后端根据 env 写入 base URL，仅用于展示。
- `_migrate_legacy_secrets` 不涉及新列（新列从一开始就是 Fernet 加密）。

### 3.2 新表 `aad_token_cache`

```sql
CREATE TABLE IF NOT EXISTS aad_token_cache (
    cache_key     TEXT PRIMARY KEY,         -- '{env}|{username_lower}'
    refresh_token TEXT NOT NULL,            -- Fernet 加密
    account       TEXT NOT NULL DEFAULT '', -- token 中的 upn/preferred_username（展示用）
    updated_at    TEXT NOT NULL DEFAULT (datetime('now'))
);
```

- **按「环境 + 账号」缓存，不按配置 id 缓存**：同一账号的多个模型配置共享同一次登录。
- access token **只放内存**，不落盘；进程重启后用 refresh token 静默换新。
- 删除配置时，如果没有其他配置再引用该 `cache_key`，一并删除缓存行。修改账号或环境时同样清理旧 key。

---

## 4. 后端设计

### 4.1 新模块结构

```
backend/app/services/genaihub/
  __init__.py
  environments.py   # QA/PROD 预设：base_url、tenant、client_id、scope
  errors.py         # GenaihubAuthError(code, message) + AADSTS 错误码映射
  oauth.py          # ROPC / refresh_token grant / Device Code 轮询 + 浏览器并行
  entra_browser.py  # 移植自 smoke-test auth.py 的 Playwright 自动登录（状态机）
  token_manager.py  # 内存 token 缓存 + 续期 + 并发锁 + 登录状态
  catalog.py        # /modelcatalog/deployments 拉取、过滤、缓存（5 分钟）
backend/app/services/llm_client.py  # 统一请求构造（所有调用点改用它）
backend/tests/test_genaihub.py      # pytest + respx（requirements-dev.txt）
```

### 4.2 环境预设（`environments.py`）

| env | base_url | tenant | client_id | scope |
|---|---|---|---|---|
| `qa` | `https://api-gw.genaihub.qa.volvogroup.net` | `f25493ae-1c98-41d7-8a33-0be75f5fe603` | `a18b5274-e7df-4ae7-a9af-b5d200dd200f` | `api://a18b5274-e7df-4ae7-a9af-b5d200dd200f/user.access openid profile offline_access` |
| `prd` | `https://api-gw.genaihub.prd.volvogroup.net` | 同上 | `4fc1162a-2445-40f9-b3fd-0198e3c4f204`（devicecode 已验证，见 §9） | `api://4fc1162a-2445-40f9-b3fd-0198e3c4f204/user.access openid profile offline_access` |

预设写在代码中，不让用户编辑；可用环境变量 `AIDBQUERY_GENAIHUB_<ENV>_BASE_URL` / `_CLIENT_ID` 覆盖，用于应急。

### 4.3 统一请求构造（`llm_client.py`）

```python
async def build_chat_request(llm_config: dict, body: dict) -> tuple[str, dict, dict]:
    """返回 (url, headers, json)。body 使用 OpenAI chat 结构，包含 max_tokens/temperature。"""

async def send_chat(client, llm_config: dict, body: dict, *, stream: bool = False) -> httpx.Response:
    """发请求；GenAI Hub 401 → 丢弃 access token 重试一次；temperature 400 → 去掉重试一次。"""
```

- `provider == 'openai_compatible'`：行为与现在**完全一致**（`{api_base}/chat/completions`，`Bearer api_key`，参数原样）。
- `provider == 'genaihub'`：
  - URL：模型以 `gaih-` 开头 → `{base}/openai/v1/chat/completions`，否则 → `{base}/onprem/v1/chat/completions`
  - Header：`Authorization: Bearer {await token_manager.get_token(cfg)}`
  - 参数改写：`max_tokens` → `max_completion_tokens`（M0 实测所有 chat 模型都接受）；`gaih-gpt-6*` 去掉 `temperature`（只接受默认值 1）。其他模型如果返回 400 "temperature unsupported"，则记住该模型并去掉 temperature 重试一次
- 4 个调用点改为调用 `send_chat`（内部调 `build_chat_request`）。GenAI Hub 收到 401 时丢弃内存 access token 并重试一次（发生在读流之前，不会重复输出）。
- TLS：GenAI Hub 请求默认 `verify=True`（携带的是公司账号 token）；可用 `AIDBQUERY_GENAIHUB_INSECURE_TLS=1` 关闭，用于公司代理做 TLS 拦截的场景。OpenAI 兼容提供商保持现有 `verify=False` 不变。

### 4.4 Token 管理（`token_manager.py`）

```
get_token(cfg):
  key = f"{env}|{username.lower()}"
  async with lock[key]:                         # 每个 key 一把 asyncio.Lock，防止并发重复登录
    if 内存 token 剩余 > 5 分钟: return 它
    if 有 refresh_token（内存或 aad_token_cache）:
        try refresh_token grant → 成功：更新内存 + 持久化新 refresh_token → return
        except invalid_grant: 删除缓存，继续往下
    if auth_mode == 'ropc':           ropc.login(...)
    if auth_mode == 'device_browser': raise LoginRequired   # 见下
```

- **浏览器登录不会在 AI 查询请求中被隐式触发**（要跑 15–60 秒，还可能弹 MFA），只能由用户在配置页显式触发（「登录并加载模型」/「重新登录」）。查询中遇到 `LoginRequired` 时，返回明确错误。refresh token 通常可以续 90 天（滑动），所以正常使用时很少需要重新登录。
- ROPC 可以隐式重登（只是一次 HTTP 请求），失败时把 AADSTS 错误码映射成用户可读的提示（§4.7）。

### 4.5 Device Code + 浏览器自动登录（`device_login.py` + `entra_browser.py`）

流程：

1. `POST https://login.microsoftonline.com/{tenant}/oauth2/v2.0/devicecode`（`client_id`, `scope`）→ 得到 `device_code`、`user_code`、`verification_uri`、`interval`、`expires_in`
2. 并行执行：
   - **轮询**：按 `interval` 调用 `POST …/token`（`grant_type=urn:ietf:params:oauth:grant-type:device_code`），处理 `authorization_pending` / `slow_down`
   - **浏览器**（在 `asyncio.to_thread` 中运行同步 Playwright）：
     1. 启动浏览器（§6 选择策略），`add_init_script(WEB_AUTHN_OFF_JS)`
     2. 打开 `verification_uri`，在 `#otc` / `input[name='otc']` 中填 `user_code` → Next
     3. 进入 AAD 登录，**复用 smoke-test 的 `EntraLogin` 逻辑**：`_wait_aad_state`、`_choose_password_route`、`_handle_passkey_bridge`、填邮箱/密码、TOTP 兜底（`totp_now`）、number matching 回退、`Stay signed in` 点 Yes、consent 点 Accept
     4. Device login 特有的确认页「Are you trying to sign in to …?」→ 点 Continue（`#idSIButton9`）
     5. 结束条件：轮询已拿到 token，或页面出现「You have signed in」/「You may now close this window」
3. 任意一方失败或总超时（默认 180 秒）就停止另一方，关闭浏览器，返回结构化错误。

从 smoke-test 移植时的改动：

- 删除 portal 专属部分：`target.base_url` 落地页、「Sign in」按钮、`kendo-drawer-container` 判定、`sessionStorage` 读取
- 配置来源从 YAML/env 改为函数参数（username / password / totp_secret / timeout）
- 日志只记录步骤名和 URL host，**不记录**密码、TOTP、user_code 之外的敏感信息；截图默认关闭（只有设置 `AIDBQUERY_AAD_DEBUG_DIR` 时才保存失败截图，便于排障）
- 保留 `AuthError(code, message)` 和错误码体系（§4.7）

### 4.6 新增 API

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/api/v1/genaihub/environments` | 返回预设（env、显示名、base_url），供表单使用 |
| POST | `/api/v1/genaihub/login` | body：`{env, auth_mode, username, password?, totp_secret?, config_id?}`。凭据留空时，从 `config_id` 对应的已保存配置补全。同步执行登录（最长 180 秒），成功后写入 token 缓存，返回 `{account, expires_at, models:[...]}` |
| GET | `/api/v1/llm-configs/{id}/genaihub/status` | `{logged_in, account, expires_at, last_error_code, last_error_message}` |
| GET | `/api/v1/llm-configs/{id}/genaihub/models` | 用已有 token 拉目录（不会触发浏览器登录） |
| POST | `/api/v1/llm-configs/{id}/genaihub/logout` | 清除内存 token + `aad_token_cache` 中对应行 |

现有 CRUD 扩展：

- `LLMConfigCreate / Update`：新增 `provider, genaihub_env, auth_mode, aad_username, aad_password, aad_totp_secret`；`api_base`、`api_key` 在 `provider='genaihub'` 时变为可选（用 model_validator 按 provider 校验必填项）。
- `LLMConfigResponse`：新增 `provider, genaihub_env, auth_mode, aad_username, has_totp_secret`。**永不返回**密码 / TOTP / token。
- 保存时校验：`provider='genaihub'` 时 model 不能是 `gaih-claude-*`；env 只能是 `qa|prd`。

### 4.7 错误码映射

| 来源 | 码 | 提示（中文，前端 i18n） |
|---|---|---|
| ROPC | `AADSTS50126` | 账号或密码错误 |
| ROPC | `AADSTS50076` / `50079` / `53003` | 该账号需要 MFA 或受条件访问限制，ROPC 不可用，请改用「浏览器自动登录」 |
| ROPC/Device | `AADSTS500011` | 环境与 scope 不匹配（检查环境预设） |
| ROPC/Device | `AADSTS7000218` / `700016` | client 不支持该授权方式（检查环境预设中的 client_id） |
| Refresh | `invalid_grant` | 登录已过期，请重新登录 |
| 浏览器 | `CREDENTIALS` / `PASSKEY_REQUIRED` / `NUMBER_MATCHING` / `TOTP_MISSING` / `TOTP_REJECTED` / `MFA_SETUP` / `AAD_LAYOUT` / `TIMEOUT` | 沿用 smoke-test 语义 |
| 浏览器 | `PLAYWRIGHT_MISSING` | 运行环境未安装 Playwright |
| 浏览器 | `BROWSER_MISSING` | 未找到 Edge/Chromium |
| 网关 | `400 Model 'X' is not supported` | 模型名不在 GenAI Hub 部署中（应使用 `gaih-*` 部署名） |
| 网关 | `401` | token 无效，已自动刷新重试仍然失败 |
| 网关 | `410` | 该模型已下线 |

---

## 5. 前端设计

- `types/index.ts`：`LLMConfig` / `LLMConfigFormData` 增加 provider 相关字段。
- `api/llm.ts`：新增 `getGenaihubEnvironments`、`genaihubLogin`、`getGenaihubStatus`、`getGenaihubModels`、`genaihubLogout`。
- `LLMConfigPage.tsx`：按 provider 切换表单字段（`Form.Item` 的 `shouldUpdate` / `dependencies`）；模型使用 `AutoComplete`（OpenAI 兼容时仍是普通 Input）；「登录并加载模型」按钮。
- `LLMConfigCard.tsx`：GenAI Hub 配置的展示和状态徽标，以及「重新登录 / 退出登录」。状态用 react-query 获取，`staleTime` 60 秒。
- i18n：`zh.json` / `en.json` 新增 `llm.genaihub.*` 和错误码文案。
- NLQuery 页不改动（选择模型配置的方式不变）。

---

## 6. 部署与依赖（D5）

- `backend/requirements.txt` **不加** playwright（保持核心依赖精简）；新建 `backend/requirements-aad-browser.txt`，内容为 `playwright==1.65.*`。
- `entra_browser.py` 延迟导入 playwright，导入失败时返回 `PLAYWRIGHT_MISSING`。ROPC 不依赖 playwright。
- 浏览器选择顺序：环境变量 `AIDBQUERY_PLAYWRIGHT_CHANNEL`（`msedge` / `chrome` / `chromium`）> Windows 上默认 `msedge` > 其他平台用 Playwright 自带的 Chromium。
- **桌面版（npm runtime / exe）**：`scripts/build-runtime.ps1` 把 `requirements-aad-browser.txt` 一起装进 site-packages（只装 python 包和自带的 node driver，约 40 MB），**不下载浏览器**，用系统 Edge。`adq doctor` 增加一项检查：「playwright 可导入 / Edge 可启动」（失败只报 warning）。
- **Docker**：`backend/Dockerfile` 安装 `requirements-aad-browser.txt`，并执行 `playwright install --with-deps chromium`（镜像大约增加 300–400 MB）。是否默认安装，用 build arg `WITH_AAD_BROWSER=1`（默认开启）控制。
- `.env.example` 补充 `AIDBQUERY_PLAYWRIGHT_CHANNEL`、`AIDBQUERY_GENAIHUB_INSECURE_TLS`、`AIDBQUERY_AAD_DEBUG_DIR` 的说明。

---

## 7. 安全

- 密码、TOTP、refresh token 全部用现有 Fernet 加密（密钥在用户目录，不随安装包分发）；access token 只放内存。
- API 响应、日志、SSE 事件中**不得**出现密码、TOTP、access/refresh token；日志里的账号只记录域名前 2 个字符加掩码。
- 浏览器始终以无头模式运行，使用独立的临时 profile，结束后删除。不复用用户的 Edge profile，避免读取用户 cookie。
- 隐藏 WebAuthn 只是让 AAD 提供它本来就允许的「其他登录方式」，不绕过服务端策略。如果租户强制要求防钓鱼 MFA，会明确报 `PASSKEY_REQUIRED`（与 smoke-test 一致）。
- 建议使用专用账号，不要用个人主账号（文档提示，不强制）。

---

## 8. 测试与验收

### 8.1 自动化测试（新增 `backend/tests/`，pytest + respx mock httpx）

- `llm_client`：OpenAI 兼容配置构造出的请求与改造前逐字段一致；GenAI Hub 的 URL 路由（gaih → openai，纯名 → onprem）、`max_completion_tokens` 改写、GPT-5/6 去掉 temperature
- `token_manager`：剩余时间大于 5 分钟时复用；即将过期时用 refresh；`invalid_grant` 后 ROPC 重登；device_browser 抛出 `LoginRequired`；并发 10 个 `get_token` 只触发一次刷新
- `catalog`：过滤 claude / embedding / codex / 弃用部署
- `device_login`：`authorization_pending` → `slow_down` → 成功的轮询序列；超时
- ROPC 错误码映射
- 移植 smoke-test 已有的 `totp_now` 测试向量

### 8.2 手工验收（QA 环境，真实账号）

1. ROPC：新建 GenAI Hub/QA 配置 → 登录并加载模型 → 选 `gaih-gpt-5-1` → 测试连接成功 → AI 查询正常完成（含 tool calling 多轮）
2. 浏览器自动登录：同上，桌面版使用系统 Edge；Docker 版使用 Chromium
3. 续期：手动把内存 token 的过期时间改为 1 分钟后（调试接口或日志验证），AI 查询过程中能自动刷新，没有中断
4. 重启应用后，不需要重新登录即可直接查询（refresh token 持久化生效）
5. 退出登录后再查询，得到明确的「请重新登录」提示
6. 现有 OpenAI 兼容配置的回归：创建、测试、AI 查询、提示词增强行为不变
7. `gaih-claude-*` 在下拉中不出现，手填时保存被拒绝

---

## 9. M0 实测结论（2026-12-05，QA，真实账号）

| # | 项 | 结论 |
|---|---|---|
| R1 | PROD client_id / 授权方式 | `4fc1162a-…` 的 devicecode 端点返回 200，可用；ROPC 被 MFA 拦截（同 R6） |
| R2 | QA device code | 可用（`verification_uri=https://login.microsoft.com/device`） |
| R3 | refresh token | device code 和 ROPC 都会返回 refresh token，refresh grant 实测成功；进程重启后可用持久化的 refresh token 静默换新 |
| R4 | 参数兼容 | `max_completion_tokens`：所有 chat 模型都接受；`max_tokens`：GPT-5/6 返回 400。`temperature=0.1`：GPT-5.1 / 4.1 / DeepSeek / Kimi / on-prem 都接受，**GPT-6 只接受 1**。stream + tools：GPT-5.1 / 4.1 / DeepSeek / Kimi / on-prem 正常；**`gaih-gpt-6*` 在 chat/completions 上不支持 function tools**（400），因此在下拉中标注「不支持工具调用」，测试连接也会给出提示 |
| R5 | devicelogin 页面 | 实际流程：输入 code → 邮箱 → Authenticator 推送页 → Sign in another way → Use my password → 密码 → 选择「Use a verification code」→ TOTP → **「Approve sign-in on another device」防钓鱼确认页**（必须点 `Approve`；默认焦点是「This wasn't me」，不能按 Enter）→ 完成。整个过程约 30 秒 |
| R6 | ROPC | 测试账号返回 `AADSTS50076`（需要 MFA），因此 UI 默认选「浏览器自动登录」 |
| R7 | 模型目录结构 | `[{name, type, properties:{capabilities:{chatCompletion:"true",…}, provisioningState}}]`；`type=external` 表示 on-prem（走 `/onprem/v1`），`type=ai-foundry-anthropic` 表示 Claude。过滤后剩 38 个可用 chat 模型 |
| R8 | 网络 | 开发机不在 CEP 内网时，`api-gw.genaihub.*.volvogroup.net` DNS 无法解析；External 网关可用。按决策 D3 预设只保留 CEP，非内网时用 `AIDBQUERY_GENAIHUB_<ENV>_BASE_URL` 覆盖（见 `.env.example`） |

实施中的补充：

- 编辑表单增加「清除已保存的 TOTP 密钥」（`clear_totp_secret`），否则 TOTP 只能改不能删。
- `role=alert` 在 AAD 页面也用于展示 MFA 提示，不能一律当作错误；浏览器登录只把非提示类文字视为错误。
- AAD 邮箱页的 DOM 里也存在「可见」的密码框，所以判断步骤时以邮箱框是否为空为准。

---

## 10. 实施计划

| 阶段 | 内容 | 预估 |
|---|---|---|
| M0 | §9 可行性验证，输出结论；根据结果修订本 spec | 0.5 天 |
| M1 | 后端：数据迁移、`llm_client` 重构 4 个调用点、`genaihub` 模块（ROPC / refresh / catalog）、API、测试 | 1.5 天 |
| M2 | 后端：Device code + Playwright 登录（移植 smoke-test）、错误码 | 1 天 |
| M3 | 前端：表单、卡片状态、模型下拉、i18n | 1 天 |
| M4 | 打包：requirements-aad-browser、build-runtime、Dockerfile、`adq doctor`、README/.env.example；手工验收 §8.2 | 0.5–1 天 |
