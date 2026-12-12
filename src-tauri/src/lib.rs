mod commands;
mod mail;

use commands::AppState;
use std::sync::atomic::Ordering;
use tauri::{Emitter, Manager};

/// 系统通知使用的 AppUserModelID，与 tauri.conf.json 的 identifier 保持一致。
pub(crate) const APP_USER_MODEL_ID: &str = "com.swallowmail.app";

/// 在 HKCU 下注册 Toast 的 AppUserModelID。
///
/// Windows 只认注册表里的 AUMID 显示名，未注册时通知标题会退化成「Windows PowerShell」。
/// 安装版由安装器写这份注册表，dev 模式（exe 在 target/debug）没有，因此这里补写一次。
#[cfg(windows)]
fn register_app_user_model_id() {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY_CURRENT_USER, KEY_WRITE,
        REG_OPTION_NON_VOLATILE, REG_SZ,
    };

    fn wide(value: &str) -> Vec<u16> {
        OsStr::new(value).encode_wide().chain(std::iter::once(0)).collect()
    }

    let sub_key = wide(&format!("Software\\Classes\\AppUserModelId\\{APP_USER_MODEL_ID}"));
    let mut key: windows_sys::Win32::System::Registry::HKEY = std::ptr::null_mut();
    let mut disposition = 0u32;
    unsafe {
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            sub_key.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            std::ptr::null(),
            &mut key,
            &mut disposition,
        ) != 0
        {
            return;
        }

        let name_label = wide("DisplayName");
        let name_value = wide("SwallowMail");
        RegSetValueExW(
            key,
            name_label.as_ptr(),
            0,
            REG_SZ,
            name_value.as_ptr() as *const u8,
            (name_value.len() * std::mem::size_of::<u16>()) as u32,
        );

        if let Ok(exe) = std::env::current_exe() {
            let icon_label = wide("IconUri");
            let icon_value = wide(&exe.to_string_lossy());
            RegSetValueExW(
                key,
                icon_label.as_ptr(),
                0,
                REG_SZ,
                icon_value.as_ptr() as *const u8,
                (icon_value.len() * std::mem::size_of::<u16>()) as u32,
            );
        }

        RegCloseKey(key);
    }
}

/// 创建系统托盘：左键单击显示主窗口，右键菜单提供「立即收取」与「退出」。
///
/// 托盘 ID 固定为 `main`，`update_unread_badge` 命令据此更新未读提示。
fn setup_tray(app: &tauri::App) -> tauri::Result<()> {
    use tauri::menu::{Menu, MenuItem};
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let show = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
    let fetch = MenuItem::with_id(app, "fetch", "立即收取", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &fetch, &quit])?;

    let mut builder = TrayIconBuilder::with_id("main")
        .tooltip("SwallowMail")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "show" => show_main_window(app),
            "fetch" => {
                show_main_window(app);
                let _ = app.emit("tray-fetch-now", ());
            }
            "quit" => {
                // 明确退出：不再拦截关闭事件
                app.state::<AppState>().close_to_tray.store(false, Ordering::Relaxed);
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon().cloned() {
        builder = builder.icon(icon);
    }
    builder.build(app)?;
    Ok(())
}

fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_shell::init())
        .setup(|app| {
            // 让 IDLE / 密码迁移等 log::debug! 在开发时可见；用户未设置 RUST_LOG 时保持安静
            let _ = env_logger::try_init();
            #[cfg(windows)]
            register_app_user_model_id();
            setup_tray(app)?;
            // 定时发送是纯本地调度：应用运行期间由后台线程每 30 秒检查一次到期任务
            commands::start_scheduled_mail_worker(app.handle().clone());
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let close_to_tray = window
                    .app_handle()
                    .state::<AppState>()
                    .close_to_tray
                    .load(Ordering::Relaxed);
                if close_to_tray {
                    // 关闭按钮只是隐藏窗口，邮件继续在托盘后台收取
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .manage(AppState::new())
        .invoke_handler(tauri::generate_handler![
            commands::init_store,
            commands::add_qq_account,
            commands::add_163_account,
            commands::add_126_account,
            commands::add_gmail_account,
            commands::add_gmail_oauth_account,
            commands::add_outlook_account,
            commands::add_microsoft_account,
            commands::add_exchange_account,
            commands::get_oauth_client_id,
            commands::set_oauth_client_id,
            commands::oauth_device_code_start,
            commands::oauth_device_code_poll,
            commands::add_custom_account,
            commands::save_account_to_db,
            commands::list_accounts_from_db,
            commands::delete_account_from_db,
            commands::update_account_in_db,
            commands::connect_and_fetch_folders,
            commands::save_folders_to_db,
            commands::list_folders_from_db,
            commands::test_account_connection,
            commands::set_folder_subscribed,
            commands::sync_folder_messages,
            commands::load_older_messages,
            commands::list_messages_from_db,
            commands::fetch_message_body,
            commands::send_mail,
            commands::toggle_message_read,
            commands::mark_folder_read,
            commands::toggle_message_flagged,
            commands::snooze_message,
            commands::delete_message,
            commands::search_messages,
            commands::search_all_messages,
            commands::get_thread_messages,
            commands::list_contacts,
            commands::read_attachment_file,
            commands::save_attachment,
            commands::open_attachment,
            commands::save_draft,
            commands::delete_draft,
            commands::disconnect_imap,
            commands::start_idle_watch,
            commands::stop_idle_watch,
            commands::set_close_to_tray,
            commands::update_unread_badge,
            commands::refresh_unread_counts,
            commands::sync_unread_from_server,
            commands::move_message,
            commands::localize_folder_name,
            commands::get_provider_presets,
            commands::list_all_inbox_messages,
            commands::save_rule,
            commands::list_rules,
            commands::delete_rule,
            commands::list_templates,
            commands::save_template,
            commands::delete_template,
            commands::list_labels,
            commands::save_label,
            commands::delete_label,
            commands::set_message_label,
            commands::list_messages_by_label,
            commands::list_virtual_folders,
            commands::save_virtual_folder,
            commands::delete_virtual_folder,
            commands::list_messages_by_virtual_folder,
            commands::list_remote_image_senders,
            commands::set_remote_image_sender,
            commands::clear_remote_image_sender,
            commands::save_folder_mapping,
            commands::get_folder_mapping,
            commands::show_new_mail_notification,
            commands::schedule_mail,
            commands::list_scheduled_mails,
            commands::cancel_scheduled_mail,
            commands::retry_scheduled_mail,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}