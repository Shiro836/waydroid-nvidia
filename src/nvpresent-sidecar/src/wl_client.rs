use std::ffi::{c_char, c_void, CString};

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WlPresentEvent {
    pub tv_ns: u64,
    pub refresh_ns: u32,
    pub flags: u32,
    pub seq: u64,
    pub commit_ns: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct NvpInputCbs {
    pub pointer_enter: Option<extern "C" fn(*mut c_void, f64, f64)>,
    pub pointer_leave: Option<extern "C" fn(*mut c_void)>,
    pub pointer_motion: Option<extern "C" fn(*mut c_void, f64, f64)>,
    pub pointer_button: Option<extern "C" fn(*mut c_void, u32, u32)>,
    pub pointer_axis: Option<extern "C" fn(*mut c_void, u32, f64)>,
    pub pointer_axis_source: Option<extern "C" fn(*mut c_void, u32)>,
    pub pointer_axis_stop: Option<extern "C" fn(*mut c_void, u32)>,
    pub pointer_axis_discrete: Option<extern "C" fn(*mut c_void, u32, i32)>,
    pub pointer_frame: Option<extern "C" fn(*mut c_void)>,

    pub keyboard_keymap: Option<extern "C" fn(*mut c_void, u32, i32, u32)>,
    pub keyboard_enter: Option<extern "C" fn(*mut c_void)>,
    pub keyboard_leave: Option<extern "C" fn(*mut c_void)>,
    pub keyboard_key: Option<extern "C" fn(*mut c_void, u32, u32)>,
    pub keyboard_modifiers: Option<extern "C" fn(*mut c_void, u32, u32, u32, u32)>,
    pub keyboard_repeat_info: Option<extern "C" fn(*mut c_void, i32, i32)>,

    pub touch_down: Option<extern "C" fn(*mut c_void, i32, f64, f64)>,
    pub touch_up: Option<extern "C" fn(*mut c_void, i32)>,
    pub touch_motion: Option<extern "C" fn(*mut c_void, i32, f64, f64)>,
    pub touch_frame: Option<extern "C" fn(*mut c_void)>,
    pub touch_cancel: Option<extern "C" fn(*mut c_void)>,
}

#[repr(C)]
pub struct WlClientWindowRaw {
    _private: [u8; 0],
}

#[repr(C)]
pub struct DmabufProducerRaw {
    _private: [u8; 0],
}

extern "C" {
    fn nvp_wl_win_create(
        display_name: *const c_char,
        title: *const c_char,
        width: u32,
        height: u32,
        fullscreen: bool,
    ) -> *mut WlClientWindowRaw;
    fn nvp_wl_win_get_display(w: *mut WlClientWindowRaw) -> *mut c_void;
    fn nvp_wl_win_get_surface(w: *mut WlClientWindowRaw) -> *mut c_void;
    fn nvp_wl_win_get_width(w: *mut WlClientWindowRaw) -> u32;
    fn nvp_wl_win_get_height(w: *mut WlClientWindowRaw) -> u32;
    fn nvp_wl_win_get_output_width(w: *mut WlClientWindowRaw) -> i32;
    fn nvp_wl_win_get_output_height(w: *mut WlClientWindowRaw) -> i32;
    fn nvp_wl_win_get_output_refresh_mhz(w: *mut WlClientWindowRaw) -> i32;
    fn nvp_wl_win_get_presentation_clock_id(w: *mut WlClientWindowRaw) -> u32;
    fn nvp_wl_win_is_closed(w: *mut WlClientWindowRaw) -> bool;
    fn nvp_wl_win_take_resize(w: *mut WlClientWindowRaw, out_w: *mut u32, out_h: *mut u32) -> bool;
    fn nvp_wl_win_arm_presentation_feedback(w: *mut WlClientWindowRaw);
    fn nvp_wl_win_dispatch_nonblock(w: *mut WlClientWindowRaw) -> i32;
    fn nvp_wl_win_roundtrip(w: *mut WlClientWindowRaw);
    fn nvp_wl_win_get_present_events(
        w: *mut WlClientWindowRaw,
        out: *mut WlPresentEvent,
        cap: u32,
    ) -> u32;
    fn nvp_wl_win_get_discarded_count(w: *mut WlClientWindowRaw) -> u32;
    fn nvp_wl_win_set_input_callbacks(
        w: *mut WlClientWindowRaw,
        cbs: *const NvpInputCbs,
        user_data: *mut c_void,
    );
    fn nvp_wl_win_destroy(w: *mut WlClientWindowRaw);

    fn dmabuf_producer_connect(socket_name: *const c_char) -> *mut DmabufProducerRaw;
    fn dmabuf_producer_create_buffer(
        p: *mut DmabufProducerRaw,
        fd: i32,
        width: u32,
        height: u32,
        stride: u32,
        offset: u32,
        drm_format: u32,
        modifier: u64,
    ) -> *mut c_void;
    fn dmabuf_producer_attach_shm_subsurface(
        p: *mut DmabufProducerRaw,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    ) -> bool;
    fn dmabuf_producer_commit(
        p: *mut DmabufProducerRaw,
        wl_buffer: *mut c_void,
        width: u32,
        height: u32,
        acquire_fence_fd: i32,
        request_release: bool,
    );
    fn dmabuf_producer_get_stats(
        p: *mut DmabufProducerRaw,
        out_cfg_w: *mut u32,
        out_cfg_h: *mut u32,
        out_cfg_count: *mut u32,
        out_fenced_rel: *mut u32,
        out_immed_rel: *mut u32,
    );
    fn dmabuf_producer_destroy_buffer(wl_buffer: *mut c_void);
    fn dmabuf_producer_destroy(p: *mut DmabufProducerRaw);
}

pub struct WlClientWindow {
    raw: *mut WlClientWindowRaw,
}

impl WlClientWindow {
    pub fn connect(
        display_name: Option<&str>,
        title: &str,
        width: u32,
        height: u32,
        fullscreen: bool,
    ) -> Result<Self, String> {
        let c_disp = display_name.map(|s| CString::new(s).expect("NUL in display name"));
        let c_title = CString::new(title).expect("NUL in title");
        let raw = unsafe {
            nvp_wl_win_create(
                c_disp.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
                c_title.as_ptr(),
                width,
                height,
                fullscreen,
            )
        };
        if raw.is_null() {
            return Err("failed to connect to host Wayland display or bind xdg_wm_base".into());
        }
        Ok(Self { raw })
    }

    pub fn display_ptr(&self) -> *mut c_void {
        unsafe { nvp_wl_win_get_display(self.raw) }
    }

    pub fn surface_ptr(&self) -> *mut c_void {
        unsafe { nvp_wl_win_get_surface(self.raw) }
    }

    pub fn width(&self) -> u32 {
        unsafe { nvp_wl_win_get_width(self.raw) }
    }

    pub fn height(&self) -> u32 {
        unsafe { nvp_wl_win_get_height(self.raw) }
    }

    pub fn output_width(&self) -> u32 {
        unsafe { nvp_wl_win_get_output_width(self.raw).max(0) as u32 }
    }

    pub fn output_height(&self) -> u32 {
        unsafe { nvp_wl_win_get_output_height(self.raw).max(0) as u32 }
    }

    pub fn output_refresh_hz(&self) -> f64 {
        unsafe { nvp_wl_win_get_output_refresh_mhz(self.raw) as f64 / 1000.0 }
    }

    pub fn presentation_clock_id(&self) -> u32 {
        unsafe { nvp_wl_win_get_presentation_clock_id(self.raw) }
    }

    pub fn is_closed(&self) -> bool {
        unsafe { nvp_wl_win_is_closed(self.raw) }
    }

    pub fn take_resize(&self) -> Option<(u32, u32)> {
        let mut w = 0u32;
        let mut h = 0u32;
        if unsafe { nvp_wl_win_take_resize(self.raw, &mut w, &mut h) } {
            Some((w, h))
        } else {
            None
        }
    }

    pub fn arm_presentation_feedback(&self) {
        unsafe { nvp_wl_win_arm_presentation_feedback(self.raw) }
    }

    pub fn dispatch_nonblock(&self) {
        unsafe {
            let _ = nvp_wl_win_dispatch_nonblock(self.raw);
        }
    }

    pub fn roundtrip(&self) {
        unsafe { nvp_wl_win_roundtrip(self.raw) }
    }

    pub fn present_events(&self) -> Vec<WlPresentEvent> {
        let mut buf = vec![WlPresentEvent::default(); 4096];
        let n = unsafe { nvp_wl_win_get_present_events(self.raw, buf.as_mut_ptr(), buf.len() as u32) };
        buf.truncate(n as usize);
        buf
    }

    pub fn discarded_count(&self) -> u32 {
        unsafe { nvp_wl_win_get_discarded_count(self.raw) }
    }

    pub fn set_input_callbacks(&self, cbs: &NvpInputCbs, user_data: *mut c_void) {
        unsafe { nvp_wl_win_set_input_callbacks(self.raw, cbs, user_data) };
    }
}

impl Drop for WlClientWindow {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { nvp_wl_win_destroy(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ProducerStats {
    pub configured_width: u32,
    pub configured_height: u32,
    pub configure_count: u32,
    pub fenced_releases: u32,
    pub immediate_releases: u32,
}

pub struct DmabufProducer {
    raw: *mut DmabufProducerRaw,
}

impl DmabufProducer {
    pub fn connect(socket_name: &str) -> Result<Self, String> {
        let c_sock = CString::new(socket_name).expect("NUL in socket name");
        let raw = unsafe { dmabuf_producer_connect(c_sock.as_ptr()) };
        if raw.is_null() {
            return Err(format!("failed to connect dmabuf producer to {socket_name}"));
        }
        Ok(Self { raw })
    }

    pub fn create_buffer(
        &self,
        fd: i32,
        width: u32,
        height: u32,
        stride: u32,
        offset: u32,
        drm_format: u32,
        modifier: u64,
    ) -> Result<*mut c_void, String> {
        let buf = unsafe {
            dmabuf_producer_create_buffer(
                self.raw, fd, width, height, stride, offset, drm_format, modifier,
            )
        };
        if buf.is_null() {
            return Err("zwp_linux_buffer_params_v1_create_immed failed".into());
        }
        Ok(buf)
    }

    pub fn attach_shm_subsurface(&self, x: i32, y: i32, width: u32, height: u32) -> bool {
        unsafe { dmabuf_producer_attach_shm_subsurface(self.raw, x, y, width, height) }
    }

    pub fn commit(
        &self,
        wl_buffer: *mut c_void,
        width: u32,
        height: u32,
        acquire_fence_fd: i32,
        request_release: bool,
    ) {
        unsafe {
            dmabuf_producer_commit(
                self.raw,
                wl_buffer,
                width,
                height,
                acquire_fence_fd,
                request_release,
            )
        };
    }

    pub fn stats(&self) -> ProducerStats {
        let mut st = ProducerStats::default();
        unsafe {
            dmabuf_producer_get_stats(
                self.raw,
                &mut st.configured_width,
                &mut st.configured_height,
                &mut st.configure_count,
                &mut st.fenced_releases,
                &mut st.immediate_releases,
            );
        }
        st
    }

    pub fn destroy_buffer(wl_buffer: *mut c_void) {
        unsafe { dmabuf_producer_destroy_buffer(wl_buffer) };
    }
}

impl Drop for DmabufProducer {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { dmabuf_producer_destroy(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}
