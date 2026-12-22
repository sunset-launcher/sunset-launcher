//! Cross-platform system tray controller built purely with `std` and OS APIs (zero extra crates):
//! - Windows: native Win32 `Shell_NotifyIconW` + popup menu.
//! - Linux: pure-Rust D-Bus `org.kde.StatusNotifierItem` + `com.canonical.dbusmenu`.
//! - macOS / other: graceful no-op fallback (window stays in Dock/taskbar).

use crate::models::WorkerEvent;
use eframe::egui;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;

/// Returns whether this platform provides a native background system tray icon.
pub fn is_native_tray_supported() -> bool {
    cfg!(any(target_os = "windows", target_os = "linux"))
}

pub struct TrayController {
    stop_flag: Arc<AtomicBool>,
    #[cfg(target_os = "windows")]
    hwnd_raw: Arc<std::sync::atomic::AtomicIsize>,
}

impl TrayController {
    pub fn spawn(
        ctx: egui::Context,
        tx: Sender<WorkerEvent>,
        icon_path: PathBuf,
        open_label: String,
        quit_label: String,
    ) -> Self {
        let stop_flag = Arc::new(AtomicBool::new(false));
        #[cfg(target_os = "windows")]
        let hwnd_raw = Arc::new(std::sync::atomic::AtomicIsize::new(0));

        #[cfg(target_os = "windows")]
        {
            let stop_c = Arc::clone(&stop_flag);
            let hwnd_c = Arc::clone(&hwnd_raw);
            std::thread::spawn(move || {
                windows_tray::run(ctx, tx, icon_path, open_label, quit_label, stop_c, hwnd_c);
            });
            Self {
                stop_flag,
                hwnd_raw,
            }
        }

        #[cfg(target_os = "linux")]
        {
            let stop_c = Arc::clone(&stop_flag);
            std::thread::spawn(move || {
                linux_tray::run(ctx, tx, icon_path, open_label, quit_label, stop_c);
            });
            Self { stop_flag }
        }

        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        {
            let _ = (ctx, tx, icon_path, open_label, quit_label);
            Self { stop_flag }
        }
    }

    pub fn shutdown(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        #[cfg(target_os = "windows")]
        {
            let raw = self.hwnd_raw.load(Ordering::SeqCst);
            if raw != 0 {
                windows_tray::post_close(raw);
            }
        }
    }
}

