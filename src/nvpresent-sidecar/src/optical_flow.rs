use std::ffi::c_void;
use std::ptr;

use crate::vk_ctx::VkContext;
use crate::vk_ffi::*;
use crate::OF_INTERP_SPV;

#[repr(C)]
struct OfInterpPush {
    width: u32,
    height: u32,
    grid_size: u32,
    alpha: f32,
}

/// Hardware VK_NV_optical_flow bidirectional motion estimator + midpoint frame synthesizer.
pub struct OpticalFlowGenerator {
    pub width: u32,
    pub height: u32,
    pub grid_size: u32,
    session: VkOpticalFlowSessionNV,
    hist_img: [VkImage; 2],
    hist_mem: [VkDeviceMemory; 2],
    hist_view: [VkImageView; 2],
    flow_fwd_img: VkImage,
    flow_fwd_mem: VkDeviceMemory,
    flow_fwd_of_view: VkImageView,
    flow_fwd_sint_view: VkImageView,
    flow_bwd_img: VkImage,
    flow_bwd_mem: VkDeviceMemory,
    flow_bwd_of_view: VkImageView,
    flow_bwd_sint_view: VkImageView,
    pub interp_img: VkImage,
    interp_mem: VkDeviceMemory,
    interp_view: VkImageView,
    sampler_linear: VkSampler,
    sampler_nearest: VkSampler,
    dsl: VkDescriptorSetLayout,
    pl: VkPipelineLayout,
    pipe: VkPipeline,
    dpool: VkDescriptorPool,
    dsets: [VkDescriptorSet; 2],
    of_cb: VkCommandBuffer,
    of_done_sem: VkSemaphore,
    of_fence: VkFence,
    curr_slot: usize,
    has_prev: bool,
}

