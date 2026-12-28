## [未发布]

- **只读守卫分级修正（四处不一致）**：审计 v1.0.0 只读面时发现守卫 `is_read_only_blocked` 的归类与端点自身语义有四处对不上，本次一并修正。
  - **补拦 `POST /api/quickfixes/apply`（真绕过）**：应用 quickfix 是本地 splice 后走写管线（锁→写→激活），但路径不在 `/api/objects/` 下，v1.0.0 漏在守卫之外——read_only 系统经 REST 可绕过守卫改源码，而 MCP `quickfix_apply` 早有内联拦截。守卫新增规则拦它，handler 内再补一道 `ensure_writable` 兜底（`proposals` 提案照常放行）。
  - **放行读语义 POST**：`POST /api/objects/validate`（建前校验）与 `POST /api/objects/delete-check`（删除前检查）打的是 ADT 校验资源、零写入（令牌 `read` 角色本就放行），守卫的 POST 放行清单此前漏了它们——只读部署连"能不能建 / 删了会怎样"都问不了。加入清单。
  - **免桥 ADT 面不再被整面误拦**：`/api/repos/**` 非 GET 一律拦的规则，把 abapGit 自带 ADT 服务上的两个读语义端点 `POST /api/repos/external-info`（注册前预检）与 `POST /api/repos/{package}/check`（pull 仿真，零写入）也拦了，与 repos_adt.rs 模块文档的分级说明矛盾。新增 `is_read_only_safe_repo_post` 只放行这两个（包名可含 `/`），注册/pull/push/切分支/装桥/注销照拦。
  - **观察点两通道统一**：REST 的 watchpoint set/change/delete 在 read_only 放行（调试面按观察类分级，同断点），MCP `watchpoint_manage` 却内联拦——观察点是会话级观察面、不落库，统一为放行（与 REST 同规）。
  - 配套测试：守卫单测扩表 + `is_read_only_safe_repo_post` 边界表（`/api/repos//check`、`/api/repos/check`、`/api/repos/external-info/x` 不放行）+ `apply_handler` 级 403 用例（断言只读系统只走到能力探测、没有任何提案/写请求）+ 经真实 app 的 e2e 分级断言；默认拒绝清单 `read_only_default_deny_inventory` 同步补全 v1 端点归类。AGENTS 双语同步四处分级说明。
- **func 组解析 ENLFDIR 兜底（修复 meta 对存在函数误报 exists:false）**：meta/source 等对象端点对 func 的组自动反解此前只走 `RFC_FUNCTION_SEARCH`，而它**只列 remote-callable FM**（SAP 语义边界——标准非 remote 的 `REUSE_ALV_GRID_DISPLAY` 同样搜不到）。普通业务 FM / 写到一半的壳函数因此反解失败，meta 对实际存在的对象误答 `exists:false`（真机复现：ENLFDIR 有登记、ADT 说 already exists、meta 说 exists:false）。现在 RFC 搜索不命中时自动落 ENLFDIR 的 FM→AREA 映射（池化表，走 ADT 数据预览通道读，5 系统全通）——`exists` 对**全部 FM** 准确；兜底也失败才回原错误，`?group=` 显式传参依旧完全跳过反解。伴随单测锁反解行为。
- **函数 where-used 主通道改 CROSS 使用索引（修复恒 0 的根因）**：`GET /api/functions/{name}/where-used` 此前走 `REPOSITORY_ENVIRONMENT_SET_RFC`——真机复盘（5 系统）证实那是**出向**环境引擎（"对象用了谁"），回答不了入向"谁用了它"，FUNC 目标全系统恒 0；ADT usageReferences 只在新版系统可用（企业系统 404）；RS_EU_CROSSREF 对话框引擎在 no-dialog RFC 模式下不可靠。主通道改为经典 **CROSS 表**（TYPE='F'，SE37 where-used 的数据源之一，企业系统常年维护——实测 ed1/s5/888q/a4h 对 `BAPI_TRANSACTION_COMMIT` 均有真实调用方），仍走 ADT 数据预览通道（池化表 RFC_READ_TABLE 拒读）；ADT 不可用或读取失败回退原 RFC 环境引擎。响应新增 `channel` 字段（`cross_osql` / `rfc_environment`），条目可选附 `index_user`/`index_date`（索引刷新者/日期）；调用方 include 归类为 PROG/CLAS/FUGR（best-effort，原始 include 始终在 `enclosing_object`）。MCP `where_used` 工具同款双通道。
- **异常上报指引 + issue 模板**：AI 是异常的第一发现人——新增 `docs/ISSUE-GUIDE.zh-CN.md` / `docs/ISSUE-GUIDE.md`（人和 AI 的共同指引：确定性复现 → 自愈项排除 → 证据块 → 强制脱敏 → 人类复核后提交）与 GitHub issue 表单（`.github/ISSUE_TEMPLATE/bug_report.yml`：版本/commit、环境、可复现场景必填 + 脱敏复核清单必勾）。AGENTS.md 双语新增「发现异常？提交 issue」节：agent 的取证与脱敏职责、永不外传的数据类别（凭据/内部拓扑/人员标识/业务数据）、安全且必要的证据清单。

## [v1.0.0](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v1.0.0) — 首个正式版：描述门禁 + 安全加固 + 审计降噪 + UI 体系化 + 全面对标 abap-adt-mcp（2026-12-24）

**⚠️ 行为变化（升级前必读）**：写入端点新增**描述门禁**——$TMP 之外建对象必须带 `description`（照抄对象名的懒描述被拒），tabl/stru/cds 的 DDL 必须带 `@EndUserText.label`，类/接口 public 区方法声明必须带 ABAP Doc 短文本；此前能成功的写入现在会收到 `400 CREATE_DESC_NAME_ONLY` / `DDL_LABEL_REQUIRED` / `METHOD_DOC_REQUIRED`（均带自愈 hint）。`$TMP` 本地对象、`SAP_READ_ONLY` 部署与 import/restore 路径不受影响。语义分析类代理此前建的无描述存量对象，编辑时会被要求"边修边补"。审计新增 `SAP_AUDIT_EXCLUDE`（部署者显式排除观察者噪音路径）。

- **描述门禁：AI 新建对象强制带描述（写时拦截，不靠提示词自觉）**。AI 经网关建表/结构/函数/类时漏写描述的四个缺口，各自补上：
  - **create 门强化**：`description` 在 $TMP 之外必填（原有），新增拒绝**懒描述**（照抄对象名 → `400 CREATE_DESC_NAME_ONLY`）；$TMP 空描述放行并回落对象名（SE80 本地对象惯例，响应带 `description_defaulted`）。SRVB 专用创建契约此前绕过 create 门——在 `create_srvb_object` 入口补上同一套校验。
  - **DDL label 门（tabl/stru/cds）**：SE11 短文本来自 DDL 的 `@EndUserText.label`，而写入管线此前对 DDL 原样 PUT、零校验——label 缺失即静默落库为无描述对象。现在缺失 → `400 DDL_LABEL_REQUIRED`（惰性 TADIR 查包做 $TMP 豁免判定——只在要拒绝时才花这一跳；$TMP 放行但带可见警告）。新扫描器 `ddl_label` 跳过注释与字符串字面量（注解藏在 `//` 或字面量里不算）。
  - **方法短文本（类/接口）**：ADT 的成员短文本就长在源码里（ABAP Doc `"! <p class="shorttext">…</p>`，无独立元数据写通道；SEOCOMPOTX 由其派生）。主源码写入处 lint：public 区 `METHODS`/`CLASS-METHODS` 声明缺短文本 → `400 METHOD_DOC_REQUIRED`（列方法名清单；protected/private 不强制、`REDEFINITION` 豁免、testclasses include 与 import/restore 路径豁免）。方法的诞生点只有全源码写入（method PUT 只替换已存在的 IMPLEMENTATION 块）——lint 挂在那里即全覆盖。配套能力：`PUT class/{n}/methods/{m}` 新增 `description` 字段，upsert 声明上方的短文本行（同一次写入）。
  - **func 描述后补**：`PUT source` / `replace` 新增 `description`（仅 func、无 create）——同一把锁下元数据 PUT 更新 FM 短文本（`fm_set_rfc_enabled` 泛化为 `fm_update_metadata`，v2/v3 双契约均支持；outcome 带 `description_set`，失败降级警告）。其他类型带 `description` 走普通写入 → `400 DESCRIPTION_UPDATE_UNSUPPORTED`（该类型描述仅创建时写入，明示而非静默忽略）。
  - **meta 回读**：`GET /api/objects/{type}/{name}/meta` 新增 `description` 字段（`read_adt_object_state` 一直在解析、只是没返回——null = 缺失）；写后激活检查清单同步加第 4 步「描述落上了没有」。错误契约新增三个自愈 hint（DDL_LABEL_REQUIRED / METHOD_DOC_REQUIRED / CREATE_DESC_NAME_ONLY）。import/restore 全链路（包导入、单对象导入、fugr/FM 建壳）走新增的 `create_object_restore` 豁免入口——恢复语义不被作者规则卡死。
- **日志文件 ANSI 乱码修复**：`tracing_subscriber::fmt()` 默认发终端颜色码但不检测 stdout 是否为 TTY——监督器/守护进程把 stdout 重定向进文件后，日志在编辑器里成了一片 `Esc[2m`。现在 stdout 非 TTY 自动关 ANSI；`NO_COLOR`（非空值，no-color.org 约定）在 TTY 下也生效。前台终端运行的颜色输出不受影响。

### UI：统一外壳 + 无刷新站点路由（正式版前 UI 体系化二期）

- **一套外壳，五页同源**：`/`、`/setup`、`/logs`、`/docs` 全部经 `render_shell` 装配——共享设计系统 head（`assets/tailwind_head.html` 是唯一源）、统一页头（品牌 + 五站点入口 + 语言切换 + 状态胶囊 + 移动端横向入口行）、统一页脚（GitHub 链接 + `v{版本} · {commit}` 徽标 + 更新提示）。home/setup 从"自包含大页各自内嵌一份设计系统"降为纯内容片段，三份拷贝的漂移风险清零。
- **切页不再跳**：外壳内置 SPA-lite 路由——拦截站内页面链接（/ /setup /logs /docs），fetch 目标页 → 淡出换 `<main>`/导航 → 淡入 + `history.pushState`；后退/前进（popstate）同样无刷新。首载/直链/无 JS 仍是服务端完整渲染（渐进增强）。路由 fetch 带 8s 中断兜底（挂起的请求不再卡死后续换页，超时回退整页导航）。
- **状态胶囊引擎**：单一来源并行探 `/ready` + `/api/systems`，驱动胶囊三态（就绪绿 · N 系统 / 降级琥珀 · M 不可达 / 未配置 / 探针失败红），并广播 `sfa:status` 事件供页面片段订阅——首页连接降级横幅（✓/✗ 全量系统清单）与配置台共用引擎的探测结果，探测只做一份。fetch 带 8s 兜底；SPA 换页挂载时立即用最近状态重绘胶囊（不等 30s 下一拍）。片段脚本经 `window.SFA_cleanup` 约定自清理（定时器/文档级监听器），反复进出配置台不再叠加轮询。
- **正式版视觉（v1.0 里程碑身份 + 微交互）**：导航品牌旁挂 `v{版本}` 药丸徽章（链到 /api/version，稳定契约提示）；首页 hero 里程碑缎带（"首个正式版 · /api/** 稳定契约"）+ 四格实时指标条（端点数 ← /openapi.json、系统在线 ← /api/systems、MCP 工具数 ← tools/list、版本 · 提交号 ← /api/version，数字滚动动画，全活数据零硬编码）；SVG favicon（闪电 Logo，data-URI 零外部请求）；卡片入场动画 + hover 浮起（尊重 `prefers-reduced-motion`）；/logs 时间列本地化（epoch 毫秒 → `MM-dd HH:mm:ss`，悬停看完整 UTC ISO）+ 2xx/4xx/5xx 状态快捷片 + 5s 自动刷新开关（定时器走 `SFA_cleanup` 纪律）。

### 安全与正确性加固（v1.0.0 正式版前全量代码审查修复）

三层并行深审（网关核心 / SAP 连接与 FFI / 业务域）发现的 P0/P1 全部修复，P2 择要落地（462 tests）：

