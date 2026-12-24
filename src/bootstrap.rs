//! 进程组装与生命周期（composition root）。
//!
//! [`run`] 是整个网关的入口：日志初始化 → 运行模式分流（client / server /
//! both）→ client 模式的完整组装序列（配置加载、多系统注册表、热设置、
//! 能力开关、后台任务、监听）。其余函数是它的私有支撑件。
//!
//! 为什么在这里而不是 main.rs：main.rs 是薄可执行入口（只拉起 tokio），
//! 组装逻辑放进库内才能被测试与嵌入部署复用。

use std::io::IsTerminal;
use std::sync::Arc;

/// 网关主入口（原 `main()` 的主体；tokio 运行时由 bin 入口提供）。
pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    // 1. 初始化结构化日志（受 RUST_LOG 环境变量控制，默认 info）
    // ANSI 着色只在真实终端（TTY）启用：stdout 被重定向进文件时（监督器/
    // 守护进程场景），tracing_subscriber 仍默认发颜色码——编辑器里就成了一片
    // `Esc[2m` 乱码。NO_COLOR（非空值，no-color.org 约定）在 TTY 下也生效。
    let ansi = std::io::stdout().is_terminal()
        && !std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
    tracing_subscriber::fmt()
        .with_ansi(ansi)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    tracing::info!("=== Rust SAP RFC 服务启动 ===");

    // 2. 加载 .env（找不到文件不报错，可由真实环境变量替代）
    let _ = dotenvy::dotenv();

    // 2.5 审计状态自述（SAP_AUDIT_FILE / SAP_AUDIT_EXCLUDE——.env 与显式
    // env 皆可；此前 .env 开审计失效过一次且不可观测，从此启动即明示）
    tracing::info!(
        audit = crate::audit::enabled(),
        exclude_prefixes = crate::audit::exclude_count(),
        "审计配置"
    );

    // 3. 决定运行模式：client（默认）/ server / both
    let role = std::env::var("SAP_ROLE").unwrap_or_else(|_| "client".to_string());
    tracing::info!(%role, "运行模式");

    match role.as_str() {
        "client" => run_client().await?,
        "server" => run_server().await?,
        "both" => {
            // both 模式：server 在独立 OS 线程（dispatch 阻塞），client 在当前 tokio
            let server_thread = std::thread::spawn(run_server_blocking);

            // client 并行跑（直到停机或出错）
            tokio::select! {
                res = run_client() => {
                    if let Err(e) = res {
                        tracing::error!(?e, "client 模式异常退出");
                    }
                }
                _ = wait_shutdown_signal() => {
                    tracing::info!("收到停机信号");
                }
            }
            // 等 server 线程（gateway 断开后自动退出）
            let _ = server_thread.join();
        }
        other => {
            return Err(
                format!("未知的 SAP_ROLE='{}'，可选: client / server / both", other).into(),
            );
        }
    }

    tracing::info!("服务已停止");
    Ok(())
}