impl OpticalFlowGenerator {
    pub fn new(ctx: &VkContext, width: u32, height: u32) -> Result<Self, String> {
        if !ctx.has_optical_flow {
            return Err("VK_NV_optical_flow not supported on this GPU".into());
        }
        let of_pool = ctx.of_cmd_pool.ok_or("no optical flow command pool")?;
        let create_sess = ctx.pfn_of_create_session.ok_or("no vkCreateOpticalFlowSessionNV")?;

        let grid_size = 4u32;
        let flow_w = width.div_ceil(grid_size);
        let flow_h = height.div_ceil(grid_size);

        let (h0_img, h0_mem, h0_view) = ctx.create_image_2d(
            width,
            height,
            VK_FORMAT_B8G8R8A8_UNORM,
            VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
        )?;
        let (h1_img, h1_mem, h1_view) = ctx.create_image_2d(
            width,
            height,
            VK_FORMAT_B8G8R8A8_UNORM,
            VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
        )?;

        // Create flow vector images with MUTABLE_FORMAT so NVOFA binds R16G16_SFIXED5_NV
        // while the interpolation compute shader reads exact S10.5 integers via R16G16_SINT.
        let create_flow_img = |ctx: &VkContext| -> Result<(VkImage, VkDeviceMemory, VkImageView, VkImageView), String> {
            let ici = VkImageCreateInfo {
                sType: VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
                pNext: ptr::null(),
                flags: 0x0000_0008, // VK_IMAGE_CREATE_MUTABLE_FORMAT_BIT
                imageType: VK_IMAGE_TYPE_2D,
                format: VK_FORMAT_R16G16_SFIXED5_NV,
                extent: VkExtent3D {
                    width: flow_w,
                    height: flow_h,
                    depth: 1,
                },
                mipLevels: 1,
                arrayLayers: 1,
                samples: VK_SAMPLE_COUNT_1_BIT,
                tiling: VK_IMAGE_TILING_OPTIMAL,
                usage: VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_STORAGE_BIT,
                sharingMode: VK_SHARING_MODE_EXCLUSIVE,
                queueFamilyIndexCount: 0,
                pQueueFamilyIndices: ptr::null(),
                initialLayout: VK_IMAGE_LAYOUT_UNDEFINED,
            };
            let mut img: VkImage = VK_NULL_HANDLE;
            unsafe { check_vk(vkCreateImage(ctx.device, &ici, ptr::null(), &mut img), "vkCreateImage(flow)")? };
            let mut req = VkMemoryRequirements::default();
            unsafe { vkGetImageMemoryRequirements(ctx.device, img, &mut req) };
            let mem_idx = ctx.find_memory_type(req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)?;
            let mai = VkMemoryAllocateInfo {
                sType: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
                pNext: ptr::null(),
                allocationSize: req.size,
                memoryTypeIndex: mem_idx,
            };
            let mut mem: VkDeviceMemory = VK_NULL_HANDLE;
            unsafe {
                check_vk(vkAllocateMemory(ctx.device, &mai, ptr::null(), &mut mem), "vkAllocateMemory(flow)")?;
                check_vk(vkBindImageMemory(ctx.device, img, mem, 0), "vkBindImageMemory(flow)")?;
            }
            let of_view = ctx.create_image_view_2d(img, VK_FORMAT_R16G16_SFIXED5_NV)?;
            let sint_view = ctx.create_image_view_2d(img, VK_FORMAT_R16G16_SINT)?;
            Ok((img, mem, of_view, sint_view))
        };

        let (flow_fwd_img, flow_fwd_mem, flow_fwd_of_view, flow_fwd_sint_view) = create_flow_img(ctx)?;
        let (flow_bwd_img, flow_bwd_mem, flow_bwd_of_view, flow_bwd_sint_view) = create_flow_img(ctx)?;

        let (interp_img, interp_mem, interp_view) = ctx.create_image_2d(
            width,
            height,
            VK_FORMAT_R8G8B8A8_UNORM,
            VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
        )?;

        let sci = VkOpticalFlowSessionCreateInfoNV {
            sType: VK_STRUCTURE_TYPE_OPTICAL_FLOW_SESSION_CREATE_INFO_NV,
            pNext: ptr::null_mut(),
            width,
            height,
            imageFormat: VK_FORMAT_B8G8R8A8_UNORM,
            flowVectorFormat: VK_FORMAT_R16G16_SFIXED5_NV,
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
        }

        let bind_img = ctx.pfn_of_bind_image.ok_or("no vkBindOpticalFlowSessionImageNV")?;
        unsafe {
            check_vk(
                bind_img(
                    ctx.device,
                    session,
                    VK_OPTICAL_FLOW_SESSION_BINDING_POINT_FLOW_VECTOR_NV,
                    flow_fwd_of_view,
                    VK_IMAGE_LAYOUT_GENERAL,
                ),
                "bind FLOW_VECTOR",
            )?;
            check_vk(
                bind_img(
                    ctx.device,
                    session,
                    VK_OPTICAL_FLOW_SESSION_BINDING_POINT_BACKWARD_FLOW_VECTOR_NV,
                    flow_bwd_of_view,
                    VK_IMAGE_LAYOUT_GENERAL,
                ),
                "bind BACKWARD_FLOW_VECTOR",
            )?;
        }

        let sampler_linear = ctx.create_linear_sampler()?;
        let sampler_nearest = ctx.create_nearest_sampler()?;

        let bindings = [
            VkDescriptorSetLayoutBinding {
                binding: 0,
                descriptorType: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
                descriptorCount: 1,
                stageFlags: VK_SHADER_STAGE_COMPUTE_BIT,
                pImmutableSamplers: ptr::null(),
            },
            VkDescriptorSetLayoutBinding {
                binding: 1,
                descriptorType: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
                descriptorCount: 1,
                stageFlags: VK_SHADER_STAGE_COMPUTE_BIT,
                pImmutableSamplers: ptr::null(),
            },
            VkDescriptorSetLayoutBinding {
                binding: 2,
                descriptorType: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
                descriptorCount: 1,
                stageFlags: VK_SHADER_STAGE_COMPUTE_BIT,
                pImmutableSamplers: ptr::null(),
            },
            VkDescriptorSetLayoutBinding {
                binding: 3,
                descriptorType: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
                descriptorCount: 1,
                stageFlags: VK_SHADER_STAGE_COMPUTE_BIT,
                pImmutableSamplers: ptr::null(),
            },
            VkDescriptorSetLayoutBinding {
                binding: 4,
                descriptorType: VK_DESCRIPTOR_TYPE_STORAGE_IMAGE,
                descriptorCount: 1,
                stageFlags: VK_SHADER_STAGE_COMPUTE_BIT,
                pImmutableSamplers: ptr::null(),
            },
        ];
        let (dsl, pl, pipe) = ctx.create_compute_pipeline(
            OF_INTERP_SPV,
            &bindings,
            std::mem::size_of::<OfInterpPush>() as u32,
        )?;

        let pool_sizes = [
            VkDescriptorPoolSize {
                ty: VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
                descriptorCount: 8,
            },
            VkDescriptorPoolSize {
                ty: VK_DESCRIPTOR_TYPE_STORAGE_IMAGE,
                descriptorCount: 2,
            },
        ];
        let dp_ci = VkDescriptorPoolCreateInfo {
            sType: VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            maxSets: 2,
            poolSizeCount: pool_sizes.len() as u32,
            pPoolSizes: pool_sizes.as_ptr(),
        };
        let mut dpool: VkDescriptorPool = VK_NULL_HANDLE;
        unsafe { check_vk(vkCreateDescriptorPool(ctx.device, &dp_ci, ptr::null(), &mut dpool), "vkCreateDescriptorPool(of)")? };

        let dsls = [dsl, dsl];
        let ds_ai = VkDescriptorSetAllocateInfo {
            sType: VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
            pNext: ptr::null(),
            descriptorPool: dpool,
            descriptorSetCount: 2,
            pSetLayouts: dsls.as_ptr(),
        };
        let mut dsets = [VK_NULL_HANDLE; 2];
        unsafe { check_vk(vkAllocateDescriptorSets(ctx.device, &ds_ai, dsets.as_mut_ptr()), "vkAllocateDescriptorSets(of)")? };

        // Slot 0: prev=h1, curr=h0; Slot 1: prev=h0, curr=h1
        let hist_view = [h0_view, h1_view];
        for slot in 0..2 {
            let prev_v = hist_view[1 - slot];
            let curr_v = hist_view[slot];
            let infos = [
                VkDescriptorImageInfo {
                    sampler: sampler_linear,
                    imageView: prev_v,
                    imageLayout: VK_IMAGE_LAYOUT_GENERAL,
                },
                VkDescriptorImageInfo {
                    sampler: sampler_linear,
                    imageView: curr_v,
                    imageLayout: VK_IMAGE_LAYOUT_GENERAL,
                },
                VkDescriptorImageInfo {
                    sampler: sampler_nearest,
                    imageView: flow_fwd_sint_view,
                    imageLayout: VK_IMAGE_LAYOUT_GENERAL,
                },
                VkDescriptorImageInfo {
                    sampler: sampler_nearest,
                    imageView: flow_bwd_sint_view,
                    imageLayout: VK_IMAGE_LAYOUT_GENERAL,
                },
                VkDescriptorImageInfo {
                    sampler: VK_NULL_HANDLE,
                    imageView: interp_view,
                    imageLayout: VK_IMAGE_LAYOUT_GENERAL,
                },
            ];
            let mut writes = Vec::with_capacity(5);
            for (b, info) in infos.iter().enumerate() {
                writes.push(VkWriteDescriptorSet {
                    sType: VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
                    pNext: ptr::null(),
                    dstSet: dsets[slot],
                    dstBinding: b as u32,
                    dstArrayElement: 0,
                    descriptorCount: 1,
                    descriptorType: if b == 4 {
                        VK_DESCRIPTOR_TYPE_STORAGE_IMAGE
                    } else {
                        VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER
                    },
                    pImageInfo: info,
                    pBufferInfo: ptr::null(),
                    pTexelBufferView: ptr::null(),
                });
            }
            unsafe { vkUpdateDescriptorSets(ctx.device, writes.len() as u32, writes.as_ptr(), 0, ptr::null()) };
        }

        // Initialize all images to GENERAL once
        let init_cb = ctx.alloc_cmd_buf(ctx.cmd_pool)?;
        let init_fence = ctx.create_fence(false)?;
        let bi = VkCommandBufferBeginInfo {
            sType: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
            pNext: ptr::null(),
            flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
            pInheritanceInfo: ptr::null(),
        };
        unsafe {
            check_vk(vkBeginCommandBuffer(init_cb, &bi), "vkBeginCommandBuffer(of init)")?;
            for &im in &[h0_img, h1_img, flow_fwd_img, flow_bwd_img, interp_img] {
                VkContext::cmd_image_barrier(
                    init_cb,
                    im,
                    VK_IMAGE_LAYOUT_UNDEFINED,
                    VK_IMAGE_LAYOUT_GENERAL,
                    VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                    VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,
                    0,
                    VK_ACCESS_MEMORY_READ_BIT | VK_ACCESS_MEMORY_WRITE_BIT,
                );
            }
            check_vk(vkEndCommandBuffer(init_cb), "vkEndCommandBuffer(of init)")?;
            let si = VkSubmitInfo {
                sType: VK_STRUCTURE_TYPE_SUBMIT_INFO,
                pNext: ptr::null(),
                waitSemaphoreCount: 0,
                pWaitSemaphores: ptr::null(),
                pWaitDstStageMask: ptr::null(),
                commandBufferCount: 1,
                pCommandBuffers: &init_cb,
                signalSemaphoreCount: 0,
                pSignalSemaphores: ptr::null(),
            };
            check_vk(vkQueueSubmit(ctx.gfx_queue, 1, &si, init_fence), "vkQueueSubmit(of init)")?;
            check_vk(vkWaitForFences(ctx.device, 1, &init_fence, VK_TRUE, u64::MAX), "vkWaitForFences(of init)")?;
            vkDestroyFence(ctx.device, init_fence, ptr::null());
        }

        let of_cb = ctx.alloc_cmd_buf(of_pool)?;
        let of_done_sem = ctx.create_semaphore()?;
        let of_fence = ctx.create_fence(false)?;

        Ok(Self {
            width,
            height,
            grid_size,
            session,
            hist_img: [h0_img, h1_img],
            hist_mem: [h0_mem, h1_mem],
            hist_view,
            flow_fwd_img,
            flow_fwd_mem,
            flow_fwd_of_view,
            flow_fwd_sint_view,
            flow_bwd_img,
            flow_bwd_mem,
            flow_bwd_of_view,
            flow_bwd_sint_view,
            interp_img,
            interp_mem,
            interp_view,
            sampler_linear,
            sampler_nearest,
            dsl,
            pl,
            pipe,
            dpool,
            dsets,
            of_cb,
            of_done_sem,
            of_fence,
            curr_slot: 0,
            has_prev: false,
        })
    }

