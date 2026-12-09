use std::collections::HashMap;
use std::ffi::c_void;
use std::io::Write;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_stop_signal(_sig: i32) {
    STOP_REQUESTED.store(true, Ordering::Relaxed);
}

extern "C" {
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
}

use nvpresent_sidecar::optical_flow::OpticalFlowGenerator;
use nvpresent_sidecar::stats::FrameStats;
use nvpresent_sidecar::vk_ctx::{format_name, VkContext, WaylandSwapchain};
use nvpresent_sidecar::vk_ffi::*;
use nvpresent_sidecar::wl_client::{NvpInputCbs, WlClientWindow};
use nvpresent_sidecar::wl_server::{WlProxyServer, WlSrvFrame};
use nvpresent_sidecar::{OVERLAY_BLEND_SPV, SGSR1_SPV};

const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258;
const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241;
const DRM_FORMAT_XBGR8888: u32 = 0x3432_4258;
const DRM_FORMAT_ABGR8888: u32 = 0x3432_4241;

#[repr(C)]
struct SgsrPush {
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    edge_threshold: f32,
    edge_sharpness: f32,
    mode: u32,
    pad: u32,
}

#[repr(C)]
struct OverlayPush {
    dst_x: i32,
    dst_y: i32,
    dst_w: u32,
    dst_h: u32,
    canvas_w: u32,
    canvas_h: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum UpscaleMode {
    Sgsr1,
    None,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FrameGenMode {
    None,
    SmoothMotion,
    OpticalFlow,
}

struct ImportedDmabuf {
    image: VkImage,
    memory: VkDeviceMemory,
    view: VkImageView,
    dset: VkDescriptorSet,
    width: u32,
    height: u32,
}

/// Reusable GPU upload target for wl_shm primary frames or subsurface overlays.
struct ShmUploadTarget {
    width: u32,
    height: u32,
    staging_buf: VkBuffer,
    staging_mem: VkDeviceMemory,
    staging_ptr: *mut u8,
    staging_cap: u64,
    image: VkImage,
    memory: VkDeviceMemory,
    view: VkImageView,
    dset: VkDescriptorSet,
}

impl ShmUploadTarget {
    fn new(
        ctx: &VkContext,
        dpool: VkDescriptorPool,
        dsl: VkDescriptorSetLayout,
        sampler: VkSampler,
        dst_view: VkImageView,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        let cap = (width as u64 * height as u64 * 4).max(4096);
        let (staging_buf, staging_mem, staging_ptr) = ctx.create_staging_buffer(cap)?;
        let (image, memory, view) = ctx.create_image_2d(
            width,
            height,
            VK_FORMAT_R8G8B8A8_UNORM,
            VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_SAMPLED_BIT,
        )?;
        let ds_ai = VkDescriptorSetAllocateInfo {
            sType: VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
            pNext: ptr::null(),
            descriptorPool: dpool,
            descriptorSetCount: 1,
            pSetLayouts: &dsl,
        };
        let mut dset: VkDescriptorSet = VK_NULL_HANDLE;
        unsafe { check_vk(vkAllocateDescriptorSets(ctx.device, &ds_ai, &mut dset), "alloc shm dset")? };
        let t = Self {
            width,
            height,
            staging_buf,
            staging_mem,
            staging_ptr,
            staging_cap: cap,
            image,
            memory,
            view,
            dset,
        };
        t.update_dset(ctx, sampler, dst_view);
        Ok(t)
    }

    fn update_dset(&self, ctx: &VkContext, sampler: VkSampler, dst_view: VkImageView) {
        let src_info = VkDescriptorImageInfo {
            sampler,
            imageView: self.view,
            imageLayout: VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
        };
        let dst_info = VkDescriptorImageInfo {
            sampler: VK_NULL_HANDLE,
            imageView: dst_view,
            imageLayout: VK_IMAGE_LAYOUT_GENERAL,
        };
        let writes = [
            VkWriteDescriptorSet {
                sType: VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
                pNext: ptr::null(),
                dstSet: self.dset,
                dstBinding: 0,
                dstArrayElement: 0,
                descriptorCount: 1,
                descriptorType: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
                pImageInfo: &src_info,
                pBufferInfo: ptr::null(),
                pTexelBufferView: ptr::null(),
            },
            VkWriteDescriptorSet {
                sType: VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
                pNext: ptr::null(),
                dstSet: self.dset,
                dstBinding: 1,
                dstArrayElement: 0,
                descriptorCount: 1,
                descriptorType: VK_DESCRIPTOR_TYPE_STORAGE_IMAGE,
                pImageInfo: &dst_info,
                pBufferInfo: ptr::null(),
                pTexelBufferView: ptr::null(),
            },
        ];
        unsafe { vkUpdateDescriptorSets(ctx.device, 2, writes.as_ptr(), 0, ptr::null()) };
    }

    fn resize_if_needed(
        &mut self,
        ctx: &VkContext,
        sampler: VkSampler,
        dst_view: VkImageView,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        if self.width == width && self.height == height {
            return Ok(());
        }
        unsafe {
            let _ = vkDeviceWaitIdle(ctx.device);
            vkDestroyImageView(ctx.device, self.view, ptr::null());
            vkDestroyImage(ctx.device, self.image, ptr::null());
            vkFreeMemory(ctx.device, self.memory, ptr::null());
        }
        let need = width as u64 * height as u64 * 4;
        if need > self.staging_cap {
            unsafe {
                vkUnmapMemory(ctx.device, self.staging_mem);
                vkDestroyBuffer(ctx.device, self.staging_buf, ptr::null());
                vkFreeMemory(ctx.device, self.staging_mem, ptr::null());
            }
            let (buf, mem, ptr) = ctx.create_staging_buffer(need)?;
            self.staging_buf = buf;
            self.staging_mem = mem;
            self.staging_ptr = ptr;
            self.staging_cap = need;
        }
        let (image, memory, view) = ctx.create_image_2d(
            width,
            height,
            VK_FORMAT_R8G8B8A8_UNORM,
            VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_SAMPLED_BIT,
        )?;
        self.image = image;
        self.memory = memory;
        self.view = view;
        self.width = width;
        self.height = height;
        self.update_dset(ctx, sampler, dst_view);
        Ok(())
    }

    fn record_upload(&self, cb: VkCommandBuffer, rgba: &[u8]) {
        let len = rgba.len().min(self.staging_cap as usize);
        unsafe {
            ptr::copy_nonoverlapping(rgba.as_ptr(), self.staging_ptr, len);
        }
        VkContext::cmd_image_barrier(
            cb,
            self.image,
            VK_IMAGE_LAYOUT_UNDEFINED,
            VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
            VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
            VK_PIPELINE_STAGE_TRANSFER_BIT,
            0,
            VK_ACCESS_TRANSFER_WRITE_BIT,
        );
        let region = VkBufferImageCopy {
            bufferOffset: 0,
            bufferRowLength: 0,
            bufferImageHeight: 0,
            imageSubresource: VkImageSubresourceLayers {
                aspectMask: VK_IMAGE_ASPECT_COLOR_BIT,
                mipLevel: 0,
                baseArrayLayer: 0,
                layerCount: 1,
            },
            imageOffset: VkOffset3D::default(),
            imageExtent: VkExtent3D {
                width: self.width,
                height: self.height,
                depth: 1,
            },
        };
        unsafe {
            vkCmdCopyBufferToImage(
                cb,
                self.staging_buf,
                self.image,
                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                1,
                &region,
            );
        }
        VkContext::cmd_image_barrier(
            cb,
            self.image,
            VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
            VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
            VK_PIPELINE_STAGE_TRANSFER_BIT,
            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
            VK_ACCESS_TRANSFER_WRITE_BIT,
            VK_ACCESS_SHADER_READ_BIT,
        );
    }

    fn destroy(&mut self, ctx: &VkContext) {
        unsafe {
            if self.staging_mem != VK_NULL_HANDLE {
                vkUnmapMemory(ctx.device, self.staging_mem);
                vkDestroyBuffer(ctx.device, self.staging_buf, ptr::null());
                vkFreeMemory(ctx.device, self.staging_mem, ptr::null());
                self.staging_mem = VK_NULL_HANDLE;
            }
            if self.view != VK_NULL_HANDLE {
                vkDestroyImageView(ctx.device, self.view, ptr::null());
                vkDestroyImage(ctx.device, self.image, ptr::null());
                vkFreeMemory(ctx.device, self.memory, ptr::null());
                self.view = VK_NULL_HANDLE;
            }
        }
    }
}

extern "C" {
    fn close(fd: i32) -> i32;
    fn poll(fds: *mut PollFd, nfds: usize, timeout: i32) -> i32;
}

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

fn fallback_wait_and_close_sync_fd(fd: i32) {
    if fd < 0 {
        return;
    }
    let mut pfd = PollFd {
        fd,
        events: 0x0001,
        revents: 0,
    };
    unsafe {
        let _ = poll(&mut pfd, 1, 100);
        close(fd);
    }
}

fn drm_to_vk_format(drm_fmt: u32) -> Result<VkFormat, String> {
    match drm_fmt {
        DRM_FORMAT_ABGR8888 | DRM_FORMAT_XBGR8888 => Ok(VK_FORMAT_R8G8B8A8_UNORM),
        DRM_FORMAT_ARGB8888 | DRM_FORMAT_XRGB8888 => Ok(VK_FORMAT_B8G8R8A8_UNORM),
        other => Err(format!("unsupported DRM fourcc 0x{other:08x}")),
    }
}

fn monotonic_ns() -> u64 {
    #[repr(C)]
    struct Timespec {
        tv_sec: i64,
        tv_nsec: i64,
    }
    extern "C" {
        fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32;
    }
    let mut ts = Timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe {
        clock_gettime(1, &mut ts);
    }
    (ts.tv_sec as u64) * 1_000_000_000 + (ts.tv_nsec as u64)
}

fn present_image_to_swapchain(
    ctx: &VkContext,
    sc: &WaylandSwapchain,
    src_img: VkImage,
    src_layout: VkImageLayout,
    cb: VkCommandBuffer,
    img_avail: VkSemaphore,
    render_done: VkSemaphore,
    fence: VkFence,
) -> Result<bool, String> {
    unsafe {
        check_vk(vkWaitForFences(ctx.device, 1, &fence, VK_TRUE, u64::MAX), "vkWaitForFences")?;
        check_vk(vkResetFences(ctx.device, 1, &fence), "vkResetFences")?;
    }

    let mut img_idx = 0u32;
    let acq = unsafe {
        vkAcquireNextImageKHR(
            ctx.device,
            sc.swapchain,
            u64::MAX,
            img_avail,
            VK_NULL_HANDLE,
            &mut img_idx,
        )
    };
    if acq == VK_ERROR_OUT_OF_DATE_KHR {
        return Ok(false);
    }
    if acq != VK_SUCCESS && acq != VK_SUBOPTIMAL_KHR {
        return Err(format!("vkAcquireNextImageKHR failed: {acq}"));
    }

    let sw_img = sc.images[img_idx as usize];
    let bi = VkCommandBufferBeginInfo {
        sType: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
        pNext: ptr::null(),
        flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
        pInheritanceInfo: ptr::null(),
    };
    unsafe {
        check_vk(vkResetCommandBuffer(cb, 0), "vkResetCommandBuffer(present)")?;
        check_vk(vkBeginCommandBuffer(cb, &bi), "vkBeginCommandBuffer(present)")?;
        VkContext::cmd_image_barrier(
            cb,
            src_img,
            src_layout,
            VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT | VK_PIPELINE_STAGE_TRANSFER_BIT,
            VK_PIPELINE_STAGE_TRANSFER_BIT,
            VK_ACCESS_SHADER_WRITE_BIT | VK_ACCESS_TRANSFER_WRITE_BIT,
            VK_ACCESS_TRANSFER_READ_BIT,
        );
        VkContext::cmd_image_barrier(
            cb,
            sw_img,
            VK_IMAGE_LAYOUT_UNDEFINED,
            VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
            VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
            VK_PIPELINE_STAGE_TRANSFER_BIT,
            0,
            VK_ACCESS_TRANSFER_WRITE_BIT,
        );
        let copy = VkImageCopy {
            srcSubresource: VkImageSubresourceLayers {
                aspectMask: VK_IMAGE_ASPECT_COLOR_BIT,
                mipLevel: 0,
                baseArrayLayer: 0,
                layerCount: 1,
            },
            srcOffset: VkOffset3D::default(),
            dstSubresource: VkImageSubresourceLayers {
                aspectMask: VK_IMAGE_ASPECT_COLOR_BIT,
                mipLevel: 0,
                baseArrayLayer: 0,
                layerCount: 1,
            },
            dstOffset: VkOffset3D::default(),
            extent: VkExtent3D {
                width: sc.extent.width,
                height: sc.extent.height,
                depth: 1,
            },
        };
        vkCmdCopyImage(
            cb,
            src_img,
            VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
            sw_img,
            VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
            1,
            &copy,
        );
        VkContext::cmd_image_barrier(
            cb,
            src_img,
            VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
            src_layout,
            VK_PIPELINE_STAGE_TRANSFER_BIT,
            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT | VK_PIPELINE_STAGE_TRANSFER_BIT,
            VK_ACCESS_TRANSFER_READ_BIT,
            VK_ACCESS_SHADER_WRITE_BIT | VK_ACCESS_MEMORY_READ_BIT,
        );
        VkContext::cmd_image_barrier(
            cb,
            sw_img,
            VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
            VK_IMAGE_LAYOUT_PRESENT_SRC_KHR,
            VK_PIPELINE_STAGE_TRANSFER_BIT,
            VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,
            VK_ACCESS_TRANSFER_WRITE_BIT,
            0,
        );
        check_vk(vkEndCommandBuffer(cb), "vkEndCommandBuffer(present)")?;

        let wait_stage = VK_PIPELINE_STAGE_TRANSFER_BIT;
        let si = VkSubmitInfo {
            sType: VK_STRUCTURE_TYPE_SUBMIT_INFO,
            pNext: ptr::null(),
            waitSemaphoreCount: 1,
            pWaitSemaphores: &img_avail,
            pWaitDstStageMask: &wait_stage,
            commandBufferCount: 1,
            pCommandBuffers: &cb,
            signalSemaphoreCount: 1,
            pSignalSemaphores: &render_done,
        };
        check_vk(vkQueueSubmit(ctx.gfx_queue, 1, &si, fence), "vkQueueSubmit(present)")?;

        let pi = VkPresentInfoKHR {
            sType: VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
            pNext: ptr::null(),
            waitSemaphoreCount: 1,
            pWaitSemaphores: &render_done,
            swapchainCount: 1,
            pSwapchains: &sc.swapchain,
            pImageIndices: &img_idx,
            pResults: ptr::null_mut(),
        };
        let pr = vkQueuePresentKHR(ctx.gfx_queue, &pi);
        if pr == VK_ERROR_OUT_OF_DATE_KHR {
            return Ok(false);
        }
        if pr != VK_SUCCESS && pr != VK_SUBOPTIMAL_KHR {
            return Err(format!("vkQueuePresentKHR failed: {pr}"));
        }
    }
    Ok(true)
}

/// Shared input forwarding state updated atomically on dynamic resize.
struct InputForwardCtx {
    srv: *const WlProxyServer,
    scale_x_bits: AtomicU64,
    scale_y_bits: AtomicU64,
}

impl InputForwardCtx {
    fn set_scales(&self, sx: f64, sy: f64) {
        self.scale_x_bits.store(sx.to_bits(), Ordering::Relaxed);
        self.scale_y_bits.store(sy.to_bits(), Ordering::Relaxed);
    }
    fn scale_xy(&self, hx: f64, hy: f64) -> (f64, f64) {
        let sx = f64::from_bits(self.scale_x_bits.load(Ordering::Relaxed));
        let sy = f64::from_bits(self.scale_y_bits.load(Ordering::Relaxed));
        (hx * sx, hy * sy)
    }
}

extern "C" fn cb_ptr_enter(ud: *mut c_void, hx: f64, hy: f64) {
    let c = unsafe { &*(ud as *const InputForwardCtx) };
    let (gx, gy) = c.scale_xy(hx, hy);
    unsafe { (*c.srv).forward_pointer_enter(gx, gy) };
}
extern "C" fn cb_ptr_leave(ud: *mut c_void) {
    let c = unsafe { &*(ud as *const InputForwardCtx) };
    unsafe { (*c.srv).forward_pointer_leave() };
}
extern "C" fn cb_ptr_motion(ud: *mut c_void, hx: f64, hy: f64) {
    let c = unsafe { &*(ud as *const InputForwardCtx) };
    let (gx, gy) = c.scale_xy(hx, hy);
    unsafe { (*c.srv).forward_pointer_motion(gx, gy) };
}
extern "C" fn cb_ptr_button(ud: *mut c_void, btn: u32, state: u32) {
    let c = unsafe { &*(ud as *const InputForwardCtx) };
    unsafe { (*c.srv).forward_pointer_button(btn, state) };
}
extern "C" fn cb_ptr_axis(ud: *mut c_void, axis: u32, val: f64) {
    let c = unsafe { &*(ud as *const InputForwardCtx) };
    unsafe { (*c.srv).forward_pointer_axis(axis, val) };
}
extern "C" fn cb_ptr_axis_source(ud: *mut c_void, src: u32) {
    let c = unsafe { &*(ud as *const InputForwardCtx) };
    unsafe { (*c.srv).forward_pointer_axis_source(src) };
}
extern "C" fn cb_ptr_axis_stop(ud: *mut c_void, axis: u32) {
    let c = unsafe { &*(ud as *const InputForwardCtx) };
    unsafe { (*c.srv).forward_pointer_axis_stop(axis) };
}
extern "C" fn cb_ptr_axis_discrete(ud: *mut c_void, axis: u32, disc: i32) {
    let c = unsafe { &*(ud as *const InputForwardCtx) };
    unsafe { (*c.srv).forward_pointer_axis_discrete(axis, disc) };
}
extern "C" fn cb_ptr_frame(ud: *mut c_void) {
    let c = unsafe { &*(ud as *const InputForwardCtx) };
    unsafe { (*c.srv).forward_pointer_frame() };
}
extern "C" fn cb_kbd_keymap(ud: *mut c_void, fmt: u32, fd: i32, sz: u32) {
    let c = unsafe { &*(ud as *const InputForwardCtx) };
    unsafe { (*c.srv).forward_keyboard_keymap(fmt, fd, sz) };
}
extern "C" fn cb_kbd_enter(ud: *mut c_void) {
    let c = unsafe { &*(ud as *const InputForwardCtx) };
    unsafe { (*c.srv).forward_keyboard_enter() };
}
extern "C" fn cb_kbd_leave(ud: *mut c_void) {
    let c = unsafe { &*(ud as *const InputForwardCtx) };
    unsafe { (*c.srv).forward_keyboard_leave() };
}
extern "C" fn cb_kbd_key(ud: *mut c_void, key: u32, state: u32) {
    let c = unsafe { &*(ud as *const InputForwardCtx) };
    unsafe { (*c.srv).forward_keyboard_key(key, state) };
}
extern "C" fn cb_kbd_mods(ud: *mut c_void, dep: u32, lat: u32, loc: u32, grp: u32) {
    let c = unsafe { &*(ud as *const InputForwardCtx) };
    unsafe { (*c.srv).forward_keyboard_modifiers(dep, lat, loc, grp) };
}
extern "C" fn cb_kbd_repeat(ud: *mut c_void, rate: i32, delay: i32) {
    let c = unsafe { &*(ud as *const InputForwardCtx) };
    unsafe { (*c.srv).forward_keyboard_repeat_info(rate, delay) };
}
extern "C" fn cb_touch_down(ud: *mut c_void, id: i32, hx: f64, hy: f64) {
    let c = unsafe { &*(ud as *const InputForwardCtx) };
    let (gx, gy) = c.scale_xy(hx, hy);
    unsafe { (*c.srv).forward_touch_down(id, gx, gy) };
}
extern "C" fn cb_touch_up(ud: *mut c_void, id: i32) {
    let c = unsafe { &*(ud as *const InputForwardCtx) };
    unsafe { (*c.srv).forward_touch_up(id) };
}
extern "C" fn cb_touch_motion(ud: *mut c_void, id: i32, hx: f64, hy: f64) {
    let c = unsafe { &*(ud as *const InputForwardCtx) };
    let (gx, gy) = c.scale_xy(hx, hy);
    unsafe { (*c.srv).forward_touch_motion(id, gx, gy) };
}
extern "C" fn cb_touch_frame(ud: *mut c_void) {
    let c = unsafe { &*(ud as *const InputForwardCtx) };
    unsafe { (*c.srv).forward_touch_frame() };
}
extern "C" fn cb_touch_cancel(ud: *mut c_void) {
    let c = unsafe { &*(ud as *const InputForwardCtx) };
    unsafe { (*c.srv).forward_touch_cancel() };
}

fn update_sgsr_dst_binding(ctx: &VkContext, dset: VkDescriptorSet, dst_view: VkImageView) {
    let dst_info = VkDescriptorImageInfo {
        sampler: VK_NULL_HANDLE,
        imageView: dst_view,
        imageLayout: VK_IMAGE_LAYOUT_GENERAL,
    };
    let w = VkWriteDescriptorSet {
        sType: VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
        pNext: ptr::null(),
        dstSet: dset,
        dstBinding: 1,
        dstArrayElement: 0,
        descriptorCount: 1,
        descriptorType: VK_DESCRIPTOR_TYPE_STORAGE_IMAGE,
        pImageInfo: &dst_info,
        pBufferInfo: ptr::null(),
        pTexelBufferView: ptr::null(),
    };
    unsafe { vkUpdateDescriptorSets(ctx.device, 1, &w, 0, ptr::null()) };
}

fn parse_test_resize(spec: &str) -> (u32, u32, u64) {
    let (dims, frame_str) = spec
        .split_once('@')
        .expect("--test-resize format is WxH@FRAME");
    let (w, h) = dims.split_once('x').expect("--test-resize format is WxH@FRAME");
    (
        w.parse().unwrap(),
        h.parse().unwrap(),
        frame_str.parse().unwrap(),
    )
}

fn main() {
    unsafe {
        signal(2, handle_stop_signal);  // SIGINT
        signal(15, handle_stop_signal); // SIGTERM
    }
    let args: Vec<String> = std::env::args().collect();
    let mut socket_name: Option<String> = None;
    let mut dst_w = 0u32;
    let mut dst_h = 0u32;
    let mut scale = 1.3333333f32;
    let mut upscale = UpscaleMode::Sgsr1;
    let mut fg = FrameGenMode::None;
    let mut present_mode = VK_PRESENT_MODE_FIFO_KHR;
    let mut fullscreen = false;
    let mut max_frames: u64 = 0;
    let mut timeout_sec: u64 = 0;
    let mut guest_fps: i32 = 0;
    let mut fixed_pacing = false;
    let mut allow_subsurfaces = false;
    let mut sharpness: f32 = 1.5;
    let mut test_resize: Option<(u32, u32, u64)> = None;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" => { i += 1; socket_name = Some(args[i].clone()); }
            "--width" => { i += 1; dst_w = args[i].parse().unwrap(); }
            "--height" => { i += 1; dst_h = args[i].parse().unwrap(); }
            "--scale" => { i += 1; scale = args[i].parse().unwrap(); }
            "--upscale" => {
                i += 1;
                upscale = match args[i].as_str() {
                    "sgsr1" => UpscaleMode::Sgsr1,
                    "none" => UpscaleMode::None,
                    other => panic!("unknown --upscale {other}"),
                };
            }
            "--sharpness" => { i += 1; sharpness = args[i].parse().unwrap(); }
            "--smooth-motion" => { fg = FrameGenMode::SmoothMotion; }
            "--optical-flow" => { fg = FrameGenMode::OpticalFlow; }
            "--fg" => {
                i += 1;
                fg = match args[i].as_str() {
                    "none" => FrameGenMode::None,
                    "smooth-motion" => FrameGenMode::SmoothMotion,
                    "optical-flow" => FrameGenMode::OpticalFlow,
                    other => panic!("unknown --fg {other}"),
                };
            }
            "--present-mode" => {
                i += 1;
                present_mode = match args[i].as_str() {
                    "fifo" => VK_PRESENT_MODE_FIFO_KHR,
                    "mailbox" => VK_PRESENT_MODE_MAILBOX_KHR,
                    "immediate" => VK_PRESENT_MODE_IMMEDIATE_KHR,
                    other => panic!("unknown --present-mode {other}"),
                };
            }
            "--fullscreen" => { fullscreen = true; }
            "--max-frames" => { i += 1; max_frames = args[i].parse().unwrap(); }
            "--timeout-sec" => { i += 1; timeout_sec = args[i].parse().unwrap(); }
            "--guest-fps" => { i += 1; guest_fps = args[i].parse().unwrap(); }
            "--fixed-pacing" => { fixed_pacing = true; }
            "--allow-subsurfaces" => { allow_subsurfaces = true; }
            "--test-resize" => { i += 1; test_resize = Some(parse_test_resize(&args[i])); }
            other => {
                eprintln!("unknown arg: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    if fg == FrameGenMode::SmoothMotion {
        std::env::set_var("NVPRESENT_ENABLE_SMOOTH_MOTION", "1");
    }

    let calc_guest = |w: u32, h: u32, sc: f32| -> (u32, u32) {
        (
            ((w as f32 / sc).round() as u32).max(64) & !1,
            ((h as f32 / sc).round() as u32).max(64) & !1,
        )
    };

    let ctx = VkContext::new(true, 3).unwrap_or_else(|e| {
        eprintln!("VkContext failed: {e}");
        std::process::exit(1);
    });
    let mut modifiers = ctx.query_drm_modifiers(VK_FORMAT_R8G8B8A8_UNORM);
    if !modifiers.contains(&0) {
        modifiers.insert(0, 0);
    }

    let host_win = WlClientWindow::connect(None, "Waydroid (nvpresent-sidecar)", dst_w, dst_h, fullscreen)
        .unwrap_or_else(|e| {
            eprintln!("Host Wayland window failed: {e}");
            std::process::exit(1);
        });
    let out_w = host_win.width();
    let out_h = host_win.height();
    let (mut guest_w, mut guest_h) = calc_guest(out_w, out_h, scale);

    if guest_fps <= 0 {
        let host_hz = host_win.output_refresh_hz().round() as i32;
        if host_hz > 0 {
            guest_fps = if fg != FrameGenMode::None {
                (host_hz / 2).clamp(30, 240)
            } else {
                host_hz.clamp(30, 330)
            };
        } else {
            guest_fps = 60;
        }
    }

    let mut sc = WaylandSwapchain::create(
        &ctx,
        host_win.display_ptr(),
        host_win.surface_ptr(),
        out_w,
        out_h,
        present_mode,
        3,
    )
    .unwrap_or_else(|e| {
        eprintln!("Swapchain create failed: {e}");
        std::process::exit(1);
    });

    let srv = WlProxyServer::start(
        socket_name.as_deref(),
        guest_w,
        guest_h,
        guest_fps * 1000,
        &modifiers,
        allow_subsurfaces,
    )
    .unwrap_or_else(|e| {
        eprintln!("Wayland proxy server failed: {e}");
        std::process::exit(1);
    });

    let input_ctx = Box::new(InputForwardCtx {
        srv: &srv as *const WlProxyServer,
        scale_x_bits: AtomicU64::new((guest_w as f64 / sc.extent.width.max(1) as f64).to_bits()),
        scale_y_bits: AtomicU64::new((guest_h as f64 / sc.extent.height.max(1) as f64).to_bits()),
    });
    let input_cbs = NvpInputCbs {
        pointer_enter: Some(cb_ptr_enter),
        pointer_leave: Some(cb_ptr_leave),
        pointer_motion: Some(cb_ptr_motion),
        pointer_button: Some(cb_ptr_button),
        pointer_axis: Some(cb_ptr_axis),
        pointer_axis_source: Some(cb_ptr_axis_source),
        pointer_axis_stop: Some(cb_ptr_axis_stop),
        pointer_axis_discrete: Some(cb_ptr_axis_discrete),
        pointer_frame: Some(cb_ptr_frame),
        keyboard_keymap: Some(cb_kbd_keymap),
        keyboard_enter: Some(cb_kbd_enter),
        keyboard_leave: Some(cb_kbd_leave),
        keyboard_key: Some(cb_kbd_key),
        keyboard_modifiers: Some(cb_kbd_mods),
        keyboard_repeat_info: Some(cb_kbd_repeat),
        touch_down: Some(cb_touch_down),
        touch_up: Some(cb_touch_up),
        touch_motion: Some(cb_touch_motion),
        touch_frame: Some(cb_touch_frame),
        touch_cancel: Some(cb_touch_cancel),
    };
    host_win.set_input_callbacks(&input_cbs, (&*input_ctx as *const InputForwardCtx) as *mut c_void);

    println!(
        "nvpresent-sidecar READY: socket={} guest={}x{}@{}Hz -> host={}x{}@{:.0}Hz upscale={:?} fg={:?} sync_fd={} gpu={} modifiers={}",
        srv.socket_name(),
        guest_w,
        guest_h,
        guest_fps,
        sc.extent.width,
        sc.extent.height,
        host_win.output_refresh_hz(),
        upscale,
        fg,
        ctx.has_sync_fd_semaphore,
        ctx.device_name,
        modifiers.len()
    );
    let _ = std::io::stdout().flush();

    let (mut up_img, mut up_mem, mut up_view) = ctx
        .create_image_2d(
            sc.extent.width,
            sc.extent.height,
            VK_FORMAT_R8G8B8A8_UNORM,
            VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
        )
        .unwrap();
    let sampler = ctx.create_linear_sampler().unwrap();

    let sgsr_bindings = [
        VkDescriptorSetLayoutBinding {
            binding: 0,
            descriptorType: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
            descriptorCount: 1,
            stageFlags: VK_SHADER_STAGE_COMPUTE_BIT,
            pImmutableSamplers: ptr::null(),
        },
        VkDescriptorSetLayoutBinding {
            binding: 1,
            descriptorType: VK_DESCRIPTOR_TYPE_STORAGE_IMAGE,
            descriptorCount: 1,
            stageFlags: VK_SHADER_STAGE_COMPUTE_BIT,
            pImmutableSamplers: ptr::null(),
        },
    ];
    let (sgsr_dsl, sgsr_pl, sgsr_pipe) = ctx
        .create_compute_pipeline(SGSR1_SPV, &sgsr_bindings, std::mem::size_of::<SgsrPush>() as u32)
        .unwrap();
    let (ov_dsl, ov_pl, ov_pipe) = ctx
        .create_compute_pipeline(OVERLAY_BLEND_SPV, &sgsr_bindings, std::mem::size_of::<OverlayPush>() as u32)
        .unwrap();

    const MAX_CACHED_BUFS: u32 = 256;
    let pool_sizes = [
        VkDescriptorPoolSize {
            ty: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
            descriptorCount: MAX_CACHED_BUFS,
        },
        VkDescriptorPoolSize {
            ty: VK_DESCRIPTOR_TYPE_STORAGE_IMAGE,
            descriptorCount: MAX_CACHED_BUFS,
        },
    ];
    let dp_ci = VkDescriptorPoolCreateInfo {
        sType: VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO,
        pNext: ptr::null(),
        flags: 0x0000_0001,
        maxSets: MAX_CACHED_BUFS,
        poolSizeCount: pool_sizes.len() as u32,
        pPoolSizes: pool_sizes.as_ptr(),
    };
    let mut dpool: VkDescriptorPool = VK_NULL_HANDLE;
    unsafe {
        check_vk(vkCreateDescriptorPool(ctx.device, &dp_ci, ptr::null(), &mut dpool), "vkCreateDescriptorPool")
            .unwrap();
    }

    let mut shm_primary: Option<ShmUploadTarget> = None;
    let mut shm_overlay: Option<ShmUploadTarget> = None;
    let mut last_overlay_gen: u64 = 0;

    let mut of_gen = if fg == FrameGenMode::OpticalFlow {
        Some(
            OpticalFlowGenerator::new(&ctx, sc.extent.width, sc.extent.height).unwrap_or_else(|e| {
                eprintln!("OpticalFlowGenerator init failed: {e}");
                std::process::exit(1);
            }),
        )
    } else {
        None
    };

    let scale_cb = ctx.alloc_cmd_buf(ctx.cmd_pool).unwrap();
    let scale_fence = ctx.create_fence(false).unwrap();
    let qp = ctx.create_timestamp_pool(2).unwrap();

    // Explicit-sync GPU semaphores (acquire import + release export)
    let acq_sync_sem = ctx.create_semaphore().unwrap();
    let rel_sync_sem = if ctx.has_sync_fd_semaphore {
        Some(ctx.create_exportable_sync_fd_semaphore().unwrap())
    } else {
        None
    };

    const PRES_SLOTS: usize = 4;
    let mut pres_cbs = Vec::new();
    let mut img_avails = Vec::new();
    let mut render_dones = Vec::new();
    let mut pres_fences = Vec::new();
    for _ in 0..PRES_SLOTS {
        pres_cbs.push(ctx.alloc_cmd_buf(ctx.cmd_pool).unwrap());
        img_avails.push(ctx.create_semaphore().unwrap());
        render_dones.push(ctx.create_semaphore().unwrap());
        pres_fences.push(ctx.create_fence(true).unwrap());
    }
    let of_interp_cb = ctx.alloc_cmd_buf(ctx.cmd_pool).unwrap();
    let of_interp_fence = ctx.create_fence(true).unwrap();

    let mut cache: HashMap<u64, ImportedDmabuf> = HashMap::new();
    let mut imports_total = 0u64;
    let mut cache_hits = 0u64;
    let mut shm_frames = 0u64;
    let mut overlay_blends = 0u64;
    let mut sync_fd_acquires = 0u64;
    let mut fenced_releases = 0u64;
    let mut resizes_done = 0u64;
    let mut guest_frames = 0u64;
    let mut host_presents = 0u64;
    let mut sgsr_gpu_us = Vec::new();
    let mut of_total_ms = Vec::new();
    let mut guest_intervals_ms = Vec::new();
    let mut present_intervals_ms = Vec::new();

    // Adaptive guest frame interval EMA for optical flow midpoint pacing
    let mut ema_guest_dt_sec = 1.0 / (guest_fps.max(1) as f64);

    let start_time = Instant::now();
    let mut last_guest_arrival: Option<Instant> = None;
    let mut last_guest_time: Option<Instant> = None;
    let mut last_present_time: Option<Instant> = None;
    let mut pres_slot = 0usize;

    let refresh_ns = if host_win.output_refresh_hz() > 1.0 {
        (1e9 / host_win.output_refresh_hz()) as u32
    } else {
        16_666_667
    };

    let mut pending_resize_target: Option<(u32, u32)> = None;

    while !host_win.is_closed() && !STOP_REQUESTED.load(Ordering::Relaxed) {
        if timeout_sec > 0 && start_time.elapsed() > Duration::from_secs(timeout_sec) {
            break;
        }
        if max_frames > 0 && guest_frames >= max_frames {
            break;
        }

        host_win.dispatch_nonblock();
        if let Some(sz) = host_win.take_resize() {
            pending_resize_target = Some(sz);
        }
        if let Some((rw, rh, at_frame)) = test_resize {
            if guest_frames >= at_frame {
                pending_resize_target = Some((rw, rh));
                test_resize = None;
            }
        }

        if let Some((new_w, new_h)) = pending_resize_target.take() {
            if new_w >= 64 && new_h >= 64 && (new_w != sc.extent.width || new_h != sc.extent.height) {
                if let Err(e) = sc.recreate(&ctx, new_w, new_h, 3) {
                    eprintln!("swapchain recreate failed: {e}");
                    break;
                }
                unsafe {
                    vkDestroyImageView(ctx.device, up_view, ptr::null());
                    vkDestroyImage(ctx.device, up_img, ptr::null());
                    vkFreeMemory(ctx.device, up_mem, ptr::null());
                }
                let (ni, nm, nv) = ctx
                    .create_image_2d(
                        sc.extent.width,
                        sc.extent.height,
                        VK_FORMAT_R8G8B8A8_UNORM,
                        VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
                    )
                    .unwrap();
                up_img = ni;
                up_mem = nm;
                up_view = nv;

                for entry in cache.values() {
                    update_sgsr_dst_binding(&ctx, entry.dset, up_view);
                }
                if let Some(ref sp) = shm_primary {
                    update_sgsr_dst_binding(&ctx, sp.dset, up_view);
                }
                if let Some(ref so) = shm_overlay {
                    update_sgsr_dst_binding(&ctx, so.dset, up_view);
                }
                if let Some(ref mut ofg) = of_gen {
                    ofg.destroy(&ctx);
                    *ofg = OpticalFlowGenerator::new(&ctx, sc.extent.width, sc.extent.height).unwrap();
                }

                let (ngw, ngh) = calc_guest(sc.extent.width, sc.extent.height, scale);
                guest_w = ngw;
                guest_h = ngh;
                input_ctx.set_scales(
                    guest_w as f64 / sc.extent.width.max(1) as f64,
                    guest_h as f64 / sc.extent.height.max(1) as f64,
                );
                srv.reconfigure(guest_w, guest_h);
                resizes_done += 1;
                println!(
                    "Dynamic resize #{}: host={}x{} -> reconfigured guest={}x{}",
                    resizes_done, sc.extent.width, sc.extent.height, guest_w, guest_h
                );
            }
        }

        srv.dispatch(2);

        // Clean up destroyed guest dmabuf caches
        let retired = srv.drain_retired_buffers();
        if !retired.is_empty() {
            unsafe {
                let _ = vkDeviceWaitIdle(ctx.device);
            }
            for bid in retired {
                if let Some(entry) = cache.remove(&bid) {
                    unsafe {
                        vkFreeDescriptorSets(ctx.device, dpool, 1, &entry.dset);
                        vkDestroyImageView(ctx.device, entry.view, ptr::null());
                        vkDestroyImage(ctx.device, entry.image, ptr::null());
                        vkFreeMemory(ctx.device, entry.memory, ptr::null());
                    }
                }
            }
        }

        while let Some((frame, wl_buf_res, release_res)) = srv.pop_frame() {
            let WlSrvFrame {
                buffer_id,
                fd,
                width,
                height,
                stride,
                offset,
                drm_format,
                modifier,
                acquire_fence_fd,
                is_shm,
                shm_rgba,
                shm_len,
            } = frame;

            // Prepare source descriptor set & image (zero-copy dmabuf OR wl_shm upload)
            let (src_img, src_dset, src_w, src_h, is_dmabuf) = if is_shm {
                if shm_rgba.is_null() || shm_len == 0 {
                    continue;
                }
                if shm_primary.is_none() {
                    shm_primary = Some(
                        ShmUploadTarget::new(&ctx, dpool, sgsr_dsl, sampler, up_view, width, height)
                            .unwrap(),
                    );
                }
                let sp = shm_primary.as_mut().unwrap();
                sp.resize_if_needed(&ctx, sampler, up_view, width, height).unwrap();
                shm_frames += 1;
                (sp.image, sp.dset, width, height, false)
            } else {
                if !cache.contains_key(&buffer_id) {
                    let vk_fmt = match drm_to_vk_format(drm_format) {
                        Ok(f) => f,
                        Err(e) => {
                            eprintln!("dropping frame: {e}");
                            unsafe { close(fd) };
                            if acquire_fence_fd >= 0 {
                                unsafe { close(acquire_fence_fd) };
                            }
                            srv.release_buffer(wl_buf_res);
                            srv.send_fenced_release(release_res, -1);
                            continue;
                        }
                    };
                    match ctx.import_dmabuf_image(fd, width, height, stride, offset, vk_fmt, modifier) {
                        Ok((image, memory, view)) => {
                            let ds_ai = VkDescriptorSetAllocateInfo {
                                sType: VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
                                pNext: ptr::null(),
                                descriptorPool: dpool,
                                descriptorSetCount: 1,
                                pSetLayouts: &sgsr_dsl,
                            };
                            let mut dset: VkDescriptorSet = VK_NULL_HANDLE;
                            unsafe {
                                check_vk(vkAllocateDescriptorSets(ctx.device, &ds_ai, &mut dset), "alloc dset")
                                    .unwrap();
                                let src_info = VkDescriptorImageInfo {
                                    sampler,
                                    imageView: view,
                                    imageLayout: VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
                                };
                                let dst_info = VkDescriptorImageInfo {
                                    sampler: VK_NULL_HANDLE,
                                    imageView: up_view,
                                    imageLayout: VK_IMAGE_LAYOUT_GENERAL,
                                };
                                let writes = [
                                    VkWriteDescriptorSet {
                                        sType: VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
                                        pNext: ptr::null(),
                                        dstSet: dset,
                                        dstBinding: 0,
                                        dstArrayElement: 0,
                                        descriptorCount: 1,
                                        descriptorType: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
                                        pImageInfo: &src_info,
                                        pBufferInfo: ptr::null(),
                                        pTexelBufferView: ptr::null(),
                                    },
                                    VkWriteDescriptorSet {
                                        sType: VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
                                        pNext: ptr::null(),
                                        dstSet: dset,
                                        dstBinding: 1,
                                        dstArrayElement: 0,
                                        descriptorCount: 1,
                                        descriptorType: VK_DESCRIPTOR_TYPE_STORAGE_IMAGE,
                                        pImageInfo: &dst_info,
                                        pBufferInfo: ptr::null(),
                                        pTexelBufferView: ptr::null(),
                                    },
                                ];
                                vkUpdateDescriptorSets(ctx.device, 2, writes.as_ptr(), 0, ptr::null());
                            }
                            imports_total += 1;
                            if imports_total == 1 {
                                println!(
                                    "Zero-copy dma-buf import #1: {}x{} fmt={} stride={} modifier=0x{:016x}",
                                    width,
                                    height,
                                    format_name(vk_fmt),
                                    stride,
                                    modifier
                                );
                            }
                            cache.insert(
                                buffer_id,
                                ImportedDmabuf {
                                    image,
                                    memory,
                                    view,
                                    dset,
                                    width,
                                    height,
                                },
                            );
                        }
                        Err(e) => {
                            eprintln!("import_dmabuf_image failed: {e}");
                            unsafe { close(fd) };
                            if acquire_fence_fd >= 0 {
                                unsafe { close(acquire_fence_fd) };
                            }
                            srv.release_buffer(wl_buf_res);
                            srv.send_fenced_release(release_res, -1);
                            continue;
                        }
                    }
                } else {
                    unsafe { close(fd) };
                    cache_hits += 1;
                }
                let entry = &cache[&buffer_id];
                (entry.image, entry.dset, entry.width, entry.height, true)
            };

            // Import explicit-sync acquire fence as a GPU wait semaphore (zero CPU stall!)
            let mut gpu_wait_sem: Option<VkSemaphore> = None;
            if acquire_fence_fd >= 0 {
                if ctx.has_sync_fd_semaphore
                    && ctx.import_sync_fd_semaphore(acq_sync_sem, acquire_fence_fd).is_ok()
                {
                    gpu_wait_sem = Some(acq_sync_sem);
                    sync_fd_acquires += 1;
                } else {
                    fallback_wait_and_close_sync_fd(acquire_fence_fd);
                }
            }

            // Prepare optional wl_shm subsurface overlay upload
            let ov = srv.overlay();
            let mut upload_overlay_now = false;
            if ov.active && !ov.rgba_ptr.is_null() && ov.width > 0 && ov.height > 0 {
                if shm_overlay.is_none() {
                    shm_overlay = Some(
                        ShmUploadTarget::new(&ctx, dpool, ov_dsl, sampler, up_view, ov.width, ov.height)
                            .unwrap(),
                    );
                }
                let so = shm_overlay.as_mut().unwrap();
                so.resize_if_needed(&ctx, sampler, up_view, ov.width, ov.height).unwrap();
                if ov.generation != last_overlay_gen {
                    upload_overlay_now = true;
                    last_overlay_gen = ov.generation;
                }
            }

            // Record: [optional wl_shm upload] -> SGSR 1 -> [optional overlay alpha-over] -> [optional NVOFA history copy]
            let bi = VkCommandBufferBeginInfo {
                sType: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                pNext: ptr::null(),
                flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
                pInheritanceInfo: ptr::null(),
            };
            let push = SgsrPush {
                src_w,
                src_h,
                dst_w: sc.extent.width,
                dst_h: sc.extent.height,
                edge_threshold: 0.03,
                edge_sharpness: sharpness,
                mode: if upscale == UpscaleMode::Sgsr1 { 0 } else { 1 },
                pad: 0,
            };

            let want_release_fd = !release_res.is_null() && rel_sync_sem.is_some();

            unsafe {
                check_vk(vkResetCommandBuffer(scale_cb, 0), "vkResetCommandBuffer(sgsr)").unwrap();
                check_vk(vkBeginCommandBuffer(scale_cb, &bi), "vkBeginCommandBuffer(sgsr)").unwrap();
                vkCmdResetQueryPool(scale_cb, qp, 0, 2);

                if !is_dmabuf {
                    let pixels = std::slice::from_raw_parts(shm_rgba, shm_len as usize);
                    shm_primary.as_ref().unwrap().record_upload(scale_cb, pixels);
                } else {
                    VkContext::cmd_image_barrier(
                        scale_cb,
                        src_img,
                        VK_IMAGE_LAYOUT_UNDEFINED,
                        VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
                        VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                        VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                        0,
                        VK_ACCESS_SHADER_READ_BIT,
                    );
                }

                VkContext::cmd_image_barrier(
                    scale_cb,
                    up_img,
                    VK_IMAGE_LAYOUT_UNDEFINED,
                    VK_IMAGE_LAYOUT_GENERAL,
                    VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                    VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                    0,
                    VK_ACCESS_SHADER_WRITE_BIT,
                );

                vkCmdWriteTimestamp(scale_cb, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, qp, 0);
                vkCmdBindPipeline(scale_cb, VK_PIPELINE_BIND_POINT_COMPUTE, sgsr_pipe);
                vkCmdBindDescriptorSets(
                    scale_cb,
                    VK_PIPELINE_BIND_POINT_COMPUTE,
                    sgsr_pl,
                    0,
                    1,
                    &src_dset,
                    0,
                    ptr::null(),
                );
                vkCmdPushConstants(
                    scale_cb,
                    sgsr_pl,
                    VK_SHADER_STAGE_COMPUTE_BIT,
                    0,
                    std::mem::size_of::<SgsrPush>() as u32,
                    (&push as *const SgsrPush) as *const c_void,
                );
                vkCmdDispatch(
                    scale_cb,
                    sc.extent.width.div_ceil(16),
                    sc.extent.height.div_ceil(16),
                    1,
                );
                vkCmdWriteTimestamp(scale_cb, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, qp, 1);

                // Composite active wl_shm subsurface overlay (e.g., cursor / UI overlay)
                if ov.active {
                    if let Some(ref so) = shm_overlay {
                        if upload_overlay_now {
                            let ov_slice = std::slice::from_raw_parts(ov.rgba_ptr, ov.rgba_len as usize);
                            so.record_upload(scale_cb, ov_slice);
                        }
                        VkContext::cmd_image_barrier(
                            scale_cb,
                            up_img,
                            VK_IMAGE_LAYOUT_GENERAL,
                            VK_IMAGE_LAYOUT_GENERAL,
                            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                            VK_ACCESS_SHADER_WRITE_BIT,
                            VK_ACCESS_SHADER_READ_BIT | VK_ACCESS_SHADER_WRITE_BIT,
                        );
                        let sx = sc.extent.width as f32 / guest_w.max(1) as f32;
                        let sy = sc.extent.height as f32 / guest_h.max(1) as f32;
                        let ov_dst_w = ((ov.width as f32 * sx).round() as u32).max(1);
                        let ov_dst_h = ((ov.height as f32 * sy).round() as u32).max(1);
                        let ov_push = OverlayPush {
                            dst_x: (ov.x as f32 * sx).round() as i32,
                            dst_y: (ov.y as f32 * sy).round() as i32,
                            dst_w: ov_dst_w,
                            dst_h: ov_dst_h,
                            canvas_w: sc.extent.width,
                            canvas_h: sc.extent.height,
                        };
                        vkCmdBindPipeline(scale_cb, VK_PIPELINE_BIND_POINT_COMPUTE, ov_pipe);
                        vkCmdBindDescriptorSets(
                            scale_cb,
                            VK_PIPELINE_BIND_POINT_COMPUTE,
                            ov_pl,
                            0,
                            1,
                            &so.dset,
                            0,
                            ptr::null(),
                        );
                        vkCmdPushConstants(
                            scale_cb,
                            ov_pl,
                            VK_SHADER_STAGE_COMPUTE_BIT,
                            0,
                            std::mem::size_of::<OverlayPush>() as u32,
                            (&ov_push as *const OverlayPush) as *const c_void,
                        );
                        vkCmdDispatch(scale_cb, ov_dst_w.div_ceil(16), ov_dst_h.div_ceil(16), 1);
                        overlay_blends += 1;
                    }
                }

                if let Some(ref ofg) = of_gen {
                    let hist_dst = ofg.current_history_image();
                    VkContext::cmd_image_barrier(
                        scale_cb,
                        up_img,
                        VK_IMAGE_LAYOUT_GENERAL,
                        VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                        VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                        VK_PIPELINE_STAGE_TRANSFER_BIT,
                        VK_ACCESS_SHADER_WRITE_BIT,
                        VK_ACCESS_TRANSFER_READ_BIT,
                    );
                    VkContext::cmd_image_barrier(
                        scale_cb,
                        hist_dst,
                        VK_IMAGE_LAYOUT_GENERAL,
                        VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                        VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,
                        VK_PIPELINE_STAGE_TRANSFER_BIT,
                        VK_ACCESS_MEMORY_READ_BIT,
                        VK_ACCESS_TRANSFER_WRITE_BIT,
                    );
                    let cp = VkImageCopy {
                        srcSubresource: VkImageSubresourceLayers {
                            aspectMask: VK_IMAGE_ASPECT_COLOR_BIT,
                            mipLevel: 0,
                            baseArrayLayer: 0,
                            layerCount: 1,
                        },
                        srcOffset: VkOffset3D::default(),
                        dstSubresource: VkImageSubresourceLayers {
                            aspectMask: VK_IMAGE_ASPECT_COLOR_BIT,
                            mipLevel: 0,
                            baseArrayLayer: 0,
                            layerCount: 1,
                        },
                        dstOffset: VkOffset3D::default(),
                        extent: VkExtent3D {
                            width: sc.extent.width,
                            height: sc.extent.height,
                            depth: 1,
                        },
                    };
                    vkCmdCopyImage(
                        scale_cb,
                        up_img,
                        VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                        hist_dst,
                        VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                        1,
                        &cp,
                    );
                    VkContext::cmd_image_barrier(
                        scale_cb,
                        hist_dst,
                        VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                        VK_IMAGE_LAYOUT_GENERAL,
                        VK_PIPELINE_STAGE_TRANSFER_BIT,
                        VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,
                        VK_ACCESS_TRANSFER_WRITE_BIT,
                        VK_ACCESS_MEMORY_READ_BIT,
                    );
                    VkContext::cmd_image_barrier(
                        scale_cb,
                        up_img,
                        VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                        VK_IMAGE_LAYOUT_GENERAL,
                        VK_PIPELINE_STAGE_TRANSFER_BIT,
                        VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                        VK_ACCESS_TRANSFER_READ_BIT,
                        VK_ACCESS_SHADER_WRITE_BIT,
                    );
                }

                check_vk(vkEndCommandBuffer(scale_cb), "vkEndCommandBuffer(sgsr)").unwrap();

                let wait_stage = VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT;
                let wait_sem = gpu_wait_sem.unwrap_or(VK_NULL_HANDLE);
                let sig_sem = if want_release_fd {
                    rel_sync_sem.unwrap()
                } else {
                    VK_NULL_HANDLE
                };
                let si = VkSubmitInfo {
                    sType: VK_STRUCTURE_TYPE_SUBMIT_INFO,
                    pNext: ptr::null(),
                    waitSemaphoreCount: if gpu_wait_sem.is_some() { 1 } else { 0 },
                    pWaitSemaphores: if gpu_wait_sem.is_some() { &wait_sem } else { ptr::null() },
                    pWaitDstStageMask: if gpu_wait_sem.is_some() { &wait_stage } else { ptr::null() },
                    commandBufferCount: 1,
                    pCommandBuffers: &scale_cb,
                    signalSemaphoreCount: if want_release_fd { 1 } else { 0 },
                    pSignalSemaphores: if want_release_fd { &sig_sem } else { ptr::null() },
                };
                check_vk(vkQueueSubmit(ctx.gfx_queue, 1, &si, scale_fence), "vkQueueSubmit(sgsr)").unwrap();

                // Export real sync_file release fence asynchronously right after submit
                if !release_res.is_null() {
                    if want_release_fd {
                        match ctx.export_sync_fd_semaphore(sig_sem) {
                            Ok(rel_fd) => {
                                srv.send_fenced_release(release_res, rel_fd);
                                fenced_releases += 1;
                            }
                            Err(_) => srv.send_fenced_release(release_res, -1),
                        }
                    } else {
                        srv.send_fenced_release(release_res, -1);
                    }
                }

                check_vk(vkWaitForFences(ctx.device, 1, &scale_fence, VK_TRUE, u64::MAX), "wait(sgsr)").unwrap();
                check_vk(vkResetFences(ctx.device, 1, &scale_fence), "reset(sgsr)").unwrap();

                let mut ts = [0u64; 2];
                if vkGetQueryPoolResults(
                    ctx.device,
                    qp,
                    0,
                    2,
                    std::mem::size_of_val(&ts),
                    ts.as_mut_ptr() as *mut c_void,
                    8,
                    VK_QUERY_RESULT_64_BIT | VK_QUERY_RESULT_WAIT_BIT,
                ) == VK_SUCCESS
                {
                    if guest_frames >= 5 {
                        let dt_us = ts[1].saturating_sub(ts[0]) as f64 * ctx.timestamp_period_ns as f64 / 1000.0;
                        sgsr_gpu_us.push(dt_us);
                    }
                }
            }

            if !is_dmabuf {
                WlProxyServer::free_shm_pixels(shm_rgba);
            } else {
                srv.release_buffer(wl_buf_res);
            }

            // Update adaptive guest interval EMA from true arrival-to-arrival period
            let now_arrival = Instant::now();
            if let Some(la) = last_guest_arrival {
                let dt_s = (now_arrival - la).as_secs_f64();
                if dt_s >= 0.002 && dt_s <= 0.100 {
                    ema_guest_dt_sec = 0.8 * ema_guest_dt_sec + 0.2 * dt_s;
                }
            }
            last_guest_arrival = Some(now_arrival);

            // Mode 2 (Optical Flow): synthesize and present midpoint frame with adaptive pacing
            if let Some(ref mut ofg) = of_gen {
                let t_of0 = Instant::now();
                match ofg.generate_midpoint(&ctx, of_interp_cb, of_interp_fence) {
                    Ok(true) => {
                        let dt_of_ms = t_of0.elapsed().as_secs_f64() * 1000.0;
                        if guest_frames >= 5 {
                            of_total_ms.push(dt_of_ms);
                        }
                        match present_image_to_swapchain(
                            &ctx,
                            &sc,
                            ofg.interp_img,
                            VK_IMAGE_LAYOUT_GENERAL,
                            pres_cbs[pres_slot],
                            img_avails[pres_slot],
                            render_dones[pres_slot],
                            pres_fences[pres_slot],
                        ) {
                            Ok(true) => {
                                let now = Instant::now();
                                if let Some(lp) = last_present_time {
                                    if guest_frames >= 5 {
                                        present_intervals_ms.push((now - lp).as_secs_f64() * 1000.0);
                                    }
                                }
                                last_present_time = Some(now);
                                host_presents += 1;
                                pres_slot = (pres_slot + 1) % PRES_SLOTS;
                            }
                            Ok(false) => {
                                pending_resize_target = Some((host_win.width(), host_win.height()));
                            }
                            Err(e) => eprintln!("present(midpoint) error: {e}"),
                        }
                        let half_s = if fixed_pacing {
                            0.5 / (guest_fps.max(1) as f64)
                        } else {
                            (0.5 * ema_guest_dt_sec).clamp(0.002, 0.040)
                        };
                        std::thread::sleep(Duration::from_secs_f64(half_s));
                    }
                    Ok(false) => {}
                    Err(e) => eprintln!("optical flow error: {e}"),
                }
            }

            // Present real frame to host Wayland swapchain (Smooth Motion doubles FPS automatically)
            match present_image_to_swapchain(
                &ctx,
                &sc,
                up_img,
                VK_IMAGE_LAYOUT_GENERAL,
                pres_cbs[pres_slot],
                img_avails[pres_slot],
                render_dones[pres_slot],
                pres_fences[pres_slot],
            ) {
                Ok(true) => {}
                Ok(false) => {
                    pending_resize_target = Some((host_win.width(), host_win.height()));
                    srv.notify_presented(monotonic_ns(), refresh_ns, guest_frames);
                    continue;
                }
                Err(e) => {
                    eprintln!("present(real) error: {e}");
                    break;
                }
            }

            let now = Instant::now();
            if let Some(lp) = last_present_time {
                if guest_frames >= 5 {
                    present_intervals_ms.push((now - lp).as_secs_f64() * 1000.0);
                }
            }
            last_present_time = Some(now);
            if let Some(lg) = last_guest_time {
                if guest_frames >= 5 {
                    guest_intervals_ms.push((now - lg).as_secs_f64() * 1000.0);
                }
            }
            last_guest_time = Some(now);

            host_presents += 1;
            pres_slot = (pres_slot + 1) % PRES_SLOTS;
            guest_frames += 1;

            srv.notify_presented(monotonic_ns(), refresh_ns, guest_frames);
            if max_frames > 0 && guest_frames >= max_frames {
                break;
            }
        }
    }

    println!("=== nvpresent-sidecar summary ===");
    println!(
        "  guest_frames={} host_presents={} dmabuf_imports={} cache_hits={} shm_frames={} overlay_blends={} sync_fd_acquires={} fenced_releases={} resizes={}",
        guest_frames,
        host_presents,
        imports_total,
        cache_hits,
        shm_frames,
        overlay_blends,
        sync_fd_acquires,
        fenced_releases,
        resizes_done
    );
    if !sgsr_gpu_us.is_empty() {
        sgsr_gpu_us.sort_by(|a, b| a.total_cmp(b));
        let avg = sgsr_gpu_us.iter().sum::<f64>() / sgsr_gpu_us.len() as f64;
        let p50 = sgsr_gpu_us[sgsr_gpu_us.len() / 2];
        let p99 = sgsr_gpu_us[((sgsr_gpu_us.len() - 1) as f64 * 0.99) as usize];
        println!(
            "  Upscale ({:?}) GPU pass: n={} avg={:.1}us p50={:.1}us p99={:.1}us min={:.1}us max={:.1}us",
            upscale,
            sgsr_gpu_us.len(),
            avg,
            p50,
            p99,
            sgsr_gpu_us[0],
            sgsr_gpu_us[sgsr_gpu_us.len() - 1]
        );
    }
    if !of_total_ms.is_empty() {
        if let Some(st) = FrameStats::from_ms(&of_total_ms) {
            println!("  {}", st.format_line("NVOFA+Warp E2E (ms) "));
        }
        println!(
            "  Adaptive pacing final EMA guest dt: {:.3}ms ({:.1} FPS, mode={})",
            ema_guest_dt_sec * 1000.0,
            1.0 / ema_guest_dt_sec,
            if fixed_pacing { "fixed" } else { "adaptive" }
        );
    }
    if let Some(st) = FrameStats::from_ms(&guest_intervals_ms) {
        println!("  {}", st.format_line("Guest Frame Interval"));
    }
    if let Some(st) = FrameStats::from_ms(&present_intervals_ms) {
        println!("  {}", st.format_line("Host Present Delta  "));
    }

    unsafe {
        let _ = vkDeviceWaitIdle(ctx.device);
        for (_, entry) in cache.drain() {
            vkDestroyImageView(ctx.device, entry.view, ptr::null());
            vkDestroyImage(ctx.device, entry.image, ptr::null());
            vkFreeMemory(ctx.device, entry.memory, ptr::null());
        }
        if let Some(ref mut sp) = shm_primary {
            sp.destroy(&ctx);
        }
        if let Some(ref mut so) = shm_overlay {
            so.destroy(&ctx);
        }
        if let Some(ref mut ofg) = of_gen {
            ofg.destroy(&ctx);
        }
        vkDestroySemaphore(ctx.device, acq_sync_sem, ptr::null());
        if let Some(s) = rel_sync_sem {
            vkDestroySemaphore(ctx.device, s, ptr::null());
        }
        vkDestroyFence(ctx.device, of_interp_fence, ptr::null());
        for i in 0..PRES_SLOTS {
            vkDestroySemaphore(ctx.device, img_avails[i], ptr::null());
            vkDestroySemaphore(ctx.device, render_dones[i], ptr::null());
            vkDestroyFence(ctx.device, pres_fences[i], ptr::null());
        }
        vkDestroyQueryPool(ctx.device, qp, ptr::null());
        vkDestroyFence(ctx.device, scale_fence, ptr::null());
        vkDestroyDescriptorPool(ctx.device, dpool, ptr::null());
        vkDestroyPipeline(ctx.device, ov_pipe, ptr::null());
        vkDestroyPipelineLayout(ctx.device, ov_pl, ptr::null());
        vkDestroyDescriptorSetLayout(ctx.device, ov_dsl, ptr::null());
        vkDestroyPipeline(ctx.device, sgsr_pipe, ptr::null());
        vkDestroyPipelineLayout(ctx.device, sgsr_pl, ptr::null());
        vkDestroyDescriptorSetLayout(ctx.device, sgsr_dsl, ptr::null());
        vkDestroySampler(ctx.device, sampler, ptr::null());
        vkDestroyImageView(ctx.device, up_view, ptr::null());
        vkDestroyImage(ctx.device, up_img, ptr::null());
        vkFreeMemory(ctx.device, up_mem, ptr::null());
    }
    sc.destroy(&ctx);
}