/// client 模式：现有 HTTP server（SAP client → REST）
async fn run_client() -> Result<(), Box<dyn std::error::Error>> {
    let dotenv_result = dotenvy::dotenv();
    let cfg = match crate::config::load() {
        Ok(c) => c,
        Err(e) => {
            print_config_guide(&e, dotenv_result.is_err());
            return Err(e.into());
        }
    };
    tracing::info!(listen = cfg.listen_addr, "client 配置加载完成");

    // macOS：SAP SDK 的 ICU 依赖是裸名引用，rpath 救不了——直跑二进制且未设
    // DYLD_LIBRARY_PATH 时 SDK 会以晦涩的 255 退出。提前 dlopen 探测给友好指引。
    #[cfg(target_os = "macos")]
    if let Err(e) = probe_macos_icu() {
        eprintln!();
        eprintln!("❌ SAP SDK 的 ICU 库加载失败: {}", e);
        eprintln!("   macOS 上 libsapnwrfc.dylib 以裸名引用 ICU（rpath 不生效）。两种解法：");
        eprintln!("   1. 用启动脚本:  ./start.sh   (自动设置库路径)");
        eprintln!(
            "   2. 直跑二进制前设置:  export DYLD_LIBRARY_PATH=<项目>/nwrfcsdk/lib/darwin-aarch64"
        );
        eprintln!("   （详见 README §Quick Start）");
        std::process::exit(255);
    }

    // 多系统组装（v0.16）：无 sap_systems.toml 时从环境变量合成单系统 default
    //（行为与旧版逐字节一致）。v0.17：连接配置全缺 → 未配置模式（空注册表照样
    // 监听，setup API 引导配置）。v0.19：全部系统惰性连接——SAP 连不上也照常
    // 启动，可达性交给探测任务（写 connect_error 供状态面展示）与调用期按需建连。
    let specs = match crate::systems::load_specs(&cfg) {
        Ok(s) => s,
        Err(e) => {
            print_config_guide(&e, false);
            return Err(e.into());
        }
    };
    let n_systems = specs.len();

    // 版本自描述（/api/version）：客户端号来自本地配置，零 RFC 成本。
    // 取**默认系统**的 CLIENT（env 合成或 toml 声明皆准）；未配置模式跳过
    // （setup 首个系统热加载时补写，见 setup.rs）。须在 specs move 前取出。
    if let Some(client) = specs.iter().find(|s| s.is_default).and_then(|s| {
        s.conn_params
            .iter()
            .find(|(k, _)| *k == "CLIENT")
            .map(|(_, v)| v.clone())
    }) {
        crate::version::init_sap_client(client);
    }

    // 热设置初始化（v0.20）：cfg（已含 sap_gateway.toml 覆盖）→ 热态，
    // 并同步各消费点快照（auth key / 限流器 / 排空窗口）。此后网关设置
    // 由 PUT /api/settings 运行期维护，无需重启。
    crate::settings::init(&cfg);
    crate::users::init();

    let registry = crate::systems::build_registry(specs, &cfg);
    let state: crate::runtime::SharedState = Arc::new(registry);
    match state.default() {
        Some(d) => tracing::info!(
            systems = n_systems,
            default = %d.name,
            "SAP 系统注册表已组装（多连接池）"
        ),
        None => tracing::warn!(
            systems = 0,
            "未配置模式启动：无任何 SAP 系统。网关照常监听，业务端点返回 503 \
             SYSTEM_NOT_CONFIGURED；Agent 引导配置：GET /api/setup → 采集 → \
             POST /api/setup/system（试连通过即落盘热加载，无需重启）"
        ),
    }

    // 认证：未设 SAP_API_KEY → None（免鉴权）；设置后 /api/* 要求 Bearer token
    //（settings::init 已写入生效 key——此处仅打日志）
    let auth_enabled = cfg.api_key.is_some();
    tracing::info!(auth_enabled, "API 认证配置");
    // 只读模式（SAP_READ_ONLY）：生效值在 settings 热态（PUT /api/settings 可切换）
    if cfg.read_only {
        tracing::warn!("🔒 只读模式已启用（SAP_READ_ONLY）：/api/objects 写端点与 /api/adt 写方法返回 403；/api/rfc 不受影响");
    }
    // Prometheus 指标（GET /metrics）
    crate::runtime::init_metrics();
    // ADT 能力自描述按默认系统视角（每系统真实开关看 /api/version 的 systems 块）；
    // 未配置模式为 false（setup 首个默认系统热加载时会翻转）
    crate::adt::init_capability_adt(state.default().is_some_and(|d| d.adt.is_some()));
    // 调试面能力同源（有 ADT 即可调试——/api/debug/** 按系统继承 ADT 配置）
    crate::debug::init_capability_debug(state.default().is_some_and(|d| d.adt.is_some()));
    // 引导式配置开关（SAP_SETUP=off 禁用 POST /api/setup/system；GET 状态仍公开）
    crate::setup::init(cfg.setup_enabled, cfg.setup_force);
    if !cfg.setup_enabled {
        tracing::info!("引导式配置已禁用（SAP_SETUP=off）：POST /api/setup/system 返回 403");
    }
    // 未配置模式自动打开引导页（SAP_OPEN_BROWSER=off 关；已配置部署从不弹）。
    // server::run 在监听成功后触发——浏览器打开时页面必然可访问。
    crate::setup::init_auto_open(state.default().is_none() && cfg.open_browser);
    // 运行档位（SAP_MODE=runtime）：消费方运行模式——只留交付端口调用面
    crate::runtime::init_runtime_mode(cfg.runtime_mode);
    if cfg.runtime_mode {
        tracing::warn!("🚀 运行档位（SAP_MODE=runtime）：仅保留 GET /api/registry 与 POST /api/invokes/**，其余 /api/* 返回 403 RUNTIME_MODE");
    }
    // 瘦插件热发现（plugins/*/plugin.json——数据不是代码，零 Rust 编译）
    let thin = crate::thin_plugins::rescan();
    if thin > 0 {
        tracing::info!("瘦插件已发现 {thin} 个（plugins/ 目录）");
    }
    // abapGit 插件开关（SAP_ABAPGIT_PLUGIN=off → /api/repos/** 503 PLUGIN_DISABLED）
    crate::runtime::init_abapgit_plugin(cfg.abapgit_plugin);
    if !cfg.abapgit_plugin {
        tracing::info!("abapGit 插件已禁用（SAP_ABAPGIT_PLUGIN=off）：/api/repos/** 返回 503");
    }
    // API 注册表（v0.12：Agent 跨会话记忆；本地 JSON 文件，坏文件自动备份）
    crate::registry::init(cfg.registry_file.clone());
    tracing::info!(
        path = %cfg.registry_file.display(),
        "API 注册表已启用（GET /api/registry）"
    );
    // OAuth authorization_code 流的 refresh token 持久化（v0.23：BTP trial 支持）
    crate::oauth_state::init(cfg.oauth_state_file.clone());
    tracing::debug!(
        path = %cfg.oauth_state_file.display(),
        "OAuth state 文件已就位（authorization_code 系统授权后落盘）"
    );
    // OpenAPI 目录的多系统注入（条目按 system 各自取接口）
    crate::openapi::init_shared_state(Arc::clone(&state));

    // SYSID 探测（并行；发现同 SYSID 系统会隔离——SDK 描述符缓存按 SYSID 分区）。
    // 周期循环：探测结果写各系统 connect_error（/api/systems 与首页状态取数），
    // SAP 恢复后 60s 内状态自动翻绿，业务请求本身也按需重试建连。
    tokio::spawn(crate::systems::probe_loop(
        Arc::clone(&state),
        std::time::Duration::from_secs(60),
    ));
    // 注册表服务目录预热（v0.13）：后台 watcher 维护 published 条目的类型化
    // operation 缓存，公开的 /openapi.json 只读缓存——不被 SAP 健康状况绑架
    tokio::spawn(crate::openapi::registry_ops_watcher());

    // 新版本检查（GitHub Releases，后台任务：启动即查 + 每 24h；失败静默）。
    // 循环内每轮读热设置——SAP_UPDATE_CHECK / PUT /api/settings 关闭后空转跳过
    tokio::spawn(crate::version::update_checker_loop());

    crate::server::run(state, &cfg.listen_addr, wait_shutdown_signal()).await?;
    Ok(())
}