    pub fn current_history_image(&self) -> VkImage {
        self.hist_img[self.curr_slot]
    }

    /// Runs hardware NVOFA on (prev -> curr) and dispatches midpoint interpolation into `self.interp_img`.
    /// Returns true if an interpolated midpoint frame was produced (false on the very first frame).
    pub fn generate_midpoint(&mut self, ctx: &VkContext, gfx_cb: VkCommandBuffer, gfx_fence: VkFence) -> Result<bool, String> {
        if !self.has_prev {
            self.has_prev = true;
            self.curr_slot = 1 - self.curr_slot;
            return Ok(false);
        }

        let of_queue = ctx.of_queue.ok_or("no optical flow queue")?;
        let bind_img = ctx.pfn_of_bind_image.ok_or("no vkBindOpticalFlowSessionImageNV")?;
        let cmd_exec = ctx.pfn_of_execute.ok_or("no vkCmdOpticalFlowExecuteNV")?;

        let prev_slot = 1 - self.curr_slot;
        let curr_slot = self.curr_slot;

        unsafe {
            check_vk(
                bind_img(
                    ctx.device,
                    self.session,
                    VK_OPTICAL_FLOW_SESSION_BINDING_POINT_INPUT_NV,
                    self.hist_view[prev_slot],
                    VK_IMAGE_LAYOUT_GENERAL,
                ),
                "bind INPUT",
            )?;
            check_vk(
                bind_img(
                    ctx.device,
                    self.session,
                    VK_OPTICAL_FLOW_SESSION_BINDING_POINT_REFERENCE_NV,
                    self.hist_view[curr_slot],
                    VK_IMAGE_LAYOUT_GENERAL,
                ),
                "bind REFERENCE",
            )?;

            let bi = VkCommandBufferBeginInfo {
                sType: VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
                pNext: ptr::null(),
                flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
                pInheritanceInfo: ptr::null(),
            };
            check_vk(vkResetCommandBuffer(self.of_cb, 0), "vkResetCommandBuffer(of)")?;
            check_vk(vkBeginCommandBuffer(self.of_cb, &bi), "vkBeginCommandBuffer(of)")?;
            let exec = VkOpticalFlowExecuteInfoNV {
                sType: VK_STRUCTURE_TYPE_OPTICAL_FLOW_EXECUTE_INFO_NV,
                pNext: ptr::null_mut(),
                flags: 0,
                regionCount: 0,
                pRegions: ptr::null(),
            };
            cmd_exec(self.of_cb, self.session, &exec);
            check_vk(vkEndCommandBuffer(self.of_cb), "vkEndCommandBuffer(of)")?;

            let of_si = VkSubmitInfo {
                sType: VK_STRUCTURE_TYPE_SUBMIT_INFO,
                pNext: ptr::null(),
                waitSemaphoreCount: 0,
                pWaitSemaphores: ptr::null(),
                pWaitDstStageMask: ptr::null(),
                commandBufferCount: 1,
                pCommandBuffers: &self.of_cb,
                signalSemaphoreCount: 1,
                pSignalSemaphores: &self.of_done_sem,
            };
            check_vk(vkQueueSubmit(of_queue, 1, &of_si, self.of_fence), "vkQueueSubmit(of)")?;

            // Dispatch midpoint warp on graphics/compute queue waiting on NVOFA semaphore
            check_vk(vkResetCommandBuffer(gfx_cb, 0), "vkResetCommandBuffer(interp)")?;
            check_vk(vkBeginCommandBuffer(gfx_cb, &bi), "vkBeginCommandBuffer(interp)")?;
            vkCmdBindPipeline(gfx_cb, VK_PIPELINE_BIND_POINT_COMPUTE, self.pipe);
            vkCmdBindDescriptorSets(
                gfx_cb,
                VK_PIPELINE_BIND_POINT_COMPUTE,
                self.pl,
                0,
                1,
                &self.dsets[curr_slot],
                0,
                ptr::null(),
            );
            let push = OfInterpPush {
                width: self.width,
                height: self.height,
                grid_size: self.grid_size,
                alpha: 0.5,
            };
            vkCmdPushConstants(
                gfx_cb,
                self.pl,
                VK_SHADER_STAGE_COMPUTE_BIT,
                0,
                std::mem::size_of::<OfInterpPush>() as u32,
                (&push as *const OfInterpPush) as *const c_void,
            );
            vkCmdDispatch(gfx_cb, self.width.div_ceil(16), self.height.div_ceil(16), 1);
            check_vk(vkEndCommandBuffer(gfx_cb), "vkEndCommandBuffer(interp)")?;

            let wait_stage = VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT;
            let gfx_si = VkSubmitInfo {
                sType: VK_STRUCTURE_TYPE_SUBMIT_INFO,
                pNext: ptr::null(),
                waitSemaphoreCount: 1,
                pWaitSemaphores: &self.of_done_sem,
                pWaitDstStageMask: &wait_stage,
                commandBufferCount: 1,
                pCommandBuffers: &gfx_cb,
                signalSemaphoreCount: 0,
                pSignalSemaphores: ptr::null(),
            };
            check_vk(vkResetFences(ctx.device, 1, &gfx_fence), "vkResetFences(interp)")?;
            check_vk(vkQueueSubmit(ctx.gfx_queue, 1, &gfx_si, gfx_fence), "vkQueueSubmit(interp)")?;
            check_vk(vkWaitForFences(ctx.device, 1, &gfx_fence, VK_TRUE, u64::MAX), "vkWaitForFences(interp)")?;
            check_vk(vkWaitForFences(ctx.device, 1, &self.of_fence, VK_TRUE, u64::MAX), "vkWaitForFences(of)")?;
            check_vk(vkResetFences(ctx.device, 1, &self.of_fence), "vkResetFences(of)")?;
        }

        self.curr_slot = 1 - self.curr_slot;
        Ok(true)
    }

