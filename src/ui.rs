//! UI state is confined to the message thread. Release RefCell borrows before Win32 callbacks.
use crate::{
    scan,
    stats::{number, Snapshot, Usage},
};
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    fs,
    mem::{size_of, zeroed},
    ptr::{null, null_mut},
    sync::mpsc,
    thread,
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Dwm::*, Gdi::*},
    System::{LibraryLoader::GetModuleHandleW, Registry::*, Threading::*},
    UI::{
        Controls::MARGINS, HiDpi::*, Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*,
    },
};
mod paint;
mod startup;
mod watch;
const TRAY: u32 = WM_APP + 1;
const UPDATE: u32 = WM_APP + 2;
const SHOW: u32 = WM_APP + 3;
const CARD: (i32, i32) = (320, 222);
const PANEL: (i32, i32) = (514, 438);
const ROWS: usize = 7;
const CLASS: &str = "TokenTide.Widget.1";
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
fn px(n: i32, dpi: i32) -> i32 {
    (n * dpi + 48) / 96
}

#[derive(Default, Serialize, Deserialize, Clone)]
#[serde(default)]
struct Pref {
    pos: Option<(i32, i32)>,
    bottom: bool,
    pass: bool,
    theme: u8,
    acrylic: bool,
    card_background: bool,
    light_ink: bool,
    opacity: u8,
}
impl Pref {
    fn wallpaper(&self) -> bool {
        !self.acrylic && !self.card_background
    }

    fn save(&self) {
        let dir = scan::app_dir();
        let _ = fs::create_dir_all(&dir);
        if let Ok(v) = serde_json::to_vec(self) {
            let _ = fs::write(dir.join("window.json"), v);
        }
    }
    fn dark(&self) -> bool {
        if self.opacity == 0 {
            return true;
        } // pre-transparency preferences
        if self.theme != 0 {
            return self.theme == 2;
        }
        let mut light = 1u32;
        let mut n = 4;
        unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize").as_ptr(),
                wide("AppsUseLightTheme").as_ptr(),
                RRF_RT_REG_DWORD,
                null_mut(),
                (&mut light as *mut u32).cast(),
                &mut n,
            );
        }
        light == 0
    }
}

#[derive(Default)]
struct State {
    pref: Pref,
    dpi: i32,
    dark: bool,
    glass: bool,
    layered: bool,
    open: bool,
    tab: usize,
    period: usize,
    scroll: usize,
    data: Snapshot,
    drag: Option<(i32, i32, i32, i32)>,
    moved: bool,
    icon: HICON,
    tray_msg: u32,
    kick: HANDLE,
    receiver: Option<mpsc::Receiver<Option<Snapshot>>>,
}

impl State {
    fn items(&self) -> Vec<(String, Usage, &'static str)> {
        let s = &self.data;
        match self.tab {
            0 => ["今日", "本月", "历史总计"]
                .into_iter()
                .zip(s.totals)
                .map(|(k, u)| (k.into(), u, ""))
                .collect(),
            1 => s
                .daily
                .iter()
                .rev()
                .map(|(&d, &u)| {
                    (
                        format!("{}-{:02}-{:02}", d / 10000, d / 100 % 100, d % 100),
                        u,
                        "",
                    )
                })
                .collect(),
            2 | 3 => {
                let mut rows: Vec<_> = if self.tab == 2 {
                    s.agents[self.period]
                        .iter()
                        .map(|(name, u)| (name.clone(), *u, ""))
                        .collect()
                } else {
                    s.models[self.period]
                        .iter()
                        .map(|((name, a), u)| (name.clone(), *u, crate::stats::AGENTS[*a]))
                        .collect()
                };
                rows.sort_by_key(|r| std::cmp::Reverse(r.1.total));
                rows
            }
            _ => vec![],
        }
    }
    fn page(&mut self, delta: isize) {
        self.scroll = self
            .scroll
            .saturating_add_signed(delta)
            .min(self.items().len().saturating_sub(ROWS))
    }
}

