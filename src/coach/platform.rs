//! Windows integration for this application's own overlay and notification icon.
//! Game windows are queried for geometry only; no input, hooks or game mutation.

use std::sync::mpsc::Sender;

pub const OVERLAY_TITLE: &str = "Master Duel 对局助手";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GameWindow {
    /// Game client-area origin in screen coordinates, in the calling DPI context.
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub minimized: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockingOutcome {
    Hidden,
    /// An asynchronous outside placement was queued, or already matches it.
    OutsideRequested,
    /// No suitable exterior area: retained the system/user's existing position.
    KeptPosition,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayEvent {
    Show,
    Hide,
    Exit,
}

#[cfg(any(all(windows, target_pointer_width = "64"), test))]
fn control_names(key: &str) -> Option<[String; 3]> {
    if !(20..=64).contains(&key.len()) || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let key = key.to_ascii_lowercase();
    Some(["show", "hide", "exit"].map(|command| format!("Local\\md-coach-{key}-{command}")))
}

#[cfg(any(all(windows, target_pointer_width = "64"), test))]
#[derive(Clone, Copy, Debug)]
struct DockMonitor {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    dpi: u32,
    // Physical non-client dimensions for this monitor's DPI. These let the
    // inner area respect egui's logical minimum instead of fighting its resize.
    frame_width: u32,
    frame_height: u32,
}

#[cfg(any(all(windows, target_pointer_width = "64"), test))]
fn overlay_bounds(game: &GameWindow, monitors: &[DockMonitor]) -> Option<(i32, i32, i32, i32)> {
    if game.minimized || game.width == 0 || game.height == 0 {
        return None;
    }
    let gx = i64::from(game.x);
    let gy = i64::from(game.y);
    let gr = gx + i64::from(game.width);
    let gb = gy + i64::from(game.height);
    // First the left exterior, then the right exterior, then an entirely
    // separate work area (including an above/below adjacent monitor).
    for side in 0..3 {
        let mut best = None;
        for monitor in monitors {
            let (left, top, right, bottom) = (
                i64::from(monitor.left),
                i64::from(monitor.top),
                i64::from(monitor.right),
                i64::from(monitor.bottom),
            );
            let dpi = if monitor.dpi == 0 {
                96
            } else {
                monitor.dpi.clamp(48, 768)
            };
            let scaled = |logical: u32| i64::from((logical * dpi + 48) / 96);
            let gap = scaled(10);
            let frame_width = i64::from(monitor.frame_width);
            let frame_height = i64::from(monitor.frame_height);
            let (region_left, region_top, region_right, region_bottom) = match side {
                0 => (left, top, right.min(gx - gap), bottom),
                1 => (left.max(gr + gap), top, right, bottom),
                _ if bottom <= gy => (left, top, right, bottom.min(gy - gap)),
                _ if top >= gb => (left, top.max(gb + gap), right, bottom),
                _ => continue,
            };
            let available_width = region_right - region_left;
            let available_height = region_bottom - region_top;
            if available_width < scaled(320) + frame_width
                || available_height < scaled(400) + frame_height
            {
                continue;
            }
            let width = available_width.min(scaled(380) + frame_width);
            let height = available_height.min(scaled(620) + frame_height);
            let x = match side {
                0 => region_right - width,
                1 => region_left,
                _ => gx.clamp(region_left, region_right - width),
            };
            let y = gy.clamp(region_top, region_bottom - height);
            let (Ok(x32), Ok(y32), Ok(width32), Ok(height32)) = (
                i32::try_from(x),
                i32::try_from(y),
                i32::try_from(width),
                i32::try_from(height),
            ) else {
                continue;
            };
            let horizontal_gap = if x + width <= gx {
                gx - x - width
            } else if x >= gr {
                x - gr
            } else {
                0
            };
            let vertical_gap = if y + height <= gy {
                gy - y - height
            } else if y >= gb {
                y - gb
            } else {
                0
            };
            let score = (horizontal_gap + vertical_gap, (y - gy).abs());
            if best.as_ref().is_none_or(|(previous, _)| score < *previous) {
                best = Some((score, (x32, y32, width32, height32)));
            }
        }
        if let Some((_, bounds)) = best {
            return Some(bounds);
        }
    }
    None
}

#[cfg(all(windows, target_pointer_width = "64"))]
mod implementation {
    use super::{
        control_names, overlay_bounds, DockMonitor, DockingOutcome, GameWindow, Sender, TrayEvent,
        OVERLAY_TITLE,
    };
    use std::cell::Cell;
    use std::collections::BTreeSet;
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{mpsc, Arc};
    use std::thread::{self, JoinHandle};

    type Handle = *mut c_void;
    type WindowProc = unsafe extern "system" fn(Handle, u32, usize, isize) -> isize;
    const WM_CLOSE: u32 = 0x0010;
    const WM_DESTROY: u32 = 0x0002;
    const WM_NCCREATE: u32 = 0x0081;
    const WM_NCDESTROY: u32 = 0x0082;
    const WM_CONTEXTMENU: u32 = 0x007B;
    const WM_CANCELMODE: u32 = 0x001F;
    const WM_TIMER: u32 = 0x0113;
    const TRAY_MESSAGE: u32 = 0x8001;
    const NIN_SELECT: u32 = 0x0400;
    const NIN_KEYSELECT: u32 = 0x0401;
    const TRAY_ID: u32 = 1;
    const TIMER_ID: usize = 1;
    const GWLP_USERDATA: i32 = -21;
    const SW_HIDE: i32 = 0;
    const SW_SHOWNOACTIVATE: i32 = 4;
    const SW_SHOW: i32 = 5;
    const SW_SHOWNA: i32 = 8;
    const SW_RESTORE: i32 = 9;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_SHOWWINDOW: u32 = 0x0040;
    const SWP_NOOWNERZORDER: u32 = 0x0200;
    const SWP_ASYNCWINDOWPOS: u32 = 0x4000;
    const NIM_ADD: u32 = 0;
    const NIM_DELETE: u32 = 2;
    const NIM_SETFOCUS: u32 = 3;
    const NIM_SETVERSION: u32 = 4;

    #[repr(C)]
    #[derive(Default)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    struct MonitorInfo {
        size: u32,
        monitor: Rect,
        work: Rect,
        flags: u32,
    }

    #[repr(C)]
    struct ProcessEntry {
        size: u32,
        usage: u32,
        pid: u32,
        heap: usize,
        module: u32,
        threads: u32,
        parent: u32,
        priority: i32,
        flags: u32,
        name: [u16; 260],
    }

    #[repr(C)]
    struct WindowClass {
        size: u32,
        style: u32,
        procedure: Option<WindowProc>,
        class_extra: i32,
        window_extra: i32,
        instance: Handle,
        icon: Handle,
        cursor: Handle,
        background: Handle,
        menu_name: *const u16,
        class_name: *const u16,
        small_icon: Handle,
    }

    #[repr(C)]
    struct CreateStruct {
        parameters: *mut c_void,
        instance: Handle,
        menu: Handle,
        parent: Handle,
        height: i32,
        width: i32,
        y: i32,
        x: i32,
        style: i32,
        name: *const u16,
        class: *const u16,
        extended_style: u32,
    }

    #[repr(C)]
    struct Message {
        window: Handle,
        message: u32,
        wparam: usize,
        lparam: isize,
        time: u32,
        point: Point,
        private: u32,
    }

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    #[repr(C)]
    struct NotifyIconData {
        size: u32,
        window: Handle,
        id: u32,
        flags: u32,
        callback_message: u32,
        icon: Handle,
        tip: [u16; 128],
        state: u32,
        state_mask: u32,
        info: [u16; 256],
        version: u32,
        info_title: [u16; 64],
        info_flags: u32,
        guid: Guid,
        balloon_icon: Handle,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> Handle;
        fn Process32FirstW(snapshot: Handle, entry: *mut ProcessEntry) -> i32;
        fn Process32NextW(snapshot: Handle, entry: *mut ProcessEntry) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
        fn GetCurrentProcessId() -> u32;
        fn GetCurrentThreadId() -> u32;
        fn GetModuleHandleW(name: *const u16) -> Handle;
        fn GetLastError() -> u32;
        fn CreateEventW(
            attributes: *const c_void,
            manual_reset: i32,
            initial: i32,
            name: *const u16,
        ) -> Handle;
        fn OpenEventW(access: u32, inherit: i32, name: *const u16) -> Handle;
        fn SetEvent(event: Handle) -> i32;
        fn WaitForSingleObject(handle: Handle, timeout_ms: u32) -> u32;
    }

    #[link(name = "user32")]
    extern "system" {
        fn EnumWindows(
            callback: unsafe extern "system" fn(Handle, isize) -> i32,
            data: isize,
        ) -> i32;
        fn GetWindowThreadProcessId(window: Handle, process: *mut u32) -> u32;
        fn GetClientRect(window: Handle, rect: *mut Rect) -> i32;
        fn GetWindowRect(window: Handle, rect: *mut Rect) -> i32;
        fn GetDpiForWindow(window: Handle) -> u32;
        fn EnumDisplayMonitors(
            dc: Handle,
            clip: *const Rect,
            callback: unsafe extern "system" fn(Handle, Handle, *mut Rect, isize) -> i32,
            data: isize,
        ) -> i32;
        fn GetMonitorInfoW(monitor: Handle, info: *mut MonitorInfo) -> i32;
        fn AdjustWindowRectExForDpi(
            rect: *mut Rect,
            style: u32,
            menu: i32,
            extended_style: u32,
            dpi: u32,
        ) -> i32;
        fn GetForegroundWindow() -> Handle;
        fn ClientToScreen(window: Handle, point: *mut Point) -> i32;
        fn IsWindowVisible(window: Handle) -> i32;
        fn IsIconic(window: Handle) -> i32;
        fn IsWindow(window: Handle) -> i32;
        fn GetWindowTextW(window: Handle, text: *mut u16, maximum: i32) -> i32;
        fn SetWindowPos(
            window: Handle,
            after: Handle,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            flags: u32,
        ) -> i32;
        fn ShowWindowAsync(window: Handle, command: i32) -> i32;
        fn SetForegroundWindow(window: Handle) -> i32;
        fn RegisterClassExW(class: *const WindowClass) -> u16;
        fn UnregisterClassW(class: *const u16, instance: Handle) -> i32;
        fn CreateWindowExW(
            extended: u32,
            class: *const u16,
            title: *const u16,
            style: u32,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            parent: Handle,
            menu: Handle,
            instance: Handle,
            parameters: *mut c_void,
        ) -> Handle;
        fn DestroyWindow(window: Handle) -> i32;
        fn DefWindowProcW(window: Handle, message: u32, wparam: usize, lparam: isize) -> isize;
        fn SetWindowLongPtrW(window: Handle, index: i32, value: isize) -> isize;
        fn GetWindowLongPtrW(window: Handle, index: i32) -> isize;
        fn GetMessageW(message: *mut Message, window: Handle, minimum: u32, maximum: u32) -> i32;
        fn TranslateMessage(message: *const Message) -> i32;
        fn DispatchMessageW(message: *const Message) -> isize;
        fn PostMessageW(window: Handle, message: u32, wparam: usize, lparam: isize) -> i32;
        fn PostQuitMessage(code: i32);
        fn LoadIconW(instance: Handle, name: *const u16) -> Handle;
        fn RegisterWindowMessageW(message: *const u16) -> u32;
        fn SetTimer(
            window: Handle,
            id: usize,
            elapsed: u32,
            callback: Option<unsafe extern "system" fn(Handle, u32, usize, u32)>,
        ) -> usize;
        fn KillTimer(window: Handle, id: usize) -> i32;
        fn CreatePopupMenu() -> Handle;
        fn AppendMenuW(menu: Handle, flags: u32, item: usize, text: *const u16) -> i32;
        fn TrackPopupMenuEx(
            menu: Handle,
            flags: u32,
            x: i32,
            y: i32,
            owner: Handle,
            parameters: *const c_void,
        ) -> i32;
        fn DestroyMenu(menu: Handle) -> i32;
        fn GetCursorPos(point: *mut Point) -> i32;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn Shell_NotifyIconW(message: u32, data: *const NotifyIconData) -> i32;
    }

    #[link(name = "shcore")]
    extern "system" {
        fn GetDpiForMonitor(monitor: Handle, dpi_type: i32, x: *mut u32, y: *mut u32) -> i32;
    }

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(Some(0)).collect()
    }

    fn error(action: &str) -> String {
        // SAFETY: GetLastError reads the calling thread's error code.
        format!("{action}（Windows 错误 {}）", unsafe { GetLastError() })
    }

    struct EventHandle(Handle);

    impl Drop for EventHandle {
        fn drop(&mut self) {
            // SAFETY: owns one successful CreateEventW/OpenEventW reference only.
            // Closing it does not close another process's handle or any window.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    /// Three same-project signals, independent of egui paints or window visibility.
    /// The controller's single-instance lock must ensure one receiver per project.
    /// Signals coalesce; this small channel is not an ordered command queue.
    pub struct ControlReceiver {
        events: [EventHandle; 3],
    }

    impl ControlReceiver {
        /// Nonblocking consumption of one auto-reset event. Exit takes priority.
        /// No game or assistant window is queried or changed here.
        pub fn poll(&self) -> Option<TrayEvent> {
            for (index, event) in [
                (2, TrayEvent::Exit),
                (0, TrayEvent::Show),
                (1, TrayEvent::Hide),
            ] {
                // SAFETY: this receiver owns valid event handles; a zero timeout
                // never blocks the relay. Only WAIT_OBJECT_0 represents a signal.
                if unsafe { WaitForSingleObject(self.events[index].0, 0) } == 0 {
                    return Some(event);
                }
            }
            None
        }
    }

    /// The caller supplies its project-path hash, limited to 20–64 ASCII hex bytes.
    /// Namespace separators or other object names cannot be injected through key.
    pub fn control_receiver(key: &str) -> Result<ControlReceiver, String> {
        let names = control_names(key).ok_or("项目控制键必须是20–64位ASCII十六进制")?;
        let create = |name: &str| -> Result<EventHandle, String> {
            // SAFETY: creates only this project's Local-session event. FALSE means
            // auto-reset and initially nonsignaled; null attributes use the current
            // user's default security descriptor and disable handle inheritance.
            let event = unsafe { CreateEventW(ptr::null(), 0, 0, wide(name).as_ptr()) };
            if event.is_null() {
                Err(error("无法创建助手控制事件"))
            } else {
                Ok(EventHandle(event))
            }
        };
        // RAII closes earlier references automatically if a later creation fails.
        let show = create(&names[0])?;
        let hide = create(&names[1])?;
        let exit = create(&names[2])?;
        Ok(ControlReceiver {
            events: [show, hide, exit],
        })
    }

    /// Signals an already-running same-project receiver. Never creates a receiver
    /// as a fallback and requests only EVENT_MODIFY_STATE on the selected event.
    pub fn send_control(key: &str, event: TrayEvent) -> bool {
        let Some(names) = control_names(key) else {
            return false;
        };
        let index = match event {
            TrayEvent::Show => 0,
            TrayEvent::Hide => 1,
            TrayEvent::Exit => 2,
        };
        // SAFETY: opens only the fixed project-key event, with no inherited handle
        // and no process/window access. Failed or unauthorized opens simply fail.
        let raw = unsafe { OpenEventW(0x0002, 0, wide(&names[index]).as_ptr()) };
        if raw.is_null() {
            return false;
        }
        let event = EventHandle(raw);
        // SAFETY: EVENT_MODIFY_STATE permits only signaling this event reference.
        unsafe { SetEvent(event.0) != 0 }
    }

    struct SnapshotHandle(Handle);
    impl Drop for SnapshotHandle {
        fn drop(&mut self) {
            // SAFETY: exclusively owns a valid Toolhelp snapshot handle.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    fn game_processes() -> BTreeSet<u32> {
        let mut found = BTreeSet::new();
        // SAFETY: this requests only a snapshot of process metadata.
        let raw = unsafe { CreateToolhelp32Snapshot(2, 0) };
        if raw.is_null() || raw as isize == -1 {
            return found;
        }
        let snapshot = SnapshotHandle(raw);
        // SAFETY: PROCESSENTRY32W is a plain C structure; zero is valid initial storage.
        let mut entry: ProcessEntry = unsafe { std::mem::zeroed() };
        entry.size = size_of::<ProcessEntry>() as u32;
        // SAFETY: the handle and correctly sized output structure are valid.
        let mut available = unsafe { Process32FirstW(snapshot.0, &mut entry) } != 0;
        while available {
            let end = entry
                .name
                .iter()
                .position(|&value| value == 0)
                .unwrap_or(entry.name.len());
            if String::from_utf16_lossy(&entry.name[..end]).eq_ignore_ascii_case("masterduel.exe") {
                found.insert(entry.pid);
            }
            // SAFETY: snapshot remains owned and entry remains writable.
            available = unsafe { Process32NextW(snapshot.0, &mut entry) } != 0;
        }
        found
    }

    pub fn is_game_running() -> bool {
        !game_processes().is_empty()
    }

    struct GameSearch {
        processes: BTreeSet<u32>,
        result: Option<(u32, GameWindow)>,
        area: u64,
    }

    unsafe extern "system" fn game_window_callback(window: Handle, data: isize) -> i32 {
        let result = catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: EnumWindows is synchronous; data borrows the live GameSearch.
            let search = unsafe { &mut *(data as *mut GameSearch) };
            let mut pid = 0;
            // SAFETY: read-only window queries with writable local output storage.
            unsafe {
                GetWindowThreadProcessId(window, &mut pid);
                if !search.processes.contains(&pid) || IsWindowVisible(window) == 0 {
                    return;
                }
                let mut rect = Rect::default();
                let mut point = Point::default();
                if GetClientRect(window, &mut rect) == 0 || ClientToScreen(window, &mut point) == 0
                {
                    return;
                }
                let width = i64::from(rect.right) - i64::from(rect.left);
                let height = i64::from(rect.bottom) - i64::from(rect.top);
                if width <= 0
                    || height <= 0
                    || width > i64::from(i32::MAX)
                    || height > i64::from(i32::MAX)
                {
                    return;
                }
                let area = width as u64 * height as u64;
                if search.result.is_none() || area > search.area {
                    search.area = area;
                    search.result = Some((
                        pid,
                        GameWindow {
                            x: point.x,
                            y: point.y,
                            width: width as u32,
                            height: height as u32,
                            minimized: IsIconic(window) != 0,
                        },
                    ));
                }
            }
        }));
        i32::from(result.is_ok())
    }

    /// Finds the largest visible client window of a masterduel.exe process.
    /// Minimized windows retain their minimized flag; no game window is changed.
    pub fn find_game() -> Option<(u32, GameWindow)> {
        let processes = game_processes();
        if processes.is_empty() {
            return None;
        }
        let mut search = GameSearch {
            processes,
            result: None,
            area: 0,
        };
        // SAFETY: callback data lives for the complete synchronous enumeration.
        if unsafe { EnumWindows(game_window_callback, &mut search as *mut _ as isize) } == 0 {
            return None;
        }
        search.result
    }

    // The UI thread registers its actual eframe root window exactly once.
    // Workers never enumerate own windows or send synchronous WM_GETTEXT.
    // The UI must clear this before joining controller/relay threads on exit.
    static OVERLAY_WINDOW: AtomicU64 = AtomicU64::new(0);

    fn registration_allowed(
        current_pid: u32,
        current_thread: u32,
        window_pid: u32,
        window_thread: u32,
        title: &[u16],
    ) -> bool {
        current_pid != 0
            && current_thread != 0
            && window_pid == current_pid
            && window_thread == current_thread
            && title.iter().copied().eq(OVERLAY_TITLE.encode_utf16())
    }

    /// Registers the real root HWND from the window-owning UI thread.
    /// Nonzero values must have our PID, the calling thread, and the exact title.
    /// An invalid registration leaves the previously validated registration intact.
    /// Passing zero clears the cache without any native window calls.
    pub fn register_overlay_window(hwnd: u64) -> bool {
        if hwnd == 0 {
            OVERLAY_WINDOW.store(0, Ordering::Release);
            return true;
        }
        let window = hwnd as Handle;
        let mut pid = 0;
        // SAFETY: IsWindow and process/thread lookup query kernel-owned metadata;
        // they do not synchronously dispatch a message to another UI thread.
        let (current_pid, current_thread, window_thread) = unsafe {
            if IsWindow(window) == 0 {
                return false;
            }
            (
                GetCurrentProcessId(),
                GetCurrentThreadId(),
                GetWindowThreadProcessId(window, &mut pid),
            )
        };
        if pid != current_pid || window_thread != current_thread || window_thread == 0 {
            return false;
        }
        let mut title = [0u16; 128];
        // SAFETY: only this already-verified calling-thread HWND is queried.
        // GetWindowTextW can synchronously send WM_GETTEXT, so it must never be
        // used by controller or tray workers to discover our root window.
        let count = unsafe { GetWindowTextW(window, title.as_mut_ptr(), title.len() as i32) };
        if count <= 0
            || count as usize >= title.len()
            || !registration_allowed(
                current_pid,
                current_thread,
                pid,
                window_thread,
                &title[..count as usize],
            )
        {
            return false;
        }
        OVERLAY_WINDOW.store(hwnd, Ordering::Release);
        true
    }

    fn own_overlay() -> Option<Handle> {
        let registered = OVERLAY_WINDOW.load(Ordering::Acquire);
        if registered == 0 {
            return None;
        }
        let window = registered as Handle;
        // SAFETY: these metadata checks do not need the UI thread to pump messages.
        // Never rediscover a window by title when the cache is empty or stale.
        if unsafe { IsWindow(window) } != 0 && owned_here(window) {
            Some(window)
        } else {
            // Do not clear a newer registration installed during validation.
            let _ =
                OVERLAY_WINDOW.compare_exchange(registered, 0, Ordering::AcqRel, Ordering::Acquire);
            None
        }
    }

    fn owned_here(window: Handle) -> bool {
        let mut pid = 0;
        // SAFETY: read-only validation immediately before mutating our own window.
        unsafe { GetWindowThreadProcessId(window, &mut pid) != 0 && pid == GetCurrentProcessId() }
    }

    /// Read-only focus gate for the controller's automatic visibility policy.
    /// This does not activate either the game or the assistant.
    pub fn game_or_overlay_foreground(game_pid: u32) -> bool {
        if game_pid == 0 {
            return false;
        }
        let mut pid = 0;
        // SAFETY: only queries the current foreground window and its owning process.
        unsafe {
            let window = GetForegroundWindow();
            !window.is_null()
                && GetWindowThreadProcessId(window, &mut pid) != 0
                && (pid == game_pid || pid == GetCurrentProcessId())
        }
    }

    /// Called by explicit user actions such as the tray's Show menu item.
    /// Unlike automatic positioning, this is allowed to activate our own window.
    pub fn show_overlay() {
        if let Some(window) = own_overlay().filter(|&window| owned_here(window)) {
            // SAFETY: the target is a current-process window with the exact overlay title.
            unsafe {
                ShowWindowAsync(
                    window,
                    if IsIconic(window) != 0 {
                        SW_RESTORE
                    } else {
                        SW_SHOW
                    },
                );
                SetForegroundWindow(window);
            }
        }
    }

    pub fn hide_overlay() {
        if let Some(window) = own_overlay().filter(|&window| owned_here(window)) {
            // SAFETY: never receives a game HWND; the target belongs to this process.
            unsafe {
                ShowWindowAsync(window, SW_HIDE);
            }
        }
    }

    /// Automatic visibility only: preserves the user's position, size, and focus.
    /// Unlike manual Show, this never restores or activates the window. Unlike
    /// docking, it never requests a move, resize, or z-order change.
    ///
    /// The native asynchronous show is independent of egui's repaint loop, so a
    /// hidden window can become visible again without first running App::update.
    pub fn set_overlay_visibility(visible: bool) {
        if let Some(window) = own_overlay().filter(|&window| owned_here(window)) {
            // SAFETY: metadata query on the cached, verified current-process HWND.
            // Skip settled states so repeated controller polls don't send redundant
            // show/hide messages or interfere with dragging the native caption.
            if (unsafe { IsWindowVisible(window) } != 0) == visible {
                return;
            }
            // SAFETY: posts a visibility request only to this application's root
            // window. SW_SHOWNA explicitly retains the current size and position
            // without activation; it does not restore a user's maximized/minimized
            // placement as SW_SHOWNOACTIVATE/SW_RESTORE potentially could.
            unsafe {
                ShowWindowAsync(window, if visible { SW_SHOWNA } else { SW_HIDE });
            }
        }
    }

    /// Used by the independent tray relay after setting the app's quit flag.
    /// A hidden egui window may not paint, so closing cannot depend on update()
    /// first polling a tray channel. Queue a no-activation show and WM_CLOSE
    /// directly to the registered root window; both operations are asynchronous.
    pub fn request_close_overlay() {
        if let Some(window) = own_overlay().filter(|&window| owned_here(window)) {
            // SAFETY: this validated cached window belongs only to our process.
            // No SetForegroundWindow is used on this path, so closing a hidden
            // assistant cannot steal the game's foreground activation.
            unsafe {
                ShowWindowAsync(window, SW_SHOWNOACTIVATE);
                PostMessageW(window, WM_CLOSE, 0, 0);
            }
        }
    }

    struct MonitorSearch {
        monitors: Vec<DockMonitor>,
        style: u32,
        extended_style: u32,
        fallback_dpi: u32,
    }

    unsafe extern "system" fn monitor_callback(
        monitor: Handle,
        _dc: Handle,
        _rect: *mut Rect,
        data: isize,
    ) -> i32 {
        let result = catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: EnumDisplayMonitors synchronously borrows this search state.
            let search = unsafe { &mut *(data as *mut MonitorSearch) };
            if search.monitors.len() >= 32 {
                return false;
            }
            let mut info = MonitorInfo {
                size: size_of::<MonitorInfo>() as u32,
                monitor: Rect::default(),
                work: Rect::default(),
                flags: 0,
            };
            // SAFETY: read-only monitor metadata with a correctly sized output.
            if unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
                return true;
            }
            let left = info.work.left.max(info.monitor.left);
            let top = info.work.top.max(info.monitor.top);
            let right = info.work.right.min(info.monitor.right);
            let bottom = info.work.bottom.min(info.monitor.bottom);
            if left >= right || top >= bottom {
                return true;
            }
            let mut dpi_x = 0;
            let mut dpi_y = 0;
            // This is the effective per-monitor lookup also used by winit for
            // destination monitor scale factors. It changes no DPI settings.
            let dpi = if unsafe { GetDpiForMonitor(monitor, 0, &mut dpi_x, &mut dpi_y) } == 0
                && dpi_x != 0
            {
                dpi_x.clamp(48, 768)
            } else {
                search.fallback_dpi
            };
            let mut frame = Rect::default();
            // SAFETY: arithmetic on our window's styles only, not a window move.
            // Include non-client dimensions so 320x400 remains an INNER minimum.
            if unsafe {
                AdjustWindowRectExForDpi(&mut frame, search.style, 0, search.extended_style, dpi)
            } == 0
            {
                return true;
            }
            let frame_width = (i64::from(frame.right) - i64::from(frame.left)).max(0);
            let frame_height = (i64::from(frame.bottom) - i64::from(frame.top)).max(0);
            let (Ok(frame_width), Ok(frame_height)) =
                (u32::try_from(frame_width), u32::try_from(frame_height))
            else {
                return true;
            };
            search.monitors.push(DockMonitor {
                left,
                top,
                right,
                bottom,
                dpi,
                frame_width,
                frame_height,
            });
            true
        }));
        i32::from(result.unwrap_or(false))
    }

    fn monitor_work_areas(window: Handle) -> Vec<DockMonitor> {
        // SAFETY: metadata from the registered own HWND; none of these queries
        // synchronously asks the window's UI thread to handle a message.
        let (style, extended_style, dpi) = unsafe {
            (
                GetWindowLongPtrW(window, -16) as u32,
                GetWindowLongPtrW(window, -20) as u32,
                GetDpiForWindow(window),
            )
        };
        let mut search = MonitorSearch {
            monitors: Vec::new(),
            style,
            extended_style,
            fallback_dpi: if dpi == 0 { 96 } else { dpi.clamp(48, 768) },
        };
        // SAFETY: enumerates the virtual desktop and its work areas, never windows.
        if unsafe {
            EnumDisplayMonitors(
                ptr::null_mut(),
                ptr::null(),
                monitor_callback,
                &mut search as *mut _ as isize,
            )
        } == 0
        {
            return Vec::new();
        }
        search.monitors
    }

    /// Tries exterior-left, exterior-right, then a separate adjacent work area.
    /// If none fits, retain the system/user position without moving or resizing;
    /// even a fullscreen game does not justify forcing the assistant inside it.
    /// All placement/show requests target our cached HWND asynchronously, without
    /// activation. The controller may ignore the outcome or show a manual-drag hint.
    pub fn position_overlay(game: &GameWindow, visible: bool) -> DockingOutcome {
        if !visible || game.minimized || game.width == 0 || game.height == 0 {
            hide_overlay();
            return DockingOutcome::Hidden;
        }
        if let Some(window) = own_overlay().filter(|&window| owned_here(window)) {
            let monitors = monitor_work_areas(window);
            let Some((x, y, width, height)) = overlay_bounds(game, &monitors) else {
                // No geometry request at all: keep a previous drag position, or
                // the OS's original placement on the first display. Never invent
                // a location beyond the screen or inside the game's content.
                if unsafe { IsWindowVisible(window) } == 0 {
                    unsafe {
                        ShowWindowAsync(window, SW_SHOWNOACTIVATE);
                    }
                }
                return DockingOutcome::KeptPosition;
            };
            let mut current = Rect::default();
            // Avoid sending redundant resize messages every controller poll.
            let unchanged = unsafe {
                IsWindowVisible(window) != 0
                    && GetWindowRect(window, &mut current) != 0
                    && current.left == x
                    && current.top == y
                    && i64::from(current.right) - i64::from(current.left) == i64::from(width)
                    && i64::from(current.bottom) - i64::from(current.top) == i64::from(height)
                    && GetWindowLongPtrW(window, -20) & 0x8 != 0 // WS_EX_TOPMOST
            };
            if unchanged {
                return DockingOutcome::OutsideRequested;
            }
            // SAFETY: HWND_TOPMOST is the documented -1 sentinel, not a game HWND.
            let queued = unsafe {
                SetWindowPos(
                    window,
                    -1isize as Handle,
                    x,
                    y,
                    width,
                    height,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOOWNERZORDER | SWP_ASYNCWINDOWPOS,
                )
            };
            return if queued != 0 {
                DockingOutcome::OutsideRequested
            } else {
                DockingOutcome::Unavailable
            };
        }
        DockingOutcome::Unavailable
    }

    struct TrayState {
        window: Cell<Handle>,
        icon: Handle,
        icon_present: Cell<bool>,
        menu_active: Cell<bool>,
        taskbar_message: u32,
        stop: Arc<AtomicBool>,
        events: Sender<TrayEvent>,
    }

    impl TrayState {
        fn data(&self) -> NotifyIconData {
            // SAFETY: all-zero values are valid initial storage for NOTIFYICONDATAW.
            let mut data: NotifyIconData = unsafe { std::mem::zeroed() };
            data.size = size_of::<NotifyIconData>() as u32;
            data.window = self.window.get();
            data.id = TRAY_ID;
            data.flags = 1 | 2 | 4 | 0x80; // MESSAGE | ICON | TIP | SHOWTIP
            data.callback_message = TRAY_MESSAGE;
            data.icon = self.icon;
            data.version = 4;
            for (slot, value) in data
                .tip
                .iter_mut()
                .take(127)
                .zip(OVERLAY_TITLE.encode_utf16())
            {
                *slot = value;
            }
            data
        }

        fn add_icon(&self) -> bool {
            if self.window.get().is_null() {
                return false;
            }
            let data = self.data();
            // SAFETY: full-sized C structure refers to our live hidden window and shared icon.
            unsafe {
                if Shell_NotifyIconW(NIM_ADD, &data) == 0 {
                    return false;
                }
                self.icon_present.set(true);
                if Shell_NotifyIconW(NIM_SETVERSION, &data) == 0 {
                    self.delete_icon();
                    return false;
                }
            }
            true
        }

        fn delete_icon(&self) {
            if self.icon_present.replace(false) {
                // SAFETY: removal is keyed only to this tray window and TRAY_ID.
                unsafe {
                    Shell_NotifyIconW(NIM_DELETE, &self.data());
                }
            }
        }

        fn send(&self, event: TrayEvent) {
            if !self.stop.load(Ordering::Acquire) && self.events.send(event).is_err() {
                self.stop.store(true, Ordering::Release);
            }
        }

        fn menu(&self) {
            if self.menu_active.replace(true) {
                return;
            }
            self.menu_impl();
            self.menu_active.set(false);
        }

        fn menu_impl(&self) {
            struct OwnedMenu(Handle);
            impl Drop for OwnedMenu {
                fn drop(&mut self) {
                    // SAFETY: owns a menu allocated by CreatePopupMenu on this thread.
                    unsafe {
                        DestroyMenu(self.0);
                    }
                }
            }
            // SAFETY: creates only a menu belonging to this application's tray window.
            let menu = OwnedMenu(unsafe { CreatePopupMenu() });
            if menu.0.is_null() {
                return;
            }
            for (id, text) in [(1usize, "显示助手"), (2, "隐藏助手"), (3, "退出")] {
                // SAFETY: menu is valid and UTF-16 label remains alive throughout AppendMenuW.
                if unsafe { AppendMenuW(menu.0, 0, id, wide(text).as_ptr()) } == 0 {
                    return;
                }
            }
            let mut point = Point::default();
            let window = self.window.get();
            // SAFETY: this interaction follows a user tray activation. Foreground ownership
            // is required by Windows for correct popup dismissal; never targets the game.
            let selected = unsafe {
                if GetCursorPos(&mut point) == 0 || window.is_null() {
                    return;
                }
                SetForegroundWindow(window);
                let selected = TrackPopupMenuEx(
                    menu.0,
                    0x100 | 0x80 | 0x02,
                    point.x,
                    point.y,
                    window,
                    ptr::null(),
                );
                if !self.window.get().is_null() {
                    PostMessageW(self.window.get(), 0, 0, 0);
                    Shell_NotifyIconW(NIM_SETFOCUS, &self.data());
                }
                selected
            };
            match selected {
                1 => self.send(TrayEvent::Show),
                2 => self.send(TrayEvent::Hide),
                3 => self.send(TrayEvent::Exit),
                _ => {}
            }
        }
    }

    unsafe extern "system" fn tray_procedure(
        window: Handle,
        message: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        // A Rust panic must never unwind across a Win32 callback boundary.
        catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: WM_NCCREATE's lParam is CREATESTRUCTW supplied by CreateWindowExW.
            if message == WM_NCCREATE {
                let creation = unsafe { &*(lparam as *const CreateStruct) };
                let state = creation.parameters as *const TrayState;
                if state.is_null() {
                    return 0;
                }
                unsafe {
                    SetWindowLongPtrW(window, GWLP_USERDATA, state as isize);
                    (*state).window.set(window);
                }
            }
            // SAFETY: userdata is installed from the Box<TrayState> owned by run_tray.
            // The box outlives DestroyWindow and all messages; callbacks use shared
            // references plus Cells so a reentrant menu callback cannot alias &mut state.
            let pointer = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) } as *const TrayState;
            if !pointer.is_null() {
                let state = unsafe { &*pointer };
                if message == state.taskbar_message && message != 0 {
                    state.icon_present.set(false);
                    state.add_icon(); // Explorer restarted; timer retries if Shell isn't ready.
                    return 0;
                }
                match message {
                    TRAY_MESSAGE => {
                        let event = lparam as u32 & 0xFFFF;
                        let id = (lparam as u32 >> 16) & 0xFFFF;
                        if id == TRAY_ID {
                            match event {
                                NIN_SELECT | NIN_KEYSELECT => state.send(TrayEvent::Show),
                                WM_CONTEXTMENU => state.menu(),
                                _ => {}
                            }
                        }
                        return 0;
                    }
                    WM_TIMER if wparam == TIMER_ID => {
                        if state.stop.load(Ordering::Acquire) {
                            // SAFETY: destroys only this message loop's own hidden window.
                            unsafe {
                                DestroyWindow(window);
                            }
                        } else if !state.icon_present.get() {
                            state.add_icon();
                        }
                        return 0;
                    }
                    WM_CLOSE => {
                        state.stop.store(true, Ordering::Release);
                        state.delete_icon();
                        // SAFETY: window was created on this tray thread.
                        unsafe {
                            DestroyWindow(window);
                        }
                        return 0;
                    }
                    WM_DESTROY => {
                        state.delete_icon();
                        // SAFETY: PostQuitMessage affects only this calling tray thread.
                        unsafe {
                            KillTimer(window, TIMER_ID);
                            PostQuitMessage(0);
                        }
                        return 0;
                    }
                    WM_NCDESTROY => {
                        state.window.set(ptr::null_mut());
                        // SAFETY: clear the borrowed pointer before the Rust box is dropped.
                        unsafe {
                            SetWindowLongPtrW(window, GWLP_USERDATA, 0);
                        }
                    }
                    _ => {}
                }
            }
            // SAFETY: delegates unhandled messages for this own window to Win32.
            unsafe { DefWindowProcW(window, message, wparam, lparam) }
        }))
        .unwrap_or_else(|_| unsafe { DefWindowProcW(window, message, wparam, lparam) })
    }

    static NEXT_TRAY: AtomicU64 = AtomicU64::new(1);

    fn run_tray(
        events: Sender<TrayEvent>,
        stop: Arc<AtomicBool>,
        ready: mpsc::SyncSender<Result<(usize, u32), String>>,
    ) {
        // SAFETY: system module handle and shared IDI_APPLICATION icon are borrowed.
        let instance = unsafe { GetModuleHandleW(ptr::null()) };
        let icon = unsafe { LoadIconW(ptr::null_mut(), 32512usize as *const u16) };
        if instance.is_null() || icon.is_null() {
            let _ = ready.send(Err(error("无法创建托盘图标")));
            return;
        }
        let class_name = wide(&format!(
            "MdCoachTray.{}.{}",
            unsafe { GetCurrentProcessId() },
            NEXT_TRAY.fetch_add(1, Ordering::Relaxed)
        ));
        let class = WindowClass {
            size: size_of::<WindowClass>() as u32,
            style: 0,
            procedure: Some(tray_procedure),
            class_extra: 0,
            window_extra: 0,
            instance,
            icon,
            cursor: ptr::null_mut(),
            background: ptr::null_mut(),
            menu_name: ptr::null(),
            class_name: class_name.as_ptr(),
            small_icon: icon,
        };
        // SAFETY: class has the complete WNDCLASSEXW layout and a static callback function.
        if unsafe { RegisterClassExW(&class) } == 0 {
            let _ = ready.send(Err(error("无法注册托盘窗口")));
            return;
        }
        let state = Box::new(TrayState {
            window: Cell::new(ptr::null_mut()),
            icon,
            icon_present: Cell::new(false),
            menu_active: Cell::new(false),
            taskbar_message: unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) },
            stop,
            events,
        });
        // A hidden top-level TOOLWINDOW receives TaskbarCreated broadcasts; a
        // message-only window would not. WS_VISIBLE is deliberately absent.
        let window = unsafe {
            CreateWindowExW(
                0x80 | 0x08000000,
                class_name.as_ptr(),
                wide("Master Duel 助手托盘").as_ptr(),
                0,
                0,
                0,
                0,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                instance,
                (&*state as *const TrayState).cast_mut().cast(),
            )
        };
        let setup = if window.is_null() {
            Err(error("无法创建托盘窗口"))
        } else if unsafe { SetTimer(window, TIMER_ID, 1000, None) } == 0 {
            Err(error("无法启动托盘事件循环"))
        } else if !state.add_icon() {
            Err("无法添加系统托盘图标，请确认 Windows 任务栏正在运行".into())
        } else {
            Ok((window as usize, unsafe { GetCurrentThreadId() }))
        };
        let initialized = setup.is_ok();
        let receiver_alive = ready.send(setup).is_ok();
        if initialized && receiver_alive {
            // SAFETY: MSG is a plain output structure, initialized before Win32 writes it.
            let mut message: Message = unsafe { std::mem::zeroed() };
            while !state.stop.load(Ordering::Acquire) {
                // SAFETY: retrieves only this thread's message queue.
                let available = unsafe { GetMessageW(&mut message, ptr::null_mut(), 0, 0) };
                if available <= 0 {
                    break;
                }
                unsafe {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        }
        state.delete_icon();
        if !window.is_null() && unsafe { IsWindow(window) } != 0 {
            // SAFETY: teardown runs on the creating thread; borrowed state remains alive.
            unsafe {
                DestroyWindow(window);
            }
        }
        // SAFETY: unique class name belongs to this tray; no windows remain in that class.
        unsafe {
            UnregisterClassW(class_name.as_ptr(), instance);
        }
        // The shared IDI_APPLICATION icon is owned by Windows, so it is not destroyed.
    }

    /// Owns only this application's tray thread and icon; does not own a game window.
    pub struct TrayHandle {
        window: usize,
        thread_id: u32,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    pub fn spawn_tray(tx: Sender<TrayEvent>) -> Result<TrayHandle, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("md-coach-tray".into())
            .spawn(move || run_tray(tx, thread_stop, ready_tx))
            .map_err(|_| "无法启动助手托盘线程".to_owned())?;
        match ready_rx.recv() {
            Ok(Ok((window, thread_id))) => Ok(TrayHandle {
                window,
                thread_id,
                stop,
                thread: Some(thread),
            }),
            Ok(Err(error)) => {
                stop.store(true, Ordering::Release);
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                stop.store(true, Ordering::Release);
                let _ = thread.join();
                Err("助手托盘初始化失败".into())
            }
        }
    }

    impl Drop for TrayHandle {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            let Some(thread) = self.thread.take() else {
                return;
            };
            if !thread.is_finished() {
                let window = self.window as Handle;
                let mut pid = 0;
                // SAFETY: verify current-process and creating-thread ownership before
                // posting cancellation/close. The timer observes stop as a fallback;
                // no WM_QUIT is posted to an unrelated/recycled thread identifier.
                unsafe {
                    let tid = GetWindowThreadProcessId(window, &mut pid);
                    if pid == GetCurrentProcessId() && tid == self.thread_id {
                        PostMessageW(window, WM_CANCELMODE, 0, 0);
                        PostMessageW(window, WM_CLOSE, 0, 0);
                    }
                }
            }
            let _ = thread.join();
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn native_layouts_match_64_bit_windows_headers() {
            assert_eq!(size_of::<NotifyIconData>(), 976);
            assert_eq!(size_of::<WindowClass>(), 80);
            assert_eq!(size_of::<CreateStruct>(), 80);
            assert_eq!(size_of::<Message>(), 48);
            assert_eq!(size_of::<ProcessEntry>(), 568);
            assert_eq!(size_of::<MonitorInfo>(), 40);
        }

        #[test]
        fn registration_requires_our_process_ui_thread_and_exact_root_title() {
            let title: Vec<u16> = OVERLAY_TITLE.encode_utf16().collect();
            assert!(registration_allowed(10, 20, 10, 20, &title));
            assert!(!registration_allowed(10, 20, 11, 20, &title));
            assert!(!registration_allowed(10, 20, 10, 21, &title));
            assert!(!registration_allowed(0, 0, 0, 0, &title));
            assert!(!registration_allowed(
                10,
                20,
                10,
                20,
                &wide("Master Duel 助手托盘")
            ));
            let wrong: Vec<u16> = "Master Duel 对局助手 - other".encode_utf16().collect();
            assert!(!registration_allowed(10, 20, 10, 20, &wrong));
        }

        #[test]
        fn clearing_registration_needs_no_window_or_message_loop() {
            OVERLAY_WINDOW.store(123, Ordering::Release);
            assert!(register_overlay_window(0));
            assert_eq!(OVERLAY_WINDOW.load(Ordering::Acquire), 0);
            assert!(own_overlay().is_none());
        }

        #[test]
        fn control_events_round_trip_reset_and_close_without_any_window() {
            // A unique test-only key avoids controlling a live project receiver.
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let key = format!("{:016x}{nonce:032x}", std::process::id());
            assert!(!send_control(&key, TrayEvent::Show));
            let receiver = control_receiver(&key).unwrap();
            assert_eq!(receiver.poll(), None);
            for event in [TrayEvent::Show, TrayEvent::Hide, TrayEvent::Exit] {
                assert!(send_control(&key, event));
                assert_eq!(receiver.poll(), Some(event));
                assert_eq!(receiver.poll(), None);
            }
            assert!(send_control(&key, TrayEvent::Show));
            assert!(send_control(&key, TrayEvent::Exit));
            assert_eq!(receiver.poll(), Some(TrayEvent::Exit));
            assert_eq!(receiver.poll(), Some(TrayEvent::Show));
            drop(receiver);
            assert!(!send_control(&key, TrayEvent::Exit));
        }
    }
}