- **审计降噪（SAP_AUDIT_EXCLUDE）**：审计此前对全部请求生效——开着 /logs 或配置台看日志时，UI 自身的轮询（/api/settings 每 10s、/api/setup/system/*、/logs 页的 /api/audit、状态引擎的 /api/systems）占比可达 90%+，真实业务调用反而被淹没。新增 `SAP_AUDIT_EXCLUDE`（逗号分隔路径前缀，段边界匹配不误伤 `/api/auditory`）——审计不静默丢弃记录，排除必须由部署者显式声明；/logs 页同步加"隐藏 UI 轮询"开关（查看侧一键过滤，MCP 工具调用不在此列——那正是审计的核心对象）。⚠️ Git Bash 启动提示：MSYS 会把以 `/` 开头的 env 值改写为 Windows 路径（`/api/settings` → `C:/Program Files/Git/api/settings`），前缀从此永不匹配——从 Git Bash 启动请带 `MSYS2_ENV_CONV_EXCL=SAP_AUDIT_EXCLUDE`；systemd/docker/PowerShell 等原生环境不受影响。

- **P0 令牌系统白名单绕过**：`Sap` 提取器只在 `/api/s/{system}` 作用域分支校验 `systems` 清单，无前缀请求（打到默认系统）完全跳过——`systems=["dev"]` 的令牌直打 `/api/rfc` 即可触达任意默认系统。现在两个 URL 形态同规；同根因的 `POST /api/invokes/{alias}`（按条目 system 路由）与 MCP 工具的 `system` 参数一并补齐校验。
- **MCP 只读分级缺口**：`write_source / edit_code / create_object / delete_object` 四个最重的写工具缺内联 `ensure_not_read_only`——read_only 系统经 MCP 仍可改源码/删对象（与工具描述矛盾）。
- **FFI/池 panic 韧性**：连接池闭包 panic 不再永久腐蚀池计数（此前每次 panic 容量 -1，慢性饿死成 POOL_EXHAUSTED 且重启前不可恢复）；阻塞 gauge panic 时补偿减计；`extern "system"` 回调（SDK dispatch 线程 → Rust）包 `catch_unwind`——panic 穿透 FFI 边界是进程 abort，现在转 `RFC_EXTERNAL_FAILURE` 回传 SAP。
- **FFI 绑定与头文件逐项对齐**：`RfcOpenConnection`/`RfcSetString`/`RfcGetString` 的长度参数 `c_int → c_uint`（sapnwrfc.h 为 unsigned）。
- **调试面**：会话创建 check-then-act 竞态修复（占位 CAS——并发重复 POST 不再双开 SAP 有状态会话互相拆台）；22 处 `lock().unwrap()` 换毒锁恢复（一次毒化不再报废整个调试子系统）；变量写入的 query 参数误用 `xml_escape` 改 `%URL` 编码。
- **多字节 panic**：`method_source` 的 `code[..6]/[9]` 字节切片在中文注释行上 panic（方法读写整条 500）——统一改为 `as_bytes().get(..n)` 安全形态；`cloud_readiness` 的 `to_uppercase` 变长偏移切原始串同修。
- **包导出 BFS**：深度计数修正（此前数的是出队次数——子包超过 9 个的真实包树被静默截断）。
- **审计卫生**：脱敏递归进数组（`{"rows":[{"password":…}]}` 不再明文落审计文件）；审计行补 `caller`/`role`/`ip` 身份字段（X-Forwarded-For 误导注释移除——以 TCP 对端为准）。
- **策略通配匹配**：朴素递归改迭代 DP（O(n·m)）——超长表名/传输号可在 tokio worker 2MB 栈上栈溢出打死进程、多 `*` 失败匹配指数回溯，一并消除；表名/传输号入口限长。
- **令牌文件结构化读写**：`sap_users.toml` 弃手拼 TOML（`\` 只转义 `"`——token 以 `\` 结尾时整个文件解析失败；name 不转义可注入任意 TOML 块），改全量解析 → 内存增删 → 序列化回读自检 → 0600 tmp+rename 原子替换，进程内互斥；create/delete 统一精确匹配语义。
- **凭据卫生**：env 合成系统的 ADT 覆盖密码落盘保留 `${SAP_ADT_PASSWD}` 引用（明文不写穿 toml，与主 auth 的 `passwd_ref` 同纪律）；`${VAR}` 插值错误信息不再回显密码原文；首页 `{{BASE_URL}}` 的 Host 头白名单校验（防反射 XSS/缓存投毒）。
- **慢性泄漏清理**：请求路径上的 `.leak()`（traces 钻取/logpoint 轮询/validate 高频端点/会话 Cookie 头）全部改借用底稿；限流器键空间每 6h 重建（governor keyed store 无自动淘汰）；TADIR 包解析 memo 过期项摊销清扫。
- **zip 与超时边界**：包/单对象导入解压累计 256MB 上限（zip bomb）；插件下载带超时 + 8MB 限长 + 条目解压上限；插件桥与 aunit 的 `timeout_secs` 钳制 ≤600s（无界超时长占阻塞线程 = 可被单请求冻结全站 RFC）。
- **MCP 工具输出上限**：单次工具结果 >512KB 降级为截断预览 + `truncated` 标记（read_table 万行/大 diff 不再直灌响应翻倍体积）。
- **错误契约**：504 超时/阻塞任务失败/表行数超限补显式 key（`SAP_TIMEOUT`/`BLOCKING_TASK_FAILED`/`TABLE_ROWS_EXCEEDED`）；`RfcError` 空 key 兜底 `INTERNAL`；`/api/functions/{name}/invoke` 对非对象 JSON 体 400（此前 panic 成连接重置）；registry PUT 的 `system` 字段写入时即校验；函数名长度规则命名空间感知（`/NS/NAME` 总长 42、名段仍 ≤30——长命名空间函数此前一律 400）。

### CI / 发布工程

- **CI 双红根因修复**：`.gitignore` 的裸 `debug/` 误伤 `src/diagnostics/debug/`——`tests.rs` 从未进 git，CI 编译 E0583「module tests not found」（本地绿 CI 红），v1.0.0 tag 的 Release 构建也因此失败。目录已入库，忽略规则收敛到 `target/`。
- **工具链钉版对齐**：ci.yml 的 dtolnay action 显式传入 rust-toolchain.toml 的 channel（该 action 并不读 toml 文件，缺省是滚动 stable——与本地钉版漂移即"本地绿 CI 红"；release.yml 同款模式），免去 stable+1.100 双份下载。

### 全面对标 abap-adt-mcp（2026-12-23 · 本小节为原 v1.0.0 定版内容，对应预发布提交 5a5efc2）

**v1.0.0 起 `/api/**` 为稳定契约**：破坏性变更仅出现在 minor 版本，提前一个版本告警。MCP 工具 33→48；六个内置 MCP prompts（create-object/safe-edit/review-transport/fix-atc/clean-core-check/debug-dump）。

### 工程化整理 + UI 统一（v1.0.0 里程碑版）

**代码组织**（65 个平铺模块 → 10 个域目录，`pub use` 再导出使全部 `crate::<模块>` 引用零改动）：
`objects/`（域主模块拆为 model/pipeline/create/meta/structured 五件——原 5,272 行最大文件落地）、
`sap/`（连接/RFC/元数据/ADT）、`quality/`（检查/quickfix/cloud）、`diagnostics/`（调试/日志点/追踪）、
`repos/`（abapGit 双通道+插件）、`rap/`、`cts/`（+评审 diff）、`transfer/`（导出导入）、
`mcp/`、`gateway/`（路由/引导配置/鉴权/审计/UI）。10 个大文件的测试模块同步抽离到
兄弟文件（`#[cfg(test)] mod tests;` 子模块形态），`objects/mod.rs` 4063→57 行枢纽。
**路由集成锁测试升级**：openapi 路径扫描改递归（src/**/*.rs），覆盖目录化后的全部注册点。

**UI 统一**：页面资产集中 `src/gateway/ui/`（home/setup/logs/docs 双语片段）；
共用皮肤 `assets/common.css` 由导航以 `<style>` 内联注入（零外部请求、离线可用）；
logs 页从暗色重建为与 home/setup 同源的亮色三色板（#f7f9fb/#191c1e/#2563eb），
四页（/、/setup、/logs、/docs）同导航同风格同高亮；注入幂等守卫换 `sfa-nav`
专属标记（页面自身品牌文案不再误触发）。

### A4H 全量真机验证（2026-12-23，ABAP Platform 816/752 双系统）

逐端点核对 + 修复 7 轮真机契约偏差（每处均带回归 fixture 收进单测，共 456 tests）：

- **修复**：quickfix apply 的 proposalRequest 须携带源码 uri（No URI-Mapping）；豁免提案全元素带命名空间前缀（strip_ns 归一）且提交体须含 restrictByValidity 第三子元素；attr_of 按本地名精确比较（restrictByObject 子属性裸子串陷阱）；traces 三视角文档带 trc: 前缀（解析空结果）；logpoints 创建体照抄上游契约（子元素无前缀/三默认属性/activeUntil 迁移/列表 Accept）；RAP 生成器步骤端点从 feed link_generator 解析真实 ADT 基路径 + 406 协商兜底（schema Accept 生成器特定）+ 提交体 CT_CONTENT；validate 的 objtype 走类型/子类型形（PROG/P）；cloud/check apireleases 路径剥绝对前缀；版本 diff 的 meta 相对链接先归一化
- **修复（集成）**：路由集成锁测试（`v1_routes_are_all_wired`）揪出 server.rs 漏 merge 的 9 个 v1 模块路由全部 404、traces `{*id}` 通配非法路径（axum 启动即 panic）——参数形态端点折叠进对象 dispatcher（matchit 结构性冲突的正解）；令牌文件缺省 `./sap_users.toml` 存在即加载；`capabilities.auth` 把令牌表计入
- **验证通过**：quickfix 全链（评估→splice→激活→读回→ATC 复查）、豁免四路径（表单/无审批人降级/无权限降级/提交体被后端业务层接受）、方法级读写（切片+body-only 包裹+激活）、rename evaluate、deletion-check、传输/版本 diff（诚实降级）、validate、compare/source、观察点真命中（断点→停止→观察点→放行→值变化命中）、traces 全周期（配置→武装→触发→hitlist 240 条/dbAccesses）、cloud/check 在线（36198 条索引）+ 后端合并、令牌矩阵 11 格 + policy 双通道、/logs+/api/audit、MCP prompts 6 工作流、能力降级（A4H 无 abapgit 集合 → 503 ADT_CAPABILITY_MISSING）
- **环境限制（非网关问题）**：本 trial 版本库（VRM）无历史——diff 基线选择诚实报 `DIFF_NEEDS_TWO_VERSIONS`；dlp 创建被系统 ICM 500 拒（上游原样 XML 同样崩）；statements 聚合树（aggcalltree）被后端拒（invalidRequestForAggregatedTraces）；RAP generate 需真实 BO（root entity CDS）本 trial 无样例；豁免完整提交需 ATC customizing 配审批人


### P0 能力探测
- `GET /api/caps`：ADT discovery → 命名能力表（14 项，per-system 缓存 TTL 10min）；`/api/systems` 卡片带 `adt_capabilities` + `platform`
- 统一能力门 `require_cap`：缺集合系统（如 7.52）→ 503 `ADT_CAPABILITY_MISSING`（预期降级出口，全 v1 新端点接入）

### P1 质量与评审
- ATC quickfix：`POST /api/quickfixes/proposals|apply`（quickfixes/evaluation 契约逐字；1-based 行/0-based 列 splice；跨对象 delta 跳过计数；写管线回写+激活）
- ATC 豁免：`GET/POST /api/atc/findings/{marker}/exemption`（服务端合并提案——三件套 approver/reason/justification；未配审批人 → `ATC_EXEMPTION_NOT_CONFIGURED`；非 ASCII 数字实体转义）
- 传输评审 diff：`GET /api/cts/requests/{n}/diff`（LIMU→主对象映射；传输号标记基线；similar unified diff）
- 版本 diff：`GET /api/objects/{type}/{name}/diff`（id/传输号/索引三形态选择器）
- 删除前检查：`POST /api/objects/delete-check`（del:checkRequest；只读）

### P2 开发效率
- 方法级读写：`GET/PUT /api/objects/class/{n}/methods/{m}`（注释感知切片含 AMDP/命名空间/内联单行；body-only 自动包头尾；in_class 限定）
- 重构：`POST /api/refactoring`（rename/extract_method/change_package × evaluate/preview/execute；extract 预览含上游 E74 修正体；execute 强制 stateful）
- 代码补全：`POST /api/abap/complete`（proposal/insertion/elementinfo；raw source body）

### P3 调试增强
- 观察点：`POST/PUT/DELETE /api/debug/sessions/{sid}/watchpoints`（qs 传参；条件变更返回新 id）
- 动态日志点：`/api/debug/logpoints**`（dlp 能力门；activityType F/T/S/B/C；read_only 阻断）

### P4 护栏与合规
- Clean Core：`POST /api/cloud/check`（cloudification 仓库 24h 双层缓存+陈旧回退+离线模式；后端 apireleases 合并；prohibited 最高优先；源码启发式扫描）
- per-system 策略：`[systems.x.policy]`（allowed_packages/denied·allowed_tables/allowed_transports/allow_free_sql）——**共享层强制**（MCP 同过门），403 POLICY_DENIED
- 审计文件：`SAP_AUDIT_FILE` JSONL（caller 身份 + MCP args 脱敏）+ `GET /api/audit` 尾读过滤 + `GET /logs` 查看页

### P5/P10 abapGit
- 免桥 ADT 面：`POST /api/repos/external-info`（注册前预检）/`POST /api/repos/{pkg}/check`（pull 仿真）/`GET .../stage`（三清单）/`POST .../branch`（切分支）——零桥安装；`${VAR}` 凭据插值

### P6 SAT 跟踪
- `/api/traces**` 全套：parameters（13 子元素顺序模板）→ config（矩阵守卫+占位用户拒绝）→ hitlist/dbAccesses/statements（aggcalltree；科学计数展开）

### P7 权限与 UI
- 命名令牌：sap_users.toml `[[tokens]]`（admin|write|read + 系统白名单 + 过期日）——四级身份解析完全向后兼容；`GET/POST/DELETE /api/users`（admin 界热载）
- UI 体系化：统一导航注入 index/setup 四大页；`GET /logs` 双语日志页（shell+片段——新页不再复制外壳）

### P8 小端点包
- validate/inactive/main-programs/test-include/textelements（严格路径防源码覆盖）/CTS 对象增删/跨系统源码 diff

### P9 RAP 生成器
- `/api/rap/**` 全流程 + 链式 run（dry_run 停 preview）+ 服务绑定详情 + V2 发布/下线

### 工程面
- MCP 工具 33→48（v1 面 15 工具全量镜像，manifest 锁测试扩面）；MCP prompts ×6
- 新依赖 `similar`；Cargo.toml 0.27.0 → **1.0.0**

# Changelog

所有显著变更记录于此。本文件由 GitHub Releases 回填生成（2026-12-05）；
新版本发布时在对应位置追加一节，格式与既有条目保持一致。
历史版本（v0.4.x–v0.9.x）的发布说明较简短，原文照录。

## [v0.27.0](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.27.0) — MCP 开发闭环七工具 + 协议 2025-06-18 + 表读防 dump（2026-12-18）

MCP-only 客户端（Claude Desktop 等）此前在「写完代码」之后断链——本版把 写→测→质量门→传输 的闭环补齐，同时升级协议面并根治 `/api/table/read` 的对端 dump。全部 888q 真机实证。

### MCP 工具面：开发闭环七工具（26 → 33）

