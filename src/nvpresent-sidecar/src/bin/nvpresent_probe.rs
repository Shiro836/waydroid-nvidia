use std::ffi::c_void;
use std::ptr;
use std::time::{Duration, Instant};

use nvpresent_sidecar::stats::FrameStats;
use nvpresent_sidecar::vk_ctx::{format_name, VkContext, WaylandSwapchain};
use nvpresent_sidecar::vk_ffi::*;
use nvpresent_sidecar::wl_client::WlClientWindow;
use nvpresent_sidecar::{SGSR1_SPV, TEST_PATTERN_SPV};

#[repr(C)]
struct TestPatternPush {
    width: u32,
    height: u32,
    frame_idx: u32,
    time_sec: f32,
}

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

fn parse_present_mode(s: &str) -> VkPresentModeKHR {
    match s {
        "immediate" => VK_PRESENT_MODE_IMMEDIATE_KHR,
        "mailbox" => VK_PRESENT_MODE_MAILBOX_KHR,
        "fifo" => VK_PRESENT_MODE_FIFO_KHR,
        "fifo_relaxed" => VK_PRESENT_MODE_FIFO_RELAXED_KHR,
        other => panic!("unknown present mode: {other}"),
    }
}

fn present_mode_name(m: VkPresentModeKHR) -> &'static str {
    match m {
        VK_PRESENT_MODE_IMMEDIATE_KHR => "IMMEDIATE",
        VK_PRESENT_MODE_MAILBOX_KHR => "MAILBOX",
        VK_PRESENT_MODE_FIFO_KHR => "FIFO",
        VK_PRESENT_MODE_FIFO_RELAXED_KHR => "FIFO_RELAXED",
        _ => "OTHER",
    }
}

fn print_optical_flow_info(ctx: &VkContext) {
    let of = &ctx.of_caps;
    println!("=== VK_NV_optical_flow ===");
    println!("  device: {}", ctx.device_name);
    println!("  supported: {}  queue_family: {:?}", of.supported, of.queue_family);
    if of.supported {
        let p = &of.props;
        println!(
            "  outputGridSizes=0x{:x} hintGridSizes=0x{:x} hint={} cost={} bidir={} global={}",
            p.supportedOutputGridSizes,
            p.supportedHintGridSizes,
            p.hintSupported,
            p.costSupported,
            p.bidirectionalFlowSupported,
            p.globalFlowSupported
        );
        println!(
            "  resolution range: {}x{} .. {}x{} (maxRegions={})",
            p.minWidth, p.minHeight, p.maxWidth, p.maxHeight, p.maxNumRegionsOfInterest
        );
        let fmt_list = |v: &[VkFormat]| {
            v.iter()
                .map(|&f| format_name(f))
                .collect::<Vec<_>>()
                .join(", ")
        };
        println!("  INPUT  formats: [{}]", fmt_list(&of.input_formats));
        println!("  OUTPUT formats: [{}]", fmt_list(&of.output_formats));
        println!("  COST   formats: [{}]", fmt_list(&of.cost_formats));
    }
}

