pub mod components;
pub mod contracts;
pub mod notices;
pub mod platform;
pub mod screens;
pub mod shell;
mod startup;
pub mod theme;

use std::{
    hash::{Hash, Hasher},
    path::PathBuf,
    sync::{Arc, Mutex},
};

use crate::{platform::Assets, startup::Startup};
use gpui::{
    App, AppContext, Bounds, TitlebarOptions, WindowBounds, WindowDecorations, WindowOptions, px,
    size,
};

pub fn run(data_dir_override: Option<PathBuf>) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    const DISPLAY_REQUIRED: &str = "Kurisu requires an X11 or Wayland display.";
    #[cfg(target_os = "linux")]
    if std::env::var_os("ZED_HEADLESS").is_some()
        || ["DISPLAY", "WAYLAND_DISPLAY"]
            .iter()
            .all(|key| std::env::var_os(key).is_none_or(|value| value.is_empty()))
    {
        return Err(DISPLAY_REQUIRED.into());
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(4)
        .build()
        .map_err(|error| error.to_string())?;
    let services = Arc::new(Mutex::new(None::<kurisu_core::Services>));
    let app_id = match &data_dir_override {
        Some(path) => {
            let mut hash = std::collections::hash_map::DefaultHasher::new();
            path.hash(&mut hash);
            format!("kurisu-native-{:016x}", hash.finish())
        }
        None => "com.catedesu.kurisu".into(),
    };
    let runtime_handle = runtime.handle().clone();
    let error = Arc::new(Mutex::new(None));
    let error_out = error.clone();
    gpui_platform::application()
        .with_assets(Assets)
        .run(move |cx: &mut App| {
            #[cfg(target_os = "linux")]
            if cx.graphical_environment().is_none() {
                *error_out.lock().unwrap() = Some(DISPLAY_REQUIRED.into());
                cx.quit();
                return;
            }
            cx.set_app_identity(&app_id, "Kurisu");
            shell::bind_keys(cx);
            let services_on_quit = services.clone();
            cx.on_app_quit(move |_| {
                let services = services_on_quit.lock().unwrap().take();
                async move {
                    if let Some(services) = services {
                        services.shutdown().await;
                    }
                }
            })
            .detach();
            let bounds = Bounds::centered(None, size(px(1100.), px(750.)), cx);
            let services = services.clone();
            if let Err(open_error) = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Kurisu".into()),
                        appears_transparent: true,
                        ..Default::default()
                    }),
                    window_decorations: Some(WindowDecorations::Client),
                    app_id: Some(app_id),
                    window_min_size: Some(size(px(800.), px(600.))),
                    ..Default::default()
                },
                |window, cx| {
                    window.set_window_title("Kurisu");
                    crate::theme::init_fonts(&window.text_system().all_font_names());
                    if let Some(gpu) = window.gpu_specs() {
                        log::info!(
                            "Renderer: device={}, driver={}, info={}, software={}",
                            gpu.device_name,
                            gpu.driver_name,
                            gpu.driver_info,
                            gpu.is_software_emulated
                        );
                    } else {
                        log::info!("Renderer: GPU specs unavailable");
                    }
                    cx.new(|cx| {
                        Startup::new(data_dir_override, runtime_handle, services, window, cx)
                    })
                },
            ) {
                *error_out.lock().unwrap() = Some(open_error.to_string());
                cx.quit();
                return;
            }
            cx.activate(true);
        });
    let result = error.lock().unwrap().take();
    if let Some(error) = result {
        Err(error)
    } else {
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn headless_launch_leaves_profile_untouched() {
    const CHILD: &str = "KURISU_HEADLESS_TEST";
    if let Some(path) = std::env::var_os(CHILD) {
        let path = PathBuf::from(path);
        assert!(run(Some(path.clone())).unwrap_err().contains("display"));
        assert!(!path.exists());
        return;
    }
    let path = std::env::temp_dir().join(format!("kurisu-headless-{}", std::process::id()));
    for forced in [false, true] {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "headless_launch_leaves_profile_untouched",
                "--test-threads=1",
            ])
            .env(CHILD, &path)
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("ZED_HEADLESS");
        if forced {
            command.env("ZED_HEADLESS", "1").env("DISPLAY", ":999");
        }
        assert!(command.status().unwrap().success());
    }
}
