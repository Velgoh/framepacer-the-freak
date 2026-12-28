use crate::ui::UiCommand;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, sync_channel};
use std::thread::JoinHandle;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT,
    POINT, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateMutexW, GetCurrentProcessId};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, ChangeWindowMessageFilterEx, CreateIcon, CreatePopupMenu, CreateWindowExW,
    DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, EnumWindows,
    FindWindowW, GWLP_USERDATA, GetCursorPos, GetMessageW, GetWindowLongPtrW, GetWindowTextW,
    GetWindowThreadProcessId, HICON, IDI_APPLICATION, IsIconic, LoadIconW, MF_SEPARATOR,
    MF_STRING, MSG, MSGFLT_ALLOW, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SW_HIDE, SW_RESTORE, SW_SHOW, SW_SHOWNOACTIVATE, SetForegroundWindow,
    SetWindowLongPtrW,
    ShowWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage,
    WM_APP, WM_CANCELMODE, WM_CLOSE, WM_COMMAND, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK,
    WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_EX_TOOLWINDOW, WS_OVERLAPPED,
};
use windows::core::{BOOL, PCWSTR};

pub const SINGLE_INSTANCE_MUTEX: &str = r"Local\FramePacerCompanionSingleInstanceMutex";
const TRAY_WINDOW_CLASS: &str = "FramePacerCompanionTrayClass";
const MAIN_WINDOW_TITLE: &str = "FramePacer Companion";

const WM_TRAYICON: u32 = WM_APP + 1;
const WM_RESTORE_WINDOW: u32 = WM_APP + 2;
const WM_TRAY_SHUTDOWN: u32 = WM_APP + 3;

const IDM_SHOW_HIDE: usize = 1001;
const IDM_TOGGLE_AUTO: usize = 1002;
const IDM_QUIT: usize = 1003;

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Holds the named mutex handle so only one Companion instance runs per desktop session.
pub struct SingleInstanceGuard {
    handle: HANDLE,
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

pub fn try_acquire_single_instance(name: &str) -> Option<SingleInstanceGuard> {
    let wide = to_wide(name);
    unsafe {
        let handle = CreateMutexW(None, false, PCWSTR(wide.as_ptr())).ok()?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(handle);
            return None;
        }
        Some(SingleInstanceGuard { handle })
    }
}

/// Finds the running Companion tray helper window, if present.
pub fn find_tray_window() -> Option<HWND> {
    let class_wide = to_wide(TRAY_WINDOW_CLASS);
    unsafe {
        FindWindowW(PCWSTR(class_wide.as_ptr()), PCWSTR::null())
            .ok()
            .filter(|hwnd| !hwnd.is_invalid())
    }
}

struct OwnWindowSearch<'a> {
    target_pid: u32,
    target_title: &'a str,
    found: Option<HWND>,
}

unsafe extern "system" fn enum_own_window_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = unsafe { &mut *(lparam.0 as *mut OwnWindowSearch<'_>) };
    let mut win_pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut win_pid));
    }
    if win_pid != state.target_pid {
        return BOOL(1);
    }
    let mut buf = [0u16; 128];
    let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if len > 0 && String::from_utf16_lossy(&buf[..len as usize]) == state.target_title {
        state.found = Some(hwnd);
        return BOOL(0);
    }
    BOOL(1)
}

/// Finds a window belonging to the current process with the exact title.
pub fn find_own_window_by_title(title: &str) -> Option<HWND> {
    let mut search = OwnWindowSearch {
        target_pid: unsafe { GetCurrentProcessId() },
        target_title: title,
        found: None,
    };
    unsafe {
        let _ = EnumWindows(
            Some(enum_own_window_cb),
            LPARAM((&mut search as *mut OwnWindowSearch<'_>) as isize),
        );
    }
    search.found
}

/// Asks an already-running Companion tray window to show and focus its main window.
pub fn notify_existing_instance() {
    if let Some(hwnd) = find_tray_window() {
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_RESTORE_WINDOW, WPARAM(0), LPARAM(0));
        }
    }
}