fn bench_sgsr1(ctx: &VkContext, src_w: u32, src_h: u32, dst_w: u32, dst_h: u32, iters: u32) -> Result<(), String> {
    let (src_img, src_mem, src_view) = ctx.create_image_2d(
        src_w,
        src_h,
        VK_FORMAT_R8G8B8A8_UNORM,
        VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_SAMPLED_BIT,
    )?;
    let (dst_img, dst_mem, dst_view) = ctx.create_image_2d(
        dst_w,
        dst_h,
        VK_FORMAT_R8G8B8A8_UNORM,
        VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
    )?;
    let sampler = ctx.create_linear_sampler()?;

    let pat_bindings = [VkDescriptorSetLayoutBinding {
        binding: 0,
        descriptorType: VK_DESCRIPTOR_TYPE_STORAGE_IMAGE,
        descriptorCount: 1,
        stageFlags: VK_SHADER_STAGE_COMPUTE_BIT,
        pImmutableSamplers: ptr::null(),
    }];
    let (pat_dsl, pat_pl, pat_pipe) =
        ctx.create_compute_pipeline(TEST_PATTERN_SPV, &pat_bindings, std::mem::size_of::<TestPatternPush>() as u32)?;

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
    let (sgsr_dsl, sgsr_pl, sgsr_pipe) =
        ctx.create_compute_pipeline(SGSR1_SPV, &sgsr_bindings, std::mem::size_of::<SgsrPush>() as u32)?;

    let pool_sizes = [
        VkDescriptorPoolSize {
            ty: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
            descriptorCount: 2,
        },
        VkDescriptorPoolSize {
            ty: VK_DESCRIPTOR_TYPE_STORAGE_IMAGE,
            descriptorCount: 4,
        },
    ];
    let dp_ci = VkDescriptorPoolCreateInfo {
        sType: VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO,
        pNext: ptr::null(),
        flags: 0,
        maxSets: 4,
        poolSizeCount: pool_sizes.len() as u32,
        pPoolSizes: pool_sizes.as_ptr(),
    };
    let mut dpool: VkDescriptorPool = VK_NULL_HANDLE;
    unsafe { check_vk(vkCreateDescriptorPool(ctx.device, &dp_ci, ptr::null(), &mut dpool), "vkCreateDescriptorPool")? };

    let layouts = [pat_dsl, sgsr_dsl];
    let ds_ai = VkDescriptorSetAllocateInfo {
        sType: VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
        pNext: ptr::null(),
        descriptorPool: dpool,
        descriptorSetCount: 2,
        pSetLayouts: layouts.as_ptr(),
    };
    let mut dsets = [VK_NULL_HANDLE; 2];
    unsafe { check_vk(vkAllocateDescriptorSets(ctx.device, &ds_ai, dsets.as_mut_ptr()), "vkAllocateDescriptorSets")? };

    let pat_img_info = VkDescriptorImageInfo {
        sampler: VK_NULL_HANDLE,
        imageView: src_view,
        imageLayout: VK_IMAGE_LAYOUT_GENERAL,
    };
    let sgsr_src_info = VkDescriptorImageInfo {
        sampler,
        imageView: src_view,
        imageLayout: VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
    };
    let sgsr_dst_info = VkDescriptorImageInfo {
        sampler: VK_NULL_HANDLE,
        imageView: dst_view,
        imageLayout: VK_IMAGE_LAYOUT_GENERAL,
    };
    let writes = [
        VkWriteDescriptorSet {
            sType: VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
            pNext: ptr::null(),
            dstSet: dsets[0],
            dstBinding: 0,
            dstArrayElement: 0,
            descriptorCount: 1,
            descriptorType: VK_DESCRIPTOR_TYPE_STORAGE_IMAGE,
            pImageInfo: &pat_img_info,
            pBufferInfo: ptr::null(),
            pTexelBufferView: ptr::null(),
        },
        VkWriteDescriptorSet {
            sType: VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
            pNext: ptr::null(),
            dstSet: dsets[1],
            dstBinding: 0,
            dstArrayElement: 0,
            descriptorCount: 1,
            descriptorType: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
            pImageInfo: &sgsr_src_info,
            pBufferInfo: ptr::null(),
            pTexelBufferView: ptr::null(),
        },
        VkWriteDescriptorSet {
            sType: VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
            pNext: ptr::null(),
            dstSet: dsets[1],
            dstBinding: 1,
            dstArrayElement: 0,
            descriptorCount: 1,
            descriptorType: VK_DESCRIPTOR_TYPE_STORAGE_IMAGE,
            pImageInfo: &sgsr_dst_info,
            pBufferInfo: ptr::null(),
            pTexelBufferView: ptr::null(),
        },
    ];
    unsafe { vkUpdateDescriptorSets(ctx.device, writes.len() as u32, writes.as_ptr(), 0, ptr::null()) };

    let cb = ctx.alloc_cmd_buf(ctx.cmd_pool)?;
    let qp = ctx.create_timestamp_pool(2)?;
    let fence = ctx.create_fence(false)?;

    // Fill source image once
    let bi = VkCommandBufferBeginInfo {
        sType: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
        pNext: ptr::null(),
        flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
        pInheritanceInfo: ptr::null(),
    };
    unsafe {
        check_vk(vkBeginCommandBuffer(cb, &bi), "vkBeginCommandBuffer")?;
        VkContext::cmd_image_barrier(
            cb,
            src_img,
            VK_IMAGE_LAYOUT_UNDEFINED,
            VK_IMAGE_LAYOUT_GENERAL,
            VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
            0,
            VK_ACCESS_SHADER_WRITE_BIT,
        );
        VkContext::cmd_image_barrier(
            cb,
            dst_img,
            VK_IMAGE_LAYOUT_UNDEFINED,
            VK_IMAGE_LAYOUT_GENERAL,
            VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
            0,
            VK_ACCESS_SHADER_WRITE_BIT,
        );
        vkCmdBindPipeline(cb, VK_PIPELINE_BIND_POINT_COMPUTE, pat_pipe);
        vkCmdBindDescriptorSets(cb, VK_PIPELINE_BIND_POINT_COMPUTE, pat_pl, 0, 1, &dsets[0], 0, ptr::null());
        let ppc = TestPatternPush {
            width: src_w,
            height: src_h,
            frame_idx: 1,
            time_sec: 1.0,
        };
        vkCmdPushConstants(
            cb,
            pat_pl,
            VK_SHADER_STAGE_COMPUTE_BIT,
            0,
            std::mem::size_of::<TestPatternPush>() as u32,
            (&ppc as *const TestPatternPush) as *const c_void,
        );
        vkCmdDispatch(cb, src_w.div_ceil(16), src_h.div_ceil(16), 1);
        VkContext::cmd_image_barrier(
            cb,
            src_img,
            VK_IMAGE_LAYOUT_GENERAL,
            VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
            VK_ACCESS_SHADER_WRITE_BIT,
            VK_ACCESS_SHADER_READ_BIT,
        );
        check_vk(vkEndCommandBuffer(cb), "vkEndCommandBuffer")?;
        let si = VkSubmitInfo {
            sType: VK_STRUCTURE_TYPE_SUBMIT_INFO,
            pNext: ptr::null(),
            waitSemaphoreCount: 0,
            pWaitSemaphores: ptr::null(),
            pWaitDstStageMask: ptr::null(),
            commandBufferCount: 1,
            pCommandBuffers: &cb,
            signalSemaphoreCount: 0,
            pSignalSemaphores: ptr::null(),
        };
        check_vk(vkQueueSubmit(ctx.gfx_queue, 1, &si, fence), "vkQueueSubmit")?;
        check_vk(vkWaitForFences(ctx.device, 1, &fence, VK_TRUE, u64::MAX), "vkWaitForFences")?;
        check_vk(vkResetFences(ctx.device, 1, &fence), "vkResetFences")?;
    }

    let mut gpu_us = Vec::with_capacity(iters as usize);
    let spc = SgsrPush {
        src_w,
        src_h,
        dst_w,
        dst_h,
        edge_threshold: 0.03,
        edge_sharpness: 1.5,
        mode: 0,
        pad: 0,
    };

    for i in 0..(iters + 10) {
        unsafe {
            check_vk(vkResetCommandBuffer(cb, 0), "vkResetCommandBuffer")?;
            check_vk(vkBeginCommandBuffer(cb, &bi), "vkBeginCommandBuffer")?;
            vkCmdResetQueryPool(cb, qp, 0, 2);
            vkCmdWriteTimestamp(cb, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, qp, 0);
            vkCmdBindPipeline(cb, VK_PIPELINE_BIND_POINT_COMPUTE, sgsr_pipe);
            vkCmdBindDescriptorSets(cb, VK_PIPELINE_BIND_POINT_COMPUTE, sgsr_pl, 0, 1, &dsets[1], 0, ptr::null());
            vkCmdPushConstants(
                cb,
                sgsr_pl,
                VK_SHADER_STAGE_COMPUTE_BIT,
                0,
                std::mem::size_of::<SgsrPush>() as u32,
                (&spc as *const SgsrPush) as *const c_void,
            );
            vkCmdDispatch(cb, dst_w.div_ceil(16), dst_h.div_ceil(16), 1);
            vkCmdWriteTimestamp(cb, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, qp, 1);
            check_vk(vkEndCommandBuffer(cb), "vkEndCommandBuffer")?;

            let si = VkSubmitInfo {
                sType: VK_STRUCTURE_TYPE_SUBMIT_INFO,
                pNext: ptr::null(),
                waitSemaphoreCount: 0,
                pWaitSemaphores: ptr::null(),
                pWaitDstStageMask: ptr::null(),
                commandBufferCount: 1,
                pCommandBuffers: &cb,
                signalSemaphoreCount: 0,
                pSignalSemaphores: ptr::null(),
            };
            check_vk(vkQueueSubmit(ctx.gfx_queue, 1, &si, fence), "vkQueueSubmit")?;
            check_vk(vkWaitForFences(ctx.device, 1, &fence, VK_TRUE, u64::MAX), "vkWaitForFences")?;
            check_vk(vkResetFences(ctx.device, 1, &fence), "vkResetFences")?;

            let mut ts = [0u64; 2];
            check_vk(
                vkGetQueryPoolResults(
                    ctx.device,
                    qp,
                    0,
                    2,
                    std::mem::size_of_val(&ts),
                    ts.as_mut_ptr() as *mut c_void,
                    8,
                    VK_QUERY_RESULT_64_BIT | VK_QUERY_RESULT_WAIT_BIT,
                ),
                "vkGetQueryPoolResults",
            )?;
            if i >= 10 {
                let dt_ns = ts[1].saturating_sub(ts[0]) as f64 * ctx.timestamp_period_ns as f64;
                gpu_us.push(dt_ns / 1000.0);
            }
        }
    }

    gpu_us.sort_by(|a, b| a.total_cmp(b));
    let avg = gpu_us.iter().sum::<f64>() / gpu_us.len() as f64;
    let p50 = gpu_us[gpu_us.len() / 2];
    let p99 = gpu_us[((gpu_us.len() - 1) as f64 * 0.99) as usize];
    println!(
        "SGSR1 GPU pass {}x{} -> {}x{} (n={}): avg={:.1}us p50={:.1}us p99={:.1}us min={:.1}us max={:.1}us",
        src_w,
        src_h,
        dst_w,
        dst_h,
        gpu_us.len(),
        avg,
        p50,
        p99,
        gpu_us[0],
        gpu_us[gpu_us.len() - 1]
    );

    unsafe {
        vkDestroyFence(ctx.device, fence, ptr::null());
        vkDestroyQueryPool(ctx.device, qp, ptr::null());
        vkDestroyDescriptorPool(ctx.device, dpool, ptr::null());
        vkDestroyPipeline(ctx.device, pat_pipe, ptr::null());
        vkDestroyPipelineLayout(ctx.device, pat_pl, ptr::null());
        vkDestroyDescriptorSetLayout(ctx.device, pat_dsl, ptr::null());
        vkDestroyPipeline(ctx.device, sgsr_pipe, ptr::null());
        vkDestroyPipelineLayout(ctx.device, sgsr_pl, ptr::null());
        vkDestroyDescriptorSetLayout(ctx.device, sgsr_dsl, ptr::null());
        vkDestroySampler(ctx.device, sampler, ptr::null());
        vkDestroyImageView(ctx.device, src_view, ptr::null());
        vkDestroyImage(ctx.device, src_img, ptr::null());
        vkFreeMemory(ctx.device, src_mem, ptr::null());
        vkDestroyImageView(ctx.device, dst_view, ptr::null());
        vkDestroyImage(ctx.device, dst_img, ptr::null());
        vkFreeMemory(ctx.device, dst_mem, ptr::null());
    }
    Ok(())
}

