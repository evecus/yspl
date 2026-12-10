//! Web WASM 引擎托管。
//!
//! 原 1:1 版本通过 `node ysp-engine.js` 启动 Node 伴生进程；现改为在 Rust
//! 进程内直接运行内嵌引擎（见 [`crate::web_engine`]）：WASM 二进制经
//! include_bytes! 内嵌、由 wasmtime 执行，HTTP 路由由 axum 提供，
//! 不再依赖 Node.js 与外部 ysp-engine.js 文件。

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;

use crate::state::AppState;
use crate::util::log;

pub fn is_port_listening(port: u16) -> bool {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_ok()
}

/// 进程内嵌引擎句柄。
pub struct EngineHandle {
    stop: watch::Sender<bool>,
}

impl EngineHandle {
    fn shutdown(&self) {
        let _ = self.stop.send(true);
    }
}

/// 启动内嵌 Web WASM 引擎（原 Node 伴生引擎的进程内替代）。
pub fn start_companion_engine(app: &Arc<AppState>) -> Option<EngineHandle> {
    let port = app.engine_port;
    if is_port_listening(port) {
        log(format!("[引擎] Web WASM 引擎已就绪: 端口 {port} 已处于运行状态"), 0.0);
        return None;
    }
    let (stop_tx, stop_rx) = watch::channel(false);
    let app_cloned = app.clone();
    tokio::spawn(async move {
        if let Err(e) = crate::web_engine::serve(app_cloned, stop_rx).await {
            log(format!("[引擎] Web WASM 内嵌引擎退出: {e}"), 0.0);
        }
    });
    // 与原 Node 版一致：最多等待 3s 确认端口就绪
    for _ in 0..30 {
        if is_port_listening(port) {
            log(format!("[引擎] Web WASM 内嵌引擎 (wasmtime) 自动启动成功: 端口 {port}"), 0.0);
            return Some(EngineHandle { stop: stop_tx });
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    log(format!("[引擎] Web WASM 内嵌引擎已在后台启动 (端口 {port})"), 0.0);
    Some(EngineHandle { stop: stop_tx })
}

pub fn stop_companion_engine(handle: &mut Option<EngineHandle>) {
    if let Some(h) = handle.take() {
        h.shutdown();
        log("[引擎] Web WASM 内嵌引擎已停止", 0.0);
    }
}
