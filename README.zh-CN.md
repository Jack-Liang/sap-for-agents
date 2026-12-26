# sap-for-agents

[English](./README.md) | [简体中文](./README.zh-CN.md)

AI 原生的 SAP 网关：长驻 HTTP 服务，让 AI Agent——以及任何 HTTP 客户端——端到端地操作 SAP 系统。调用任意 RFC/BAPI、读取表数据与 ST22 转储、导航并**编写 ABAP 代码**、跑测试、管理传输请求、导入导出包、乃至远程调试——调用方无需安装 SAP 客户端，也无需 NWRFC SDK。

- **技术栈**：Rust（SAP NWRFC SDK 之上的手写 FFI）+ axum + tokio + serde
- **一个端点通吃任意 BAPI**：`/api/rfc` 用 JSON 描述调用——没有 per-BAPI 胶水代码，调用方无需安装 SDK
- **不只是调用方，是开发工作台**：ABAP/RAP/MSAG 写编排（锁→写→激活一次请求完成，带描述门禁保证对象有文档）、全对象导航（where-used/outline/hierarchy/versions/context/grep）、AUnit（含覆盖率）/ATC（含 quickfix）、CTS 传输请求、包与单对象导入导出、结构化转储分诊、远程调试
- **为 Agent 而设计**：自描述 + 全端点目录、MCP 服务器（内置工具 + prompts + 插件工具；实时计数见首页）、跨会话 API 注册表 + 面向外部消费方的平坦交付端口、多系统（一个网关 ↔ N 个 SAP 系统）、首次启动零配置引导

面向 AI 的操作手册在 [`AGENTS.zh-CN.md`](./AGENTS.zh-CN.md)。

