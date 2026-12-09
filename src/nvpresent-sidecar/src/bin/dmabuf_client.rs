use std::ffi::c_void;
use std::ptr;
use std::time::{Duration, Instant};

use nvpresent_sidecar::vk_ctx::VkContext;
use nvpresent_sidecar::vk_ffi::*;
use nvpresent_sidecar::wl_client::DmabufProducer;
use nvpresent_sidecar::TEST_PATTERN_SPV;

const DRM_FORMAT_ABGR8888: u32 = 0x3432_4241;

#[repr(C)]
struct TestPatternPush {
    width: u32,
    height: u32,
    frame_idx: u32,
    time_sec: f32,
}

extern "C" {
    fn close(fd: i32) -> i32;
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut socket = String::from("waydroid-nvpresent");
    let mut width = 1920u32;
    let mut height = 1080u32;
    let mut fps = 60.0f64;
    let mut frames = 120u32;
    let mut use_optimal_mod = false;
    let mut explicit_sync = false;
    let mut with_overlay = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" => { i += 1; socket = args[i].clone(); }
            "--width" => { i += 1; width = args[i].parse().unwrap(); }
            "--height" => { i += 1; height = args[i].parse().unwrap(); }
            "--fps" => { i += 1; fps = args[i].parse().unwrap(); }
            "--frames" => { i += 1; frames = args[i].parse().unwrap(); }
            "--modifier" => {
                i += 1;
                use_optimal_mod = args[i] == "optimal";
            }
            "--explicit-sync" => { explicit_sync = true; }
            "--with-overlay" => { with_overlay = true; }
            other => {
                eprintln!("unknown arg: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let ctx = VkContext::new(false, 3).unwrap_or_else(|e| {
        eprintln!("VkContext failed: {e}");
        std::process::exit(1);
    });

    let modifier = if use_optimal_mod {
        ctx.query_drm_modifiers(VK_FORMAT_R8G8B8A8_UNORM)
            .into_iter()
            .find(|&m| m != 0)
            .unwrap_or(0)
    } else {
        0
    };

    let mut prod_opt = None;
    for _ in 0..100 {
        match DmabufProducer::connect(&socket) {
            Ok(p) => {
                prod_opt = Some(p);
                break;
            }
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    let prod = prod_opt.unwrap_or_else(|| {
        eprintln!("DmabufProducer connect failed after 5s waiting for {socket}");
        std::process::exit(1);
    });

    if with_overlay {
        let ok = prod.attach_shm_subsurface(64, 64, 96, 96);
        println!("dmabuf-client attached wl_shm subsurface overlay (96x96 @ 64,64): ok={ok}");
    }

    const RING: usize = 3;
    let mut imgs = Vec::new();
    let mut mems = Vec::new();
    let mut views = Vec::new();
    let mut wl_bufs = Vec::new();
    let mut dsets = Vec::new();

    let bindings = [VkDescriptorSetLayoutBinding {
        binding: 0,
        descriptorType: VK_DESCRIPTOR_TYPE_STORAGE_IMAGE,
        descriptorCount: 1,
        stageFlags: VK_SHADER_STAGE_COMPUTE_BIT,
        pImmutableSamplers: ptr::null(),
    }];
    let (dsl, pl, pipe) = ctx
        .create_compute_pipeline(
            TEST_PATTERN_SPV,
            &bindings,
            std::mem::size_of::<TestPatternPush>() as u32,
        )
        .unwrap();

    let pool_size = VkDescriptorPoolSize {
        ty: VK_DESCRIPTOR_TYPE_STORAGE_IMAGE,
        descriptorCount: RING as u32,
    };
    let dp_ci = VkDescriptorPoolCreateInfo {
        sType: VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO,
        pNext: ptr::null(),
        flags: 0,
        maxSets: RING as u32,
        poolSizeCount: 1,
        pPoolSizes: &pool_size,
    };
    let mut dpool: VkDescriptorPool = VK_NULL_HANDLE;
    unsafe { check_vk(vkCreateDescriptorPool(ctx.device, &dp_ci, ptr::null(), &mut dpool), "dpool").unwrap() };

    for slot in 0..RING {
        let (img, mem, view, fd, stride, offset, actual_mod) = ctx
            .create_exportable_dmabuf_image(
                width,
                height,
                VK_FORMAT_R8G8B8A8_UNORM,
                VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
                modifier,
            )
            .unwrap_or_else(|e| {
                eprintln!("create_exportable_dmabuf_image failed: {e}");
                std::process::exit(1);
            });
        let wl_buf = prod
            .create_buffer(fd, width, height, stride, offset, DRM_FORMAT_ABGR8888, actual_mod)
            .unwrap();
        unsafe { close(fd) };

        let ds_ai = VkDescriptorSetAllocateInfo {
            sType: VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
            pNext: ptr::null(),
            descriptorPool: dpool,
            descriptorSetCount: 1,
            pSetLayouts: &dsl,
        };
        let mut dset: VkDescriptorSet = VK_NULL_HANDLE;
        unsafe {
            check_vk(vkAllocateDescriptorSets(ctx.device, &ds_ai, &mut dset), "alloc dset").unwrap();
            let info = VkDescriptorImageInfo {
                sampler: VK_NULL_HANDLE,
                imageView: view,
                imageLayout: VK_IMAGE_LAYOUT_GENERAL,
            };
            let w = VkWriteDescriptorSet {
                sType: VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
                pNext: ptr::null(),
                dstSet: dset,
                dstBinding: 0,
                dstArrayElement: 0,
                descriptorCount: 1,
                descriptorType: VK_DESCRIPTOR_TYPE_STORAGE_IMAGE,
                pImageInfo: &info,
                pBufferInfo: ptr::null(),
                pTexelBufferView: ptr::null(),
            };
            vkUpdateDescriptorSets(ctx.device, 1, &w, 0, ptr::null());
        }
        if slot == 0 {
            println!(
                "dmabuf-client connected to {}: {}x{} stride={} modifier=0x{:016x} ring={} explicit_sync={}",
                socket, width, height, stride, actual_mod, RING, explicit_sync
            );
        }
        imgs.push(img);
        mems.push(mem);
        views.push(view);
        wl_bufs.push(wl_buf);
        dsets.push(dset);
    }

    let cb = ctx.alloc_cmd_buf(ctx.cmd_pool).unwrap();
    let fence = ctx.create_fence(false).unwrap();
    let export_sem = if explicit_sync && ctx.has_sync_fd_semaphore {
        Some(ctx.create_exportable_sync_fd_semaphore().unwrap())
    } else {
        None
    };

    let bi = VkCommandBufferBeginInfo {
        sType: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
        pNext: ptr::null(),
        flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
        pInheritanceInfo: ptr::null(),
    };

    let period = Duration::from_secs_f64(1.0 / fps.max(1.0));
    let t0 = Instant::now();
    let mut deadline = t0;

    for f in 0..frames {
        deadline += period;
        let now = Instant::now();
        if deadline > now {
            std::thread::sleep(deadline - now);
        }

        let slot = (f as usize) % RING;
        let ppc = TestPatternPush {
            width,
            height,
            frame_idx: f,
            time_sec: t0.elapsed().as_secs_f32(),
        };
        let mut acq_fd = -1i32;

        unsafe {
            check_vk(vkResetCommandBuffer(cb, 0), "reset cb").unwrap();
            check_vk(vkBeginCommandBuffer(cb, &bi), "begin cb").unwrap();
            VkContext::cmd_image_barrier(
                cb,
                imgs[slot],
                VK_IMAGE_LAYOUT_UNDEFINED,
                VK_IMAGE_LAYOUT_GENERAL,
                VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                0,
                VK_ACCESS_SHADER_WRITE_BIT,
            );
            vkCmdBindPipeline(cb, VK_PIPELINE_BIND_POINT_COMPUTE, pipe);
            vkCmdBindDescriptorSets(cb, VK_PIPELINE_BIND_POINT_COMPUTE, pl, 0, 1, &dsets[slot], 0, ptr::null());
            vkCmdPushConstants(
                cb,
                pl,
                VK_SHADER_STAGE_COMPUTE_BIT,
                0,
                std::mem::size_of::<TestPatternPush>() as u32,
                (&ppc as *const TestPatternPush) as *const c_void,
            );
            vkCmdDispatch(cb, width.div_ceil(16), height.div_ceil(16), 1);
            check_vk(vkEndCommandBuffer(cb), "end cb").unwrap();

            let sig = export_sem.unwrap_or(VK_NULL_HANDLE);
            let si = VkSubmitInfo {
                sType: VK_STRUCTURE_TYPE_SUBMIT_INFO,
                pNext: ptr::null(),
                waitSemaphoreCount: 0,
                pWaitSemaphores: ptr::null(),
                pWaitDstStageMask: ptr::null(),
                commandBufferCount: 1,
                pCommandBuffers: &cb,
                signalSemaphoreCount: if export_sem.is_some() { 1 } else { 0 },
                pSignalSemaphores: if export_sem.is_some() { &sig } else { ptr::null() },
            };
            check_vk(vkQueueSubmit(ctx.gfx_queue, 1, &si, fence), "submit").unwrap();

            if let Some(sem) = export_sem {
                acq_fd = ctx.export_sync_fd_semaphore(sem).unwrap_or(-1);
            } else {
                check_vk(vkWaitForFences(ctx.device, 1, &fence, VK_TRUE, u64::MAX), "wait").unwrap();
                check_vk(vkResetFences(ctx.device, 1, &fence), "reset fence").unwrap();
            }
        }

        prod.commit(wl_bufs[slot], width, height, acq_fd, explicit_sync);
        if acq_fd >= 0 {
            unsafe { close(acq_fd) };
        }
        if export_sem.is_some() {
            unsafe {
                check_vk(vkWaitForFences(ctx.device, 1, &fence, VK_TRUE, u64::MAX), "wait").unwrap();
                check_vk(vkResetFences(ctx.device, 1, &fence), "reset fence").unwrap();
            }
        }
    }

    let elapsed = t0.elapsed().as_secs_f64();
    std::thread::sleep(Duration::from_millis(80));
    let st = prod.stats();
    println!(
        "dmabuf-client sent {} frames in {:.3}s ({:.2} FPS) | cfg={}x{} (count={}) fenced_rel={} immed_rel={}",
        frames,
        elapsed,
        frames as f64 / elapsed,
        st.configured_width,
        st.configured_height,
        st.configure_count,
        st.fenced_releases,
        st.immediate_releases
    );

    for wb in wl_bufs {
        DmabufProducer::destroy_buffer(wb);
    }
    unsafe {
        let _ = vkDeviceWaitIdle(ctx.device);
        if let Some(s) = export_sem {
            vkDestroySemaphore(ctx.device, s, ptr::null());
        }
        vkDestroyFence(ctx.device, fence, ptr::null());
        vkDestroyDescriptorPool(ctx.device, dpool, ptr::null());
        vkDestroyPipeline(ctx.device, pipe, ptr::null());
        vkDestroyPipelineLayout(ctx.device, pl, ptr::null());
        vkDestroyDescriptorSetLayout(ctx.device, dsl, ptr::null());
        for s in 0..RING {
            vkDestroyImageView(ctx.device, views[s], ptr::null());
            vkDestroyImage(ctx.device, imgs[s], ptr::null());
            vkFreeMemory(ctx.device, mems[s], ptr::null());
        }
    }
}
