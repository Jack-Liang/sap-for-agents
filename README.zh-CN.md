# sap-for-agents

[English](./README.md) | [简体中文](./README.zh-CN.md)

把 SAP NWRFC SDK 包装成常驻 HTTP 服务，提供 RESTful 接口调用任意 SAP RFC / BAPI。
其他服务无需安装 SAP SDK，发一个 JSON POST 即可调用。

- **技术栈**：Rust（标准库 FFI 直连 `sapnwrfc.dll`）+ axum + tokio + serde
- **零 SDK 依赖客户端**：调用方只要会发 HTTP POST
- **通用接口**：一个端点 `/api/rfc` 描述任意 BAPI，无需为每个 BAPI 写代码
- **面向 AI**：60+ 元数据与操作端点——自描述、函数/全对象搜索、接口/文档/源码、全对象代码导航（where-used/大纲/继承树/历史版本/上下文打包/源码 grep）、透明表+OpenSQL、数据字典语义、短转储排查、**ABAP/RAP/MSAG 代码编辑编排**（create/replace/syntax/meta/批量激活/格式化）、abap/run、AUnit（含覆盖率）/ATC、CTS 传输、包导出/导入、远程调试（断点/栈/变量读写/单步）——Agent 能自服务探索与操作。给 AI 的操作指南见 [`AGENTS.md`](./AGENTS.md)

![网关 Web 首页：粘贴给 AI 的 agents.md 链接、连通性测试与端点列表](docs/images/demo.jpg)

> ⚠️ **风险提示**：本项目是一个**探索性、实验性项目**，主要用于学习、测试与本地开发场景。它未经生产环境的充分打磨，不保证稳定性与正确性，API 可能随时变更。它以所配置 `SAP_USER` 的完整权限开放 RFC 调用能力——使用前请自行评估风险（数据暴露、未授权调用、合规性等）并自行采取防护措施。对生产 SAP 系统使用本项目的风险由使用者自行承担，作者不对使用本项目造成的任何损失负责。

## 目录

