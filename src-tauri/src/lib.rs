use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use std::{fs, path::PathBuf};
use tauri::{
    AppHandle, Manager, WebviewWindow, WindowEvent,
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};
use tauri_plugin_opener::OpenerExt;
use tauri_plugin_positioner::{Position, WindowExt};

static LAST_HIDE: Mutex<Option<Instant>> = Mutex::new(None);
// Sabitlenmişse popup dışarı tıklayınca kapanmaz (palet bundan etkilenmez)
static PINNED: AtomicBool = AtomicBool::new(false);

// Görev çubuğu açık temada mı? (Windows kaydından okunur)
fn taskbar_is_light() -> bool {
    use std::os::windows::process::CommandExt;
    std::process::Command::new("reg")
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
            "/v",
            "SystemUsesLightTheme",
        ])
        .creation_flags(0x0800_0000) // pencere açma
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("0x1"))
        .unwrap_or(false)
}

fn tray_image(light: bool) -> tauri::image::Image<'static> {
    let bytes: &[u8] = if light {
        include_bytes!("../icons/tray-light.png")
    } else {
        include_bytes!("../icons/tray-dark.png")
    };
    tauri::image::Image::from_bytes(bytes).expect("tepsi ikonu okunamadı")
}

const KEYRING_SERVICE: &str = "ha-desk";
const KEYRING_USER: &str = "ha-token";

// Komut paleti penceresi boyutu (mantıksal piksel)
const PALETTE_W: f64 = 640.0;
const PALETTE_H: f64 = 440.0;

// Popup'ı imlecin bulunduğu monitörün sağ altına koyar (görev çubuğunun üstü)
fn place_on_cursor_monitor(win: &WebviewWindow) {
    let (Ok(cur), Ok(size), Ok(cur_scale), Ok(monitors)) = (
        win.cursor_position(),
        win.outer_size(),
        win.scale_factor(),
        win.available_monitors(),
    ) else {
        return;
    };
    let hit = monitors.iter().find(|m| {
        let (p, s) = (m.position(), m.size());
        cur.x >= p.x as f64
            && cur.x < p.x as f64 + s.width as f64
            && cur.y >= p.y as f64
            && cur.y < p.y as f64 + s.height as f64
    });
    let Some(m) = hit.or(monitors.first()) else {
        return;
    };
    let (p, s, scale) = (m.position(), m.size(), m.scale_factor());

    // Pencere boyutu mantıksal ölçüde sabit; farklı ölçekli monitöre geçince fiziksel
    // boyutu değişir, bu yüzden boyutu hedef monitörün ölçeğiyle hesaplıyoruz
    let logical: tauri::LogicalSize<f64> = size.to_logical(cur_scale);
    let w = (logical.width * scale).round() as i32;
    let h = (logical.height * scale).round() as i32;
    let x = p.x + s.width as i32 - w - (12.0 * scale) as i32;
    let y = p.y + s.height as i32 - h - (60.0 * scale) as i32;
    let _ = win.set_position(tauri::PhysicalPosition::new(x, y));
}

fn show_popup(win: &WebviewWindow, from_tray: bool) {
    if !(from_tray && win.move_window(Position::TrayCenter).is_ok()) {
        place_on_cursor_monitor(win);
        // Monitör ölçeği değişince Windows pencereyi yeniden boyutlandırır;
        // boyut oturduktan sonra bir kez daha yerleştir
        let w2 = win.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(90));
            place_on_cursor_monitor(&w2);
        });
    }
    let _ = win.show();
    let _ = win.set_focus();
}

// Paleti imlecin bulunduğu monitörün üst-orta kısmına koyar
fn place_palette(win: &WebviewWindow) {
    let (Ok(cur), Ok(monitors)) = (win.cursor_position(), win.available_monitors()) else {
        return;
    };
    let hit = monitors.iter().find(|m| {
        let (p, s) = (m.position(), m.size());
        cur.x >= p.x as f64
            && cur.x < p.x as f64 + s.width as f64
            && cur.y >= p.y as f64
            && cur.y < p.y as f64 + s.height as f64
    });
    let Some(m) = hit.or(monitors.first()) else {
        return;
    };
    let (p, s, scale) = (m.position(), m.size(), m.scale_factor());
    let w = (PALETTE_W * scale).round() as i32;
    let h = (PALETTE_H * scale).round() as i32;
    let x = p.x + (s.width as i32 - w) / 2;
    let y = p.y + (s.height as f64 * 0.16) as i32;
    let _ = win.set_size(tauri::PhysicalSize::new(w as u32, h as u32));
    let _ = win.set_position(tauri::PhysicalPosition::new(x, y));
}