/// server 模式：SAP server（被 SAP 回调 → webhook 转发）
async fn run_server() -> Result<(), Box<dyn std::error::Error>> {
    let servers_path =
        std::env::var("SERVERS_CONFIG").unwrap_or_else(|_| "servers.toml".to_string());
    let cfg = crate::server_config::load(&servers_path)
        .map_err(|e| format!("Server 配置加载失败 ({}): {}", servers_path, e))?;
    tracing::info!(path = %servers_path, funcs = cfg.functions.len(), "server 配置加载完成");

    // rfc_server::run 阻塞，放独立线程；主线程等停机信号
    let handle = std::thread::spawn(move || {
        if let Err(e) = crate::rfc_server::run(&cfg) {
            tracing::error!(code = e.code, msg = %e.message, "server 运行失败");
        }
    });

    wait_shutdown_signal().await;
    tracing::info!("收到停机信号，等待 server 线程退出（gateway 断开后自动退出）");
    let _ = handle.join();
    Ok(())
}

/// server 模式的阻塞版本（both 模式内部用）
fn run_server_blocking() {
    let servers_path =
        std::env::var("SERVERS_CONFIG").unwrap_or_else(|_| "servers.toml".to_string());
    let cfg = match crate::server_config::load(&servers_path) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("Server 配置加载失败: {}", e);
            return;
        }
    };
    if let Err(e) = crate::rfc_server::run(&cfg) {
        tracing::error!(code = e.code, msg = %e.message, "server 运行失败");
    }
}

/// 等待停机信号（Ctrl+C / SIGTERM）
async fn wait_shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("安装 ctrl-c 信号处理器失败");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("安装 SIGTERM 信号处理器失败")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => tracing::info!("收到 Ctrl+C 信号"),
        _ = terminate => tracing::info!("收到 SIGTERM 信号"),
    }

    // 调试会话善后（v0.22）：detach + 摘 listener + 清断点——残留 listener 行
    // 会静默吞掉该用户的下一个 debuggee，绝不能带进进程退出。限时 20s 自保。
    crate::debug::shutdown_all().await;

    // 排空窗口：先把 /ready 打成 503，但监听继续服务——给上游负载均衡器/前端
    // 一个「摘流量 + 退避」的机会。直接关监听的话，调用方看到的是 ECONNREFUSED，
    // 多数 HTTP 客户端对它不走重试逻辑，比 503 难处理得多。
    let secs = crate::runtime::drain_secs();
    if secs == 0 {
        tracing::info!("排空已禁用（SAP_DRAIN_SECS=0），立即停机");
        return;
    }
    // CAS：both 模式下信号被多处监听，只让第一个进入排空窗口
    if !crate::runtime::begin_drain() {
        return;
    }
    tracing::info!(
        drain_secs = secs,
        "/ready 已转 503 + Retry-After，排空窗口开始（监听仍在服务在途请求）"
    );
    tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
    tracing::info!("排空结束，开始优雅停机");
}