thread_local! {static STATE:RefCell<State>=RefCell::new(State::default());}
fn state<T>(f: impl FnOnce(&mut State) -> T) -> T {
    STATE.with(|s| f(&mut s.borrow_mut()))
}

unsafe fn effect(hwnd: HWND) {
    let pref = state(|s| s.pref.clone());
    let dark = pref.dark();
    let attr =
        |id: u32, value: i32| DwmSetWindowAttribute(hwnd, id, (&value as *const i32).cast(), 4);
    // DWM otherwise paints a rectangular shadow around even a fully clear DIB.
    let request = pref.acrylic && !pref.pass;
    attr(
        DWMWA_NCRENDERING_POLICY as u32,
        if request {
            DWMNCRP_USEWINDOWSTYLE
        } else {
            DWMNCRP_DISABLED
        },
    );
    attr(
        DWMWA_WINDOW_CORNER_PREFERENCE as u32,
        if request {
            DWMWCP_ROUND
        } else {
            DWMWCP_DONOTROUND
        },
    );
    // A system outline would reveal the bounds of the transparent window.
    attr(DWMWA_BORDER_COLOR as u32, -2); // DWMWA_COLOR_NONE
    attr(DWMWA_USE_IMMERSIVE_DARK_MODE as u32, dark as i32);
    let base = WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
    if request {
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, base as isize);
    }
    let glass = request
        && attr(DWMWA_SYSTEMBACKDROP_TYPE as u32, DWMSBT_TRANSIENTWINDOW) >= 0
        && DwmExtendFrameIntoClientArea(
            hwnd,
            &MARGINS {
                cxLeftWidth: -1,
                ..zeroed()
            },
        ) >= 0;
    if !glass {
        attr(DWMWA_SYSTEMBACKDROP_TYPE as u32, DWMSBT_NONE);
        if request || state(|s| s.glass) {
            DwmExtendFrameIntoClientArea(hwnd, &MARGINS::default());
            attr(DWMWA_NCRENDERING_POLICY as u32, DWMNCRP_DISABLED);
            attr(DWMWA_WINDOW_CORNER_PREFERENCE as u32, DWMWCP_DONOTROUND);
        }
        let style = base | WS_EX_LAYERED | if pref.pass { WS_EX_TRANSPARENT } else { 0 };
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style as isize);
    }
    state(|s| {
        s.dark = dark;
        s.glass = glass;
        s.layered = !glass;
    });
    SetWindowPos(
        hwnd,
        if pref.bottom {
            HWND_BOTTOM
        } else {
            HWND_TOPMOST
        },
        0,
        0,
        0,
        0,
        SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
    );
    InvalidateRect(hwnd, null(), 0);
}

unsafe fn place(hwnd: HWND) {
    let (position, dpi, (width, height)) =
        state(|s| (s.pref.pos, s.dpi, if s.open { PANEL } else { CARD }));
    let (w, h) = (px(width, dpi), px(height, dpi));
    let (x, y) = position.unwrap_or((0, 0));
    let monitor = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..zeroed()
    };
    GetMonitorInfoW(monitor, &mut info);
    let a = info.rcWork;
    let (x, y) = position.unwrap_or((a.right - w - px(26, dpi), a.top + px(40, dpi)));
    let x = x.clamp(a.left, (a.right - w).max(a.left));
    let y = y.clamp(a.top, (a.bottom - h).max(a.top));
    if !state(|s| s.open) {
        state(|s| s.pref.pos = Some((x, y)));
    }
    SetWindowPos(hwnd, null_mut(), x, y, w, h, SWP_NOACTIVATE | SWP_NOZORDER);
    InvalidateRect(hwnd, null(), 0);
}