fn bench_optical_flow(ctx: &VkContext, width: u32, height: u32, iters: u32) -> Result<(), String> {
    if !ctx.has_optical_flow {
        println!("VK_NV_optical_flow not supported on this device");
        return Ok(());
    }
    let of_queue = ctx.of_queue.ok_or("no optical flow queue")?;
    let of_pool = ctx.of_cmd_pool.ok_or("no optical flow cmd pool")?;
    let create_sess = ctx.pfn_of_create_session.ok_or("no vkCreateOpticalFlowSessionNV")?;
    let destroy_sess = ctx.pfn_of_destroy_session.ok_or("no vkDestroyOpticalFlowSessionNV")?;
    let bind_img = ctx.pfn_of_bind_image.ok_or("no vkBindOpticalFlowSessionImageNV")?;
    let cmd_exec = ctx.pfn_of_execute.ok_or("no vkCmdOpticalFlowExecuteNV")?;

    let in_fmt = if ctx.of_caps.input_formats.contains(&VK_FORMAT_B8G8R8A8_UNORM) {
        VK_FORMAT_B8G8R8A8_UNORM
    } else if ctx.of_caps.input_formats.contains(&VK_FORMAT_R8G8B8A8_UNORM) {
        VK_FORMAT_R8G8B8A8_UNORM
    } else {
        *ctx.of_caps.input_formats.first().ok_or("no optical flow input formats")?
    };
    let out_fmt = if ctx.of_caps.output_formats.contains(&VK_FORMAT_R16G16_SFIXED5_NV) {
        VK_FORMAT_R16G16_SFIXED5_NV
    } else {
        *ctx.of_caps.output_formats.first().ok_or("no optical flow output formats")?
    };

    let grid = 4u32;
    let flow_w = width.div_ceil(grid);
    let flow_h = height.div_ceil(grid);

    let (img_a, mem_a, view_a) = ctx.create_image_2d(
        width,
        height,
        in_fmt,
        VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT,
    )?;
    let (img_b, mem_b, view_b) = ctx.create_image_2d(
        width,
        height,
        in_fmt,
        VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT,
    )?;
    let (flow_fwd, mem_ff, view_ff) = ctx.create_image_2d(
        flow_w,
        flow_h,
        out_fmt,
        VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
    )?;
    let (flow_bwd, mem_fb, view_fb) = ctx.create_image_2d(
        flow_w,
        flow_h,
        out_fmt,
        VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
    )?;

    let sci = VkOpticalFlowSessionCreateInfoNV {
        sType: VK_STRUCTURE_TYPE_OPTICAL_FLOW_SESSION_CREATE_INFO_NV,
        pNext: ptr::null_mut(),
        width,
        height,
        imageFormat: in_fmt,
        flowVectorFormat: out_fmt,
        costFormat: VK_FORMAT_UNDEFINED,
        outputGridSize: VK_OPTICAL_FLOW_GRID_SIZE_4X4_BIT_NV,
        hintGridSize: 0,
        performanceLevel: VK_OPTICAL_FLOW_PERFORMANCE_LEVEL_FAST_NV,
        flags: VK_OPTICAL_FLOW_SESSION_CREATE_BOTH_DIRECTIONS_BIT_NV,
    };
    let mut session: VkOpticalFlowSessionNV = VK_NULL_HANDLE;
    unsafe {
        check_vk(
            create_sess(ctx.device, &sci, ptr::null(), &mut session),
            "vkCreateOpticalFlowSessionNV",
        )?;
        check_vk(
            bind_img(
                ctx.device,
                session,
                VK_OPTICAL_FLOW_SESSION_BINDING_POINT_INPUT_NV,
                view_a,
                VK_IMAGE_LAYOUT_GENERAL,
            ),
            "bind INPUT",
        )?;
        check_vk(
            bind_img(
                ctx.device,
                session,
                VK_OPTICAL_FLOW_SESSION_BINDING_POINT_REFERENCE_NV,
                view_b,
                VK_IMAGE_LAYOUT_GENERAL,
            ),
            "bind REFERENCE",
        )?;
        check_vk(
            bind_img(
                ctx.device,
                session,
                VK_OPTICAL_FLOW_SESSION_BINDING_POINT_FLOW_VECTOR_NV,
                view_ff,
                VK_IMAGE_LAYOUT_GENERAL,
            ),
            "bind FLOW_VECTOR",
        )?;
        check_vk(
            bind_img(
                ctx.device,
                session,
                VK_OPTICAL_FLOW_SESSION_BINDING_POINT_BACKWARD_FLOW_VECTOR_NV,
                view_fb,
                VK_IMAGE_LAYOUT_GENERAL,
            ),
            "bind BACKWARD_FLOW_VECTOR",
        )?;
    }

    // Transition images to GENERAL once on gfx queue
    let gfx_cb = ctx.alloc_cmd_buf(ctx.cmd_pool)?;
    let of_cb = ctx.alloc_cmd_buf(of_pool)?;
    let qp = ctx.create_timestamp_pool(2)?;
    let fence = ctx.create_fence(false)?;

    let bi = VkCommandBufferBeginInfo {
        sType: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
        pNext: ptr::null(),
        flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
        pInheritanceInfo: ptr::null(),
    };
    unsafe {
        check_vk(vkBeginCommandBuffer(gfx_cb, &bi), "vkBeginCommandBuffer(gfx)")?;
        for &im in &[img_a, img_b, flow_fwd, flow_bwd] {
            VkContext::cmd_image_barrier(
                gfx_cb,
                im,
                VK_IMAGE_LAYOUT_UNDEFINED,
                VK_IMAGE_LAYOUT_GENERAL,
                VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,
                0,
                VK_ACCESS_MEMORY_READ_BIT | VK_ACCESS_MEMORY_WRITE_BIT,
            );
        }
        check_vk(vkEndCommandBuffer(gfx_cb), "vkEndCommandBuffer(gfx)")?;
        let si = VkSubmitInfo {
            sType: VK_STRUCTURE_TYPE_SUBMIT_INFO,
            pNext: ptr::null(),
            waitSemaphoreCount: 0,
            pWaitSemaphores: ptr::null(),
            pWaitDstStageMask: ptr::null(),
            commandBufferCount: 1,
            pCommandBuffers: &gfx_cb,
            signalSemaphoreCount: 0,
            pSignalSemaphores: ptr::null(),
        };
        check_vk(vkQueueSubmit(ctx.gfx_queue, 1, &si, fence), "vkQueueSubmit(gfx)")?;
        check_vk(vkWaitForFences(ctx.device, 1, &fence, VK_TRUE, u64::MAX), "vkWaitForFences")?;
        check_vk(vkResetFences(ctx.device, 1, &fence), "vkResetFences")?;
    }

    let exec_info = VkOpticalFlowExecuteInfoNV {
        sType: VK_STRUCTURE_TYPE_OPTICAL_FLOW_EXECUTE_INFO_NV,
        pNext: ptr::null_mut(),
        flags: 0,
        regionCount: 0,
        pRegions: ptr::null(),
    };
    let mut of_us = Vec::with_capacity(iters as usize);
    for i in 0..(iters + 5) {
        unsafe {
            check_vk(vkResetCommandBuffer(of_cb, 0), "vkResetCommandBuffer(of)")?;
            check_vk(vkBeginCommandBuffer(of_cb, &bi), "vkBeginCommandBuffer(of)")?;
            vkCmdResetQueryPool(of_cb, qp, 0, 2);
            vkCmdWriteTimestamp(of_cb, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, qp, 0);
            cmd_exec(of_cb, session, &exec_info);
            vkCmdWriteTimestamp(of_cb, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, qp, 1);
            check_vk(vkEndCommandBuffer(of_cb), "vkEndCommandBuffer(of)")?;

            let si = VkSubmitInfo {
                sType: VK_STRUCTURE_TYPE_SUBMIT_INFO,
                pNext: ptr::null(),
                waitSemaphoreCount: 0,
                pWaitSemaphores: ptr::null(),
                pWaitDstStageMask: ptr::null(),
                commandBufferCount: 1,
                pCommandBuffers: &of_cb,
                signalSemaphoreCount: 0,
                pSignalSemaphores: ptr::null(),
            };
            check_vk(vkQueueSubmit(of_queue, 1, &si, fence), "vkQueueSubmit(of)")?;
            check_vk(vkWaitForFences(ctx.device, 1, &fence, VK_TRUE, u64::MAX), "vkWaitForFences(of)")?;
            check_vk(vkResetFences(ctx.device, 1, &fence), "vkResetFences(of)")?;

            let mut ts = [0u64; 2];
            check_vk(
                vkGetQueryPoolResults(
                    ctx.device,
                    qp,
                    0,
                    2,
                    std::mem::size_of_val(&ts),
                    ts.as_mut_ptr() as *mut c_void,
                    8,
                    VK_QUERY_RESULT_64_BIT | VK_QUERY_RESULT_WAIT_BIT,
                ),
                "vkGetQueryPoolResults(of)",
            )?;
            if i >= 5 {
                let dt_ns = ts[1].saturating_sub(ts[0]) as f64 * ctx.timestamp_period_ns as f64;
                of_us.push(dt_ns / 1000.0);
            }
        }
    }

    of_us.sort_by(|a, b| a.total_cmp(b));
    let avg = of_us.iter().sum::<f64>() / of_us.len() as f64;
    let p50 = of_us[of_us.len() / 2];
    let p99 = of_us[((of_us.len() - 1) as f64 * 0.99) as usize];
    println!(
        "NVOFA bidir 4x4 FAST {}x{} ({}): avg={:.1}us ({:.3}ms) p50={:.1}us p99={:.1}us min={:.1}us max={:.1}us",
        width,
        height,
        format_name(in_fmt),
        avg,
        avg / 1000.0,
        p50,
        p99,
        of_us[0],
        of_us[of_us.len() - 1]
    );

    unsafe {
        destroy_sess(ctx.device, session, ptr::null());
        vkDestroyFence(ctx.device, fence, ptr::null());
        vkDestroyQueryPool(ctx.device, qp, ptr::null());
        for (v, im, m) in [
            (view_a, img_a, mem_a),
            (view_b, img_b, mem_b),
            (view_ff, flow_fwd, mem_ff),
            (view_fb, flow_bwd, mem_fb),
        ] {
            vkDestroyImageView(ctx.device, v, ptr::null());
            vkDestroyImage(ctx.device, im, ptr::null());
            vkFreeMemory(ctx.device, m, ptr::null());
        }
    }
    Ok(())
}

