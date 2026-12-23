//! 网关面域：HTTP 路由与分派、引导配置、注册表/交付端口、鉴权与令牌、
//! 策略护栏、审计文件与 UI 页面。

pub mod audit;
pub mod auth;
pub mod invoke;
pub mod invoke_engine;
pub mod policy;
pub mod registry;
pub mod server;
pub mod server_functions;
pub mod server_objects;
pub mod setup;
pub mod ui;
pub mod users;
