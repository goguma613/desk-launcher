#[cfg(windows)]
mod drop_target;
mod icon;

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use base64::Engine;
use serde::Serialize;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, Window, WindowEvent};
use tauri_plugin_opener::OpenerExt;

use icon::IconCache;

// ---------------------------------------------------------------------------
// 앱 전역 상태
// ---------------------------------------------------------------------------

/// 현재 등록된 전역 단축키. 설정에서 바꿀 때 이전 것을 해제하기 위해 들고 있는다.
struct Shortcut(Mutex<Option<String>>);

/// 창이 "바탕화면 고정"(맨 아래 레이어)인지 여부.
/// 창이 포커스를 받으면 Windows가 자동으로 앞으로 끌어올리기 때문에,
/// 이 값이 true면 포커스 직후 다시 맨 아래로 내려보낸다.
struct Layer(Mutex<bool>);

/// 바탕화면 고정 모드에서 단축키로 잠깐 앞으로 불러낸 상태.
/// 이 동안에는 포커스를 받아도 다시 내리지 않고, 포커스를 잃을 때 내린다.
struct Surfaced(Mutex<bool>);

/// state.json 쓰기 직렬화용.
/// 런처 창과 설정 창이 동시에 저장하면 임시 파일을 서로 덮어써 파일이 깨진다.
struct SaveLock(Mutex<()>);

// ---------------------------------------------------------------------------
// Win32 헬퍼
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn hwnd_of(window: &Window) -> Result<windows::Win32::Foundation::HWND, String> {
    use windows::Win32::Foundation::HWND;
    let raw = window.hwnd().map_err(|e| e.to_string())?;
    Ok(HWND(raw.0 as _))
}

/// 창이 놓인 모니터의 작업 영역(작업표시줄을 뺀 영역)을 물리 픽셀로 돌려준다.
#[cfg(windows)]
fn work_area_physical(hwnd: windows::Win32::Foundation::HWND) -> Option<(i32, i32, i32, i32)> {
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let r = info.rcWork;
            Some((r.left, r.top, r.right - r.left, r.bottom - r.top))
        } else {
            None
        }
    }
}

fn apply_layer(window: &Window, bottom: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, HWND_BOTTOM, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE,
            SWP_NOSIZE,
        };

        // Win+D(바탕화면 보기)는 창을 최소화하지 않고 바탕화면 층을 맨 위로
        // 올린다. 그래서 맨 아래에 있는 이 위젯도 그 밑에 가려진다.
        // 바탕화면 창(Progman)을 소유자로 두면 Win+D에도 남지만, 그 뒤로
        // 일반 창들 위에 떠 버려 바탕화면 고정의 전제가 깨졌다. (v0.3.0 개발 중 시험)
        // 가려진 동안은 단축키로 불러내면 된다.
        let hwnd = hwnd_of(window)?;
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;

        unsafe {
            if bottom {
                // TOPMOST 상태에서 바로 HWND_BOTTOM으로 보내면 무시되므로 먼저 해제한다.
                SetWindowPos(hwnd, Some(HWND_NOTOPMOST), 0, 0, 0, 0, flags)
                    .map_err(|e| e.to_string())?;
                SetWindowPos(hwnd, Some(HWND_BOTTOM), 0, 0, 0, 0, flags)
                    .map_err(|e| e.to_string())?;
            } else {
                SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags)
                    .map_err(|e| e.to_string())?;
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = window.set_always_on_top(!bottom);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 디스플레이 변경 감시
// ---------------------------------------------------------------------------

/// 모니터를 바꾸거나 해상도·배율·작업표시줄이 달라지면 창 크기와 위치를
/// 다시 잡아야 한다. Tauri가 이 메시지들을 올려주지 않아서 런처 창을
/// 서브클래싱해 직접 받는다.
#[cfg(windows)]
mod display_watch {
    use tauri::{AppHandle, Emitter, Manager};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};

    const WM_SETTINGCHANGE: u32 = 0x001A;
    const WM_DISPLAYCHANGE: u32 = 0x007E;
    const WM_DPICHANGED: u32 = 0x02E0;
    const SPI_SETWORKAREA: u32 = 0x002F;

    unsafe extern "system" fn watch_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: usize,
        data: usize,
    ) -> LRESULT {
        let interesting = msg == WM_DISPLAYCHANGE
            || msg == WM_DPICHANGED
            || (msg == WM_SETTINGCHANGE && wparam.0 as u32 == SPI_SETWORKAREA);

        if interesting && data != 0 {
            let app = &*(data as *const AppHandle);
            let _ = app.emit("launcher://display-changed", ());
        }

        DefSubclassProc(hwnd, msg, wparam, lparam)
    }

    pub fn attach(app: &AppHandle) {
        let Some(win) = app.get_webview_window("main") else {
            return;
        };
        let Ok(raw) = win.hwnd() else {
            return;
        };
        // 서브클래스가 사는 동안 AppHandle도 살아 있어야 한다.
        // 앱 수명과 같으므로 그대로 흘려보낸다.
        let handle = Box::into_raw(Box::new(app.clone())) as usize;
        unsafe {
            let _ = SetWindowSubclass(HWND(raw.0 as _), Some(watch_proc), 1, handle);
        }
    }
}

// ---------------------------------------------------------------------------
// 창 위치 / 크기
// ---------------------------------------------------------------------------

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct WorkArea {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    scale: f64,
    /// 이 영역이 속한 모니터 이름 (Windows 장치 이름, 예: \\.\DISPLAY1)
    monitor: String,
}

/// 런처를 띄울 모니터의 작업 영역. 단위는 그 모니터 배율 기준 논리 픽셀.
///
/// 예전에는 "지금 창이 걸쳐 있는 모니터"를 썼다. 그러면 창을 옆 모니터로
/// 끌어 옮긴 뒤 다시 배치할 때 주 모니터 기준 보정값이 옆 모니터에 적용돼
/// 가장자리로 튀었고, 재시작하면 주 모니터로 돌아갔다. 이제 설정에 저장된
/// 모니터를 쓰고, 없으면(빈 값 · 연결 해제) 주 모니터를 쓴다.
fn work_area_for(window: &Window, monitor: &str) -> Result<WorkArea, String> {
    let monitors = window.available_monitors().unwrap_or_default();
    let chosen = monitors
        .iter()
        .find(|m| !monitor.is_empty() && m.name().map(|n| n == monitor).unwrap_or(false))
        .cloned()
        .or_else(|| window.primary_monitor().ok().flatten())
        .or_else(|| window.current_monitor().ok().flatten());

    if let Some(m) = chosen {
        let scale = m.scale_factor();
        let wa = m.work_area();
        return Ok(WorkArea {
            x: wa.position.x as f64 / scale,
            y: wa.position.y as f64 / scale,
            width: wa.size.width as f64 / scale,
            height: wa.size.height as f64 / scale,
            scale,
            monitor: m.name().cloned().unwrap_or_default(),
        });
    }
    work_area_logical(window)
}

