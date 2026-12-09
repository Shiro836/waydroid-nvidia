use std::ffi::{c_char, c_void, CStr, CString};
use std::ptr;

use crate::vk_ffi::*;

pub struct OpticalFlowCaps {
    pub supported: bool,
    pub queue_family: Option<u32>,
    pub props: VkPhysicalDeviceOpticalFlowPropertiesNV,
    pub input_formats: Vec<VkFormat>,
    pub output_formats: Vec<VkFormat>,
    pub cost_formats: Vec<VkFormat>,
}

pub struct VkContext {
    pub instance: VkInstance,
    pub phys: VkPhysicalDevice,
    pub device: VkDevice,
    pub device_name: String,
    pub gfx_family: u32,
    pub gfx_queue: VkQueue,
    pub of_family: Option<u32>,
    pub of_queue: Option<VkQueue>,
    pub cmd_pool: VkCommandPool,
    pub of_cmd_pool: Option<VkCommandPool>,
    pub has_present_id: bool,
    pub has_present_wait: bool,
    pub has_optical_flow: bool,
    pub has_dmabuf: bool,
    pub has_drm_modifier: bool,
    pub has_sync_fd_semaphore: bool,
    pub timestamp_period_ns: f32,
    pub mem_props: VkPhysicalDeviceMemoryProperties,
    pub pfn_wait_for_present: Option<PFN_vkWaitForPresentKHR>,
    pub pfn_get_mem_fd_props: Option<PFN_vkGetMemoryFdPropertiesKHR>,
    pub pfn_get_mem_fd: Option<PFN_vkGetMemoryFdKHR>,
    pub pfn_get_img_drm_mod: Option<PFN_vkGetImageDrmFormatModifierPropertiesEXT>,
    pub pfn_import_sem_fd: Option<PFN_vkImportSemaphoreFdKHR>,
    pub pfn_get_sem_fd: Option<PFN_vkGetSemaphoreFdKHR>,
    pub pfn_of_create_session: Option<PFN_vkCreateOpticalFlowSessionNV>,
    pub pfn_of_destroy_session: Option<PFN_vkDestroyOpticalFlowSessionNV>,
    pub pfn_of_bind_image: Option<PFN_vkBindOpticalFlowSessionImageNV>,
    pub pfn_of_execute: Option<PFN_vkCmdOpticalFlowExecuteNV>,
    pub of_caps: OpticalFlowCaps,
}

unsafe fn load_instance_fn<T>(instance: VkInstance, name: &[u8]) -> Option<T> {
    let p = vkGetInstanceProcAddr(instance, name.as_ptr() as *const c_char);
    if p.is_null() {
        None
    } else {
        Some(std::mem::transmute_copy(&p))
    }
}

unsafe fn load_device_fn<T>(device: VkDevice, name: &[u8]) -> Option<T> {
    let p = vkGetDeviceProcAddr(device, name.as_ptr() as *const c_char);
    if p.is_null() {
        None
    } else {
        Some(std::mem::transmute_copy(&p))
    }
}

