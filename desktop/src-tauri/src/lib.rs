// 数枢桌面壳(DataPivot):sidecar 生命周期管理 + M2 半实时能力
// (区域截图 / PTT 语音 / 悬浮卡 overlay)。
// 流程:探测空闲端口(8765 起 +1)→ 首启生成 AppSupport 数据目录与 .env 模板
//   → spawn Python sidecar → 健康检查(15s)→ 窗口导航 → 退出清理/崩溃重启一次
//
// sidecar 为 PyInstaller onedir 目录(Tauri externalBin 机制不支持目录),
// 故放在 bundle Resources(binaries/<name>-<triple>/),std::process 自管理。

mod voice;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use tauri::{AppHandle, Manager, RunEvent, Url, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_global_shortcut::{
    Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState,
};
use tauri_plugin_log::{Target, TargetKind};
use voice::Ptt;

/// 当前 sidecar 进程组 id(信号处理器用:async-signal-safe 只做 killpg)
static SIDECAR_PGID: AtomicI32 = AtomicI32::new(0);

/// SIGTERM(pkill/系统注销/关机)时清理 sidecar 进程组后退出。
/// Tauri 不处理 SIGTERM,默认直接终止会孤儿化 sidecar;kill/_exit 均
/// async-signal-safe,可在信号上下文中调用。
extern "C" fn handle_sigterm(_sig: i32) {
    let pgid = SIDECAR_PGID.load(Ordering::SeqCst);
    if pgid > 0 {
        unsafe { libc::kill(-pgid, libc::SIGTERM) };
    }
    unsafe { libc::_exit(0) };
}

const PORT_START: u16 = 8765;
const PORT_TRIES: u16 = 20;
const READY_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RESTARTS: u32 = 1;

/// sidecar 配置模板:全注释,用户取消注释填写后重启 App 生效
const ENV_TEMPLATE: &str = r#"# 数枢 DataPivot 配置模板
# 取消注释并填写后重启 App 生效(云 API,OpenAI 兼容协议)
# MODEL_API_URL=
# MODEL_API_KEY=
# MODEL_NAME=
#
# 视频链视觉模型(留空回退上方主模型)
# VIDEO_MODEL_NAME=
# VIDEO_MODEL_API_URL=
# VIDEO_MODEL_API_KEY=
#
# LangSmith 追踪(可选)
# LANGSMITH_TRACING=false
# LANGSMITH_API_KEY=
# LANGSMITH_PROJECT=
"#;

#[derive(Default)]
struct SidecarState {
    /// 当前 sidecar 主进程 pid(bootloader);退出清理按 pid 发信号
    pid: Option<u32>,
    /// 当前 sidecar 监听端口(PTT 转写 POST 用)
    port: Option<u16>,
    stopping: bool,
    restarts: u32,
}

/// 从 start 起探测空闲端口(bind 成功即空闲,listener 立即释放归还系统)。
/// 与 sidecar 同绑 127.0.0.1(桌面场景仅本机监听):macOS 的通配/特定地址
/// bind 互不冲突,探测语义必须与 sidecar 完全一致才不会误判。
fn find_free_port(start: u16, tries: u16) -> Option<u16> {
    (start..start.saturating_add(tries))
        .find(|p| TcpListener::bind(("127.0.0.1", *p)).is_ok())
}

/// ponytail: 自用 macOS 单平台,直接拼 AppSupport 路径,不做跨平台分支
fn app_support_dir(app: &AppHandle) -> tauri::Result<PathBuf> {
    Ok(app
        .path()
        .home_dir()?
        .join("Library")
        .join("Application Support")
        .join("DataPivot"))
}

/// sidecar 可执行文件路径:
/// - dev: src-tauri/binaries/data-agent-server-<triple>/data-agent-server
/// - prod: .app/Contents/Resources/binaries/data-agent-server-<triple>/data-agent-server
fn sidecar_binary(app: &AppHandle) -> PathBuf {
    let dir_name = format!("data-agent-server-{}", env!("TARGET_TRIPLE"));
    if cfg!(debug_assertions) {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("binaries")
            .join(dir_name)
            .join("data-agent-server")
    } else {
        app.path()
            .resource_dir()
            .expect("bundle 资源目录缺失")
            .join("binaries")
            .join(dir_name)
            .join("data-agent-server")
    }
}

fn sidecar_url(port: u16) -> Result<Url, String> {
    Url::parse(&format!("http://127.0.0.1:{port}")).map_err(|e| e.to_string())
}

/// HTTP 探活(§4.1:GET /sessions 返回 200 且响应体含 "sessions")。
/// 比裸 TCP connect 强:验证端口上真的是本服务,而非抢走端口的陌生进程。
fn sidecar_healthy(port: u16) -> bool {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.write_all(b"GET /sessions HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n");
    let mut buf = Vec::new();
    if stream.read_to_end(&mut buf).is_err() || buf.is_empty() {
        return false;
    }
    let text = String::from_utf8_lossy(&buf);
    text.starts_with("HTTP/1.1 200") && text.contains("\"sessions\"")
}

/// 启动 sidecar 并开线程把 stdout/stderr 转发到日志。
/// process_group(0) 让 sidecar 及其子孙(PyInstaller bootloader → python → solver.py)
/// 归入独立进程组,退出清理时 killpg 一次清干净。
fn spawn_sidecar(binary: &Path, data_dir: &Path, port: u16) -> std::io::Result<Child> {
    let mut cmd = Command::new(binary);
    cmd.env("DATA_AGENT_DATA_DIR", data_dir)
        .env("DATA_AGENT_PORT", port.to_string())
        .env("DATA_AGENT_HOST", "127.0.0.1") // 仅本机监听,与端口探测语义一致
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = cmd.spawn()?;

    for (name, stream) in [
        ("out", child.stdout.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>)),
        ("err", child.stderr.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>)),
    ] {
        if let Some(stream) = stream {
            std::thread::spawn(move || {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    log::info!("[sidecar:{name}] {line}");
                }
            });
        }
    }
    Ok(child)
}

