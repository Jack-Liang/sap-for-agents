# demo-echo — 官方示例瘦插件

这是 sap-for-agents **瘦插件 ABI 的参考实现**（[CONTRIBUTING-PLUGINS.md](../../CONTRIBUTING-PLUGINS.md)
的活文档）：零 Rust、零真实业务，只演示「manifest → 桥安装 → call → MCP 工具」全链路。

## Ops

| op | 语义 | write | 返回 |
|---|---|---|---|
| `bridge_info` | 桥自报（版本/系统身份） | 否 | `{ok, bridge_version, plugin, sysid}` |
| `echo` | 原样回显 payload（协议冒烟） | 否 | `{ok, echo: <payload 原样>}` |
| `sysinfo` | 系统身份快照（多类型导出演示） | 否 | `{ok, sysid, client, user, login_lang, date_iso, code_page}` |

## 试一遍

```bash
# 桥会随首次调用自动安装（装到包 $SFA_DEMO_ECHO）
curl -X POST http://127.0.0.1:3000/api/plugins/demo-echo/call \
  -H "Content-Type: application/json" \
  -d '{"op":"echo","payload":{"hello":"world"}}'
# → {"ok":true,"echo":{"hello":"world"},"plugin":"demo-echo","op":"echo",…}

curl -X POST http://127.0.0.1:3000/api/plugins/demo-echo/call \
  -H "Content-Type: application/json" -d '{"op":"sysinfo"}'
# → {"ok":true,"sysid":"A4H","client":"001","user":"DEVELOPER",…}
```

MCP 侧（Claude 等 MCP 客户端）暴露 `demo_echo_echo` / `demo_echo_bridge_info` /
`demo_echo_sysinfo` 工具（`{mcp_tool}_{op}` 命名）。

## SAP 侧产物（装出来的东西）

- 本地包 `$SFA_DEMO_ECHO`（父 `$TMP`、SC LOCAL、standard 语言版本——云 flavor 口径，
  与内置 abapGit 桥同款）
- 类 `ZCL_SFA_DEMO_ECHO`（全部逻辑；手工最小 JSON 拼接 + 转义，零依赖）
- 组 `ZSFA_DEMO_ECHO` + RFC FM `Z_SFA_DEMO_ECHO`（薄壳转发）

删除：`DELETE /api/plugins/demo-echo?purge_bridge=true`（显式 opt-in——那是你系统里的对象）。
