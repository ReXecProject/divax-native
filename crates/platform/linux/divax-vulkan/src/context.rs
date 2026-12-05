//! One Vulkan instance, device and graphics queue for the process, made on first use. The
//! window's surface and the renderer both use it, from whichever thread they live on.

use ash::{ext, khr, vk};
use std::ffi::{CStr, c_char};
use std::sync::{Mutex, OnceLock};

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
    /// BC1–3 textures can be sampled as they are.
    pub bc: bool,
    pub name: String,
    /// `VK_KHR_present_wait` (with `present_id`): when a presented frame really reached the
    /// screen, for the frame pacer.
    pub present_wait: Option<khr::present_wait::Device>,
    /// `VK_EXT_external_memory_host`: the game's memory imported as GPU buffers (zero copy),
    /// and the alignment imports need.
    pub host_memory: Option<(ext::external_memory_host::Device, u64)>,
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

/// Instance extensions for presenting to a window, those the loader has.
const SURFACE_EXTENSIONS: [&CStr; 4] = [
    vk::KHR_SURFACE_NAME,
    vk::KHR_XLIB_SURFACE_NAME,
    vk::KHR_XCB_SURFACE_NAME,
    vk::KHR_WAYLAND_SURFACE_NAME,
];

impl Context {
    unsafe fn new() -> Result<Self, String> {
        // SAFETY: loads libvulkan.so.1 (the system's loader) and its entry points.
        let entry = unsafe { ash::Entry::load() }
            .map_err(|e| format!("no Vulkan loader (libvulkan.so.1): {e}"))?;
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
        let app = vk::ApplicationInfo::default()
            .application_name(c"DivaX Native")
            .engine_name(c"DivaX")
            .api_version(vk::API_VERSION_1_3);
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

        // The device: discrete GPUs first, then integrated, then anything; Vulkan 1.3 and a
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
                if props.api_version < vk::API_VERSION_1_3 {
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
            return Err("no GPU with Vulkan 1.3".into());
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
        let mut v13 = vk::PhysicalDeviceVulkan13Features::default();
        let mut present_id = vk::PhysicalDevicePresentIdFeaturesKHR::default();
        let mut present_wait = vk::PhysicalDevicePresentWaitFeaturesKHR::default();
        let mut features = vk::PhysicalDeviceFeatures2::default()
            .push_next(&mut v13)
            .push_next(&mut present_id)
            .push_next(&mut present_wait);
        unsafe { instance.get_physical_device_features2(physical, &mut features) };
        let base = features.features;
        let timing = has_extension(vk::KHR_PRESENT_ID_NAME)
            && has_extension(vk::KHR_PRESENT_WAIT_NAME)
            && present_id.present_id != 0
            && present_wait.present_wait != 0
            && std::env::var_os("DIVAX_PRESENT_WAIT").is_none_or(|v| v != "0");
        let host = has_extension(vk::EXT_EXTERNAL_MEMORY_HOST_NAME);
        let host_alignment = if host {
            let mut host_props = vk::PhysicalDeviceExternalMemoryHostPropertiesEXT::default();
            let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut host_props);
            unsafe { instance.get_physical_device_properties2(physical, &mut props) };
            host_props.min_imported_host_pointer_alignment.max(4096)
        } else {
            0
        };
        if v13.dynamic_rendering == 0 {
            unsafe { instance.destroy_instance(None) };
            return Err(format!("{name}: no dynamic rendering"));
        }
        let bc = base.texture_compression_bc != 0;
        let enabled = vk::PhysicalDeviceFeatures::default()
            .texture_compression_bc(bc)
            .robust_buffer_access(base.robust_buffer_access != 0)
            .shader_storage_image_write_without_format(false);
        let mut enable13 = vk::PhysicalDeviceVulkan13Features::default().dynamic_rendering(true);
        // Timeline semaphores (core since 1.2): the renderer learns from one when each frame is
        // done, the moment it is.
        let mut enable12 = vk::PhysicalDeviceVulkan12Features::default().timeline_semaphore(true);
        let priorities = [1.0f32];
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(queue_family)
            .queue_priorities(&priorities)];
        let mut device_extensions = vec![vk::KHR_SWAPCHAIN_NAME.as_ptr()];
        if timing {
            device_extensions.push(vk::KHR_PRESENT_ID_NAME.as_ptr());
            device_extensions.push(vk::KHR_PRESENT_WAIT_NAME.as_ptr());
        }
        if host {
            device_extensions.push(vk::EXT_EXTERNAL_MEMORY_HOST_NAME.as_ptr());
        }
        let mut enable_id = vk::PhysicalDevicePresentIdFeaturesKHR::default().present_id(true);
        let mut enable_wait =
            vk::PhysicalDevicePresentWaitFeaturesKHR::default().present_wait(true);
        let mut info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queues)
            .enabled_extension_names(&device_extensions)
            .enabled_features(&enabled)
            .push_next(&mut enable13)
            .push_next(&mut enable12);
        if timing {
            info = info.push_next(&mut enable_id).push_next(&mut enable_wait);
        }
        let device = unsafe { instance.create_device(physical, &info, None) }
        .map_err(|e| format!("cannot open {name} with Vulkan: {e}"))?;
        let queue = unsafe { device.get_device_queue(queue_family, 0) };
        let memory = unsafe { instance.get_physical_device_memory_properties(physical) };
        let present_wait = timing.then(|| khr::present_wait::Device::new(&instance, &device));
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
            bc,
            name,
            present_wait,
            host_memory,
        })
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

    /// Submit to the queue.
    pub fn submit(&self, submits: &[vk::SubmitInfo], fence: vk::Fence) -> Result<(), String> {
        let queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: the queue is used by this thread alone while the lock is held.
        unsafe { self.device.queue_submit(*queue, submits, fence) }
            .map_err(|e| format!("Vulkan submit: {e}"))
    }

    /// The minimum alignment of a storage buffer binding's offset.
    pub fn storage_alignment(&self) -> u64 {
        self.properties
            .limits
            .min_storage_buffer_offset_alignment
            .max(4)
    }
}
