# abapGit 插件统一发版计划（v0.26.0）· v3

状态：**已评审待实施**（2026-12-07 v3：27/28 合并统一为 **v0.26.0** 一个发版——26 从未发版号空闲，且旧 26 内容本待修；Cargo.toml 仍在 0.25.0、CHANGELOG 为 Unreleased，零回填成本）
上游基线：abapGit master `zif_abapgit_version=>c_abap_version = '1.134.0'`（2026-12 克隆，本地 `/tmp/abapgit-src`）

发版范围一句话：**旧 26 的单对象导出/导入（换桥重构 + ICM 根治）+ repos 插件 + 激活根治 + 插件架构（地基 + 生态层）**，一次 minor 全量交付。

## 0. 定位与两条前提（用户拍板）

**可选插件**：把系统内已装的 abapGit 的仓库生命周期（注册/列表/状态/pull/push）变成 AI 可直接调用的网关端点。装不装、开不开都不影响 sap-for-agents 任何既有功能。

| # | 前提 | 设计含义 |
|---|------|----------|
| 1 | **abapGit 的代码我们不动**，最多写外围补丁——补丁基于 abapGit 的代码实现，**安装插件时装上就能用** | 插件允许携带 SAP 侧 Z 对象（桥接包）：只调用 abapGit 公共 API、不改它一行；桥包随插件自装（用网关自己的 import 管线，自吃狗粮） |
| 2 | **abapGit 稳定更新**、少有破坏性变更；若有，要能**简单兼容** | 桥类是唯一的漂移隔离层：网关契约（op 名 + JSON 形状）是网关自有协议，abapGit API 变更只动桥类一个文件；桥每次响应自报 `bridge_version` + `abapgit_version`，漂移可见 |

三个已拍板决策（不变）：default-on + 优雅降级；pull 双入口（import `mode=pull` 保留 + repos 薄别名）；凭据 per-call 注入。

**插件化定位**：abapGit 桥插件是**插件架构的第一个实例**——本版同时交付插件地基**与生态层**（manifest + 注册表 + 桥安装机制 + 通用瘦插件分发器 + zip 安装），见 §8。

## 1. 源码研究结论（v1 结论继续有效）

以下 API 结论是**桥类内部要调的东西**，与传输层（classrun → 桥）无关，全部继续成立：

- **生命周期** `zcl_abapgit_repo_srv`（`src/repo/`）：`new_online` 自包含全流程（包占用/URL 重复校验 → 分支解析网络调用 → 落库 COMMIT → 首连 refresh → 失败自动补偿删除）；`delete` = 纯元数据注销（master 348–362 行实证）；`list` / `get_repo_from_package` / `is_repo_installed` 现成
- **凭据** `zcl_abapgit_login_manager`（`src/http/`）：`set_basic(uri,user,pass)` / `set_bearer(uri,token)` 会话内存表；headless 无凭据**报错不悬挂**（auth_required / popup 后台失败 / 'Unauthorized access'）→ 统一映射 401；push 永远需要凭据
- **push** `zif_abapgit_repo_push~push(ty_comment{committer,author,comment,time}, zcl_abapgit_stage)`，工厂入口 `zcl_abapgit_repo_factory=>get_repo_push`；远端领先 → 非快进拒绝 → 409
- **stage/status** `stage_logic->get` → `ty_stage_files{local,remote,status}`（`files:"changed"` 机械翻译源）；`status_calc~calculate_status` → `ty_result{obj_type,obj_name,inactive,path,filename,match,lstate,rstate,packmove}`
- **版本探测**：主锁 = `cl_abap_classdescr=>describe_by_name` 反射存在性；版本号只上报不门禁
- 四个雷不变：popup 弹框路径、`new_online` 双 COMMIT、`folder_logic` 远端 dot 优先、login_manager 会话内存
- ⚠️ `repo_srv->delete` A4H 实装版"疑连对象删"（上游 master 是纯元数据删除）——见 §6 M1 验收

