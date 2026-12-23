//! SAP 连接与发现层：连接池、RFC 调用、DDIC 元数据、ADT 通道与能力探测、
//! ST22 转储分析。

pub mod adt;
pub mod adt_caps;
pub mod api;
pub mod connection;
pub mod discovery;
pub mod dumps;
pub mod ffi;
pub mod function;
pub mod metadata;
pub mod oauth_state;
pub mod pool;
pub mod rfc_server;
pub mod systems;