- [Quick Start](#quick-start5-分钟跑起来)
- [§1 适用场景与限制](#1-适用场景与限制)
- [§2 配置参考](#2-配置参考)
- [§3 API 参考](#3-api参考) — 含 [3.3 面向 AI 的元数据 API](#33-面向-ai-的元数据-api)
- [§4 调用示例](#4-调用示例)
- [§5 常见 BAPI 速查](#5-常见-bapi-速查)
- [§6 错误处理](#6-错误处理)
- [§7 部署提示](#7-部署提示)
- [§8 架构与限制](#8-架构与限制)
- [§9 Server 端模式](#9-server-端模式被-sap-调用) — 详见 [docs/SERVER_MODE.md](./docs/SERVER_MODE.md)
- [§10 发布新版本](#10-发布新版本维护者)
- [License](#license)

---

## Quick Start（5 分钟跑起来）

> **两个东西都需要**：
> 1. **预编译二进制 / Rust 源码**：提供 HTTP 服务和 SAP 协议绑定代码
> 2. **SAP NWRFC SDK**：SAP 私有 C 库，提供实际的 SAP 通信实现（受版权限制不能随项目分发）
>
> 预编译二进制**省的是装 Rust 工具链 + 23 秒编译**，但**省不掉 SDK**——运行时仍要链接 SAP 库。
>
> 📦 **省事的做法**：把 SAP 下载的**对应平台** zip（如 macOS 上放 `nwrfcsdk-...-darwin-arm64.zip`，Linux 上放 `...-linux-x86_64.zip`）丢进 `nwrfcsdk/lib/` 下任意子目录，启动脚本会自动解压到 `<os>-<arch>/` 正确路径。详见 §「自动安装 SDK」。
>
> ⚠️ zip 必须与当前系统平台匹配（`.dylib`↔macOS、`.so`↔Linux、`.dll`↔Windows）。脚本不校验平台，放错平台的 zip 会导致解压后库文件无法加载。

### 自动安装 SDK（推荐）

`start.sh` / `start.ps1` 会按以下顺序找 SDK：

1. **环境变量 `SAP_SDK_DIR`** —— 指向已安装的 SDK 根目录（最灵活，Docker/CI 常用）
2. **`nwrfcsdk/lib/<os>-<arch>/`** —— 已放好库文件的默认路径
3. **`nwrfcsdk/lib/<任意>/nwrfcsdk-*.zip`** —— 自动识别并解压到正确路径 ✨
4. 都没有 → 报错并清晰指引

最省事：把 SAP 下载的**对应平台** zip 整个丢到 `nwrfcsdk/lib/` 下任意子目录，启动脚本会自动处理。例如（macOS Apple Silicon）：

```
nwrfcsdk/
└── lib/
    └── incoming/                  ← 随便建一个目录
        └── nwrfcsdk-...-darwin-arm64.zip   ← 必须是当前平台的 SDK
```

然后跑 `./start.sh`，脚本会自动：

- 解压 zip
- 识别 zip 内的库文件位置（SAP SDK zip 通常是 `nwrfcsdk/lib/<file>` 无平台子目录）
- 复制到 `nwrfcsdk/lib/darwin-aarch64/`（或对应平台子目录）
- 清理临时文件

解压后的真实路径仍按 SAP 官方约定保留，便于后续更新 SDK。

### 下载预编译二进制（推荐给最终用户）

不用装 Rust，直接用现成二进制：

1. 打开 [GitHub Releases](../../releases) → 选最新 tag
2. 下载对应平台的压缩包：
   - Linux x86_64: `sap_for_agents-x86_64-unknown-linux-gnu.tar.gz`
   - Linux ARM64: `sap_for_agents-aarch64-unknown-linux-gnu.tar.gz`
   - macOS Intel: `sap_for_agents-x86_64-apple-darwin.tar.gz`
   - macOS Apple Silicon: `sap_for_agents-aarch64-apple-darwin.tar.gz`
   - Windows x86_64: `sap_for_agents-x86_64-pc-windows-msvc.zip`
3. 解压，里面有 `sap_for_agents`（或 `.exe`）+ `README.md` + `.env.example` + `nwrfcsdk/` 目录骨架
4. **下载 SAP NWRFC SDK**：到 [SAP Support Portal](https://launchpad.support.sap.com) 注册账号（需 SAP 客户/合作伙伴身份），搜索 `SAP NW RFC SDK`，按平台下载 zip
5. **把 zip 放到 `nwrfcsdk/lib/` 下任意子目录**（如 `nwrfcsdk/lib/incoming/`），启动脚本会自动解压到 `<os>-<arch>/` 正确路径。**注意 zip 必须匹配当前平台**（macOS→`.dylib`、Linux→`.so`、Windows→`.dll`）
6. `cp .env.example .env` 并填 SAP 连接参数
7. 运行：
   - Linux/macOS: `./sap_for_agents`
   - Windows: 双击 `sap_for_agents.exe` 或 PowerShell 启动

> **Windows 用户**：CI 现已自动构建 Windows x86_64 二进制（通过 `.def` 文件生成 stub 导入库绕过 MSVC 链接限制）。解压 zip 后仍需自行放置 `sapnwrfc.dll`，详见第 4–5 步。

### 方式一：本地运行（开发/调试）

```bash
# 1. 安装 Rust（已装可跳过）
#    Windows: winget install Rustlang.Rustup
#    Linux/macOS: curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

# 2. 放置 SAP SDK（平台对应子目录，详见 nwrfcsdk/README.md）
#    Windows: nwrfcsdk/lib/windows-x86_64/   ← 放 sapnwrfc.dll 等
#    Linux:   nwrfcsdk/lib/linux-x86_64/     ← 放 libsapnwrfc.so 等

# 3. 配置连接信息
cp .env.example .env        # 然后编辑 .env 填入 SAP 连接参数

# 4. 一键检查环境并启动（Windows 用 start.ps1，Linux/macOS 用 start.sh）
./start.sh                  # 或：powershell -File start.ps1

# 5. 验证（新开一个终端）
curl http://127.0.0.1:3000/health
# → {"status":"ok","version":"0.24.0"}
```

### 方式二：Docker（部署）

```bash
# 1. 放置 Linux 版 SDK 到 nwrfcsdk/lib/linux-x86_64/（构建期需要）

# 2. 复制并填写配置
cp .env.example .env        # 编辑：填 SAP 连接参数 + SAP_SDK_HOST_PATH（见下）

# 3. 一键起（docker compose 自动 build + run + 挂载 SDK + 注入配置）
docker compose up -d --build

# 4. 验证
curl http://127.0.0.1:3000/health
```

`.env` 里需额外填一项 `SAP_SDK_HOST_PATH`：宿主机上 Linux SDK 目录的**绝对路径**（如 `C:\Users\you\sap-sdk` 或 `/opt/sap/nwrfcsdk`），compose 会把它挂载进容器的 `/app/nwrfcsdk`。该目录结构需与 `nwrfcsdk/` 一致（含 `lib/linux-x86_64/libsapnwrfc.so`）。

### 第一次调用

服务起来后，任何 HTTP 客户端都能调用：

```bash
curl -X POST http://127.0.0.1:3000/api/rfc \
  -H "Content-Type: application/json" \
  -d '{"func_name":"STFC_CONNECTION","inputs":{"REQUTEXT":"hello"},"string_outputs":{"ECHOTEXT":{"max_len":null}}}'
```

> `max_len` 留 `null` —— 服务会自动从 SAP 元数据发现字段长度，不必手填。



## 1. 适用场景与限制

**适用**

- 微服务架构中，让 Python / Node / Java 服务通过 HTTP 调 SAP
- 自动化脚本、ETL、报表后端
- 本地开发调试 BAPI

**能力边界**

| 能力 | 支持情况 |
|---|---|
| 连接 | ✅ 直连（ASHOST），自动重连，优雅停机 |
| 标量输入 | ✅ string/int/float 自动按 JSON 类型派发；BCD/INT8/二进制用显式 `{"type":"...","value":...}` |
| 标量输出 | ✅ `int_outputs`（按 INT 读）/ `string_outputs`（按字符串读，长度可自动发现）/ `auto_outputs`（按元数据真实类型读，保留 INT/FLOAT/INT8/二进制语义） |
| 表参数（TABLES） | ✅ 输入多行 + 输出遍历；字段加 `"auto":true` 后按真实类型读（INT/FLOAT/INT8/Base64），否则按字符串 |
| 顶层结构体参数 | ✅ `struct_inputs` / `struct_outputs`（如 BAPI_USER_CREATE.ADDRESS），输出字段同样支持 `auto` 按真实类型读 |
| BCD/INT8/二进制 输入 | ✅ `{"type":"BCD",...}` / `{"type":"INT8",...}` / `{"type":"BYTES",...}`（BYTES 用 Base64） |
| 元数据自动发现 | ✅ 字段长度缓存，无需手填 max_len（标量/表/结构体输出均生效） |
| API 注册表（Agent 记忆） | ✅ 经网关写入的 remote-enabled 函数自动登记（`GET /api/registry`），后续会话/其他 Agent 直接复用免重探索；条目携带意图、踩坑记录与调用示例，跨重启存活（`SAP_REGISTRY_FILE`） |
| 交付端口（平坦调用） | ✅ `POST /api/invokes/{alias}`——外部系统用扁平 JSON 进/出调用注册接口（键大小写不敏感、输出按真实类型、表行封顶）；契约每次调用**实时读服务器端接口**派生，签名漂移立即跟随（网关启动后改过签名的函数调用得到明确的 `409 SIGNATURE_STALE` 而非瞎猜）；`GET /openapi.json` 提供 published 条目的类型化服务目录，可直接 codegen 客户端 |
| Server 端（被 SAP 回调）| ✅ 配置驱动 webhook 转发（`SAP_ROLE=server`），详见 [§9](#9-server-端模式被-sap-调用) |
| tRFC/qRFC/bgRFC | ❌ 不支持 |
| SSO/SNC 安全登录 | ❌ 仅用户名密码 |

**其他限制**

| 项 | 说明 |
|---|---|
| 并发 | 多连接池（默认 8，`SAP_POOL_SIZE` 可配），不同请求可并行执行 SAP 调用；池耗尽时 acquire 等待上限 `min(120s, 请求超时 - 1s)`，随后返回 `503 POOL_EXHAUSTED`（与 SAP 慢的 504 区分开）。空闲超过 `SAP_POOL_IDLE_VALIDATE_SECS`（默认 30s）的连接借出前先 `RFC_PING` 校验——SAP 端重启造成的僵尸连接在借出时即被丢弃，不再污染空闲后的首批请求。连接/建连失败按错误码有界重试（最多 3 轮、每轮 300ms 退避，重试只用新建连接），SAP 暖机窗口（license 校验等）的瞬断对调用方透明 |
| 字符集 | 通过 UTF-16 桥接 SAP UC，UTF-8 输入输出 |
| 平台 | Windows/Linux/macOS × x86_64/aarch64（`build.rs` 自动选 SDK 子目录） |
| RFC 调用超时 | 单次调用默认 60s（`SAP_REQUEST_TIMEOUT_SECS`），`/api/rfc` 可用 `timeout_secs` per-request 覆盖；超时返回 504。连接池另有 acquire 上限 |

---

## 2. 配置参考

所有配置走环境变量，写在项目根目录 `.env`（已被 gitignore，不会提交）。Quick Start 已涵盖基本用法，本节是完整字段参考。

| 变量 | 必填 | 默认 | 说明 |
|---|:---:|---|---|
| `SAP_ASHOST` | ✅* | — | SAP 应用服务器主机名/IP |
| `SAP_SYSNR` | ✅* | — | 系统号，如 `00` |
| `SAP_CLIENT` | ✅* | — | 集团号，如 `001` |
| `SAP_USER` | ✅* | — | 登录账号 |
| `SAP_PASSWD` | ✅* | — | 登录密码 |

> \* 五个连接变量**要么全有、要么全无**：全有 → 单系统（或 `sap_systems.toml` 存在时的全局默认）；**全无**且无 `sap_systems.toml` → 网关以**未配置模式**照常启动（业务端点返回 `503 SYSTEM_NOT_CONFIGURED`），可经[引导式配置](#引导式配置-v017) API 完成 配置。缺一部分仍然是启动错误。

| 变量 | 必填 | 默认 | 说明 |
|---|:---:|---|---|
| `SAP_LANG` | ❌ | `EN` | 登录语言（也影响文档端点的默认语言） |
| `SAP_LISTEN_ADDR` | ❌ | `127.0.0.1:3000` | HTTP 服务监听地址 |
| `SAP_POOL_SIZE` | ❌ | `8` | SAP 连接池上限（并发调用数），≥1 |
| `SAP_POOL_IDLE_VALIDATE_SECS` | ❌ | `30` | 空闲连接借出前校验阈值（秒）：空闲超过该时长的连接，借出前先 `RFC_PING` 校验（僵尸连接丢弃重建），空闲后的首批请求不再撞 `RFC_INVALID_HANDLE`。`0` = 禁用校验。背景：连接死亡与 SAP 是否重启无关——网关空闲断连策略（`gw/conn_disconnect`，依系统配置而异）、笔记本休眠/唤醒、Docker/VM 暂停恢复、VPN 重连、防火墙/NAT 空闲超时都会**静默**产生半开连接，池端收不到任何通知 |
| `SAP_READ_ONLY` | ❌ | _(关闭)_ | 只读模式（`1`/`true`/`yes`/`on`）：**SAP 对象面默认拒绝**——`/api/adt`、`/api/objects`、`/api/import`、`/api/cts`、`/api/abap/run` 上除 GET/HEAD 外的一切请求返回 `403 READ_ONLY`（未知 POST 动作也拦：fail-closed），外加调试变量写。显式只读动作放行：objects `syntax`/`grep`、`abap/format`、aunit/atc/osql/table-read、调试观察面（断点/栈/步进）。配置面（`/api/setup`、`/api/settings`、`/api/registry`、`/api/admin/**`）与 SAP 执行面（`/api/rfc`、`/api/invokes`、`/mcp`）**不在**此开关范围——网关配置有自己的 admin 门，SAP 端授权才是执行边界。可经 `PUT /api/settings` 运行期切换 |
| `SAP_REQUEST_TIMEOUT_SECS` | ❌ | `60` | 单次 SAP 调用全局超时（秒），≥1；超时返回 504。`/api/rfc` 可用请求体 `timeout_secs` per-request 覆盖 |
| `SAP_MODE` | ❌ | `full` | 运行档位（`runtime`）：网关收缩为纯消费方运行时——只保留 `GET /api/registry`、`POST /api/invokes/{alias}` 与公开页/探针；其余 `/api/*` 与 `/mcp` 返回 `403 RUNTIME_MODE`（见 `/api/version` → `capabilities.mode`）。默认 `full` = Agent 工作台 |
| `SAP_REGISTRY_FILE` | ❌ | `./registry.json` | API 注册表文件（v0.12，Agent 跨会话记忆）：经网关成功写入的 remote-enabled 函数自动登记为 `draft` 条目（`GET /api/registry`）；删除函数对象时条目转墓碑。本地 JSON、跨重启存活、不依赖 SAP；文件损坏时自动备份为 `.corrupt-<时间戳>` 并以空表启动 |
| `SAP_RATE_LIMIT_RPS` | ❌ | _(不限流)_ | `/api` 按调用方 IP 的每秒请求数，≥1 启用；超限返回 429 |
| `SAP_UPDATE_CHECK` | ❌ | _(开启)_ | 新版本检查：启动时与每 24h 向 `api.github.com` 发一个匿名 GET 查询本仓库最新 Release（无遥测、不携带任何用户数据），结果展示在 `/api/version` 的 `latest` 块与首页页脚；设 `off`/`false`/`0`/`no` 可完全关闭（无外联） |
| `SAP_ROLE` | ❌ | `client` | 运行模式：`client`/`server`/`both`（server 模式见 [§9](#9-server-端模式被-sap-调用)） |
| `SAP_SDK_DIR` | ❌ | `./nwrfcsdk` | SDK 根目录（Docker/CI/自定义路径用） |
| `SAP_SYSTEMS_FILE` | ❌ | `./sap_systems.toml` | 多系统配置文件（v0.16）。不存在 → 由上面的 `SAP_*` 变量合成单系统（与旧版行为一致）；存在 → 系统集合完全由该文件定义（`.env` 的 `SAP_ASHOST` 一族被忽略，启动日志有提示）。详见下方[多系统](#多系统-v016) |
| `SAP_SETUP` | ❌ | _(开启)_ | 引导式配置开关（v0.17）：`off`/`false`/`0`/`no` 禁用 `POST /api/setup/system`（Agent 引导配置的写入面返回 `403 SETUP_DISABLED`；公开的 `GET /api/setup` 状态查询保留）。锁定部署可关闭 |
| `SAP_OPEN_BROWSER` | ❌ | _(开启)_ | 自动在默认浏览器打开引导页（v0.17）。**只在未配置模式**生效（双击下载的二进制 → 浏览器自动打开 `http://127.0.0.1:3000/setup`，页面提供可复制的 Agent 交接文字）；已配置的部署从不弹窗。`off` 关闭（服务器/无头环境） |
| `SAP_API_KEY` | ❌ | _(关闭)_ | `/api/*` 的 Bearer token（见 §3 认证一节）；任何非回环部署都应设置。可经 `PUT /api/settings` 运行期切换 |
| `SAP_ADT_BASE_URL` | ❌ | `http://<ashost>:50000` | ADT 通道基地址（`/api/adt/**`、`/api/dumps*`、导航/测试/调试/cts）；显式空串禁用 ADT。按系统覆盖：`sap_systems.toml` 的 `[systems.<name>.adt]` |
| `SAP_DRAIN_SECS` | ❌ | `5` | 优雅停机排空窗口（秒）：`/ready` 转 503 + `Retry-After`，在途请求跑完再退；`0` = 立即停机 |
| `SAP_GATEWAY_FILE` | ❌ | `./sap_gateway.toml` | 热设置落盘文件（`PUT /api/settings` 写入处；明文存 API key——保持 0600） |
| `SAP_OAUTH_STATE_FILE` | ❌ | `./sap_oauth_state.json` | OAuth authorization_code 的 refresh token 存放处（BTP trial 流程；0600） |
| `SAP_SDK_HOST_PATH` | ❌ | — | 仅 Docker：Linux SDK 目录在**宿主机**的绝对路径，挂载进容器 `/app/nwrfcsdk`（见上文 Docker 一节） |

> **生产部署提示**：不要把 `.env` 放进镜像层。用容器编排系统的密钥注入（K8s Secret / Docker Swarm secret）替代。

### 引导式配置（v0.17）

启动不再要求先有配置文件。无 `sap_systems.toml` 且无 `SAP_*` 连接变量时，网关以**未配置模式**启动——进程活着、端口监听着，业务端点统一返回 `503 SYSTEM_NOT_CONFIGURED`——随后由 Agent（或你本人）通过 HTTP 完成配置：

```bash
# 缺什么 + 该问用户哪些字段（公开端点）
curl http://127.0.0.1:3000/api/setup

# 写入一个系统：校验 → 真实试连 → 落盘 → 热加载，全程无需重启
curl -X POST http://127.0.0.1:3000/api/setup/system -H "Content-Type: application/json" \
  -d '{"name":"a4h","ashost":"vhcala4h","sysnr":"00","client":"001",
       "user":"developer","passwd":"${SAP_A4H_PASSWD}"}'
```

写入天然防呆：连接参数校验通过**且真实 RFC 建连成功**之前，任何东西都不落盘（主机/密码错误 → `502 SETUP_CONNECT_FAILED`，文件原样未动）。成功后追加进 `sap_systems.toml`（已有条目保留）并立即热加载；首个系统自动成为默认系统，之后可随时同法追加。错误码：`409 SETUP_NAME_EXISTS` / `409 SYSTEM_SYSID_CONFLICT`、`403 SETUP_DISABLED`（部署方设了 `SAP_SETUP=off`）。完整的 Agent 引导流程见 [AGENTS.zh-CN.md](./AGENTS.zh-CN.md) →「首次启动引导」。

**零点击上手**：在桌面机器上，解压预编译二进制后**双击运行**即是全部——网关以未配置模式启动并**自动在浏览器打开** `http://127.0.0.1:3000/setup`，页面上有一段为 AI 助手准备好的复制即用文字（网关地址已自动填入）。把它粘给 Claude Code / Cursor / Copilot CLI，回答几个问题，配置完成的瞬间页面自动变绿。`SAP_OPEN_BROWSER=off` 可关闭弹窗（服务器/无头环境）；已配置的部署从不自动打开。

### 多系统（v0.16）

一个网关进程可以**同时连接 N 个 SAP 系统**。在 `sap_systems.toml` 里定义（模板见 `sap_systems.toml.example`；路径由 `SAP_SYSTEMS_FILE` 指定）：

```toml
[systems.a4h]
ashost = "vhcala4h"
sysnr  = "00"
client = "001"
default = true                    # 无前缀路径路由到此系统（必须恰好一个）

[systems.a4h.auth.basic]
user = "developer"
passwd = "${SAP_A4H_PASSWD}"      # ${VAR} 环境变量插值——密钥留在 .env，本文件可入库

[systems.prd]
ashost = "sap-prd.example.com"
sysnr  = "10"
client = "100"
pool_size = 4                     # 每系统可选覆盖（缺省用 .env 全局值）
read_only = true                  # 例如：生产系统只读、开发系统可写

[systems.prd.auth.basic]
user = "rfc_gateway"
passwd = "${SAP_PRD_PASSWD}"
```

凭据放每系统的 `[systems.{名字}.auth.*]` 块里（`basic` / `sso2` / `plugin` / `oauth` 主通道互斥，可选 `snc` 叠加）——v0.21 起平铺 `user`/`passwd` 字段已移除。SSO/SNC/OAuth/插件形态见 `sap_systems.toml.example` 与 [AGENTS.md §13](./AGENTS.zh-CN.md)。注意 TOML 表作用域：系统标量键（`default`、`pool_size`、`read_only`…）必须写在它自己的 `auth`/`adt` 子表头**之前**。

**与 `.env` 的关系**——三层优先级：内置默认 ← `.env`（网关级开关：监听地址、API key、限流、runtime 档位…；以及池大小/超时/只读/ADT 的全局默认）← toml 每系统字段。连接参数二选一：toml 存在则系统集合完全由它定义；不存在则由 `SAP_*` 合成名为 `default` 的单系统（存量部署零改动）。

**URL 形态**：无前缀路径仍路由到默认系统；每个 `/api/*` 端点都有作用域形态——`/api/s/{系统名}/rfc`、`/api/s/prd/functions/ZFOO`、`/api/s/prd/ready`。`GET /api/systems` 列出全部。注册表条目携带 `system` 字段，平坦端口 `/api/invokes/{alias}` 按条目路由。MCP 工具接受可选 `system` 参数。

**同一系统的多个 client 没问题**：多条目同 `ashost`/`sysnr`、不同 `client` 完全支持（SAP 仓库对象跨 client、签名必然一致；各条目仍有独立的池 / ADT / 注册表命名空间）。

**硬性限制**：**不同后端**不得共用同一 SYSID——SDK 描述符缓存按 SYSID 分区，两台主机应答同一个 SID（克隆的开发容器！）会静默用对方的签名编组数据。网关首连时登记 SYSID，跨后端冲突系统被隔离（`503 SYSTEM_SYSID_CONFLICT`；同后端条目豁免）。

---


## 3. API 参考

### 认证（可选）

设置环境变量 `SAP_API_KEY` 后，所有 `/api/*` 业务端点要求请求头 `Authorization: Bearer <token>`；未设置则免鉴权（本机默认）。探针 `/health`、`/ready`、`/api/version` 与公开页 `/`、`/agents.md` 始终免鉴权。

```bash
# 启用认证（生成一个长随机串）
export SAP_API_KEY=$(openssl rand -hex 32)

# 调用时带 token
curl -H "Authorization: Bearer $SAP_API_KEY" \
  http://127.0.0.1:3000/api/functions/BAPI_USER_GETLIST
```

> ⚠️ 一旦把服务暴露到网络（`SAP_LISTEN_ADDR=0.0.0.0` 或 Docker 部署），**务必**设置 `SAP_API_KEY`。否则任何能访问端口的人都能以 `SAP_USER` 的权限调用任意 RFC。失败返回 `401 {"error":{"code":401,"key":"AUTH_INVALID","message":"..."}}` + `WWW-Authenticate: Bearer`。

### 3.1 健康检查与就绪探针

提供两个语义不同的探针端点：

#### `GET /health` —— liveness（进程存活）

不触碰 SAP，秒回，用于判断进程是否存活。

```json
{ "status": "ok", "version": "0.10.0" }
```

#### `GET /ready` —— readiness（SAP 可达）

借连接池调用 SAP 标准函数 `RFC_PING`（带 5s 超时）验证后端可达。

- 成功：`200 { "status": "ready", "sap": "ok" }`
- SAP 不可达 / 超时：`503 { "status": "unavailable" | "timeout", ... }`

编排系统（K8s 等）建议：`/health` 作 livenessProbe（进程挂了才重启），`/ready` 作 readinessProbe（连不上 SAP 仅摘流等待恢复）。

#### `GET /metrics` —— Prometheus 指标（免鉴权）

返回 Prometheus 文本格式指标，供 Prometheus / Grafana 等采集系统抓取：

- `pool_idle` / `pool_total` / `pool_max` —— 连接池空闲 / 已建总数 / 上限
- `rfc_calls_total{func,result}` —— RFC 调用计数（按 函数 × 成功/失败）
- `rfc_call_duration_ms{func}` —— 调用耗时直方图（含 p50/p90/p99）

> 免鉴权（运维探针，与 `/health` `/ready` 同类）。若公网部署，需在反向代理层保护。

#### `GET /api/version` —— 版本与能力自描述（公开）

一次调用回答 Agent 原本要撞 401/403/503/429 才能发现的一切：网关版本 + git 提交号（构建时带未提交改动则带 `-dirty` 后缀）、能力开关、目标 SAP 系统信息。

```json
{
  "name": "sap-for-agents",
  "version": "0.24.0",
  "commit": "332f225",
  "capabilities": { "mode": "full", "auth": false, "read_only": false, "adt": true, "debug": true, "registry": true, "setup": true, "rate_limit_rps": null },
  "latest": { "version": "0.25.0", "url": "https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.25.0", "update_available": true },
  "sap": { "sysid": "A4H", "release": "816", "host": "vhcala4h", "os": "Linux", "destination": "vhcala4hci_A4H_00", "client": "001" }
}
```

- 本地部分（版本/commit/能力开关）不碰 SAP、永不失败；`sap` 块首次调用经 `RFC_SYSTEM_INFO` 懒加载并缓存整个进程生命周期，SAP 不可达时为 `null`（带 `sap_error`），端点仍返回 200。
- `latest` 来自后台任务对 GitHub Releases 的检查（启动时 + 每 24h 一次匿名 GET，无遥测，`SAP_UPDATE_CHECK=off` 可关）：尚未取到/已禁用/不可达时为 `null`；有更新时首页页脚也会出现"可更新"徽标。
- `sap.release` 是内核/Basis 版本号，不区分 ECC 与 S/4HANA（判定 S/4 请查 `CVERS` 表的 `S4CORE` 组件）。
- 刻意免鉴权：Agent 需要在拿到 token 之前知道 `capabilities.auth`（要不要 token）。公网部署若介意暴露 SAP 主机名，请在反向代理层保护。

---

### 3.2 `POST /api/rfc`

通用 RFC 调用。请求体描述要调哪个函数、传什么参数、要读哪些输出。

#### 请求体字段

| 字段 | 类型 | 必填 | 说明 |
|---|---|:---:|---|
| `func_name` | string | ✅ | SAP 函数模块名，如 `BAPI_USER_GETLIST` |
| `inputs` | object | ❌ | 标量输入参数：参数名 → 值（隐式：字符串→CHARS、整数→INT、浮点→FLOAT） |
| `table_inputs` | object | ❌ | 表输入参数：表名 → 行数组；每行是 字段名 → 值 |
| `struct_inputs` | object | ❌ | 顶层结构体输入：结构体名 → {字段名 → 值}（如 `ADDRESS`） |
| `int_outputs` | string[] | ❌ | 要读取的整型输出参数名列表（按 SAP `INT` 读） |
| `string_outputs` | object | ❌ | 要读取的字符串输出参数：参数名 → 最大长度。`max_len` 留 `null` 时由服务端从元数据自动发现 |
| `auto_outputs` | string[] | ❌ | 要按元数据真实类型读的标量输出参数名（INT→整数、FLOAT→浮点、INT8→i64、BCD→字符串、BYTE/XSTRING→Base64） |
| `table_outputs` | object | ❌ | 要读取的输出表：表名 → 字段对象数组 `{"name":"...","max_len":...,"auto":...}`（`auto:true` 时按真实类型读，默认 false） |
| `struct_outputs` | object | ❌ | 要读取的顶层结构体输出：结构体名 → 字段对象数组（同 `table_outputs` 的字段规则） |
| `read_return` | bool | ❌ | 是否自动读取 BAPI 通用 `RETURN` 消息表，默认 `false` |
| `timeout_secs` | u64? | ❌ | 本次调用超时秒数（≥1 生效）；不传/传 0 用全局 `SAP_REQUEST_TIMEOUT_SECS`（默认 60s），超时返回 504。供慢接口（批量 BAPI、大表查询）自主放宽 |

**值类型规则**（`inputs` / `table_inputs` / `struct_inputs` 的字段值）：

- JSON 字符串 → SAP `CHARS`（如 `"X"`, `"D*"`）
- JSON 整数   → SAP `INT`（如 `50`）
- JSON 浮点   → SAP `FLOAT`（如 `123.45`）
- 显式类型（用于 BCD/INT8/二进制）：`{"type":"BCD","value":"999.99"}`、`{"type":"INT8","value":9876543210}`、`{"type":"BYTES","value":"<Base64>"}`

类型由调用方通过 JSON 字面量或显式 `type` 决定，服务端不猜。

#### 响应体

```jsonc
{
  "func": "BAPI_USER_GETLIST",                // 回显函数名
  "scalars": {                                 // 标量输出
    "ROWS": 50,                                //   int_outputs / auto_outputs → JSON 整数
    "ECHOTEXT": "Hello",                       //   string_outputs → JSON 字符串
    "BIG_ID": 9876543210                       //   auto_outputs（INT8）→ JSON 整数
  },
  "tables": {                                  // 表输出：表名 → 行数组
    "USERLIST": [
      // auto:false（默认）→ 字段值为字符串；auto:true → 按真实类型（整数/浮点/Base64）
      { "USERNAME": "DEVELOPER", "ROWCOUNT": 42 }
    ]
  },
  "structs": {                                 // 顶层结构体输出（struct_outputs 声明时出现，类型规则同 tables）
    "ADDRESS": { "FIRSTNAME": "Dev", "LASTNAME": "User" }
  },
  "return_table": [                            // 仅当 read_return=true 且存在 RETURN 表时（字段统一字符串）
    { "TYPE": "S", "ID": "01", "NUMBER": "123", "MESSAGE": "..." }
  ]
}
```

> 💡 **表/结构体输出的类型控制**：字段默认按字符串读（向后兼容）。给字段加 `"auto":true` 后，服务端按 DDIC 真实类型选择 getter（INT→整数、FLOAT→浮点、INT8→i64、BYTE/XSTRING→Base64、其余→字符串），保留数值/二进制语义。

> 契约之外的顶层键（如拼错的 `table_input`）**不会被拒绝**，但会在响应的 `unknown_fields` 数组里回显——参数似乎没生效时先查它。

未读取的字段（如没传 `table_outputs`）在响应中对应键**不出现**（`tables` 为空对象）。

---

### 3.3 面向 AI 的元数据 API

AI/Agent 自服务面：发现函数、理解参数、查数据字典、读文档、看源码、读表数据、排查短转储、**修改代码**、运行/测试/检查代码、远程调试。典型工作流：**自描述（`/api/version`）→ 搜索 → 查接口 → 查文档 → 看源码 → 调用**。给 AI 的完整操作指南见 [`AGENTS.md`](./AGENTS.md)；下表是核心速查。

| 端点 | 用途 | 示例 |
|------|------|------|
| `GET /api/version` | 开局先自描述：版本/commit + 能力开关（鉴权/只读/ADT/限流）+ SAP sysid/release（公开、缓存） | `/api/version` |
| `POST /api/functions/search` | 按通配符搜索函数 | `{"pattern":"BAPI_USER_*","max_results":10}` |
| `GET /api/objects/search?q=X` | 全对象类型快速搜索（ADT quick search；词尾自动补 `*`），结果可直接喂 `ANY /api/adt/:path` | `/api/objects/search?q=BAPIRET2` |
| `GET /api/functions/:name` | 查函数完整接口（参数/类型/方向/嵌套字段） | `/api/functions/BAPI_USER_GET_DETAIL` |
| `GET /api/functions/:name/doc` | 查文档（短文本+SE37长文档+参数说明） | `/api/functions/BAPI_USER_GET_DETAIL/doc?lang=EN` |
| `GET /api/functions/:name/source` | 读函数 ABAP 源码（怎么实现的）；`?prologue=true` 附带所调 `CALL FUNCTION` 目标的紧凑签名 | `/api/functions/STFC_CONNECTION/source?prologue=true` |
| `GET /api/functions/:name/where-used` | 谁在调用：哪些程序/函数组引用了它（需要 SAP 使用索引；试用系统可能为空） | `/api/functions/BAPI_USER_GETLIST/where-used` |
| `GET /api/programs/:name/source` | 读程序/报表/include 源码 | `/api/programs/RSBDCOS0/source` |
| `POST /api/table/read` | 读透明表数据（封装 RFC_READ_TABLE） | `{"table":"T000","fields":["MANDT","MTEXT"]}` |
| `POST /api/table/osql` | OpenSQL SELECT 走 ADT 数据预览——`RFC_READ_TABLE` 拒读的池表/JOIN 都能查，无 512 字节行上限 | `{"sql":"select mandt, cccategory from t000","rows":10}` |
| `GET /api/ddic/type/:name` | 查 DDIC 结构/表字段定义 | `/api/ddic/type/BAPIRET2` |
| `GET /api/ddic/field/:table/:field` | 查字段语义（数据元素/域/固定值） | `/api/ddic/field/BAPIRET2/TYPE` |
| `GET /api/dumps` | 短转储结构化列表（解析自 ADT Atom feed） | `/api/dumps?limit=50` |
| `GET /api/dumps/grouped` | 按（错误类型、终止程序）聚合——什么在反复失败 | `/api/dumps/grouped` |
| `GET /api/dumps/:key/detail` | 单个转储的解析详情：头表/终止点/调用栈 | `/api/dumps/<key>/detail` |
| `POST /api/objects/:type/:name/create` | 创建 ABAP/RAP/DDIC/MSAG 对象（`prog`/`incl`/`class`/`intf`/`func`/`fugr`/`cds`/`dcl`/`bdef`/`srvd`/`srvb`/`msag`/`tabl`/`stru`/`package`；可带首版 `source` 一步写入+激活——on-prem 默认包 `$TMP`，ABAP Cloud Trial 建议传 `devclass=ZLOCAL`） | `{"description":"...","source":"REPORT z..."}` |
| `PUT /api/objects/:type/:name/source` | 全量写源码（锁→写→解锁→激活一体；支持 `create:true` 自动创建） | `{"source":"REPORT z..."}` |
| `POST /api/objects/:type/:name/replace` | AI 式唯一匹配查找替换 + 激活（匹配容忍阶梯：精确 → CRLF 归一 → 末行 \n 修剪 → 大小写不敏感唯一匹配） | `{"old_string":"...","new_string":"..."}` |
| `POST /api/objects/:type/:name/syntax` | 语法检查（不写库，源码内嵌提交） | `{"source":"REPORT z..."}` |
| `GET /api/objects/:type/:name/meta` | 写入前探查 exists / locked / active / author（一次往返） | `/api/objects/prog/ZFOO/meta` |
| `POST`·`DELETE /api/objects/srvb/:name/publish` | 发布 / 取消发布 RAP Service Binding（自动识别 OData V2 / V4） | `/api/objects/srvb/ZUI_DEMO_B/publish` |
| `GET`·`PUT /api/objects/msag/:name/messages` | 结构化读写 Message Class（`MSAG`）消息条目 | `/api/objects/msag/ZMSG/messages` |
| `GET /api/objects/:type/:name/where-used` · `outline` · `hierarchy` · `versions` · `context` | 只读 ADT 代码导航：全对象类型引用查询、结构大纲、类/接口继承树、历史版本、以及目标源码 + 依赖裁剪 Public API 打包 | `/api/objects/class/ZCL_MINE/context` |
| `POST /api/objects/grep` · `POST /api/objects/activate` · `POST /api/abap/format` | 纯 ADT 跨对象/按包源码 grep；无状态跨依赖批量激活；SAP Pretty-Printer 格式化 | `{"package":"ZPKG","pattern":"SELECT"}` |
| `ANY /api/adt/:path` | ADT REST 通用代理（1:1 透传 `/sap/bc/adt/**`）：dump 正文、类源码等 Eclipse ADT 暴露的一切资源；写方法 CSRF 自动处理 | `/api/adt/runtime/dumps` |
| `POST /api/functions/:name/invoke` | 类型化调用：函数名来自路径，请求体与 `/api/rfc` 同构（免填 `func_name`） | `{"inputs":{"REQUTEXT":"hi"}}` |
| `POST /api/abap/run` | 跑一段 ABAP（临时 classrun 类 → 激活 → 执行 → 自动删除） | `{"source":"out->write( 'hi' )."}` |
| `POST /api/tests/aunit` | 跑 ABAP Unit 测试（json / junit4 / raw——可直接接 CI；可选 `coverage:true` + `include_statements:true` 采集覆盖率） | `{"objects":[{"type":"class","name":"ZCL_MINE"}],"format":"json","coverage":true}` |
| `POST /api/atc/run` | 跑 ATC 检查（发现项 JSON） | `{"objects":[{"type":"class","name":"ZCL_MINE"}]}` |
| `GET`·`POST`·`PUT`·`DELETE /api/cts/requests…` | 列出 / 创建 / 读取 / 改名 / 释放 / 删除 CTS 传输请求 | `/api/cts/requests?status=D` |
| `GET /api/export/package/:devclass` · `POST /api/import/package/:devclass` | 包快照为 abapGit 风格 zip / 装回系统（依赖有序、两阶段激活） | `/api/export/package/ZAGT_TEST?manifest=true` |
| `POST`·`GET`·`PUT`·`DELETE /api/debug/**` | 远程 ABAP 调试器：断点 / 会话监听 / 调用栈 / **变量读写** / 单步放行（只读系统可观察）——详见 AGENTS.zh-CN.md §14 | `POST /api/debug/breakpoints` |
| `GET /openapi.json` | 全网关 OpenAPI 3.0.3 规范（免鉴权公开页）：62 路径 + 36 schema + 认证方案，喂给代码生成器 / Postman / Agent 工具注册表 | `/openapi.json` |
| `GET /api/openapi?functions=A,B` | 动态规范：按 `functions` 列表从 DDIC 元数据为每个 BAPI 生成类型化 operation（参数/类型/嵌套字段全展开，指向 `{name}/invoke`；一次 ≤50 个） | `/api/openapi?functions=BAPI_USER_GETLIST` |
| `POST /mcp` | MCP 服务器（Model Context Protocol）：24 个工具面向 Claude 等 Agent——网关自描述/搜索/接口/文档/调用/源码/DDIC/转储/语法/引用/代码导航/批量激活/格式化/写入/调试。无状态 Streamable HTTP 上的 JSON-RPC | `POST /mcp`，body `{"method":"tools/list"}` |
| `GET /docs` | 交互式 API 文档（Redoc 渲染 `/openapi.json`） | `/docs` |

端到端示例（列出用户）：
```bash
# 1. 搜函数 → 2. 查接口(发现 EXPORT 表 USERLIST) → 3. 调用
curl http://127.0.0.1:3000/api/functions/BAPI_USER_GETLIST
curl -X POST http://127.0.0.1:3000/api/rfc -H "Content-Type: application/json" \
  -d '{"func_name":"BAPI_USER_GETLIST","table_outputs":{"USERLIST":[{"name":"USERNAME","max_len":12}]},"read_return":true}'
```

> **约束**
> - DDIC 类型查询(端点 4/5)对**结构**普遍可用；**透明表**(如 MARA)视目标系统 DDIC 配置可能 `NOT_FOUND`。
> - 长文档(端点 3)依赖 `DOCU_GET`，个别系统未启用时 `long_text` 为空，但参数描述仍可用。
> - `fixed_values` 对理解状态码/枚举字段的合法取值特别有用。
> - `/api/dumps*` 端点需要启用 ADT（`SAP_ADT_BASE_URL`），否则与 ADT 代理一样返回 503 `ADT_DISABLED`。详情解析按英文标签匹配——非英文 logon 系统上字段返回空而非错值（需要原文走 `/api/adt/runtime/dump/{key}/formatted`）。列表/聚合端点只解析结构化 Atom feed，零详情请求。
> - 源码端点（`/api/functions/:name/source`、`/api/programs/:name/source`）先走 RPY 系 RFC，失败（NOT_FOUND 除外）自动降级 ADT 重读；响应的 `source_via` 字段（`rfc`/`adt`）标明来源。行宽超 72 字符的源码在部分系统上会让 RPY 路径失败——降级即为此而设（v0.5.1 起）。
> - 写端点（`/api/objects/**`）在单次请求内编排完整 ADT 序列（有状态会话 → 锁 → 写 → 解锁 → 激活）；激活失败是逻辑结果（HTTP 200 + `activated.problems[]`），不是传输错误。对象创建、删除、RAP/CDS/MSAG 类型与无状态批量激活均已支持（见 [`AGENTS.zh-CN.md`](./AGENTS.zh-CN.md) §9 与 §15）。

---


## 4. 调用示例

### 4.1 最小连通测试 — `STFC_CONNECTION`

SAP 标准 ping 函数，回显你发的文本。

```bash
curl -X POST http://127.0.0.1:3000/api/rfc \
  -H "Content-Type: application/json" \
  -d '{
    "func_name": "STFC_CONNECTION",
    "inputs": { "REQUTEXT": "Hello from Rust!" },
    "string_outputs": { "ECHOTEXT": 255, "RESPTEXT": 255 }
  }'
```

响应：

```json
{
  "func": "STFC_CONNECTION",
  "scalars": {
    "ECHOTEXT": "Hello from Rust!",
    "RESPTEXT": "SAP R/3 Rel. ..."
  },
  "tables": {}
}
```

### 4.2 读取用户列表 — `BAPI_USER_GETLIST`

```bash
curl -X POST http://127.0.0.1:3000/api/rfc \
  -H "Content-Type: application/json" \
  -d '{
    "func_name": "BAPI_USER_GETLIST",
    "inputs": { "MAX_ROWS": 50, "WITH_USERNAME": "X" },
    "int_outputs": ["ROWS"],
    "table_outputs": {
      "USERLIST": [
        {"name": "USERNAME", "max_len": 12},
        {"name": "FIRSTNAME", "max_len": 40},
        {"name": "LASTNAME",  "max_len": 40}
      ]
    },
    "read_return": true
  }'
```

> `max_len` 也可省略 → 服务端按 SAP 元数据自动发现。例如 `{"name": "USERNAME"}`。

### 4.3 带选择条件 — `BAPI_USER_GETLIST` + `SELECTION_RANGE`

`table_inputs` 演示：过滤用户名以 `D` 开头。

```bash
curl -X POST http://127.0.0.1:3000/api/rfc \
  -H "Content-Type: application/json" \
  -d '{
    "func_name": "BAPI_USER_GETLIST",
    "inputs": { "MAX_ROWS": 10, "WITH_USERNAME": "X" },
    "table_inputs": {
      "SELECTION_RANGE": [
        {
          "PARAMETER": "USERNAME",
          "SIGN": "I",
          "OPTION": "CP",
          "LOW": "D*"
        }
      ]
    },
    "int_outputs": ["ROWS"],
    "table_outputs": {
      "USERLIST": [
        {"name": "USERNAME",  "max_len": 12},
        {"name": "FIRSTNAME", "max_len": 40},
        {"name": "LASTNAME",  "max_len": 40}
      ]
    }
  }'
```

### 4.4 用其他语言调用

**Python (requests)**

```python
import requests
resp = requests.post("http://127.0.0.1:3000/api/rfc", json={
    "func_name": "STFC_CONNECTION",
    "inputs": {"REQUTEXT": "from python"},
    "string_outputs": {"ECHOTEXT": 255},
})
print(resp.json())
```

**Node.js (fetch)**

```js
const r = await fetch("http://127.0.0.1:3000/api/rfc", {
  method: "POST",
  headers: { "Content-Type": "application/json" },
  body: JSON.stringify({
    func_name: "STFC_CONNECTION",
    inputs: { REQUTEXT: "from node" },
    string_outputs: { ECHOTEXT: 255 },
  }),
});
console.log(await r.json());
```

---

## 5. 常见 BAPI 速查

> 下表帮你快速知道哪些字段名该填哪里。具体可用字段需查 SE37 / SAP 官方文档。

| BAPI | inputs | table_inputs | 输出 |
|---|---|---|---|
| `STFC_CONNECTION` | `REQUTEXT` | — | `ECHOTEXT` / `RESPTEXT` (string) |
| `BAPI_USER_GETLIST` | `MAX_ROWS`(int) / `WITH_USERNAME` | `SELECTION_RANGE` | `ROWS`(int) / `USERLIST`(table) |
| `BAPI_USER_GET_DETAIL` | `USERNAME` | — | `ADDRESS`(struct→string) / `RETURN`(table) |
| `BAPI_MATERIAL_GETLIST` | `MAXROWS`(int) | `MATNRSELECTION` | `MATNRLIST`(table) |

调用模式：

- **结构体输入**（如 `ADDRESS`）当前不支持嵌套结构，仅支持表行里的扁平字段。
- **`RETURN` 表**：大多数 BAPI 用 `BAPIRET2` 结构，开启 `read_return: true` 自动解析
  `TYPE` / `ID` / `NUMBER` / `MESSAGE` 四个字段。

---

## 6. 错误处理

### 6.1 HTTP 状态码

服务端按错误来源映射 HTTP 状态码，让调用方能按状态码区分「调用方错误」(4xx) 与「上游错误」(5xx)：

| 状态码 | 触发场景 | 来源 |
|---|---|---|
| `200 OK` | 调用成功；搜索无匹配（`count:0`） | `RFC_OK` (0) |
| `400 Bad Request` | 请求 JSON 不合法；ABAP 消息/异常；参数无效/转换失败；空 pattern | SAP 4/5/20/23；网关 `PATTERN_EMPTY` |
| `401 Unauthorized` | 未带 / 错 token（设了 `SAP_API_KEY` 时） | 网关认证层 `AUTH_INVALID` |
| `403 Forbidden` | SAP 授权检查失败 | SAP 25 |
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

### 6.2 错误响应体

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

| 字段 | 含义 |
|---|---|
| `code` | **HTTP 状态码**（同响应状态行；调用方按此做粗粒度分流）。注意：不是 SAP 内部 RC |
| `key` | 机器码：SAP 错误 key（如 `FU_NOT_FOUND`、`RFC_COMMUNICATION_FAILURE`）或网关 key（`AUTH_INVALID` / `JSON_INVALID` / `RATE_LIMITED` / `METHOD_NOT_ALLOWED` / `ROUTE_NOT_FOUND` / `PATTERN_EMPTY`） |
| `message` | 人读描述（可能含 SAP 原始消息文本） |
| `hint` | 可选的自愈提示（v0.23.1）：已知高频错误的下一步动作——`SIGNATURE_STALE` → `POST /api/admin/reload`；`OBJECT_LOCKED` → 对象可能已挂在另一个传输请求（传该号）或等锁释放；`ADT_DISABLED` → 配置该系统的 `adt.base_url`。无已知提示时缺省 |

> 💡 `code` = HTTP 状态码（SAP 内部 RC 不暴露给调用方）。按 `code` 做粗粒度处理，按 `key` 做精细分支。

**特例：搜索无匹配不是错误。** `POST /api/functions/search` 无结果时返回 `200 {"count":0,"functions":[]}`，不报错。

### 6.3 错误排查思路

1. **看 HTTP 状态码**：4xx 多半是请求参数/ABAP 业务问题（改请求可恢复）；5xx 是 SAP 系统/网络问题
2. **看 `key`**：`RFC_COMMUNICATION_FAILURE` 多半是网络/连接；`RFC_ABAP_EXCEPTION` 是 ABAP 抛错
3. **看 `code` 对照 SDK 头文件 `sapnwrfc.h` 中的 `RFC_RC` 枚举**
4. **本地复现**：把同一个请求体直接对 SAP 系统用 SE37 跑一遍，验证参数名/类型

---

## 7. 部署提示

> **快速部署**：项目提供 `docker-compose.yml`，配好 `.env`（含 `SAP_SDK_HOST_PATH`）后
> `docker compose up -d --build` 即可。详见 [Quick Start](#quick-start5-分钟跑起来)。

### 7.1 `sapnwrfc.dll` 找不到

运行期 Windows 必须能加载 `sapnwrfc.dll`。两种方式：

- **PATH**：把 `nwrfcsdk\lib` 加入系统 `PATH`
- **同目录**：把 `sapnwrfc.dll` 复制到 exe 同级目录

启动时若报「找不到 DLL入口」之类，多半是 PATH 问题。

### 7.2 启动失败：连接相关

```
配置加载失败: 缺少必填环境变量: SAP_ASHOST
```
→ `.env` 没配全，看 [§3](#3-配置)。

```
RFC调用错误(代码: 2)：...
```
连不上 SAP：检查 `ASHOST`/`SYSNR` 网络可达、账号密码、`CLIENT` 集团号。

### 7.3 服务化部署

- 用 systemd / NSSM / Windows Service 把二进制注册为开机自启服务
- 监听 `0.0.0.0:3000` 仅在内网；对外请加反向代理（Nginx）+ 鉴权 + HTTPS
- 建议加 `SAP_LISTEN_ADDR` 限制到内网网卡

### 7.4 信任边界

本服务**不做鉴权**。任何能访问监听端口的调用方都能用配置的 SAP 账号执行任意 RFC。
务必放在受控网络或加一层网关鉴权。

---

## 8. 架构与限制

### 8.1 模块结构

```
src/
├── main.rs           薄可执行入口：tokio 运行时 → sap_for_agents::run()
├── lib.rs            库根：模块树 + 公开入口再导出
├── bootstrap.rs      组合根：.env → 按角色(client/server/both)启动对应模式
│
│   ── FFI / 协议层 ─────────────────────────────────────────────
├── ffi.rs            底层 C FFI 最小绑定（sapnwrfc 函数签名 + RFCTYPE/方向常量）
├── string_utils.rs   UTF-8 ↔ UTF-16(SAP UC) 转换
├── connection.rs     RfcConnection：建连/关闭/取函数/拉参数元数据（unsafe impl Send）
│
│   ── 连接与元数据层 ───────────────────────────────────────────
├── function.rs       RfcFunction/RfcTable/RfcRow：参数读写、表操作 + ScalarReader trait
├── pool.rs           RfcConnectionPool：多连接池 + 自动重连 + acquire 超时
├── metadata.rs       函数/DDIC 元数据缓存（RwLock，自动发现字段长度与类型）
├── discovery.rs      面向 AI 的元数据封装（RFC_FUNCTION_SEARCH/DDIF_FIELDINFO_GET/DOCU_GET）
│
│   ── 系统与配置层 ─────────────────────────────────────────────
├── config.rs         启动期配置：.env → AppConfig（连接参数、监听地址）
├── server_config.rs  server 模式配置：解析 servers.toml（gateway/函数/webhook）
├── systems.rs        多系统：sap_systems.toml 解析 + 每系统句柄（池/ADT/元数据）+ 作用域提取器 + SYSID 查重隔离
├── settings.rs       运行期热设置（三层：hot / apply_on_system_rebuild / apply_on_restart，落盘 sap_gateway.toml）
├── setup.rs          引导式配置：GET /api/setup → POST /api/setup/system（写前试连 → 落盘 → 热加载）
├── auth.rs           /api/* 的可选 Bearer Token 鉴权（SAP_API_KEY，常量时间比对）；探针与文档页始终免鉴权
├── oauth_state.rs    OAuth authorization_code 流的 refresh token 持久化
├── error.rs          RfcError + 按 SAP RC 映射的语义化 HTTP 状态码 + JSON 错误体
├── version.rs        版本与能力自描述 /api/version（本地信息秒回 + SAP 信息懒加载缓存）
│
│   ── 业务域层 ─────────────────────────────────────────────────
├── api.rs            请求/响应 DTO（serde）+ 输入校验
├── invoke_engine.rs  RFC 调用引擎：execute_invoke（填参→invoke→读结果）+ execute_collect 系统感知薄壳
├── invoke.rs         交付端口：POST /api/invokes/{alias} 扁平调用 + 漂移守卫（409 SIGNATURE_STALE）
├── registry.rs       跨会话 API 注册表（本地 JSON；自动登记 + 墓碑 + 跨会话记忆）
├── openapi.rs        GET /openapi.json（数据驱动规范 + published 条目的类型化 operation）
├── mcp.rs            MCP 工具服务 POST /mcp（手写 JSON-RPC 2.0 子集，Streamable HTTP 无状态模式）
├── objects.rs        ABAP 对象写入编排 /api/objects**：锁→写→解锁→激活，一次请求内完成
├── navigate.rs       代码导航：where-used / 大纲 / 继承树 / 历史版本 / 上下文打包 / 源码 grep / 格式化
├── adt.rs            ADT REST 代理 /api/adt/**：透传到 /sap/bc/adt/**，Basic 认证 + CSRF token/会话管理（写方法遇 403 自动重试）
├── dumps.rs          ST22 结构化分析 /api/dumps**：Atom feed 解析、（错误类型×程序）聚合、/formatted 文本 → 头表/终止点/调用栈
├── checks.rs         ABAP Unit + ATC 运行器（建单 → 取回 ID → 取结果的三步流）
├── run.rs            ABAP 临时执行 POST /api/abap/run（临时 classrun 类：建→激活→执行→删）
├── cts.rs            CTS 传输请求（创建 / 查看 / 释放 / 删除）
├── export.rs         包导出（abapGit 风格 zip）+ 对象 meta 动词
├── import.rs         包导入（依赖序创建 + 两阶段激活 + dry_run 预检）
├── debug.rs          远程调试面 /api/debug/**（断点 / 栈 / 变量读写 / 步进）
├── debug_session.rs  调试会话载体（独立 cookie jar + stateful 头，ICF 会话续命）
├── explore.rs        ADT 快搜 GET /api/objects/search + OpenSQL 数据预览 POST /api/table/osql
│
│   ── 运行时核心（业务域与 HTTP 面共用）──────────────────────
├── runtime.rs        SharedState、run_blocking 阻塞执行桥（超时/重试）、审计环、排空状态、限流器、只读/运行档位开关、Prometheus 记录器
│
│   ── HTTP 面层 ───────────────────────────────────────────────
├── server.rs         axum Router 装配 + 中间件（鉴权 / 限流 / runtime 守卫 / 多系统作用域改写 / 按方法+路径的只读分级）
├── server_functions.rs  函数与 DDIC 端点 handler 域（/api/functions/**、/api/ddic/**、源码读取、/api/dumps/**）
├── server_objects.rs    对象写入端点 handler 域（/api/objects/**）
├── rfc_server.rs     server 模式：注册到 Gateway + dispatch 回调 + webhook 转发
│
│   ── 编译期内嵌资源（include_str!）──────────────────────────
├── index.html        首页 HTML 模板，英文（{{BASE_URL}} 占位符）
├── index.zh.html     首页 HTML 模板，中文（按客户端 Accept-Language: zh 选择）
├── setup.html        引导配置控制台，英文
├── setup.zh.html     引导配置控制台，中文
├── docs.html         Redoc 文档页（渲染 /openapi.json）
└── openapi-base.json OpenAPI 3.0.3 规范主体（运行时插值 servers / version / 认证方案）
```

> 依赖方向（v0.25 结构调整后）：`业务域层 → runtime.rs → FFI/连接层`，
> `HTTP 面层` 只做路由与中间件装配。反向依赖（业务域回头依赖 HTTP 层拿
> `run_blocking`/`SharedState`）已拆除——那是"层级倒置"。
> lib/bin 拆分后，单元测试随库编译，进程内 mock ADT 夹具（`test_support.rs`，
> `#[cfg(test)]`）对全部模块的测试可用。

### 8.2 并发模型

```
[HTTP 请求 N] ─▶ axum handler（async）
                  │
                  ├─▶ run_blocking ─▶ spawn_blocking ─▶ [连接池抢一个空闲连接] ─▶ RfcInvoke (FFI)
                  │   (runtime.rs)                     (pool.rs)                      │
                  └─◀──────── await JoinHandle ◀──────────────────────────────────────────┘
```

- **`run_blocking_with_timeout`（`runtime.rs`）**：把 `spawn_blocking + with_connection + Join 错误映射 + tokio::time::timeout` 收敛到一处，所有 RFC 业务 handler 共用
- **为什么用 `spawn_blocking`**：SAP 调用是阻塞 FFI，直接在 tokio worker 上跑会卡住整个运行时
- **连接池（`pool.rs`）**：`RfcConnectionPool` 维护一组可复用连接，空闲时 pop、借出执行、通信类错误（RC=1/2/3/22）丢弃并自动重连。`acquire` 有 120s 总超时上限，池耗尽时不会永久挂起
- **为什么需要 `unsafe impl Send`**：`RfcConnection` 持裸指针非 Send；在 `Mutex` 串行化保护下（每次 `with_connection` 独占一个连接），NWRFC SDK 允许跨线程串行使用同一连接，故 sound
- **池大小**：默认 `SAP_POOL_SIZE=8`，可在 `.env` 调整。请求从池里抢空闲连接，未抢到则等待；连接失败时按需自动重连
- **`/api/adt/**` 路径不走连接池**：完全不碰 RFC FFI 与连接池——纯 async HTTP 透传到 ADT 服务（Basic 认证 + CSRF token/会话管理见 `adt.rs`），与 RFC 端点仅共享鉴权/限流中间件

### 8.3 升级路径

| 需求 | 状态 / 改造方向 |
|---|---|
| 鉴权 | ✅ 已实现（可选 `SAP_API_KEY` Bearer 鉴权，常量时间比对，`auth.rs`；探针与文档页始终免鉴权） |
| 连接池 acquire 超时 | ✅ 已实现（acquire 上限 = `min(120s, 请求超时 − grace)`，池耗尽时以 `503 POOL_EXHAUSTED` 快速失败而非拖过请求超时） |
| 表/结构体输出按真实类型读 | ✅ 已实现（`FieldSpec.auto=true` 时按 INT/FLOAT/INT8/Base64 读） |
| HTTP 错误码语义化 | ✅ 已实现（按 SAP RC 映射 400/403/404/500/502/504，见 [§6.1](#61-http-状态码)） |
| HTTP 输入校验 + DoS 防护 | ✅ 已实现（`validate_func_name` 格式/长度、`max_len` clamp、`table_inputs` 行数上界、`table_outputs`/`read_return` 输出行数上限 10000） |
| FFI 句柄防御 | ✅ 已实现（OpenConnection/CreateFunction/AppendNewRow 等返回值 null 检查） |
| 命名空间函数 `/NS/NAME` | ✅ 已实现（校验放行 + 通配路由分发，v0.4.10 起） |
| ADT REST 代理 | ✅ 已实现（`/api/adt/**` 透传 + 写方法 CSRF 自动处理，v0.4.11 起） |
| ST22 结构化分析 | ✅ 已实现（`/api/dumps` 列表/聚合/详情，解析自 ADT——免去几十万字节原始文本，v0.5.0 起） |
| ABAP 代码修改 | ✅ 已实现（prog/incl/class/intf/func/fugr/cds/tabl/stru/package 的 `PUT source` / `POST replace` / `POST syntax` / `GET source` / `POST create` / `DELETE`——专用 stateful 会话内完整锁→写→激活编排（tabl/stru 走源码化 DDIC 的无锁 etag 乐观并发路径）；ADT-first 创建 + RFC 回退，FM 签名可经源码写入（SEDI 形态）+ `rfc_enabled` 远程启用，v0.6.0 起） |
| 源码依赖前言 | ✅ 已实现（`/api/functions/:name/source?prologue=true` 内联 `CALL FUNCTION` 目标紧凑签名，v0.5.0 起） |
| 按 IP 限流 | ✅ 已实现（可选 `SAP_RATE_LIMIT_RPS`，governor 键控限流器，超限 429） |
| 单次 RFC 执行超时 | ✅ 已实现（`run_blocking_with_timeout` 用 `tokio::time::timeout` 包 `spawn_blocking`；默认 60s / `SAP_REQUEST_TIMEOUT_SECS`，单请求 `timeout_secs`，超时 504） |
| tRFC/qRFC | 暂不支持 |

---

## 9. Server 端模式（被 SAP 调用）

除 client 模式（HTTP→SAP）外，本服务还支持 **server 模式**：让 SAP 通过 RFC 回调本服务，转发到配置的 HTTP webhook，实现「SAP → HTTP」反向代理。适合让 ABAP 调用外部微服务、或把业务事件从 SAP 推送出去。

启用方式：`SAP_ROLE=server`，配合 `servers.toml` 配置 gateway/program_id/函数/webhook。

完整说明（工作原理、SM59 配置、webhook 协议、示例）见 **[`docs/SERVER_MODE.md`](./docs/SERVER_MODE.md)**。

---


## 10. 发布新版本（维护者）

1. 提交所有改动，本地门禁全过（CI 逐条强制）：
   ```bash
   cargo fmt --check                          # 格式门禁（fmt job）
   cargo clippy --all-targets -- -D warnings  # lint 门禁——cargo check/test 不报这些，必跑
   cargo test                                 # 单元测试（无需 SAP）
   cargo build --release
   python3 scripts/check_docs_bilingual.py    # README/AGENTS 中英一致性
   # 有真实 SAP 环境时，额外跑集成测试（tests/，标记 #[ignore]）：
   # DYLD_LIBRARY_PATH=./nwrfcsdk/lib/darwin-aarch64 cargo test -- --ignored
   ```
2. 在 [`CHANGELOG.md`](./CHANGELOG.md) 顶部追加一节（对齐既有条目格式）
3. 更新 `Cargo.toml` 里的 `version` 字段（如 `0.2.0` → `0.3.0`）
4. 打 tag 并推送，CI 自动构建 Linux/macOS/Windows 二进制并上传到 GitHub Release：
   ```bash
   git tag v0.3.0
   git push origin v0.3.0
   ```
5. Windows 二进制由 CI 自动产出（`.def` + `lib.exe` 生成 stub 导入库绕过 MSVC 链接限制），
   无需维护者手工构建。如需本地复现 CI 的 stub 链接，可在「x64 Native Tools Command Prompt」中：
   ```powershell
   lib /def:sapnwrfc.def /machine:x64 /out:nwrfcsdk\lib\windows-x86_64\sapnwrfc.lib
   cargo build --release
   ```

> CI 工作流：[`.github/workflows/release.yml`](./.github/workflows/release.yml)。改动 [build.rs](./build.rs) 让 `SAP_SDK_DIR` 环境变量可指向任意 SDK 安装目录，方便 Docker / CI / 自定义路径使用。

## 致谢与出处

本网关的部分设计与契约吸收自优秀的开源 ABAP 工具——均为宽松许可，Rust 实现全部为原创：

- [abapGit](https://github.com/larshp/abapGit)（MIT）——包导出/导入模型：文件命名 + FULL 目录逻辑、序列化约定、依赖有序创建与两阶段激活（AGENTS.md §10/§11）
- [jfilak/sapcli](https://github.com/jfilak/sapcli)（Apache-2.0）——Agent 运行面的灵感来源：`abap run`、ABAP Unit、ATC、CTS、数据预览与快速搜索端点（§12）
- [oisee/vibing-steampunk](https://github.com/oisee/vibing-steampunk)（MIT）——远程调试面移植了它端到端验证过的 ADT 调试器契约；对象创建 XML 契约也以其为交叉参照（AGENTS.md §9/§14；契约笔记见 `docs/DEBUGGER-CONTRACT.zh-CN.md`）
- [abapify/adt-cli](https://github.com/abapify/adt-cli)（MIT）——代码导航、上下文打包、源码历史版本、AUnit 覆盖率、无状态批量激活、Pretty-Printer、CTS 列表/改名与 RAP/MSAG 对象端点的设计灵感来源（AGENTS.zh-CN.md §9/§12/§15；全部 ADT 端点均在 SAP A4H 816 上实测验证并以 Rust 原创实现）

## License

本项目基于 [MIT License](LICENSE) 开源。

> **关于 SAP NWRFC SDK**：本项目链接了 SAP 私有 SDK（[`build.rs`](./build.rs)），其使用受你与 SAP 之间的协议约束。MIT 协议仅适用于本仓库源码，不延伸至 SDK 本身。

> **商标声明**：本项目为独立维护的社区项目，与 SAP SE 无隶属、认可或赞助关系。文中提及的 "SAP" 及其他 SAP 产品名称为 SAP SE 的商标或注册商标，仅用于描述互操作性。