## 2. 架构 v2：SAP 侧桥接补丁（替代 classrun 传输）

### 2.1 为什么换传输层

v0.26 的 abapGit 调用全部走 **per-call classrun**：每次调用生成一个临时类 → 锁 → 激活 → 新会话运行 → 删除。两个直接后果：

1. **ICM 拒连根因**：批量导出/导入循环时每调用强制新 ABAP 会话，DEVELOPER 会话撞顶 → ICM 拒新连接（v0.26 会话风暴红线 + ICM 过载诊断实证）。这是机制问题，调参缓解不了。
2. **模板工程脆**：几百行 ABAP 以字符串模板生成、`@PLACEHOLDER@` 注入（import_object.rs 约 660 行模板机器），dot 补丁、语言版本注入都是字符串手术，每加一个 abapGit 调用点都要再造一段模板。

前提 1 允许装外围补丁 → 传输层整个换掉：**一个常驻桥包，装一次，之后每次调用是普通 RFC**（复用网关现有连接池——持久连接、按需重建、有退避）。没有临时对象、没有 per-call 激活、没有新 ICM 会话。**ICM 是根治不是缓解。**

### 2.2 桥包内容（SAP 侧唯一新增物）

包 `ZSFA_BRIDGE`（devclass 可配，transport 可选）：

| 对象 | 职责 |
|------|------|
| `ZCL_SFA_ABAPGIT_BRIDGE` | 全部逻辑：每 op 一个静态方法，入参出参 string（JSON，沿用 classrun 已验证的转义→base64 协议）；内部调用 abapGit 公共 API；`zcx_abapgit_exception` 统一捕获转结构化错误；自报 `bridge_version` + 探到的 `abapgit_version`。dot 补丁、语言版本注入、凭据 set_basic/set_bearer 注入全部写在这类里——从字符串模板变成可测试的真 ABAP |
| `Z_SFA_BRIDGE`（RFC FM） | 唯一对外入口：`IV_OP, IV_PAYLOAD, EV_RESULT, EV_CODE` 分发器。网关经现有 RFC 通道调用（内部专用调用模块，复用 connection 池，不走 `/api/rfc` JSON 面） |

**前提 1 合规**：桥只调用公共 API（repo_srv / repo_push / stage_logic / status_calc / login_manager / serialize / deserialize），零修改、零增强点。
**前提 2 合规**：漂移兼容 = 桥类一个文件更新后重新 import；网关端点契约零变化。

### 2.3 桥包安装（"装上就能用"）

- **源码进仓库**：`bridge/` 目录以 abapGit 文件格式（.abap + .xml）维护，网关二进制 `include_str!` 内嵌 → 零外部文件
- **自装**：首次插件调用探测桥不存在（describe_by_name）→ 自动 `POST /api/import/object`（内部直调，不经 HTTP）安装桥包 → 再执行本次请求。显式端点 `POST /api/repos/install-bridge` 兜底
- **升级**：桥 `bridge_version` 低于二进制内嵌版本 → 提示重装（同一条 import 路径，overwrite）
- **read_only 系统**：装桥是写 → 插件诚实不可用（503 带指引），native 引擎继续服务既有 export/import
- **自吃狗粮红利**：每次发版桥包都过一遍自家 import 管线，import 回归测试白得

### 2.4 ICM 纪律（残留约束收窄）

classrun 只剩 `/api/abap/run`（一次性跑用户片段，非批量形态，不是 ICM 元凶）。abapGit 相关全路径零 classrun。批量操作（repo 列表 + status、包级导出）仍在一次 RFC 内完成。

## 3. v0.26 代码处置（定案：换引擎，不是重写）

原则：**契约层是对的（保留），classrun 模板机器是错的（删除）**。端点形状、响应结构、read-back 验证、native 引擎都是实战验证过的资产。