fn run_wayland_present_test(
    ctx: &VkContext,
    width: u32,
    height: u32,
    present_mode: VkPresentModeKHR,
    min_images: u32,
    target_fps: f64,
    frames: u32,
    fullscreen: bool,
) -> Result<(), String> {
    let win = WlClientWindow::connect(None, "nvpresent-probe", width, height, fullscreen)?;
    let w = win.width();
    let h = win.height();
    println!(
        "Wayland window {}x{} (output refresh={:.2}Hz, wp_presentation clock_id={})",
        w,
        h,
        win.output_refresh_hz(),
        win.presentation_clock_id()
    );

    let mut sc = WaylandSwapchain::create(
        ctx,
        win.display_ptr(),
        win.surface_ptr(),
        w,
        h,
        present_mode,
        min_images,
    )?;
    let modes_str = sc
        .supported_modes
        .iter()
        .map(|&m| present_mode_name(m))
        .collect::<Vec<_>>()
        .join(",");
    println!(
        "Swapchain: {}x{} fmt={} mode={} (supported=[{}]) images={} (caps min={} max={} usage=0x{:x})",
        sc.extent.width,
        sc.extent.height,
        format_name(sc.format),
        present_mode_name(sc.present_mode),
        modes_str,
        sc.images.len(),
        sc.caps.minImageCount,
        sc.caps.maxImageCount,
        sc.caps.supportedUsageFlags
    );

    // Render into a dedicated storage image then copy into the swapchain image so swapchain
    // does not depend on STORAGE usage and stays maximally compatible with presentation layers.
    let (render_img, render_mem, render_view) = ctx.create_image_2d(
        sc.extent.width,
        sc.extent.height,
        VK_FORMAT_R8G8B8A8_UNORM,
        VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
    )?;

    let bindings = [VkDescriptorSetLayoutBinding {
        binding: 0,
        descriptorType: VK_DESCRIPTOR_TYPE_STORAGE_IMAGE,
        descriptorCount: 1,
        stageFlags: VK_SHADER_STAGE_COMPUTE_BIT,
        pImmutableSamplers: ptr::null(),
    }];
    let (dsl, pl, pipe) = ctx.create_compute_pipeline(
        TEST_PATTERN_SPV,
        &bindings,
        std::mem::size_of::<TestPatternPush>() as u32,
    )?;

    let pool_size = VkDescriptorPoolSize {
        ty: VK_DESCRIPTOR_TYPE_STORAGE_IMAGE,
        descriptorCount: 1,
    };
    let dp_ci = VkDescriptorPoolCreateInfo {
        sType: VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO,
        pNext: ptr::null(),
        flags: 0,
        maxSets: 1,
        poolSizeCount: 1,
        pPoolSizes: &pool_size,
    };
    let mut dpool: VkDescriptorPool = VK_NULL_HANDLE;
    unsafe { check_vk(vkCreateDescriptorPool(ctx.device, &dp_ci, ptr::null(), &mut dpool), "vkCreateDescriptorPool")? };
    let ds_ai = VkDescriptorSetAllocateInfo {
        sType: VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
        pNext: ptr::null(),
        descriptorPool: dpool,
        descriptorSetCount: 1,
        pSetLayouts: &dsl,
    };
    let mut dset: VkDescriptorSet = VK_NULL_HANDLE;
    unsafe { check_vk(vkAllocateDescriptorSets(ctx.device, &ds_ai, &mut dset), "vkAllocateDescriptorSets")? };
    let img_info = VkDescriptorImageInfo {
        sampler: VK_NULL_HANDLE,
        imageView: render_view,
        imageLayout: VK_IMAGE_LAYOUT_GENERAL,
    };
    let write = VkWriteDescriptorSet {
        sType: VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
        pNext: ptr::null(),
        dstSet: dset,
        dstBinding: 0,
        dstArrayElement: 0,
        descriptorCount: 1,
        descriptorType: VK_DESCRIPTOR_TYPE_STORAGE_IMAGE,
        pImageInfo: &img_info,
        pBufferInfo: ptr::null(),
        pTexelBufferView: ptr::null(),
    };
    unsafe { vkUpdateDescriptorSets(ctx.device, 1, &write, 0, ptr::null()) };

    const FRAMES_IN_FLIGHT: usize = 3;
    let mut cbs = Vec::new();
    let mut img_avail = Vec::new();
    let mut render_done = Vec::new();
    let mut fences = Vec::new();
    for _ in 0..FRAMES_IN_FLIGHT {
        cbs.push(ctx.alloc_cmd_buf(ctx.cmd_pool)?);
        img_avail.push(ctx.create_semaphore()?);
        render_done.push(ctx.create_semaphore()?);
        fences.push(ctx.create_fence(true)?);
    }

    let frame_period = if target_fps > 0.0 {
        Duration::from_secs_f64(1.0 / target_fps)
    } else {
        Duration::ZERO
    };
    let t0 = Instant::now();
    let mut next_deadline = t0;
    let mut prev_present = t0;

    let mut frame_intervals_ms = Vec::with_capacity(frames as usize);
    let mut acquire_ms = Vec::with_capacity(frames as usize);
    let mut present_call_ms = Vec::with_capacity(frames as usize);
    let mut present_id: u64 = 0;

    for frame in 0..frames {
        if win.is_closed() {
            break;
        }
        win.dispatch_nonblock();

        if !frame_period.is_zero() {
            next_deadline += frame_period;
            let now = Instant::now();
            if next_deadline > now {
                std::thread::sleep(next_deadline - now);
            }
        }

        let slot = (frame as usize) % FRAMES_IN_FLIGHT;
        unsafe {
            check_vk(vkWaitForFences(ctx.device, 1, &fences[slot], VK_TRUE, u64::MAX), "vkWaitForFences")?;
            check_vk(vkResetFences(ctx.device, 1, &fences[slot]), "vkResetFences")?;
        }

        let t_acq0 = Instant::now();
        let mut img_idx = 0u32;
        let acq_res = unsafe {
            vkAcquireNextImageKHR(
                ctx.device,
                sc.swapchain,
                u64::MAX,
                img_avail[slot],
                VK_NULL_HANDLE,
                &mut img_idx,
            )
        };
        let t_acq1 = Instant::now();
        if acq_res != VK_SUCCESS && acq_res != VK_SUBOPTIMAL_KHR {
            return Err(format!("vkAcquireNextImageKHR failed: {acq_res}"));
        }

        let cb = cbs[slot];
        let bi = VkCommandBufferBeginInfo {
            sType: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
            pNext: ptr::null(),
            flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
            pInheritanceInfo: ptr::null(),
        };
        let sw_img = sc.images[img_idx as usize];
        let ppc = TestPatternPush {
            width: sc.extent.width,
            height: sc.extent.height,
            frame_idx: frame,
            time_sec: t0.elapsed().as_secs_f32(),
        };

        unsafe {
            check_vk(vkResetCommandBuffer(cb, 0), "vkResetCommandBuffer")?;
            check_vk(vkBeginCommandBuffer(cb, &bi), "vkBeginCommandBuffer")?;

            VkContext::cmd_image_barrier(
                cb,
                render_img,
                VK_IMAGE_LAYOUT_UNDEFINED,
                VK_IMAGE_LAYOUT_GENERAL,
                VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                0,
                VK_ACCESS_SHADER_WRITE_BIT,
            );
            vkCmdBindPipeline(cb, VK_PIPELINE_BIND_POINT_COMPUTE, pipe);
            vkCmdBindDescriptorSets(cb, VK_PIPELINE_BIND_POINT_COMPUTE, pl, 0, 1, &dset, 0, ptr::null());
            vkCmdPushConstants(
                cb,
                pl,
                VK_SHADER_STAGE_COMPUTE_BIT,
                0,
                std::mem::size_of::<TestPatternPush>() as u32,
                (&ppc as *const TestPatternPush) as *const c_void,
            );
            vkCmdDispatch(cb, sc.extent.width.div_ceil(16), sc.extent.height.div_ceil(16), 1);

            VkContext::cmd_image_barrier(
                cb,
                render_img,
                VK_IMAGE_LAYOUT_GENERAL,
                VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                VK_PIPELINE_STAGE_TRANSFER_BIT,
                VK_ACCESS_SHADER_WRITE_BIT,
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
                render_img,
                VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                sw_img,
                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                1,
                &copy,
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
            check_vk(vkEndCommandBuffer(cb), "vkEndCommandBuffer")?;

            let wait_stage = VK_PIPELINE_STAGE_TRANSFER_BIT;
            let si = VkSubmitInfo {
                sType: VK_STRUCTURE_TYPE_SUBMIT_INFO,
                pNext: ptr::null(),
                waitSemaphoreCount: 1,
                pWaitSemaphores: &img_avail[slot],
                pWaitDstStageMask: &wait_stage,
                commandBufferCount: 1,
                pCommandBuffers: &cb,
                signalSemaphoreCount: 1,
                pSignalSemaphores: &render_done[slot],
            };
            check_vk(vkQueueSubmit(ctx.gfx_queue, 1, &si, fences[slot]), "vkQueueSubmit")?;
        }

        win.arm_presentation_feedback();
        present_id += 1;
        let pid_info = VkPresentIdKHR {
            sType: VK_STRUCTURE_TYPE_PRESENT_ID_KHR,
            pNext: ptr::null(),
            swapchainCount: 1,
            pPresentIds: &present_id,
        };
        let pi = VkPresentInfoKHR {
            sType: VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
            pNext: if ctx.has_present_id {
                (&pid_info as *const VkPresentIdKHR) as *const c_void
            } else {
                ptr::null()
            },
            waitSemaphoreCount: 1,
            pWaitSemaphores: &render_done[slot],
            swapchainCount: 1,
            pSwapchains: &sc.swapchain,
            pImageIndices: &img_idx,
            pResults: ptr::null_mut(),
        };

        let t_pres0 = Instant::now();
        let pres_res = unsafe { vkQueuePresentKHR(ctx.gfx_queue, &pi) };
        let t_pres1 = Instant::now();
        if pres_res != VK_SUCCESS && pres_res != VK_SUBOPTIMAL_KHR {
            return Err(format!("vkQueuePresentKHR failed: {pres_res}"));
        }

        if frame >= 15 {
            frame_intervals_ms.push((t_pres1 - prev_present).as_secs_f64() * 1000.0);
            acquire_ms.push((t_acq1 - t_acq0).as_secs_f64() * 1000.0);
            present_call_ms.push((t_pres1 - t_pres0).as_secs_f64() * 1000.0);
        }
        prev_present = t_pres1;
    }

    let total_elapsed = t0.elapsed().as_secs_f64();
    // Drain final presentation feedback events from KWin
    std::thread::sleep(Duration::from_millis(80));
    win.roundtrip();
    win.dispatch_nonblock();

    println!(
        "Submitted {} frames in {:.3}s ({:.2} app FPS)",
        frames,
        total_elapsed,
        frames as f64 / total_elapsed
    );
    if let Some(st) = FrameStats::from_ms(&frame_intervals_ms) {
        println!("  {}", st.format_line("App Present Interval"));
    }
    if let Some(st) = FrameStats::from_ms(&acquire_ms) {
        println!("  {}", st.format_line("vkAcquireNextImage  "));
    }
    if let Some(st) = FrameStats::from_ms(&present_call_ms) {
        println!("  {}", st.format_line("vkQueuePresentKHR   "));
    }

    let events = win.present_events();
    let discarded = win.discarded_count();
    println!(
        "KWin wp_presentation: presented={} discarded={}",
        events.len(),
        discarded
    );
    if events.len() > 20 {
        let mut pres_dt = Vec::new();
        let mut commit_to_scanout = Vec::new();
        for w_pair in events[10..].windows(2) {
            if w_pair[1].tv_ns > w_pair[0].tv_ns {
                pres_dt.push((w_pair[1].tv_ns - w_pair[0].tv_ns) as f64 / 1e6);
            }
            if w_pair[1].tv_ns >= w_pair[1].commit_ns {
                commit_to_scanout.push((w_pair[1].tv_ns - w_pair[1].commit_ns) as f64 / 1e6);
            }
        }
        if let Some(st) = FrameStats::from_ms(&pres_dt) {
            println!("  {}", st.format_line("KWin Scanout Delta  "));
        }
        if let Some(st) = FrameStats::from_ms(&commit_to_scanout) {
            println!("  {}", st.format_line("Commit->Scanout Lat "));
        }
    }

    unsafe {
        let _ = vkDeviceWaitIdle(ctx.device);
        for i in 0..FRAMES_IN_FLIGHT {
            vkDestroySemaphore(ctx.device, img_avail[i], ptr::null());
            vkDestroySemaphore(ctx.device, render_done[i], ptr::null());
            vkDestroyFence(ctx.device, fences[i], ptr::null());
        }
        vkDestroyDescriptorPool(ctx.device, dpool, ptr::null());
        vkDestroyPipeline(ctx.device, pipe, ptr::null());
        vkDestroyPipelineLayout(ctx.device, pl, ptr::null());
        vkDestroyDescriptorSetLayout(ctx.device, dsl, ptr::null());
        vkDestroyImageView(ctx.device, render_view, ptr::null());
        vkDestroyImage(ctx.device, render_img, ptr::null());
        vkFreeMemory(ctx.device, render_mem, ptr::null());
    }
    sc.destroy(ctx);
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut width = 1280u32;
    let mut height = 720u32;
    let mut present_mode = VK_PRESENT_MODE_FIFO_KHR;
    let mut min_images = 0u32;
    let mut target_fps = 60.0f64;
    let mut frames = 180u32;
    let mut fullscreen = false;
    let mut api_minor = 3u32;
    let mut caps_only = false;
    let mut run_sgsr = false;
    let mut run_of_bench = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--width" => { i += 1; width = args[i].parse().unwrap(); }
            "--height" => { i += 1; height = args[i].parse().unwrap(); }
            "--present-mode" => { i += 1; present_mode = parse_present_mode(&args[i]); }
            "--min-images" => { i += 1; min_images = args[i].parse().unwrap(); }
            "--fps" => { i += 1; target_fps = args[i].parse().unwrap(); }
            "--frames" => { i += 1; frames = args[i].parse().unwrap(); }
            "--fullscreen" => { fullscreen = true; }
            "--vk-minor" => { i += 1; api_minor = args[i].parse().unwrap(); }
            "--caps-only" => { caps_only = true; }
            "--bench-sgsr" => { run_sgsr = true; }
            "--bench-of" => { run_of_bench = true; }
            other => {
                eprintln!("unknown arg: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let ctx = VkContext::new(!caps_only && !run_sgsr && !run_of_bench || !caps_only, api_minor)
        .unwrap_or_else(|e| {
            eprintln!("VkContext init failed: {e}");
            std::process::exit(1);
        });

    print_optical_flow_info(&ctx);

    if run_sgsr {
        if let Err(e) = bench_sgsr1(&ctx, 1920, 1080, 3840, 2160, 200) {
            eprintln!("SGSR1 1080p->4K failed: {e}");
            std::process::exit(1);
        }
        if let Err(e) = bench_sgsr1(&ctx, 2560, 1440, 3840, 2160, 200) {
            eprintln!("SGSR1 1440p->4K failed: {e}");
            std::process::exit(1);
        }
        if let Err(e) = bench_sgsr1(&ctx, 1920, 1080, 2560, 1440, 200) {
            eprintln!("SGSR1 1080p->1440p failed: {e}");
            std::process::exit(1);
        }
    }

    if run_of_bench {
        if let Err(e) = bench_optical_flow(&ctx, 1920, 1080, 50) {
            eprintln!("NVOFA 1080p bench failed: {e}");
            std::process::exit(1);
        }
        if let Err(e) = bench_optical_flow(&ctx, 2560, 1440, 50) {
            eprintln!("NVOFA 1440p bench failed: {e}");
            std::process::exit(1);
        }
    }

    if !caps_only && !run_sgsr && !run_of_bench {
        if let Err(e) = run_wayland_present_test(
            &ctx,
            width,
            height,
            present_mode,
            min_images,
            target_fps,
            frames,
            fullscreen,
        ) {
            eprintln!("Wayland present test failed: {e}");
            std::process::exit(1);
        }
    }
}
