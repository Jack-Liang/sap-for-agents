//! sap-for-agents 可执行入口（薄壳）。
//!
//! 模块树与进程组装都在库内（见 `src/lib.rs` 与 `src/bootstrap.rs`）——
//! 这里只负责拉起 tokio 运行时并进入 [`sap_for_agents::run`]。

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    sap_for_agents::run().await
}