| 代码 | 处置 | 理由 |
|------|------|------|
| `export.rs`（包导出，native） | **保留原样** | 无 classrun、无 ICM 问题；备份/diff 价值独立存在 |
| `export_object.rs` 响应组装 + native 引擎 + probe_cached | **保留**（probe 扩展为"桥存在性"） | json/zip/xml 三格式、sha256、meta 面是验证过的契约 |
| `export_object.rs` abapgit 引擎（SERIALIZE_TEMPLATE + classrun） | **删除，换桥 op `serialize`** | ICM 元凶之一；模板 → 桥内真 ABAP |
| `import.rs`（包导入管线） | **保留** | 依赖排序 + 两相激活 + 重试；同时就是桥包自身的安装器 |
| `import_object.rs` native 引擎（parse→写管线→read-back 验证） | **保留，默认引擎** | 2026-12-07 第三方仓库 17/17 实战收敛；"SAP 回读即真相"的信任路径 |
| `import_object.rs` abapgit 引擎（HEAD/BODY/PATCH/TAIL 约 660 行模板） | **删除，换桥 op `import_files` / `pull`** | ICM 元凶之二；dot 补丁/语言版本注入迁进桥类 |
| `abapgit_xml.rs`（native 元数据 XML 生成） | **保留** | native 路径的资产，随需要继续长 |
| `run.rs`（/api/abap/run） | **保留原样** | 与导出/导入无关，非批量形态 |
| mode=pull 的 409/守卫逻辑（repo 定位、在线/离线判定） | **迁进桥**，网关只留 404 映射 | 判定逻辑在桥内一次做对 |

## 4. 网关设计（契约与 v1 相同，传输改桥）

### 4.1 端点（六个，形状不变）

| 端点 | 语义 | 桥 op |
|------|------|-------|
| `GET /api/repos` | 列全部 repo + 元数据 | `repo_list` |
| `POST /api/repos` | 注册在线 repo `{url, branch?, package, name?, folder_logic?, abap_lang_vers?, auth?}` | `repo_add` |
| `GET /api/repos/{package}` | 详情 + status（`match=false` 行 + 计数；`?all=true` 全矩阵） | `repo_status` |
| `POST /api/repos/{package}/pull` | 拉远端全量并反序列化（= import `mode=pull` 薄别名） | `pull` |
| `POST /api/repos/{package}/push` | `{message, files?:"changed"\|清单, author?{name,email}, auth?}`；永不 force | `push` |
| `DELETE /api/repos/{package}` | 仅注销 repo，代码不动（语义措辞待 M1 实测定，§6）；`?purge=` 不做 | `repo_delete` |

多系统 scope 继承 `/api/s/{system}/repos/**`。既有 export/import 端点形状零变化，只是 `engine=abapgit` 的后端换桥。

### 4.2 错误契约（不变，补三条桥相关）

既有表（ABAPGIT_NOT_INSTALLED / PUSH_CONFLICT / REPO_AUTH_FAILED / PACKAGE_OCCUPIED / …）+ 新增：

| code | HTTP | 触发 |
|------|------|------|
| `BRIDGE_NOT_INSTALLED` | 503 | 桥不存在（自装失败/被拒时）→ "手动 import bridge zip 或放开写权限" |
| `BRIDGE_VERSION_STALE` | 503 | 桥版本 < 内嵌版本 → "POST /api/repos/install-bridge 升级" |
| `BRIDGE_ERROR` | 500 | 桥内 zcx 未映射项（payload 带上游原文，绝不吞） |

### 4.3 push / 凭据 / classrun 纪律

与 v1 相同：`files:"changed"` = stage_logic 机械翻译；author 缺省读 env、缺一 400 `PUSH_NO_AUTHOR`；凭据缺一 → 401 `REPO_AUTH_MISSING`（push 必带）；git 网络操作走 `timeout_secs`（默认放宽 120s）；"changed" 大仓库首连建议 files 模式兜底。v1 的"一次请求一次 classrun"纪律改为"一次请求一次 RFC 调用"（天然满足，桥内可自并批）。

### 4.4 开关与探测