unsafe fn tray(hwnd: HWND, op: u32) {
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_TIP | NIF_MESSAGE,
        uCallbackMessage: TRAY,
        hIcon: state(|s| s.icon),
        ..zeroed()
    };
    let tip = wide(&state(|s| {
        format!(
            "Token Tide  ·  今日 {} Tokens\n单击显示或隐藏，右击设置",
            number(s.data.totals[0].total)
        )
    }));
    data.szTip[..tip.len()].copy_from_slice(&tip);
    if Shell_NotifyIconW(op, &data) == 0 && op == NIM_ADD && state(|s| s.pref.pass) {
        state(|s| s.pref.pass = false);
        effect(hwnd);
    }
}

unsafe fn menu(hwnd: HWND) {
    let m = CreatePopupMenu();
    let p = state(|s| s.pref.clone());
    let item = |id: usize, label: &str, checked: bool| {
        AppendMenuW(
            m,
            if checked { MF_CHECKED } else { MF_STRING },
            id,
            wide(label).as_ptr(),
        );
    };
    let line = || {
        AppendMenuW(m, MF_SEPARATOR, 0, null());
    };
    item(
        1,
        if IsWindowVisible(hwnd) != 0 {
            "隐藏卡片"
        } else {
            "显示卡片"
        },
        false,
    );
    item(
        2,
        if state(|s| s.open) {
            "收起明细"
        } else {
            "用量明细"
        },
        false,
    );
    item(3, "立即刷新", false);
    match startup::enabled() {
        Ok(on) => item(17, "开机自启", on),
        Err(_) => item(17, "开机自启（检查设置）", false),
    }
    line();
    item(4, "始终置顶", !p.bottom);
    item(5, "置底显示", p.bottom);
    item(6, "鼠标穿透（托盘可关闭）", p.pass);
    line();
    item(7, "卡片与明细 · 跟随系统", p.theme == 0);
    item(8, "卡片与明细 · 浅色", p.theme == 1);
    item(9, "卡片与明细 · 深色", p.theme == 2);
    line();
    item(
        16,
        "壁纸文字 · 深字（浅色壁纸）",
        p.wallpaper() && !p.light_ink,
    );
    item(
        18,
        "壁纸文字 · 亮字（深色壁纸）",
        p.wallpaper() && p.light_ink,
    );
    let tinted = p.card_background && !p.acrylic;
    item(12, "背景不透明度 65%", p.opacity == 65 && tinted);
    item(13, "背景不透明度 80%", p.opacity == 80 && tinted);
    item(14, "背景不透明度 95%", p.opacity == 95 && tinted);
    item(15, "系统亚克力", p.acrylic);
    line();
    item(10, "重置位置", false);
    item(11, "退出 Token Tide", false);
    let mut pt = POINT::default();
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);
    let id = TrackPopupMenu(
        m,
        TPM_RETURNCMD | TPM_RIGHTBUTTON,
        pt.x,
        pt.y,
        0,
        hwnd,
        null(),
    );
    DestroyMenu(m);
    PostMessageW(hwnd, WM_NULL, 0, 0);
    if id > 0 {
        command(hwnd, id as usize)
    }
}