struct OwnedIcon(HICON, bool);

impl Drop for OwnedIcon {
    fn drop(&mut self) {
        if self.1 && !self.0.is_invalid() {
            unsafe {
                let _ = DestroyIcon(self.0);
            }
        }
    }
}

fn create_diamond_icon() -> Option<OwnedIcon> {
    const W: usize = 16;
    const H: usize = 16;
    let mut color_bgra = [0u8; W * H * 4];
    let and_mask = [0u8; (W / 8) * H];

    for y in 0..H {
        for x in 0..W {
            let idx = (y * W + x) * 4;
            let dx = (x as i32 - 7).abs().min((x as i32 - 8).abs());
            let dy = (y as i32 - 7).abs().min((y as i32 - 8).abs());
            let dist = dx + dy;

            let (b, g, r, a) = if dist == 5 || dist == 6 {
                // Crisp light-silver diamond outline
                (235, 225, 210, 255)
            } else if dist <= 1 {
                // Bright center dot
                (255, 255, 255, 255)
            } else if x == 0 || y == 0 || x == W - 1 || y == H - 1 {
                // Subtle slate border
                (64, 52, 44, 255)
            } else {
                // Dark NieR background
                (20, 14, 12, 255)
            };
            color_bgra[idx] = b;
            color_bgra[idx + 1] = g;
            color_bgra[idx + 2] = r;
            color_bgra[idx + 3] = a;
        }
    }

    unsafe {
        if let Ok(icon) = CreateIcon(None, W as i32, H as i32, 1, 32, and_mask.as_ptr(), color_bgra.as_ptr())
            && !icon.is_invalid()
        {
            return Some(OwnedIcon(icon, true));
        }
        LoadIconW(None, IDI_APPLICATION)
            .ok()
            .filter(|h| !h.is_invalid())
            .map(|h| OwnedIcon(h, false))
    }
}

struct TrayState {
    ctx: egui::Context,
    cmd_tx: Sender<UiCommand>,
    allow_exit: Arc<AtomicBool>,
    is_hidden: Arc<AtomicBool>,
    notify_icon: NOTIFYICONDATAW,
    icon_added: bool,
    taskbar_created_msg: u32,
}

impl TrayState {
    fn show_window(&self) {
        self.is_hidden.store(false, Ordering::Relaxed);
        if let Some(main_hwnd) = find_own_window_by_title(MAIN_WINDOW_TITLE) {
            unsafe {
                let cmd = if IsIconic(main_hwnd).as_bool() {
                    SW_RESTORE
                } else {
                    SW_SHOW
                };
                let _ = ShowWindow(main_hwnd, cmd);
                let _ = SetForegroundWindow(main_hwnd);
            }
        }
        self.ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        self.ctx
            .send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        self.ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        self.ctx.request_repaint();
    }

    fn hide_window(&self) {
        self.is_hidden.store(true, Ordering::Relaxed);
        self.ctx
            .send_viewport_cmd(egui::ViewportCommand::Visible(false));
        self.ctx.request_repaint();
        if let Some(main_hwnd) = find_own_window_by_title(MAIN_WINDOW_TITLE) {
            unsafe {
                let _ = ShowWindow(main_hwnd, SW_HIDE);
            }
        }
    }

