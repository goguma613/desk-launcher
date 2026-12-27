//! 런처 창의 드롭 대상 — 파일과 웹 링크를 받는다.
//!
//! Tauri(wry)가 붙이는 드롭 대상은 파일(CF_HDROP)만 알아보고 브라우저에서 끌어온
//! 링크는 버린다. 그 기능을 끄면 웹뷰가 링크를 받지만 이번에는 파일의 전체 경로를
//! 알 수 없다. 그래서 창이 만들어진 뒤 그 자리에 둘 다 받는 대상을 새로 등록한다.
//!
//! 창과 자식 창마다 등록하는 방식은 wry의 `drag_drop.rs`와 같다.

use std::cell::Cell;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::rc::Rc;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use windows::core::{implement, w, BOOL, PCWSTR};
use windows::Win32::Foundation::{DRAGDROP_E_INVALIDHWND, HGLOBAL, HWND, LPARAM, POINT, POINTL};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Com::{
    IDataObject, DVASPECT_CONTENT, FORMATETC, STGMEDIUM, TYMED_HGLOBAL,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{
    IDropTarget, IDropTarget_Impl, RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop, CF_HDROP,
    CF_UNICODETEXT, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_NONE,
};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::EnumChildWindows;

/// 이보다 긴 글은 주소가 아니다. 문서를 통째로 끌어도 다 읽지 않는다.
const MAX_CHARS: usize = 8192;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Link {
    url: String,
    title: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Position {
    x: i32,
    y: i32,
}

/// 화면으로 보내는 이벤트. 이름은 Tauri의 드롭 이벤트를 따랐다.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Drag {
    Enter { position: Position },
    Over { position: Position },
    Leave,
    Drop { position: Position, paths: Vec<String>, link: Option<Link> },
}

/// 끌어온 글에서 링크를 고른다. 첫 줄이 주소, 둘째 줄이 있으면 제목이다.
/// 웹 주소만 받는다 — `javascript:`나 `file:`은 여기서 걸러진다.
fn link_from(text: &str) -> Option<Link> {
    let mut lines = text.trim().lines();
    let url = lines.next()?.trim();
    if !crate::is_url(url) || url.contains(char::is_whitespace) {
        return None;
    }
    Some(Link {
        url: url.to_string(),
        title: lines.next().unwrap_or("").trim().to_string(),
    })
}

fn read_format<T>(data: &IDataObject, format: u16, read: impl FnOnce(HGLOBAL) -> T) -> Option<T> {
    let wanted = FORMATETC {
        cfFormat: format,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    };
    unsafe {
        let mut medium: STGMEDIUM = data.GetData(&wanted).ok()?;
        let out = (medium.tymed == TYMED_HGLOBAL.0 as u32).then(|| read(medium.u.hGlobal));
        ReleaseStgMedium(&mut medium);
        out
    }
}

/// UTF-16 글. 끝을 알리는 0이 없는 프로그램도 있어 블록 크기를 넘지 않게 읽는다.
fn read_text(data: &IDataObject, format: u16) -> Option<String> {
    read_format(data, format, |mem| unsafe {
        let ptr = GlobalLock(mem) as *const u16;
        if ptr.is_null() {
            return None;
        }
        let len = (GlobalSize(mem) / 2).min(MAX_CHARS + 1);
        let units = std::slice::from_raw_parts(ptr, len);
        let end = units.iter().position(|&c| c == 0).unwrap_or(len);
        let text = (end <= MAX_CHARS).then(|| String::from_utf16_lossy(&units[..end]));
        let _ = GlobalUnlock(mem);
        text
    })?
}

fn read_files(data: &IDataObject) -> Vec<String> {
    read_format(data, CF_HDROP.0, |mem| unsafe {
        let drop = HDROP(mem.0);
        (0..DragQueryFileW(drop, u32::MAX, None))
            .map(|i| {
                let mut buf = vec![0u16; DragQueryFileW(drop, i, None) as usize + 1];
                let n = DragQueryFileW(drop, i, Some(&mut buf)) as usize;
                OsString::from_wide(&buf[..n]).to_string_lossy().into_owned()
            })
            .collect()
    })
    .unwrap_or_default()
}

fn format_id(name: PCWSTR) -> u16 {
    // 등록된 형식 번호는 0xC000~0xFFFF라 16비트에 들어간다.
    unsafe { RegisterClipboardFormatW(name) as u16 }
}

fn read_link(data: &IDataObject) -> Option<Link> {
    // 앞의 것일수록 정보가 많다. x-moz-url에는 제목이 함께 있고 Chrome · Edge ·
    // Firefox가 모두 쓴다. 마지막은 주소를 글자로 선택해 끌어온 경우.
    [
        format_id(w!("text/x-moz-url")),
        format_id(w!("UniformResourceLocatorW")),
        CF_UNICODETEXT.0,
    ]
    .into_iter()
    .find_map(|f| link_from(&read_text(data, f)?))
}

#[implement(IDropTarget)]
struct Target {
    hwnd: HWND,
    send: Rc<dyn Fn(Drag)>,
    /// 지금 끌고 있는 것에 답할 효과. 받을 수 없는 것이면 NONE
    effect: Cell<DROPEFFECT>,
}

impl Target {
    fn position(&self, pt: &POINTL) -> Position {
        let mut p = POINT { x: pt.x, y: pt.y };
        let _ = unsafe { ScreenToClient(self.hwnd, &mut p) };
        Position { x: p.x, y: p.y }
    }
}

#[allow(non_snake_case)]
impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(
        &self,
        data: windows::core::Ref<'_, IDataObject>,
        _keys: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        // 끌어온 쪽이 허락한 효과로만 답해야 한다. 아니면 놓아도 취소된다.
        let allowed = unsafe { *effect };
        let usable = if allowed.contains(DROPEFFECT_COPY) {
            DROPEFFECT_COPY
        } else {
            allowed & DROPEFFECT_LINK
        };
        let known = data
            .as_ref()
            .is_some_and(|d| !read_files(d).is_empty() || read_link(d).is_some());
        self.effect.set(if known { usable } else { DROPEFFECT_NONE });
        unsafe { *effect = self.effect.get() };
        if self.effect.get() != DROPEFFECT_NONE {
            (self.send)(Drag::Enter { position: self.position(pt) });
        }
        Ok(())
    }

    fn DragOver(
        &self,
        _keys: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        unsafe { *effect = self.effect.get() };
        if self.effect.get() != DROPEFFECT_NONE {
            (self.send)(Drag::Over { position: self.position(pt) });
        }
        Ok(())
    }

    fn DragLeave(&self) -> windows::core::Result<()> {
        if self.effect.replace(DROPEFFECT_NONE) != DROPEFFECT_NONE {
            (self.send)(Drag::Leave);
        }
        Ok(())
    }

    fn Drop(
        &self,
        data: windows::core::Ref<'_, IDataObject>,
        _keys: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        let accepted = self.effect.replace(DROPEFFECT_NONE);
        unsafe { *effect = accepted };
        if accepted == DROPEFFECT_NONE {
            return Ok(());
        }
        let (paths, link) = match data.as_ref() {
            Some(d) => {
                let paths = read_files(d);
                // 바탕화면의 .url 파일처럼 둘 다 있으면 파일이 먼저다.
                let link = if paths.is_empty() { read_link(d) } else { None };
                (paths, link)
            }
            None => (Vec::new(), None),
        };
        (self.send)(Drag::Drop { position: self.position(pt), paths, link });
        Ok(())
    }
}