/// 监督任务:启动 → 等就绪 → 导航;进程退出后按策略重启或放弃。
/// 每次 spawn(含崩溃重启)前重新探测端口:上一轮占用可能已变化
/// (如启动失败时端口被别的进程抢走)。
async fn supervise(app: AppHandle, state: Arc<Mutex<SidecarState>>, data_dir: PathBuf) {
    let binary = sidecar_binary(&app);

    loop {
        let port = match find_free_port(PORT_START, PORT_TRIES) {
            Some(p) => p,
            None => {
                log::error!("无空闲端口(8765 起 {PORT_TRIES} 个均被占用),放弃启动");
                return;
            }
        };
        let url = match sidecar_url(port) {
            Ok(u) => u,
            Err(e) => {
                log::error!("构造 sidecar URL 失败: {e}");
                return;
            }
        };
        let mut child = match spawn_sidecar(&binary, &data_dir, port) {
            Ok(c) => c,
            Err(e) => {
                log::error!("sidecar 启动失败(dev 模式需先运行 scripts/build-sidecar.sh): {e}");
                return;
            }
        };
        {
            let mut s = state.lock().unwrap();
            s.pid = Some(child.id());
            s.port = Some(port);
        }
        SIDECAR_PGID.store(child.id() as i32, Ordering::SeqCst);
        log::info!("sidecar 已启动 pid={} port={port}", child.id());

        // 等待就绪(HTTP 探活)或进程早夭
        let deadline = Instant::now() + READY_TIMEOUT;
        let mut ready = false;
        loop {
            if sidecar_healthy(port) {
                ready = true;
                break;
            }
            if let Some(status) = child.try_wait().expect("检查 sidecar 状态失败") {
                log::error!("sidecar 启动即退出: {status}");
                break;
            }
            if Instant::now() > deadline {
                log::error!("sidecar 就绪超时({}s)", READY_TIMEOUT.as_secs());
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        if ready {
            if let Some(w) = app.get_webview_window("main") {
                if let Err(e) = w.navigate(url.clone()) {
                    log::error!("窗口导航失败: {e}");
                }
            }
        }

        // 运行期:阻塞直到进程退出
        let status = child.wait().expect("等待 sidecar 退出失败");
        log::warn!("sidecar 退出: {status}");

        let (stopping, restarts) = {
            let s = state.lock().unwrap();
            (s.stopping, s.restarts)
        };
        if stopping {
            let mut s = state.lock().unwrap();
            s.pid = None;
            SIDECAR_PGID.store(0, Ordering::SeqCst);
            log::info!("sidecar 已停止,监督任务结束");
            return;
        }
        if restarts < MAX_RESTARTS {
            state.lock().unwrap().restarts += 1;
            log::warn!("sidecar 异常退出,1s 后重启({}/{})", restarts + 1, MAX_RESTARTS);
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }
        log::error!("sidecar 连续崩溃,放弃重启");
        state.lock().unwrap().pid = None;
        SIDECAR_PGID.store(0, Ordering::SeqCst);
        return;
    }
}

/// App 退出清理:对 sidecar 进程组发 SIGTERM 优雅退出(uvicorn 关停,bootloader
/// 随之退出),2s 后 SIGKILL 兜底清组——保证无残留进程(§4.1)。
fn stop_sidecar(state: &Arc<Mutex<SidecarState>>) {
    let pid = {
        let mut s = state.lock().unwrap();
        s.stopping = true;
        s.pid.take()
    };
    if let Some(pid) = pid {
        log::info!("停止 sidecar 进程组 pgid={pid}");
        unsafe { libc::kill(-(pid as i32), libc::SIGTERM) };
        std::thread::sleep(Duration::from_secs(2));
        unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
    }
}

// -- M2 命令 ----------------------------------------------------------------

/// 区域截图（M2 任务 2.1）：调用 macOS 原生 `screencapture -i`（交互选区，
/// 系统自带、零依赖；首用自动触发"屏幕录制"权限弹窗）。用户取消返回 Ok(None)。
/// ponytail: 返回 JSON number 数组（IPC 默认序列化），截图约数百 KB 可接受；
/// 若卡顿再换 tauri::ipc::Response 二进制通道。
#[tauri::command]
fn capture_screenshot() -> Result<Option<Vec<u8>>, String> {
    let tmp = std::env::temp_dir().join(format!(
        "datapivot-shot-{}-{}.png",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
    ));
    let path = tmp
        .to_str()
        .ok_or_else(|| "临时路径无效".to_string())?
        .to_string();
    let status = Command::new("/usr/sbin/screencapture")
        .args(["-i", "-x", &path])
        .status()
        .map_err(|e| format!("启动截图失败: {e}"))?;
    if !status.success() {
        let _ = std::fs::remove_file(&tmp);
        return Ok(None); // 用户取消（ESC）
    }
    let bytes = std::fs::read(&tmp).map_err(|e| format!("读取截图失败: {e}"))?;
    let _ = std::fs::remove_file(&tmp);
    Ok(Some(bytes))
}

/// 悬浮卡（M2 任务 2.4）：webview 收到 result 事件后推送摘要 → 卡片窗口渲染。
/// chart 只传规格（类型/标题），完整图表在展开后的主窗口查看。
/// 主窗口聚焦时不弹（用户正看着结果消息流,卡片属打扰）;仅在用户切走
/// 时弹卡提醒——对应"混合模式"里悬浮卡承载后台/屏幕场景(共识 #11)。
#[tauri::command]
fn show_card(
    app: AppHandle,
    narration: String,
    columns: Vec<String>,
    rows: Vec<Vec<serde_json::Value>>,
    total_rows: Option<u64>,
    chart: Option<serde_json::Value>,
) -> Result<(), String> {
    if let Some(main) = app.get_webview_window("main") {
        if main.is_focused().unwrap_or(false) {
            return Ok(()); // 用户在主窗口:结果已在消息流,不弹卡
        }
    }
    let card = app
        .get_webview_window("card")
        .ok_or("悬浮卡窗口不存在")?;
    let payload = json!({
        "narration": narration,
        "columns": columns,
        "rows": rows,
        "total_rows": total_rows.unwrap_or(0),
        "chart": chart,
    });
    card.eval(&format!("window.renderCard && window.renderCard({payload});"))
        .map_err(|e| format!("渲染悬浮卡失败: {e}"))?;
    card.show().map_err(|e| format!("显示悬浮卡失败: {e}"))?;
    Ok(())
}

/// 悬浮卡"展开"按钮：聚焦主窗口（不关闭卡片）。
#[tauri::command]
fn focus_main(app: AppHandle) -> Result<(), String> {
    if let Some(w) = app.get_webview_window("main") {
        w.unminimize().ok();
        w.show().map_err(|e| e.to_string())?;
        w.set_focus().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 悬浮卡"收起"按钮：隐藏卡片窗口。
#[tauri::command]
fn hide_card(app: AppHandle) -> Result<(), String> {
    if let Some(card) = app.get_webview_window("card") {
        card.hide().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// PTT 开始（输入卡麦克风按钮按住；快捷键 ⌥+空格 同一路径）。
#[tauri::command]
fn ptt_start(app: AppHandle) -> Result<(), String> {
    let port = app
        .state::<Arc<Mutex<SidecarState>>>()
        .lock()
        .unwrap()
        .port
        .ok_or("服务未就绪")?;
    app.state::<Arc<Ptt>>().inner().clone().start(app, port);
    Ok(())
}

/// PTT 停止（按钮松开；静音兜底仍有效）。
#[tauri::command]
fn ptt_stop(app: AppHandle) -> Result<(), String> {
    app.state::<Arc<Ptt>>().inner().clone().stop();
    Ok(())
}

/// macOS：把窗口设为 non-activating panel（点击不抢焦点，§4.4 悬浮卡共识 #10）
/// 并允许跨空间/全屏辅助显示。ponytail: 直接 objc msg_send 改 styleMask，
/// 不引 app-kit 整包。
///
/// 注意：NSWindowStyleMaskNonactivatingPanel 语义上仅对 NSPanel 生效，Tauri
/// 创建的是 NSWindow——mask 是否生效需在 App 实测"卡片点击后焦点不转移"；
/// 若不生效再上 object_setClass → NSPanel 的 hack（NSPanel 无额外 ivar，
/// 社区有先例）。此注释即校准旋钮。
#[cfg(target_os = "macos")]
fn make_nonactivating(window: &tauri::WebviewWindow) {
    use objc2::msg_send;
    use objc2::runtime::AnyObject;

    const NONACTIVATING_PANEL: usize = 1 << 7; // NSWindowStyleMaskNonactivatingPanel
    const CAN_JOIN_ALL_SPACES: usize = 1 << 0; // NSWindowCollectionBehaviorCanJoinAllSpaces
    const FULLSCREEN_AUXILIARY: usize = 1 << 8; // NSWindowCollectionBehaviorFullScreenAuxiliary

    let Ok(ns) = window.ns_window() else { return };
    let ns = ns as *mut AnyObject;
    unsafe {
        let style: usize = msg_send![ns, styleMask];
        let _: () = msg_send![ns, setStyleMask: style | NONACTIVATING_PANEL];
        let _: () = msg_send![ns, setCollectionBehavior: CAN_JOIN_ALL_SPACES | FULLSCREEN_AUXILIARY];
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    unsafe { libc::signal(libc::SIGTERM, handle_sigterm as *const () as usize) };
    tauri::Builder::default()
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, shortcut, event| {
                    if !shortcut.matches(Modifiers::ALT, Code::Space) {
                        return;
                    }
                    let ptt = app.state::<Arc<Ptt>>().inner().clone();
                    match event.state() {
                        ShortcutState::Pressed => {
                            let state = app.state::<Arc<Mutex<SidecarState>>>();
                            let port = state.lock().unwrap().port;
                            let Some(port) = port else {
                                log::warn!("PTT: sidecar 未就绪,忽略");
                                return;
                            };
                            ptt.start(app.clone(), port);
                        }
                        ShortcutState::Released => ptt.stop(),
                    }
                })
                .build(),
        )
        .setup(|app| {
            // 日志落盘 ~/Library/Logs/com.datapivot.desktop/(§4.1 日志落盘),
            // dev 与 release 一致,便于用户排障
            app.handle().plugin(
                tauri_plugin_log::Builder::default()
                    .targets([
                        Target::new(TargetKind::LogDir {
                            file_name: Some("datapivot".into()),
                        }),
                        Target::new(TargetKind::Stdout),
                    ])
                    .level(log::LevelFilter::Info)
                    .build(),
            )?;
            let data_dir = app_support_dir(app.handle())?;
            std::fs::create_dir_all(&data_dir)?;
            let env_path = data_dir.join(".env");
            if !env_path.exists() {
                std::fs::write(&env_path, ENV_TEMPLATE)?;
            }
            let state = Arc::new(Mutex::new(SidecarState::default()));
            app.manage(state.clone());
            app.manage(Arc::new(Ptt::new()));
            tauri::async_runtime::spawn(supervise(app.handle().clone(), state, data_dir));

            // 全局快捷键 ⌥+空格（共识 #7）；被占用时仅记日志不阻塞启动
            match app
                .global_shortcut()
                .register(Shortcut::new(Some(Modifiers::ALT), Code::Space))
            {
                Ok(()) => log::info!("全局快捷键已注册: ⌥+空格 (PTT)"),
                Err(e) => log::warn!("全局快捷键注册失败(可能被占用): {e}"),
            }

            // 悬浮卡 overlay 窗口（M2 任务 2.4）：初始隐藏,有结果时弹出
            let card = WebviewWindowBuilder::new(app, "card", WebviewUrl::App("card.html".into()))
                .title("悬浮卡")
                .inner_size(420.0, 320.0)
                .min_inner_size(320.0, 200.0)
                .resizable(true)
                .decorations(false)
                .always_on_top(true)
                .visible(false)
                .build()?;
            #[cfg(target_os = "macos")]
            make_nonactivating(&card);

            // 主窗口重新聚焦 → 收起卡片(用户回来看结果,卡片使命完成)
            if let Some(main) = app.get_webview_window("main") {
                use tauri::WindowEvent;
                let app_handle = app.handle().clone();
                main.on_window_event(move |event| {
                    if matches!(event, WindowEvent::Focused(true)) {
                        if let Some(c) = app_handle.get_webview_window("card") {
                            let _ = c.hide();
                        }
                    }
                });
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            capture_screenshot,
            show_card,
            focus_main,
            hide_card,
            ptt_start,
            ptt_stop,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            if matches!(event, RunEvent::Exit) {
                stop_sidecar(&app.state::<Arc<Mutex<SidecarState>>>().inner().clone());
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_free_port_returns_open_port() {
        let port = find_free_port(PORT_START, PORT_TRIES).expect("应能找到空闲端口");
        assert!((PORT_START..PORT_START + PORT_TRIES).contains(&port));
    }

    #[test]
    fn find_free_port_skips_taken_port() {
        // 与 sidecar 同用 127.0.0.1 占位(探测语义必须与 sidecar 绑定一致)
        let taken = TcpListener::bind(("127.0.0.1", 0)).expect("bind 随机端口");
        let taken_port = taken.local_addr().expect("获取地址").port();
        let found = find_free_port(taken_port, 2);
        assert!(found.is_some() && found != Some(taken_port));
    }
}