    fn show_context_menu(&self, hwnd: HWND) {
        unsafe {
            let Ok(menu) = CreatePopupMenu() else {
                return;
            };
            let show_label = if self.is_hidden.load(Ordering::Relaxed) {
                to_wide("Show Window")
            } else {
                to_wide("Hide to Tray")
            };
            let toggle_label = to_wide("Toggle Auto");
            let quit_label = to_wide("Quit");

            let _ = AppendMenuW(menu, MF_STRING, IDM_SHOW_HIDE, PCWSTR(show_label.as_ptr()));
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                IDM_TOGGLE_AUTO,
                PCWSTR(toggle_label.as_ptr()),
            );
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING, IDM_QUIT, PCWSTR(quit_label.as_ptr()));

            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = SetForegroundWindow(hwnd);
            let _ = TrackPopupMenu(
                menu,
                TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
                pt.x,
                pt.y,
                None,
                hwnd,
                None,
            );
            let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);
        }
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrayState };
    if state_ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let state = unsafe { &mut *state_ptr };

    if msg != 0 && msg == state.taskbar_created_msg {
        unsafe {
            state.icon_added = Shell_NotifyIconW(NIM_ADD, &state.notify_icon).as_bool();
        }
        return LRESULT(0);
    }

    match msg {
        WM_TRAYICON => {
            let event = (lparam.0 as u32) & 0xFFFF;
            match event {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => state.show_window(),
                WM_RBUTTONUP | WM_CONTEXTMENU => state.show_context_menu(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        WM_RESTORE_WINDOW => {
            state.show_window();
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd_id = wparam.0 & 0xFFFF;
            match cmd_id {
                IDM_SHOW_HIDE => {
                    if state.is_hidden.load(Ordering::Relaxed) {
                        state.show_window();
                    } else {
                        state.hide_window();
                    }
                }
                IDM_TOGGLE_AUTO => {
                    let _ = state.cmd_tx.send(UiCommand::ToggleAuto);
                }
                IDM_QUIT => {
                    state.allow_exit.store(true, Ordering::Relaxed);
                    state.is_hidden.store(false, Ordering::Relaxed);
                    state.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    state.ctx.request_repaint();
                    if let Some(main_hwnd) = find_own_window_by_title(MAIN_WINDOW_TITLE) {
                        unsafe {
                            let _ = ShowWindow(main_hwnd, SW_SHOWNOACTIVATE);
                            let _ = PostMessageW(Some(main_hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                        }
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_TRAY_SHUTDOWN => {
            if state.icon_added {
                unsafe {
                    let _ = Shell_NotifyIconW(NIM_DELETE, &state.notify_icon);
                }
                state.icon_added = false;
            }
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            if state.icon_added {
                unsafe {
                    let _ = Shell_NotifyIconW(NIM_DELETE, &state.notify_icon);
                }
                state.icon_added = false;
            }
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(state_ptr));
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

pub struct TrayHandle {
    hwnd_raw: isize,
    thread: Option<JoinHandle<()>>,
}

impl TrayHandle {
    pub fn spawn(
        ctx: egui::Context,
        cmd_tx: Sender<UiCommand>,
        allow_exit: Arc<AtomicBool>,
        is_hidden: Arc<AtomicBool>,
    ) -> Option<Self> {
        let (tx, rx) = sync_channel::<Option<isize>>(1);
        let thread = std::thread::Builder::new()
            .name("tray-icon".to_string())
            .spawn(move || unsafe {
                let class_wide = to_wide(TRAY_WINDOW_CLASS);
                let title_wide = to_wide("FramePacer Companion Tray");
                let hmod = GetModuleHandleW(None).ok();
                let hinst = hmod.map(|m| HINSTANCE(m.0)).unwrap_or_default();

                let wc = WNDCLASSW {
                    lpfnWndProc: Some(tray_wnd_proc),
                    hInstance: hinst,
                    lpszClassName: PCWSTR(class_wide.as_ptr()),
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);

                let taskbar_created_msg =
                    RegisterWindowMessageW(PCWSTR(to_wide("TaskbarCreated").as_ptr()));

                // Use a hidden top-level tool window rather than HWND_MESSAGE so FindWindowW
                // works for single-instance restore, SetForegroundWindow behaves properly with
                // TrackPopupMenu, and Windows broadcasts TaskbarCreated on Explorer restarts.
                let Ok(hwnd) = CreateWindowExW(
                    WS_EX_TOOLWINDOW,
                    PCWSTR(class_wide.as_ptr()),
                    PCWSTR(title_wide.as_ptr()),
                    WS_OVERLAPPED,
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    Some(hinst),
                    None,
                ) else {
                    let _ = tx.send(None);
                    return;
                };

                if hwnd.is_invalid() {
                    let _ = tx.send(None);
                    return;
                }

                // Allow non-elevated secondary launches to send WM_RESTORE_WINDOW across UIPI.
                let _ = ChangeWindowMessageFilterEx(hwnd, WM_RESTORE_WINDOW, MSGFLT_ALLOW, None);

                let owned_icon = create_diamond_icon();
                let mut nid = NOTIFYICONDATAW {
                    cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: hwnd,
                    uID: 1,
                    uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
                    uCallbackMessage: WM_TRAYICON,
                    hIcon: owned_icon.as_ref().map(|i| i.0).unwrap_or_default(),
                    ..Default::default()
                };
                let tip = to_wide("FramePacer Companion");
                let copy_len = tip.len().min(nid.szTip.len());
                nid.szTip[..copy_len].copy_from_slice(&tip[..copy_len]);

                let icon_added = Shell_NotifyIconW(NIM_ADD, &nid).as_bool();
                let state = Box::new(TrayState {
                    ctx,
                    cmd_tx,
                    allow_exit,
                    is_hidden,
                    notify_icon: nid,
                    icon_added,
                    taskbar_created_msg,
                });
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);

                let _ = tx.send(Some(hwnd.0 as isize));

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                drop(owned_icon);
            })
            .ok()?;

        match rx.recv().ok().flatten() {
            Some(hwnd_raw) => Some(Self {
                hwnd_raw,
                thread: Some(thread),
            }),
            None => {
                let _ = thread.join();
                None
            }
        }
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        if self.hwnd_raw != 0 {
            let hwnd = HWND(self.hwnd_raw as *mut core::ffi::c_void);
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CANCELMODE, WPARAM(0), LPARAM(0));
                let _ = PostMessageW(Some(hwnd), WM_TRAY_SHUTDOWN, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_single_instance_mutex_blocks_second_and_releases_on_drop() {
        let name = format!(r"Local\TestFPCMutex_{}", std::process::id());
        let guard = try_acquire_single_instance(&name).expect("First mutex acquire should succeed");
        assert!(
            try_acquire_single_instance(&name).is_none(),
            "Second acquire must be blocked while guard is held"
        );
        drop(guard);
        let reacquired =
            try_acquire_single_instance(&name).expect("Mutex must be acquirable after drop");
        drop(reacquired);
    }

    #[test]
    fn test_create_diamond_icon_succeeds() {
        let icon = create_diamond_icon().expect("Should create 16x16 tray icon");
        assert!(!icon.0.is_invalid());
        drop(icon);
    }

    #[test]
    fn test_tray_window_discoverable_and_restores_hidden_state() {
        let ctx = egui::Context::default();
        let (tx, _rx) = std::sync::mpsc::channel();
        let allow_exit = Arc::new(AtomicBool::new(false));
        let is_hidden = Arc::new(AtomicBool::new(true));

        let tray = TrayHandle::spawn(ctx, tx, allow_exit, is_hidden.clone())
            .expect("TrayHandle should spawn hidden top-level tool window");
        assert!(
            find_tray_window().is_some(),
            "FindWindowW must discover the tray helper window"
        );
        assert!(
            find_own_window_by_title("FramePacer Companion Tray").is_some(),
            "find_own_window_by_title must locate our tray helper window"
        );

        notify_existing_instance();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while is_hidden.load(Ordering::Relaxed) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            !is_hidden.load(Ordering::Relaxed),
            "notify_existing_instance() must deliver WM_RESTORE_WINDOW and clear is_hidden"
        );

        drop(tray);
    }
}