#[cfg(not(all(windows, target_pointer_width = "64")))]
mod implementation {
    use super::{DockingOutcome, GameWindow, Sender, TrayEvent};

    pub struct TrayHandle;
    pub struct ControlReceiver;
    impl ControlReceiver {
        pub fn poll(&self) -> Option<TrayEvent> {
            None
        }
    }
    pub fn control_receiver(_key: &str) -> Result<ControlReceiver, String> {
        Err("助手控制事件仅支持64位Windows".into())
    }
    pub fn send_control(_key: &str, _event: TrayEvent) -> bool {
        false
    }
    pub fn find_game() -> Option<(u32, GameWindow)> {
        None
    }
    pub fn is_game_running() -> bool {
        false
    }
    pub fn game_or_overlay_foreground(_game_pid: u32) -> bool {
        false
    }
    pub fn spawn_tray(_tx: Sender<TrayEvent>) -> Result<TrayHandle, String> {
        Err("桌面托盘与窗口贴靠仅支持 64 位 Windows".into())
    }
    pub fn position_overlay(_game: &GameWindow, _visible: bool) -> DockingOutcome {
        DockingOutcome::Unavailable
    }
    pub fn register_overlay_window(hwnd: u64) -> bool {
        hwnd == 0
    }
    pub fn request_close_overlay() {}
    pub fn show_overlay() {}
    pub fn hide_overlay() {}
    pub fn set_overlay_visibility(_visible: bool) {}
}