unsafe extern "system" fn register_child(hwnd: HWND, data: LPARAM) -> BOOL {
    let send = &*(data.0 as *const Rc<dyn Fn(Drag)>);
    // 다른 프로세스의 창이면 건드릴 수 없다. 등록된 것이 없다는 오류는 괜찮다.
    if RevokeDragDrop(hwnd) != Err(DRAGDROP_E_INVALIDHWND.into()) {
        let target: IDropTarget = Target {
            hwnd,
            send: send.clone(),
            effect: Cell::new(DROPEFFECT_NONE),
        }
        .into();
        if let Err(e) = RegisterDragDrop(hwnd, &target) {
            eprintln!("드롭 대상을 등록하지 못했습니다: {e}");
        }
    }
    true.into()
}

/// 런처 창의 드롭 대상을 바꿔 단다. 창을 만든 스레드에서, 창이 생긴 뒤에 부른다.
pub fn attach(app: &AppHandle) {
    let Some(raw) = app.get_webview_window("main").and_then(|w| w.hwnd().ok()) else {
        return;
    };
    let app = app.clone();
    let send: Rc<dyn Fn(Drag)> = Rc::new(move |drag| {
        let _ = app.emit_to("main", "launcher://drag", drag);
    });
    unsafe {
        let _ = EnumChildWindows(
            Some(HWND(raw.0 as _)),
            Some(register_child),
            LPARAM(&send as *const _ as isize),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use windows::Win32::System::Com::STGMEDIUM_0;
    use windows::Win32::System::Memory::{GlobalAlloc, GMEM_MOVEABLE};
    use windows::Win32::System::Ole::{OleInitialize, DROPEFFECT_MOVE};
    use windows::Win32::UI::Shell::SHCreateDataObject;

    fn utf16(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    /// 탐색기가 넘기는 것과 같은 모양의 파일 목록 (DROPFILES + 경로들)
    fn hdrop(paths: &[&str]) -> Vec<u8> {
        let mut b = vec![0u8; 20];
        b[0] = 20; // 경로가 시작하는 자리
        b[16] = 1; // 유니코드
        for p in paths {
            b.extend(utf16(&format!("{p}\0")));
        }
        b.extend([0, 0]);
        b
    }

    fn data_object(formats: &[(u16, Vec<u8>)]) -> IDataObject {
        unsafe {
            let _ = OleInitialize(None);
            let obj: IDataObject = SHCreateDataObject(None, None, None).unwrap();
            for (format, bytes) in formats {
                let mem = GlobalAlloc(GMEM_MOVEABLE, bytes.len()).unwrap();
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), GlobalLock(mem) as *mut u8, bytes.len());
                let _ = GlobalUnlock(mem);
                let etc = FORMATETC {
                    cfFormat: *format,
                    ptd: std::ptr::null_mut(),
                    dwAspect: DVASPECT_CONTENT.0,
                    lindex: -1,
                    tymed: TYMED_HGLOBAL.0 as u32,
                };
                let medium = STGMEDIUM {
                    tymed: TYMED_HGLOBAL.0 as u32,
                    u: STGMEDIUM_0 { hGlobal: mem },
                    pUnkForRelease: Default::default(),
                };
                obj.SetData(&etc, &medium, true).unwrap();
            }
            obj
        }
    }

    /// 끌고 들어와 놓는다. (들어왔을 때 답한 효과, 화면으로 간 이벤트들)
    fn drag(formats: &[(u16, Vec<u8>)], allowed: DROPEFFECT) -> (DROPEFFECT, Vec<Drag>) {
        let obj = data_object(formats);
        let log = Rc::new(RefCell::new(Vec::new()));
        let sink = log.clone();
        let target: IDropTarget = Target {
            hwnd: HWND::default(),
            send: Rc::new(move |d| sink.borrow_mut().push(d)),
            effect: Cell::new(DROPEFFECT_NONE),
        }
        .into();
        let keys = MODIFIERKEYS_FLAGS(0);
        let pt = POINTL { x: 1, y: 2 };
        let mut entered = allowed;
        unsafe {
            target.DragEnter(&obj, keys, pt, &mut entered).unwrap();
            let mut e = allowed;
            target.DragOver(keys, pt, &mut e).unwrap();
            assert_eq!(e, entered);
            let mut e = allowed;
            target.Drop(&obj, keys, pt, &mut e).unwrap();
            assert_eq!(e, entered);
        }
        let events = log.borrow().clone();
        (entered, events)
    }

    fn dropped(formats: &[(u16, Vec<u8>)]) -> Option<(Vec<String>, Option<Link>)> {
        match drag(formats, DROPEFFECT_COPY | DROPEFFECT_LINK).1.pop() {
            Some(Drag::Drop { paths, link, .. }) => Some((paths, link)),
            None => None,
            other => panic!("{other:?}"),
        }
    }

    fn link(url: &str, title: &str) -> Option<Link> {
        Some(Link { url: url.into(), title: title.into() })
    }

    #[test]
    fn browser_link_keeps_the_title() {
        // 브라우저는 여러 형식을 함께 넘긴다. 끝에 0이 없는 것도 있다.
        let got = dropped(&[
            (CF_UNICODETEXT.0, utf16("https://a.com/x\0")),
            (format_id(w!("text/x-moz-url")), utf16("https://a.com/x\n한글 제목")),
            (format_id(w!("UniformResourceLocatorW")), utf16("https://a.com/x\0")),
        ]);
        assert_eq!(got, Some((vec![], link("https://a.com/x", "한글 제목"))));
    }

    #[test]
    fn link_without_title_and_selected_text() {
        let url = format_id(w!("UniformResourceLocatorW"));
        assert_eq!(dropped(&[(url, utf16("http://b.com\0"))]), Some((vec![], link("http://b.com", ""))));
        assert_eq!(
            dropped(&[(CF_UNICODETEXT.0, utf16(" https://c.com \r\n\0"))]),
            Some((vec![], link("https://c.com", "")))
        );
    }

    #[test]
    fn files_still_work_and_come_first() {
        let files = hdrop(&["C:\\한글 폴더\\a.exe", "D:\\b.txt"]);
        let want = vec!["C:\\한글 폴더\\a.exe".to_string(), "D:\\b.txt".to_string()];
        assert_eq!(dropped(&[(CF_HDROP.0, files.clone())]), Some((want.clone(), None)));
        assert_eq!(
            dropped(&[(CF_UNICODETEXT.0, utf16("https://a.com\0")), (CF_HDROP.0, files)]),
            Some((want, None))
        );
    }

    #[test]
    fn everything_else_is_refused() {
        let moz = format_id(w!("text/x-moz-url"));
        let long = format!("https://a.com/{}\0", "x".repeat(MAX_CHARS));
        for (format, text) in [
            (CF_UNICODETEXT.0, "그냥 글\0"),
            (CF_UNICODETEXT.0, "이거 https://a.com\0"),
            (CF_UNICODETEXT.0, "https://a.com 이거\0"),
            (moz, "javascript:alert(1)\n제목\0"),
            (moz, "file:///C:/Windows/notepad.exe\n제목\0"),
            (CF_UNICODETEXT.0, long.as_str()),
            (CF_UNICODETEXT.0, "\0"),
        ] {
            let (effect, events) = drag(&[(format, utf16(text))], DROPEFFECT_COPY);
            assert_eq!((effect, events), (DROPEFFECT_NONE, vec![]), "{:.40}", text);
        }
        assert_eq!(drag(&[], DROPEFFECT_COPY), (DROPEFFECT_NONE, vec![]));
    }

    #[test]
    fn answers_only_with_allowed_effects() {
        let one = || [(CF_UNICODETEXT.0, utf16("https://a.com\0"))];
        assert_eq!(drag(&one(), DROPEFFECT_COPY | DROPEFFECT_LINK).0, DROPEFFECT_COPY);
        assert_eq!(drag(&one(), DROPEFFECT_LINK).0, DROPEFFECT_LINK);
        assert_eq!(drag(&one(), DROPEFFECT_MOVE), (DROPEFFECT_NONE, vec![]));
    }

    #[test]
    fn leaving_ends_the_drag() {
        let obj = data_object(&[(CF_UNICODETEXT.0, utf16("https://a.com\0"))]);
        let log = Rc::new(RefCell::new(Vec::new()));
        let sink = log.clone();
        let target: IDropTarget = Target {
            hwnd: HWND::default(),
            send: Rc::new(move |d| sink.borrow_mut().push(d)),
            effect: Cell::new(DROPEFFECT_NONE),
        }
        .into();
        let mut e = DROPEFFECT_COPY;
        unsafe {
            target.DragEnter(&obj, MODIFIERKEYS_FLAGS(0), POINTL::default(), &mut e).unwrap();
            target.DragLeave().unwrap();
            target.DragLeave().unwrap();
        }
        assert_eq!(log.borrow().iter().filter(|d| **d == Drag::Leave).count(), 1);
        assert_eq!(
            serde_json::to_string(&Drag::Drop {
                position: Position { x: 1, y: 2 },
                paths: vec![],
                link: link("https://a.com", "제목"),
            })
            .unwrap(),
            r#"{"type":"drop","position":{"x":1,"y":2},"paths":[],"link":{"url":"https://a.com","title":"제목"}}"#
        );
    }
}
