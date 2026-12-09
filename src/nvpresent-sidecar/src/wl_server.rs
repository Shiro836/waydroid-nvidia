use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::{Arc, Mutex};

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct WlSrvFrame {
    pub buffer_id: u64,
    pub fd: i32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub offset: u32,
    pub drm_format: u32,
    pub modifier: u64,
    pub acquire_fence_fd: i32,
    pub is_shm: bool,
    pub shm_rgba: *mut u8,
    pub shm_len: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct WlSrvOverlay {
    pub active: bool,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub generation: u64,
    pub rgba_ptr: *const u8,
    pub rgba_len: u32,
}

impl Default for WlSrvOverlay {
    fn default() -> Self {
        Self {
            active: false,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            generation: 0,
            rgba_ptr: std::ptr::null(),
            rgba_len: 0,
        }
    }
}

#[repr(C)]
pub struct WlSrvStateRaw {
    _private: [u8; 0],
}

type DestroyCb = extern "C" fn(*mut c_void, u64);

extern "C" {
    fn wl_srv_create(
        socket_name: *const c_char,
        guest_w: u32,
        guest_h: u32,
        guest_refresh_mhz: i32,
        modifiers: *const u64,
        modifier_count: u32,
        advertise_subcompositor: bool,
        destroy_cb: DestroyCb,
        user_data: *mut c_void,
    ) -> *mut WlSrvStateRaw;
    fn wl_srv_socket_name(srv: *mut WlSrvStateRaw) -> *const c_char;
    fn wl_srv_dispatch(srv: *mut WlSrvStateRaw, timeout_ms: i32) -> i32;
    fn wl_srv_pop_frame(
        srv: *mut WlSrvStateRaw,
        out: *mut WlSrvFrame,
        out_wl_buf_res: *mut *mut c_void,
        out_release_res: *mut *mut c_void,
    ) -> bool;
    fn wl_srv_free_shm_pixels(ptr: *mut u8);
    fn wl_srv_get_overlay(srv: *mut WlSrvStateRaw, out: *mut WlSrvOverlay);
    fn wl_srv_release_buffer(srv: *mut WlSrvStateRaw, wl_buf_res: *mut c_void);
    fn wl_srv_send_fenced_release(srv: *mut WlSrvStateRaw, release_res: *mut c_void, fence_fd: i32);
    fn wl_srv_reconfigure(srv: *mut WlSrvStateRaw, guest_w: u32, guest_h: u32);
    fn wl_srv_notify_presented(srv: *mut WlSrvStateRaw, tv_ns: u64, refresh_ns: u32, seq: u64);

    fn wl_srv_forward_pointer_enter(srv: *mut WlSrvStateRaw, gx: f64, gy: f64);
    fn wl_srv_forward_pointer_leave(srv: *mut WlSrvStateRaw);
    fn wl_srv_forward_pointer_motion(srv: *mut WlSrvStateRaw, gx: f64, gy: f64);
    fn wl_srv_forward_pointer_button(srv: *mut WlSrvStateRaw, button: u32, state: u32);
    fn wl_srv_forward_pointer_axis(srv: *mut WlSrvStateRaw, axis: u32, value: f64);
    fn wl_srv_forward_pointer_axis_source(srv: *mut WlSrvStateRaw, source: u32);
    fn wl_srv_forward_pointer_axis_stop(srv: *mut WlSrvStateRaw, axis: u32);
    fn wl_srv_forward_pointer_axis_discrete(srv: *mut WlSrvStateRaw, axis: u32, discrete: i32);
    fn wl_srv_forward_pointer_frame(srv: *mut WlSrvStateRaw);

    fn wl_srv_forward_keyboard_keymap(srv: *mut WlSrvStateRaw, format: u32, fd: i32, size: u32);
    fn wl_srv_forward_keyboard_enter(srv: *mut WlSrvStateRaw);
    fn wl_srv_forward_keyboard_leave(srv: *mut WlSrvStateRaw);
    fn wl_srv_forward_keyboard_key(srv: *mut WlSrvStateRaw, key: u32, state: u32);
    fn wl_srv_forward_keyboard_modifiers(
        srv: *mut WlSrvStateRaw,
        depressed: u32,
        latched: u32,
        locked: u32,
        group: u32,
    );
    fn wl_srv_forward_keyboard_repeat_info(srv: *mut WlSrvStateRaw, rate: i32, delay: i32);

    fn wl_srv_forward_touch_down(srv: *mut WlSrvStateRaw, id: i32, gx: f64, gy: f64);
    fn wl_srv_forward_touch_up(srv: *mut WlSrvStateRaw, id: i32);
    fn wl_srv_forward_touch_motion(srv: *mut WlSrvStateRaw, id: i32, gx: f64, gy: f64);
    fn wl_srv_forward_touch_frame(srv: *mut WlSrvStateRaw);
    fn wl_srv_forward_touch_cancel(srv: *mut WlSrvStateRaw);

    fn wl_srv_destroy(srv: *mut WlSrvStateRaw);
}

extern "C" fn on_buffer_destroyed(user_data: *mut c_void, buffer_id: u64) {
    if user_data.is_null() {
        return;
    }
    let retired = unsafe { &*(user_data as *const Mutex<Vec<u64>>) };
    if let Ok(mut guard) = retired.lock() {
        guard.push(buffer_id);
    }
}

pub struct WlProxyServer {
    raw: *mut WlSrvStateRaw,
    retired_buffers: Arc<Mutex<Vec<u64>>>,
    retired_raw_ptr: *const Mutex<Vec<u64>>,
}

impl WlProxyServer {
    pub fn start(
        socket_name: Option<&str>,
        guest_w: u32,
        guest_h: u32,
        guest_refresh_mhz: i32,
        modifiers: &[u64],
        advertise_subcompositor: bool,
    ) -> Result<Self, String> {
        let c_sock = socket_name.map(|s| CString::new(s).expect("NUL in socket name"));
        let retired = Arc::new(Mutex::new(Vec::new()));
        let retired_raw_ptr = Arc::into_raw(Arc::clone(&retired));
        let raw = unsafe {
            wl_srv_create(
                c_sock.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
                guest_w,
                guest_h,
                guest_refresh_mhz,
                modifiers.as_ptr(),
                modifiers.len() as u32,
                advertise_subcompositor,
                on_buffer_destroyed,
                retired_raw_ptr as *mut c_void,
            )
        };
        if raw.is_null() {
            unsafe {
                let _ = Arc::from_raw(retired_raw_ptr);
            }
            return Err("wl_srv_create failed (check XDG_RUNTIME_DIR and socket name)".into());
        }
        Ok(Self {
            raw,
            retired_buffers: retired,
            retired_raw_ptr,
        })
    }

    pub fn socket_name(&self) -> String {
        unsafe { CStr::from_ptr(wl_srv_socket_name(self.raw)) }
            .to_string_lossy()
            .into_owned()
    }

    pub fn dispatch(&self, timeout_ms: i32) {
        unsafe {
            let _ = wl_srv_dispatch(self.raw, timeout_ms);
        }
    }

    pub fn pop_frame(&self) -> Option<(WlSrvFrame, *mut c_void, *mut c_void)> {
        let mut frame = WlSrvFrame {
            buffer_id: 0,
            fd: -1,
            width: 0,
            height: 0,
            stride: 0,
            offset: 0,
            drm_format: 0,
            modifier: 0,
            acquire_fence_fd: -1,
            is_shm: false,
            shm_rgba: std::ptr::null_mut(),
            shm_len: 0,
        };
        let mut buf_res: *mut c_void = std::ptr::null_mut();
        let mut rel_res: *mut c_void = std::ptr::null_mut();
        let ok = unsafe { wl_srv_pop_frame(self.raw, &mut frame, &mut buf_res, &mut rel_res) };
        if ok {
            Some((frame, buf_res, rel_res))
        } else {
            None
        }
    }

    pub fn free_shm_pixels(ptr: *mut u8) {
        if !ptr.is_null() {
            unsafe { wl_srv_free_shm_pixels(ptr) };
        }
    }

    pub fn overlay(&self) -> WlSrvOverlay {
        let mut ov = WlSrvOverlay::default();
        unsafe { wl_srv_get_overlay(self.raw, &mut ov) };
        ov
    }

    pub fn release_buffer(&self, wl_buf_res: *mut c_void) {
        unsafe { wl_srv_release_buffer(self.raw, wl_buf_res) };
    }

    pub fn send_fenced_release(&self, release_res: *mut c_void, fence_fd: i32) {
        unsafe { wl_srv_send_fenced_release(self.raw, release_res, fence_fd) };
    }

    pub fn reconfigure(&self, guest_w: u32, guest_h: u32) {
        unsafe { wl_srv_reconfigure(self.raw, guest_w, guest_h) };
    }

    pub fn notify_presented(&self, tv_ns: u64, refresh_ns: u32, seq: u64) {
        unsafe { wl_srv_notify_presented(self.raw, tv_ns, refresh_ns, seq) };
    }

    pub fn forward_pointer_enter(&self, gx: f64, gy: f64) {
        unsafe { wl_srv_forward_pointer_enter(self.raw, gx, gy) };
    }
    pub fn forward_pointer_leave(&self) {
        unsafe { wl_srv_forward_pointer_leave(self.raw) };
    }
    pub fn forward_pointer_motion(&self, gx: f64, gy: f64) {
        unsafe { wl_srv_forward_pointer_motion(self.raw, gx, gy) };
    }
    pub fn forward_pointer_button(&self, button: u32, state: u32) {
        unsafe { wl_srv_forward_pointer_button(self.raw, button, state) };
    }
    pub fn forward_pointer_axis(&self, axis: u32, value: f64) {
        unsafe { wl_srv_forward_pointer_axis(self.raw, axis, value) };
    }
    pub fn forward_pointer_axis_source(&self, source: u32) {
        unsafe { wl_srv_forward_pointer_axis_source(self.raw, source) };
    }
    pub fn forward_pointer_axis_stop(&self, axis: u32) {
        unsafe { wl_srv_forward_pointer_axis_stop(self.raw, axis) };
    }
    pub fn forward_pointer_axis_discrete(&self, axis: u32, discrete: i32) {
        unsafe { wl_srv_forward_pointer_axis_discrete(self.raw, axis, discrete) };
    }
    pub fn forward_pointer_frame(&self) {
        unsafe { wl_srv_forward_pointer_frame(self.raw) };
    }

    pub fn forward_keyboard_keymap(&self, format: u32, fd: i32, size: u32) {
        unsafe { wl_srv_forward_keyboard_keymap(self.raw, format, fd, size) };
    }
    pub fn forward_keyboard_enter(&self) {
        unsafe { wl_srv_forward_keyboard_enter(self.raw) };
    }
    pub fn forward_keyboard_leave(&self) {
        unsafe { wl_srv_forward_keyboard_leave(self.raw) };
    }
    pub fn forward_keyboard_key(&self, key: u32, state: u32) {
        unsafe { wl_srv_forward_keyboard_key(self.raw, key, state) };
    }
    pub fn forward_keyboard_modifiers(&self, depressed: u32, latched: u32, locked: u32, group: u32) {
        unsafe { wl_srv_forward_keyboard_modifiers(self.raw, depressed, latched, locked, group) };
    }
    pub fn forward_keyboard_repeat_info(&self, rate: i32, delay: i32) {
        unsafe { wl_srv_forward_keyboard_repeat_info(self.raw, rate, delay) };
    }

    pub fn forward_touch_down(&self, id: i32, gx: f64, gy: f64) {
        unsafe { wl_srv_forward_touch_down(self.raw, id, gx, gy) };
    }
    pub fn forward_touch_up(&self, id: i32) {
        unsafe { wl_srv_forward_touch_up(self.raw, id) };
    }
    pub fn forward_touch_motion(&self, id: i32, gx: f64, gy: f64) {
        unsafe { wl_srv_forward_touch_motion(self.raw, id, gx, gy) };
    }
    pub fn forward_touch_frame(&self) {
        unsafe { wl_srv_forward_touch_frame(self.raw) };
    }
    pub fn forward_touch_cancel(&self) {
        unsafe { wl_srv_forward_touch_cancel(self.raw) };
    }

    pub fn drain_retired_buffers(&self) -> Vec<u64> {
        let mut out = Vec::new();
        if let Ok(mut guard) = self.retired_buffers.lock() {
            std::mem::swap(&mut out, &mut *guard);
        }
        out
    }
}

impl Drop for WlProxyServer {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { wl_srv_destroy(self.raw) };
            self.raw = std::ptr::null_mut();
        }
        if !self.retired_raw_ptr.is_null() {
            unsafe {
                let _ = Arc::from_raw(self.retired_raw_ptr);
            }
            self.retired_raw_ptr = std::ptr::null();
        }
    }
}