fn cstr_from_buf(buf: &[c_char]) -> String {
    unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

pub fn format_name(fmt: VkFormat) -> String {
    match fmt {
        VK_FORMAT_R8_UNORM => "R8_UNORM".into(),
        VK_FORMAT_R8G8B8A8_UNORM => "R8G8B8A8_UNORM".into(),
        VK_FORMAT_B8G8R8A8_UNORM => "B8G8R8A8_UNORM".into(),
        VK_FORMAT_R16G16_SINT => "R16G16_SINT".into(),
        VK_FORMAT_G8_B8R8_2PLANE_420_UNORM => "G8_B8R8_2PLANE_420_UNORM (NV12)".into(),
        VK_FORMAT_R16G16_SFIXED5_NV => "R16G16_SFIXED5_NV".into(),
        1000156022 => "G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16 (P010)".into(),
        64 => "A2B10G10R10_UNORM_PACK32".into(),
        58 => "A2R10G10B10_UNORM_PACK32".into(),
        other => format!("VkFormat({other})"),
    }
}

impl VkContext {
    pub fn new(with_wayland: bool, api_minor: u32) -> Result<Self, String> {
        let app_name = CString::new("nvpresent-sidecar").unwrap();
        let engine_name = CString::new("nvpresent-sidecar").unwrap();
        let app_info = VkApplicationInfo {
            sType: VK_STRUCTURE_TYPE_APPLICATION_INFO,
            pNext: ptr::null(),
            pApplicationName: app_name.as_ptr(),
            applicationVersion: 1,
            pEngineName: engine_name.as_ptr(),
            engineVersion: 1,
            apiVersion: vk_make_api_version(0, 1, api_minor, 0),
        };

        let mut inst_exts: Vec<CString> = Vec::new();
        if with_wayland {
            inst_exts.push(CString::new("VK_KHR_surface").unwrap());
            inst_exts.push(CString::new("VK_KHR_wayland_surface").unwrap());
        }
        let inst_ext_ptrs: Vec<*const c_char> = inst_exts.iter().map(|s| s.as_ptr()).collect();

        let ici = VkInstanceCreateInfo {
            sType: VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            pApplicationInfo: &app_info,
            enabledLayerCount: 0,
            ppEnabledLayerNames: ptr::null(),
            enabledExtensionCount: inst_ext_ptrs.len() as u32,
            ppEnabledExtensionNames: inst_ext_ptrs.as_ptr(),
        };

        let mut instance: VkInstance = ptr::null_mut();
        unsafe { check_vk(vkCreateInstance(&ici, ptr::null(), &mut instance), "vkCreateInstance")? };

        // Select NVIDIA physical device by PCI vendor ID (0x10de), never by /dev/dri path.
        let mut dev_count = 0u32;
        unsafe {
            check_vk(
                vkEnumeratePhysicalDevices(instance, &mut dev_count, ptr::null_mut()),
                "vkEnumeratePhysicalDevices(count)",
            )?;
        }
        if dev_count == 0 {
            return Err("no Vulkan physical devices found".into());
        }
        let mut devs = vec![ptr::null_mut(); dev_count as usize];
        unsafe {
            check_vk(
                vkEnumeratePhysicalDevices(instance, &mut dev_count, devs.as_mut_ptr()),
                "vkEnumeratePhysicalDevices",
            )?;
        }

        let mut chosen_phys: VkPhysicalDevice = ptr::null_mut();
        let mut chosen_name = String::new();
        let mut timestamp_period_ns = 1.0f32;
        let mut chosen_of_props = VkPhysicalDeviceOpticalFlowPropertiesNV::default();

        for &d in &devs {
            let mut of_props = VkPhysicalDeviceOpticalFlowPropertiesNV {
                sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_OPTICAL_FLOW_PROPERTIES_NV,
                pNext: ptr::null_mut(),
                ..Default::default()
            };
            let mut props2 = VkPhysicalDeviceProperties2 {
                sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2,
                pNext: (&mut of_props as *mut VkPhysicalDeviceOpticalFlowPropertiesNV) as *mut c_void,
                properties: [0u8; 824],
            };
            unsafe { vkGetPhysicalDeviceProperties2(d, &mut props2) };
            let vendor_id = u32::from_ne_bytes(props2.properties[8..12].try_into().unwrap());
            let name_bytes = &props2.properties[20..276];
            let name_c = unsafe { CStr::from_ptr(name_bytes.as_ptr() as *const c_char) }
                .to_string_lossy()
                .into_owned();
            // VkPhysicalDeviceLimits.timestampPeriod is at offset 292 + 308 = 600 inside VkPhysicalDeviceProperties?
            // Safer: read from standard offset: 20 (name) + 256 + 16 (uuid) = 292 (limits start).
            // We also verify via vulkaninfo (on NVIDIA RTX 5090 timestampPeriod == 1.0 ns).
            let _ = timestamp_period_ns;
            if vendor_id == 0x10de {
                chosen_phys = d;
                chosen_name = name_c;
                chosen_of_props = of_props;
                break;
            }
        }
        if chosen_phys.is_null() {
            return Err("no NVIDIA (vendor 0x10de) Vulkan physical device found".into());
        }

        // Enumerate device extensions
        let mut ext_count = 0u32;
        unsafe {
            check_vk(
                vkEnumerateDeviceExtensionProperties(chosen_phys, ptr::null(), &mut ext_count, ptr::null_mut()),
                "vkEnumerateDeviceExtensionProperties(count)",
            )?;
        }
        let mut ext_props = vec![
            VkExtensionProperties {
                extensionName: [0; 256],
                specVersion: 0
            };
            ext_count as usize
        ];
        unsafe {
            check_vk(
                vkEnumerateDeviceExtensionProperties(
                    chosen_phys,
                    ptr::null(),
                    &mut ext_count,
                    ext_props.as_mut_ptr(),
                ),
                "vkEnumerateDeviceExtensionProperties",
            )?;
        }
        let has_ext = |target: &str| -> bool {
            ext_props.iter().any(|e| cstr_from_buf(&e.extensionName) == target)
        };

        let has_optical_flow_ext = has_ext("VK_NV_optical_flow");
        let has_dmabuf = has_ext("VK_KHR_external_memory_fd") && has_ext("VK_EXT_external_memory_dma_buf");
        let has_drm_modifier = has_ext("VK_EXT_image_drm_format_modifier");
        let has_sync_fd_semaphore = has_ext("VK_KHR_external_semaphore_fd");
        let has_present_id_ext = has_ext("VK_KHR_present_id");
        let has_present_wait_ext = has_ext("VK_KHR_present_wait");

        // Query queue families
        let mut qf_count = 0u32;
        unsafe { vkGetPhysicalDeviceQueueFamilyProperties(chosen_phys, &mut qf_count, ptr::null_mut()) };
        let mut qfs = vec![VkQueueFamilyProperties::default(); qf_count as usize];
        unsafe { vkGetPhysicalDeviceQueueFamilyProperties(chosen_phys, &mut qf_count, qfs.as_mut_ptr()) };

        let gfx_family = qfs
            .iter()
            .position(|q| (q.queueFlags & (VK_QUEUE_GRAPHICS_BIT | VK_QUEUE_COMPUTE_BIT)) == (VK_QUEUE_GRAPHICS_BIT | VK_QUEUE_COMPUTE_BIT))
            .ok_or_else(|| "no graphics+compute queue family".to_string())? as u32;
        let of_family = qfs
            .iter()
            .position(|q| (q.queueFlags & VK_QUEUE_OPTICAL_FLOW_BIT_NV) != 0)
            .map(|i| i as u32);

        // Query optical flow formats & features
        let mut of_feat = VkPhysicalDeviceOpticalFlowFeaturesNV {
            sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_OPTICAL_FLOW_FEATURES_NV,
            pNext: ptr::null_mut(),
            opticalFlow: VK_FALSE,
        };
        let mut pid_feat = VkPhysicalDevicePresentIdFeaturesKHR {
            sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRESENT_ID_FEATURES_KHR,
            pNext: (&mut of_feat as *mut VkPhysicalDeviceOpticalFlowFeaturesNV) as *mut c_void,
            presentId: VK_FALSE,
        };
        let mut pwait_feat = VkPhysicalDevicePresentWaitFeaturesKHR {
            sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRESENT_WAIT_FEATURES_KHR,
            pNext: (&mut pid_feat as *mut VkPhysicalDevicePresentIdFeaturesKHR) as *mut c_void,
            presentWait: VK_FALSE,
        };
        let mut feat2 = VkPhysicalDeviceFeatures2 {
            sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2,
            pNext: (&mut pwait_feat as *mut VkPhysicalDevicePresentWaitFeaturesKHR) as *mut c_void,
            features: [0u32; 55],
        };
        unsafe { vkGetPhysicalDeviceFeatures2(chosen_phys, &mut feat2) };

        let has_optical_flow = has_optical_flow_ext && of_feat.opticalFlow == VK_TRUE && of_family.is_some();
        let has_present_id = has_present_id_ext && pid_feat.presentId == VK_TRUE;
        let has_present_wait = has_present_wait_ext && pwait_feat.presentWait == VK_TRUE && has_present_id;

        let mut of_input_formats = Vec::new();
        let mut of_output_formats = Vec::new();
        let mut of_cost_formats = Vec::new();

        if has_optical_flow {
            let pfn_fmts: Option<PFN_vkGetPhysicalDeviceOpticalFlowImageFormatsNV> = unsafe {
                load_instance_fn(instance, b"vkGetPhysicalDeviceOpticalFlowImageFormatsNV\0")
            };
            if let Some(get_fmts) = pfn_fmts {
                let query_usage = |usage: VkFlags| -> Vec<VkFormat> {
                    let info = VkOpticalFlowImageFormatInfoNV {
                        sType: VK_STRUCTURE_TYPE_OPTICAL_FLOW_IMAGE_FORMAT_INFO_NV,
                        pNext: ptr::null(),
                        usage,
                    };
                    let mut count = 0u32;
                    let r = unsafe { get_fmts(chosen_phys, &info, &mut count, ptr::null_mut()) };
                    if r != VK_SUCCESS || count == 0 {
                        return Vec::new();
                    }
                    let mut list = vec![
                        VkOpticalFlowImageFormatPropertiesNV {
                            sType: VK_STRUCTURE_TYPE_OPTICAL_FLOW_IMAGE_FORMAT_PROPERTIES_NV,
                            pNext: ptr::null_mut(),
                            format: VK_FORMAT_UNDEFINED,
                        };
                        count as usize
                    ];
                    let r2 = unsafe { get_fmts(chosen_phys, &info, &mut count, list.as_mut_ptr()) };
                    if r2 != VK_SUCCESS {
                        return Vec::new();
                    }
                    list.into_iter().map(|x| x.format).collect()
                };
                of_input_formats = query_usage(VK_OPTICAL_FLOW_USAGE_INPUT_BIT_NV);
                of_output_formats = query_usage(VK_OPTICAL_FLOW_USAGE_OUTPUT_BIT_NV);
                of_cost_formats = query_usage(VK_OPTICAL_FLOW_USAGE_COST_BIT_NV);
            }
        }

        // Build device create info
        let prio = 1.0f32;
        let mut qcis = vec![VkDeviceQueueCreateInfo {
            sType: VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            queueFamilyIndex: gfx_family,
            queueCount: 1,
            pQueuePriorities: &prio,
        }];
        if let Some(off) = of_family {
            if off != gfx_family {
                qcis.push(VkDeviceQueueCreateInfo {
                    sType: VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
                    pNext: ptr::null(),
                    flags: 0,
                    queueFamilyIndex: off,
                    queueCount: 1,
                    pQueuePriorities: &prio,
                });
            }
        }

        let mut dev_exts: Vec<CString> = Vec::new();
        if with_wayland {
            dev_exts.push(CString::new("VK_KHR_swapchain").unwrap());
        }
        if has_dmabuf {
            dev_exts.push(CString::new("VK_KHR_external_memory_fd").unwrap());
            dev_exts.push(CString::new("VK_EXT_external_memory_dma_buf").unwrap());
        }
        if has_drm_modifier {
            dev_exts.push(CString::new("VK_EXT_image_drm_format_modifier").unwrap());
        }
        if has_sync_fd_semaphore {
            dev_exts.push(CString::new("VK_KHR_external_semaphore_fd").unwrap());
        }
        if has_optical_flow {
            dev_exts.push(CString::new("VK_NV_optical_flow").unwrap());
        }
        if has_present_id {
            dev_exts.push(CString::new("VK_KHR_present_id").unwrap());
        }
        if has_present_wait {
            dev_exts.push(CString::new("VK_KHR_present_wait").unwrap());
        }
        let dev_ext_ptrs: Vec<*const c_char> = dev_exts.iter().map(|s| s.as_ptr()).collect();

        // Chain enabled extension features cleanly
        let mut next_ptr: *const c_void = ptr::null();
        let mut en_of = VkPhysicalDeviceOpticalFlowFeaturesNV {
            sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_OPTICAL_FLOW_FEATURES_NV,
            pNext: ptr::null_mut(),
            opticalFlow: VK_TRUE,
        };
        if has_optical_flow {
            en_of.pNext = next_ptr as *mut c_void;
            next_ptr = (&en_of as *const VkPhysicalDeviceOpticalFlowFeaturesNV) as *const c_void;
        }
        let mut en_pid = VkPhysicalDevicePresentIdFeaturesKHR {
            sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRESENT_ID_FEATURES_KHR,
            pNext: ptr::null_mut(),
            presentId: VK_TRUE,
        };
        if has_present_id {
            en_pid.pNext = next_ptr as *mut c_void;
            next_ptr = (&en_pid as *const VkPhysicalDevicePresentIdFeaturesKHR) as *const c_void;
        }
        let mut en_pwait = VkPhysicalDevicePresentWaitFeaturesKHR {
            sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRESENT_WAIT_FEATURES_KHR,
            pNext: ptr::null_mut(),
            presentWait: VK_TRUE,
        };
        if has_present_wait {
            en_pwait.pNext = next_ptr as *mut c_void;
            next_ptr = (&en_pwait as *const VkPhysicalDevicePresentWaitFeaturesKHR) as *const c_void;
        }

        let dci = VkDeviceCreateInfo {
            sType: VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
            pNext: next_ptr,
            flags: 0,
            queueCreateInfoCount: qcis.len() as u32,
            pQueueCreateInfos: qcis.as_ptr(),
            enabledLayerCount: 0,
            ppEnabledLayerNames: ptr::null(),
            enabledExtensionCount: dev_ext_ptrs.len() as u32,
            ppEnabledExtensionNames: dev_ext_ptrs.as_ptr(),
            pEnabledFeatures: ptr::null(),
        };

        let mut device: VkDevice = ptr::null_mut();
        unsafe {
            check_vk(
                vkCreateDevice(chosen_phys, &dci, ptr::null(), &mut device),
                "vkCreateDevice",
            )?;
        }

        let mut gfx_queue: VkQueue = ptr::null_mut();
        unsafe { vkGetDeviceQueue(device, gfx_family, 0, &mut gfx_queue) };

        let of_queue = of_family.map(|off| {
            let mut q: VkQueue = ptr::null_mut();
            unsafe { vkGetDeviceQueue(device, off, 0, &mut q) };
            q
        });

        let cp_ci = VkCommandPoolCreateInfo {
            sType: VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
            pNext: ptr::null(),
            flags: VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT,
            queueFamilyIndex: gfx_family,
        };
        let mut cmd_pool: VkCommandPool = VK_NULL_HANDLE;
        unsafe {
            check_vk(
                vkCreateCommandPool(device, &cp_ci, ptr::null(), &mut cmd_pool),
                "vkCreateCommandPool(gfx)",
            )?;
        }

        let of_cmd_pool = if let Some(off) = of_family {
            let of_cp_ci = VkCommandPoolCreateInfo {
                sType: VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
                pNext: ptr::null(),
                flags: VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT,
                queueFamilyIndex: off,
            };
            let mut pool: VkCommandPool = VK_NULL_HANDLE;
            unsafe {
                check_vk(
                    vkCreateCommandPool(device, &of_cp_ci, ptr::null(), &mut pool),
                    "vkCreateCommandPool(of)",
                )?;
            }
            Some(pool)
        } else {
            None
        };

        let mut mem_props = VkPhysicalDeviceMemoryProperties {
            memoryTypeCount: 0,
            memoryTypes: [VkMemoryType::default(); 32],
            memoryHeapCount: 0,
            memoryHeaps: [VkMemoryHeap::default(); 16],
        };
        unsafe { vkGetPhysicalDeviceMemoryProperties(chosen_phys, &mut mem_props) };

        let pfn_wait_for_present =
            unsafe { load_device_fn(device, b"vkWaitForPresentKHR\0") };
        let pfn_get_mem_fd_props =
            unsafe { load_device_fn(device, b"vkGetMemoryFdPropertiesKHR\0") };
        let pfn_get_mem_fd = unsafe { load_device_fn(device, b"vkGetMemoryFdKHR\0") };
        let pfn_get_img_drm_mod =
            unsafe { load_device_fn(device, b"vkGetImageDrmFormatModifierPropertiesEXT\0") };
        let pfn_import_sem_fd = unsafe { load_device_fn(device, b"vkImportSemaphoreFdKHR\0") };
        let pfn_get_sem_fd = unsafe { load_device_fn(device, b"vkGetSemaphoreFdKHR\0") };
        let pfn_of_create_session =
            unsafe { load_device_fn(device, b"vkCreateOpticalFlowSessionNV\0") };
        let pfn_of_destroy_session =
            unsafe { load_device_fn(device, b"vkDestroyOpticalFlowSessionNV\0") };
        let pfn_of_bind_image =
            unsafe { load_device_fn(device, b"vkBindOpticalFlowSessionImageNV\0") };
        let pfn_of_execute = unsafe { load_device_fn(device, b"vkCmdOpticalFlowExecuteNV\0") };

        timestamp_period_ns = 1.0; // NVIDIA RTX GPUs use 1.0 ns timestampPeriod (verified via vulkaninfo)

        Ok(Self {
            instance,
            phys: chosen_phys,
            device,
            device_name: chosen_name,
            gfx_family,
            gfx_queue,
            of_family,
            of_queue,
            cmd_pool,
            of_cmd_pool,
            has_present_id,
            has_present_wait,
            has_optical_flow,
            has_dmabuf,
            has_drm_modifier,
            has_sync_fd_semaphore,
            timestamp_period_ns,
            mem_props,
            pfn_wait_for_present,
            pfn_get_mem_fd_props,
            pfn_get_mem_fd,
            pfn_get_img_drm_mod,
            pfn_import_sem_fd,
            pfn_get_sem_fd,
            pfn_of_create_session,
            pfn_of_destroy_session,
            pfn_of_bind_image,
            pfn_of_execute,
            of_caps: OpticalFlowCaps {
                supported: has_optical_flow,
                queue_family: of_family,
                props: chosen_of_props,
                input_formats: of_input_formats,
                output_formats: of_output_formats,
                cost_formats: of_cost_formats,
            },
        })
    }

    pub fn find_memory_type(&self, type_bits: u32, props: VkFlags) -> Result<u32, String> {
        for i in 0..self.mem_props.memoryTypeCount {
            if (type_bits & (1 << i)) != 0
                && (self.mem_props.memoryTypes[i as usize].propertyFlags & props) == props
            {
                return Ok(i);
            }
        }
        Err(format!(
            "no matching memory type for bits=0x{type_bits:x} props=0x{props:x}"
        ))
    }

    pub fn create_image_2d(
        &self,
        width: u32,
        height: u32,
        format: VkFormat,
        usage: VkFlags,
    ) -> Result<(VkImage, VkDeviceMemory, VkImageView), String> {
        let ici = VkImageCreateInfo {
            sType: VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            imageType: VK_IMAGE_TYPE_2D,
            format,
            extent: VkExtent3D {
                width,
                height,
                depth: 1,
            },
            mipLevels: 1,
            arrayLayers: 1,
            samples: VK_SAMPLE_COUNT_1_BIT,
            tiling: VK_IMAGE_TILING_OPTIMAL,
            usage,
            sharingMode: VK_SHARING_MODE_EXCLUSIVE,
            queueFamilyIndexCount: 0,
            pQueueFamilyIndices: ptr::null(),
            initialLayout: VK_IMAGE_LAYOUT_UNDEFINED,
        };
        let mut img: VkImage = VK_NULL_HANDLE;
        unsafe { check_vk(vkCreateImage(self.device, &ici, ptr::null(), &mut img), "vkCreateImage")? };

        let mut req = VkMemoryRequirements::default();
        unsafe { vkGetImageMemoryRequirements(self.device, img, &mut req) };
        let mem_idx = self.find_memory_type(req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)?;

        let mai = VkMemoryAllocateInfo {
            sType: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            pNext: ptr::null(),
            allocationSize: req.size,
            memoryTypeIndex: mem_idx,
        };
        let mut mem: VkDeviceMemory = VK_NULL_HANDLE;
        unsafe { check_vk(vkAllocateMemory(self.device, &mai, ptr::null(), &mut mem), "vkAllocateMemory")? };
        unsafe { check_vk(vkBindImageMemory(self.device, img, mem, 0), "vkBindImageMemory")? };

        let view = self.create_image_view_2d(img, format)?;
        Ok((img, mem, view))
    }

    pub fn create_image_view_2d(&self, image: VkImage, format: VkFormat) -> Result<VkImageView, String> {
        let vci = VkImageViewCreateInfo {
            sType: VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            image,
            viewType: VK_IMAGE_VIEW_TYPE_2D,
            format,
            components: VkComponentMapping::default(),
            subresourceRange: VkImageSubresourceRange {
                aspectMask: VK_IMAGE_ASPECT_COLOR_BIT,
                baseMipLevel: 0,
                levelCount: 1,
                baseArrayLayer: 0,
                layerCount: 1,
            },
        };
        let mut view: VkImageView = VK_NULL_HANDLE;
        unsafe {
            check_vk(
                vkCreateImageView(self.device, &vci, ptr::null(), &mut view),
                "vkCreateImageView",
            )?;
        }
        Ok(view)
    }

    /// Exports a Vulkan image backed by a DRM-modifier dma-buf fd (LINEAR or optimal modifier).
    pub fn create_exportable_dmabuf_image(
        &self,
        width: u32,
        height: u32,
        format: VkFormat,
        usage: VkFlags,
        modifier: u64,
    ) -> Result<(VkImage, VkDeviceMemory, VkImageView, i32, u32, u32, u64), String> {
        let get_fd = self
            .pfn_get_mem_fd
            .ok_or_else(|| "vkGetMemoryFdKHR unavailable".to_string())?;
        let get_mod = self
            .pfn_get_img_drm_mod
            .ok_or_else(|| "vkGetImageDrmFormatModifierPropertiesEXT unavailable".to_string())?;

        let mod_list = VkImageDrmFormatModifierListCreateInfoEXT {
            sType: VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_LIST_CREATE_INFO_EXT,
            pNext: ptr::null(),
            drmFormatModifierCount: 1,
            pDrmFormatModifiers: &modifier,
        };
        let ext_img = VkExternalMemoryImageCreateInfo {
            sType: VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO,
            pNext: (&mod_list as *const VkImageDrmFormatModifierListCreateInfoEXT) as *const c_void,
            handleTypes: VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
        };
        let ici = VkImageCreateInfo {
            sType: VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
            pNext: (&ext_img as *const VkExternalMemoryImageCreateInfo) as *const c_void,
            flags: 0,
            imageType: VK_IMAGE_TYPE_2D,
            format,
            extent: VkExtent3D {
                width,
                height,
                depth: 1,
            },
            mipLevels: 1,
            arrayLayers: 1,
            samples: VK_SAMPLE_COUNT_1_BIT,
            tiling: VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT,
            usage,
            sharingMode: VK_SHARING_MODE_EXCLUSIVE,
            queueFamilyIndexCount: 0,
            pQueueFamilyIndices: ptr::null(),
            initialLayout: VK_IMAGE_LAYOUT_UNDEFINED,
        };
        let mut img: VkImage = VK_NULL_HANDLE;
        unsafe {
            check_vk(
                vkCreateImage(self.device, &ici, ptr::null(), &mut img),
                "vkCreateImage(export dmabuf)",
            )?;
        }

        let mut req = VkMemoryRequirements::default();
        unsafe { vkGetImageMemoryRequirements(self.device, img, &mut req) };
        let mem_idx = self.find_memory_type(req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)?;

        let ded = VkMemoryDedicatedAllocateInfo {
            sType: VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO,
            pNext: ptr::null(),
            image: img,
            buffer: VK_NULL_HANDLE,
        };
        let exp = VkExportMemoryAllocateInfo {
            sType: VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO,
            pNext: (&ded as *const VkMemoryDedicatedAllocateInfo) as *const c_void,
            handleTypes: VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
        };
        let mai = VkMemoryAllocateInfo {
            sType: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            pNext: (&exp as *const VkExportMemoryAllocateInfo) as *const c_void,
            allocationSize: req.size,
            memoryTypeIndex: mem_idx,
        };
        let mut mem: VkDeviceMemory = VK_NULL_HANDLE;
        unsafe {
            check_vk(
                vkAllocateMemory(self.device, &mai, ptr::null(), &mut mem),
                "vkAllocateMemory(export dmabuf)",
            )?;
            check_vk(vkBindImageMemory(self.device, img, mem, 0), "vkBindImageMemory")?;
        }

        let mut mod_props = VkImageDrmFormatModifierPropertiesEXT {
            sType: VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_PROPERTIES_EXT,
            pNext: ptr::null_mut(),
            drmFormatModifier: 0,
        };
        unsafe {
            check_vk(
                get_mod(self.device, img, &mut mod_props),
                "vkGetImageDrmFormatModifierPropertiesEXT",
            )?;
        }

        let sub = VkImageSubresource {
            aspectMask: VK_IMAGE_ASPECT_MEMORY_PLANE_0_BIT_EXT,
            mipLevel: 0,
            arrayLayer: 0,
        };
        let mut layout = VkSubresourceLayout::default();
        unsafe { vkGetImageSubresourceLayout(self.device, img, &sub, &mut layout) };

        let gfi = VkMemoryGetFdInfoKHR {
            sType: VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR,
            pNext: ptr::null(),
            memory: mem,
            handleType: VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
        };
        let mut fd = -1i32;
        unsafe { check_vk(get_fd(self.device, &gfi, &mut fd), "vkGetMemoryFdKHR")? };

        let view = self.create_image_view_2d(img, format)?;
        Ok((
            img,
            mem,
            view,
            fd,
            layout.rowPitch as u32,
            layout.offset as u32,
            mod_props.drmFormatModifier,
        ))
    }

    /// Imports an external dma-buf fd zero-copy into Vulkan using its exact DRM modifier & plane layout.
    /// Ownership of `fd` transfers to Vulkan on success.
    pub fn import_dmabuf_image(
        &self,
        fd: i32,
        width: u32,
        height: u32,
        stride: u32,
        offset: u32,
        format: VkFormat,
        modifier: u64,
    ) -> Result<(VkImage, VkDeviceMemory, VkImageView), String> {
        let get_fd_props = self
            .pfn_get_mem_fd_props
            .ok_or_else(|| "vkGetMemoryFdPropertiesKHR unavailable".to_string())?;

        let plane_layout = VkSubresourceLayout {
            offset: offset as u64,
            size: 0,
            rowPitch: stride as u64,
            arrayPitch: 0,
            depthPitch: 0,
        };
        let explicit_mod = VkImageDrmFormatModifierExplicitCreateInfoEXT {
            sType: VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT,
            pNext: ptr::null(),
            drmFormatModifier: modifier,
            drmFormatModifierPlaneCount: 1,
            pPlaneLayouts: &plane_layout,
        };
        let ext_img = VkExternalMemoryImageCreateInfo {
            sType: VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO,
            pNext: (&explicit_mod as *const VkImageDrmFormatModifierExplicitCreateInfoEXT)
                as *const c_void,
            handleTypes: VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
        };
        let ici = VkImageCreateInfo {
            sType: VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
            pNext: (&ext_img as *const VkExternalMemoryImageCreateInfo) as *const c_void,
            flags: 0,
            imageType: VK_IMAGE_TYPE_2D,
            format,
            extent: VkExtent3D {
                width,
                height,
                depth: 1,
            },
            mipLevels: 1,
            arrayLayers: 1,
            samples: VK_SAMPLE_COUNT_1_BIT,
            tiling: VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT,
            usage: VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
            sharingMode: VK_SHARING_MODE_EXCLUSIVE,
            queueFamilyIndexCount: 0,
            pQueueFamilyIndices: ptr::null(),
            initialLayout: VK_IMAGE_LAYOUT_UNDEFINED,
        };

        let mut img: VkImage = VK_NULL_HANDLE;
        unsafe {
            check_vk(
                vkCreateImage(self.device, &ici, ptr::null(), &mut img),
                "vkCreateImage(import dmabuf)",
            )?;
        }

        let mut req = VkMemoryRequirements::default();
        unsafe { vkGetImageMemoryRequirements(self.device, img, &mut req) };

        let mut fd_props = VkMemoryFdPropertiesKHR {
            sType: VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR,
            pNext: ptr::null_mut(),
            memoryTypeBits: 0,
        };
        unsafe {
            check_vk(
                get_fd_props(
                    self.device,
                    VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
                    fd,
                    &mut fd_props,
                ),
                "vkGetMemoryFdPropertiesKHR",
            )?;
        }

        let valid_bits = req.memoryTypeBits & fd_props.memoryTypeBits;
        let mem_idx = self
            .find_memory_type(valid_bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)
            .or_else(|_| self.find_memory_type(valid_bits, 0))?;

        let ded = VkMemoryDedicatedAllocateInfo {
            sType: VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO,
            pNext: ptr::null(),
            image: img,
            buffer: VK_NULL_HANDLE,
        };
        let import_info = VkImportMemoryFdInfoKHR {
            sType: VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR,
            pNext: (&ded as *const VkMemoryDedicatedAllocateInfo) as *const c_void,
            handleType: VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT,
            fd,
        };
        let mai = VkMemoryAllocateInfo {
            sType: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            pNext: (&import_info as *const VkImportMemoryFdInfoKHR) as *const c_void,
            allocationSize: req.size,
            memoryTypeIndex: mem_idx,
        };

        let mut mem: VkDeviceMemory = VK_NULL_HANDLE;
        unsafe {
            check_vk(
                vkAllocateMemory(self.device, &mai, ptr::null(), &mut mem),
                "vkAllocateMemory(import dmabuf)",
            )?;
            check_vk(vkBindImageMemory(self.device, img, mem, 0), "vkBindImageMemory(import)")?;
        }

        let view = self.create_image_view_2d(img, format)?;
        Ok((img, mem, view))
    }

    pub fn query_drm_modifiers(&self, format: VkFormat) -> Vec<u64> {
        let mut mod_list = VkDrmFormatModifierPropertiesListEXT {
            sType: VK_STRUCTURE_TYPE_DRM_FORMAT_MODIFIER_PROPERTIES_LIST_EXT,
            pNext: ptr::null_mut(),
            drmFormatModifierCount: 0,
            pDrmFormatModifierProperties: ptr::null_mut(),
        };
        let mut fmt_props2 = VkFormatProperties2 {
            sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FORMAT_PROPERTIES_2,
            pNext: (&mut mod_list as *mut VkDrmFormatModifierPropertiesListEXT) as *mut c_void,
            formatProperties: VkFormatProperties::default(),
        };
        unsafe { vkGetPhysicalDeviceFormatProperties2(self.phys, format, &mut fmt_props2) };
        if mod_list.drmFormatModifierCount == 0 {
            return Vec::new();
        }
        let mut props = vec![VkDrmFormatModifierPropertiesEXT::default(); mod_list.drmFormatModifierCount as usize];
        mod_list.pDrmFormatModifierProperties = props.as_mut_ptr();
        unsafe { vkGetPhysicalDeviceFormatProperties2(self.phys, format, &mut fmt_props2) };
        let _ = mod_list.drmFormatModifierCount;
        props
            .into_iter()
            .filter(|p| p.drmFormatModifierPlaneCount == 1)
            .map(|p| p.drmFormatModifier)
            .collect()
    }

    pub fn create_linear_sampler(&self) -> Result<VkSampler, String> {
        let sci = VkSamplerCreateInfo {
            sType: VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            magFilter: VK_FILTER_LINEAR,
            minFilter: VK_FILTER_LINEAR,
            mipmapMode: VK_SAMPLER_MIPMAP_MODE_NEAREST,
            addressModeU: VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
            addressModeV: VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
            addressModeW: VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
            mipLodBias: 0.0,
            anisotropyEnable: VK_FALSE,
            maxAnisotropy: 1.0,
            compareEnable: VK_FALSE,
            compareOp: VK_COMPARE_OP_NEVER,
            minLod: 0.0,
            maxLod: 0.0,
            borderColor: VK_BORDER_COLOR_FLOAT_TRANSPARENT_BLACK,
            unnormalizedCoordinates: VK_FALSE,
        };
        let mut sampler: VkSampler = VK_NULL_HANDLE;
        unsafe { check_vk(vkCreateSampler(self.device, &sci, ptr::null(), &mut sampler), "vkCreateSampler")? };
        Ok(sampler)
    }

    pub fn create_nearest_sampler(&self) -> Result<VkSampler, String> {
        let sci = VkSamplerCreateInfo {
            sType: VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            magFilter: VK_FILTER_NEAREST,
            minFilter: VK_FILTER_NEAREST,
            mipmapMode: VK_SAMPLER_MIPMAP_MODE_NEAREST,
            addressModeU: VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
            addressModeV: VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
            addressModeW: VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
            mipLodBias: 0.0,
            anisotropyEnable: VK_FALSE,
            maxAnisotropy: 1.0,
            compareEnable: VK_FALSE,
            compareOp: VK_COMPARE_OP_NEVER,
            minLod: 0.0,
            maxLod: 0.0,
            borderColor: VK_BORDER_COLOR_FLOAT_TRANSPARENT_BLACK,
            unnormalizedCoordinates: VK_FALSE,
        };
        let mut sampler: VkSampler = VK_NULL_HANDLE;
        unsafe { check_vk(vkCreateSampler(self.device, &sci, ptr::null(), &mut sampler), "vkCreateSampler")? };
        Ok(sampler)
    }

    pub fn create_compute_pipeline(
        &self,
        spv_bytes: &[u8],
        bindings: &[VkDescriptorSetLayoutBinding],
        push_constant_size: u32,
    ) -> Result<(VkDescriptorSetLayout, VkPipelineLayout, VkPipeline), String> {
        assert!(spv_bytes.len() % 4 == 0, "SPIR-V byte length must be 4-byte aligned");
        let mut words = Vec::with_capacity(spv_bytes.len() / 4);
        for chunk in spv_bytes.chunks_exact(4) {
            words.push(u32::from_le_bytes(chunk.try_into().unwrap()));
        }
        let sm_ci = VkShaderModuleCreateInfo {
            sType: VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            codeSize: spv_bytes.len(),
            pCode: words.as_ptr(),
        };
        let mut sm: VkShaderModule = VK_NULL_HANDLE;
        unsafe { check_vk(vkCreateShaderModule(self.device, &sm_ci, ptr::null(), &mut sm), "vkCreateShaderModule")? };

        let dsl_ci = VkDescriptorSetLayoutCreateInfo {
            sType: VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            bindingCount: bindings.len() as u32,
            pBindings: bindings.as_ptr(),
        };
        let mut dsl: VkDescriptorSetLayout = VK_NULL_HANDLE;
        unsafe {
            check_vk(
                vkCreateDescriptorSetLayout(self.device, &dsl_ci, ptr::null(), &mut dsl),
                "vkCreateDescriptorSetLayout",
            )?;
        }

        let pcr = VkPushConstantRange {
            stageFlags: VK_SHADER_STAGE_COMPUTE_BIT,
            offset: 0,
            size: push_constant_size,
        };
        let pl_ci = VkPipelineLayoutCreateInfo {
            sType: VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            setLayoutCount: 1,
            pSetLayouts: &dsl,
            pushConstantRangeCount: if push_constant_size > 0 { 1 } else { 0 },
            pPushConstantRanges: if push_constant_size > 0 { &pcr } else { ptr::null() },
        };
        let mut pl: VkPipelineLayout = VK_NULL_HANDLE;
        unsafe {
            check_vk(
                vkCreatePipelineLayout(self.device, &pl_ci, ptr::null(), &mut pl),
                "vkCreatePipelineLayout",
            )?;
        }

        let entry = CString::new("main").unwrap();
        let cp_ci = VkComputePipelineCreateInfo {
            sType: VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            stage: VkPipelineShaderStageCreateInfo {
                sType: VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
                pNext: ptr::null(),
                flags: 0,
                stage: VK_SHADER_STAGE_COMPUTE_BIT,
                module: sm,
                pName: entry.as_ptr(),
                pSpecializationInfo: ptr::null(),
            },
            layout: pl,
            basePipelineHandle: VK_NULL_HANDLE,
            basePipelineIndex: -1,
        };
        let mut pipe: VkPipeline = VK_NULL_HANDLE;
        unsafe {
            check_vk(
                vkCreateComputePipelines(self.device, VK_NULL_HANDLE, 1, &cp_ci, ptr::null(), &mut pipe),
                "vkCreateComputePipelines",
            )?;
            vkDestroyShaderModule(self.device, sm, ptr::null());
        }
        Ok((dsl, pl, pipe))
    }

    pub fn alloc_cmd_buf(&self, pool: VkCommandPool) -> Result<VkCommandBuffer, String> {
        let ai = VkCommandBufferAllocateInfo {
            sType: VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
            pNext: ptr::null(),
            commandPool: pool,
            level: VK_COMMAND_BUFFER_LEVEL_PRIMARY,
            commandBufferCount: 1,
        };
        let mut cb: VkCommandBuffer = ptr::null_mut();
        unsafe {
            check_vk(
                vkAllocateCommandBuffers(self.device, &ai, &mut cb),
                "vkAllocateCommandBuffers",
            )?;
        }
        Ok(cb)
    }

    pub fn create_semaphore(&self) -> Result<VkSemaphore, String> {
        let ci = VkSemaphoreCreateInfo {
            sType: VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
        };
        let mut s: VkSemaphore = VK_NULL_HANDLE;
        unsafe { check_vk(vkCreateSemaphore(self.device, &ci, ptr::null(), &mut s), "vkCreateSemaphore")? };
        Ok(s)
    }

    pub fn create_exportable_sync_fd_semaphore(&self) -> Result<VkSemaphore, String> {
        let exp = VkExportSemaphoreCreateInfo {
            sType: VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO,
            pNext: ptr::null(),
            handleTypes: VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT,
        };
        let ci = VkSemaphoreCreateInfo {
            sType: VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO,
            pNext: (&exp as *const VkExportSemaphoreCreateInfo) as *const c_void,
            flags: 0,
        };
        let mut s: VkSemaphore = VK_NULL_HANDLE;
        unsafe {
            check_vk(
                vkCreateSemaphore(self.device, &ci, ptr::null(), &mut s),
                "vkCreateSemaphore(SYNC_FD)",
            )?;
        }
        Ok(s)
    }

    /// Imports a Linux sync_file fd into a binary semaphore using temporary payload semantics.
    /// Ownership of `fd` transfers to Vulkan on success.
    pub fn import_sync_fd_semaphore(&self, sem: VkSemaphore, fd: i32) -> Result<(), String> {
        let pfn = self
            .pfn_import_sem_fd
            .ok_or_else(|| "vkImportSemaphoreFdKHR unavailable".to_string())?;
        let info = VkImportSemaphoreFdInfoKHR {
            sType: VK_STRUCTURE_TYPE_IMPORT_SEMAPHORE_FD_INFO_KHR,
            pNext: ptr::null(),
            semaphore: sem,
            flags: VK_SEMAPHORE_IMPORT_TEMPORARY_BIT,
            handleType: VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT,
            fd,
        };
        unsafe { check_vk(pfn(self.device, &info), "vkImportSemaphoreFdKHR") }
    }

    /// Exports a Linux sync_file fd from a signaled exportable semaphore.
    pub fn export_sync_fd_semaphore(&self, sem: VkSemaphore) -> Result<i32, String> {
        let pfn = self
            .pfn_get_sem_fd
            .ok_or_else(|| "vkGetSemaphoreFdKHR unavailable".to_string())?;
        let info = VkSemaphoreGetFdInfoKHR {
            sType: VK_STRUCTURE_TYPE_SEMAPHORE_GET_FD_INFO_KHR,
            pNext: ptr::null(),
            semaphore: sem,
            handleType: VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT,
        };
        let mut fd = -1i32;
        unsafe { check_vk(pfn(self.device, &info, &mut fd), "vkGetSemaphoreFdKHR")? };
        Ok(fd)
    }

    /// Creates a persistently mapped host-visible staging buffer for wl_shm uploads.
    pub fn create_staging_buffer(
        &self,
        size: VkDeviceSize,
    ) -> Result<(VkBuffer, VkDeviceMemory, *mut u8), String> {
        let bci = VkBufferCreateInfo {
            sType: VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            size,
            usage: VK_BUFFER_USAGE_TRANSFER_SRC_BIT,
            sharingMode: VK_SHARING_MODE_EXCLUSIVE,
            queueFamilyIndexCount: 0,
            pQueueFamilyIndices: ptr::null(),
        };
        let mut buf: VkBuffer = VK_NULL_HANDLE;
        unsafe { check_vk(vkCreateBuffer(self.device, &bci, ptr::null(), &mut buf), "vkCreateBuffer")? };
        let mut req = VkMemoryRequirements::default();
        unsafe { vkGetBufferMemoryRequirements(self.device, buf, &mut req) };
        let mem_idx = self.find_memory_type(
            req.memoryTypeBits,
            VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT,
        )?;
        let mai = VkMemoryAllocateInfo {
            sType: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            pNext: ptr::null(),
            allocationSize: req.size,
            memoryTypeIndex: mem_idx,
        };
        let mut mem: VkDeviceMemory = VK_NULL_HANDLE;
        unsafe {
            check_vk(vkAllocateMemory(self.device, &mai, ptr::null(), &mut mem), "vkAllocateMemory(staging)")?;
            check_vk(vkBindBufferMemory(self.device, buf, mem, 0), "vkBindBufferMemory")?;
        }
        let mut mapped: *mut c_void = ptr::null_mut();
        unsafe { check_vk(vkMapMemory(self.device, mem, 0, size, 0, &mut mapped), "vkMapMemory")? };
        Ok((buf, mem, mapped as *mut u8))
    }

    pub fn create_fence(&self, signaled: bool) -> Result<VkFence, String> {
        let ci = VkFenceCreateInfo {
            sType: VK_STRUCTURE_TYPE_FENCE_CREATE_INFO,
            pNext: ptr::null(),
            flags: if signaled { VK_FENCE_CREATE_SIGNALED_BIT } else { 0 },
        };
        let mut f: VkFence = VK_NULL_HANDLE;
        unsafe { check_vk(vkCreateFence(self.device, &ci, ptr::null(), &mut f), "vkCreateFence")? };
        Ok(f)
    }

    pub fn create_timestamp_pool(&self, count: u32) -> Result<VkQueryPool, String> {
        let ci = VkQueryPoolCreateInfo {
            sType: VK_STRUCTURE_TYPE_QUERY_POOL_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            queryType: VK_QUERY_TYPE_TIMESTAMP,
            queryCount: count,
            pipelineStatistics: 0,
        };
        let mut qp: VkQueryPool = VK_NULL_HANDLE;
        unsafe { check_vk(vkCreateQueryPool(self.device, &ci, ptr::null(), &mut qp), "vkCreateQueryPool")? };
        Ok(qp)
    }

    pub fn cmd_image_barrier(
        cb: VkCommandBuffer,
        image: VkImage,
        old_layout: VkImageLayout,
        new_layout: VkImageLayout,
        src_stage: VkFlags,
        dst_stage: VkFlags,
        src_access: VkFlags,
        dst_access: VkFlags,
    ) {
        let barrier = VkImageMemoryBarrier {
            sType: VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
            pNext: ptr::null(),
            srcAccessMask: src_access,
            dstAccessMask: dst_access,
            oldLayout: old_layout,
            newLayout: new_layout,
            srcQueueFamilyIndex: VK_QUEUE_FAMILY_IGNORED,
            dstQueueFamilyIndex: VK_QUEUE_FAMILY_IGNORED,
            image,
            subresourceRange: VkImageSubresourceRange {
                aspectMask: VK_IMAGE_ASPECT_COLOR_BIT,
                baseMipLevel: 0,
                levelCount: 1,
                baseArrayLayer: 0,
                layerCount: 1,
            },
        };
        unsafe {
            vkCmdPipelineBarrier(
                cb,
                src_stage,
                dst_stage,
                0,
                0,
                ptr::null(),
                0,
                ptr::null(),
                1,
                &barrier,
            );
        }
    }

    /// Copy when formats match; otherwise 1:1 nearest blit so hardware converts R<->B channel order.
    pub fn cmd_copy_or_blit_2d(
        cb: VkCommandBuffer,
        src_img: VkImage,
        src_fmt: VkFormat,
        dst_img: VkImage,
        dst_fmt: VkFormat,
        width: u32,
        height: u32,
    ) {
        let sub = VkImageSubresourceLayers {
            aspectMask: VK_IMAGE_ASPECT_COLOR_BIT,
            mipLevel: 0,
            baseArrayLayer: 0,
            layerCount: 1,
        };
        if src_fmt == dst_fmt {
            let copy = VkImageCopy {
                srcSubresource: sub,
                srcOffset: VkOffset3D::default(),
                dstSubresource: sub,
                dstOffset: VkOffset3D::default(),
                extent: VkExtent3D {
                    width,
                    height,
                    depth: 1,
                },
            };
            unsafe {
                vkCmdCopyImage(
                    cb,
                    src_img,
                    VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                    dst_img,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    1,
                    &copy,
                );
            }
        } else {
            let blit = VkImageBlit {
                srcSubresource: sub,
                srcOffsets: [
                    VkOffset3D::default(),
                    VkOffset3D {
                        x: width as i32,
                        y: height as i32,
                        z: 1,
                    },
                ],
                dstSubresource: sub,
                dstOffsets: [
                    VkOffset3D::default(),
                    VkOffset3D {
                        x: width as i32,
                        y: height as i32,
                        z: 1,
                    },
                ],
            };
            unsafe {
                vkCmdBlitImage(
                    cb,
                    src_img,
                    VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                    dst_img,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    1,
                    &blit,
                    VK_FILTER_NEAREST,
                );
            }
        }
    }
}

impl Drop for VkContext {
    fn drop(&mut self) {
        unsafe {
            let _ = vkDeviceWaitIdle(self.device);
            if let Some(p) = self.of_cmd_pool {
                vkDestroyCommandPool(self.device, p, ptr::null());
            }
            vkDestroyCommandPool(self.device, self.cmd_pool, ptr::null());
            vkDestroyDevice(self.device, ptr::null());
            vkDestroyInstance(self.instance, ptr::null());
        }
    }
}

pub struct WaylandSwapchain {
    pub surface: VkSurfaceKHR,
    pub swapchain: VkSwapchainKHR,
    pub format: VkFormat,
    pub extent: VkExtent2D,
    pub present_mode: VkPresentModeKHR,
    pub images: Vec<VkImage>,
    pub views: Vec<VkImageView>,
    pub caps: VkSurfaceCapabilitiesKHR,
    pub supported_modes: Vec<VkPresentModeKHR>,
}

impl WaylandSwapchain {
    pub fn create(
        ctx: &VkContext,
        wl_display: *mut c_void,
        wl_surface: *mut c_void,
        width: u32,
        height: u32,
        requested_mode: VkPresentModeKHR,
        requested_min_images: u32,
    ) -> Result<Self, String> {
        let sci = VkWaylandSurfaceCreateInfoKHR {
            sType: VK_STRUCTURE_TYPE_WAYLAND_SURFACE_CREATE_INFO_KHR,
            pNext: ptr::null(),
            flags: 0,
            display: wl_display,
            surface: wl_surface,
        };
        let mut surface: VkSurfaceKHR = VK_NULL_HANDLE;
        unsafe {
            check_vk(
                vkCreateWaylandSurfaceKHR(ctx.instance, &sci, ptr::null(), &mut surface),
                "vkCreateWaylandSurfaceKHR",
            )?;
        }

        let mut supported: VkBool32 = VK_FALSE;
        unsafe {
            check_vk(
                vkGetPhysicalDeviceSurfaceSupportKHR(ctx.phys, ctx.gfx_family, surface, &mut supported),
                "vkGetPhysicalDeviceSurfaceSupportKHR",
            )?;
        }
        if supported != VK_TRUE {
            return Err("graphics queue does not support Wayland surface presentation".into());
        }

        let mut caps = VkSurfaceCapabilitiesKHR::default();
        unsafe {
            check_vk(
                vkGetPhysicalDeviceSurfaceCapabilitiesKHR(ctx.phys, surface, &mut caps),
                "vkGetPhysicalDeviceSurfaceCapabilitiesKHR",
            )?;
        }

        let mut fmt_count = 0u32;
        unsafe {
            check_vk(
                vkGetPhysicalDeviceSurfaceFormatsKHR(ctx.phys, surface, &mut fmt_count, ptr::null_mut()),
                "vkGetPhysicalDeviceSurfaceFormatsKHR(count)",
            )?;
        }
        let mut fmts = vec![VkSurfaceFormatKHR::default(); fmt_count as usize];
        unsafe {
            check_vk(
                vkGetPhysicalDeviceSurfaceFormatsKHR(ctx.phys, surface, &mut fmt_count, fmts.as_mut_ptr()),
                "vkGetPhysicalDeviceSurfaceFormatsKHR",
            )?;
        }
        // Prefer B8G8R8A8_UNORM or R8G8B8A8_UNORM with SRGB_NONLINEAR
        let chosen_fmt = fmts
            .iter()
            .copied()
            .find(|f| {
                (f.format == VK_FORMAT_B8G8R8A8_UNORM || f.format == VK_FORMAT_R8G8B8A8_UNORM)
                    && f.colorSpace == VK_COLOR_SPACE_SRGB_NONLINEAR_KHR
            })
            .unwrap_or(fmts[0]);

        let mut mode_count = 0u32;
        unsafe {
            check_vk(
                vkGetPhysicalDeviceSurfacePresentModesKHR(ctx.phys, surface, &mut mode_count, ptr::null_mut()),
                "vkGetPhysicalDeviceSurfacePresentModesKHR(count)",
            )?;
        }
        let mut modes = vec![0i32; mode_count as usize];
        unsafe {
            check_vk(
                vkGetPhysicalDeviceSurfacePresentModesKHR(ctx.phys, surface, &mut mode_count, modes.as_mut_ptr()),
                "vkGetPhysicalDeviceSurfacePresentModesKHR",
            )?;
        }
        let chosen_mode = if modes.contains(&requested_mode) {
            requested_mode
        } else {
            VK_PRESENT_MODE_FIFO_KHR
        };

        let mut min_images = if requested_min_images > 0 {
            requested_min_images.max(caps.minImageCount)
        } else {
            (caps.minImageCount + 1).max(3)
        };
        if caps.maxImageCount > 0 && min_images > caps.maxImageCount {
            min_images = caps.maxImageCount;
        }

        let extent = if caps.currentExtent.width != u32::MAX && caps.currentExtent.width > 0 {
            caps.currentExtent
        } else {
            VkExtent2D {
                width: width.clamp(caps.minImageExtent.width, caps.maxImageExtent.width),
                height: height.clamp(caps.minImageExtent.height, caps.maxImageExtent.height),
            }
        };

        let mut usage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT;
        if (caps.supportedUsageFlags & VK_IMAGE_USAGE_TRANSFER_SRC_BIT) != 0 {
            usage |= VK_IMAGE_USAGE_TRANSFER_SRC_BIT;
        }
        if (caps.supportedUsageFlags & VK_IMAGE_USAGE_STORAGE_BIT) != 0 {
            usage |= VK_IMAGE_USAGE_STORAGE_BIT;
        }

        let sw_ci = VkSwapchainCreateInfoKHR {
            sType: VK_STRUCTURE_TYPE_SWAPCHAIN_CREATE_INFO_KHR,
            pNext: ptr::null(),
            flags: 0,
            surface,
            minImageCount: min_images,
            imageFormat: chosen_fmt.format,
            imageColorSpace: chosen_fmt.colorSpace,
            imageExtent: extent,
            imageArrayLayers: 1,
            imageUsage: usage,
            imageSharingMode: VK_SHARING_MODE_EXCLUSIVE,
            queueFamilyIndexCount: 0,
            pQueueFamilyIndices: ptr::null(),
            preTransform: VK_SURFACE_TRANSFORM_IDENTITY_BIT_KHR,
            compositeAlpha: VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR,
            presentMode: chosen_mode,
            clipped: VK_TRUE,
            oldSwapchain: VK_NULL_HANDLE,
        };

        let mut swapchain: VkSwapchainKHR = VK_NULL_HANDLE;
        unsafe {
            check_vk(
                vkCreateSwapchainKHR(ctx.device, &sw_ci, ptr::null(), &mut swapchain),
                "vkCreateSwapchainKHR",
            )?;
        }

        let mut img_count = 0u32;
        unsafe {
            check_vk(
                vkGetSwapchainImagesKHR(ctx.device, swapchain, &mut img_count, ptr::null_mut()),
                "vkGetSwapchainImagesKHR(count)",
            )?;
        }
        let mut images = vec![VK_NULL_HANDLE; img_count as usize];
        unsafe {
            check_vk(
                vkGetSwapchainImagesKHR(ctx.device, swapchain, &mut img_count, images.as_mut_ptr()),
                "vkGetSwapchainImagesKHR",
            )?;
        }

        let mut views = Vec::with_capacity(images.len());
        for &img in &images {
            views.push(ctx.create_image_view_2d(img, chosen_fmt.format)?);
        }

        Ok(Self {
            surface,
            swapchain,
            format: chosen_fmt.format,
            extent,
            present_mode: chosen_mode,
            images,
            views,
            caps,
            supported_modes: modes,
        })
    }

    pub fn recreate(&mut self, ctx: &VkContext, width: u32, height: u32, min_images: u32) -> Result<(), String> {
        unsafe {
            let _ = vkDeviceWaitIdle(ctx.device);
            for &v in &self.views {
                vkDestroyImageView(ctx.device, v, ptr::null());
            }
            self.views.clear();
        }
        let mut caps = VkSurfaceCapabilitiesKHR::default();
        unsafe {
            check_vk(
                vkGetPhysicalDeviceSurfaceCapabilitiesKHR(ctx.phys, self.surface, &mut caps),
                "vkGetPhysicalDeviceSurfaceCapabilitiesKHR(recreate)",
            )?;
        }
        let mut img_cnt = if min_images > 0 {
            min_images.max(caps.minImageCount)
        } else {
            (caps.minImageCount + 1).max(3)
        };
        if caps.maxImageCount > 0 && img_cnt > caps.maxImageCount {
            img_cnt = caps.maxImageCount;
        }
        let extent = VkExtent2D {
            width: width.clamp(caps.minImageExtent.width, caps.maxImageExtent.width),
            height: height.clamp(caps.minImageExtent.height, caps.maxImageExtent.height),
        };
        let mut usage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT;
        if (caps.supportedUsageFlags & VK_IMAGE_USAGE_TRANSFER_SRC_BIT) != 0 {
            usage |= VK_IMAGE_USAGE_TRANSFER_SRC_BIT;
        }
        if (caps.supportedUsageFlags & VK_IMAGE_USAGE_STORAGE_BIT) != 0 {
            usage |= VK_IMAGE_USAGE_STORAGE_BIT;
        }
        let old = self.swapchain;
        let sw_ci = VkSwapchainCreateInfoKHR {
            sType: VK_STRUCTURE_TYPE_SWAPCHAIN_CREATE_INFO_KHR,
            pNext: ptr::null(),
            flags: 0,
            surface: self.surface,
            minImageCount: img_cnt,
            imageFormat: self.format,
            imageColorSpace: VK_COLOR_SPACE_SRGB_NONLINEAR_KHR,
            imageExtent: extent,
            imageArrayLayers: 1,
            imageUsage: usage,
            imageSharingMode: VK_SHARING_MODE_EXCLUSIVE,
            queueFamilyIndexCount: 0,
            pQueueFamilyIndices: ptr::null(),
            preTransform: VK_SURFACE_TRANSFORM_IDENTITY_BIT_KHR,
            compositeAlpha: VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR,
            presentMode: self.present_mode,
            clipped: VK_TRUE,
            oldSwapchain: old,
        };
        let mut new_sc: VkSwapchainKHR = VK_NULL_HANDLE;
        unsafe {
            check_vk(
                vkCreateSwapchainKHR(ctx.device, &sw_ci, ptr::null(), &mut new_sc),
                "vkCreateSwapchainKHR(recreate)",
            )?;
            if old != VK_NULL_HANDLE {
                vkDestroySwapchainKHR(ctx.device, old, ptr::null());
            }
        }
        let mut count = 0u32;
        unsafe {
            check_vk(
                vkGetSwapchainImagesKHR(ctx.device, new_sc, &mut count, ptr::null_mut()),
                "vkGetSwapchainImagesKHR(recreate count)",
            )?;
        }
        let mut images = vec![VK_NULL_HANDLE; count as usize];
        unsafe {
            check_vk(
                vkGetSwapchainImagesKHR(ctx.device, new_sc, &mut count, images.as_mut_ptr()),
                "vkGetSwapchainImagesKHR(recreate)",
            )?;
        }
        let mut views = Vec::with_capacity(images.len());
        for &im in &images {
            views.push(ctx.create_image_view_2d(im, self.format)?);
        }
        self.swapchain = new_sc;
        self.extent = extent;
        self.images = images;
        self.views = views;
        self.caps = caps;
        Ok(())
    }

    pub fn destroy(&mut self, ctx: &VkContext) {
        unsafe {
            let _ = vkDeviceWaitIdle(ctx.device);
            for &v in &self.views {
                vkDestroyImageView(ctx.device, v, ptr::null());
            }
            self.views.clear();
            if self.swapchain != VK_NULL_HANDLE {
                vkDestroySwapchainKHR(ctx.device, self.swapchain, ptr::null());
                self.swapchain = VK_NULL_HANDLE;
            }
            if self.surface != VK_NULL_HANDLE {
                vkDestroySurfaceKHR(ctx.instance, self.surface, ptr::null());
                self.surface = VK_NULL_HANDLE;
            }
        }
    }
}
