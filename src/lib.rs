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
//! 模块地图见 README §8。

pub mod abapgit_xml;
pub mod adt;
pub mod adt_caps;
pub mod api;
pub mod audit;
pub mod auth;
pub mod bootstrap;
pub mod bridge;
pub mod checks;
pub mod cloud_readiness;
pub mod compact_endpoints;
pub mod complete;
pub mod config;
pub mod connection;
pub mod cts;
pub mod debug;
pub mod debug_session;
pub mod delete_check;
pub mod discovery;
pub mod dumps;
pub mod error;
pub mod explore;
pub mod export;
pub mod export_object;
pub mod ffi;
pub mod function;
pub mod import;
pub mod import_object;
pub mod invoke;
pub mod invoke_engine;
pub mod logpoints;
pub mod mcp;
pub mod mcp_prompts;
pub mod metadata;
pub mod method_source;
pub mod navigate;
pub mod oauth_state;
pub mod objects;
pub mod openapi;
pub mod plugins;
pub mod policy;
pub mod pool;
pub mod quickfix;
pub mod rapgen;
pub mod refactor;
pub mod registry;
pub mod repos;
pub mod repos_adt;
pub mod rfc_server;
pub mod run;
pub mod runtime;
pub mod server;
pub mod server_config;
pub mod server_functions;
pub mod server_objects;
pub mod settings;
pub mod setup;
pub mod string_utils;
pub mod systems;
pub mod thin_plugins;
pub mod traces;
pub mod transport_diff;
pub mod ui;
pub mod users;
pub mod version;

/// 进程内测试夹具（仅测试编译；不是公开 API）
#[cfg(test)]
pub(crate) mod test_support;

pub use bootstrap::run;