- **`run_abap`**（`/api/abap/run` 镜像）：临时 classrun 跑 ABAP 片段，读 `read_only` 拦截（临时类创建即写）。
- **`run_aunit`**（`/api/tests/aunit`）：ABAP Unit，恒为解析后 JSON——junit4/raw 是 CI 透传格式，仅 REST。
- **`run_atc`**（`/api/atc/run`）：ATC 质量门。
- **`cts_manage`**（`/api/cts/requests*`）：create/list/get/update/release/delete 六动作聚合（仿 `repo_manage` 模式）；list/get 放行，写动作遵守 `read_only`。
- **`objects_search` / `grep_source` / `read_table_osql`**：跨类型对象快搜、包/对象清单源码 grep、OpenSQL 数据预览（池表与 JOIN，补 `read_table` 读不了的面）。
- 全部复用 REST handler（run/checks/explore/navigate/cts 五模块 handler+body 转 pub，22 处可见性调整）——同一代码路径，行为与 REST 完全一致，零逻辑复制。

### MCP 协议面：2025-03-26 / 2025-06-18 双版本

- **版本协商修复**：原实现盲目回显客户端请求的任意版本（规范违规——2026 版客户端会误判服务端说新协议）。现改为白名单回显 + 回落 `2025-06-18`，客户端自行决定去留。
- **structuredContent**（2025-06-18）：`tools/call` 成功结果在 text 通道外附带结构化载荷；无状态模式按 `MCP-Protocol-Version` 请求头逐请求判定，头缺失宽松向前。
- `initialize` 的 `instructions` 补开发闭环工作流指引。

### `/api/table/read` 防_dump：WHERE 调用前预检 + 失败参数留档

888q 实证根因：RFC_READ_TABLE 新版走 **Open SQL strict mode**（SAP Note 382318），动态 WHERE（OPTIONS）里的字面量类型错误直接对端 dump（`SAPSQL_PARSE_ERROR @ SAPLSDTX`，15 起，多为 shell 吃掉单引号）。

- **调用前预检**（`WHERE_STRICT_MODE` 400，调用不发出）：按 DDIC 列类型精确判定——`DATUM = 20261210`（日期列）拦并给修复建议，`PRICE > 100`（INT 列）放行，`UNAME = ERNAM`（列对列）放行；无字段清单时退化为结构检查（引号配平/跨行拼接、子查询、悬空运算符），不误杀。错误消息自带修复形态（`LYTST → 'LYTST'`），AI 可自纠错。
- **失败参数留档**：`discovery::read_table` 失败路径 WARN 全参数（table/fields/where_clauses/rowcount + err）；`table_osql_handler` 超时与非 2xx 路径 WARN SQL 与响应摘要——与 ST22 对时定位。
- 覆盖 REST + MCP + 内部薄封装（单点 `discovery::read_table` 生效）。

### 其他