/// 配置缺失时的友好引导。检测「无 .env 文件」这一典型场景，给出针对性步骤。
/// `dotenv_not_found` 为 true 表示项目根目录没有 .env 文件。
fn print_config_guide(err: &str, dotenv_not_found: bool) {
    eprintln!();
    eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
    eprintln!("  ❌ 配置加载失败: {}", err);
    eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
    eprintln!();
    if dotenv_not_found {
        eprintln!("  未检测到 .env 文件。请按以下步骤操作：");
        eprintln!();
        eprintln!("  1. 复制配置模板：");
        eprintln!("       cp .env.example .env        (Linux/macOS)");
        eprintln!("       copy .env.example .env      (Windows CMD)");
        eprintln!("       Copy-Item .env.example .env (PowerShell)");
        eprintln!();
        eprintln!("  2. 编辑 .env，填入 SAP 连接参数：");
        eprintln!("       SAP_ASHOST=<SAP 应用服务器地址>");
        eprintln!("       SAP_SYSNR=00");
        eprintln!("       SAP_CLIENT=001");
        eprintln!("       SAP_USER=<你的账号>");
        eprintln!("       SAP_PASSWD=<你的密码>");
        eprintln!();
        eprintln!("  3. 重新运行：cargo run --release  （或 ./start.sh / start.ps1）");
    } else {
        eprintln!("  .env 文件已存在，但缺少必填项或值无效。");
        eprintln!("  请检查 .env 中的以下变量是否都已填写：");
        eprintln!("    SAP_ASHOST / SAP_SYSNR / SAP_CLIENT / SAP_USER / SAP_PASSWD");
        eprintln!("  完整字段说明见 README.md §3 配置。");
    }
    eprintln!();
}

/// macOS 启动期 ICU 探测：dlopen 依次尝试 SDK 目录与系统搜索路径。
/// 任何一个能打开即通过（SDK 运行时会按同样顺序解析）。
#[cfg(target_os = "macos")]
fn probe_macos_icu() -> Result<(), String> {
    let libs = [
        "libicuuc57.dylib",
        "libicudata57.dylib",
        "libicui18n57.dylib",
    ]
    .map(String::from);
    // 与 build.rs 同款目录约定：nwrfcsdk/lib/darwin-<arch>
    let arch = match std::env::var("SAP_SDK_DIR") {
        Ok(dir) => format!("{}/lib/darwin-{}", dir, std::env::consts::ARCH),
        Err(_) => format!("./nwrfcsdk/lib/darwin-{}", std::env::consts::ARCH),
    };
    for lib in &libs {
        let direct = format!("{}/{}", arch, lib);
        // 先试 SDK 目录，再试默认搜索（dlopen NULL 不需要，直接全名）
        let tried: Vec<std::ffi::CString> = [direct.clone(), lib.clone()]
            .iter()
            .map(|p| std::ffi::CString::new(p.as_str()).unwrap())
            .collect();
        // RTLD_LAZY | RTLD_LOCAL（2 | 256，macOS 常量）；dlopen 绑定在 unsafe 内完成
        let ok = tried.iter().any(|p| {
            let h = libc_dlopen(p.as_ptr(), 0x02 | 0x100);
            if !h.is_null() {
                libc_dlclose(h);
                true
            } else {
                false
            }
        });
        if !ok {
            return Err(format!("{} (tried: {:?})", lib, tried));
        }
    }
    Ok(())
}

/// dlopen 极简绑定（仅启动探测用；不引 libc crate）
#[cfg(target_os = "macos")]
fn libc_dlopen(path: *const std::ffi::c_char, mode: std::ffi::c_int) -> *mut std::ffi::c_void {
    extern "C" {
        fn dlopen(path: *const std::ffi::c_char, mode: std::ffi::c_int) -> *mut std::ffi::c_void;
    }
    unsafe { dlopen(path, mode) }
}

#[cfg(target_os = "macos")]
fn libc_dlclose(handle: *mut std::ffi::c_void) -> std::ffi::c_int {
    extern "C" {
        fn dlclose(handle: *mut std::ffi::c_void) -> std::ffi::c_int;
    }
    unsafe { dlclose(handle) }
}