impl Drop for TrayController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
fn trigger_show_window(ctx: &egui::Context, tx: &Sender<WorkerEvent>) {
    let _ = tx.send(WorkerEvent::TrayShowWindow);
    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    ctx.request_repaint();
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
fn trigger_quit_app(ctx: &egui::Context, tx: &Sender<WorkerEvent>) {
    let _ = tx.send(WorkerEvent::TrayQuitApp);
    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    ctx.request_repaint();
}

// ---------------------------------------------------------------------------
// Windows Native Tray (`Shell_NotifyIconW`)
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
mod windows_tray {
    use super::{trigger_quit_app, trigger_show_window};
    use crate::models::WorkerEvent;
    use eframe::egui;
    use std::ffi::c_void;
    use std::path::PathBuf;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    use std::sync::mpsc::Sender;
    use std::sync::Arc;

    type Hwnd = *mut c_void;
    type Hinstance = *mut c_void;
    type Hicon = *mut c_void;
    type Hcursor = *mut c_void;
    type Hbrush = *mut c_void;
    type Hmenu = *mut c_void;
    type Lresult = isize;
    type Wparam = usize;
    type Lparam = isize;
    type Bool = i32;
    type WndProc = Option<unsafe extern "system" fn(Hwnd, u32, Wparam, Lparam) -> Lresult>;

    const WM_USER: u32 = 0x0400;
    const WM_TRAYICON: u32 = WM_USER + 42;
    const WM_CLOSE: u32 = 0x0010;
    const WM_DESTROY: u32 = 0x0002;
    const WM_NCDESTROY: u32 = 0x0082;
    const WM_COMMAND: u32 = 0x0111;
    const WM_LBUTTONUP: u32 = 0x0202;
    const WM_LBUTTONDBLCLK: u32 = 0x0203;
    const WM_RBUTTONUP: u32 = 0x0205;
    const WM_CONTEXTMENU: u32 = 0x007B;

    const NIM_ADD: u32 = 0x0000_0000;
    const NIM_DELETE: u32 = 0x0000_0002;
    const NIF_MESSAGE: u32 = 0x0000_0001;
    const NIF_ICON: u32 = 0x0000_0002;
    const NIF_TIP: u32 = 0x0000_0004;

    const IMAGE_ICON: u32 = 1;
    const LR_LOADFROMFILE: u32 = 0x0000_0010;
    const LR_DEFAULTSIZE: u32 = 0x0000_0040;
    const IDI_APPLICATION: usize = 32512;

    const MF_STRING: u32 = 0x0000_0000;
    const TPM_RIGHTBUTTON: u32 = 0x0002;
    const TPM_BOTTOMALIGN: u32 = 0x0020;

    const GWLP_USERDATA: i32 = -21;
    const CMD_OPEN: usize = 1001;
    const CMD_QUIT: usize = 1002;

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct Msg {
        hwnd: Hwnd,
        message: u32,
        w_param: Wparam,
        l_param: Lparam,
        time: u32,
        pt: Point,
        l_private: u32,
    }

    #[repr(C)]
    struct WndClassExW {
        cb_size: u32,
        style: u32,
        lpfn_wnd_proc: WndProc,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: Hinstance,
        h_icon: Hicon,
        h_cursor: Hcursor,
        hbr_background: Hbrush,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
        h_icon_sm: Hicon,
    }

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    #[repr(C)]
    struct NotifyIconDataW {
        cb_size: u32,
        hwnd: Hwnd,
        u_id: u32,
        u_flags: u32,
        u_callback_message: u32,
        h_icon: Hicon,
        sz_tip: [u16; 128],
        dw_state: u32,
        dw_state_mask: u32,
        sz_info: [u16; 256],
        u_timeout_or_version: u32,
        sz_info_title: [u16; 64],
        dw_info_flags: u32,
        guid_item: Guid,
        h_balloon_icon: Hicon,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(module_name: *const u16) -> Hinstance;
    }

    #[link(name = "user32")]
    extern "system" {
        fn RegisterClassExW(lpwcx: *const WndClassExW) -> u16;
        fn CreateWindowExW(
            dw_ex_style: u32,
            lp_class_name: *const u16,
            lp_window_name: *const u16,
            dw_style: u32,
            x: i32,
            y: i32,
            n_width: i32,
            n_height: i32,
            hwnd_parent: Hwnd,
            h_menu: Hmenu,
            h_instance: Hinstance,
            lp_param: *mut c_void,
        ) -> Hwnd;
        fn DefWindowProcW(hwnd: Hwnd, msg: u32, w_param: Wparam, l_param: Lparam) -> Lresult;
        fn DestroyWindow(hwnd: Hwnd) -> Bool;
        fn GetMessageW(lp_msg: *mut Msg, hwnd: Hwnd, min: u32, max: u32) -> Bool;
        fn TranslateMessage(lp_msg: *const Msg) -> Bool;
        fn DispatchMessageW(lp_msg: *const Msg) -> Lresult;
        fn PostQuitMessage(exit_code: i32);
        fn PostMessageW(hwnd: Hwnd, msg: u32, w_param: Wparam, l_param: Lparam) -> Bool;
        fn SetWindowLongPtrW(hwnd: Hwnd, index: i32, new_long: isize) -> isize;
        fn GetWindowLongPtrW(hwnd: Hwnd, index: i32) -> isize;
        fn LoadImageW(
            h_inst: Hinstance,
            name: *const u16,
            img_type: u32,
            cx: i32,
            cy: i32,
            fu_load: u32,
        ) -> *mut c_void;
        fn LoadIconW(h_instance: Hinstance, lp_icon_name: *const u16) -> Hicon;
        fn CreatePopupMenu() -> Hmenu;
        fn AppendMenuW(menu: Hmenu, flags: u32, new_item_id: usize, new_item: *const u16) -> Bool;
        fn TrackPopupMenu(
            menu: Hmenu,
            flags: u32,
            x: i32,
            y: i32,
            reserved: i32,
            hwnd: Hwnd,
            rect: *const c_void,
        ) -> Bool;
        fn DestroyMenu(menu: Hmenu) -> Bool;
        fn SetForegroundWindow(hwnd: Hwnd) -> Bool;
        fn GetCursorPos(point: *mut Point) -> Bool;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn Shell_NotifyIconW(dw_message: u32, lp_data: *mut NotifyIconDataW) -> Bool;
    }

    struct TrayState {
        ctx: egui::Context,
        tx: Sender<WorkerEvent>,
        open_label: String,
        quit_label: String,
    }

    fn wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn post_close(hwnd_raw: isize) {
        let hwnd = hwnd_raw as Hwnd;
        if !hwnd.is_null() {
            unsafe {
                let _ = PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        }
    }

    unsafe fn show_menu(hwnd: Hwnd, state: &TrayState) {
        let menu = unsafe { CreatePopupMenu() };
        if menu.is_null() {
            return;
        }
        let open_w = wide_nul(&state.open_label);
        let quit_w = wide_nul(&state.quit_label);
        unsafe {
            let _ = AppendMenuW(menu, MF_STRING, CMD_OPEN, open_w.as_ptr());
            let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT, quit_w.as_ptr());
            let mut pt = Point { x: 0, y: 0 };
            let _ = GetCursorPos(&mut pt);
            let _ = SetForegroundWindow(hwnd);
            let _ = TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
                pt.x,
                pt.y,
                0,
                hwnd,
                ptr::null(),
            );
            let _ = DestroyMenu(menu);
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: Hwnd,
        msg: u32,
        w_param: Wparam,
        l_param: Lparam,
    ) -> Lresult {
        match msg {
            WM_TRAYICON => {
                let ev = (l_param & 0xFFFF) as u32;
                let ptr_raw = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
                if ptr_raw != 0 {
                    let state = unsafe { &*(ptr_raw as *const TrayState) };
                    if ev == WM_LBUTTONUP || ev == WM_LBUTTONDBLCLK {
                        trigger_show_window(&state.ctx, &state.tx);
                    } else if ev == WM_RBUTTONUP || ev == WM_CONTEXTMENU {
                        unsafe {
                            show_menu(hwnd, state);
                        }
                    }
                }
                0
            }
            WM_COMMAND => {
                let id = w_param & 0xFFFF;
                let ptr_raw = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
                if ptr_raw != 0 {
                    let state = unsafe { &*(ptr_raw as *const TrayState) };
                    if id == CMD_OPEN {
                        trigger_show_window(&state.ctx, &state.tx);
                    } else if id == CMD_QUIT {
                        trigger_quit_app(&state.ctx, &state.tx);
                    }
                }
                0
            }
            WM_CLOSE => {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                0
            }
            WM_DESTROY => {
                unsafe {
                    PostQuitMessage(0);
                }
                0
            }
            WM_NCDESTROY => {
                let ptr_raw = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) };
                if ptr_raw != 0 {
                    unsafe {
                        drop(Box::from_raw(ptr_raw as *mut TrayState));
                    }
                }
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) },
        }
    }

    pub fn run(
        ctx: egui::Context,
        tx: Sender<WorkerEvent>,
        icon_path: PathBuf,
        open_label: String,
        quit_label: String,
        stop_flag: Arc<AtomicBool>,
        hwnd_out: Arc<AtomicIsize>,
    ) {
        if stop_flag.load(Ordering::SeqCst) {
            return;
        }
        let h_inst = unsafe { GetModuleHandleW(ptr::null()) };
        let class_name = wide_nul("SunsetLauncherTrayClass");
        let wc = WndClassExW {
            cb_size: std::mem::size_of::<WndClassExW>() as u32,
            style: 0,
            lpfn_wnd_proc: Some(wnd_proc),
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance: h_inst,
            h_icon: ptr::null_mut(),
            h_cursor: ptr::null_mut(),
            hbr_background: ptr::null_mut(),
            lpsz_menu_name: ptr::null(),
            lpsz_class_name: class_name.as_ptr(),
            h_icon_sm: ptr::null_mut(),
        };
        unsafe {
            let _ = RegisterClassExW(&wc);
        }
        let title_w = wide_nul("Sunset Launcher Tray");
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                title_w.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                h_inst,
                ptr::null_mut(),
            )
        };
        if hwnd.is_null() {
            return;
        }

        let state_ptr = Box::into_raw(Box::new(TrayState {
            ctx,
            tx,
            open_label,
            quit_label,
        }));
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
        }
        hwnd_out.store(hwnd as isize, Ordering::SeqCst);

        let icon_handle: Hicon = if icon_path.is_file() {
            let ico_w = wide_nul(&icon_path.to_string_lossy());
            let loaded = unsafe {
                LoadImageW(
                    ptr::null_mut(),
                    ico_w.as_ptr(),
                    IMAGE_ICON,
                    0,
                    0,
                    LR_LOADFROMFILE | LR_DEFAULTSIZE,
                )
            };
            if !loaded.is_null() {
                loaded
            } else {
                unsafe { LoadIconW(ptr::null_mut(), IDI_APPLICATION as *const u16) }
            }
        } else {
            unsafe { LoadIconW(ptr::null_mut(), IDI_APPLICATION as *const u16) }
        };

        let mut nid = NotifyIconDataW {
            cb_size: std::mem::size_of::<NotifyIconDataW>() as u32,
            hwnd,
            u_id: 1,
            u_flags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            u_callback_message: WM_TRAYICON,
            h_icon: icon_handle,
            sz_tip: [0u16; 128],
            dw_state: 0,
            dw_state_mask: 0,
            sz_info: [0u16; 256],
            u_timeout_or_version: 0,
            sz_info_title: [0u16; 64],
            dw_info_flags: 0,
            guid_item: Guid {
                data1: 0,
                data2: 0,
                data3: 0,
                data4: [0u8; 8],
            },
            h_balloon_icon: ptr::null_mut(),
        };
        let tip = "Sunset Launcher".encode_utf16().collect::<Vec<u16>>();
        let copy_len = tip.len().min(127);
        nid.sz_tip[..copy_len].copy_from_slice(&tip[..copy_len]);

        unsafe {
            let _ = Shell_NotifyIconW(NIM_ADD, &mut nid);
        }

        if stop_flag.load(Ordering::SeqCst) {
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &mut nid);
                let _ = DestroyWindow(hwnd);
            }
            hwnd_out.store(0, Ordering::SeqCst);
            return;
        }

        let mut msg = Msg {
            hwnd: ptr::null_mut(),
            message: 0,
            w_param: 0,
            l_param: 0,
            time: 0,
            pt: Point { x: 0, y: 0 },
            l_private: 0,
        };
        while unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) } > 0 {
            unsafe {
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            }
        }

        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &mut nid);
        }
        hwnd_out.store(0, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------------------
// Linux Pure-Rust D-Bus StatusNotifierItem + com.canonical.dbusmenu
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod linux_tray {
    use super::{trigger_quit_app, trigger_show_window};
    use crate::models::WorkerEvent;
    use eframe::egui;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::Sender;
    use std::sync::Arc;
    use std::time::Duration;

    const MSG_METHOD_CALL: u8 = 1;
    const MSG_METHOD_RETURN: u8 = 2;
    const MSG_ERROR: u8 = 3;

    const HDR_PATH: u8 = 1;
    const HDR_INTERFACE: u8 = 2;
    const HDR_MEMBER: u8 = 3;
    const HDR_ERROR_NAME: u8 = 4;
    const HDR_REPLY_SERIAL: u8 = 5;
    const HDR_DESTINATION: u8 = 6;
    const HDR_SENDER: u8 = 7;
    const HDR_SIGNATURE: u8 = 8;

    fn align_buf(buf: &mut Vec<u8>, align: usize) {
        let rem = buf.len() % align;
        if rem != 0 {
            buf.resize(buf.len() + (align - rem), 0);
        }
    }

    fn align_pos(pos: usize, align: usize) -> usize {
        let rem = pos % align;
        if rem == 0 {
            pos
        } else {
            pos + (align - rem)
        }
    }

    fn write_u32(buf: &mut Vec<u8>, v: u32) {
        align_buf(buf, 4);
        buf.extend_from_slice(&v.to_le_bytes());
    }

    fn write_i32(buf: &mut Vec<u8>, v: i32) {
        align_buf(buf, 4);
        buf.extend_from_slice(&v.to_le_bytes());
    }

    fn write_string(buf: &mut Vec<u8>, s: &str) {
        write_u32(buf, s.len() as u32);
        buf.extend_from_slice(s.as_bytes());
        buf.push(0);
    }

    fn write_sig(buf: &mut Vec<u8>, sig: &str) {
        buf.push(sig.len() as u8);
        buf.extend_from_slice(sig.as_bytes());
        buf.push(0);
    }

    fn write_header_field_str(buf: &mut Vec<u8>, code: u8, sig: &str, val: &str) {
        align_buf(buf, 8);
        buf.push(code);
        write_sig(buf, sig);
        write_string(buf, val);
    }

    fn write_header_field_u32(buf: &mut Vec<u8>, code: u8, val: u32) {
        align_buf(buf, 8);
        buf.push(code);
        write_sig(buf, "u");
        write_u32(buf, val);
    }

    fn build_dbus_message(
        msg_type: u8,
        serial: u32,
        headers: &[(u8, HeaderVal<'_>)],
        body_sig: &str,
        body: &[u8],
    ) -> Vec<u8> {
        let mut hfields = Vec::new();
        for (code, val) in headers {
            match val {
                HeaderVal::Str(sig, s) => write_header_field_str(&mut hfields, *code, sig, s),
                HeaderVal::U32(u) => write_header_field_u32(&mut hfields, *code, *u),
            }
        }
        if !body_sig.is_empty() {
            write_header_field_str(&mut hfields, HDR_SIGNATURE, "g", body_sig);
        }

        let mut msg = Vec::with_capacity(64 + hfields.len() + body.len());
        msg.push(b'l'); // Little-endian
        msg.push(msg_type);
        msg.push(0); // Flags
        msg.push(1); // Protocol version
        msg.extend_from_slice(&(body.len() as u32).to_le_bytes());
        msg.extend_from_slice(&serial.to_le_bytes());
        msg.extend_from_slice(&(hfields.len() as u32).to_le_bytes());
        msg.extend_from_slice(&hfields);
        align_buf(&mut msg, 8);
        msg.extend_from_slice(body);
        msg
    }

    enum HeaderVal<'a> {
        Str(&'a str, &'a str),
        U32(u32),
    }

    fn build_method_call(
        serial: u32,
        dest: &str,
        path: &str,
        iface: &str,
        member: &str,
        body_sig: &str,
        body: &[u8],
    ) -> Vec<u8> {
        build_dbus_message(
            MSG_METHOD_CALL,
            serial,
            &[
                (HDR_PATH, HeaderVal::Str("o", path)),
                (HDR_INTERFACE, HeaderVal::Str("s", iface)),
                (HDR_MEMBER, HeaderVal::Str("s", member)),
                (HDR_DESTINATION, HeaderVal::Str("s", dest)),
            ],
            body_sig,
            body,
        )
    }

    fn build_method_return(
        serial: u32,
        reply_serial: u32,
        dest: Option<&str>,
        body_sig: &str,
        body: &[u8],
    ) -> Vec<u8> {
        let mut headers = vec![(HDR_REPLY_SERIAL, HeaderVal::U32(reply_serial))];
        if let Some(d) = dest {
            headers.push((HDR_DESTINATION, HeaderVal::Str("s", d)));
        }
        build_dbus_message(MSG_METHOD_RETURN, serial, &headers, body_sig, body)
    }

    fn build_error_reply(
        serial: u32,
        reply_serial: u32,
        dest: Option<&str>,
        err_name: &str,
        msg_text: &str,
    ) -> Vec<u8> {
        let mut headers = vec![
            (HDR_ERROR_NAME, HeaderVal::Str("s", err_name)),
            (HDR_REPLY_SERIAL, HeaderVal::U32(reply_serial)),
        ];
        if let Some(d) = dest {
            headers.push((HDR_DESTINATION, HeaderVal::Str("s", d)));
        }
        let mut body = Vec::new();
        write_string(&mut body, msg_text);
        build_dbus_message(MSG_ERROR, serial, &headers, "s", &body)
    }

    fn read_u32(data: &[u8], pos: &mut usize) -> Option<u32> {
        *pos = align_pos(*pos, 4);
        let slice = data.get(*pos..*pos + 4)?;
        *pos += 4;
        Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }

    fn read_i32(data: &[u8], pos: &mut usize) -> Option<i32> {
        Some(read_u32(data, pos)? as i32)
    }

    fn read_string(data: &[u8], pos: &mut usize) -> Option<String> {
        let len = read_u32(data, pos)? as usize;
        let bytes = data.get(*pos..*pos + len)?;
        *pos += len + 1; // skip NUL
        Some(String::from_utf8_lossy(bytes).to_string())
    }

    fn read_sig(data: &[u8], pos: &mut usize) -> Option<String> {
        let len = *data.get(*pos)? as usize;
        *pos += 1;
        let bytes = data.get(*pos..*pos + len)?;
        *pos += len + 1;
        Some(String::from_utf8_lossy(bytes).to_string())
    }

    struct ParsedDbusMsg {
        msg_type: u8,
        serial: u32,
        path: Option<String>,
        iface: Option<String>,
        member: Option<String>,
        sender: Option<String>,
        body: Vec<u8>,
    }

    fn parse_dbus_header_and_read(
        stream: &mut UnixStream,
    ) -> Result<Option<ParsedDbusMsg>, String> {
        let mut fixed = [0u8; 16];
        match stream.read(&mut fixed[..1]) {
            Ok(0) => return Err("D-Bus EOF".to_string()),
            Ok(_) => {}
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                return Ok(None);
            }
            Err(e) => return Err(format!("D-Bus read error: {e}")),
        }
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let res = (|| -> Result<ParsedDbusMsg, String> {
            stream
                .read_exact(&mut fixed[1..])
                .map_err(|e| format!("D-Bus fixed header read error: {e}"))?;
            let big_endian = fixed[0] == b'B';
            let r_u32 = |b: &[u8]| -> u32 {
                if big_endian {
                    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
                } else {
                    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
                }
            };
            let msg_type = fixed[1];
            let body_len = r_u32(&fixed[4..8]) as usize;
            let serial = r_u32(&fixed[8..12]);
            let fields_len = r_u32(&fixed[12..16]) as usize;
            if body_len > 2 * 1024 * 1024 || fields_len > 256 * 1024 {
                return Err("D-Bus message too large".to_string());
            }
            let padded_fields = align_pos(16 + fields_len, 8) - 16;
            let mut fields = vec![0u8; padded_fields];
            if padded_fields > 0 {
                stream
                    .read_exact(&mut fields)
                    .map_err(|e| format!("D-Bus header fields read error: {e}"))?;
            }
            let mut body = vec![0u8; body_len];
            if body_len > 0 {
                stream
                    .read_exact(&mut body)
                    .map_err(|e| format!("D-Bus body read error: {e}"))?;
            }

            let mut path = None;
            let mut iface = None;
            let mut member = None;
            let mut sender = None;

            if !big_endian {
                let mut pos = 0usize;
                while pos < fields_len {
                    pos = align_pos(pos, 8);
                    if pos >= fields_len {
                        break;
                    }
                    let code = fields[pos];
                    pos += 1;
                    let Some(sig) = read_sig(&fields, &mut pos) else {
                        break;
                    };
                    match sig.as_str() {
                        "s" | "o" => {
                            let val = read_string(&fields, &mut pos);
                            match code {
                                HDR_PATH => path = val,
                                HDR_INTERFACE => iface = val,
                                HDR_MEMBER => member = val,
                                HDR_SENDER => sender = val,
                                _ => {}
                            }
                        }
                        "g" => {
                            let _ = read_sig(&fields, &mut pos);
                        }
                        "u" => {
                            let _ = read_u32(&fields, &mut pos);
                        }
                        _ => break,
                    }
                }
            }

            Ok(ParsedDbusMsg {
                msg_type,
                serial,
                path,
                iface,
                member,
                sender,
                body,
            })
        })();
        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
        res.map(Some)
    }

    fn percent_decode(input: &str) -> String {
        let bytes = input.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                    if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                        out.push(val);
                        i += 3;
                        continue;
                    }
                }
            }
            out.push(bytes[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).to_string()
    }

    fn find_dbus_socket_path() -> Option<String> {
        if let Ok(addr) = std::env::var("DBUS_SESSION_BUS_ADDRESS") {
            for part in addr.split(';') {
                if let Some(rest) = part.strip_prefix("unix:") {
                    for kv in rest.split(',') {
                        if let Some(p) = kv.strip_prefix("path=") {
                            let decoded = percent_decode(p);
                            if !decoded.is_empty() {
                                return Some(decoded);
                            }
                        }
                    }
                }
            }
        }
        let uid = std::fs::metadata("/proc/self").ok()?.uid();
        let fallback = format!("/run/user/{uid}/bus");
        if std::path::Path::new(&fallback).exists() {
            Some(fallback)
        } else {
            None
        }
    }

    fn build_argb32_icon_pixmap() -> (i32, i32, Vec<u8>) {
        const SZ: u32 = 32;
        if let Ok(img) = image::load_from_memory(include_bytes!("../logo.png")) {
            let rgba = img
                .resize_exact(SZ, SZ, image::imageops::FilterType::Lanczos3)
                .to_rgba8();
            let mut argb = Vec::with_capacity((SZ * SZ * 4) as usize);
            for px in rgba.as_raw().as_chunks::<4>().0 {
                argb.push(px[3]); // A
                argb.push(px[0]); // R
                argb.push(px[1]); // G
                argb.push(px[2]); // B
            }
            return (SZ as i32, SZ as i32, argb);
        }
        (0, 0, Vec::new())
    }

    fn write_variant_string(buf: &mut Vec<u8>, s: &str) {
        write_sig(buf, "s");
        write_string(buf, s);
    }

    fn write_variant_object_path(buf: &mut Vec<u8>, o: &str) {
        write_sig(buf, "o");
        write_string(buf, o);
    }

    fn write_variant_bool(buf: &mut Vec<u8>, b: bool) {
        write_sig(buf, "b");
        write_u32(buf, if b { 1 } else { 0 });
    }

    fn write_variant_u32(buf: &mut Vec<u8>, v: u32) {
        write_sig(buf, "u");
        write_u32(buf, v);
    }

    fn write_variant_icon_pixmap(buf: &mut Vec<u8>, w: i32, h: i32, argb: &[u8]) {
        write_sig(buf, "a(iiay)");
        let len_pos = buf.len();
        write_u32(buf, 0); // placeholder
        let start = buf.len();
        if w > 0 && h > 0 && !argb.is_empty() {
            align_buf(buf, 8);
            write_i32(buf, w);
            write_i32(buf, h);
            write_u32(buf, argb.len() as u32);
            buf.extend_from_slice(argb);
        }
        let arr_len = (buf.len() - start) as u32;
        buf[len_pos..len_pos + 4].copy_from_slice(&arr_len.to_le_bytes());
    }

    fn write_dict_entry_str(buf: &mut Vec<u8>, k: &str, v: &str) {
        align_buf(buf, 8);
        write_string(buf, k);
        write_variant_string(buf, v);
    }

    fn write_dict_entry_obj(buf: &mut Vec<u8>, k: &str, v: &str) {
        align_buf(buf, 8);
        write_string(buf, k);
        write_variant_object_path(buf, v);
    }

    fn write_dict_entry_bool(buf: &mut Vec<u8>, k: &str, v: bool) {
        align_buf(buf, 8);
        write_string(buf, k);
        write_variant_bool(buf, v);
    }

    fn write_dict_entry_u32(buf: &mut Vec<u8>, k: &str, v: u32) {
        align_buf(buf, 8);
        write_string(buf, k);
        write_variant_u32(buf, v);
    }

    fn write_dict_entry_pixmap(buf: &mut Vec<u8>, k: &str, w: i32, h: i32, argb: &[u8]) {
        align_buf(buf, 8);
        write_string(buf, k);
        write_variant_icon_pixmap(buf, w, h, argb);
    }

    fn build_sni_get_all_body(icon_theme_path: &str, w: i32, h: i32, argb: &[u8]) -> Vec<u8> {
        let mut arr = Vec::new();
        write_dict_entry_str(&mut arr, "Category", "ApplicationStatus");
        write_dict_entry_str(&mut arr, "Id", "sunset-launcher");
        write_dict_entry_str(&mut arr, "Title", "Sunset Launcher");
        write_dict_entry_str(&mut arr, "Status", "Active");
        write_dict_entry_str(&mut arr, "IconName", "sunset-launcher");
        if !icon_theme_path.is_empty() {
            write_dict_entry_str(&mut arr, "IconThemePath", icon_theme_path);
        }
        write_dict_entry_pixmap(&mut arr, "IconPixmap", w, h, argb);
        write_dict_entry_bool(&mut arr, "ItemIsMenu", false);
        write_dict_entry_obj(&mut arr, "Menu", "/MenuBar");

        let mut body = Vec::new();
        write_u32(&mut body, arr.len() as u32);
        align_buf(&mut body, 8);
        body.extend_from_slice(&arr);
        body
    }

    fn write_menu_item(buf: &mut Vec<u8>, id: i32, label: &str) {
        align_buf(buf, 8);
        write_i32(buf, id);
        let mut props = Vec::new();
        write_dict_entry_str(&mut props, "label", label);
        write_dict_entry_bool(&mut props, "enabled", true);
        write_dict_entry_bool(&mut props, "visible", true);
        write_u32(buf, props.len() as u32);
        align_buf(buf, 8);
        buf.extend_from_slice(&props);
        write_u32(buf, 0); // no grandchildren
    }

    fn build_menu_layout_body(open_label: &str, quit_label: &str) -> Vec<u8> {
        let mut body = Vec::new();
        write_u32(&mut body, 1); // revision
        align_buf(&mut body, 8);
        write_i32(&mut body, 0); // root id

        let mut root_props = Vec::new();
        write_dict_entry_str(&mut root_props, "children-display", "submenu");
        write_u32(&mut body, root_props.len() as u32);
        align_buf(&mut body, 8);
        body.extend_from_slice(&root_props);

        let mut children = Vec::new();
        align_buf(&mut children, 8);
        write_sig(&mut children, "(ia{sv}av)");
        write_menu_item(&mut children, 1, open_label);
        align_buf(&mut children, 8);
        write_sig(&mut children, "(ia{sv}av)");
        write_menu_item(&mut children, 2, quit_label);

        write_u32(&mut body, children.len() as u32);
        align_buf(&mut body, 4);
        body.extend_from_slice(&children);
        body
    }

    pub fn run(
        ctx: egui::Context,
        tx: Sender<WorkerEvent>,
        icon_path: PathBuf,
        open_label: String,
        quit_label: String,
        stop_flag: Arc<AtomicBool>,
    ) {
        let Some(sock_path) = find_dbus_socket_path() else {
            return;
        };
        let Ok(mut stream) = UnixStream::connect(&sock_path) else {
            return;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

        let uid = match std::fs::metadata("/proc/self") {
            Ok(m) => m.uid().to_string(),
            Err(_) => return,
        };
        let uid_hex = hex::encode(uid.as_bytes());
        let auth_cmd = format!("\0AUTH EXTERNAL {uid_hex}\r\n");
        if stream.write_all(auth_cmd.as_bytes()).is_err() {
            return;
        }
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() || !line.starts_with("OK ") {
            return;
        }
        if stream.write_all(b"BEGIN\r\n").is_err() {
            return;
        }
        drop(reader);

        let mut serial: u32 = 1;
        let mut next_serial = || {
            let s = serial;
            serial = serial.wrapping_add(1).max(1);
            s
        };

        // 1. Hello
        let hello = build_method_call(
            next_serial(),
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "Hello",
            "",
            &[],
        );
        if stream.write_all(&hello).is_err() {
            return;
        }

        // 2. Request bus name `org.kde.StatusNotifierItem-<pid>-1`
        let bus_name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
        let mut req_body = Vec::new();
        write_string(&mut req_body, &bus_name);
        write_u32(&mut req_body, 0);
        let req = build_method_call(
            next_serial(),
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "RequestName",
            "su",
            &req_body,
        );
        if stream.write_all(&req).is_err() {
            return;
        }

        // 3. Register with StatusNotifierWatcher
        let mut reg_body = Vec::new();
        write_string(&mut reg_body, &bus_name);
        let reg = build_method_call(
            next_serial(),
            "org.kde.StatusNotifierWatcher",
            "/StatusNotifierWatcher",
            "org.kde.StatusNotifierWatcher",
            "RegisterStatusNotifierItem",
            "s",
            &reg_body,
        );
        let _ = stream.write_all(&reg);

        let icon_theme_path = icon_path
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let (pix_w, pix_h, pix_argb) = build_argb32_icon_pixmap();

        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));

        while !stop_flag.load(Ordering::SeqCst) {
            let msg = match parse_dbus_header_and_read(&mut stream) {
                Ok(Some(m)) => m,
                Ok(None) => continue,
                Err(_) => break,
            };
            if msg.msg_type != MSG_METHOD_CALL {
                continue;
            }
            let iface = msg.iface.as_deref().unwrap_or("");
            let member = msg.member.as_deref().unwrap_or("");
            let path = msg.path.as_deref().unwrap_or("");
            let dest = msg.sender.as_deref();

            let reply: Option<Vec<u8>> = match (path, iface, member) {
                (_, "org.freedesktop.DBus.Peer", "Ping") => Some(build_method_return(
                    next_serial(),
                    msg.serial,
                    dest,
                    "",
                    &[],
                )),
                ("/StatusNotifierItem", "org.kde.StatusNotifierItem", "Activate")
                | ("/StatusNotifierItem", "org.kde.StatusNotifierItem", "SecondaryActivate") => {
                    trigger_show_window(&ctx, &tx);
                    Some(build_method_return(
                        next_serial(),
                        msg.serial,
                        dest,
                        "",
                        &[],
                    ))
                }
                ("/StatusNotifierItem", "org.kde.StatusNotifierItem", "Scroll") => Some(
                    build_method_return(next_serial(), msg.serial, dest, "", &[]),
                ),
                ("/StatusNotifierItem", "org.freedesktop.DBus.Properties", "GetAll") => {
                    let body = build_sni_get_all_body(&icon_theme_path, pix_w, pix_h, &pix_argb);
                    Some(build_method_return(
                        next_serial(),
                        msg.serial,
                        dest,
                        "a{sv}",
                        &body,
                    ))
                }
                ("/StatusNotifierItem", "org.freedesktop.DBus.Properties", "Get") => {
                    let mut p = 0usize;
                    let _if_name = read_string(&msg.body, &mut p);
                    let prop = read_string(&msg.body, &mut p).unwrap_or_default();
                    let mut body = Vec::new();
                    let found = match prop.as_str() {
                        "Category" => {
                            write_variant_string(&mut body, "ApplicationStatus");
                            true
                        }
                        "Id" => {
                            write_variant_string(&mut body, "sunset-launcher");
                            true
                        }
                        "Title" => {
                            write_variant_string(&mut body, "Sunset Launcher");
                            true
                        }
                        "Status" => {
                            write_variant_string(&mut body, "Active");
                            true
                        }
                        "IconName" => {
                            write_variant_string(&mut body, "sunset-launcher");
                            true
                        }
                        "IconThemePath" => {
                            write_variant_string(&mut body, &icon_theme_path);
                            true
                        }
                        "IconPixmap" => {
                            write_variant_icon_pixmap(&mut body, pix_w, pix_h, &pix_argb);
                            true
                        }
                        "ItemIsMenu" => {
                            write_variant_bool(&mut body, false);
                            true
                        }
                        "Menu" => {
                            write_variant_object_path(&mut body, "/MenuBar");
                            true
                        }
                        _ => false,
                    };
                    if found {
                        Some(build_method_return(
                            next_serial(),
                            msg.serial,
                            dest,
                            "v",
                            &body,
                        ))
                    } else {
                        Some(build_error_reply(
                            next_serial(),
                            msg.serial,
                            dest,
                            "org.freedesktop.DBus.Error.InvalidArgs",
                            "Unknown property",
                        ))
                    }
                }
                ("/MenuBar", "org.freedesktop.DBus.Properties", "GetAll") => {
                    let mut arr = Vec::new();
                    write_dict_entry_u32(&mut arr, "Version", 3);
                    write_dict_entry_str(&mut arr, "TextDirection", "ltr");
                    write_dict_entry_str(&mut arr, "Status", "normal");
                    let mut body = Vec::new();
                    write_u32(&mut body, arr.len() as u32);
                    align_buf(&mut body, 8);
                    body.extend_from_slice(&arr);
                    Some(build_method_return(
                        next_serial(),
                        msg.serial,
                        dest,
                        "a{sv}",
                        &body,
                    ))
                }
                ("/MenuBar", "org.freedesktop.DBus.Properties", "Get") => {
                    let mut p = 0usize;
                    let _if_name = read_string(&msg.body, &mut p);
                    let prop = read_string(&msg.body, &mut p).unwrap_or_default();
                    let mut body = Vec::new();
                    match prop.as_str() {
                        "Version" => {
                            write_variant_u32(&mut body, 3);
                            Some(build_method_return(
                                next_serial(),
                                msg.serial,
                                dest,
                                "v",
                                &body,
                            ))
                        }
                        "TextDirection" => {
                            write_variant_string(&mut body, "ltr");
                            Some(build_method_return(
                                next_serial(),
                                msg.serial,
                                dest,
                                "v",
                                &body,
                            ))
                        }
                        "Status" => {
                            write_variant_string(&mut body, "normal");
                            Some(build_method_return(
                                next_serial(),
                                msg.serial,
                                dest,
                                "v",
                                &body,
                            ))
                        }
                        _ => Some(build_error_reply(
                            next_serial(),
                            msg.serial,
                            dest,
                            "org.freedesktop.DBus.Error.InvalidArgs",
                            "Unknown menu property",
                        )),
                    }
                }
                ("/MenuBar", "com.canonical.dbusmenu", "GetLayout") => {
                    let body = build_menu_layout_body(&open_label, &quit_label);
                    Some(build_method_return(
                        next_serial(),
                        msg.serial,
                        dest,
                        "u(ia{sv}av)",
                        &body,
                    ))
                }
                ("/MenuBar", "com.canonical.dbusmenu", "GetGroupProperties") => {
                    let mut body = Vec::new();
                    write_u32(&mut body, 0); // empty array
                    Some(build_method_return(
                        next_serial(),
                        msg.serial,
                        dest,
                        "a(ia{sv})",
                        &body,
                    ))
                }
                ("/MenuBar", "com.canonical.dbusmenu", "AboutToShow") => {
                    let mut body = Vec::new();
                    write_u32(&mut body, 0); // false
                    Some(build_method_return(
                        next_serial(),
                        msg.serial,
                        dest,
                        "b",
                        &body,
                    ))
                }
                ("/MenuBar", "com.canonical.dbusmenu", "Event") => {
                    let mut p = 0usize;
                    let id = read_i32(&msg.body, &mut p).unwrap_or(0);
                    let ev_type = read_string(&msg.body, &mut p).unwrap_or_default();
                    if ev_type == "clicked" {
                        if id == 1 {
                            trigger_show_window(&ctx, &tx);
                        } else if id == 2 {
                            trigger_quit_app(&ctx, &tx);
                        }
                    }
                    Some(build_method_return(
                        next_serial(),
                        msg.serial,
                        dest,
                        "",
                        &[],
                    ))
                }
                _ => Some(build_error_reply(
                    next_serial(),
                    msg.serial,
                    dest,
                    "org.freedesktop.DBus.Error.UnknownMethod",
                    "Unknown method",
                )),
            };

            if let Some(pkt) = reply {
                if stream.write_all(&pkt).is_err() {
                    break;
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn dbus_alignment_and_percent_decode() {
            assert_eq!(align_pos(0, 8), 0);
            assert_eq!(align_pos(1, 8), 8);
            assert_eq!(align_pos(8, 8), 8);
            assert_eq!(align_pos(5, 4), 8);
            assert_eq!(
                percent_decode("/run/user/1000/bus%20test"),
                "/run/user/1000/bus test"
            );
        }

        #[test]
        fn dbus_message_header_is_valid() {
            let msg = build_method_call(
                7,
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "Hello",
                "",
                &[],
            );
            assert_eq!(msg[0], b'l');
            assert_eq!(msg[1], MSG_METHOD_CALL);
            assert_eq!(msg[3], 1);
            assert_eq!(u32::from_le_bytes([msg[8], msg[9], msg[10], msg[11]]), 7);
            assert_eq!(msg.len() % 8, 0);
        }

        #[test]
        fn sni_pixmap_and_menu_layout_serialize() {
            let body = build_menu_layout_body("Open", "Quit");
            assert!(!body.is_empty());
            let (w, h, pix) = build_argb32_icon_pixmap();
            assert_eq!(w, 32);
            assert_eq!(h, 32);
            assert_eq!(pix.len(), 32 * 32 * 4);
        }
    }
}