fn show_palette(win: &WebviewWindow) {
    place_palette(win);
    // Monitör ölçeği değişince Windows pencereyi yeniden boyutlandırır; bir kez daha yerleştir
    let w2 = win.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(90));
        place_palette(&w2);
    });
    let _ = win.show();
    let _ = win.set_focus();
}

// ---------- Ayar dosyası ----------

fn config_path(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir.join("config.json"))
}

#[tauri::command]
fn load_config(app: AppHandle) -> Result<Option<String>, String> {
    let p = config_path(&app)?;
    match fs::read_to_string(&p) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

#[tauri::command]
fn save_config(app: AppHandle, json: String) -> Result<(), String> {
    let p = config_path(&app)?;
    let tmp = p.with_extension("json.tmp");
    fs::write(&tmp, json).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &p).map_err(|e| e.to_string())?; // Windows'ta var olanın üstüne yazar
    Ok(())
}

// ---------- Token (Windows Credential Manager) ----------

fn entry() -> Result<keyring::Entry, String> {
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER).map_err(|e| e.to_string())
}

#[tauri::command]
fn get_token() -> Result<Option<String>, String> {
    match entry()?.get_password() {
        Ok(t) => Ok(Some(t)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

#[tauri::command]
fn set_token(token: String) -> Result<(), String> {
    entry()?.set_password(&token).map_err(|e| e.to_string())
}

#[tauri::command]
fn delete_token() -> Result<(), String> {
    match entry()?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

// ---------- Windows bildirimleri ----------

// Bildirimin hangi uygulamadan geldiğini Windows, AppUserModelID'den anlar. Kimliği kayıt
// defterine ad ve ikonla yazınca bildirimler kurulum gerekmeden "HA Desk" olarak görünür.
// (tauri-plugin-notification, exe target/release içindeyse PowerShell kimliğini kullanıyordu.)
fn register_toast_identity(app: &AppHandle) -> Result<(), String> {
    let id = &app.config().identifier;
    let dir = app.path().app_local_data_dir().map_err(|e| e.to_string())?;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let icon = dir.join("notify-icon.png");
    fs::write(&icon, include_bytes!("../icons/128x128.png")).map_err(|e| e.to_string())?;
    let key = windows_registry::CURRENT_USER
        .create(format!(r"Software\Classes\AppUserModelId\{id}"))
        .map_err(|e| e.to_string())?;
    key.set_string("DisplayName", "HA Desk")
        .map_err(|e| e.to_string())?;
    key.set_string("IconUri", icon.to_string_lossy())
        .map_err(|e| e.to_string())?;
    Ok(())
}

// Bildirimi gösterir; tıklanırsa ana popup açılır. Bildirim ekranda durduğu sürece
// (tıklama olayı gelebilsin diye) kendi iş parçacığında yaşar.
#[tauri::command]
async fn show_toast(app: AppHandle, title: String, body: String) -> Result<(), String> {
    use std::sync::mpsc;
    use tauri_winrt_notification::Toast;

    let id = app.config().identifier.clone();
    let (shown_tx, shown_rx) = mpsc::channel::<Result<(), String>>();
    std::thread::spawn(move || {
        let (tx, rx) = mpsc::channel::<bool>();
        let tx2 = tx.clone();
        let mut toast = Toast::new(&id).title(&title);
        if !body.is_empty() {
            toast = toast.text1(&body);
        }
        let toast = toast
            .on_activated(move |_| {
                let _ = tx.send(true);
                Ok(())
            })
            .on_dismissed(move |_| {
                let _ = tx2.send(false);
                Ok(())
            });
        let res = toast.show().map_err(|e| e.to_string());
        let ok = res.is_ok();
        let _ = shown_tx.send(res);
        if !ok {
            return;
        }
        if let Ok(true) = rx.recv_timeout(Duration::from_secs(120)) {
            if let Some(w) = app.get_webview_window("main") {
                show_popup(&w, false);
            }
        }
    });
    shown_rx
        .recv_timeout(Duration::from_secs(10))
        .map_err(|e| e.to_string())?
}

// "Windows ile başlat" açıksa kayıttaki yol bu exe'ye güncellenir. Önce geliştirme
// sürümünde açılıp sonra kurulunca, açılışta hâlâ eski target/release exe'si başlıyordu.
// Geliştirme klasöründen çalışırken dokunulmaz (kurulu sürümün kaydını ezmesin).
fn refresh_autostart_path(app: &AppHandle) {
    use tauri_plugin_autostart::ManagerExt;
    let dev = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_lowercase().contains(r"\target\"))
        .unwrap_or(true);
    if dev {
        return;
    }
    let al = app.autolaunch();
    if al.is_enabled().unwrap_or(false) {
        let _ = al.enable();
    }
}

// ---------- Popup ve palet ----------

#[tauri::command]
fn toggle_popup(app: AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        if w.is_visible().unwrap_or(false) {
            let _ = w.hide();
        } else {
            show_popup(&w, false);
        }
    }
}

#[tauri::command]
fn set_pinned(pinned: bool) {
    PINNED.store(pinned, Ordering::Relaxed);
}

// Sadece http/https adreslerini varsayılan tarayıcıda açar (HA'da aç düğmesi için)
#[tauri::command]
fn open_url(app: AppHandle, url: String) -> Result<(), String> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("Geçersiz adres".into());
    }
    app.opener()
        .open_url(url, None::<&str>)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn toggle_palette(app: AppHandle) {
    if let Some(w) = app.get_webview_window("palette") {
        if w.is_visible().unwrap_or(false) {
            let _ = w.hide();
        } else {
            show_palette(&w);
        }
    }
}

#[tauri::command]
fn hide_palette(app: AppHandle) {
    if let Some(w) = app.get_webview_window("palette") {
        let _ = w.hide();
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                show_popup(&w, false);
            }
        }))
        .plugin(tauri_plugin_positioner::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_http::init())
        .invoke_handler(tauri::generate_handler![
            load_config,
            save_config,
            get_token,
            set_token,
            delete_token,
            toggle_popup,
            toggle_palette,
            hide_palette,
            set_pinned,
            open_url,
            show_toast
        ])
        .on_window_event(|window, event| match event {
            WindowEvent::Focused(false) => {
                if window.label() == "main" {
                    if PINNED.load(Ordering::Relaxed) {
                        return;
                    }
                    *LAST_HIDE.lock().unwrap() = Some(Instant::now());
                }
                let _ = window.hide();
            }
            WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                let _ = window.hide();
            }
            _ => {}
        })
        .setup(|app| {
            if let Err(e) = register_toast_identity(app.handle()) {
                eprintln!("Bildirim kimliği kaydedilemedi: {e}");
            }
            refresh_autostart_path(app.handle());

            // Komut paleti: açılışta gizli oluşturulur, kısayolla anında görünür
            tauri::WebviewWindowBuilder::new(
                app,
                "palette",
                tauri::WebviewUrl::App("palette".into()),
            )
            .title("HA Palet")
            .inner_size(PALETTE_W, PALETTE_H)
            .decorations(false)
            .transparent(true)
            .shadow(false)
            .resizable(false)
            .always_on_top(true)
            .skip_taskbar(true)
            .visible(false)
            .build()?;

            let open = MenuItem::with_id(app, "open", "Aç", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Çıkış", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open, &quit])?;

            let tray = TrayIconBuilder::with_id("main")
                .icon(tray_image(taskbar_is_light()))
                .tooltip("HA Desk")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "open" => {
                        if let Some(w) = app.get_webview_window("main") {
                            show_popup(&w, false);
                        }
                    }
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    tauri_plugin_positioner::on_tray_event(tray.app_handle(), &event);

                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        if let Some(w) = app.get_webview_window("main") {
                            if w.is_visible().unwrap_or(false) {
                                let _ = w.hide();
                                return;
                            }
                            let just_hidden = LAST_HIDE
                                .lock()
                                .unwrap()
                                .map(|t| t.elapsed() < Duration::from_millis(400))
                                .unwrap_or(false);
                            if !just_hidden {
                                show_popup(&w, true);
                            }
                        }
                    }
                })
                .build(app)?;

            // Windows temasını değiştirirsen tepsi ikonu da değişsin
            let tray_watch = tray.clone();
            std::thread::spawn(move || {
                let mut last = taskbar_is_light();
                loop {
                    std::thread::sleep(Duration::from_secs(3));
                    let now = taskbar_is_light();
                    if now != last {
                        last = now;
                        let _ = tray_watch.set_icon(Some(tray_image(now)));
                    }
                }
            });

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("Tauri uygulaması çalıştırılırken hata oluştu");
}
