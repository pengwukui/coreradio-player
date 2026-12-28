#![allow(dead_code)] // 开发期临时:全部模块装配完毕后移除并检查无死代码

mod config;
mod library;
mod logging;
mod mp3;
mod recorder;
mod state;
mod web;

use config::Config;
use library::Library;
use recorder::Recorder;
use state::{AppState, RecorderStatus};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, RwLock};
use tauri::{
    image::Image,
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Manager, WebviewUrl, WebviewWindowBuilder, WindowEvent,
};

/// 应用入口:加载配置 → 启动 axum Web 服务 → 启动流录制器 → 创建窗口与系统托盘。
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            // 第二个实例被启动:把已有窗口带到前台并聚焦,而不是再开一个
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.show();
                let _ = w.set_focus();
            }
        }))
        .setup(|app| {
            // ---- 1. 配置:从应用数据目录加载,解析缓存目录 ----
            let app_data = app.path().app_data_dir()?;
            std::fs::create_dir_all(&app_data)?;
            let config_path = app_data.join("config.json");
            let mut config = Config::load(&config_path);
            // cache_dir 为空时回退到 <app_data>/cache
            if config.cache_dir.trim().is_empty() {
                config.cache_dir = app_data.join("cache").to_string_lossy().to_string();
            }
            // 界面语言:auto 时跟随系统,否则用显式设置(窗口标题与托盘菜单据此本地化)
            let is_zh = resolve_lang(&config.language);

            // ---- 1.5 日志:写入 <app_data>/logs/player.log(滚动 5MB),镜像 stderr ----
            logging::init(&app_data.join("logs"), config.verbose);
            logging::info(&format!(
                "应用启动 · 端口={} · 并行连接={} · verbose={}",
                config.port, config.parallel_connections, config.verbose
            ));

            // ---- 2. 共享状态 ----
            let library = Arc::new(Mutex::new(Library::new(
                config.songs_dir(),
                config.playlist_file(),
                config.max_cache_bytes(),
                config.bytes_per_second,
            )));
            let status = Arc::new(RwLock::new(RecorderStatus::new(config.stream_url.clone())));
            let state = AppState::new(Arc::new(config), config_path, library, status);

            // ---- 3+4. Web 服务:独立线程 + 独立 tokio runtime,异步绑定端口后服务 ----
            // 端口的挑选与绑定都在 runtime 内用异步 bind 完成(放弃 from_std——它把 std
            // socket 跨线程注册后 reactor 不驱动该 socket,导致 accept 永不触发)。
            // 选定的端口经通道回传给 setup,setup 据此创建窗口。
            let (port_tx, port_rx) = std::sync::mpsc::channel::<u16>();
            let axum_app = web::router(state.clone());
            let start_port = state.config.port;
            std::thread::Builder::new()
                .name("coreradio-web".to_string())
                .spawn(move || {
                    let rt = match tokio::runtime::Builder::new_multi_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(rt) => rt,
                        Err(e) => {
                            logging::error(&format!("[web] 创建 tokio runtime 失败: {}", e));
                            return;
                        }
                    };
                    rt.block_on(async move {
                        let mut port = start_port;
                        let listener = loop {
                            match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
                                Ok(l) => break l,
                                Err(e) => {
                                    if port >= 65535 {
                                        logging::warn(&format!("[web] 端口均不可用,回退到系统分配端口: {}", e));
                                        match tokio::net::TcpListener::bind(("127.0.0.1", 0)).await {
                                            Ok(l) => break l,
                                            Err(e2) => {
                                                logging::error(&format!("[web] 系统端口绑定也失败: {}", e2));
                                                return;
                                            }
                                        }
                                    }
                                    logging::debug(&format!("[web] 端口 {} 被占用,尝试 {}", port, port + 1));
                                    port += 1;
                                }
                            }
                        };
                        let actual_port = match listener.local_addr() {
                            Ok(addr) => addr.port(),
                            Err(e) => {
                                logging::error(&format!("[web] 获取本地地址失败: {}", e));
                                return;
                            }
                        };
                        if port_tx.send(actual_port).is_err() {
                            logging::warn("[web] 主线程已退出,无需服务");
                            return;
                        }
                        logging::info(&format!("[web] 监听器就绪,开始服务 127.0.0.1:{}", actual_port));
                        if let Err(e) = axum::serve(listener, axum_app).await {
                            logging::error(&format!("[web] 服务错误: {}", e));
                        }
                        logging::info("[web] 服务已退出");
                    });
                })
                .expect("启动 web 服务线程失败");

            // 等待 web 线程回传实际绑定端口(异步绑定毫秒级完成,不会明显阻塞启动)
            let actual_port = port_rx.recv().expect("web 服务线程未能回传端口");

            // ---- 5. 启动流录制器 ----
            let stopped = Arc::new(AtomicBool::new(false));
            {
                let rec_state = state.clone();
                tauri::async_runtime::spawn(async move {
                    Recorder::new(rec_state, stopped).run().await;
                });
            }

            // ---- 6. 创建主窗口(经 axum 加载内嵌页面,前端纯 HTTP、无 IPC)----
            let url = format!("http://127.0.0.1:{}/", actual_port);
            let window = WebviewWindowBuilder::new(
                app,
                "main",
                WebviewUrl::External(url.parse().expect("无效的播放页面地址")),
            )
            .title(if is_zh {
                "CORE RADIO · 本地缓存播放器"
            } else {
                "CORE RADIO · Local Cache Player"
            })
            .inner_size(920.0, 780.0)
            .min_inner_size(560.0, 520.0)
            .resizable(true)
            .center()
            .build()?;

            // ---- 7. 关闭按钮 → 最小化到托盘(不真正退出)----
            let app_handle = app.handle().clone();
            window.on_window_event(move |event| {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    if let Some(w) = app_handle.get_webview_window("main") {
                        let _ = w.hide();
                    }
                }
            });

            // ---- 8. 系统托盘 ----
            // 读取 tauri-build 嵌入可执行文件的应用图标作为托盘图标(无需 image-png feature)
            let icon = Image::from_app_icon_resource(32).expect("托盘图标加载失败");
            let (label_toggle, label_play, label_quit) = if is_zh {
                ("显示/隐藏窗口", "播放/暂停", "退出")
            } else {
                ("Show/Hide Window", "Play/Pause", "Quit")
            };
            let item_toggle = MenuItem::with_id(app, "toggle", label_toggle, true, None::<&str>)?;
            let item_play = MenuItem::with_id(app, "playpause", label_play, true, None::<&str>)?;
            let item_quit = MenuItem::with_id(app, "quit", label_quit, true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&item_toggle, &item_play, &item_quit])?;

            let app_handle_tray = app.handle().clone();
            let tray = TrayIconBuilder::new()
                .icon(icon)
                .tooltip(if is_zh {
                    "CORE RADIO · 本地缓存播放器"
                } else {
                    "CORE RADIO · Local Cache Player"
                })
                .menu(&menu)
                .on_menu_event(|app_handle, event| {
                    if event.id() == "quit" {
                        app_handle.exit(0);
                    } else if event.id() == "toggle" {
                        toggle_window(app_handle);
                    } else if event.id() == "playpause" {
                        if let Some(w) = app_handle.get_webview_window("main") {
                            let _ = w.eval("window.crTogglePlay && window.crTogglePlay();");
                        }
                    }
                })
                .on_tray_icon_event(move |_tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        toggle_window(&app_handle_tray);
                    }
                })
                .build(app)?;
            // 托盘图标是引用计数类型,最后一个句柄 drop 时图标会被移除;
            // 存入 managed state 使其与应用同生命周期。
            app.manage(tray);

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("启动 Tauri 应用失败");
}

/// 切换主窗口显示/隐藏(托盘左键单击与菜单"显示/隐藏"共用)
fn toggle_window(app_handle: &tauri::AppHandle) {
    if let Some(w) = app_handle.get_webview_window("main") {
        if w.is_visible().unwrap_or(false) {
            let _ = w.hide();
        } else {
            let _ = w.show();
            let _ = w.set_focus();
        }
    }
}

/// 根据配置的语言设置解析是否使用中文。
/// zh=中文,en=英文,其它(含 auto)=跟随系统语言;系统语言无法判断时默认中文。
fn resolve_lang(language: &str) -> bool {
    match language.trim().to_lowercase().as_str() {
        "zh" => true,
        "en" => false,
        _ => match sys_locale::get_locale() {
            Some(loc) => loc.to_lowercase().starts_with("zh"),
            None => true,
        },
    }
}