- `SAP_ABAPGIT_PLUGIN=off` → 503 `PLUGIN_DISABLED`；`capabilities.abapgit_repo` 照旧
- 系统卡片升级：`abapgit: true|false|null` + `abapgit_version` + `bridge: "1.0.0"|null`（桥版本）——三字段一次探测缓存

### 4.5 MCP 镜像（不变）

`repo_manage`（list/add/remove/status）+ `repo_sync`（pull/push）。

## 5. "写完不激活"根治（同版本 workstream）

### 5.1 现状（代码实证）

写管线 `activate_object`（objects.rs:860）发一次批量 ADT 激活 POST 就采信结果——**inactive 清单交叉核对只做了 tabl/stru**。所以"200 但实际没激活"（SAP 静默跳过/混合分块取消）在其他类型全部漏网；再叠加历史上 agent 漏读 `activated.success`，就是用户看到的"程序、类写完之后不激活"。

### 5.2 根治方案：把 `activated` 从声称值变成验证值

1. **全部类型激活后交叉核对**（core 修复）：每次 `activate:true` 的写，激活 POST 后读 `/sap/bc/adt/activation/inactiveobjects`，该对象在列 → **降级 + 用单对象激活重试一次**（不带混合块，绕开"混合分块静默取消"）→ 仍在列 → `activated.success=false` + problem 行。tabl/stru 已有的核对推广到 prog/class/intf/fugr/func/cds 全家族。成本 = 每写多一次 GET，可接受
2. **import 两相激活同样收口**：`import.rs` 批次激活后对 inactive 清单核账，漏网者逐个补激活（现在只有"重试一轮"，加"核账"）
3. **sweep 端点产品化**：`POST /api/objects/activate/sweep`——列 inactive 清单 → 按网关用户/近期写过滤 → 逐个单激活 → 逐项报告（§9 手工 curl 配方变成端点，会话尾清扫一条命令）
4. **native 导入 read-back 已有 sha 对比**保持；桥的 `import_files` 同样带回 read-back + 行数审计（空壳类假阳性教训）

验收金标：**任何写端点 `activated.success=true` ⟺ 对象已不在 inactive 清单**——A4H 上构造一次"静默取消"样本实测闭环。

## 6. 里程碑（v0.26.0 统一发版）

| 批次 | 内容 | 验收 | 估时 |
|------|------|------|------|
| M1 | 桥包（ZCL_SFA_ABAPGIT_BRIDGE + RFC FM，含 serialize/import_files/pull 迁移）+ 自装机制 + **插件地基**（abapGit 插件 manifest + `GET /api/plugins` + bridge 目录约定，§8.6 范围） | A4H：桥自装成功；`GET /api/plugins` 列出 abapGit 插件含版本/状态；export/import engine=abapgit 换桥后与 v0.26 输出对比一致；**先在丢弃测试包实测 `repo_srv->delete` 语义**（A4H 实装版疑连对象删，§1）；批量导出/导入循环 20 次 ICM 零拒连（对照金标） | 3–4 天 |
| M2 | 激活根治（全类型核账 + 单对象重试 + sweep 端点 + import 核账） | 构造静默取消样本闭环：写端点 success=true ⟺ 不在 inactive 清单；sweep 清掉历史残留 | 2 天 |
| M3 | repos 六端点 + 错误契约 + 开关/探测升级 | 注册公开 repo → status → 列表 → 注销全链 200；重复/占用 409；read_only/runtime 分级 | 2–3 天 |
| M4 | push + 凭据 + 冲突契约 | A4H 实测**一次性测试仓库**（绝不上游真库）：改一个类 → push → GitHub 可见 commit；改远端 → 409。⚠️ 云 flavor 约束：J 型 SC 禁 PROG/FUGR，仓库 dot 必须 `ABAP_LANGUAGE_VERSION=cloudDevelopment`——选纯类仓库 | 2 天 |
| M5 | MCP 镜像 + 文档（AGENTS.md 新章节、CONFIGURATION.md、CHANGELOG 回填） | 双检 + fmt + clippy 门禁全绿 | 1 天 |
| M6 | **生态层**（§8 全量）：通用瘦插件分发器 `POST /api/plugins/{name}/call` + zip 安装端点 + git URL 直装 + 热重扫 + `CONTRIBUTING-PLUGINS.md` + `docs/PLUGINS.md` 精选清单 | **官方示例瘦插件**（候选 abap2xlsx 桥）走完整 manifest→安装→call→MCP 链路；卸载/停用/purge_bridge 语义实测 | 3–5 天 |