unsafe fn command(hwnd: HWND, id: usize) {
    match id {
        1 => {
            ShowWindow(
                hwnd,
                if IsWindowVisible(hwnd) != 0 {
                    SW_HIDE
                } else {
                    SW_SHOWNOACTIVATE
                },
            );
        }
        2 => {
            state(|s| {
                s.open = !s.open;
                s.scroll = 0;
            });
            place(hwnd);
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        3 => {
            SetEvent(state(|s| s.kick));
        }
        17 => {
            if let Err(e) = startup::toggle() {
                MessageBoxW(
                    hwnd,
                    wide(&format!("无法更改开机自启：{e}")).as_ptr(),
                    wide("Token Tide").as_ptr(),
                    MB_OK | MB_ICONWARNING,
                );
            }
        }
        4..=10 | 12..=16 | 18 => {
            state(|s| {
                let p = &mut s.pref;
                match id {
                    4 | 5 => p.bottom = id == 5,
                    6 => p.pass = !p.pass,
                    7..=9 => p.theme = (id - 7) as u8,
                    12..=14 => {
                        p.acrylic = false;
                        p.card_background = true;
                        p.opacity = [65, 80, 95][id - 12];
                    }
                    15 => p.acrylic = true,
                    16 | 18 => {
                        p.light_ink = id == 18;
                        p.acrylic = false;
                        p.card_background = false;
                    }
                    _ => p.pos = None,
                }
                p.save();
            });
            effect(hwnd);
            if id == 10 {
                place(hwnd);
                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
        }
        11 => {
            DestroyWindow(hwnd);
        }
        _ => {}
    }
}

unsafe fn clicked(hwnd: HWND, x: i32, y: i32) {
    if !state(|s| s.open) {
        if x >= 276 && y < 46 {
            menu(hwnd)
        } else {
            command(hwnd, 2)
        }
    } else if y < 52 && x >= 444 {
        command(hwnd, 2)
    } else if (158..382).contains(&y) && state(|s| s.tab == 3) {
        let row = state(|s| {
            s.items()
                .into_iter()
                .nth(s.scroll + ((y - 158) / 32) as usize)
                .map(|(name, u, a)| (name, u, a, s.period))
        });
        if let Some((name, u, a, i)) = row {
            let text = format!(
                "模型：{name}\n所属 Agent：{a}\n\nToken 用量：{}\n命中 Token：{}\n缓存命中率：{}",
                number(u.total),
                u.cached(),
                u.rate()
            );
            let title = format!("模型详情 · {}", ["今日", "本月", "历史"][i]);
            MessageBoxW(
                hwnd,
                wide(&text).as_ptr(),
                wide(&title).as_ptr(),
                MB_OK | MB_SETFOREGROUND,
            );
        }
    } else {
        state(|s| {
            if (53..93).contains(&y) && (16..496).contains(&x) {
                s.tab = ((x - 16) / 96) as usize;
                s.scroll = 0;
            }
            if (96..133).contains(&y) && (312..495).contains(&x) && matches!(s.tab, 2 | 3) {
                s.period = ((x - 312) / 61) as usize;
                s.scroll = 0;
            }
            if y >= 391 && x > 392 {
                s.page(if x > 449 {
                    ROWS as isize
                } else {
                    -(ROWS as isize)
                });
            }
        });
        InvalidateRect(hwnd, null(), 0);
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => return 1,
        WM_PAINT => paint::draw(hwnd),
        WM_RBUTTONUP => menu(hwnd),
        WM_COMMAND => command(hwnd, w & 65535),
        WM_LBUTTONDOWN => {
            let mut pt = POINT::default();
            let mut r = RECT::default();
            GetCursorPos(&mut pt);
            GetWindowRect(hwnd, &mut r);
            state(|s| {
                s.drag = Some((pt.x, pt.y, r.left, r.top));
                s.moved = false;
            });
            SetCapture(hwnd);
        }
        WM_MOUSEMOVE if w & 1 != 0 => {
            if let Some((x, y, left, top)) = state(|s| s.drag) {
                let mut pt = POINT::default();
                GetCursorPos(&mut pt);
                let dx = pt.x - x;
                let dy = pt.y - y;
                if dx.abs() + dy.abs() > 4 || state(|s| s.moved) {
                    state(|s| {
                        s.moved = true;
                        s.pref.pos = Some((left + dx, top + dy));
                    });
                    SetWindowPos(
                        hwnd,
                        null_mut(),
                        left + dx,
                        top + dy,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
        }
        WM_CAPTURECHANGED => state(|s| s.drag = None),
        WM_LBUTTONUP => {
            let (active, moved, dpi) = state(|s| (s.drag.take().is_some(), s.moved, s.dpi.max(1)));
            ReleaseCapture();
            if active && moved {
                place(hwnd);
                state(|s| s.pref.save());
            } else if active {
                clicked(
                    hwnd,
                    l as i16 as i32 * 96 / dpi,
                    (l >> 16) as i16 as i32 * 96 / dpi,
                );
            }
        }
        WM_MOUSEWHEEL if state(|s| s.open) => {
            state(|s| s.page(if (w >> 16) as i16 > 0 { -2 } else { 2 }));
            InvalidateRect(hwnd, null(), 0);
        }
        WM_DPICHANGED => {
            state(|s| s.dpi = (w & 65535) as i32);
            place(hwnd);
        }
        WM_DISPLAYCHANGE => place(hwnd),
        WM_SETTINGCHANGE | WM_THEMECHANGED => effect(hwnd),
        WM_TIMECHANGE => command(hwnd, 3),
        WM_MOUSEACTIVATE => return MA_NOACTIVATE as isize,
        TRAY => match l as u32 {
            WM_LBUTTONUP => command(hwnd, 1),
            WM_RBUTTONUP | WM_CONTEXTMENU => menu(hwnd),
            _ => {}
        },
        SHOW => {
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            place(hwnd);
        }
        UPDATE => {
            state(|s| {
                let event = s.receiver.as_ref().and_then(|rx| rx.try_iter().last());
                match event {
                    Some(Some(data)) => {
                        s.data = data;
                        if s.open {
                            s.page(0)
                        }
                    }
                    Some(None) => s.data.volatile = true,
                    None => {}
                }
            });
            InvalidateRect(hwnd, null(), 0);
            tray(hwnd, NIM_MODIFY);
        }
        WM_DESTROY => {
            tray(hwnd, NIM_DELETE);
            DestroyIcon(state(|s| s.icon));
            PostQuitMessage(0);
        }
        _ if msg != 0 && msg == state(|s| s.tray_msg) => tray(hwnd, NIM_ADD),
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    0
}

pub fn run() {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let class = wide(CLASS);
        let lock = CreateMutexW(null(), 0, wide(r"Local\TokenTide.Widget").as_ptr());
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let other = FindWindowW(class.as_ptr(), null());
            if !other.is_null() {
                PostMessageW(other, SHOW, 0, 0);
            }
            return;
        }
        let instance = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            style: CS_DBLCLKS,
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            lpfnWndProc: Some(proc),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            ..zeroed()
        };
        if RegisterClassW(&wc) == 0 {
            return;
        }
        let mut pref = fs::read(scan::app_dir().join("window.json"))
            .ok()
            .and_then(|v| serde_json::from_slice::<Pref>(&v).ok())
            .unwrap_or_default();
        if pref.opacity == 0 {
            pref.theme = 2;
            pref.opacity = 80;
        }
        let (x, y) = pref.pos.unwrap_or((0, 0));
        let (tx, rx) = mpsc::channel();
        let event = CreateEventW(null(), 0, 0, null());
        let icon = paint::icon(instance);
        let tray_msg = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
        state(|s| {
            *s = State {
                pref,
                dpi: 96,
                icon,
                tray_msg,
                kick: event,
                receiver: Some(rx),
                period: 0,
                ..Default::default()
            }
        });
        let layered = state(|s| !s.pref.acrylic || s.pref.pass);
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | if layered { WS_EX_LAYERED } else { 0 },
            class.as_ptr(),
            wide("Token Tide").as_ptr(),
            WS_POPUP,
            x,
            y,
            CARD.0,
            CARD.1,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if hwnd.is_null() {
            return;
        }
        let dpi = GetDpiForWindow(hwnd).max(96);
        state(|s| s.dpi = dpi as i32);
        place(hwnd);
        effect(hwnd);
        tray(hwnd, NIM_ADD);
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let window = hwnd as usize;
        let kick = event as usize;
        thread::spawn(move || watch::run(window, kick, tx));
        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        CloseHandle(lock);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::{Agent, Entry};

    #[test]
    fn layered_window_and_model_tabs() {
        unsafe {
            // Use a separate hidden window: no tray, preferences, worker or live log access.
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                wide("STATIC").as_ptr(),
                null(),
                WS_POPUP,
                0,
                0,
                CARD.0,
                CARD.1,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            assert!(!hwnd.is_null());
            state(|s| {
                s.pref = serde_json::from_str(r#"{"opacity":80,"theme":2}"#).unwrap();
                assert!(s.pref.wallpaper());
                assert!(!s.pref.light_ink);
                s.dpi = 96;
                for (agent, day) in [(Agent::Dsh, 20260102), (Agent::Codex, 20260101)] {
                    s.data.include(
                        20260102,
                        agent,
                        &Entry {
                            day,
                            model: "Shared".into(),
                            usage: Usage::new(17, Some(15), Some(9)).unwrap(),
                        },
                    );
                }
            });
            effect(hwnd);
            paint::draw(hwnd);
            assert!(state(|s| s.layered));
            paint::FRAME.with(|frame| {
                let pixels = frame.borrow();
                assert_eq!(pixels.len(), (CARD.0 * CARD.1) as usize);
                let w = CARD.0 as usize;
                assert!(pixels
                    .chunks_exact(w)
                    .all(|line| line[0] == 0 && line[w - 1] == 0));
                assert!(pixels[..w]
                    .iter()
                    .chain(&pixels[pixels.len() - w..])
                    .all(|&v| v == 0));
                assert!(pixels.iter().filter(|p| **p >> 24 <= 1).count() > pixels.len() / 2);
                assert!(pixels.iter().any(|&v| (2..180).contains(&(v >> 24))));
                assert!(pixels.contains(&0xff001c46));
                assert!(pixels.contains(&0xff000e23));
            });
            state(|s| s.pref.light_ink = true);
            paint::draw(hwnd);
            paint::FRAME.with(|frame| assert!(frame.borrow().contains(&0xffedf5ff)));
            state(|s| {
                s.pref.light_ink = false;
                s.pref.card_background = true;
            });
            paint::draw(hwnd);
            paint::FRAME.with(|frame| {
                let pixels = frame.borrow();
                assert_eq!(pixels[0], 0);
                assert!(pixels.iter().filter(|p| **p >> 24 == 204).count() > pixels.len() / 2);
                assert!(pixels.contains(&0xff50d6ff));
            });
            state(|s| s.pref.card_background = false);
            for pass in [true, false] {
                state(|s| {
                    s.pref.pass = pass;
                    s.pref.bottom = pass;
                });
                effect(hwnd);
                let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
                assert_eq!(style & WS_EX_TRANSPARENT != 0, pass);
                assert_eq!(style & WS_EX_TOPMOST != 0, !pass);
                paint::draw(hwnd);
                paint::FRAME.with(|f| {
                    assert_eq!(
                        f.borrow()[110 * CARD.0 as usize + 18] >> 24,
                        u32::from(!pass)
                    )
                });
            }
            state(|s| s.open = true);
            place(hwnd);
            clicked(hwnd, 345, 70);
            clicked(hwnd, 335, 111);
            assert_eq!(state(|s| s.items().len()), 1);
            assert_eq!(state(|s| s.items()[0].2), "DSH");
            clicked(hwnd, 455, 111);
            assert_eq!(state(|s| s.items().len()), 2);
            paint::draw(hwnd);
            assert!(state(|s| s.layered));
            paint::FRAME.with(|f| {
                let pixels = f.borrow();
                assert_eq!(pixels.len(), (PANEL.0 * PANEL.1) as usize);
                assert_eq!(pixels[100 * PANEL.0 as usize + 12] >> 24, 238);
            });
            DestroyWindow(hwnd);
        }
    }
}