fn work_area_logical(window: &Window) -> Result<WorkArea, String> {
    let scale = window.scale_factor().map_err(|e| e.to_string())?;

    #[cfg(windows)]
    {
        let hwnd = hwnd_of(window)?;
        if let Some((x, y, w, h)) = work_area_physical(hwnd) {
            return Ok(WorkArea {
                x: x as f64 / scale,
                y: y as f64 / scale,
                width: w as f64 / scale,
                height: h as f64 / scale,
                scale,
                monitor: String::new(),
            });
        }
    }

    // Win32 정보를 못 읽었을 때는 모니터 전체 크기로 대체한다.
    let monitor = window
        .current_monitor()
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "모니터 정보를 읽지 못했습니다".to_string())?;
    let size = monitor.size();
    let pos = monitor.position();
    Ok(WorkArea {
        x: pos.x as f64 / scale,
        y: pos.y as f64 / scale,
        width: size.width as f64 / scale,
        height: size.height as f64 / scale,
        scale,
        monitor: monitor.name().cloned().unwrap_or_default(),
    })
}

#[tauri::command]
fn work_area(window: Window, monitor: Option<String>) -> Result<WorkArea, String> {
    work_area_for(&window, monitor.as_deref().unwrap_or(""))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MonitorInfo {
    name: String,
    width: u32,
    height: u32,
    primary: bool,
}

/// 설정 창의 「표시할 모니터」 목록
#[tauri::command]
fn list_monitors(window: Window) -> Vec<MonitorInfo> {
    let primary = window
        .primary_monitor()
        .ok()
        .flatten()
        .and_then(|m| m.name().cloned())
        .unwrap_or_default();
    window
        .available_monitors()
        .unwrap_or_default()
        .iter()
        .map(|m| {
            let name = m.name().cloned().unwrap_or_default();
            MonitorInfo {
                primary: name == primary,
                width: m.size().width,
                height: m.size().height,
                name,
            }
        })
        .collect()
}

/// 창이 지금 걸쳐 있는 모니터 이름. 사용자가 옆 모니터로 끌어 옮겼는지 볼 때 쓴다.
#[tauri::command]
fn current_monitor_name(window: Window) -> String {
    window
        .current_monitor()
        .ok()
        .flatten()
        .and_then(|m| m.name().cloned())
        .unwrap_or_default()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Placement {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    /// 오프셋을 뺀 프리셋 기본 위치. 사용자가 창을 끌어 옮겼을 때
    /// 프런트엔드가 여기서 오프셋을 역산한다.
    base_x: f64,
    base_y: f64,
}

/// 길이 `size`인 창이 `start`에서 시작하는 `len` 구간을 벗어나지 않게 한다.
///
/// `f64::clamp`는 min > max면 패닉한다. 폭을 화면 전체로 쓰는 하단 바는 두 값이
/// 같아야 하는데, 배율 1.75 · 2.25처럼 나누어떨어지지 않으면 반올림 오차로 max가
/// 아주 조금 작아진다. 배포 빌드는 panic = "abort"라 그대로 앱이 죽는다.
fn keep_inside(pos: f64, start: f64, len: f64, size: f64) -> f64 {
    let max = (start + len - size).max(start);
    pos.clamp(start, max)
}

/// 프리셋에 맞춰 창 크기와 위치를 잡는다. 단위는 모두 논리(CSS) 픽셀.
///
/// 앵커 규칙은 시안을 그대로 따른다.
///   right  — 우측 가장자리에 밀착, 세로 중앙 정렬
///   bottom — 폭 100%, 작업표시줄 위 8px
///   center — 화면 정중앙
#[tauri::command]
fn place_window(
    window: Window,
    preset: String,
    width: f64,
    height: f64,
    off_x: f64,
    off_y: f64,
    monitor: Option<String>,
) -> Result<Placement, String> {
    // 작업표시줄 위 8px 간격은 프런트엔드가 그림자 자리(pad.bottom)로 잡아
    // 창 높이에 이미 포함되어 있다. 여기서 또 띄우면 16px이 된다.
    const BOTTOM_GAP: f64 = 0.0;

    let area = work_area_for(&window, monitor.as_deref().unwrap_or(""))?;
    let w = width.min(area.width).max(160.0);
    let h = height.min(area.height).max(80.0);

    let (base_x, base_y) = match preset.as_str() {
        "right" => (
            area.x + area.width - w,
            area.y + (area.height - h) / 2.0,
        ),
        "bottom" => (
            area.x + (area.width - w) / 2.0,
            area.y + area.height - h - BOTTOM_GAP,
        ),
        // "center" 및 알 수 없는 값
        _ => (
            area.x + (area.width - w) / 2.0,
            area.y + (area.height - h) / 2.0,
        ),
    };

    let x = keep_inside(base_x + off_x, area.x, area.width, w);
    let y = keep_inside(base_y + off_y, area.y, area.height, h);

    // 대상 모니터의 배율로 물리 픽셀을 직접 계산한다. 논리 단위로 넘기면 Tauri가
    // 창이 "지금 있는" 모니터의 배율로 바꿔서, 배율이 다른 모니터로 옮길 때 어긋난다.
    // 먼저 옮기고 크기를 잡는다. 모니터를 넘어가며 배율이 바뀌면 프런트엔드가
    // display-changed를 받아 한 번 더 맞춘다.
    let s = area.scale;
    window
        .set_position(tauri::PhysicalPosition::new(
            (x * s).round() as i32,
            (y * s).round() as i32,
        ))
        .map_err(|e| e.to_string())?;
    window
        .set_size(tauri::PhysicalSize::new(
            (w * s).round() as u32,
            (h * s).round() as u32,
        ))
        .map_err(|e| e.to_string())?;

    Ok(Placement {
        x,
        y,
        width: w,
        height: h,
        base_x,
        base_y,
    })
}

fn is_pinned(window: &Window) -> bool {
    window
        .try_state::<Layer>()
        .and_then(|s| s.0.lock().ok().map(|v| *v))
        .unwrap_or(false)
}

fn is_surfaced(window: &Window) -> bool {
    window
        .try_state::<Surfaced>()
        .and_then(|s| s.0.lock().ok().map(|v| *v))
        .unwrap_or(false)
}

#[tauri::command]
fn set_layer(window: Window, bottom: bool) -> Result<(), String> {
    if let Some(state) = window.try_state::<Layer>() {
        if let Ok(mut flag) = state.0.lock() {
            *flag = bottom;
        }
    }
    // 모드를 바꾸면 "잠깐 불러낸 상태"는 무효가 된다.
    if let Some(flag) = window.try_state::<Surfaced>() {
        if let Ok(mut v) = flag.0.lock() {
            *v = false;
        }
    }
    apply_layer(&window, bottom)
}

// ---------------------------------------------------------------------------
// 실행 / 경로 검사
// ---------------------------------------------------------------------------

/// 스킴은 대소문자를 가리지 않는다. 「HTTPS://…」로 등록하면 파일로 취급돼
/// 사라진 항목으로 보였다.
pub(crate) fn is_url(s: &str) -> bool {
    let starts = |p: &str| s.get(..p.len()).is_some_and(|h| h.eq_ignore_ascii_case(p));
    starts("http://") || starts("https://")
}

/// 웹 링크가 아니면 드라이브나 공유 폴더부터 시작하는 전체 경로만 받는다.
///
/// 셸은 `ms-settings:` 같은 프로토콜과 PATH에서 찾는 이름(`cmd`)도 실행한다.
/// 런처에 끌어다 놓거나 골라 넣은 항목은 늘 전체 경로이므로, 그 밖의 값은
/// 잘못 고친 주소이거나 남이 만든 설정 파일에서 온 것이다.
fn require_full_path(path: &str) -> Result<(), String> {
    if Path::new(path).is_absolute() {
        Ok(())
    } else {
        Err("주소나 경로 형식이 올바르지 않습니다".into())
    }
}

/// 사용자가 UAC 창에서 「아니요」를 눌렀을 때 돌려주는 값. 프런트엔드는 조용히 넘어간다.
const LAUNCH_CANCELLED: &str = "cancelled";

/// 항목 실행. `admin`이면 관리자 권한으로 (UAC 확인 창이 뜬다).
#[tauri::command(async)]
fn launch(app: AppHandle, path: String, admin: Option<bool>) -> Result<(), String> {
    let admin = admin.unwrap_or(false);
    if is_url(&path) {
        return app
            .opener()
            .open_url(&path, None::<&str>)
            .map_err(|e| e.to_string());
    }
    require_full_path(&path)?;
    #[cfg(windows)]
    {
        let _ = app;
        // ShellExecute는 COM을 쓰는 셸 확장을 부를 수 있어서, 아파트먼트를
        // 깨끗하게 초기화한 전용 스레드에서 돌린다.
        std::thread::spawn(move || shell_execute(&path, admin))
            .join()
            .map_err(|_| "실행 스레드가 비정상 종료했습니다".to_string())?
    }
    #[cfg(not(windows))]
    {
        let _ = admin;
        app.opener()
            .open_path(&path, None::<&str>)
            .map_err(|e| e.to_string())
    }
}

/// 파일 · 폴더 · 바로가기를 셸로 연다.
///
/// 예전에는 opener 플러그인에 맡겼는데, 그러면 exe의 작업 폴더가 런처의
/// 작업 폴더가 된다. 게임처럼 자기 폴더의 파일을 상대 경로로 찾는 프로그램은
/// 그러면 못 뜬다. exe 등 파일은 그 파일이 있는 폴더를 작업 폴더로 준다.
/// (바로가기는 바로가기 안의 「시작 위치」가 우선한다)
#[cfg(windows)]
fn shell_execute(path: &str, admin: bool) -> Result<(), String> {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Foundation::{GetLastError, ERROR_CANCELLED};
    use windows::Win32::System::Com::{
        CoInitializeEx, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    };
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let p = Path::new(path);
    let file = HSTRING::from(path);
    let dir = if p.is_file() {
        p.parent()
            .map(|d| HSTRING::from(d.to_string_lossy().as_ref()))
    } else {
        None
    };
    let runas = HSTRING::from("runas");

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let verb = if admin {
            PCWSTR(runas.as_ptr())
        } else {
            PCWSTR::null() // 기본 동작 (보통 「열기」)
        };
        let dir_ptr = dir
            .as_ref()
            .map(|d| PCWSTR(d.as_ptr()))
            .unwrap_or(PCWSTR::null());
        let r = ShellExecuteW(None, verb, &file, PCWSTR::null(), dir_ptr, SW_SHOWNORMAL);
        // 32 이하면 실패 (ShellExecute의 오래된 반환 규약)
        if r.0 as isize > 32 {
            return Ok(());
        }
        if GetLastError() == ERROR_CANCELLED {
            return Err(LAUNCH_CANCELLED.into());
        }
        Err(match r.0 as isize {
            2 => "파일을 찾을 수 없습니다".to_string(),
            3 => "경로를 찾을 수 없습니다".to_string(),
            5 => "접근이 거부되었습니다".to_string(),
            31 => "이 파일을 열 프로그램이 없습니다".to_string(),
            n => format!("실행하지 못했습니다 (코드 {n})"),
        })
    }
}

/// 탐색기에서 항목이 있는 폴더를 열고 그 파일을 선택해 둔다.
#[tauri::command(async)]
fn reveal(app: AppHandle, path: String) -> Result<(), String> {
    if is_url(&path) {
        return Err("웹 링크는 파일 위치가 없습니다".into());
    }
    require_full_path(&path)?;
    app.opener()
        .reveal_item_in_dir(&path)
        .map_err(|e| e.to_string())
}

/// 바탕화면 고정 모드에서 최소화된 위젯을 활성화하지 않고 제자리로 되돌린다.
///
/// Win+M(모두 최소화) 같은 동작이 이 창까지 최소화한다. 바탕화면 위젯이
/// 그렇게 사라지면 단축키로만 되찾을 수 있다. 게다가 최소화하면 Windows가 창을
/// (-32000, -32000)으로 보내는데, 프런트엔드가 그걸 사용자가 끌어 옮긴 것으로
/// 알고 위치 보정값으로 저장해 하단 바가 화면 왼쪽 위 구석에 붙어 버렸다.
fn restore_pinned(window: &Window) {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_SHOWNOACTIVATE};
        if let Ok(hwnd) = hwnd_of(window) {
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = window.unminimize();
    }
    let _ = apply_layer(window, true);
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PathInfo {
    path: String,
    exists: bool,
    is_dir: bool,
    /// 확장자를 뺀 표시용 이름
    name: String,
    /// 소문자 확장자 (점 없음). 폴더나 확장자가 없으면 빈 문자열
    ext: String,
}

fn inspect_one(raw: &str) -> PathInfo {
    if is_url(raw) {
        let host = raw
            .split("://")
            .nth(1)
            .and_then(|rest| rest.split('/').next())
            .unwrap_or(raw)
            .to_string();
        return PathInfo {
            path: raw.to_string(),
            exists: true,
            is_dir: false,
            name: host,
            ext: String::new(),
        };
    }

    let p = Path::new(raw);
    let meta = fs::metadata(p).ok();
    let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);

    let ext = if is_dir {
        String::new()
    } else {
        p.extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_lowercase()
    };

    let name = if is_dir || ext.is_empty() {
        p.file_name().and_then(|n| n.to_str()).unwrap_or(raw)
    } else {
        p.file_stem().and_then(|n| n.to_str()).unwrap_or(raw)
    }
    .to_string();

    PathInfo {
        path: raw.to_string(),
        exists: meta.is_some(),
        is_dir,
        name,
        ext,
    }
}

