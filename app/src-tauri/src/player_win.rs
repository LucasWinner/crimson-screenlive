//! Native child surface inside the Tauri "player" window so GStreamer's
//! D3D11/D3D12 VideoOverlay renders hardware video above WebView2 in the top
//! area while keeping the bottom 48px HTML control bar interactive.
//! In fullscreen mode, the control bar auto-hides after idle and reappears
//! when the cursor moves near the bottom edge of the screen.

#[cfg(windows)]
pub const BAR_HEIGHT_LOGICAL: f64 = 48.0;

#[cfg(windows)]
mod imp {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, Once, OnceLock};
    use std::time::{Duration, Instant};

    use windows::core::w;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{GetStockObject, BLACK_BRUSH, HBRUSH};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, GetCapture, VK_LBUTTON};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, GetCursorPos, GetForegroundWindow, GetWindowRect, IsChild,
        IsWindowVisible, KillTimer, PostMessageW, RegisterClassW, SetForegroundWindow, SetTimer,
        SetWindowPos, WindowFromPoint, CS_HREDRAW, CS_VREDRAW, HWND_TOP, MA_NOACTIVATE,
        SWP_NOACTIVATE, WM_APP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCDESTROY, WM_SETFOCUS,
        WM_TIMER, WNDCLASSW, WS_CHILD, WS_CLIPSIBLINGS, WS_VISIBLE,
    };

    use super::BAR_HEIGHT_LOGICAL;

    const HOVER_TIMER_ID: usize = 1;
    const HOVER_POLL_MS: u32 = 80;
    const HIDE_DELAY: Duration = Duration::from_millis(1800);
    const WM_SYNC_TIMER: u32 = WM_APP + 1;

    struct LayoutState {
        width: u32,
        height: u32,
        scale: f64,
        fullscreen: bool,
        bar_visible: bool,
        last_hover_at: Option<Instant>,
    }

    struct SurfaceInner {
        parent_hwnd: usize,
        child_hwnd: usize,
        state: Mutex<LayoutState>,
    }

    #[derive(Clone)]
    pub struct PlayerSurface {
        inner: Arc<SurfaceInner>,
    }

    static REGISTER: Once = Once::new();
    static SURFACES: OnceLock<Mutex<HashMap<usize, Arc<SurfaceInner>>>> = OnceLock::new();

    fn registry() -> &'static Mutex<HashMap<usize, Arc<SurfaceInner>>> {
        SURFACES.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn apply_layout(child_hwnd: usize, width: u32, height: u32, scale: f64, fullscreen: bool, bar_visible: bool) {
        let bar = if fullscreen && !bar_visible {
            0
        } else {
            (BAR_HEIGHT_LOGICAL * scale).round() as i32
        };
        let vid_h = (height as i32 - bar).max(1);
        unsafe {
            let _ = SetWindowPos(
                HWND(child_hwnd as *mut core::ffi::c_void),
                Some(HWND_TOP),
                0,
                0,
                width as i32,
                vid_h,
                SWP_NOACTIVATE,
            );
        }
    }

    fn tick_hover(inner: &SurfaceInner) {
        let child = HWND(inner.child_hwnd as *mut core::ffi::c_void);
        let parent = HWND(inner.parent_hwnd as *mut core::ffi::c_void);
        let mut st = inner.state.lock().unwrap();
        if !st.fullscreen {
            let was_hidden = !st.bar_visible;
            st.bar_visible = true;
            st.last_hover_at = None;
            let (w, h, s) = (st.width, st.height, st.scale);
            drop(st);
            unsafe {
                let _ = KillTimer(Some(child), HOVER_TIMER_ID);
            }
            if was_hidden {
                apply_layout(inner.child_hwnd, w, h, s, false, true);
            }
            return;
        }
        if !unsafe { IsWindowVisible(parent).as_bool() } {
            return;
        }

        let mut rect = RECT::default();
        let mut pt = POINT::default();
        let have_cursor = unsafe {
            GetWindowRect(parent, &mut rect).is_ok() && GetCursorPos(&mut pt).is_ok()
        };

        let (hover_bottom, dragging_bar) = if have_cursor {
            let bar_px = (BAR_HEIGHT_LOGICAL * st.scale).round() as i32;
            let trigger_px = if st.bar_visible { bar_px + 24 } else { bar_px.max(36) };
            let in_window_x = pt.x >= rect.left && pt.x < rect.right;
            let near_bottom = in_window_x && pt.y >= rect.bottom - trigger_px && pt.y <= rect.bottom;
            let under = unsafe { WindowFromPoint(pt) };
            let own_window = under == parent || under == child || unsafe { IsChild(parent, under).as_bool() };
            let capture = unsafe { GetCapture() };
            let lbutton_down = (unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } as u16 & 0x8000) != 0;
            let dragging = st.bar_visible
                && lbutton_down
                && !capture.is_invalid()
                && (capture == parent || unsafe { IsChild(parent, capture).as_bool() });
            (near_bottom && own_window, dragging)
        } else {
            (false, false)
        };

        if hover_bottom || dragging_bar {
            st.last_hover_at = Some(Instant::now());
            if !st.bar_visible {
                st.bar_visible = true;
                let (w, h, s) = (st.width, st.height, st.scale);
                drop(st);
                apply_layout(inner.child_hwnd, w, h, s, true, true);
            }
        } else if st.bar_visible && st.last_hover_at.is_none_or(|t| t.elapsed() >= HIDE_DELAY) {
            st.bar_visible = false;
            let (w, h, s) = (st.width, st.height, st.scale);
            drop(st);
            apply_layout(inner.child_hwnd, w, h, s, true, false);
        }
    }

    unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match msg {
            WM_TIMER if wp.0 == HOVER_TIMER_ID => {
                let inner = registry().lock().unwrap().get(&(hwnd.0 as usize)).cloned();
                if let Some(inner) = inner {
                    tick_hover(&inner);
                }
                LRESULT(0)
            }
            WM_SYNC_TIMER => {
                if wp.0 != 0 {
                    let _ = SetTimer(Some(hwnd), HOVER_TIMER_ID, HOVER_POLL_MS, None);
                } else {
                    let _ = KillTimer(Some(hwnd), HOVER_TIMER_ID);
                }
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let inner = registry().lock().unwrap().get(&(hwnd.0 as usize)).cloned();
                if let Some(inner) = inner {
                    let y = ((lp.0 >> 16) & 0xffff) as u16 as i16 as i32;
                    let mut st = inner.state.lock().unwrap();
                    if st.fullscreen {
                        let bar_px = (BAR_HEIGHT_LOGICAL * st.scale).round() as i32;
                        let trigger_px = if st.bar_visible { bar_px + 24 } else { bar_px.max(36) };
                        if y >= st.height as i32 - trigger_px {
                            st.last_hover_at = Some(Instant::now());
                            if !st.bar_visible {
                                st.bar_visible = true;
                                let (w, h, s) = (st.width, st.height, st.scale);
                                drop(st);
                                apply_layout(inner.child_hwnd, w, h, s, true, true);
                            }
                        }
                    }
                }
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_MOUSEACTIVATE => {
                let inner = registry().lock().unwrap().get(&(hwnd.0 as usize)).cloned();
                if let Some(inner) = inner {
                    let parent = HWND(inner.parent_hwnd as *mut core::ffi::c_void);
                    if GetForegroundWindow() != parent {
                        let _ = SetForegroundWindow(parent);
                    }
                    // Keep keyboard focus on the parent WebView2 so shortcuts
                    // (F11, Alt+Enter, Esc, M) keep working after clicking video.
                    return LRESULT(MA_NOACTIVATE as isize);
                }
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_SETFOCUS => {
                let inner = registry().lock().unwrap().get(&(hwnd.0 as usize)).cloned();
                if let Some(inner) = inner {
                    let parent = HWND(inner.parent_hwnd as *mut core::ffi::c_void);
                    let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(parent));
                    return LRESULT(0);
                }
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_NCDESTROY => {
                let _ = KillTimer(Some(hwnd), HOVER_TIMER_ID);
                registry().lock().unwrap().remove(&(hwnd.0 as usize));
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }

    impl PlayerSurface {
        pub fn create(win: &tauri::WebviewWindow) -> Option<Self> {
            let parent_raw = win.hwnd().ok()?.0;
            let parent = HWND(parent_raw);
            let size = win.inner_size().ok()?;
            let scale = win.scale_factor().unwrap_or(1.0);
            let bar = (BAR_HEIGHT_LOGICAL * scale).round() as i32;
            let vid_h = (size.height as i32 - bar).max(1);

            unsafe {
                let hinst = GetModuleHandleW(None).ok()?;
                let class_name = w!("CrimsonPlayerSurface");
                REGISTER.call_once(|| {
                    let wc = WNDCLASSW {
                        style: CS_HREDRAW | CS_VREDRAW,
                        lpfnWndProc: Some(wnd_proc),
                        hInstance: hinst.into(),
                        hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
                        lpszClassName: class_name,
                        ..Default::default()
                    };
                    let _ = RegisterClassW(&wc);
                });
                let child = CreateWindowExW(
                    Default::default(),
                    class_name,
                    w!(""),
                    WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS,
                    0,
                    0,
                    size.width as i32,
                    vid_h,
                    Some(parent),
                    None,
                    Some(hinst.into()),
                    None,
                )
                .ok()?;
                let child_hwnd = child.0 as usize;
                let inner = Arc::new(SurfaceInner {
                    parent_hwnd: parent_raw as usize,
                    child_hwnd,
                    state: Mutex::new(LayoutState {
                        width: size.width,
                        height: size.height,
                        scale,
                        fullscreen: false,
                        bar_visible: true,
                        last_hover_at: None,
                    }),
                });
                registry().lock().unwrap().insert(child_hwnd, inner.clone());
                apply_layout(child_hwnd, size.width, size.height, scale, false, true);
                Some(Self { inner })
            }
        }

        pub fn sync(&self, fullscreen: bool, width: u32, height: u32, scale_factor: f64) {
            let (changed, bar_visible) = {
                let mut st = self.inner.state.lock().unwrap();
                st.width = width;
                st.height = height;
                st.scale = scale_factor;
                let changed = st.fullscreen != fullscreen;
                if changed {
                    st.fullscreen = fullscreen;
                    st.bar_visible = true;
                    st.last_hover_at = fullscreen.then(Instant::now);
                } else if !fullscreen {
                    st.bar_visible = true;
                    st.last_hover_at = None;
                }
                (changed, st.bar_visible)
            };
            if changed {
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(self.inner.child_hwnd as *mut core::ffi::c_void)),
                        WM_SYNC_TIMER,
                        WPARAM(usize::from(fullscreen)),
                        LPARAM(0),
                    );
                }
            }
            apply_layout(self.inner.child_hwnd, width, height, scale_factor, fullscreen, bar_visible);
        }

        pub fn set_fullscreen(&self, fullscreen: bool) {
            let (w, h, s) = {
                let st = self.inner.state.lock().unwrap();
                (st.width, st.height, st.scale)
            };
            self.sync(fullscreen, w, h, s);
        }

        pub fn hwnd(&self) -> usize {
            self.inner.child_hwnd
        }
    }
}

#[cfg(not(windows))]
mod imp {
    #[derive(Clone, Copy)]
    pub struct PlayerSurface;

    impl PlayerSurface {
        pub fn create(_win: &tauri::WebviewWindow) -> Option<Self> {
            None
        }

        pub fn sync(&self, _fullscreen: bool, _width: u32, _height: u32, _scale_factor: f64) {}

        pub fn set_fullscreen(&self, _fullscreen: bool) {}

        pub fn hwnd(&self) -> usize {
            0
        }
    }
}

pub use imp::PlayerSurface;
