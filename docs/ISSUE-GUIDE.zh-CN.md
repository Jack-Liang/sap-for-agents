# 异常上报指引：给人类，也给他们的 AI

> 一句话：**你的 AI 是第一个发现异常的人**——让它把观察变成一份可复现、
> 已脱敏的 GitHub issue，而不是让它私自适应异常行为。

sap-for-agents 是 AI 的工作台：AI 调用端点、读响应、做判断。因此网关的
异常（空结果、误导性错误码、静默降级）通常是 AI 先撞上，人类往往根本
没开 SE37/SE80。这份指引定义两件事：**怎么把异常变成好 issue**，以及
**哪些数据永不离开你的机器**。

## 一、发现异常后，按顺序做

1. **确定性复现**：同一请求跑两遍，结果一致才算异常。偶发失败（超时、
   连接重置）先看 `GET /api/systems` 的 `connected`/`connect_error`——
   那是网络/SAP 侧波动，不是网关缺陷。
2. **先排除已知自愈项**：
   - 签名/行为陈旧（接口改过、缓存口径不对）→ `POST /api/admin/reload`；
   - 系统被隔离 / OAuth 需重授权 → `GET /api/systems` 看 `quarantined` / `needs_reauth`；
   - 网关版本过老 → `GET /api/version` 对照 [Releases](https://github.com/Jack-Liang/sap-for-agents/releases)。
3. **收集证据块**（AI 做，见下）。
4. **脱敏**（强制；见第三节）。
5. **起草并提交**：按第五节结构起草，人类复核后提交。

## 二、证据块（AI 的职责）

```bash
# ① 网关版本 + commit + 能力开关
curl http://127.0.0.1:3000/api/version
# ② 系统清单：SAP 版本 / 平台 / 能力面 / 连接状态
curl http://127.0.0.1:3000/api/systems
# ③ 最小失败复现：原始请求 + 原样响应（脱敏后）
```

AI 还应当做一次**最小化**：把复现请求剥到最少字段——能把 30 个参数的调用
剥成 3 个参数仍复现，报告质量完全不同。一次 issue 只报**一个**异常。

## 三、脱敏规则（合同条款，强制）

### 永不离开本机

| 类别 | 例子 | 处理 |
|---|---|---|
| 密码/密钥/令牌 | `SAP_API_KEY` 值、Bearer token、SSO2 票据、OAuth secret/refresh token | 片段也不行，整段删除 |
| 内部拓扑 | 主机名、IP、SYSID、消息服务器 | 占位符 `<ashost>` / `<sysid>`（公开沙盒如 ABAP Trial 容器除外） |
| 人员标识 | `DEVELOPER`、`IT065` 这类账号=员工工号 | `<user>` |
| 业务数据 | 表行、客户号、金额、私有 Z 代码体 | `<redacted: n rows>` 截断，或把 `Z真实对象名` 改写为 `ZREP1`（注明改名） |

### 安全且必要（请保留）

端点路径、网关错误 `key`（如 `ADT_REQUEST_FAILED`）、HTTP 状态码、SAP
版本号（如 `756`/`816`）、参数**名**（非值）、SAP 交付的标准对象名
（`BAPI_TRANSACTION_COMMIT`、`CROSS` 这类）、脱敏后的请求/响应 JSON。

### 两个特有注意点

- `GET /api/adt/**` 是**原样透传**——SAP 的 XML 里可能内嵌内部 URL/主机名，
  粘贴前扫一遍。
- cURL 示例里的鉴权一律写成 `Authorization: Bearer <token>`；`.env`/toml
  配置片段不要贴，贴"脱敏后的等价形状"。

## 四、AI 起草 issue 的工作流

1. 检测到异常 → 确定性复现 ×2；
2. 收集证据块 → 最小化请求；
3. 应用第三节脱敏清单 → **向人类明确列出替换了什么**（`<user>`、`<ashost>`…）；
4. 按第五节模板起草正文；
5. 请人类复核。**仅在人类明确授权时**才执行 `gh issue create`——对外提交
   是外向动作，AI 不得自行发布。

## 五、issue 结构（GitHub 表单会引导，这里是其骨架）

```markdown
## 摘要
<异常一句话 + 期望行为 vs 实际行为>

## 环境
网关 1.0.0 / commit 7c4f968 · SAP on-prem 7.56 (platform: onprem, adt: true) · linux 部署

## 可复现场景
1. GET  /api/…          → 200，返回 …
2. GET  /api/objects/func/<FM>/meta → {"exists": false}
期望 exists=true（该 FM 在 SE37 中确实存在）

## 证据（已脱敏）
（原始请求/响应 JSON）

## 复核清单
- [x] 无密码/密钥/令牌
- [x] 主机名已占位
- [x] 用户名已替换
- [x] 业务数据已截断
```

## 六、好与坏的对照

- ✅ 好的：`GET /api/functions/<FM>/where-used 在 v1.0.0/7c4f968 对企业系统返回
  count=0；CROSS 表同条件有数据；复现 cURL 附后（主机名已占位）`
- ❌ 坏的：`where-used 不好使`（无版本、无场景）；`连接不上 <ashost>，
  我的密码是 xxx`（泄密）；`表 ZT_AUDIT 里客户 0001002345 的数据查不出`
（业务数据外泄）。

发现问题去 [Issues](https://github.com/Jack-Liang/sap-for-agents/issues)。