- 仓库链接更名：`sap-for-agents-plugin` → [sap-for-agents-skills](https://github.com/Jack-Liang/sap-for-agents-skills)（README 双语 + RELEASING 同步步骤改为 Agent Skills 布局与 gateway_version 机制）。
- Agent Skill 快照同步发布（skill 0.4.1，`gateway_version: 0.27.0`）。
- 单测 370 → 375（协商/structuredContent/manifest 锁定/e2e/WHERE 预检 5 组）。

## [v0.26.0](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.26.0) — 统一发版：单对象 abapGit 导出/导入 + repos 插件 + 激活根治（2026-12-08）

单对象粒度的 abapGit 序列化往返 + git ⇄ SAP 仓库同步面 + 「写完不激活」根治 + 插件架构地基。四块一个 minor 交付（26 从未发版，v0.26.0 号合法）。

### 单对象 abapGit 导出/导入（混合引擎）

**abapGit 作可选项**——装了就直调其序列化器（字节级正典、类型覆盖 100+ 种），没装走网关原生（永远基本可用）。全部真机实测（A4H 816，六族 round-trip 全绿）。

- **`GET /api/export/object/{type}/{name}`**（`?format=json|zip|xml&engine=auto|abapgit|native`）：单对象导出。abapgit 引擎直调 `zcl_abapgit_objects=>serialize`（字节级完美）；native 引擎全类型源文件导出 + ddls 元数据 XML，缺口显式 `warnings[]`。`func` 入参自动解析组返回全组文件集。`GET /api/systems` 卡片带 `abapgit` + `abapgit_version` + `bridge` 三字段一次探测缓存。
- **`POST /api/import/object/{devclass}`**（`?overwrite&activate&dry_run&transport&engine=native|abapgit&mode=files|pull`）：单对象导入**双引擎**。
  - **native**（默认，永远可用）。三种 body 全收：JSON files map / zip / 纯 XML 文本（仅自含类型）。族语义：CLAS/INTF/PROG 主源直写、DDLS 写 `.ddls.asddls`、TABL 从 abapGit XML **重建 `define table` DDL**（DD03P→DDL 内建类型映射）、FUGR 组壳+FM 逐个（`REMOTE_CALL=R` → rfc_enabled），识别扩展到 doma/dtel/ttyp。**回读验证**：响应带 `readback:{matches_input, reconstructed?, source_sha256}`——「SAP 回读即真相」产品化。
  - **abapgit**（可选，系统须装 abapGit）：repo 驱动反序列化。与 GUI 跑同一套代码——组 include（`INSERT REPORT`）、类继承元数据（SEO）、MSAG 经典 DDIC、ADT 通道拒收的 DDIC 名（A4H 云开发 flavor 的 "Select a shorter name" 墙）。`mode=pull` = GUI Pull 按钮成 API。绕过写钩子的代价明示：FUGR/func 导入后需 `POST /api/admin/reload`（响应带提示）。
- fixtures 体系：`tests/fixtures/abapgit/` 收 A4H 真机 abapGit 序列化样例；采集/验证脚本 `scripts/capture_abapgit_fixtures.py` + `scripts/roundtrip_check.py`。

### 🌉 持久桥（ICM 根治）与 repos 插件面

- **SAP 侧持久桥包 `$SFA_BRIDGE`**（类 `ZCL_SFA_ABAPGIT_BRIDGE` + RFC FM `Z_SFA_BRIDGE`）：abapGit 逻辑一次性装进 SAP，此后 export/import `engine=abapgit` 与 `/api/repos/**` 全部走**一次普通 RFC 调用**（既有连接池复用）——替代 v0.26 前身的「一次请求一次 classrun」临时对象建删，trial ICM 会话风暴根因消除（20 连发 0.10s/次均值，实测）。网关二进制内嵌桥源（`bridge/`），首次使用自动安装、版本落后自动升级（幂等；升级后**排干空闲 RFC 连接**——池连接是长命 ABAP 会话，旧桥类池不随激活卸载，曾致升级复探假失败，排干后两次实证自愈）；`POST /api/plugins/abapgit/install` 显式兜底；`DELETE /api/plugins/abapgit?purge_bridge=true` 显式 opt-in 才删 SAP 侧对象。桥只调 abapGit 公共 API，不改其代码；`op_repo_add` 失败带补偿（删除半建成的孤儿 repo 后重抛原始错误——3 例孤儿实证后的根治）。
- **`/api/repos/**` 六端点**（git ⇄ SAP 同步面；多系统 scope `/api/s/{system}/repos/**`；MCP 镜像 `repo_manage`/`repo_sync`）：
  - `GET /api/repos`（列全部 repo + 元数据）、`POST /api/repos`（注册在线 repo；包占用/URL 重复 409）、`GET /api/repos/{package}`（status 矩阵：默认 match=false 行 + 计数，`?all=true` 全矩阵 2000 行封顶）、`POST .../pull`（GUI Pull 语义 = import `mode=pull` 薄别名）、`POST .../push`（stage `"changed"`=stage_logic 机械翻译或显式清单；**永不 force**；**内容级冲突防护**——stage 的文件状态行 rstate 非空（上次同步后远端改过）→ 409 `PUSH_CONFLICT`「pull first, then push」，杜绝 commit 建在真实远端 HEAD 带来的静默覆盖；git 层非快进拒绝同键兜底）、`DELETE .../{package}`（**仅注销**——上游 repo_srv delete 只删持久三表+收藏，包内对象不动，回执带 `objects_in_package` 让残留显形；`?purge=` 明确不做）。
  - 凭据纪律：`auth` 块 per-call 注入桥内会话内存表，用后即清——永不落 SAP/网关/日志；push 必带凭据（缺 → 401 `REPO_AUTH_MISSING`）；author 缺省读 `GIT_AUTHOR_NAME/EMAIL`，缺一 → 400 `PUSH_NO_AUTHOR`。
  - 分级：read_only 只放行 GET 面（桥未装 503 如实报——自装是写）；runtime 档位整面不挂载；`SAP_ABAPGIT_PLUGIN=off` → 503 `PLUGIN_DISABLED`（不影响核心 `engine=abapgit` 导出/导入）。
  - 错误契约：`BRIDGE_NOT_INSTALLED` 503 / `BRIDGE_VERSION_STALE` 503 / `BRIDGE_ERROR` 500（上游原文透传绝不吞）+ 桥侧类型化键直通（`PACKAGE_OCCUPIED`/`PUSH_CONFLICT` 409、`REPO_NOT_FOUND` 404、`AUTH_REQUIRED` 401）。
- **云 flavor 实证（A4H 816）**：ZLOCAL SC 只允许 cloudDevelopment 语言版本——standard 语言代码必须住 `$` 本地包（SC LOCAL，abapGit 自装同形态），且类/组创建 XML 需显式 `adtcore:abapLanguageVersion="standard"`（通用建壳通道省略该属性 → 继承包默认 → abapGit API 全量「not permitted」拒绝）。

### ✅ 写完不激活根治（activated 从声称值变成验证值）

- **全类型激活核账**：每次 `activate:true` 的写，激活 POST 后交叉核对 `/sap/bc/adt/activation/inactiveobjects` 清单——该对象在列 → **降级 + 单对象激活重试一次**（绕开混合分块静默取消）→ 仍在列 → `activated.success=false` + problem 行；清单读取失败 → warning 降级保留声称值（可见缺口不静默）。推广到 prog/class/intf/fugr/func/cds 全家族（tabl/stru 已有核对统一走此通道）。金标：**`activated.success=true ⟺ 对象不在 inactive 清单`**（2 个 mock 金标测试钉住静默取消→重试→复核闭环）。
- **批量激活核账**：`POST /api/objects/activate` 两分支（整批+逐个重试）都补了 inactive 清单核账与重试；`POST /api/objects/activate/sweep` 会话收尾清扫端点（`mine:true` 默认只扫本网关用户的对象 / 显式 `objects` 清单 / `limit` 1–200 封顶默认 25 / `all:true` 显式同意才全扫——绝不批量激活别人写了一半的对象）。
- **导入核账**：`POST /api/import/package` 两阶段激活后再补一轮 inactive 清单核账（`recovered_by_accounting` / `activation_failed` + warnings 回执）。

### 插件架构地基（内置富插件 + 生态层一步到位）

- 清单体系（`bridge/plugin.json` 编译期内嵌，**数据不是代码**，永不执行）：`GET /api/plugins` 列清单 + SAP 侧状态对账（installed/bridge_version/abapgit_version/up_to_date）。
- 生命周期：install 幂等（版本一致短路/落后升级）/ uninstall 显式 `purge_bridge` opt-in（桥是跨会话公共资产防误删）/ `capabilities.abapgit_repo` 自描述。
- **第三方瘦插件生态层（零 Rust）**：`plugins/<name>/` 数据包（manifest + SAP 侧桥 ABAP + Markdown doc），启动/`POST /api/admin/reload` 热发现；`POST /api/plugins/{name}/call {op,payload?,auth?,timeout_secs?}` 通用分发器经插件自己的桥 FM 走同一线协议；write 标记参与 read_only 分级（write:true 只读系统 403，写调用不重试防双执行）；zip/URL 安装（github git_url→codeload，zip-slip 防护，8MB/200 条目上限）；MCP 每插件出工具（单 op 裸名/多 op `{mcp_tool}_{op}`，description 带不可信声明标注）；参考实现 `plugins/demo-echo`（零依赖，三个读 op）。第三方声明（manifest/doc/工具描述）一律按不可信内容处理；凭据 per-call 注入用后即清。
- 文档：[CONTRIBUTING-PLUGINS.md](CONTRIBUTING-PLUGINS.md)（ABI 契约+调试手册）、[docs/PLUGINS.md](docs/PLUGINS.md)（精选清单+安装指南）。

### 韧性

- **meta 锁探测降级**：`GET /api/objects/{type}/{name}/meta` 的 `locked` 是唯一需要 stateful 会话的字段——会话创建被拒（ICM 压力下会话上限）时端点答 200 + `lock_probe_degraded:true` + `locked:null`，stateless 字段完整保留，不再整体 502。
- `RFC_READ_TABLE` OPTIONS 72 字符行界实证与收敛：`where_lines()` 72 字节定长分块（中字面量 72 界切分实测可用；短行原样切分因 SDK 右填充在词中插白失败）——`GET /api/objects/{type}/{name}/meta` 等长 WHERE 查询不再 400。

### 已知边界（全部显式 warnings，不静默）

- TPOOL / CLAS 方法描述 / SOTR / 表技术设置（DD09L）/ 组 include **内容**不迁移；描述仅新建时写入。
- 仓库 dot 与包语言版本不一致时反序列化被拒——`pull`/`repo_add` 带 `abap_lang_vers`/`lang_version` 覆盖（云 flavor 常规操作）。

### 实测结论（A4H 816）

- 桥：安装/探测/20 连发 0.10s 均值、export 双引擎字节级一致（sha 一致）、export→delete→import round-trip 全绿；**升级自愈两次实证**（1.0.1→1.0.2 造版本不匹配 / 1.0.2→1.0.3 野生升级）：mismatch 检出→重装→排干空闲 RFC 连接→复探命中，全程无手动 reload——池连接是长命 ABAP 会话，会话内旧桥类池不随激活卸载（classrun 与直调 FM 都见新版本而池复探读旧版本），排干后立即正确。
- 激活核账：写后静默取消实测降级→单对象重试→复核闭环；sweep 显式对象闭环绿。
- repos 读面：list 14 repos / status 矩阵 / REPO_NOT_FOUND 404 / read_only 403 分级全绿。
- **repos 写面全链绿**：注册（repo dot 必须 **asx DATA-root 形态**——`from_xml` 走 `CALL TRANSFORMATION id`，repo 文件形态会 `CX_XSLT_FORMAT_ERROR`；失败不残留——`op_repo_add` 补偿删孤儿 repo）→ pull → status（SAP 侧编辑 `lstate=M`）→ push（默认与显式清单双模式，mac 侧验 commit author/消息/内容一致）→ 远端领先造冲突 → 409 `PUSH_CONFLICT`（rstate 检出，提示先 pull）→ pull 恢复 → 再 push 零覆盖（marker 1 + marker 2 + 远端行三行共存）；凭据纪律 401 `REPO_AUTH_MISSING` / 400 `PUSH_NO_AUTHOR` 实证。
- **生态层闭环绿**：demo-echo 安装（桥自装）→ echo/bridge_info/sysinfo → 未知 op 400 → doc → MCP tools/call → purge 三级删（类→组 FM 随删→包）。

## [v0.25.0](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.25.0) — 工程化：可测性、故障面收敛与门禁体系（2026-12-05）

本版本是工程化批次：写编排进程内端到端测试进 CI、修复一个真实缺陷（结束 ADT 会话不带 cookie）、lib/bin 拆分、只读守卫默认拒绝、调试状态机并锁，并落齐 fmt / 双语检查 / CHANGELOG 三条门禁。337 单测 + **64/64 真机集成**全绿（A4H 816）。

### 🐛 修复

- **结束 ADT 会话从未携带会话 cookie**：`request_raw` 的 `cookie_override` 嵌在 CSRF 分支内拼装，无 token 的 GET 静默丢失 cookie——结束 stateful 会话的 stateless GET 裸发，服务端无从知道要终结哪个 ABAP 会话；`fm_set_rfc_enabled` 的会话内元数据读取同受影响。修复后 A4H 真机实测：prog 编排两轮 + rfc_enabled FM 建立即调全部成功。
- 多字节截断 panic 全类扫尾：`set_connect_error` / explore / objects 三处字节切片遇中文消息 panic（gw3000.log 实证 316 次），统一收口 `string_utils::truncate_at_boundary`。
- 连接毒化修复：SYNTAX_ERROR 不再丢弃连接；**探针退避**——连续失败超阈值后按指数退避（封顶 ~10 分钟/次），死系统不再每分钟刷一整块 SDK 错误日志（dev_rfc.log 实证单日 183K 行）。

### 🧪 可测性（单测 322 → 337）

- **lib/bin 拆分**：`src/lib.rs` + `bootstrap.rs` 组合根，main.rs 收缩为 6 行 shim；单元测试随库编译，集成测试子进程驱动不受影响。
- **MockAdt 进程内夹具 + 11 个写编排端到端测试**：绑定回环端口的 mock SAP ADT（记录每请求 + 签发 CSRF token），断言锁→写→解锁→激活的调用序列、会话 cookie/token 传递、锁冲突/写失败/激活拒绝三族失败路径的清理语义（无孤儿锁）、accessMode 与 uriMappingError 降级链、传输请求号三级解析——零 SAP 依赖进 CI。
- **只读守卫改默认拒绝（fail-closed）**：SAP 对象面（`/api/adt`、`/api/objects`、`/api/import`、`/api/cts`、`/api/abap/run`、`/api/debug`）上非 GET/HEAD 默认拦截，未知 POST 动作也拦；只读动作（syntax/grep/format/aunit/atc/osql、调试观察面）显式放行；附全量路由清单测试。**⚠️ 拦截面较 v0.24 扩大**（cts 写、abap/run、import、objects create/activate/publish/DELETE、调试变量写新增被拦）。
- debug 运行态 7 锁并 1（`RunState`），消除 status 端点的撕裂读；`run_blocking_with_timeout` 委托去重，`sap_blocking_tasks_current` gauge 覆盖全部阻塞调用。

### 🏗️ 结构与门禁

- server.rs 按域拆分（4624→2065 行），业务模块零依赖 HTTP 面；runtime↔settings 拆环。
- **CHANGELOG.md 建档**（36 版回填自 GitHub Releases）；**README/AGENTS 双语一致性检查**进 CI（端点集合 + 标题结构两不变量）；**rustfmt 格式门禁**生效（CI fmt job + 钉住工具链自带 rustfmt）。
- README 过时内容双侧清理 9 处（状态码表补 503/409/412、错误体补 `hint` 字段、配置表补 6 个缺失变量、`/api/version` capabilities 示例补全 8 键等）。

### ⚡ 性能

- FII 接口读取 15s TTL 缓存（突发调用吸收，漂移最迟一个窗口可见）。
- release `opt-level 2`（zip 包导出耗时 -40%，v0.24 基准实测；+3.7MB 二进制）。

## [v0.24.0](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.24.0) — 全对象代码导航、上下文打包、AUnit 覆盖率、跨对象源码 Grep、批量激活与现代 RAP/MSAG 对象支持（2026-12-03）

本版本新增 14 个面向 AI Agent 研发闭环的 ADT 端点与 3 个 MCP 工具（OpenAPI 扩展至 **62 条路径**，MCP 扩展至 **24 个工具**），全部经过 SAP A4H 816 端到端实测验证。

## 新能力

### 1. 只读代码导航、上下文打包与格式化（`src/navigate.rs`）
- **全对象类型引用查询** `GET /api/objects/{type}/{name}/where-used`：两步 ADT `usageReferences` 协议，支持类、接口、程序、表/结构、CDS、函数、RAP/MSAG 等全对象类型（不再局限于函数模块）。
- **结构大纲** `GET /api/objects/{type}/{name}/outline`：解析 `objectstructure` 嵌套树，直接返回方法/类型/属性及定义与实现行号区间（支持 `?version=active|inactive`）。
- **类 / 接口继承树** `GET /api/objects/{type}/{name}/hierarchy`：经 `abapsource/typehierarchy` 查询父类与子类/实现类（`?direction=both|supertypes|subtypes`）。
- **源码历史版本** `GET /api/objects/{type}/{name}/versions` · `GET /api/objects/{type}/{name}/versions/{id}`：列出历史版本并按版本 ID 拉取快照（类支持 `?include=main|definitions|implementations|testclasses|macros`）。
- **上下文打包** `GET /api/objects/{type}/{name}/context`：单次调用返回目标对象源码 + 自动扫描其外部依赖并裁剪后的 Public API 签名（支持 `max_deps`、`include_standard`），大幅降低 Agent 上下文消耗。
- **跨对象 / 按包源码 Grep** `POST /api/objects/grep`：纯 ADT `quickSearch` 枚举 + 有界并发（6 路）拉取源码与本地行匹配（支持 `package` / `objects`、`case_sensitive`、`context_lines`），兼顾 on-prem 与 BTP。
- **SAP Pretty-Printer 格式化** `POST /api/abap/format`：通过 `abapsource/prettyprinter` 内联格式化 ABAP 源码，只读安全、不落库。

### 2. 测试覆盖率、批量激活与 CTS 补齐
- **AUnit 代码覆盖率** `POST /api/tests/aunit`：新增 `coverage: true` 与 `include_statements: true`，走 `abapunit/testruns` + `runtime/traces/coverage/measurements`（及可选语句级详情），返回分支/过程/语句覆盖率统计与逐行执行情况。
- **无状态跨依赖批量激活** `POST /api/objects/activate`：对以 `activate: false` 写入的多个交叉依赖对象，按 `tabl/stru → cds → dcl → bdef → intf → class → srvd → srvb → prog/incl → fugr → func → msag` 依赖顺序单次多对象激活，并支持失败后按序逐个重试（`retry_individually`）。
- **CTS 列表与改名** `GET /api/cts/requests` · `PUT /api/cts/requests/{number}`：补齐传输请求列表查询（支持 `?user=` / `?status=` / `?type=` / `?max=`）与描述修改。

### 3. 现代 RAP 对象与消息类（`MSAG`）完整支持
- **RAP 源码型对象**（`dcl` / `bdef` / `srvd`）：纳入 `/api/objects/{type}/{name}` 全生命周期（创建、读/写源码、查找替换、语法检查、元数据探查、激活、删除），支持 `force_regen` 与 `//` 注释风格。
- **RAP Service Binding（`srvb`）**：支持 `POST /api/objects/srvb/{name}/create`（指定 `service_definition` / `binding_type` / `binding_version` / `binding_category`），并新增 `POST`·`DELETE /api/objects/srvb/{name}/publish` 发布与取消发布（自动识别 OData V2 / V4）。
- **Message Class（`msag`）**：支持创建（可选初始 `messages` 数组）、无锁删除及 `GET`·`PUT /api/objects/msag/{name}/messages` 结构化读写消息条目。

### 4. MCP、文档与首页同步
- **MCP 新增 3 个工具**（总计 24 个）：`navigate_object`、`batch_activate`、`format_abap`，并同步补齐 `write_source` / `edit_code` / `create_object` / `delete_object` / `syntax_check` 的 Phase 3 对象类型枚举与参数 schema。
- **Web 首页更新**：`src/index.html` / `src/index.zh.html` 新增「代码导航、RAP 与远程调试」卡片，静态兜底计数更新至 `60+`。
- **文档与 OpenAPI 同步**：更新 `AGENTS.md` / `AGENTS.zh-CN.md`（新增 §15）、`README.md` / `README.zh-CN.md`（修正历史重复条目与统计口径）及 `src/openapi-base.json`（62 paths + 36 schemas）。

## 依赖与工程

- `zip` 依赖更新（`4efb102`）。
- 全量单元测试 + OpenAPI 路由契约测试 314 项通过，`cargo clippy --all-targets -- -D warnings` 零警告。

## [v0.23.1](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.23.1) — Basis 752 表读取兼容、写后校验与高频错误自愈提示（2026-12-02）

## 新能力

- **高频错误自愈 `hint`**（`src/error.rs`）：`RfcError` 响应按需自动附带 `hint` 字段（不影响无 hint 的既有契约），覆盖 `DATA_BUFFER_EXCEEDED`、`USE_ET_DATA_4_RETURN`、`SIGNATURE_STALE`、`413` 请求体过大、`OBJECT_LOCKED`、`ETAG_CONFLICT`、`ADT_DISABLED`、`RFC_NOT_AVAILABLE`、`FL 180`（72 字符行宽限制）等高频坑位，直接给出下一步恢复动作。
- **`PUT /api/objects/{type}/{name}/source` no-op 检测与 `force_regen`**：写入前比对当前源码（忽略 `\r\n`/`\n` 差异）；完全一致时默认返回 `200` + `{"written": false, "noop": true, "hint": "..."}` 跳过无意义 PUT（SAP 对相同源码不会重建 load）；传 `"force_regen": true` 时自动追加/更新注释标记并写入，强制触发重新生成 load。
- **写后可选 `verify: true`**：`PUT /api/objects/{type}/{name}/source` 支持传 `"verify": true`，写后自动回读 `?version=active` 源码核对一致性，在响应中返回 `verified: { checked, active_source_matches }`。
- **`start.sh` 守护循环防重启风暴**：增加单实例锁、端口占用让位、崩溃上限退避及残留锁自愈。

## 修复与稳定性

- **Basis 752 `RFC_READ_TABLE` 自动回退与能力缓存**：`read_table` 在缺少 `USE_ET_DATA_4_RETURN`/`ET_DATA` 的老版本系统上自动回退到传统 `DATA.WA`（并裁剪定长 `CHAR(512)` 尾部填充空格），同时在每系统 `MetadataCache` 中缓存该能力，后续调用直接走 `DATA.WA` 不再重复报错；依赖 `read_table` 的 `/api/table/read`、包导出与对象 `meta` 均同步修复。
- **构建版本自报修复**：`build.rs` 监听整个 `.git`，修复新提交后 `/api/version` 的 `commit` 字段停留在旧值的问题。
- **AGENTS.md §9 增补写后激活检查清单**：明确 `200 ≠ 激活成功`、源码写入禁走裸 ADT、`meta.active` 验证及收尾清扫 `inactiveobjects`。

## 依赖与工程

- 新增 `openapi_paths_exist_in_server_routes` 契约测试，校验 `openapi-base.json` 路径与全量路由表一致。
- `url` 升级至 `2.5.9`（修复 `RUSTSEC-2026-0592`）；`toml` 升级至 `1.2.3`，`zip` 升级至 `9.8.2`。
- `auth_tests` 环境变量读写加 `ENV_LOCK` 互斥，消除并发测试抖动。

## [v0.23.0](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.23.0) — BTP / ABAP Cloud（ADT-only）与 OAuth 浏览器授权（2026-11-21）

## 新能力

- **OAuth authorization_code 流（v0.23 主打）**：BTP trial 的 XSUAA `binding-secret` 客户端只放 `client_credentials`，而 trial ABAP 系统拒收无用户身份的 token（401 "Anmeldung fehlgeschlagen"）。现在可以走浏览器授权：`POST /api/setup/system/{name}/authorize` 拿 authorize_url → 浏览器登录 → 自动回调换 token → refresh token 落盘 `sap_oauth_state.json`（0600）+ 热注入。运行期靠 refresh_token 静默续期，重启自动水合，无需重新登录。
- **ADT-only 系统形态**：无 `ashost`/`conn` + `adt.base_url` + `adt.auth` 即 ADT-only（BTP/ABAP Cloud）——不需要占位的系统级 `auth`。就绪探针/配置台「测试」改打轻量 ADT 请求（卡片显示真实健康度）；RFC 调用入口干净拒绝 `400 RFC_NOT_AVAILABLE`；`/api/systems` 报 `auth: "adt-only"`。
- **password grant 选项**：oauth 块配 `user` + `passwd`（成对）走 XSUAA password grant（sapcli 同款）——实测部分 trial 客户端放行此 grant，是浏览器授权之外的简路。

## 修复

- **toml 写入丢 oauth 块**：API 写入系统配置时 oauth 块被静默丢弃（此前必须手工编辑 `sap_systems.toml` 才能配 BTP）；GET 回显同样丢失（编辑预填会丢块）——两处已修。
- **token_url 双重拼接**：`token_url` 按文档带 `/oauth/token` 后缀时，token 端点被拼成 `…/oauth/token/oauth/token`；已归一化兼容两种写法。
- **refresh 失败分类**：refresh 请求的网络失败不再被误标为「token 已失效，请重新授权」——只有 XSUAA 明确拒收（401 + 错误体留痕）才指引重授权，网络/限流类失败标记为可重试（探测循环自动自愈）。

## 升级说明

- 新文件 `sap_oauth_state.json`（OAuth refresh token，0600）由网关在首次授权后自动生成，已加入 `.gitignore`；路径可用 `SAP_OAUTH_STATE_FILE` 覆盖。
- 配置 BTP 系统：`sap_systems.toml` 里 `[systems.x.adt]` + `[systems.x.adt.auth.oauth]`（`grant = "authorization_code"`），配置后跑一次 authorize 流（见 AGENTS.md §13）。原来放在系统级 `auth.basic` 的占位凭据可以删掉。
- 版本一致性：tag `v0.23.0` = `Cargo.toml 0.23.0`；`GET /api/version` 自报 0.23.0。

## [v0.22.0](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.22.0) — 远程 ABAP 调试面（断点/单步/变量读写，完整吸收 vibing-steampunk）（2026-11-19）

Agent 无需 Eclipse 即可对 SAP 做远程断点调试：**设断点 → 建会话（listen）→ 触发同用户代码 → 轮询 → 看栈/变量 → 改值 → 单步 → 放行**，全程 REST/MCP。移植自 [oisee/vibing-steampunk](https://github.com/oisee/vibing-steampunk)（MIT）已验证的 ADT debugger 通道，适配网关形态（多系统作用域 / auth / read_only 分级 / MCP）。

## 新能力：`/api/debug/**`（10 端点）+ MCP 两工具

```bash
curl -X POST .../api/debug/breakpoints -d '{"targets":[{"kind":"class","name":"ZCL_MINE","line":42}]}'   # 设断点（无需会话）
curl -X POST .../api/debug/sessions -d '{"listen_secs":60}'                                              # 建会话，服务端阻塞 listen
curl .../api/debug/sessions/{sid}                                # 轮询：listening → stopped（含命中位置）
curl .../api/debug/sessions/{sid}/stack                          # 调用栈（含 ?frame=N 切帧读调用者变量）
curl .../api/debug/sessions/{sid}/variables                      # 变量树（@ROOT 自动下探；?parent=ID 展开结构/内表）
curl -X PUT .../api/debug/sessions/{sid}/variables/LV_X -d '{"value":"99"}'   # 写变量（改变真实执行！）
curl -X POST .../api/debug/sessions/{sid}/control -d '{"action":"step_over"}' # step_into/over/out/resume
curl -X DELETE .../api/debug/sessions/{sid}                      # 关会话（detach + 摘 listener + 清断点）
```

MCP：`debug_manage` + `debug_inspect` 两工具（`tools/list` 可见）。能力开关：`GET /api/version` → `capabilities.debug`。

## 设计要点（全部 A4H/816 实测，契约笔记见 `docs/DEBUGGER-CONTRACT.zh-CN.md`）

- **有状态 ADT 通道**：调试走独立会话（`X-sap-adt-sessiontype: stateful` + `sap-contextid` 保持 + 会话内 CSRF 403 自愈）——RFC 隧道不需要，纯 HTTPS 全链路可用
- **调试器与 debuggee 分属两会话**：触发走 `/api/abap/run`（每次强制新会话）或 `/api/rfc`
- **状态轮询纯读内存**：listen→attach→栈由网关后台原子 catch，agent 轮询零 SAP 往返
- **断点不绑会话**（用户态身份）：先设断点再建会话成立；断点 URI 小写敏感（网关自动小写化）
- **`DELETE /api/debug/sessions/{sid}` 连带清该用户全部外部断点**（SAP 语义）——也是清场利器
- **优雅停机善后**：SIGTERM 排空时 ~20s 内 teardown 全部调试会话，无残留 listener
- **read_only 分级**：观察类放行（只读系统可排障），仅变量写 403
- 每系统至多 1 会话（调试独占工作进程）；闲置 30min 自动拆除；`system_debug` 旗标开启标准码断点

## 修复

- **DDIC 激活假成功反核**：SAP 激活可返回 200 无消息而对象仍 inactive（append 结构实证）——写后用全量未激活清单交叉校验，假成功改判失败并给问题行
- **bp_channel 快速路径 tokio Mutex 自死锁**（移交楔死 bug，`docs/DEBUG-WEDGE-REPRO.zh-CN.md` §8）：首个 bp 操作后的所有断点操作永久楔死——单锁设计修复
- **remove_slot SLOTS 自死锁**：持守卫再刷 gauge → 网关整体假死——先释放再刷
- **listener 登记竞态**：建会话后 ~1s 内触发，debuggee 撞在登记完成前会被跳过（文档已注明等 1s）

## 验证

单测 273 绿（clippy `-D warnings` 清零）；集成 `debug_session_full_loop` 全闭环 PASS；A4H 端到端实证：断点命中→写 LV_X=99→步过→读回 100→变量写入真实改变程序最终输出。64/64 集成测试今日全绿（分批串行策略）。

## 其他

- `POST /api/abap/run`、aunit 等沿用 v0.21；`docs/DEBUGGER.zh-CN.md`（设计稿）与 `docs/DEBUGGER-CONTRACT.zh-CN.md`（逐条实测契约）随库交付
- 已知边界：AMDP/HANA 调试、DAP 协议适配器、Web/ICF 请求捕获不在本版（规划 v0.23+）

## [v0.21.0](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.21.0) — 运行期配置全热化 + abapGit 吸收/ADT 执行编排 + auth 块化（破坏性）（2026-11-18）

两个批次合并发版：**v0.20 运行期配置三期** + **v0.21 abapGit 吸收与 ADT 执行编排**，外加期间的三路审计修复与依赖安全加固。跨度 v0.19.0 → v0.21.0。

## ⚠️ 破坏性变更：auth/adt 配置块化

平铺鉴权字段全部移除，改 per-system 块结构（通道互斥由 TOML 结构性强制，不再靠装载报错）：

- 鉴权进 `[systems.{name}.auth]`：`basic` / `sso2` / `plugin` / `oauth` 主通道**四选一**，可选 `[systems.{name}.auth.snc]` 叠加
- ADT 通道独立 `[systems.{name}.adt]`：`base_url` / `tls`（mTLS：cert/key/ca）/ `auth` **整体覆盖**（缺省继承系统 auth）；BTP/ABAP Cloud 的 OAuth2 放 `adt.auth.oauth`（系统级 oauth 只服务 `/api/adt/**`）
- `${VAR}` 环境插值不变；`conn` 透传拒收鉴权键（`USER`/`PASSWD`/`MYSAPSSO2`/`SNC_*` 装载期拒绝）；含明文凭据的非 0600 配置启动时 WARN 提示
- ⚠️ **TOML 表作用域坑**：系统标量键（`default` / `pool_size` / `read_only`…）必须写在该系统 `auth`/`adt` 子表头**之前**——表头之后的键属于子表，写错位置被 `deny_unknown_fields` 拒收

**升级动作**：`sap_systems.toml` 按 `sap_systems.toml.example` 迁移（`.env` 单系统路径不变，存量零改动）。迁移形态已在 A4H 实机重启验证。

## 🚀 v0.20：运行期配置全热化

- **系统 CRUD**：`POST /api/setup/system`、`GET/PUT/DELETE /api/setup/system/{name}`、`PUT /api/setup/default`——验证→测连→落盘→热替换（旧池排空），全程不重启；改名不支持（URL 段+toml 键+审计三重标识）
- **网关热设置**：`GET/PUT /api/settings`（超时/限流/只读/API key/排空/更新检查/语言），落盘独立 `sap_gateway.toml`（0600；优先级 文件>env>默认）；API key 热切换下次请求即生效
- **配置台**：`/setup` 升级为浏览器端完整配置台（系统卡片 CRUD / 测试连接 / 重载 / 设置面板 / 重启按钮），首页加入口
- **两处行为变更**：① `SETUP_LOCK` 从「配置后一律锁定」改为**按部署形态判定**（无鉴权+非回环 → 403 `SETUP_LOCKED`；`SAP_SETUP=force` 豁免）；② `/api/admin/reload` 与 `/api/admin/restart` 挂上**配置写同款门**（无鉴权部署须回环监听+回环 Host，防 DNS rebinding）——原先无鉴权可远程触发重启

## 📦 v0.21：abapGit 吸收 + agent 运行面

**包导出/导入**：

- `GET /api/export/package/{devclass}` — 包序列化为 abapGit 风格文件树 zip（`.abapgit.xml` + `export_manifest.json` + `src/`），递归子包；读失败不中断（manifest 记录 gap）；`?manifest=true` 零成本预览
- `POST /api/import/package/{devclass}` — 回灌导出 zip：`?dry_run=true` 零写入预检、缺失包先建、依赖有序创建、**两阶段激活+失败重试**（批内前向引用自愈）、`?overwrite=false` 跳存量、`?activate=false` 留 inactive 人工审
- `GET /api/objects/{type}/{name}/meta` — 写前一把梭：exists / locked / active / author / changed_by，一次往返

**六个运行面端点**（sapcli 吸收，全走 ADT 通道）：

- `POST /api/abap/run` — 临时 classrun 类跑 ABAP 片段，用完即删（强制新 ADT 会话，绕开 classrun 元数据缓存坑）
- `POST /api/tests/aunit` — ABAP Unit（json / junit4 / raw），1s 短询不撞客户端超时
- `POST /api/atc/run` — ATC 检查，findings JSON（质量门禁：写完代码跑一轮）
- `POST/GET /api/cts/requests…` — CTS 传输请求创建 / 读取 / 释放 / 删除
- `GET /api/objects/search?q=` — 全对象类型 ADT 快搜（补 `functions/search` 只搜 FM 的短板）
- `POST /api/table/osql` — OpenSQL SELECT 经 ADT 数据预览（读 ENLFDIR 等 RFC_READ_TABLE 拒读的池表，无 512 字节行帽）

写侧编排（create / replace / syntax / PUT source，func 的 `rfc_enabled` 与 `doc`）不变。`read_only` 部署：导出 / meta / dry_run / osql 放行，写入与执行类照常 403。

## 🔒 安全与依赖加固

- **rustls 栈升级**清 10 条 OSV 命中（含 TLS 会话密钥 Debug 泄露、证书验证缺陷）
- **RustSec audit 门禁进 CI**：audit-check 按 SHA 固定 + 每周一定时跑（advisory 库在两次 push 之间也会更新）
- yoke-derive 0.8.3（已被 crates.io yank）→ 0.8.4；toml 家族 → 1.2.1

## 🐛 修复

- **set_chars 按 UTF-16 代码单元计数**——非 BMP 字符（生僻字等）此前按 code point 计数，静默截断一半
- **池耗尽语义**：acquire 预算跟随请求超时（`min(120s, 超时−1s)`），池耗尽从误报 504 改为 **503 `POOL_EXHAUSTED`**
- `/api/rfc` 与 `/api/functions/{name}/invoke` 响应回显 `unknown_fields`——契约外顶层键只警告不拒绝，拼写错误不再静默失效
- MCP `invoke_rfc` schema 补 `retry` 参数（字段本就存在，仅声明遗漏）
- 集成测试服务器 SIGKILL→SIGTERM 优雅停机——ICM 会话抖动型假失败的根因修复
- 首页降级横幅色彩语义修复（状态只由 ✓/✗ 承载）+ 英文页探错消息本地化；`/setup` 同步
- 文档删除不存在的 `SAP_ALLOWED_GROUPS` 一节（未实现的开关不该出现在文档里）
- `start.sh` 端口检查 macOS 误报修复（`netstat -tln` 是 Linux 语法 → `lsof` 优先）

## 🔧 CI / 构建

- runner 钉 `ubuntu-24.04`（ubuntu-latest 正迁移 Ubuntu 26）；`rust-toolchain.toml` 锁 1.100.0，本地与 CI 同版本
- 发版链已有三道门：tag↔Cargo.toml 一致性 + stub SDK clippy/单测 + RustSec audit
- 修 release 交叉构建两连坑：① `rust-toolchain.toml` 锁定后交叉 std 装到 default toolchain（linux-aarch64 / darwin-x86_64 `E0463`）——build job 改为从锁文件解析 channel 显式传入；② 解析步骤在 windows-latest 默认 pwsh 下产出空值——显式 `shell: bash`

## 📦 安装与升级

预编译二进制不包含 SAP NWRFC SDK（版权限制）：解压后把 SDK 库文件放入 `nwrfcsdk/lib/<os>-<arch>/`，或以 `SAP_SDK_DIR` 指向安装路径。

从 v0.19 升级：**唯一必须动作是迁移 `sap_systems.toml` 的 auth 块**（见顶部破坏性变更）；`.env` 部署零改动。其余配置完全兼容，替换二进制后 `POST /api/admin/restart` 一条命令完成（注意 admin 门：无鉴权部署只能从回环调用）。

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.19.0...v0.21.0

## [v0.19.0](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.19.0)（2026-11-05）

四大主题：**签名即写即调**（SDK 描述符缓存点名移除）、**全惰性启动**（SAP 连不上也照常起）、**三路审计的安全/性能加固**、**注册表登记参数反转修复**。

## 🔄 签名即写即调——SDK 描述符缓存点名移除

实测推翻了 v0.18 的前提「SDK 描述符按连接缓存」：sapnwrfc.h 明言 RFC Runtime 为**每个 SYSID 进程级**维护一份描述符缓存（与连接无关）——删除重建 FM 后即使 `reload` 换掉全部连接，新参数仍报 `RFC_INVALID_PARAMETER`。v0.19 接入四个缓存管理 API（`RfcGetCachedFunctionDesc` / `RfcRemoveFunctionDesc` / `RfcGetCachedTypeDesc` / `RfcRemoveTypeDesc`）：

- func 写入/删除钩子自动点名移除 SDK 缓存条目——**删除重建的新签名立即可调**（A4H 实测：v1 调用定格 → 删重建加 `IV_B` → 不 reload 不重启直接调出 `EV_SUM=42`）
- `POST /api/admin/reload` 升级为三层同清（连接池换代 + 元数据清空 + SDK 缓存按名移除），响应新增 `sdk_desc_removed` / `sdk_type_removed`
- 参数错误提示与 `409 SIGNATURE_STALE` 全部改指 reload——**任何签名变更都不再需要重启进程**

## 🚀 全惰性启动——SAP 连不上也照常起

v0.16 的默认系统 fail-fast 在真实部署里得不偿失（VPN 半开/对端维护期间守护循环空转 40+ 次）。v0.19 起所有系统一律惰性池，**网关永远起得来**：

- 建连失败统一 `503 SYSTEM_UNREACHABLE`（附原始 RFC 详情）；60s 周期探测，SAP 恢复后状态自动翻绿
- `/api/systems` 增 `connected` / `connect_error`；`/ready` 保持严格 503 供 LB 摘流
- `/api/version` 的 sap 块与全量 systems 块真并行取数（握手挂起型不可达从串行 20s 降到 ≤10s），失败写 60s 负缓存（二次调用 0.4ms）
- 首页状态区三态渲染：绿就绪 / 琥珀「网关已启动 · SAP 连接异常」**逐系统列出** ✓ Sysid 与 ✗ 原因（成功连接的系统也可见），30s 轮询
- 配置形状错误（toml 语法/缺 default）仍启动即退——那是真 bug，不属于连接问题

## 🔒 安全与性能加固（2026-11-05 三路审计）

P0：

- **setup 锁定**：已配置部署默认拒绝 `POST /api/setup/system`（403 `SETUP_LOCKED`）——无鉴权部署上开放的引导写入 = 凭据中继 + 内网探测面。`SAP_SETUP=force` 豁免；`capabilities.setup` 如实反映
- **重试双执行**：响应丢失场景的自动重试可能双执行非幂等 BAPI → `/api/rfc` 请求体与平坦端口增 `retry`（默认 `true` 保持兼容；**写操作传 `false`**），重试计入 `rfc_call_retries_total` 指标
- version 取数真并行（原 `futures_join_all` 实为顺序轮询）；Dockerfile 运行镜像补 curl（compose 健康检查此前必挂）

P1：敏感文件 0600（toml/registry.json）；env 合成系统落盘保留 `${SAP_PASSWD}` 引用而非明文；reload/drain 的 CPIC 关闭挪阻塞线程池；在途阻塞任务 gauge（`sap_blocking_tasks_current`）；MCP invoke 与 `/api/rfc` 共用审计/指标/漂移提示链路；openapi 基础规范外置 `openapi-base.json`；CI actions SHA 固化 + release 增测试门；`start.sh` 守护循环直接 exec 预编译二进制

## 🐛 注册表登记参数反转修复（v0.15 起受影响）

`auto_register_func` 两个实参自 v0.15（4a140ab）起传反——通过网关写入自动登记的条目 alias 变成了系统名（如 `a4h-2`）、`func_name` 变成 SYSID，**这批条目的交付端口 `POST /api/invokes/{alias}` 全部失效**。已修复并 A4H 端到端验证。

⚠️ **升级动作**：v0.15–v0.18 期间经网关写入（自动登记）的函数，请重新 `PUT /api/registry/{alias}` 登记一次（或重写一次 FM 触发自动登记）以修正字段。

## 🔧 其他

- CI stub SDK 修复：void 桩对指针返回函数吐垃圾值导致假失败；`sapnwrfc.def` 补 4 个缓存管理符号（Windows stub 链接 LNK2019）并改 ASCII 注释（lib.exe 按 ANSI 代码页解析，UTF-8 中文注释在中文 Windows 上会吞行）
- clippy 三处；测试的 systems_file 指向临时目录（不再污染工作区）
- `.env.example` 补 `SAP_MODE` / `SAP_SETUP` / `SAP_OPEN_BROWSER` / `SAP_REGISTRY_FILE`

## 📦 安装与升级

预编译二进制不包含 SAP NWRFC SDK（版权限制）：下载解压后需将 SDK 库文件放入 `nwrfcsdk/lib/<os>-<arch>/`，或以 `SAP_SDK_DIR` 指向已安装路径。

从 v0.18 升级：配置（`sap_systems.toml` / `SAP_*` 环境变量）完全兼容，替换二进制后用 `POST /api/admin/restart` 一条命令完成。别忘了上面注册表条目的重新登记。

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.18.0...v0.19.0

## [v0.18.0](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.18.0)（2026-11-01）

两大主题：**运维免重启**（v0.18 主体）与 **ADT 写入在旧补丁级系统上的兼容加固**。

## 🔄 运行期重载——改签名不再需要重启进程

改了 SAP 端 RFC 参数后，原先是"必须重启网关进程"：SDK 按连接缓存函数描述符、网关按函数名缓存元数据，两层缓存只有进程重启才能刷新；而裸停机对调用方又表现为连接被拒。v0.18 一次解决：

- `POST /api/admin/reload`：连接池引入代次（epoch）——acquire 丢弃落后代次的连接、release 在换代后直接关闭旧连接，同时清空函数/DDIC 元数据缓存。监听不断、在途请求不受影响，**效果等同重启但不中断服务**
- `POST /api/admin/restart`：`202` 后异步排空并 `exit(0)`，用于 `.env` 或二进制变更——须由 supervisor 拉起（`start.sh` 守护循环 / launchd / systemd）
- 排空停机：SIGTERM/SIGINT 后 `/ready` 立即返回 `503 + Retry-After`，监听继续服务在途请求，窗口结束（`SAP_DRAIN_SECS`，默认 5s，`0` 关闭）才优雅停机——调用方拿到的是可重试信号而非 ECONNREFUSED
- `start.sh` 默认守护循环：进程退出后 1s 自动拉起；`SAP_GUARD=off` 退回单次 exec
- 两个新端点已入 openapi 文档

实证：改签名后 `reload` 即刻生效；升级到 v0.18.0 本身就是用 `restart` 端点完成的（排空 → 退出 → 守护循环拉起新二进制）。

## 🧪 类本地测试类（CCAU）写入通道（实验）

- `PUT /api/objects/class/{name}/source` 新增 `include: "testclasses"`：可远程写 ABAP 类的本地测试类（ABAP Unit）
- 防呆：非 `testclasses` 或非 class 类型一律 `400 INCLUDE_UNSUPPORTED`，防拼写错误静默覆盖主源码
- ⚠️ **实验状态**：旧系统（752）上测试类的**首次创建**仍被服务端拦截，首建需 SE24/Eclipse 手动完成；include 已存在时的更新流程待建成后验证。常规类型路径行为不变

## 🛠 旧补丁级系统（7.52）ADT 写入兼容

针对 ED1/752 这类旧补丁级系统实测出的修复：

- 负载均衡坏节点容错：传输层断连与 Web Dispatcher `uriMappingError`（500，实测 200/500 交替）自动原样重发一次，会话 cookie / CSRF 状态保留
- URI mapper 只认小写：锁定报 `uriMappingError` 时自动降级小写 base 重试，后续 PUT/元数据/解锁/激活沿用降级后的 base
- 锁定参数降级链：MODIFY+stateful → EXCLUSIVE → 无 accessMode → 无 stateful（752 实证 include 锁带 stateful 头报 400 accessMode 转换失败）
- `fm_set_rfc_enabled` 元数据协商按 406 逐级降级（Accept v3→v2→默认 xml）
- CSRF token 签不出时回落 discovery 端点，不再硬失败

## 🔧 其他

- 依赖升级：tokio 1.53.3 → 1.54.1（#15）
- 敏感字段脱敏规则覆盖 SAP 相关命名
- 文档：AGENTS 补 7.52 函数组/函数模块实测要点，修正 `create:true` 适用范围

## 📦 安装与升级

预编译二进制不包含 SAP NWRFC SDK（版权限制）：下载解压后需将 SDK 库文件放入 `nwrfcsdk/lib/<os>-<arch>/`，或以 `SAP_SDK_DIR` 指向已安装路径。

⚠️ **源码构建从本版起需要 Rust ≥ 1.85**（依赖 tokio 1.54 的 MSRV；预编译二进制不受影响）。

从 v0.17 升级：配置（`sap_systems.toml` / `SAP_*` 环境变量）完全兼容，替换二进制重启即可；之后的版本升级可用 `POST /api/admin/restart` 一条命令完成。

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.17.0...v0.18.0

## [v0.17.0](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.17.0) — 多系统连接 + 首次启动引导（2026-10-22）

两大主题：**多系统连接**（v0.16）与**首次启动引导**（v0.17）。

## 🖥️ 多系统连接——一个网关同时连 N 个 SAP 系统

- 新增 `sap_systems.toml` 多系统配置（模板见 `sap_systems.toml.example`），每个系统拥有独立的连接池 / ADT / registry 命名空间
- 所有 `/api/*` 业务端点行为不变（打到默认系统）；每个端点都有 scoped 形式——把 `/api` 换成 `/api/s/{system}` 即可指定系统，如 `POST /api/s/prd/rfc`
- `GET /api/systems` 列出已连接系统（name / default / read_only / adt / sysid / quarantined）
- 投递端口 `POST /api/invokes/{alias}` 按条目记录的 system 路由，显式 scope 与条目不符返回 `409 SYSTEM_MISMATCH`；`GET /api/registry?system=prd` 可按系统过滤
- MCP 工具接受可选 `system` 参数（默认 = 默认系统）
- 同一后端多 client（同 ashost/sysnr、不同 client）完全支持：仓库对象跨 client 共享，各条目连接池独立
- 不同后端共享同一 SYSID（如克隆的开发容器）会被隔离并返回 `503 SYSTEM_SYSID_CONFLICT`——SDK 描述符缓存按 SYSID 分区，此举避免跨后端静默串用错误签名

## 🧭 首次启动引导——零配置可启动

- 全新部署（无 `sap_systems.toml`、无 `SAP_*` 连接环境变量）也能启动并监听；未配置时所有触达 SAP 的端点返回 `503 SYSTEM_NOT_CONFIGURED`
- `GET /api/setup`（公开）：还缺什么、该向用户询问哪些字段、部署是否允许写入
- `POST /api/setup/system`：校验 → 真实测试连接 → 持久化 → 热加载，全程无需重启
  - 连接先测后存：主机/凭据错误返回 `502 SETUP_CONNECT_FAILED`，不落盘
  - 密码支持 `${VAR}` 环境变量插值，明文不进配置文件
  - 首个系统自动成为默认；以 `SAP_*` 环境变量方式运行的存量部署，配置会在首次写入时一并落盘，重启无差异
- 桌面双击运行且未配置时自动打开 `/setup` 引导页（中英双语），页面提供可直接粘贴给 AI 助手的引导消息

## 🔧 其他

- 依赖小版本升级：tokio 1.53.3 / serde_json 1.0.154 / toml 1.1.8（#14）
- clippy 1.99 适配：CI 的 stable 工具链升级后 `needless_borrows_for_generic_args` 成为默认 lint，配合 `-D warnings` 修复

## 📦 安装与升级

预编译二进制不包含 SAP NWRFC SDK（版权限制）：下载解压后需将 SDK 库文件放入 `nwrfcsdk/lib/<os>-<arch>/`，或以 `SAP_SDK_DIR` 指向已安装路径。从旧版本升级：原有 `SAP_*` 环境变量配置仍然有效，无需先手工迁移。

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.15.0...v0.17.0

## [v0.15.0](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.15.0)（2026-09-25）

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.14.0...v0.15.0

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.14.0...v0.15.0

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.14.0...v0.15.0

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.14.0...v0.15.0

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.14.0...v0.15.0

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.14.0...v0.15.0

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.14.0...v0.15.0

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.14.0...v0.15.0

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.14.0...v0.15.0

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.14.0...v0.15.0

## [v0.14.0](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.14.0)（2026-09-25）

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.13.1...v0.14.0

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.13.1...v0.14.0

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.13.1...v0.14.0

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.13.1...v0.14.0

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.13.1...v0.14.0

## [v0.13.1](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.13.1)（2026-09-25）

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.13.0...v0.13.1

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.13.0...v0.13.1

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.13.0...v0.13.1

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.13.0...v0.13.1

## [v0.13.0](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.13.0)（2026-09-25）

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.12.0...v0.13.0

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.12.0...v0.13.0

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.12.0...v0.13.0

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.12.0...v0.13.0

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.12.0...v0.13.0

## [v0.12.0](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.12.0)（2026-09-25）

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.11.0...v0.12.0

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.11.0...v0.12.0

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.11.0...v0.12.0

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.11.0...v0.12.0

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.11.0...v0.12.0

## [v0.11.0](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.11.0)（2026-09-19）

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.10.0...v0.11.0

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.10.0...v0.11.0

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.10.0...v0.11.0

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.10.0...v0.11.0

## [v0.10.0](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.10.0)（2026-09-19）

## What's Changed
* chore(deps): bump governor from 0.7.0 to 0.10.4 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/10
* chore(deps): bump metrics from 0.23.1 to 0.24.6 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/9
* chore(deps): bump base64 from 0.22.1 to 0.23.1 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/6
* chore(deps): bump metrics-exporter-prometheus from 0.15.3 to 0.18.3 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/7
* chore(deps): bump actions/cache from 5 to 6 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/5
* chore(deps): bump actions/checkout from 5 to 7 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/4
* chore(deps): bump quick-xml from 0.36.2 to 0.42.0 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/8

## New Contributors
* @dependabot[bot] made their first contribution in https://github.com/Jack-Liang/sap-for-agents/pull/10

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.9.0...v0.10.0

## What's Changed
* chore(deps): bump governor from 0.7.0 to 0.10.4 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/10
* chore(deps): bump metrics from 0.23.1 to 0.24.6 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/9
* chore(deps): bump base64 from 0.22.1 to 0.23.1 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/6
* chore(deps): bump metrics-exporter-prometheus from 0.15.3 to 0.18.3 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/7
* chore(deps): bump actions/cache from 5 to 6 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/5
* chore(deps): bump actions/checkout from 5 to 7 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/4
* chore(deps): bump quick-xml from 0.36.2 to 0.42.0 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/8

## New Contributors
* @dependabot[bot] made their first contribution in https://github.com/Jack-Liang/sap-for-agents/pull/10

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.9.0...v0.10.0

## What's Changed
* chore(deps): bump governor from 0.7.0 to 0.10.4 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/10
* chore(deps): bump metrics from 0.23.1 to 0.24.6 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/9
* chore(deps): bump base64 from 0.22.1 to 0.23.1 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/6
* chore(deps): bump metrics-exporter-prometheus from 0.15.3 to 0.18.3 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/7
* chore(deps): bump actions/cache from 5 to 6 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/5
* chore(deps): bump actions/checkout from 5 to 7 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/4
* chore(deps): bump quick-xml from 0.36.2 to 0.42.0 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/8

## New Contributors
* @dependabot[bot] made their first contribution in https://github.com/Jack-Liang/sap-for-agents/pull/10

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.9.0...v0.10.0

## What's Changed
* chore(deps): bump governor from 0.7.0 to 0.10.4 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/10
* chore(deps): bump metrics from 0.23.1 to 0.24.6 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/9
* chore(deps): bump base64 from 0.22.1 to 0.23.1 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/6
* chore(deps): bump metrics-exporter-prometheus from 0.15.3 to 0.18.3 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/7
* chore(deps): bump actions/cache from 5 to 6 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/5
* chore(deps): bump actions/checkout from 5 to 7 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/4
* chore(deps): bump quick-xml from 0.36.2 to 0.42.0 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/8

## New Contributors
* @dependabot[bot] made their first contribution in https://github.com/Jack-Liang/sap-for-agents/pull/10

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.9.0...v0.10.0

## What's Changed
* chore(deps): bump governor from 0.7.0 to 0.10.4 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/10
* chore(deps): bump metrics from 0.23.1 to 0.24.6 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/9
* chore(deps): bump base64 from 0.22.1 to 0.23.1 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/6
* chore(deps): bump metrics-exporter-prometheus from 0.15.3 to 0.18.3 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/7
* chore(deps): bump actions/cache from 5 to 6 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/5
* chore(deps): bump actions/checkout from 5 to 7 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/4
* chore(deps): bump quick-xml from 0.36.2 to 0.42.0 by @dependabot[bot] in https://github.com/Jack-Liang/sap-for-agents/pull/8

## New Contributors
* @dependabot[bot] made their first contribution in https://github.com/Jack-Liang/sap-for-agents/pull/10

**Full Changelog**: https://github.com/Jack-Liang/sap-for-agents/compare/v0.9.0...v0.10.0

## [v0.9.0](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.9.0)（2026-09-19）

## v0.9.0 — MCP server, where-used, and **silky-smooth ABAP writing**

This release spans two feature batches (MCP/metadata + write capability). The headline is the write experience: agents can now **create, append, modify and delete code in existing objects seamlessly** — the three root causes of the old "can't write, have to create a new program first" behavior are each fixed.

### Writing, fixed at the root (user-reported pain)

1. **Object creation** — `POST /api/objects/{type}/{name}/create` (programs via `RPY_PROGRAM_INSERT`, functions via `RPY_FUNCTIONMODULE_INSERT` with auto group creation, classes via ADT). Even smoother: `PUT .../source` and `POST .../replace` accept `"create": true` + `"description"` — when the object is missing, the gateway creates the shell and retries, so **create + first source + activate happens in one request**.
2. **Case-drift trap eliminated** — SAP stores source in its original case while the RPY read path used to return an *uppercased* view; anchors taken from a read could never match the write path's view of the same code. Reads now request `WITH_LOWERCASE` (what you read is what is stored), and `replace` matching gained a tolerance ladder: exact → CRLF normalization → trailing-`\n` trim (last-line anchors) → **case-insensitive unique match** (multiple hits still fail with a count).
3. **MCP write tools** — `write_source` / `edit_code` bring the same semantics to Claude & friends over `POST /mcp`.

> Environment boundary, verified honestly: on **ABAP Cloud trials**, automated function-*group* creation from RFC/background sessions is silently swallowed by SAP (`RS_FUNCTION_POOL_INSERT` returns OK without registering TADIR — proven via abapGit, whose groups were created from a dialog session; 12+ parameter combinations tested). The gateway detects the non-registered group and instructs to create it once in SE80/ADT. On-prem is unaffected. Class creation via ADT is implemented per the reverse-engineered schema; trial-side acceptance still fails at one validation layer (SAP's own message is passed through verbatim).

### MCP server — the "for agents" positioning delivered

`POST /mcp` — a hand-written JSON-RPC subset over stateless Streamable HTTP (zero new dependencies), 15 tools: search/inspect/docs/**invoke** (typed timeouts)/source readers (with dependency prologue)/DDIC/table reads/ST22 dumps/syntax check/where-used/**write_source**/**edit_code**. Tool-level failures use `isError` semantics; unknown methods return `-32601`. Claude Desktop / Cursor / any MCP client can mount the gateway directly.

### Where-used + OpenAPI convenience

- `GET /api/functions/{name}/where-used` — callers of a function module via `REPOSITORY_ENVIRONMENT_SET_RFC` (dual `FUNC`/`FF` type probing; systems without the usage index return an honest empty list + note).
- `GET /docs` — Redoc interactive API docs rendering `/openapi.json`, with an offline fallback page.

### Engineering

macOS ICU startup probe (friendly guidance instead of cryptic exit 255), bilingual CONTRIBUTING guides, dependabot (cargo weekly / actions monthly), MSRV 1.75 declared, dependency refresh. Tests: unit 127 → **136**, integration 36 → **44** (incl. a full program write-lifecycle matrix and MCP write-tool roundtrips). Docs (README/AGENTS/homepage, EN/中文) fully synced.

**Full changelog**: compare [v0.8.0...v0.9.0](https://github.com/Jack-Liang/sap-for-agents/compare/v0.8.0...v0.9.0)

## [v0.8.0](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.8.0)（2026-09-19）

## OpenAPI, three layers (v0.8.0) — the headline

The gateway now speaks the lingua franca of API tooling, and turns its own DDIC metadata superpower into specs:

1. **`GET /openapi.json`** (public, unauthenticated) — the full OpenAPI 3.0.3 contract of all 20 endpoints (33 schemas, unified error contract, Host-derived servers URL, a Bearer security scheme that appears only when `SAP_API_KEY` is set). Feed it to code generators, Postman/Insomnia, Swagger UI, or an AI agent's tool registry.
2. **`POST /api/functions/{name}/invoke`** — typed invocation: the function name comes from the path, the body is structurally identical to `/api/rfc` (a `func_name` key in the body is overridden by the path). This is the target the dynamic spec generates operations for.
3. **`GET /api/openapi?functions=A,B`** (≤50 per call) — the differentiator: generates a **typed operation per BAPI** from live DDIC metadata — IMPORT params grouped into `inputs`/`struct_inputs`/`table_inputs` with types/maxLength/nested fields expanded, EXPORT scalars as an `auto_outputs` enum, output tables with `table_outputs` examples, automatic `read_return` when a RETURN table exists. Any BAPI becomes a first-class REST resource in the spec. Functions whose metadata can't be read get a visible placeholder operation with the error (gaps stay visible).

> Credit: the static spec endpoint and docs originally came from PR #3 by @cnxiehu (CI had failed on an untraceable `json!` macro delimiter issue; this release rebuilds it on a data-driven architecture — the spec body is a plain JSON literal parsed at runtime, immune to macro nesting traps).

## Consumers this unlocks

- **AI agents**: paste the spec URL into any OpenAPI-consuming framework (OpenAI custom actions, LangChain `OpenAPIToolkit`, Dify, n8n) — endpoints become typed tools with parameter schemas, no prose-doc parsing
- **Client SDKs**: `openapi-generator` produces TypeScript/Python/Go/Java clients in one command
- **Interactive docs**: Redoc/Swagger UI render the spec directly
- **Contract testing**: Schemathesis-style fuzzing and version-diff (breaking-change detection) become possible

Tests: unit 122 → 131, integration 31 → 36 (spec validity, dynamic generation, parameter validation, typed-invoke roundtrip, path-overrides-body). Docs (README/AGENTS/homepage, EN/中文) and the startup banner updated.

**Full changelog**: compare [v0.7.0...v0.8.0](https://github.com/Jack-Liang/sap-for-agents/compare/v0.7.0...v0.8.0)

## [v0.7.0](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.7.0)（2026-09-19）

## Connection-pool stability (v0.7.0) — the headline

Fixes user-reported **"occasional `RFC_INVALID_HANDLE` / handle-invalid errors on curl"**. The pool used to hold connections that SAP or the network path had silently dropped (laptop sleep/wake, VPN reconnects, firewall/NAT idle timeouts, gateway idle policies) — nothing notifies the client, so the first requests after such a gap ran into dead handles. Three layers now absorb this:

1. **Idle validation at checkout** — connections idle longer than `SAP_POOL_IDLE_VALIDATE_SECS` (default 30s, `0` disables) are `RFC_PING`-validated before being handed out; zombie connections are discarded and rebuilt at checkout instead of poisoning the first requests.
2. **Guaranteed-fresh retries** — on a communication-class failure the retry now uses a **newly created** connection instead of popping the idle stack (after SAP-side mass disconnects the stack is all dead connections; v0.6.0's retry could grab a second dead one and leak the error to the caller).
3. **Retryable connection setup** — bounded retry (up to 3 rounds, 300ms backoff) now also covers connection *creation* failures of a retryable class, e.g. the `RFC_LOGON_FAILURE` "error in license check" window while SAP is still warming up after a restart.

Verified with controlled failure injection (container restart + dead pooled connections + 16 concurrent calls): v0.6.0 leaked errors intermittently; each layer removed one leak class; final round **16/16 requests succeeded with zero failures** (8 dead connections + 3 warm-up-window create failures all recovered transparently).

> Diagnosing your own environment: when a dead connection is detected the gateway now logs a `WARN` with the SAP error code — `6 RFC_CLOSED` (peer closed), `1 RFC_COMMUNICATION_FAILURE` (network path), `13 RFC_INVALID_HANDLE` (SAP-side session gone). A few samples of that line will tell you what's killing connections in your setup.

## Read-only mode

New `SAP_READ_ONLY=1` (also `true`/`yes`/`on`) turns the gateway's own write endpoints off — `PUT /api/objects/*/source`, `POST /api/objects/*/replace` and non-read `/api/adt/*` methods return `403 READ_ONLY`. A one-switch risk reduction for cautious deployments. Deliberate semantics (documented in AGENTS.md too):

- `POST .../syntax` stays available — nothing is stored.
- `POST /api/rfc` is **not** blocked: RFC calls cannot be reliably classified read/write by name; SAP-side authorizations remain the real boundary.

## Test coverage

Integration tests grew from **17 → 31** (against a real SAP): the structured dump endpoints (`/api/dumps` list/grouped/detail), source reading incl. `?prologue=true` dependency inlining, `/api/table/read`, syntax check (error detection + clean pass), read-only mode (3 tests) and idle validation end-to-end. Unit tests 118 → 122. Docs (README/AGENTS, EN/中文) and `.env.example` updated for both new knobs.

**Full changelog**: compare [v0.6.0...v0.7.0](https://github.com/Jack-Liang/sap-for-agents/compare/v0.6.0...v0.7.0)

## [v0.6.0](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.6.0) — 代码修改 / Code modification, ST22 dumps, universal source reading（2026-09-05）

## Code modification (v0.6.0) — the headline

The gateway can now **edit ABAP code**, not just read it. Three endpoints for programs, classes and function modules (`{type}` = `prog` / `class` / `func`):

```bash
# AI-style editing: unique find-and-replace + activate
curl -X POST http://127.0.0.1:3000/api/objects/prog/ZMY_REPORT/replace \
  -H "Content-Type: application/json" \
  -d '{"old_string":"WRITE '\''old'\''.","new_string":"WRITE '\''new'\''."}'

# Full-source write
curl -X PUT http://127.0.0.1:3000/api/objects/class/ZCL_FOO/source \
  -H "Content-Type: application/json" -d '{"source":"CLASS zcl_foo ..."}'

# Syntax check WITHOUT writing (source sent inline, nothing stored)
curl -X POST http://127.0.0.1:3000/api/objects/prog/ZMY_REPORT/syntax \
  -H "Content-Type: application/json" -d '{"source":"REPORT z.\nWRITE 1."}'
```

- The full ADT write sequence — **stateful session → LOCK → PUT → UNLOCK → activate** — runs inside one gateway request; the lock handle never crosses requests (ADT locks are bound to the ABAP session).
- Activation failure is a **logical** result: HTTP 200 with `activated.problems[]` (`"Line N: text"`), not a transport error.
- `replace` enforces a unique match (0 or >1 hits → 400 with guidance); `\r\n`/`\n` differences are normalized. Function-module groups are resolved automatically.
- Known ADT semantics documented: FM parameter blocks are metadata-owned (anchor edits in the function body); lock conflicts return 409 with SAP's own message.
- Robustness: `panic=abort` removed from the release profile — a panicking handler now only drops that connection instead of killing the process.

## Structured ST22 dump analysis (v0.5.0)

- `GET /api/dumps` — structured short-dump list (error type, terminated program, user, time, message, key) parsed from the ADT Atom feed.
- `GET /api/dumps/grouped` — dumps collapsed by (error type, program): **what keeps failing**, with `latest_key` plugging straight into the detail endpoint.
- `GET /api/dumps/{key}/detail` — one dump's header, termination point (include/line/procedure) and full call stack — a few KB of JSON instead of the 45KB–1MB raw ST22 text.
- `GET /api/functions/{name}/source?prologue=true` — source plus a dependency prologue: every `CALL FUNCTION 'X'` target inlined as a compact signature block. One round trip = code + the contracts of what it calls.

## Universal source reading (v0.5.1)

- `/api/functions/{name}/source` and `/api/programs/{name}/source` now fall back to ADT automatically when the RPY RFCs fail (e.g. FL 180 `Source wider than 72 char`, common in modern ABAP). The response's `source_via` field says which channel served it.

## Also in this release

- Connection-pool fix: `RFC_INVALID_HANDLE(13)` added to the discard list — a dead SAP-side session no longer poisons the pool (#d619a25).
- Homepage (EN/中文) and AI docs (`/agents.md`) updated with all new endpoints; AGENTS.md gained a "Code modification" chapter and new pitfalls (activation semantics, FM parameter block).

**Full changelog**: compare [v0.4.11...v0.6.0](https://github.com/Jack-Liang/sap-for-agents/compare/v0.4.11...v0.6.0)

## [v0.4.11](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.4.11)（2026-08-14）

## Feature / 新功能

- **新增 ADT REST 通用代理 `ANY /api/adt/{path}`**：把 SAP ICF 上的 ADT REST API（`/sap/bc/adt/**`，Eclipse ADT 用的同一套）1:1 透传到网关，用于 dump 正文、ABAP 类源码读写等开发对象操作。
  **New generic ADT REST proxy `ANY /api/adt/{path}`**: transparently forwards to the SAP ADT REST API (`/sap/bc/adt/**` — the same API Eclipse ADT uses), for short-dump inspection, ABAP class source read/write and other development-object operations.

  - 读操作（GET）直接透传；典型用法：`/api/adt/runtime/dumps`（ST22 dump 列表）、`/api/adt/runtime/dump/<key>/formatted`（dump 全文）、`/api/adt/oo/classes/<name>/source/main`（类源码）。
    GETs are forwarded as-is; e.g. `/api/adt/runtime/dumps` (dump list), `/api/adt/runtime/dump/<key>/formatted` (full ST22 text), `/api/adt/oo/classes/<name>/source/main` (class source).
  - 写方法（POST/PUT/DELETE/PATCH）自动获取并携带 `X-CSRF-Token` + 会话 Cookie，遇 403 自动刷新重试一次；凭据由网关统一持有。
    Write methods automatically fetch and attach the `X-CSRF-Token` + session cookie (one automatic retry on 403); credentials are held by the gateway.
  - `ETag` / `Last-Modified` / `If-Match` / `If-None-Match` 双向透传，支持乐观锁写流程（如类源码更新）。
    `ETag` / `Last-Modified` / `If-Match` / `If-None-Match` are passed through both ways, enabling optimistic-locking write flows (e.g. class source updates).
  - 路径按原始 percent-encoded 形式转发（保留 `%2F`/`%20` 等编码意图），解码仅用于安全校验（拒绝 `..` 段与控制字符）。
    Paths are forwarded with their original percent-encoding; decoding is only used for safety checks (rejecting `..` segments and control characters).
  - ADT 自身的 HTTP 状态码与响应体原样透传；网关侧故障才走 JSON 错误契约：`400 ADT_PATH_INVALID` / `502 ADT_UNREACHABLE` / `503 ADT_DISABLED` / `504 ADT_TIMEOUT`。
    ADT's own status codes and bodies pass through verbatim; only gateway-side failures use the JSON error contract: `400 ADT_PATH_INVALID` / `502 ADT_UNREACHABLE` / `503 ADT_DISABLED` / `504 ADT_TIMEOUT`.

## Configuration / 配置

- `SAP_ADT_BASE_URL`：ADT 基地址，默认 `http://<SAP_ASHOST>:50000`；显式设为空串可禁用代理（`503 ADT_DISABLED`）。
  `SAP_ADT_BASE_URL`: ADT base URL, defaults to `http://<SAP_ASHOST>:50000`; set to an empty string to disable the proxy (`503 ADT_DISABLED`).
- `SAP_ADT_USER` / `SAP_ADT_PASSWD`：代理认证，默认沿用 `SAP_USER` / `SAP_PASSWD`。
  `SAP_ADT_USER` / `SAP_ADT_PASSWD`: proxy credentials, default to `SAP_USER` / `SAP_PASSWD`.
- 需要目标系统启用 ADT ICF 服务（SICF）。
  Requires the ADT ICF service to be active in the target system (SICF).

## Docs / 文档

- AGENTS.md / AGENTS.zh-CN.md、`.env.example` 同步新增端点与配置说明。
  AGENTS.md / AGENTS.zh-CN.md and `.env.example` document the new endpoint and configuration.

---

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.10...v0.4.11

## [v0.4.10](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.4.10)（2026-08-14）

## Fix / 修复

- **支持 SAP 命名空间函数 `/NS/NAME`**（如 `/SDF/EWA_GET_ABAP_DUMPS`、`/BOBF/R_FRUIT`）：
  - `func_name` 校验放行命名空间前缀形态——斜杠只允许成对出现在 `/NS/` 前缀处，两段均须为合法标识符；畸形形态（`FOO/BAR`、`/SDF`、`//X`、多余/尾斜杠等）仍被拒绝。
  - `/api/functions/{name}`、`/doc`、`/source` 路由改为通配捕获 + 尾部分发，路径自带斜杠的命名空间函数名现在可以正常访问（原始斜杠与 `%2F` 编码两种 URL 形式均支持）。

  **Namespaced function modules `/NS/NAME`** (e.g. `/SDF/EWA_GET_ABAP_DUMPS`, `/BOBF/R_FRUIT`) are now accepted: validation allows an optional `/NS/` prefix (slashes only there, both segments valid identifiers; malformed forms still rejected), and the `/api/functions/{name}[/doc|/source]` routes use wildcard capture + suffix dispatch so names containing slashes resolve correctly (both raw-slash and `%2F`-encoded URLs work).

## Docs / 文档

- AGENTS.md / AGENTS.zh-CN.md 同步上述行为。
  AGENTS.md / AGENTS.zh-CN.md updated accordingly.

---

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.9...v0.4.10

## [v0.4.9](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.4.9)（2026-08-14）

## Fixes / 修复

- **RFC_RC 常量值与 NWRFC SDK 头文件对齐**（`RFC_NOT_FOUND` 18→17）：此前部分错误码会被误判。
  RFC_RC constant values aligned with the NWRFC SDK headers (`RFC_NOT_FOUND` 18→17); some return codes were previously misclassified.
- **`table_outputs` / `struct_outputs` 小写字段名静默返回空值**：字段名现在统一按大写匹配（实测修复 `BAPI_USER_GETLIST` 小写 `username` 读不到值的问题）。
  Lowercase field names in table/struct outputs silently returned empty values; field names are now normalized to uppercase.
- **非 BMP 字符截断**：写入字符串参数的长度改用 UTF-16 码元计数，emoji 等 4 字节 UTF-8 字符不再被截断。
  String input length is now measured in UTF-16 code units, so non-BMP characters (emoji, rare CJK) are no longer truncated.
- `function_doc` 的 `short_text` 不再用首个参数的描述冒充函数说明。
  `short_text` no longer falls back to the first parameter's description.

## Hardening / 加固

- `table_outputs` / `read_return` 增加输出行数上限（`MAX_OUTPUT_ROWS = 10000`），防止大结果集 OOM/DoS。
  Output rows from `table_outputs` / `read_return` are capped at 10,000 rows to prevent OOM/DoS from huge result sets.
- `timeout_secs` 钳制到 `[1, 1800]` 秒，防止恶意长超时长期占用连接池。
  Per-request `timeout_secs` is clamped to [1, 1800] seconds to prevent connections being held by abusive timeouts.
- 超时与限流 fallback 路径补充告警日志，提升可观测性。
  Warning logs added on timeout / rate-limit fallback paths for better observability.

## Improvements / 改进

- `write_outputs` 按 DDIC 真实类型分派 setter（INT / INT8 / FLOAT / XSTRING）。
  `write_outputs` now dispatches typed setters by DDIC type (INT / INT8 / FLOAT / XSTRING).
- `auto` 标量读取使用 metadata 中的真实长度，替代硬编码 255。
  `auto` scalar reads use the metadata length instead of a hardcoded 255.
- `.gitignore` 忽略 `servers.toml`，防止 server 凭据误提交。
  `servers.toml` is now git-ignored to avoid committing credentials.

## Docs / 文档

- 文档与欢迎页中英双语化。
  Docs and the welcome page are now bilingual (EN / 简体中文).
- 欢迎页补充 `/api/table/read` 端点说明（补 v0.4.8 遗漏）。
  Welcome page now documents the `/api/table/read` endpoint.

---

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.8...v0.4.9

## [v0.4.8](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.4.8)（2026-08-13）

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.7...v0.4.8

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.7...v0.4.8

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.7...v0.4.8

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.7...v0.4.8

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.7...v0.4.8

## [v0.4.7](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.4.7)（2026-08-13）

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.6...v0.4.7

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.6...v0.4.7

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.6...v0.4.7

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.6...v0.4.7

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.6...v0.4.7

## [v0.4.6](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.4.6)（2026-08-13）

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.5...v0.4.6

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.5...v0.4.6

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.5...v0.4.6

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.5...v0.4.6

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.5...v0.4.6

## [v0.4.5](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.4.5)（2026-08-13）

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.4...v0.4.5

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.4...v0.4.5

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.4...v0.4.5

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.4...v0.4.5

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.4...v0.4.5

## [v0.4.4](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.4.4)（2026-08-13）

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.3...v0.4.4

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.3...v0.4.4

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.3...v0.4.4

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.3...v0.4.4

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.3...v0.4.4

## [v0.4.3](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.4.3)（2026-08-13）

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.2...v0.4.3

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.2...v0.4.3

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.2...v0.4.3

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.2...v0.4.3

## [v0.4.2](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.4.2)（2026-08-11）

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.1...v0.4.2

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.1...v0.4.2

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.1...v0.4.2

## [v0.4.1](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.4.1)（2026-08-11）

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.0...v0.4.1

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.0...v0.4.1

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.0...v0.4.1

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.4.0...v0.4.1

## [v0.4.0](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.4.0)（2026-08-11）

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.3.1...v0.4.0

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.3.1...v0.4.0

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.3.1...v0.4.0

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.3.1...v0.4.0

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.3.1...v0.4.0

## [v0.3.1](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.3.1)（2026-08-08）

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.3.0...v0.3.1

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.3.0...v0.3.1

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.3.0...v0.3.1

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.3.0...v0.3.1

## [v0.3.0](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.3.0)（2026-08-08）

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.2.0...v0.3.0

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.2.0...v0.3.0

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.2.0...v0.3.0

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.2.0...v0.3.0

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.2.0...v0.3.0

## [v0.2.0](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.2.0)（2026-08-07）

## What's Changed
* feat: 面向 AI 的 SAP 元数据查询 API + 零配置启动 by @Jack-Liang in https://github.com/Jack-Liang/rust_sap_rfc/pull/2


**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.1.6...v0.2.0

## What's Changed
* feat: 面向 AI 的 SAP 元数据查询 API + 零配置启动 by @Jack-Liang in https://github.com/Jack-Liang/rust_sap_rfc/pull/2


**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.1.6...v0.2.0

## What's Changed
* feat: 面向 AI 的 SAP 元数据查询 API + 零配置启动 by @Jack-Liang in https://github.com/Jack-Liang/rust_sap_rfc/pull/2


**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.1.6...v0.2.0

## What's Changed
* feat: 面向 AI 的 SAP 元数据查询 API + 零配置启动 by @Jack-Liang in https://github.com/Jack-Liang/rust_sap_rfc/pull/2


**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.1.6...v0.2.0

## What's Changed
* feat: 面向 AI 的 SAP 元数据查询 API + 零配置启动 by @Jack-Liang in https://github.com/Jack-Liang/rust_sap_rfc/pull/2


**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.1.6...v0.2.0

## [v0.1.6](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.1.6)（2026-08-07）

## What's Changed
* Ci/windows build by @Jack-Liang in https://github.com/Jack-Liang/rust_sap_rfc/pull/1

## New Contributors
* @Jack-Liang made their first contribution in https://github.com/Jack-Liang/rust_sap_rfc/pull/1

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.1.5...v0.1.6

## What's Changed
* Ci/windows build by @Jack-Liang in https://github.com/Jack-Liang/rust_sap_rfc/pull/1

## New Contributors
* @Jack-Liang made their first contribution in https://github.com/Jack-Liang/rust_sap_rfc/pull/1

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.1.5...v0.1.6

## What's Changed
* Ci/windows build by @Jack-Liang in https://github.com/Jack-Liang/rust_sap_rfc/pull/1

## New Contributors
* @Jack-Liang made their first contribution in https://github.com/Jack-Liang/rust_sap_rfc/pull/1

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.1.5...v0.1.6

## What's Changed
* Ci/windows build by @Jack-Liang in https://github.com/Jack-Liang/rust_sap_rfc/pull/1

## New Contributors
* @Jack-Liang made their first contribution in https://github.com/Jack-Liang/rust_sap_rfc/pull/1

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.1.5...v0.1.6

## What's Changed
* Ci/windows build by @Jack-Liang in https://github.com/Jack-Liang/rust_sap_rfc/pull/1

## New Contributors
* @Jack-Liang made their first contribution in https://github.com/Jack-Liang/rust_sap_rfc/pull/1

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.1.5...v0.1.6

## What's Changed
* Ci/windows build by @Jack-Liang in https://github.com/Jack-Liang/rust_sap_rfc/pull/1

## New Contributors
* @Jack-Liang made their first contribution in https://github.com/Jack-Liang/rust_sap_rfc/pull/1

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.1.5...v0.1.6

## [v0.1.5](https://github.com/Jack-Liang/sap-for-agents/releases/tag/v0.1.5)（2026-08-07）

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.1.4...v0.1.5

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.1.4...v0.1.5

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.1.4...v0.1.5

**Full Changelog**: https://github.com/Jack-Liang/rust_sap_rfc/compare/v0.1.4...v0.1.5