> **Agent Skill**:[Jack-Liang/sap-for-agents-skills](https://github.com/Jack-Liang/sap-for-agents-skills) —— 把本网关封装为 Agent Skill,面向任意支持的 AI 编程工具(Claude Code、Codex CLI、Cursor 等;技能文档:安装引导、全端点参考、ABAP 对象写编排),装好即用,无需手动喂文档。

![网关 Web UI 截图：可粘给 AI 的 agents.md 链接、连通性检查与端点清单](docs/images/demo.jpg)

> ⚠️ **风险提示**：HTTP API 契约（`/api/**`）**自 v1.0.0 起稳定**（首个正式版——破坏性变更只进 minor 版本，且提前一个版本告警）。契约之外，这仍是一个**实验性项目**，主要面向学习、测试与本地开发场景：未经生产加固，不保证稳定性与正确性。它以所配置 `SAP_USER` 的完整权限授予 RFC 访问——使用前请自行评估风险（数据暴露、未授权调用、合规等）并采取防护措施。对生产 SAP 系统使用风险自负，作者对由此产生的任何损失不承担责任。

## 文档地图

| 文件 | 内容 |
|---|---|
| [`AGENTS.zh-CN.md`](./AGENTS.zh-CN.md) | **面向 AI Agent 的操作手册**——全端点走查、避坑、工作流（另有英文 `AGENTS.md`） |
| [`docs/CONFIGURATION.md`](./docs/CONFIGURATION.md)（英文） | 全量环境变量参考 + 引导式配置 + 多系统 `sap_systems.toml` |
| [`docs/EXAMPLES.md`](./docs/EXAMPLES.md)（英文） | `/api/rfc` 请求/响应契约 + 调用示例 + BAPI 速查 |
| [`docs/ARCHITECTURE.md`](./docs/ARCHITECTURE.md)（英文） | 模块结构、并发模型、升级路径 |
| [`docs/DEPLOYMENT.md`](./docs/DEPLOYMENT.md)（英文） | 部署建议、Windows DLL 说明、信任边界 |
| [`docs/RELEASING.md`](./docs/RELEASING.md)（英文） | 维护者发版清单 |
| [`docs/SERVER_MODE.md`](./docs/SERVER_MODE.md) | Server 模式详解（SAP → HTTP 回调） |
| [`docs/ISSUE-GUIDE.zh-CN.md`](./docs/ISSUE-GUIDE.zh-CN.md) | 人与 AI 的异常上报共同指引（确定性复现 → 自愈项排除 → 证据块 → 强制脱敏） |
| 运行中网关的 `/` · `/setup` · `/logs` · `/docs` | 统一 Web 外壳（无刷新路由）：首页、配置台、审计日志页、交互式 Redoc；`/openapi.json` = 机器可读 OpenAPI 3.0.3 规范 |

## 目录

- [快速开始](#快速开始)
- [§1 适用场景与边界](#1-适用场景与边界)
- [§2 配置](#2-配置)
- [§3 API](#3-api)
- [§4 错误处理](#4-错误处理)
- [§5 部署](#5-部署)
- [§6 架构](#6-架构)
- [§7 Server 模式（被 SAP 调用）](#7-server-模式被-sap-调用)
- [§8 发布新版本（维护者）](#8-发布新版本维护者)
- [许可证](#许可证)

---

## 快速开始

> **需要两样东西：**
> 1. **预编译二进制 / Rust 源码**：提供 HTTP 服务与 SAP 协议绑定代码
> 2. **SAP NWRFC SDK**：SAP 专有 C 库，提供真正的 SAP 通信实现（因许可限制无法随项目分发）

### 自动安装 SDK（推荐）

`start.sh` / `start.ps1` 按以下顺序查找 SDK：

1. **环境变量 `SAP_SDK_DIR`**——指向已安装的 SDK 根目录（最灵活；Docker/CI 常用）
2. **`nwrfcsdk/lib/<os>-<arch>/`**——默认路径，库文件已就位
3. **`nwrfcsdk/lib/<任意>/nwrfcsdk-*.zip`**——自动探测并解压到正确路径 ✨
4. 都没有 → 报错并给出清晰指引

最省事：把从 SAP 下载的**匹配当前平台**的 zip 整个丢到 `nwrfcsdk/lib/` 下任意子目录，然后 `./start.sh`——脚本自动解压、定位库文件、复制到 `nwrfcsdk/lib/<os>-<arch>/` 并清理临时文件。⚠️ zip 必须匹配当前平台（`.dylib`↔macOS，`.so`↔Linux，`.dll`↔Windows）。

### 源码运行

```bash
# 1. 安装 Rust（已装可跳过）
#    Windows: winget install Rustlang.Rustup
#    Linux/macOS: curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

# 2. 配置连接参数
cp .env.example .env        # 然后编辑 .env，填入 SAP 连接参数

# 3. 一键环境检查并启动（Windows 用 start.ps1，Linux/macOS 用 start.sh）
./start.sh                  # 或: powershell -File start.ps1

# 4. 验证（新开一个终端）
curl http://127.0.0.1:3000/health
# → {"status":"ok","version":"1.0.0"}
```

### 下载预编译二进制（无需 Rust）

1. 打开 [GitHub Releases](../../releases) → 选最新 tag
2. 下载对应平台压缩包（`x86_64`/`aarch64` × `linux-gnu`/`apple-darwin`/`windows-msvc`）；里面有 `sap_for_agents`（或 `.exe`）+ `README.md` + `.env.example` + `nwrfcsdk/` 目录骨架
3. **下载 SAP NWRFC SDK**：在 [SAP Support Portal](https://launchpad.support.sap.com) 注册账号（需 SAP 客户/合作伙伴身份），搜 `SAP NW RFC SDK`，下载对应平台 zip，放进 `nwrfcsdk/lib/` 下任意子目录（启动脚本自动解压）
4. `cp .env.example .env`，填入 SAP 连接参数，运行二进制

> **Windows**：CI 自动构建 Windows x86_64 二进制（`.def` 文件生成 stub 导入库绕过 MSVC 链接限制）。解压后仍需自行放置 `sapnwrfc.dll`——见 [`docs/DEPLOYMENT.md`](./docs/DEPLOYMENT.md)。

### 方式二：Docker（部署）

```bash
# 1. 复制并填写配置
cp .env.example .env        # 编辑：填 SAP 连接参数 + SAP_SDK_HOST_PATH（见下）

# 2. 一键起（docker compose 自动构建 + 运行 + 挂载 SDK + 注入配置）
docker compose up -d --build

# 3. 验证
curl http://127.0.0.1:3000/health
```

`.env` 里要多加一项：`SAP_SDK_HOST_PATH`——Linux SDK 目录在**宿主机**上的绝对路径（如 `/opt/sap/nwrfcsdk`）。compose 会把它挂载到容器 `/app/nwrfcsdk`。该目录布局必须与 `nwrfcsdk/` 一致（含 `lib/linux-x86_64/libsapnwrfc.so`）。

### 第一次调用

服务起来后，任何 HTTP 客户端都能调：

```bash
curl -X POST http://127.0.0.1:3000/api/rfc \
  -H "Content-Type: application/json" \
  -d '{"func_name":"STFC_CONNECTION","inputs":{"REQUTEXT":"hello"},"string_outputs":{"ECHOTEXT":{"max_len":null}}}'
```

> `max_len` 填 `null` 即可——服务会从 SAP 元数据自动探测字段长度，不用手工填。更多示例：[`docs/EXAMPLES.md`](./docs/EXAMPLES.md)。

---

## 1. 适用场景与边界

**适合**

- 让 Python / Node / Java 微服务通过 HTTP 调 SAP 的架构
- 自动化脚本、ETL、报表后端
- BAPI 的本地开发与调试

**能力边界**

| 能力 | 支持 |
|---|---|
| 连接 | ✅ 直连（ASHOST）、自动重连、优雅停机 |
| 标量入参 | ✅ string/int/float 按 JSON 类型自动分发；BCD/INT8/二进制用显式 `{"type":"...","value":...}` |
| 标量出参 | ✅ `int_outputs`（按 INT 读）/ `string_outputs`（按 string 读，长度可自动探测）/ `auto_outputs`（按元数据真类型读，保留 INT/FLOAT/INT8/二进制语义） |
| 表参数（TABLES） | ✅ 多行输入 + 输出遍历；`"auto":true` 字段按真类型读（INT/FLOAT/INT8/Base64），否则按 string |
| 顶层结构参数 | ✅ `struct_inputs` / `struct_outputs`（如 BAPI_USER_CREATE.ADDRESS）；输出字段同样支持 `auto` 真类型读取 |
| BCD/INT8/二进制入参 | ✅ `{"type":"BCD",...}` / `{"type":"INT8",...}` / `{"type":"BYTES",...}`（BYTES 走 Base64） |
| 元数据自动探测 | ✅ 字段长度缓存，无需手工 `max_len`（标量/表/结构输出都适用） |
| API 注册表（Agent 记忆） | ✅ 经网关写出的每个 remote-enabled FM 自动登记（`GET /api/registry`），后续会话/Agent 复用而非重新探索；条目带 intent、避坑与调用示例，重启保留（`SAP_REGISTRY_FILE`） |
| 交付端口（平坦调用） | ✅ `POST /api/invokes/{alias}`——已登记 API 可被外部系统平坦 JSON 调用（键名大小写不敏感、真类型输出、行数上限）；契约从**服务端实时接口**推导（15s 短缓存；网关侧写入立即失效），签名漂移最迟在该窗口内跟随（调用签名在网关之外被改过的函数返回明确的 `409 SIGNATURE_STALE` 而非瞎猜）；`GET /openapi.json` 输出已发布条目的类型化服务目录供代码生成 |
| Server 模式（被 SAP 回调） | ✅ 配置驱动的 webhook 转发（`SAP_ROLE=server`）；见 [§7](#7-server-模式被-sap-调用) |
| tRFC/qRFC/bgRFC | ⬜ 不支持 |
| SSO/SNC 安全登录 | ⬜ 仅用户名/密码 |

**其他限制**

| 项 | 说明 |
|---|---|
| 并发 | 多连接池（默认 8，`SAP_POOL_SIZE` 可调）；不同请求的 SAP 调用并行执行；池耗尽时 `acquire` 最多等 `min(120s, 请求超时 - 1s)` 然后以 `503 POOL_EXHAUSTED` 失败（与慢调用的 504 区分）。空闲超过 `SAP_POOL_IDLE_VALIDATE_SECS`（默认 30s）的连接出借前 `RFC_PING` 校验——SAP 侧重启丢弃的僵尸连接在出借时被拦下，不再污染首批请求。连接/建连失败按错误码重试（最多 3 轮、300ms 退避；重试必用全新连接），SAP 预热窗口（license 检查、CPIC 半就绪）对调用方透明 |
| 字符集 | SAP UC 走 UTF-16 桥接；输入输出 UTF-8 |
| 平台 | Windows/Linux/macOS × x86_64/aarch64（`build.rs` 自动选 SDK 子目录） |
| RFC 调用超时 | 默认单次 60s（`SAP_REQUEST_TIMEOUT_SECS`）；`/api/rfc` 支持请求内 `timeout_secs` 覆盖；超时返回 504。连接池另有 acquire 上限 |

---

## 2. 配置

五个连接变量即最小可用配置（`.env`）：

| 变量 | 说明 |
|---|---|
| `SAP_ASHOST` | SAP 应用服务器主机名/IP |
| `SAP_SYSNR` | 系统编号，如 `00` |
| `SAP_CLIENT` | 客户号，如 `001` |
| `SAP_USER` | 登录账号 |
| `SAP_PASSWD` | 登录密码 |

> 五项**全有或全无**：全不设且无 `sap_systems.toml` → 网关以**未配置模式**启动（业务端点统一返回 `503 SYSTEM_NOT_CONFIGURED`），可通过[引导式配置](./docs/CONFIGURATION.md#guided-setup-v017) API 完成 HTTP 配置。

连接参数之外还有约 20 个网关变量：监听地址、连接池、超时、鉴权（`SAP_API_KEY`）、只读模式、运行档位、限流、审计噪音排除（`SAP_AUDIT_EXCLUDE`）、热设置/注册表/OAuth 状态文件——**全量字段参考**在 [`docs/CONFIGURATION.md`](./docs/CONFIGURATION.md)，同文件还含**引导式配置流程**与**多系统** `sap_systems.toml` 格式（一个进程连 N 个 SAP 系统；按系统 `auth` 块支持 basic / SSO2 / OAuth / plugin + SNC；SYSID 冲突隔离）。运行期可热改的设置见 [AGENTS.zh-CN.md](./AGENTS.zh-CN.md) →「运行期网关设置」。

---

## 3. API

### 认证（可选）

设置 `SAP_API_KEY` 后，所有 `/api/*` 业务端点要求请求头 `Authorization: Bearer <token>`；不设则服务免鉴权（本机默认）。探针 `/health`、`/ready`、`/api/version` 与公开页 `/`、`/agents.md`、`/openapi.json` 永远开放。

> ⚠️ 一旦把服务暴露到网络（`SAP_LISTEN_ADDR=0.0.0.0` 或 Docker 部署），**务必**设置 `SAP_API_KEY`。否则任何能访问端口的人都能以 `SAP_USER` 的权限调用任意 RFC。失败返回 `401 {"error":{"code":401,"key":"AUTH_INVALID","message":"..."}}` + `WWW-Authenticate: Bearer`。

### 探针

- `GET /health`——活性探测，不碰 SAP：`{"status":"ok","version":"1.0.0"}`
- `GET /ready`——就绪探测，从池借连接跑 `RFC_PING`（5s 超时）：`{"status":"ready","sap":"ok"}`，SAP 不可达返回 503（K8s 建议：`/health` 做存活探针，`/ready` 做就绪探针）
- `GET /metrics`——Prometheus 文本格式（池 gauge、RFC 调用计数/延迟直方图；免鉴权）
- `GET /api/version`——自描述：网关版本 + git 提交号、能力开关（`mode`/`auth`/`read_only`/`adt`/`debug`/`registry`/`setup`/`rate_limit_rps`）、最新版本检查、懒加载缓存的 SAP sysid/release。刻意免鉴权：Agent 需要在拿到 token 前知道 `capabilities.auth`

### 核心端点

| 端点 | 用途 |
|------|------|
| `POST /api/rfc` | 通用 RFC/BAPI 调用（契约与示例：[`docs/EXAMPLES.md`](./docs/EXAMPLES.md)） |
| `POST /api/functions/search` · `GET /api/functions/{*name}` | 通配符搜函数；查看函数完整接口（另有 `/doc`、`/source?prologue=true`、`/where-used`） |
| `POST /api/functions/{name}/invoke` | 类型化调用：函数名在路径上，请求体与 `/api/rfc` 一致（免 `func_name`） |
| `GET /api/objects/{type}/{name}/meta` · `source` · `where-used` · `outline` · `hierarchy` · `versions` · `context` | 对象检视与只读导航（写入前先看：存在/锁定/激活/作者/描述） |
| `POST /api/objects/{type}/{name}/create` · `replace` · `syntax` · `PUT …/source` · `DELETE …` | ABAP/RAP/MSAG 代码修改编排：锁→写→解锁→激活在一次请求内完成；**描述门禁**（v1.0.0）：$TMP 之外建对象必须带真实描述（照抄对象名被拒）、DDL 必须带 `@EndUserText.label`、public 方法声明必须带 ABAP Doc 短文本——否则 `400 CREATE_DESC_NAME_ONLY` / `DDL_LABEL_REQUIRED` / `METHOD_DOC_REQUIRED` |
| `POST /api/invokes/{alias}` | 交付端口：已登记 API 平坦 JSON 调用（免 SAP 方言）；`GET /api/invokes/audit` 查近期调用 |
| `POST /api/abap/run` · `POST /api/tests/aunit` · `POST /api/atc/run` | 跑 ABAP 片段；ABAP Unit（含覆盖率）；ATC 检查 |
| `GET`·`POST`·`PUT`·`DELETE /api/cts/requests…` | CTS 传输请求（创建/读取/改名/释放/删除） |
| `GET /api/export/package/{devclass}` · `POST /api/import/package/{devclass}` | 包快照为 abapGit 风格 zip / 装回系统 |
| `POST`·`GET`·`PUT`·`DELETE /api/debug/**` | 远程 ABAP 调试器（断点/栈/变量读写/单步） |
| `GET /openapi.json` · `GET /docs` · `POST /mcp` | OpenAPI 3.0.3 规范（静态路径 + 已发布条目的类型化操作）；Redoc 界面；MCP 服务器（无状态 Streamable HTTP：工具 + 内置 prompts + 插件工具） |

**完整端点走查**——每个参数、每个坑、可复制示例——在 [`AGENTS.zh-CN.md`](./AGENTS.zh-CN.md)；交互式类型化参考在 `/docs`（Redoc 渲染 `/openapi.json`）；`/api/rfc` 请求体契约与示例在 [`docs/EXAMPLES.md`](./docs/EXAMPLES.md)。

---

## 4. 错误处理

服务端按错误来源映射 HTTP 状态码，让调用方能区分「调用方错误」(4xx) 与「上游错误」(5xx)：

| 状态码 | 触发场景 | 来源 |
|---|---|---|
| `200 OK` | 调用成功；搜索无匹配（`count:0`） | `RFC_OK` (0) |
| `400 Bad Request` | 请求 JSON 不合法；ABAP 消息/异常；参数无效/转换失败；空 pattern；描述门禁拒绝（缺描述/懒描述、DDL label、方法文档） | SAP 4/5/20/23；网关 `PATTERN_EMPTY` / `CREATE_DESC_NAME_ONLY` / `DDL_LABEL_REQUIRED` / `METHOD_DOC_REQUIRED` |
| `401 Unauthorized` | 未带 / 错 token（设了 `SAP_API_KEY` 时） | 网关认证层 `AUTH_INVALID` |
| `403 Forbidden` | SAP 授权检查失败；只读模式写端点；运行档位锁定；setup 开关 | SAP 25；网关 `READ_ONLY` / `RUNTIME_MODE` / `SETUP_DISABLED` / `SETUP_LOCKED` |
| `404 Not Found` | 函数 / DDIC 不存在；路由不存在 | SAP 17，或 SAP 5 + key `FU_NOT_FOUND`/`NOT_FOUND`；网关 `ROUTE_NOT_FOUND` |
| `405 Method Not Allowed` | 方法不匹配（如 POST 到 GET 端点） | 网关路由层 `METHOD_NOT_ALLOWED` |
| `409 Conflict` | 对象被他人/他会话锁定（EU510）；交付端口签名漂移；setup 系统名已存在；对象不可经 ADT 修改；并发调试会话 | 网关 `OBJECT_LOCKED` / `SIGNATURE_STALE` / `SETUP_NAME_EXISTS` / `OBJECT_NOT_MODIFIABLE` / `DEBUG_SESSION_EXISTS` |
| `412 Precondition Failed` | 无锁 DDIC 写入的 etag 冲突（读取后源码被改过；重读再试） | 网关 `ETAG_CONFLICT` |
| `422 Unprocessable Entity` | 请求体缺必填字段 | axum 反序列化 `JSON_INVALID` |
| `429 Too Many Requests` | 限流超限（`SAP_RATE_LIMIT_RPS`） | 网关限流层 `RATE_LIMITED` |
| `500 Internal Server Error` | ABAP 运行时失败、内存不足、未知 | SAP 3/11 等 |
| `502 Bad Gateway` | 通信失败、连接被对端关闭 | SAP 1/6 |
| `503 Service Unavailable` | SAP 不可达 / 未配置 / SYSID 冲突隔离；ADT 未启用；连接池耗尽；未鉴权开放部署的 setup 写锁定 | 网关 `SYSTEM_UNREACHABLE` / `SYSTEM_NOT_CONFIGURED` / `SYSTEM_SYSID_CONFLICT` / `ADT_DISABLED` / `POOL_EXHAUSTED` / `SETUP_LOCKED` |
| `504 Gateway Timeout` | SAP 侧超时；网关全局 / per-request 超时 | SAP 9；网关超时 |

所有错误统一为：

```json
{
  "error": {
    "code": 409,
    "key": "SIGNATURE_STALE",
    "message": "...",
    "hint": "SDK 函数描述符缓存滞后于最新签名；调用 POST /api/admin/reload 刷新缓存（无需重启进程）"
  }
}
```

- `code`——**HTTP 状态码**（同响应状态行；非 SAP 内部 RC）。按 `code` 粗分流，按 `key` 细分支
- `key`——机器码：SAP 错误 key（如 `FU_NOT_FOUND`）或网关 key（`AUTH_INVALID` / `JSON_INVALID` / `RATE_LIMITED` / `METHOD_NOT_ALLOWED` / `ROUTE_NOT_FOUND` / `PATTERN_EMPTY`）
- `message`——人读描述（可能含 SAP 原始消息文本）
- `hint`——可选的自愈提示（v0.23.1）：已知高频错误的下一步动作——`SIGNATURE_STALE` → `POST /api/admin/reload`；`OBJECT_LOCKED` → 对象可能已挂在另一个传输请求（传该号）或等锁释放；`ADT_DISABLED` → 配置该系统的 `adt.base_url`。无已知提示时缺省

> 特例：搜索无匹配不是错误。`POST /api/functions/search` 无结果返回 `200 {"count":0,"functions":[]}`。

---

## 5. 部署

服务注册（systemd / NSSM / Windows Service）、反向代理 + HTTPS 建议、Windows `sapnwrfc.dll` 加载说明、连接失败排障与信任边界：[`docs/DEPLOYMENT.md`](./docs/DEPLOYMENT.md)。一句话版本：**本服务自身不做鉴权——任何能访问监听端口的人都能以所配置 SAP 账号执行任意 RFC；务必加 `SAP_API_KEY` 和/或受控网络。**

---

## 6. 架构

模块结构（lib/bin 拆分 + 分层地图）、并发模型（`spawn_blocking` + 连接池 + `unsafe impl Send` 为何健全）、已实现的升级路径：[`docs/ARCHITECTURE.md`](./docs/ARCHITECTURE.md)。一句话版本：`业务域层 → runtime.rs → FFI/连接层`，HTTP 面只做路由与中间件装配；`/api/adt/**` 完全绕开 RFC 池，是纯异步 HTTP 透传。

---

## 7. Server 模式（被 SAP 调用）

除 client 模式（HTTP→SAP）外，还支持 **server 模式**：SAP 通过 RFC 回调本服务，调用被转发到配置的 HTTP webhook——实现「SAP → HTTP」反向代理。适合让 ABAP 调外部微服务、或把业务事件推出 SAP。

启用方式：`SAP_ROLE=server`，配合 `servers.toml`（配置网关/program_id/函数/webhook）。

完整细节（原理、SM59 配置、webhook 协议、示例）见 **[`docs/SERVER_MODE.md`](./docs/SERVER_MODE.md)**。

---

## 8. 发布新版本（维护者）

完整清单（本地门禁、CHANGELOG、版本号含 `Cargo.lock`、打 tag 推送、CI 产物、notes）在 [`docs/RELEASING.md`](./docs/RELEASING.md)。

## 致谢与出处

本网关的部分设计与契约吸收自优秀的开源 ABAP 工具——均为宽松许可，Rust 实现全部为原创：

- [abapGit](https://github.com/larshp/abapGit)（MIT）——包导出/导入模型：文件命名 + FULL 目录逻辑、序列化约定、依赖有序创建与两阶段激活（AGENTS.md §10/§11）
- [jfilak/sapcli](https://github.com/jfilak/sapcli)（Apache-2.0）——Agent 运行面灵感来源：`abap run`、ABAP Unit、ATC、CTS、数据预览与快搜端点（§12）
- [oisee/vibing-steampunk](https://github.com/oisee/vibing-steampunk)（MIT）——远程调试面移植了它端到端验证过的 ADT 调试器契约，对象创建 XML 契约也与它交叉核对（AGENTS.md §9/§14；契约笔记在 `docs/DEBUGGER-CONTRACT.zh-CN.md`）
- [timkoehne/abap-adt-mcp](https://github.com/timkoehne/abap-adt-mcp)（MIT）——v1.0.0 功能对标基准：ATC quickfix / cloud readiness / 重构 / 补全 / 方法级源码 / SAT 追踪 / 日志点 / 命名令牌与策略等面对其工具面设计（Rust 实现全部原创）
- [abapify/adt-cli](https://github.com/abapify/adt-cli)（MIT）——代码导航、上下文打包、源码历史、AUnit 覆盖率、无状态批量激活、Pretty-Printer、CTS 列表/改名、RAP/MSAG 对象端点的灵感来源（AGENTS.md §9/§12/§15；每个 ADT 端点都在 SAP A4H 816 真机验证过，Rust 实现全部原创）

## 许可证

本项目以 [MIT License](LICENSE) 开源。

> **关于 SAP NWRFC SDK**：本项目链接 SAP 专有 SDK（[`build.rs`](./build.rs)），其使用受你与 SAP 的协议约束；MIT 许可证仅覆盖本仓库源码，不延伸至 SDK 本身。

> **商标**：这是一个独立的社区维护项目，与 SAP SE 无关联、未获其背书或赞助。文中提及的 "SAP" 及其他 SAP 产品名称是 SAP SE 的注册商标，仅用于描述互操作性。
