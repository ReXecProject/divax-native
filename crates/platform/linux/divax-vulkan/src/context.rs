//! One Vulkan instance, device and graphics queue for the process, made on first use. The
//! window's surface and the renderer both use it, from whichever thread they live on.

use ash::{ext, khr, vk};
use std::ffi::{CStr, c_char};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuVendor {
    Amd,
    Intel,
    Nvidia,
    /// Qualcomm Adreno (phones, handhelds; Turnip or the proprietary driver).
    Qualcomm,
    /// Arm Mali (phones, single-board computers).
    Arm,
    /// Imagination PowerVR (phones, handhelds).
    Imagination,
    Other,
}

impl GpuVendor {
    fn from_id(vendor_id: u32) -> Self {
        match vendor_id {
            0x1002 => Self::Amd,
            0x8086 => Self::Intel,
            0x10DE => Self::Nvidia,
            0x5143 => Self::Qualcomm,
            0x13B5 => Self::Arm,
            0x1010 => Self::Imagination,
            _ => Self::Other,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Amd => "AMD",
            Self::Intel => "Intel",
            Self::Nvidia => "NVIDIA",
            Self::Qualcomm => "Qualcomm (Adreno)",
            Self::Arm => "Arm (Mali)",
            Self::Imagination => "Imagination (PowerVR)",
            Self::Other => "Other",
        }
    }

    /// Tile-based phone GPUs: pipeline compilation is comparatively slow there (Mali and
    /// Adreno drivers especially), so background work is kept to fewer threads than a
    /// desktop GPU's host can afford.
    pub fn is_mobile(self) -> bool {
        matches!(self, Self::Qualcomm | Self::Arm | Self::Imagination)
    }
}

/// Whether the device exposes `VK_KHR_video_decode_h264` (set at device creation).
static VIDEO_DECODE: AtomicBool = AtomicBool::new(false);

/// Whether this device can decode H.264 through Vulkan video (`VK_KHR_video_decode_h264`).
pub fn video_decode_supported() -> bool {
    VIDEO_DECODE.load(Ordering::Relaxed)
}

pub struct Context {
    pub entry: ash::Entry,
    pub instance: ash::Instance,
    pub physical: vk::PhysicalDevice,
    pub device: ash::Device,
    pub queue_family: u32,
    /// Submissions go through this lock: a `VkQueue` is used by one thread at a time.
    pub queue: Mutex<vk::Queue>,
    pub surface: khr::surface::Instance,
    pub swapchain: khr::swapchain::Device,
    pub properties: vk::PhysicalDeviceProperties,
    pub memory: vk::PhysicalDeviceMemoryProperties,
    /// Detected GPU hardware vendor.
    pub vendor: GpuVendor,
    /// Running on a Steam Deck APU (VanGogh/Galileo) or under SteamOS Game Mode.
    #[allow(dead_code)]
    pub is_steam_deck: bool,
    /// Unified Memory Architecture (iGPU) or Resizable BAR (>= 512 MiB host-visible VRAM).
    pub rebar_or_uma: bool,
    /// Half-precision floating-point shader arithmetic supported.
    #[allow(dead_code)]
    pub float16: bool,
    /// BC1–3 textures can be sampled as they are.
    pub bc: bool,
    /// `VK_EXT_attachment_feedback_loop_layout`: a pass may sample the surface it draws to.
    pub feedback_loop: bool,
    pub name: String,
    /// `VK_KHR_present_wait` (with `present_id`): when a presented frame really reached the
    /// screen, for the frame pacer.
    pub present_wait: Option<khr::present_wait::Device>,
    /// `VK_EXT_external_memory_host`: the game's memory imported as GPU buffers (zero copy),
    /// and the alignment imports need.
    pub host_memory: Option<(ext::external_memory_host::Device, u64)>,
    /// DMA-BUF import with DRM format modifiers (`VK_EXT_external_memory_dma_buf`,
    /// `VK_EXT_image_drm_format_modifier`): hardware-decoded video sampled where the decoder
    /// left it.
    pub dma_buf: Option<khr::external_memory_fd::Device>,
    /// `VK_EXT_queue_family_foreign`: imported images are taken from (and given back to) the
    /// foreign queue family rather than the external one.
    pub foreign_queue: bool,
    /// Vulkan 1.3's dynamic rendering and dynamic depth/cull state. Without them (Vulkan 1.1 and
    /// 1.2 devices, most phones) the renderer uses render passes and bakes that state into its
    /// pipelines. `DIVAX_VULKAN_COMPAT=1` takes that path on any device.
    pub dynamic: bool,
    /// Timeline semaphores through `VK_KHR_timeline_semaphore`, on devices older than 1.2.
    timeline_khr: Option<khr::timeline_semaphore::Device>,
    /// Queue family that decodes video (`VK_KHR_video_decode_queue`), when the device has one.
    pub video_queue_family: Option<u32>,
    /// `VK_KHR_video_decode_h264` enabled on this device.
    pub video_decode: bool,
    /// The video queue, when its family differs from the graphics queue's.
    pub video_queue: Option<Mutex<vk::Queue>>,
}