**总计 ≈ 13–19 天业余节奏**（M1–M5 是桥与插件主体，M6 是生态层）。

**发版号说明**：统一后目标 **v0.26.0**——26 从未发版（Cargo.toml 仍 0.25.0、CHANGELOG 为 Unreleased），号合法且免回填；发版 notes 五块素材：①单对象导出/导入换桥重构（ICM 根治）②repos 插件六端点 ③激活根治（success=true ⟺ 不在 inactive 清单）④插件架构与生态层 ⑤凭据/安全姿态。

## 7. 实现期再定的小项

- 桥包 devclass 默认名与 transport 策略（`ZSFA_BRIDGE`，可选 transport；$TMP 不做默认——跨客户端可见性差）
- RFC 通道 string 参数大载荷实测（桥 serialize 大类输出；预期 KB–MB 级无碍，实测确认）
- `ty_repo_xml` 完整字段盘点（列表 JSON 形状）
- branch 切换、tags、PR 流——future
- status 大仓库行数上限（`_truncated` 惯例）
- 包级导出后续可选桥引擎（byte-perfect 包快照）——future，不进本版
- branch 切换、tags、PR 流——future
- M6 的示例瘦插件选型定案（abap2xlsx 桥 vs 更小示例）——M6 开工时定，倾向 abap2xlsx（真实需求 + 实战沉淀）

## 8. 插件化架构（本版全量交付）

### 8.1 现实约束与分层

Rust 侧没有实用的动态加载（动态库不安全、WASM 过重），"网关端代码"只能是**编译进二进制的内置模块**。但网关已有通用 SAP 执行通道（RFC / ADT 代理 / abap run），**大多数生态功能不需要写网关代码**。因此插件分两类：

| 类别 | 构成 | 谁开发 | 怎么装 | 类比 |
|------|------|--------|--------|------|
| **瘦插件**（数据包） | `plugin.json` manifest + SAP 侧桥包（abapGit 格式 ABAP）+ AI 文档（Markdown）+ 可选示例 | 任何 ABAP 开发者，**零 Rust** | 丢进 `plugins/{name}/` 目录（或上传 zip）→ 热发现 | 像 skill：一个目录 + manifest + 文档 |
| **富插件**（内置模块） | 独立 Rust 模块（自有路由契约，如 repos 六端点） | 首方/精选，经仓库 PR | 随二进制发版，manifest + 开关启停 | 编译期 "skill" |

abapGit 桥 = 第一个富插件；它的桥包同时示范瘦插件的 SAP 侧 ABI。

### 8.2 两个 ABI（生态的合同）

**SAP 侧桥 ABI（瘦插件的全部工作量）**——刻意压到最小，任何 ABAP 开发者半天可上手：

- 一个 RFC FM：`IV_OP TYPE string, IV_PAYLOAD TYPE string → EV_RESULT TYPE string, EV_CODE TYPE i`
- 载荷协议：JSON（沿用 classrun 已验证的转义→base64 通道）；`EV_CODE` 0=ok / 负数=桥内映射错误
- 桥内自报 `bridge_version`；凭据由网关每次调用注入，**永不落 SAP**；`zcx_*` 统一捕获转结构化错误
- 桥包 = 标准可导入包（网关自家 import 管线安装），只调用目标库公共 API、不改它一行（前提 1 推广）

