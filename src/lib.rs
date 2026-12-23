//! sap-for-agents 库入口。
//!
//! 网关的全部实现都在这里；`src/main.rs` 只是薄可执行入口（拉起 tokio 运行时
//! 后调用 [`bootstrap::run`]）。lib + bin 拆分的动机：
//!
//! - **测试即编译单元**：单元测试随库编译，进程内夹具（`test_support`）对
//!   全部模块可用，`cargo test --lib` 一次跑完；
//! - **组合根显性化**：进程组装（配置加载 → 注册表 → 探测 → 监听）集中在
//!   [`bootstrap`]，模块树不再挂在二进制入口名下；
//! - **可嵌入**：`pub` 模块让外部（未来的嵌入部署、集成测试夹具）能复用
//!   网关组件，而不是只能整个进程拉起。
//!
//! ## 域目录（v1.0.0 工程化整理）
//!
//! 65 个平铺模块归入 10 个域目录；`pub use` 再导出保持 `crate::<模块>` 的
//! 既有引用路径完全不变（外部嵌入方与全部调用点零改动）：
//!
//! | 域 | 内容 |
//! |---|---|
//! | [`sap`] | 连接池 / RFC 调用 / DDIC 元数据 / ADT 通道与能力探测 / ST22 |
//! | [`objects`] | ABAP 对象域：模型/创建/写管线/读写/导航/diff/重构/补全 |
//! | [`quality`] | ABAP Unit / ATC / quickfix / Clean Core |
//! | [`diagnostics`] | 远程调试 / 观察点 / 动态日志点 / SAT 追踪 |
//! | [`repos`] | abapGit 双通道（桥 + 免桥 ADT 面）/ 插件生态 |
//! | [`rap`] | RAP 服务生成器与发布 |
//! | [`cts`] | 传输请求管理与评审 diff |
//! | [`transfer`] | 包/单对象导出导入（abapGit 序列化模型） |
//! | [`mcp`] | MCP 协议面（48 工具 + prompts） |
//! | [`gateway`] | HTTP 路由 / 引导配置 / 注册表 / 鉴权令牌 / 策略 / 审计 / UI |
//!
//! 骨架（`bootstrap`/`runtime`/`error`/`config`/`settings`/`version`/
//! `openapi`/`string_utils`）保持平铺。模块地图见 README §8。

pub mod version;

// ---- 骨架与基础设施（平铺）----
pub mod bootstrap;
pub mod config;
pub mod error;
pub mod openapi;
pub mod runtime;
pub mod server_config;
pub mod settings;
pub mod string_utils;

// ---- 域目录 ----
pub mod cts;
pub mod diagnostics;
pub mod gateway;
pub mod mcp;
pub mod objects;
pub mod quality;
pub mod rap;
pub mod repos;
pub mod sap;
pub mod transfer;

// ---- 再导出：保持 `crate::<模块>` 既有引用路径不变 ----
pub use cts::transport_diff;
pub use diagnostics::{debug, debug_session, logpoints, traces};
pub use gateway::{
    audit, auth, invoke, invoke_engine, policy, registry, server, server_functions, server_objects,
    setup, ui, users,
};
pub use mcp::prompts as mcp_prompts;
pub use objects::{
    compact_endpoints, complete, delete_check, explore, method_source, navigate, refactor, run,
};
pub use quality::{checks, cloud_readiness, quickfix};
pub use rap::rapgen;
pub use repos::{abapgit_xml, bridge, plugins, repos_adt, thin_plugins};
pub use sap::{
    adt, adt_caps, api, connection, discovery, dumps, ffi, function, metadata, oauth_state, pool,
    rfc_server, systems,
};
pub use transfer::{export, export_object, import, import_object};

/// 进程内测试夹具（仅测试编译；不是公开 API）
#[cfg(test)]
pub(crate) mod test_support;

pub use bootstrap::run;