#[tauri::command(async)]
fn inspect_paths(paths: Vec<String>) -> Vec<PathInfo> {
    paths.iter().map(|p| inspect_one(p)).collect()
}

// ---------------------------------------------------------------------------
// Windows 실제 아이콘 추출
// ---------------------------------------------------------------------------

fn icon_cache_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = config_dir(app)?.join("icons");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

/// 여러 경로의 실제 아이콘을 한 번에 가져온다. 뽑지 못한 자리는 null.
///
/// COM 호출이 블로킹이라 전용 스레드에서 돌린다. 30개를 처음 뽑을 때만
/// 잠깐 걸리고, 그 뒤로는 디스크 캐시에서 바로 나온다.
#[tauri::command]
async fn icons_for(
    app: AppHandle,
    paths: Vec<String>,
    size: u32,
) -> Result<Vec<Option<String>>, String> {
    let dir = icon_cache_dir(&app)?;
    let handle = app.clone();

    tauri::async_runtime::spawn_blocking(move || {
        let state = handle.state::<IconCache>();
        let mut out = Vec::with_capacity(paths.len());

        for path in &paths {
            let key = format!("{}|{}", path, size);

            let hit = state
                .0
                .lock()
                .ok()
                .and_then(|map| map.get(&key).cloned());
            if let Some(cached) = hit {
                out.push(cached);
                continue;
            }

            let result = icon::icon_data_url(&dir, path, size);
            if let Ok(mut map) = state.0.lock() {
                map.insert(key, result.clone());
            }
            out.push(result);
        }
        out
    })
    .await
    .map_err(|e| e.to_string())
}