**网关侧模块 ABI（富插件，Rust）**——把 v0.25 已有的模块拆分形式化成一个 trait：`name / manifest / router() / capability_flag() / probe() / mcp_tools() / doc()`，条件挂载。第三方经 PR 进仓库（仓库即生态，对齐 consumer-facing direction 的既定方向）。

### 8.3 manifest（瘦插件的入口文件）

```json
{
  "name": "xlsx-tools", "version": "0.1.0", "description": "abap2xlsx 桥",
  "bridge": { "package": "ZSFA_XLSX", "fm": "Z_SFA_XLSX_BRIDGE", "protocol": 1 },
  "ops": [
    { "op": "export_workbook", "summary": "...", "write": false, "timeout_default": 60 },
    { "op": "import_workbook", "summary": "...", "write": true }
  ],
  "mcp_tool": "xlsx_tools",
  "doc": "docs/USAGE.md",
  "min_gateway": "0.26.0"
}
```

网关对瘦插件的行为：启动/重扫时读 `plugins/*/plugin.json` → 注册 `POST /api/plugins/{name}/call {op, payload, auth?, timeout_secs?}`（manifest 的 `write` 标记参与 read_only 分级）→ 每个 op 出一个 MCP 工具（schema 用 doc 摘要）→ `GET /api/plugins/{name}/doc` 出 Markdown → `GET /api/plugins` 列全部（含内置富插件），系统卡片按系统报桥安装状态（桥按 SAP 系统各装各的）。

### 8.4 生命周期与安全

- **安装**：目录放入 + `POST /api/admin/reload` 重扫（瘦插件免编译，热发现安全）；`POST /api/plugins/install`（zip 上传）+ git URL 直装（讽刺的对称：abapGit 自己就是最好的远端传输）
- **桥安装**：首用自动装（同 §2.3 自装机制，通用化）；`POST /api/plugins/{name}/install` 显式兜底；升级 = bridge_version 低于期望 → 重装
- **卸载**：删目录即可停用；**SAP 侧桥包删除永远显式**（`?purge_bridge=true`，opt-in——那是用户系统里的对象，遵循"删除要确认"哲学）
- **安全**：manifest 是数据不是代码，永不执行（同 skill 指令的信任模型）；瘦插件调用 = 经授权的 RFC 调用，SAP 权限是边界（与 /api/abap/run 同一姿态）；安装走配置写同款门（loopback/Bearer）；runtime 模式下插件面整体不挂载
- **trust 标注**：第三方插件的 doc/tool description 标注来源，AI 侧按不可信声明处理（webmcp 的 page-declared-untrusted 惯例）

### 8.5 生态面

- 市场层**零基建**：主仓库开 `docs/PLUGINS.md` 精选清单（名字/仓库/一句话/安装命令）——像 skills 的 awesome list，不建中心服务
- 插件作者文档：`CONTRIBUTING-PLUGINS.md`（桥 ABI 规范 + manifest schema + 调试方法：装好后 `/api/plugins/{name}/call` 逐 op 试）
- 测试夹具约定：夹具 zip + 期望回执（同 fixtures 惯例），CI 用 a4h-slim 容器跑瘦插件桥的冒烟

### 8.6 v0.26 交付范围（合并后全量）

合并发版后不再分期裁剪——§8.1–8.5 全部进本版：插件 manifest 体系 + `GET /api/plugins` 注册表 + 桥安装机制通用化（bridge 目录约定）+ 富插件 trait 形式化 + **通用瘦插件分发器**（`POST /api/plugins/{name}/call`）+ **zip 安装端点** + 插件作者文档（`CONTRIBUTING-PLUGINS.md`，桥 ABI 规范 + manifest schema 固化）。

**防过度建设的对冲手段**（原"等第二个插件再抽象"的纪律取消后，改用这个）：通用分发器必须配一个**官方示例瘦插件**做验收夹具——候选：abap2xlsx 桥（已有完整导入实战沉淀，真实需求）；走完整 manifest→安装→call→MCP 工具链路才算过。示例插件同时就是 `CONTRIBUTING-PLUGINS.md` 的活文档。