// SAFETY: Vulkan handles may be used from any thread; the queue is behind a mutex, and the
// rest is only read after creation.
unsafe impl Send for Context {}
// SAFETY: as above.
unsafe impl Sync for Context {}

static CONTEXT: OnceLock<Result<Context, String>> = OnceLock::new();

/// The process's Vulkan context, made the first time it is asked for.
pub fn get() -> Result<&'static Context, String> {
    CONTEXT
        .get_or_init(|| {
            // SAFETY: creates Vulkan objects from loader-provided entry points; every pointer
            // passed lives across the call that takes it.
            unsafe { Context::new() }
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// The process's Vulkan context, made the first time it is asked for (see [`get`]).
pub fn shared() -> Result<&'static Context, String> {
    get()
}

/// The GPU's name, once the context exists.
pub fn adapter_name() -> Option<String> {
    get().ok().map(|c| c.name.clone())
}

impl Context {
    /// The queue video decode submits to (the graphics queue when video shares its family).
    pub fn video_queue_lock(&self) -> &Mutex<vk::Queue> {
        self.video_queue.as_ref().unwrap_or(&self.queue)
    }

    /// The family video decode submits to.
    pub fn video_family(&self) -> u32 {
        self.video_queue_family.unwrap_or(self.queue_family)
    }
}

/// Instance extensions for presenting to a window, those the loader has.
const SURFACE_EXTENSIONS: [&CStr; 7] = [
    vk::KHR_SURFACE_NAME,
    vk::KHR_XLIB_SURFACE_NAME,
    vk::KHR_XCB_SURFACE_NAME,
    vk::KHR_WAYLAND_SURFACE_NAME,
    vk::KHR_ANDROID_SURFACE_NAME,
    vk::KHR_WIN32_SURFACE_NAME,
    vk::EXT_METAL_SURFACE_NAME,
];

impl Context {
    /// Load the Vulkan loader. On macOS the app bundles its own loader and KosmicKrisp
    /// driver under `Contents/Frameworks` (see `scripts/bundle-macos.sh`); besides that,
    /// a Vulkan SDK or Homebrew loader is honoured. Everywhere else the system loader
    /// entry point is used.
    unsafe fn load_entry() -> Result<ash::Entry, String> {
        #[cfg(target_os = "macos")]
        {
            let exe_dir = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|p| p.to_path_buf()));
            let mut candidates: Vec<std::path::PathBuf> = Vec::new();
            if let Some(loader) = std::env::var_os("DIVAX_VULKAN_LOADER") {
                candidates.push(loader.into());
            }
            if let Some(dir) = &exe_dir {
                candidates.push(dir.join("../Frameworks/libvulkan.dylib"));
                candidates.push(dir.join("libvulkan.dylib"));
                candidates.push(dir.join("../Frameworks/libvulkan.1.dylib"));
            }
            if let Ok(sdk) = std::env::var("VULKAN_SDK") {
                candidates.push(std::path::PathBuf::from(sdk).join("lib/libvulkan.dylib"));
            }
            candidates.push("/opt/homebrew/lib/libvulkan.dylib".into());
            candidates.push("/usr/local/lib/libvulkan.dylib".into());

            let mut last_err = String::new();
            for candidate in candidates {
                if !candidate.is_file() {
                    continue;
                }
                // Point the loader at the bundled KosmicKrisp ICD when there is one and the
                // user has not chosen drivers themselves.
                if std::env::var_os("VK_ICD_FILENAMES").is_none()
                    && let Some(dir) = candidate.parent()
                {
                    for json in ["libkosmickrisp_icd.json", "moltenvk_icd.json"] {
                        let path = dir.join(json);
                        if path.is_file() {
                            // SAFETY: set once, before any Vulkan entry point is loaded.
                            unsafe { std::env::set_var("VK_ICD_FILENAMES", &path) };
                            break;
                        }
                    }
                }
                // SAFETY: `candidate` is a Vulkan loader library path.
                match unsafe { ash::Entry::load_from(candidate.as_os_str()) } {
                    Ok(entry) => return Ok(entry),
                    Err(e) => last_err = format!("{}: {e:?}", candidate.display()),
                }
            }
            if !last_err.is_empty() {
                return Err(format!("no Vulkan loader ({last_err})"));
            }
        }
        // SAFETY: loads the system Vulkan loader and its entry points.
        unsafe { ash::Entry::load() }.map_err(|e| format!("no Vulkan loader (libvulkan): {e}"))
    }

    unsafe fn new() -> Result<Self, String> {
        // SAFETY: loads the Vulkan loader and its entry points.
        let entry = unsafe { Self::load_entry() }?;
        let available: Vec<vk::ExtensionProperties> =
            unsafe { entry.enumerate_instance_extension_properties(None) }
                .map_err(|e| format!("Vulkan: {e}"))?;
        let has = |name: &CStr| {
            available
                .iter()
                .any(|e| e.extension_name_as_c_str().is_ok_and(|n| n == name))
        };
        let extensions: Vec<*const c_char> = SURFACE_EXTENSIONS
            .iter()
            .filter(|n| has(n))
            .map(|n| n.as_ptr())
            .collect();
        let validation = c"VK_LAYER_KHRONOS_validation";
        let layers: Vec<*const c_char> =
            if std::env::var_os("DIVAX_VULKAN_VALIDATION").is_some_and(|v| v != "0") {
                vec![validation.as_ptr()]
            } else {
                Vec::new()
            };
        // Vulkan 1.0 loaders refuse a newer version than their own; later ones take any.
        let loader = unsafe { entry.try_enumerate_instance_version() }
            .ok()
            .flatten()
            .unwrap_or(vk::API_VERSION_1_0);
        let app = vk::ApplicationInfo::default()
            .application_name(c"DivaX Native")
            .engine_name(c"DivaX")
            .api_version(loader.min(vk::API_VERSION_1_3));
        let instance = unsafe {
            entry.create_instance(
                &vk::InstanceCreateInfo::default()
                    .application_info(&app)
                    .enabled_extension_names(&extensions)
                    .enabled_layer_names(&layers),
                None,
            )
        }
        .map_err(|e| format!("cannot create a Vulkan instance: {e}"))?;

        // The device: discrete GPUs first, then integrated, then anything; Vulkan 1.1 and a
        // graphics queue required.
        let devices = unsafe { instance.enumerate_physical_devices() }
            .map_err(|e| format!("Vulkan: {e}"))?;
        let rank = |t: vk::PhysicalDeviceType| match t {
            vk::PhysicalDeviceType::DISCRETE_GPU => 0,
            vk::PhysicalDeviceType::INTEGRATED_GPU => 1,
            vk::PhysicalDeviceType::VIRTUAL_GPU => 2,
            _ => 3,
        };
        let wanted = std::env::var("DIVAX_GPU").ok();
        let mut candidates: Vec<(vk::PhysicalDevice, vk::PhysicalDeviceProperties, u32)> = devices
            .into_iter()
            .filter_map(|d| {
                let props = unsafe { instance.get_physical_device_properties(d) };
                if props.api_version < vk::API_VERSION_1_1 || loader < vk::API_VERSION_1_1 {
                    return None;
                }
                let family = unsafe { instance.get_physical_device_queue_family_properties(d) }
                    .iter()
                    .position(|q| q.queue_flags.contains(vk::QueueFlags::GRAPHICS))?;
                Some((d, props, family as u32))
            })
            .collect();
        candidates.sort_by_key(|(_, p, _)| rank(p.device_type));
        if let Some(w) = &wanted {
            // `DIVAX_GPU=<part of the name>` picks a device.
            let w = w.to_ascii_lowercase();
            candidates.sort_by_key(|(_, p, _)| {
                !p.device_name_as_c_str()
                    .map(|n| n.to_string_lossy().to_ascii_lowercase().contains(&w))
                    .unwrap_or(false)
            });
        }
        let Some(&(physical, properties, queue_family)) = candidates.first() else {
            unsafe { instance.destroy_instance(None) };
            return Err("no GPU with Vulkan 1.1".into());
        };
        let name = properties
            .device_name_as_c_str()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();

        let has_extension = {
            let available = unsafe { instance.enumerate_device_extension_properties(physical) }
                .unwrap_or_default();
            move |name: &CStr| {
                available
                    .iter()
                    .any(|e| e.extension_name_as_c_str().is_ok_and(|n| n == name))
            }
        };
        // What the device runs, at most what the instance asked for.
        let version = properties.api_version.min(loader).min(vk::API_VERSION_1_3);
        let (v12, v13) = (version >= vk::API_VERSION_1_2, version >= vk::API_VERSION_1_3);
        let timeline_ext = !v12 && has_extension(vk::KHR_TIMELINE_SEMAPHORE_NAME);
        let mut f13 = vk::PhysicalDeviceVulkan13Features::default();
        let mut f12 = vk::PhysicalDeviceVulkan12Features::default();
        let mut f_timeline = vk::PhysicalDeviceTimelineSemaphoreFeatures::default();
        let mut present_id = vk::PhysicalDevicePresentIdFeaturesKHR::default();
        let mut present_wait = vk::PhysicalDevicePresentWaitFeaturesKHR::default();
        let mut f_f16 = vk::PhysicalDeviceShaderFloat16Int8Features::default();
        let mut f_16bit = vk::PhysicalDevice16BitStorageFeatures::default();
        let mut f_feedback = vk::PhysicalDeviceAttachmentFeedbackLoopLayoutFeaturesEXT::default();
        let video_exts = has_extension(vk::KHR_VIDEO_QUEUE_NAME)
            && has_extension(vk::KHR_VIDEO_DECODE_QUEUE_NAME)
            && has_extension(vk::KHR_VIDEO_DECODE_H264_NAME);
        let feedback_ext = has_extension(vk::EXT_ATTACHMENT_FEEDBACK_LOOP_LAYOUT_NAME);
        // Only structures the device knows go in the chain.
        let mut features = vk::PhysicalDeviceFeatures2::default();
        if v13 {
            features = features.push_next(&mut f13);
        }
        if v12 {
            features = features.push_next(&mut f12);
        } else if timeline_ext {
            features = features.push_next(&mut f_timeline);
        }
        if has_extension(vk::KHR_PRESENT_ID_NAME) && has_extension(vk::KHR_PRESENT_WAIT_NAME) {
            features = features.push_next(&mut present_id).push_next(&mut present_wait);
        }
        let f16_ext = has_extension(vk::KHR_SHADER_FLOAT16_INT8_NAME);
        if f16_ext && !v12 {
            features = features.push_next(&mut f_f16);
        }
        if version >= vk::API_VERSION_1_1 {
            features = features.push_next(&mut f_16bit);
        }
        if feedback_ext {
            features = features.push_next(&mut f_feedback);
        }
        unsafe { instance.get_physical_device_features2(physical, &mut features) };
        let base = features.features;
        let float16 = if v12 { f12.shader_float16 != 0 } else { f_f16.shader_float16 != 0 };
        eprintln!(
            "[vulkan] {name}: half-precision arithmetic {}, 16-bit inputs and outputs {}",
            if float16 { "yes" } else { "no" },
            if f_16bit.storage_input_output16 != 0 { "yes" } else { "no" }
        );
        // VK_QUEUE_VIDEO_DECODE_BIT_KHR (0x400): not in ash's core QueueFlags.
        let video_family = unsafe { instance.get_physical_device_queue_family_properties(physical) }
            .iter()
            .position(|p| p.queue_flags.contains(vk::QueueFlags::from_raw(0x0000_0400)))
            .map(|i| i as u32);
        let video_decode = video_exts && video_family.is_some(); // ash 0.38 has no VkPhysicalDeviceVideoDecodeH264FeaturesEXT; the decoder probes capabilities first.
        VIDEO_DECODE.store(video_decode, Ordering::Relaxed);
        eprintln!(
            "[vulkan] VK_KHR_video_decode_h264: {}{}",
            if video_decode { "supported" } else { "absent" },
            video_family.map_or(String::new(), |f| format!(" (queue family {f})"))
        );
        let timeline = if v12 {
            f12.timeline_semaphore != 0
        } else {
            f_timeline.timeline_semaphore != 0
        };
        let timing = has_extension(vk::KHR_PRESENT_ID_NAME)
            && has_extension(vk::KHR_PRESENT_WAIT_NAME)
            && present_id.present_id != 0
            && present_wait.present_wait != 0
            && std::env::var_os("DIVAX_PRESENT_WAIT").is_none_or(|v| v != "0");
        let host = has_extension(vk::EXT_EXTERNAL_MEMORY_HOST_NAME);
        let format_list = v12 || has_extension(vk::KHR_IMAGE_FORMAT_LIST_NAME);
        let dma_buf = cfg!(target_os = "linux")
            && format_list
            && has_extension(vk::KHR_EXTERNAL_MEMORY_FD_NAME)
            && has_extension(vk::EXT_EXTERNAL_MEMORY_DMA_BUF_NAME)
            && has_extension(vk::EXT_IMAGE_DRM_FORMAT_MODIFIER_NAME);
        let foreign_queue = dma_buf && has_extension(vk::EXT_QUEUE_FAMILY_FOREIGN_NAME);
        let host_alignment = if host {
            let mut host_props = vk::PhysicalDeviceExternalMemoryHostPropertiesEXT::default();
            let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut host_props);
            unsafe { instance.get_physical_device_properties2(physical, &mut props) };
            host_props.min_imported_host_pointer_alignment.max(4096)
        } else {
            0
        };
        if !timeline {
            unsafe { instance.destroy_instance(None) };
            return Err(format!("{name}: no timeline semaphores"));
        }
        let dynamic = v13
            && f13.dynamic_rendering != 0
            && std::env::var_os("DIVAX_VULKAN_COMPAT").is_none_or(|v| v == "0");
        let bc = base.texture_compression_bc != 0;
        // Sampling the surface a pass draws to (GXM effects that read the frame they build).
        let feedback_loop = feedback_ext && f_feedback.attachment_feedback_loop_layout != 0;
        let enabled = vk::PhysicalDeviceFeatures::default()
            .texture_compression_bc(bc)
            .sampler_anisotropy(base.sampler_anisotropy != 0)
            .robust_buffer_access(base.robust_buffer_access != 0 && robust_access())
            .shader_storage_image_write_without_format(false);
        let mut enable13 = vk::PhysicalDeviceVulkan13Features::default()
            .dynamic_rendering(true)
            .synchronization2(f13.synchronization2 != 0)
            .maintenance4(f13.maintenance4 != 0)
            .shader_demote_to_helper_invocation(f13.shader_demote_to_helper_invocation != 0);
        // Timeline semaphores (core since 1.2, an extension before): the renderer learns from one
        // when each frame is done, the moment it is. Also enable native FP16 arithmetic when the
        // device supports it so RelaxedPrecision fragment shaders use 16-bit ALU lanes across
        // Intel, AMD, NVIDIA, Apple Silicon (KosmicKrisp), Adreno, and Mali.
        let mut enable12 = vk::PhysicalDeviceVulkan12Features::default()
            .timeline_semaphore(true)
            .shader_float16(float16);
        let mut enable_f16 =
            vk::PhysicalDeviceShaderFloat16Int8Features::default().shader_float16(float16);
        let mut enable_timeline =
            vk::PhysicalDeviceTimelineSemaphoreFeatures::default().timeline_semaphore(true);
        let priorities = [1.0f32];
        let mut queues = vec![vk::DeviceQueueCreateInfo::default()
            .queue_family_index(queue_family)
            .queue_priorities(&priorities)];
        if video_decode
            && let Some(vf) = video_family
            && vf != queue_family
        {
            queues.push(
                vk::DeviceQueueCreateInfo::default()
                    .queue_family_index(vf)
                    .queue_priorities(&priorities),
            );
        }
        let mut device_extensions = vec![vk::KHR_SWAPCHAIN_NAME.as_ptr()];
        if timing {
            device_extensions.push(vk::KHR_PRESENT_ID_NAME.as_ptr());
            device_extensions.push(vk::KHR_PRESENT_WAIT_NAME.as_ptr());
        }
        if host {
            device_extensions.push(vk::EXT_EXTERNAL_MEMORY_HOST_NAME.as_ptr());
        }
        if timeline_ext {
            device_extensions.push(vk::KHR_TIMELINE_SEMAPHORE_NAME.as_ptr());
        }
        if !v12 && f16_ext && float16 {
            device_extensions.push(vk::KHR_SHADER_FLOAT16_INT8_NAME.as_ptr());
        }
        if dma_buf {
            device_extensions.push(vk::KHR_EXTERNAL_MEMORY_FD_NAME.as_ptr());
            device_extensions.push(vk::EXT_EXTERNAL_MEMORY_DMA_BUF_NAME.as_ptr());
            device_extensions.push(vk::EXT_IMAGE_DRM_FORMAT_MODIFIER_NAME.as_ptr());
            if !v12 {
                device_extensions.push(vk::KHR_IMAGE_FORMAT_LIST_NAME.as_ptr());
            }
            if foreign_queue {
                device_extensions.push(vk::EXT_QUEUE_FAMILY_FOREIGN_NAME.as_ptr());
            }
        }
        if feedback_loop {
            device_extensions.push(vk::EXT_ATTACHMENT_FEEDBACK_LOOP_LAYOUT_NAME.as_ptr());
        }
        if video_decode {
            device_extensions.push(vk::KHR_VIDEO_QUEUE_NAME.as_ptr());
            device_extensions.push(vk::KHR_VIDEO_DECODE_QUEUE_NAME.as_ptr());
            device_extensions.push(vk::KHR_VIDEO_DECODE_H264_NAME.as_ptr());
            if !v13 && has_extension(vk::KHR_SYNCHRONIZATION2_NAME) {
                device_extensions.push(vk::KHR_SYNCHRONIZATION2_NAME.as_ptr());
            }
        }
        let mut enable_id = vk::PhysicalDevicePresentIdFeaturesKHR::default().present_id(true);
        let mut enable_wait =
            vk::PhysicalDevicePresentWaitFeaturesKHR::default().present_wait(true);
        let mut enable_feedback = vk::PhysicalDeviceAttachmentFeedbackLoopLayoutFeaturesEXT::default()
            .attachment_feedback_loop_layout(true);
        let mut info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queues)
            .enabled_extension_names(&device_extensions)
            .enabled_features(&enabled);
        if dynamic {
            info = info.push_next(&mut enable13);
        }
        if v12 {
            info = info.push_next(&mut enable12);
        } else {
            info = info.push_next(&mut enable_timeline);
            if f16_ext && float16 {
                info = info.push_next(&mut enable_f16);
            }
        }
        if timing {
            info = info.push_next(&mut enable_id).push_next(&mut enable_wait);
        }
        if feedback_loop {
            info = info.push_next(&mut enable_feedback);
        }
        let device = unsafe { instance.create_device(physical, &info, None) }
        .map_err(|e| format!("cannot open {name} with Vulkan: {e}"))?;
        let queue = unsafe { device.get_device_queue(queue_family, 0) };
        let video_queue = if video_decode {
            match video_family {
                Some(vf) if vf != queue_family => {
                    Some(Mutex::new(unsafe { device.get_device_queue(vf, 0) }))
                }
                _ => None,
            }
        } else {
            None
        };
        let memory = unsafe { instance.get_physical_device_memory_properties(physical) };
        let vendor = GpuVendor::from_id(properties.vendor_id);
        // Only Intel Gen9+ benefits from relaxing arbitrary fragment math to FP16; on Apple
        // Silicon (KosmicKrisp), global FP16 fragment math introduces HDR sparkle/noise across
        // all three titles.
        let intel_fp16 = vendor == GpuVendor::Intel && float16;
        if intel_fp16 {
            crate::shader::set_default_half_math(true);
        }
        let low_bw_gpu = vendor.is_mobile()
            || cfg!(target_os = "android")
            || (vendor == GpuVendor::Intel
                && properties.device_type == vk::PhysicalDeviceType::INTEGRATED_GPU);
        divax_engine::wgsl::set_default_fxaa(!low_bw_gpu);
        let lower_name = name.to_ascii_lowercase();
        let is_steam_deck = vendor == GpuVendor::Amd
            && (matches!(properties.device_id, 0x163F | 0x1435)
                || lower_name.contains("vangogh")
                || lower_name.contains("steam deck")
                || std::env::var_os("SteamDeck").is_some_and(|v| v == "1"));
        let rebar_or_uma = properties.device_type == vk::PhysicalDeviceType::INTEGRATED_GPU
            || memory.memory_types[..memory.memory_type_count as usize]
                .iter()
                .any(|ty| {
                    let needed = vk::MemoryPropertyFlags::DEVICE_LOCAL
                        | vk::MemoryPropertyFlags::HOST_VISIBLE;
                    ty.property_flags.contains(needed)
                        && memory.memory_heaps[ty.heap_index as usize].size >= (512 << 20)
                });
        let present_wait = timing.then(|| khr::present_wait::Device::new(&instance, &device));
        let timeline_khr =
            timeline_ext.then(|| khr::timeline_semaphore::Device::new(&instance, &device));
        eprintln!(
            "[vulkan] {name}: {} · Vulkan {}.{}{}{}{}{}",
            vendor.label(),
            vk::api_version_major(version),
            vk::api_version_minor(version),
            if rebar_or_uma { " · UMA/ReBAR" } else { "" },
            if intel_fp16 { " · FP16 EU" } else { "" },
            if is_steam_deck { " · Steam Deck" } else { "" },
            if dynamic {
                ""
            } else {
                ", render passes (no dynamic rendering)"
            }
        );
        let dma_buf = dma_buf.then(|| khr::external_memory_fd::Device::new(&instance, &device));
        let host_memory = host.then(|| {
            (
                ext::external_memory_host::Device::new(&instance, &device),
                host_alignment,
            )
        });
        Ok(Self {
            surface: khr::surface::Instance::new(&entry, &instance),
            swapchain: khr::swapchain::Device::new(&instance, &device),
            entry,
            instance,
            physical,
            device,
            queue_family,
            queue: Mutex::new(queue),
            properties,
            memory,
            vendor,
            is_steam_deck,
            rebar_or_uma,
            float16,
            bc,
            feedback_loop,
            name,
            present_wait,
            host_memory,
            dma_buf,
            foreign_queue,
            dynamic,
            timeline_khr,
            video_queue_family: video_family,
            video_decode,
            video_queue,
        })
    }

    /// `vkWaitSemaphores`, core or from `VK_KHR_timeline_semaphore`.
    pub fn wait_semaphores(&self, info: &vk::SemaphoreWaitInfo, timeout: u64) -> ash::prelude::VkResult<()> {
        // SAFETY: the caller's semaphores belong to this device.
        unsafe {
            match &self.timeline_khr {
                Some(t) => t.wait_semaphores(info, timeout),
                None => self.device.wait_semaphores(info, timeout),
            }
        }
    }

    /// A memory type allowed by `bits` with `flags`.
    pub fn memory_type(&self, bits: u32, flags: vk::MemoryPropertyFlags) -> Option<u32> {
        (0..self.memory.memory_type_count).find(|&i| {
            bits >> i & 1 != 0
                && self.memory.memory_types[i as usize]
                    .property_flags
                    .contains(flags)
        })
    }

    /// A memory type allowed by `bits` that has `required` flags and none of `excluded`.
    pub fn memory_type_without(
        &self,
        bits: u32,
        required: vk::MemoryPropertyFlags,
        excluded: vk::MemoryPropertyFlags,
    ) -> Option<u32> {
        (0..self.memory.memory_type_count).find(|&i| {
            let flags = self.memory.memory_types[i as usize].property_flags;
            bits >> i & 1 != 0 && flags.contains(required) && !flags.intersects(excluded)
        })
    }

    /// Submit to the queue.
    pub fn submit(&self, submits: &[vk::SubmitInfo], fence: vk::Fence) -> Result<(), String> {
        let queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: the queue is used by this thread alone while the lock is held.
        unsafe { self.device.queue_submit(*queue, submits, fence) }
            .map_err(|e| format!("Vulkan submit: {e}"))
    }
}

/// Whether the driver bounds-checks every buffer read (`robustBufferAccess`). The translated
/// shaders check their own reads of the game's memory; the driver's checks cost phone GPUs most
/// of a frame (Mali-G72: the 3D scene took ten times as long, uniforms no longer preloaded), so
/// Android goes without them. `DIVAX_VULKAN_ROBUST=1` or `0` decides.
fn robust_access() -> bool {
    std::env::var_os("DIVAX_VULKAN_ROBUST").is_some_and(|v| v != "0")
}