/// 아이콘 캐시를 비운다. 아이콘이 바뀌었는데 갱신이 안 될 때 쓰는 탈출구.
///
/// 캐시는 창마다 메모리에도 따로 있으므로, 비웠다고 알려야 런처가 다시 뽑는다.
#[tauri::command(async)]
fn clear_icon_cache(app: AppHandle) -> Result<(), String> {
    if let Ok(mut map) = app.state::<IconCache>().0.lock() {
        map.clear();
    }
    let dir = icon_cache_dir(&app)?;
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if entry.path().is_file() {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    let _ = app.emit("launcher://icons-cleared", ());
    Ok(())
}

/// 지금 등록된 항목에 쓰이지 않는 캐시 PNG를 치운다. 시작할 때 한 번 부른다.
#[tauri::command(async)]
fn prune_icon_cache(app: AppHandle, paths: Vec<String>, size: u32) -> Result<(), String> {
    let dir = icon_cache_dir(&app)?;
    icon::prune_orphans(&dir, &paths, size);
    Ok(())
}

// ---------------------------------------------------------------------------
// 사용자가 고른 아이콘 이미지
// ---------------------------------------------------------------------------

fn user_icon_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = icon_cache_dir(app)?.join("user");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

/// 고른 이미지를 아이콘 폴더에 저장하고 **파일 이름만** 돌려준다.
/// state.json에는 이 이름만 들어가므로 설정 파일이 무거워지지 않는다.
#[tauri::command(async)]
fn store_user_icon(app: AppHandle, path: String) -> Result<String, String> {
    let dir = user_icon_dir(&app)?;
    icon::store_user_icon(&dir, &path)
}

#[tauri::command(async)]
fn user_icon_data_url(app: AppHandle, name: String) -> Result<String, String> {
    // 경로 조작 방지 — 파일 이름만 받는다.
    // `C:이름`처럼 드라이브가 붙은 값은 구분자가 없어도 폴더 밖을 가리키므로,
    // 금지 문자를 거르는 대신 이 앱이 만드는 이름 모양만 통과시킨다.
    if !backup::is_user_icon_name(&name) {
        return Err("잘못된 아이콘 이름입니다".into());
    }
    let file = user_icon_dir(&app)?.join(&name);
    let bytes = fs::read(&file).map_err(|e| e.to_string())?;
    Ok(icon::to_data_url(&bytes))
}

// ---------------------------------------------------------------------------
// 영속화
// ---------------------------------------------------------------------------

fn config_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

fn state_path(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(config_dir(app)?.join("state.json"))
}

#[tauri::command(async)]
fn load_state(app: AppHandle) -> Result<String, String> {
    let path = state_path(&app)?;
    if !path.exists() {
        return Ok(String::new());
    }
    fs::read_to_string(&path).map_err(|e| e.to_string())
}

#[tauri::command(async)]
fn save_state(app: AppHandle, window: Window, data: String) -> Result<(), String> {
    let path = state_path(&app)?;

    {
        // 두 창이 동시에 저장하면 한쪽이 쓰는 중인 임시 파일을 다른 쪽이
        // 교체해 잘린 JSON이 남는다. 쓰기 구간 전체를 직렬화한다.
        let lock = app.state::<SaveLock>();
        let _guard = lock
            .0
            .lock()
            .map_err(|_| "저장 잠금에 실패했습니다".to_string())?;

        // 직전 판을 한 세대 남긴다. 되돌릴 구석이 하나는 있어야 한다.
        if path.exists() {
            let _ = fs::copy(&path, path.with_file_name("state.bak.json"));
            // 위 한 세대는 몇 초 뒤 다음 저장에서 덮어써진다. 실수를 늦게 알아챘을 때를
            // 위해 하루에 한 벌씩 따로 보관한다. 실패해도 저장은 계속한다.
            if let Err(e) = backup::dir(&app)
                .and_then(|d| backup::daily(&d, &path, backup::now_secs()))
            {
                eprintln!("자동 백업 실패: {e}");
            }
        }

        // 저장 도중 전원이 끊겨도 기존 파일이 깨지지 않도록 임시 파일에 쓰고 교체한다.
        // 임시 파일 이름에 창 라벨을 넣어 두 창이 같은 파일을 쓰지 않게 한다.
        let tmp = path.with_file_name(format!("state.{}.tmp", window.label()));
        // 교체 전에 내용을 디스크까지 내려보낸다. 안 그러면 이름만 바뀌고 내용은
        // 아직 캐시에 있는 순간에 전원이 끊겨 빈 파일이 남을 수 있다.
        let mut file = fs::File::create(&tmp).map_err(|e| e.to_string())?;
        file.write_all(data.as_bytes()).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        drop(file);
        fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    }

    // 설정 창에서 바꾼 값이 런처에 바로 보이도록 알린다.
    // 방금 저장한 창 자신에게는 보내지 않는다. 다시 읽어들이면 편집 중인
    // 입력칸의 바인딩이 끊겨 커서가 튄다.
    let me = window.label().to_string();
    let _ = app.emit_filter("launcher://state-saved", (), |target| {
        matches!(target, tauri::EventTarget::WebviewWindow { label } if label != &me)
    });
    Ok(())
}

/// 읽을 수 없는 state.json을 옆으로 치워 둔다.
///
/// 그대로 두면 기본값으로 시작한 뒤 첫 저장에서 원본이 덮어써져 영구 유실된다.
/// 옮긴 경로를 돌려주므로 사용자에게 알릴 수 있다.
#[tauri::command(async)]
fn quarantine_state(app: AppHandle) -> Result<String, String> {
    let path = state_path(&app)?;
    if !path.exists() {
        return Ok(String::new());
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let backup = path.with_file_name(format!("state.corrupt-{stamp}.json"));
    fs::rename(&path, &backup).map_err(|e| e.to_string())?;
    Ok(backup.to_string_lossy().to_string())
}

// ---------------------------------------------------------------------------
// 백업 · 내보내기 · 가져오기
// ---------------------------------------------------------------------------

/// 하루치 자동 백업과, 되돌리기 · 가져오기 직전에 남기는 백업.
///
/// 파일 이름이 곧 메타데이터다: `backups/state-<유닉스초>-<종류>.json`.
/// 종류별로 보관 개수를 따로 둔다. 되돌리기를 여러 번 해도 날짜별 백업이
/// 밀려나지 않게 하려는 것이다.
mod backup {
    use super::*;

    pub const DAILY: &str = "daily";
    pub const BEFORE_RESTORE: &str = "before-restore";
    pub const BEFORE_IMPORT: &str = "before-import";

    /// 「하루에 한 벌」을 시계 날짜가 아니라 경과 시간으로 판단한다.
    /// 매일 비슷한 시각에 켜는 사람도 하루씩 빠지지 않게 24시간보다 짧게 둔다.
    const DAILY_EVERY_SECS: u64 = 20 * 60 * 60;

    fn keep_of(tag: &str) -> usize {
        if tag == DAILY {
            7
        } else {
            3
        }
    }

    pub fn now_secs() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    pub fn dir(app: &AppHandle) -> Result<PathBuf, String> {
        let d = config_dir(app)?.join("backups");
        fs::create_dir_all(&d).map_err(|e| e.to_string())?;
        Ok(d)
    }

    /// 이 앱이 만든 백업 이름이면 (저장 시각, 종류). 경로 조작 방지도 겸한다.
    pub fn parse_name(name: &str) -> Option<(u64, &str)> {
        let stem = name.strip_prefix("state-")?.strip_suffix(".json")?;
        let (secs, tag) = stem.split_once('-')?;
        if ![DAILY, BEFORE_RESTORE, BEFORE_IMPORT].contains(&tag) {
            return None;
        }
        Some((secs.parse().ok()?, tag))
    }

    /// (저장 시각, 종류, 파일 이름) 최신순
    pub fn entries(dir: &Path) -> Vec<(u64, String, String)> {
        let mut out: Vec<(u64, String, String)> = fs::read_dir(dir)
            .map(|rd| {
                rd.flatten()
                    .filter_map(|e| {
                        let name = e.file_name().to_str()?.to_string();
                        let (secs, tag) = parse_name(&name)?;
                        Some((secs, tag.to_string(), name))
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.sort_by(|a, b| b.0.cmp(&a.0));
        out
    }

    pub fn copy_in(dir: &Path, src: &Path, tag: &str, now: u64) -> Result<(), String> {
        let name = format!("state-{now}-{tag}.json");
        fs::copy(src, dir.join(name)).map_err(|e| e.to_string())?;
        for (_, _, old) in entries(dir)
            .into_iter()
            .filter(|e| e.1 == tag)
            .skip(keep_of(tag))
        {
            let _ = fs::remove_file(dir.join(old));
        }
        Ok(())
    }

    pub fn daily(dir: &Path, state: &Path, now: u64) -> Result<(), String> {
        let latest = entries(dir).into_iter().find(|e| e.1 == DAILY);
        let due = latest.map_or(true, |e| now.saturating_sub(e.0) >= DAILY_EVERY_SECS);
        if due {
            copy_in(dir, state, DAILY, now)?;
        }
        Ok(())
    }

    /// state JSON의 (탭 수, 항목 수). 탭 배열이 없으면 이 앱의 설정이 아니다.
    pub fn counts(v: &serde_json::Value) -> Option<(usize, usize)> {
        let tabs = v.get("tabs")?.as_array()?;
        let items = tabs
            .iter()
            .map(|t| t.get("items").and_then(|i| i.as_array()).map_or(0, |a| a.len()))
            .sum();
        Some((tabs.len(), items))
    }

    /// 사용자가 고른 아이콘 파일 이름 (icon.type == "image" 이고 data URL이 아닌 것)
    pub fn user_icon_names(v: &serde_json::Value) -> Vec<String> {
        let mut out = Vec::new();
        for tab in v.get("tabs").and_then(|t| t.as_array()).into_iter().flatten() {
            for item in tab.get("items").and_then(|i| i.as_array()).into_iter().flatten() {
                let Some(icon) = item.get("icon") else { continue };
                if icon.get("type").and_then(|t| t.as_str()) != Some("image") {
                    continue;
                }
                if let Some(name) = icon.get("value").and_then(|n| n.as_str()) {
                    if is_user_icon_name(name) && !out.iter().any(|n| n == name) {
                        out.push(name.to_string());
                    }
                }
            }
        }
        out
    }

    /// store_user_icon이 만드는 이름 모양 `u<16진수16자>.png`만 받는다.
    pub fn is_user_icon_name(name: &str) -> bool {
        name.is_ascii()
            && name.len() == 21
            && name.starts_with('u')
            && name.ends_with(".png")
            && name[1..17].chars().all(|c| c.is_ascii_hexdigit())
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BackupInfo {
    name: String,
    /// 유닉스 초
    saved_at: u64,
    tag: String,
    tabs: usize,
    items: usize,
}

#[tauri::command(async)]
fn list_backups(app: AppHandle) -> Result<Vec<BackupInfo>, String> {
    let dir = backup::dir(&app)?;
    Ok(backup::entries(&dir)
        .into_iter()
        .filter_map(|(saved_at, tag, name)| {
            let text = fs::read_to_string(dir.join(&name)).ok()?;
            let v: serde_json::Value = serde_json::from_str(&text).ok()?;
            let (tabs, items) = backup::counts(&v)?;
            Some(BackupInfo { name, saved_at, tag, tabs, items })
        })
        .collect())
}

#[tauri::command(async)]
fn read_backup(app: AppHandle, name: String) -> Result<String, String> {
    if backup::parse_name(&name).is_none() {
        return Err("잘못된 백업 이름입니다".into());
    }
    fs::read_to_string(backup::dir(&app)?.join(name)).map_err(|e| e.to_string())
}

/// 되돌리기 · 가져오기로 덮어쓰기 직전의 상태를 남긴다. 그래야 그 동작도 되돌릴 수 있다.
#[tauri::command(async)]
fn backup_now(app: AppHandle, tag: String) -> Result<(), String> {
    if tag != backup::BEFORE_RESTORE && tag != backup::BEFORE_IMPORT {
        return Err("알 수 없는 백업 종류입니다".into());
    }
    let path = state_path(&app)?;
    let lock = app.state::<SaveLock>();
    let _guard = lock.0.lock().map_err(|_| "저장 잠금에 실패했습니다".to_string())?;
    if !path.exists() {
        return Ok(());
    }
    backup::copy_in(&backup::dir(&app)?, &path, &tag, backup::now_secs())
}

/// 설정을 파일 하나로 내보낸다. 사용자가 고른 아이콘 이미지는 state.json 밖
/// (icons/user)에 있으므로 `userIcons`에 base64로 함께 담는다.
#[tauri::command(async)]
fn export_state(app: AppHandle, path: String) -> Result<(), String> {
    let text = {
        let lock = app.state::<SaveLock>();
        let _guard = lock.0.lock().map_err(|_| "저장 잠금에 실패했습니다".to_string())?;
        fs::read_to_string(state_path(&app)?).map_err(|_| "아직 저장된 설정이 없습니다".to_string())?
    };
    let mut v: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;

    let user_dir = user_icon_dir(&app)?;
    let mut icons = serde_json::Map::new();
    for name in backup::user_icon_names(&v) {
        if let Ok(bytes) = fs::read(user_dir.join(&name)) {
            icons.insert(
                name,
                base64::engine::general_purpose::STANDARD.encode(bytes).into(),
            );
        }
    }
    if let Some(obj) = v.as_object_mut() {
        obj.insert("userIcons".into(), serde_json::Value::Object(icons));
    }

    let out = serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?;
    fs::write(&path, out).map_err(|e| e.to_string())
}

/// 내보낸 파일을 읽어 검사하고, 함께 담긴 아이콘 이미지를 제자리에 풀어 둔다.
/// state 본문(JSON 문자열)을 돌려준다. 실제 적용은 프런트엔드가 저장 경로로 한다.
#[tauri::command(async)]
fn read_import(app: AppHandle, path: String) -> Result<String, String> {
    const MAX_IMPORT_BYTES: u64 = 64 * 1024 * 1024;
    let size = fs::metadata(&path).map_err(|e| e.to_string())?.len();
    if size > MAX_IMPORT_BYTES {
        return Err("파일이 너무 큽니다".into());
    }
    let text = fs::read_to_string(&path).map_err(|_| "텍스트 파일이 아닙니다".to_string())?;
    let mut v: serde_json::Value =
        serde_json::from_str(&text).map_err(|_| "DeskLauncher 설정 파일이 아닙니다".to_string())?;
    match backup::counts(&v) {
        Some((tabs, _)) if tabs > 0 => {}
        _ => return Err("DeskLauncher 설정 파일이 아닙니다".into()),
    }

    if let Some(icons) = v
        .as_object_mut()
        .and_then(|o| o.remove("userIcons"))
        .and_then(|i| i.as_object().cloned())
    {
        let user_dir = user_icon_dir(&app)?;
        for (name, data) in icons {
            if !backup::is_user_icon_name(&name) {
                continue;
            }
            let Some(b64) = data.as_str() else { continue };
            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                if bytes.len() > icon::MAX_USER_ICON_BYTES || icon::image_mime(&bytes).is_none() {
                    continue;
                }
                // 이름이 내용의 해시라 이미 있으면 같은 파일이다.
                let target = user_dir.join(&name);
                if !target.exists() {
                    let _ = fs::write(target, bytes);
                }
            }
        }
    }

    serde_json::to_string(&v).map_err(|e| e.to_string())
}

#[tauri::command(async)]
fn open_config_dir(app: AppHandle) -> Result<(), String> {
    let dir = config_dir(&app)?;
    app.opener()
        .open_path(dir.to_string_lossy().to_string(), None::<&str>)
        .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// 창 표시 / 단축키 / 종료
// ---------------------------------------------------------------------------

/// 단축키·트레이 좌클릭으로 런처를 부를 때의 동작.
///
/// 두 모드가 다르게 움직여야 한다.
///   오버레이      — 보이면 숨기고, 숨겨져 있으면 띄운다 (토글)
///   바탕화면 고정 — 창은 늘 "보이는" 상태라 토글하면 첫 동작이 숨기기가 되어
///                   쓸 수가 없다. 대신 잠깐 맨 위로 끌어올리고, 포커스를
///                   잃으면 다시 맨 아래로 내려보낸다.
fn summon_window(app: &AppHandle) {
    let Some(win) = app.get_webview_window("main") else {
        return;
    };

    let pinned = app
        .try_state::<Layer>()
        .and_then(|s| s.0.lock().ok().map(|v| *v))
        .unwrap_or(false);

    if pinned {
        // 불러낸 상태에서 한 번 더 누르면 제자리(맨 아래)로 돌려보낸다.
        // 다른 곳을 클릭해야만 내려가면 단축키 하나로 끝나지 않는다.
        let base = win.as_ref().window();
        if is_surfaced(&base) && win.is_focused().unwrap_or(false) {
            if let Some(flag) = app.try_state::<Surfaced>() {
                if let Ok(mut v) = flag.0.lock() {
                    *v = false;
                }
            }
            // 숨겼다가 활성화 없이 다시 보이면 포커스가 바로 뒤 창으로 넘어간다.
            // 맨 아래로 내리기만 하면 키보드 입력이 보이지 않는 위젯에 남는다.
            let _ = win.hide();
            restore_pinned(&base);
            return;
        }
        let _ = win.unminimize();
        let _ = win.show();
        if let Some(flag) = app.try_state::<Surfaced>() {
            if let Ok(mut v) = flag.0.lock() {
                *v = true;
            }
        }
        let base = win.as_ref().window();
        let _ = apply_layer(&base, false);
        let _ = win.set_focus();
        let _ = app.emit("launcher://shown", ());
        return;
    }

    // 최소화된 창도 IsWindowVisible은 true를 돌려준다. 같이 확인해야
    // Win+D 뒤에 단축키가 거꾸로 도는 일이 없다.
    let hidden = !win.is_visible().unwrap_or(false) || win.is_minimized().unwrap_or(false);
    if hidden {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
        let _ = app.emit("launcher://shown", ());
    } else {
        let _ = win.hide();
    }
}

#[tauri::command]
fn show_window(window: Window) -> Result<(), String> {
    window.show().map_err(|e| e.to_string())
}

#[tauri::command]
fn hide_window(window: Window) -> Result<(), String> {
    window.hide().map_err(|e| e.to_string())
}

/// 설정은 런처 패널과 별개의 창이다. 설정을 바꾸는 동안 런처가 그대로
/// 보여야 프리셋·모드 변경이 바로 눈에 들어온다.
#[tauri::command]
fn open_settings(app: AppHandle, request: Option<serde_json::Value>) -> Result<(), String> {
    show_settings_with(&app, request.unwrap_or(serde_json::Value::Null))
}

/// 설정 창은 tauri.conf.json에 선언해 두고 시작할 때 숨긴 채로 만듭니다.
///
/// 런타임에 `WebviewWindowBuilder`로 만들면 Windows에서 창틀만 생기고 WebView2가
/// 제대로 붙지 않아 빈 창이 떴습니다. 런처 창과 같은 경로(설정 파일 선언)로
/// 만들면 그 문제가 없고, 여는 속도도 빠릅니다.
fn show_settings(app: &AppHandle) -> Result<(), String> {
    show_settings_with(app, serde_json::Value::Null)
}

/// `request`가 있으면 설정 창이 첫 화면 대신 그 화면으로 열린다.
///   { "view": "item", "id": "<항목 id>" }  항목의 아이콘 · 주소 편집
///   { "view": "link", "tabId": "<탭 id>" }   웹 링크 추가
/// 런처 창 안에서 이 화면들을 띄우면 하단 가로 바(높이 96px)가 위로 크게
/// 늘어났다 줄어든다. 별도 창인 설정 창에서 열면 런처 크기가 그대로다.
fn show_settings_with(app: &AppHandle, request: serde_json::Value) -> Result<(), String> {
    let win = app
        .get_webview_window("settings")
        .ok_or_else(|| "설정 창이 없습니다".to_string())?;

    let _ = win.unminimize();
    win.show().map_err(|e| e.to_string())?;
    let _ = win.set_focus();
    // 요청이 없으면 첫 화면부터
    let _ = app.emit_to("settings", "launcher://settings-shown", request);
    Ok(())
}

#[tauri::command]
fn close_settings(app: AppHandle) -> Result<(), String> {
    if let Some(win) = app.get_webview_window("settings") {
        // 닫지 않고 숨깁니다. 닫으면 창이 사라져 다시 만들어야 합니다.
        win.hide().map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn register_shortcut(app: &AppHandle, accel: &str) -> Result<(), String> {
    use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};

    let handle = app.clone();
    app.global_shortcut()
        .on_shortcut(accel, move |_, _, event| {
            // 누를 때와 뗄 때 두 번 오므로 누를 때만 처리한다.
            if event.state() != ShortcutState::Pressed {
                return;
            }
            summon_window(&handle);
        })
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn set_shortcut(app: AppHandle, accel: String) -> Result<(), String> {
    use tauri_plugin_global_shortcut::GlobalShortcutExt;

    let state = app.state::<Shortcut>();
    let mut current = state.0.lock().map_err(|_| "상태 잠금 실패".to_string())?;

    let accel = accel.trim().to_string();
    let next = if accel.is_empty() { None } else { Some(accel) };

    // 값이 그대로면 아무것도 하지 않는다. 예전에는 저장할 때마다 해제 후
    // 재등록을 해서, 그 찰나에 단축키가 먹지 않는 구간이 생겼다.
    if *current == next {
        return Ok(());
    }

    let Some(accel) = next else {
        if let Some(old) = current.take() {
            let _ = app.global_shortcut().unregister(old.as_str());
        }
        return Ok(());
    };

    // 새것을 먼저 등록하고 성공했을 때만 옛것을 푼다.
    // 반대 순서로 하면 등록이 실패했을 때 옛것까지 잃어 창을 부를 방법이 없어진다.
    if let Err(e) = register_shortcut(&app, &accel) {
        return Err(format!("'{accel}' 을(를) 등록하지 못했습니다: {e}"));
    }
    if let Some(old) = current.replace(accel) {
        let _ = app.global_shortcut().unregister(old.as_str());
    }
    Ok(())
}

/// 종료 직전에 각 창에 마지막 저장 기회를 준다.
///
/// 자동 저장이 350ms 디바운스라, 이름을 고치자마자 트레이 → 종료를 누르면
/// 그 변경이 디스크에 닿기 전에 프로세스가 죽는다.
fn request_quit(app: &AppHandle) {
    let _ = app.emit("launcher://before-quit", ());
    let handle = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(400));
        handle.exit(0);
    });
}

#[tauri::command]
fn quit_app(app: AppHandle) {
    request_quit(&app);
}

// ---------------------------------------------------------------------------
// 트레이
// ---------------------------------------------------------------------------

fn build_tray(app: &tauri::App) -> tauri::Result<()> {
    let toggle_i = MenuItem::with_id(app, "toggle", "열기 / 숨기기", true, None::<&str>)?;
    let settings_i = MenuItem::with_id(app, "settings", "설정", true, None::<&str>)?;
    let separator = PredefinedMenuItem::separator(app)?;
    let quit_i = MenuItem::with_id(app, "quit", "종료", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&toggle_i, &settings_i, &separator, &quit_i])?;

    let mut builder = TrayIconBuilder::with_id("main-tray")
        .tooltip("바탕화면 런처")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "toggle" => summon_window(app),
            "settings" => {
                let _ = show_settings(app);
            }
            "quit" => request_quit(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                summon_window(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }

    builder.build(app)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 탐색 차단
// ---------------------------------------------------------------------------

/// 웹뷰가 머물러도 되는 주소인지. 앱 자신의 화면(개발 중에는 개발 서버)만 허용한다.
fn is_app_url(url: &tauri::Url, dev: Option<&tauri::Url>) -> bool {
    match url.scheme() {
        "tauri" | "about" => true,
        "http" | "https" => {
            url.host_str() == Some("tauri.localhost")
                || dev.is_some_and(|d| d.origin() == url.origin())
        }
        _ => false,
    }
}

/// 링크나 파일을 창에 떨어뜨리는 식으로 웹뷰가 다른 페이지로 넘어가면, 창틀이 없어
/// 되돌아올 방법이 없고 낯선 페이지가 런처 자리에 뜬다. 아예 넘어가지 않게 한다.
fn navigation_guard() -> tauri::plugin::TauriPlugin<tauri::Wry> {
    tauri::plugin::Builder::new("navigation-guard")
        .on_navigation(|webview, url| {
            let dev = if tauri::is_dev() {
                webview.config().build.dev_url.clone()
            } else {
                None
            };
            is_app_url(url, dev.as_ref())
        })
        .build()
}

// ---------------------------------------------------------------------------
// 진입점
// ---------------------------------------------------------------------------

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[allow(unused_mut)]
    let mut builder = tauri::Builder::default();

    // 중복 실행 차단은 다른 플러그인보다 먼저 등록해야 한다.
    // 두 벌이 뜨면 패널이 겹쳐 보이고, 둘이 같은 state.json에 각자 저장해서
    // 등록해 둔 항목이 서로 덮어써진다.
    #[cfg(desktop)]
    {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            summon_window(app);
        }));

        // 아래 플러그인을 setup() 안에서 등록하면 안 된다. Tauri는 설정 파일에 선언된
        // 창을 setup()보다 먼저 만들기 때문에, 화면이 빨리 뜨면 set_shortcut이 플러그인
        // 등록 전에 불려 앱이 시작하자마자 죽는다 (배포 빌드에서 6번 중 5번 재현).
        builder = builder
            .plugin(tauri_plugin_global_shortcut::Builder::new().build())
            .plugin(tauri_plugin_dialog::init())
            .plugin(tauri_plugin_autostart::init(
                tauri_plugin_autostart::MacosLauncher::LaunchAgent,
                None,
            ))
            // 자동 업데이트 — GitHub Releases의 latest.json 을 봅니다.
            // 엔드포인트와 공개 키는 tauri.conf.json 의 plugins.updater 에.
            .plugin(tauri_plugin_updater::Builder::new().build());
    }

    builder
        .manage(Shortcut(Mutex::new(None)))
        .manage(Layer(Mutex::new(false)))
        .manage(Surfaced(Mutex::new(false)))
        .manage(SaveLock(Mutex::new(())))
        .manage(IconCache::new())
        .plugin(navigation_guard())
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![
            launch,
            reveal,
            inspect_paths,
            icons_for,
            clear_icon_cache,
            prune_icon_cache,
            store_user_icon,
            user_icon_data_url,
            load_state,
            save_state,
            quarantine_state,
            list_backups,
            read_backup,
            backup_now,
            export_state,
            read_import,
            open_config_dir,
            work_area,
            list_monitors,
            current_monitor_name,
            place_window,
            set_layer,
            set_shortcut,
            show_window,
            hide_window,
            open_settings,
            close_settings,
            quit_app,
        ])
        .setup(|app| {
            build_tray(app)?;

            #[cfg(windows)]
            {
                display_watch::attach(app.handle());
                drop_target::attach(app.handle());
            }

            Ok(())
        })
        .on_window_event(|window, event| match event {
            // 두 창 모두 닫지 않고 숨긴다. 종료는 트레이 메뉴나 설정 창에서만.
            WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                let _ = window.hide();
            }
            // 바탕화면 고정 모드에서는 클릭으로 앞에 나온 창을 다시 맨 아래로 내린다.
            // 단, 단축키로 일부러 불러낸(surfaced) 동안에는 그대로 둔다.
            WindowEvent::Focused(true) => {
                if window.label() != "main" || !is_pinned(window) || is_surfaced(window) {
                    return;
                }
                let win = window.clone();
                std::thread::spawn(move || {
                    // 시스템이 z-order를 올린 뒤에 내려야 해서 한 박자 늦춘다.
                    std::thread::sleep(std::time::Duration::from_millis(80));
                    let _ = apply_layer(&win, true);
                });
            }
            // 바탕화면 고정 모드에서 최소화되면 곧바로 되살린다. (restore_pinned 참고)
            WindowEvent::Resized(_) => {
                if window.label() != "main" || !is_pinned(window) {
                    return;
                }
                if !window.is_minimized().unwrap_or(false) {
                    return;
                }
                let win = window.clone();
                std::thread::spawn(move || {
                    // 탐색기가 바탕화면 보기를 끝낸 뒤에 되살려야 다시 접히지 않는다.
                    std::thread::sleep(std::time::Duration::from_millis(250));
                    if win.is_minimized().unwrap_or(false) {
                        restore_pinned(&win);
                    }
                });
            }
            // 불러낸 창이 포커스를 잃으면 제자리(맨 아래)로 돌려보낸다.
            WindowEvent::Focused(false) => {
                if window.label() != "main" || !is_pinned(window) || !is_surfaced(window) {
                    return;
                }
                if let Some(flag) = window.try_state::<Surfaced>() {
                    if let Ok(mut v) = flag.0.lock() {
                        *v = false;
                    }
                }
                let _ = apply_layer(window, true);
            }
            _ => {}
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod backup_tests {
    use super::backup::*;
    use std::fs;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("desk-launcher-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn names() {
        assert_eq!(parse_name("state-100-daily.json"), Some((100, "daily")));
        assert_eq!(parse_name("state-100-before-restore.json"), Some((100, "before-restore")));
        assert_eq!(parse_name("state-100-evil.json"), None);
        assert_eq!(parse_name("../state-100-daily.json"), None);
        assert_eq!(parse_name("state-x-daily.json"), None);
        assert!(is_user_icon_name("u0123456789abcdef.png"));
        assert!(!is_user_icon_name("u0123456789abcdeg.png"));
        assert!(!is_user_icon_name("..\0123456789abc.png"));
        assert!(!is_user_icon_name("u가나다라마바사.png"));
    }

    #[test]
    fn daily_every_20h_keeps_7() {
        let root = temp_dir("daily");
        let dir = root.join("backups");
        fs::create_dir_all(&dir).unwrap();
        let state = root.join("state.json");
        fs::write(&state, r#"{"tabs":[]}"#).unwrap();

        let h = 3600;
        daily(&dir, &state, 1_000_000).unwrap();
        daily(&dir, &state, 1_000_000 + 5 * h).unwrap(); // 20시간이 안 지남 → 건너뜀
        assert_eq!(entries(&dir).len(), 1);
        for day in 1..=10 {
            daily(&dir, &state, 1_000_000 + day * 20 * h).unwrap();
        }
        let all = entries(&dir);
        assert_eq!(all.len(), 7);
        assert_eq!(all[0].0, 1_000_000 + 10 * 20 * h); // 최신순

        // 다른 종류는 따로 세고, 날짜별 백업을 밀어내지 않는다.
        for i in 0..5 {
            copy_in(&dir, &state, BEFORE_RESTORE, 2_000_000 + i).unwrap();
        }
        let all = entries(&dir);
        assert_eq!(all.iter().filter(|e| e.1 == DAILY).count(), 7);
        assert_eq!(all.iter().filter(|e| e.1 == BEFORE_RESTORE).count(), 3);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn counts_and_icons() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"tabs":[
                {"items":[
                    {"icon":{"type":"image","value":"u0123456789abcdef.png"}},
                    {"icon":{"type":"image","value":"data:image/png;base64,AAA"}},
                    {"icon":{"type":"auto","value":""}}
                ]},
                {"items":[{"icon":{"type":"image","value":"u0123456789abcdef.png"}}]}
            ]}"#,
        )
        .unwrap();
        assert_eq!(counts(&v), Some((2, 4)));
        assert_eq!(user_icon_names(&v), vec!["u0123456789abcdef.png".to_string()]);
        assert_eq!(counts(&serde_json::json!({"foo": 1})), None);
    }
}

#[cfg(test)]
mod guard_tests {
    use super::*;

    #[test]
    fn keep_inside_never_panics() {
        // 오른쪽 모니터(물리 x=3840, 폭 2560) 배율 1.75에서 max가 min보다 작아지던 값
        for (x, w) in [(3840.0, 2560.0), (62.0, 2498.0), (-2560.0, 2560.0), (0.0, 1920.0)] {
            for s in [1.0, 1.25, 1.5, 1.75, 2.0, 2.25] {
                let (start, len) = (x / s, w / s);
                assert_eq!(keep_inside(start, start, len, len), start);
                assert_eq!(keep_inside(start - 500.0, start, len, len), start);
            }
        }
        assert_eq!(keep_inside(900.0, 0.0, 1000.0, 300.0), 700.0);
    }

    #[test]
    fn urls_and_paths() {
        assert!(is_url("HTTPS://Example.com"));
        assert!(is_url("http://a"));
        assert!(!is_url("httpx://a"));
        assert!(!is_url("한글 경로"));
        for ok in [r"C:\Windows\notepad.exe", r"\\nas\share\a.txt"] {
            assert!(require_full_path(ok).is_ok(), "{ok}");
        }
        for bad in ["cmd", "ms-settings:display", "search-ms:query=a", "naver.com", r"..\a.exe", "C:a.exe", ""] {
            assert!(require_full_path(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn navigation() {
        let u = |s: &str| tauri::Url::parse(s).unwrap();
        let dev = u("http://localhost:1420");
        assert!(is_app_url(&u("http://tauri.localhost/index.html"), None));
        assert!(is_app_url(&u("http://localhost:1420/src/main.js"), Some(&dev)));
        assert!(!is_app_url(&u("http://localhost:1420/"), None));
        assert!(!is_app_url(&u("https://tauri.localhost.example.com/"), None));
        assert!(!is_app_url(&u("https://example.com/"), Some(&dev)));
        assert!(!is_app_url(&u("file:///C:/a.html"), None));
    }

    #[test]
    fn user_icon_name_rejects_drive_prefix() {
        assert!(!backup::is_user_icon_name("C:state.json"));
        assert!(!backup::is_user_icon_name("u0123456789abcdef.png:s"));
    }
}