    pub fn destroy(&mut self, ctx: &VkContext) {
        unsafe {
            let _ = vkDeviceWaitIdle(ctx.device);
            if let Some(destroy_sess) = ctx.pfn_of_destroy_session {
                if self.session != VK_NULL_HANDLE {
                    destroy_sess(ctx.device, self.session, ptr::null());
                    self.session = VK_NULL_HANDLE;
                }
            }
            vkDestroyFence(ctx.device, self.of_fence, ptr::null());
            vkDestroySemaphore(ctx.device, self.of_done_sem, ptr::null());
            vkDestroyDescriptorPool(ctx.device, self.dpool, ptr::null());
            vkDestroyPipeline(ctx.device, self.pipe, ptr::null());
            vkDestroyPipelineLayout(ctx.device, self.pl, ptr::null());
            vkDestroyDescriptorSetLayout(ctx.device, self.dsl, ptr::null());
            vkDestroySampler(ctx.device, self.sampler_linear, ptr::null());
            vkDestroySampler(ctx.device, self.sampler_nearest, ptr::null());
            vkDestroyImageView(ctx.device, self.interp_view, ptr::null());
            vkDestroyImage(ctx.device, self.interp_img, ptr::null());
            vkFreeMemory(ctx.device, self.interp_mem, ptr::null());
            for (v1, v2, im, m) in [
                (self.flow_fwd_of_view, self.flow_fwd_sint_view, self.flow_fwd_img, self.flow_fwd_mem),
                (self.flow_bwd_of_view, self.flow_bwd_sint_view, self.flow_bwd_img, self.flow_bwd_mem),
            ] {
                vkDestroyImageView(ctx.device, v1, ptr::null());
                vkDestroyImageView(ctx.device, v2, ptr::null());
                vkDestroyImage(ctx.device, im, ptr::null());
                vkFreeMemory(ctx.device, m, ptr::null());
            }
            for i in 0..2 {
                vkDestroyImageView(ctx.device, self.hist_view[i], ptr::null());
                vkDestroyImage(ctx.device, self.hist_img[i], ptr::null());
                vkFreeMemory(ctx.device, self.hist_mem[i], ptr::null());
            }
        }
    }
}