pub use implementation::{
    control_receiver, find_game, game_or_overlay_foreground, hide_overlay, is_game_running,
    position_overlay, register_overlay_window, request_close_overlay, send_control,
    set_overlay_visibility, show_overlay, spawn_tray, ControlReceiver, TrayHandle,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_keys_cannot_escape_the_fixed_project_event_namespace() {
        let key = "Ab".repeat(10);
        let names = control_names(&key).unwrap();
        let normalized = key.to_ascii_lowercase();
        assert_eq!(names[0], format!("Local\\md-coach-{normalized}-show"));
        assert_eq!(names[1], format!("Local\\md-coach-{normalized}-hide"));
        assert_eq!(names[2], format!("Local\\md-coach-{normalized}-exit"));
        for invalid in [
            "",
            "abc",
            "Global\\12345678901234567890",
            "1234567890123456789g",
            "1234567890123456789\0",
        ] {
            assert!(control_names(invalid).is_none());
        }
        assert!(control_names(&"a".repeat(64)).is_some());
        assert!(control_names(&"a".repeat(65)).is_none());
    }

    fn monitor(left: i32, top: i32, right: i32, bottom: i32, dpi: u32) -> DockMonitor {
        DockMonitor {
            left,
            top,
            right,
            bottom,
            dpi,
            frame_width: 0,
            frame_height: 0,
        }
    }

    fn game(x: i32, y: i32, width: u32, height: u32) -> GameWindow {
        GameWindow {
            x,
            y,
            width,
            height,
            minimized: false,
        }
    }

    fn assert_outside_and_accessible(
        bounds: (i32, i32, i32, i32),
        game: &GameWindow,
        monitors: &[DockMonitor],
    ) {
        let (x, y, width, height) = bounds;
        let right = i64::from(x) + i64::from(width);
        let bottom = i64::from(y) + i64::from(height);
        let game_right = i64::from(game.x) + i64::from(game.width);
        let game_bottom = i64::from(game.y) + i64::from(game.height);
        assert!(
            right <= i64::from(game.x)
                || i64::from(x) >= game_right
                || bottom <= i64::from(game.y)
                || i64::from(y) >= game_bottom
        );
        assert!(monitors.iter().any(|m| x >= m.left
            && y >= m.top
            && right <= i64::from(m.right)
            && bottom <= i64::from(m.bottom)));
    }

    #[test]
    fn left_exterior_is_preferred_without_covering_the_game() {
        let monitors = [monitor(0, 0, 1920, 1040, 96)];
        let game = game(700, 100, 800, 700);
        let bounds = overlay_bounds(&game, &monitors).unwrap();
        assert_eq!(bounds, (310, 100, 380, 620));
        assert_outside_and_accessible(bounds, &game, &monitors);
    }

    #[test]
    fn right_exterior_is_used_when_left_has_less_than_the_minimum_width() {
        let monitors = [monitor(0, 0, 1920, 1040, 96)];
        let game = game(40, 100, 1000, 700);
        let bounds = overlay_bounds(&game, &monitors).unwrap();
        assert_eq!(bounds, (1050, 100, 380, 620));
        assert_outside_and_accessible(bounds, &game, &monitors);
    }

    #[test]
    fn adjacent_negative_monitor_uses_its_own_dpi_and_work_area() {
        let monitors = [
            monitor(0, 0, 1920, 1040, 96),
            monitor(-1920, 0, 0, 1040, 144),
        ];
        let game = game(0, 0, 1920, 1080);
        let bounds = overlay_bounds(&game, &monitors).unwrap();
        assert_eq!(bounds, (-585, 0, 570, 930));
        assert_outside_and_accessible(bounds, &game, &monitors);
    }

    #[test]
    fn vertically_adjacent_monitor_is_an_exterior_fallback() {
        let monitors = [
            monitor(0, 0, 1920, 1040, 96),
            monitor(0, -1080, 1920, 0, 96),
        ];
        let game = game(0, 0, 1920, 1080);
        let bounds = overlay_bounds(&game, &monitors).unwrap();
        assert_eq!(bounds, (0, -630, 380, 620));
        assert_outside_and_accessible(bounds, &game, &monitors);
    }

    #[test]
    fn negative_game_coordinates_and_taskbar_work_area_stay_accessible() {
        let monitors = [monitor(-1920, -80, 0, 800, 96)];
        let game = game(-1000, 500, 900, 500);
        let bounds = overlay_bounds(&game, &monitors).unwrap();
        assert_eq!(bounds, (-1390, 180, 380, 620));
        assert_outside_and_accessible(bounds, &game, &monitors);
    }

    #[test]
    fn fullscreen_without_exterior_space_never_produces_an_inside_or_offscreen_position() {
        let game = game(0, 0, 1920, 1080);
        assert_eq!(
            overlay_bounds(&game, &[monitor(0, 0, 1920, 1040, 96)]),
            None
        );
        assert_eq!(overlay_bounds(&game, &[]), None);
        let spanning = super::GameWindow {
            x: -1920,
            width: 3840,
            ..game
        };
        assert_eq!(
            overlay_bounds(
                &spanning,
                &[
                    monitor(-1920, 0, 0, 1040, 96),
                    monitor(0, 0, 1920, 1040, 96)
                ]
            ),
            None
        );
        let minimized = super::GameWindow {
            minimized: true,
            ..game
        };
        assert_eq!(
            overlay_bounds(&minimized, &[monitor(-1920, 0, 0, 1040, 96)]),
            None
        );
    }

    #[test]
    fn minimum_inner_size_includes_frame_and_can_shrink_only_outside() {
        let mut work = monitor(0, 0, 1920, 600, 120);
        work.frame_width = 20;
        work.frame_height = 50;
        let game = game(450, 20, 1000, 800);
        let bounds = overlay_bounds(&game, &[work]).unwrap();
        // Left width 437 = 450 - round(10 * 1.25); minimum outer width is 420.
        assert_eq!(bounds, (0, 0, 437, 600));
        assert!(bounds.2 >= 400 + 20 && bounds.3 >= 500 + 50);
        assert_outside_and_accessible(bounds, &game, &[work]);
        work.bottom = 549; // Below 400 logical points plus frame: do not force it.
        assert_eq!(overlay_bounds(&game, &[work]), None);
    }
}
