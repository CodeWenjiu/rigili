use std::{
    ffi::CStr,
    sync::{Arc, Mutex, Weak},
};

use ash::{ext, khr, vk};

const SLOT_FORMAT: vk::Format = vk::Format::B8G8R8A8_UNORM;
const DRM_FORMAT_MOD_LINEAR: u64 = 0;

/// Process-wide shared Vulkan device used by both video and danmaku renderers.
///
/// Sharing a single `VkDevice` avoids duplicating Mesa/ANV's per-device GPU
/// state pools (~25-30 MiB VRAM per device) while keeping command recording
/// lock-free per thread and synchronizing only `vkQueueSubmit`.
pub struct SharedVkDevice {
    _entry: ash::Entry,
    pub instance: ash::Instance,
    pub physical_device: vk::PhysicalDevice,
    pub device: ash::Device,
    queue: Mutex<vk::Queue>,
    pub queue_family_index: u32,
    pub ext_memory_fd: khr::external_memory_fd::Device,
    pub ext_drm_modifier: Option<ext::image_drm_format_modifier::Device>,
    pub memory_properties: vk::PhysicalDeviceMemoryProperties,
    export_modifiers: Vec<u64>,
}

// SAFETY: Vulkan device handles are thread-safe when queue submissions are
// externally synchronized, which `queue: Mutex<vk::Queue>` enforces.
unsafe impl Send for SharedVkDevice {}
// SAFETY: all shared Vulkan calls are either internally synchronized by the
// driver or serialized through `queue: Mutex<vk::Queue>`.
unsafe impl Sync for SharedVkDevice {}

static SHARED_DEVICE: Mutex<Weak<SharedVkDevice>> = Mutex::new(Weak::new());

/// Returns the live shared Vulkan device, creating it on demand.
///
/// Once all renderers drop their `Arc`, the device and instance are destroyed
/// so all driver-side GPU memory returns to the OS.
pub fn shared_vk_device() -> Result<Arc<SharedVkDevice>, String> {
    let mut slot = SHARED_DEVICE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = slot.upgrade() {
        return Ok(existing);
    }
    let created = Arc::new(SharedVkDevice::create()?);
    *slot = Arc::downgrade(&created);
    Ok(created)
}

impl SharedVkDevice {
    fn create() -> Result<Self, String> {
        // SAFETY: dynamically loads system libvulkan.so.1.
        let entry = unsafe { ash::Entry::load() }
            .map_err(|error| format!("load Vulkan loader: {error}"))?;
        let app_info = vk::ApplicationInfo::default()
            .application_name(c"rigili-media")
            .api_version(vk::API_VERSION_1_1);
        let create_info = vk::InstanceCreateInfo::default().application_info(&app_info);
        // SAFETY: create_info points to valid stack structs.
        let instance = unsafe { entry.create_instance(&create_info, None) }
            .map_err(|error| format!("create Vulkan instance: {error}"))?;

        let selection = match select_device(&instance) {
            Ok(sel) => sel,
            Err(error) => {
                // SAFETY: instance has no child objects yet.
                unsafe { instance.destroy_instance(None) };
                return Err(error);
            }
        };

        let mut ext_names = vec![
            khr::external_memory_fd::NAME.as_ptr(),
            ext::external_memory_dma_buf::NAME.as_ptr(),
        ];
        if selection.has_drm_modifier {
            ext_names.push(khr::image_format_list::NAME.as_ptr());
            ext_names.push(ext::image_drm_format_modifier::NAME.as_ptr());
        }

        let priorities = [1.0f32];
        let queue_infos = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(selection.queue_family)
            .queue_priorities(&priorities)];
        let device_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queue_infos)
            .enabled_extension_names(&ext_names);

        // SAFETY: physical device and extension names were verified in select_device.
        let device = match unsafe { instance.create_device(selection.pdev, &device_info, None) } {
            Ok(dev) => dev,
            Err(error) => {
                // SAFETY: instance has no live device.
                unsafe { instance.destroy_instance(None) };
                return Err(format!("create Vulkan device: {error}"));
            }
        };

        // SAFETY: queue family and index 0 were created above.
        let queue = unsafe { device.get_device_queue(selection.queue_family, 0) };
        let ext_memory_fd = khr::external_memory_fd::Device::new(&instance, &device);
        let ext_drm_modifier = selection
            .has_drm_modifier
            .then(|| ext::image_drm_format_modifier::Device::new(&instance, &device));
        // SAFETY: pdev belongs to instance.
        let memory_properties =
            unsafe { instance.get_physical_device_memory_properties(selection.pdev) };

        Ok(Self {
            _entry: entry,
            instance,
            physical_device: selection.pdev,
            device,
            queue: Mutex::new(queue),
            queue_family_index: selection.queue_family,
            ext_memory_fd,
            ext_drm_modifier,
            memory_properties,
            export_modifiers: selection.export_modifiers,
        })
    }

    pub fn export_modifiers(&self) -> &[u64] {
        &self.export_modifiers
    }

    pub fn query_exportable_modifiers_for(&self, format: vk::Format) -> Vec<u64> {
        if self.ext_drm_modifier.is_none() {
            return Vec::new();
        }
        query_exportable_modifiers(&self.instance, self.physical_device, format)
    }

    pub fn pick_export_modifiers(&self, compositor_modifiers: &[u64]) -> Vec<u64> {
        if self.export_modifiers.is_empty() {
            return Vec::new();
        }
        if compositor_modifiers.is_empty() {
            return self.export_modifiers.clone();
        }
        let filtered: Vec<u64> = self
            .export_modifiers
            .iter()
            .copied()
            .filter(|modifier| compositor_modifiers.contains(modifier))
            .collect();
        if !filtered.is_empty() {
            filtered
        } else if self.export_modifiers.contains(&DRM_FORMAT_MOD_LINEAR) {
            vec![DRM_FORMAT_MOD_LINEAR]
        } else {
            self.export_modifiers.clone()
        }
    }

    pub fn run_one_shot(
        &self,
        cmd_buf: vk::CommandBuffer,
        fence: vk::Fence,
        record: impl FnOnce(&ash::Device, vk::CommandBuffer),
    ) -> Result<(), String> {
        // SAFETY: cmd_buf and fence belong exclusively to the calling thread.
        unsafe {
            self.device
                .reset_command_buffer(cmd_buf, vk::CommandBufferResetFlags::empty())
                .map_err(|error| format!("reset command buffer: {error}"))?;
            let begin = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            self.device
                .begin_command_buffer(cmd_buf, &begin)
                .map_err(|error| format!("begin command buffer: {error}"))?;
            record(&self.device, cmd_buf);
            self.device
                .end_command_buffer(cmd_buf)
                .map_err(|error| format!("end command buffer: {error}"))?;
            self.device
                .reset_fences(&[fence])
                .map_err(|error| format!("reset fence: {error}"))?;

            let cmd_bufs = [cmd_buf];
            let submit = [vk::SubmitInfo::default().command_buffers(&cmd_bufs)];
            {
                let queue = self
                    .queue
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                self.device
                    .queue_submit(*queue, &submit, fence)
                    .map_err(|error| format!("queue submit: {error}"))?;
            }
            self.device
                .wait_for_fences(&[fence], true, u64::MAX)
                .map_err(|error| format!("wait for fence: {error}"))?;
        }
        Ok(())
    }

    pub fn wait_queue_idle(&self) {
        let queue = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // SAFETY: queue access is externally synchronized by `self.queue`.
        unsafe {
            let _ = self.device.queue_wait_idle(*queue);
        }
    }
}

impl Drop for SharedVkDevice {
    fn drop(&mut self) {
        // SAFETY: all renderers holding child objects have already dropped.
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

struct DeviceSelection {
    pdev: vk::PhysicalDevice,
    queue_family: u32,
    has_drm_modifier: bool,
    export_modifiers: Vec<u64>,
}

fn select_device(instance: &ash::Instance) -> Result<DeviceSelection, String> {
    // SAFETY: instance is valid.
    let devices = unsafe { instance.enumerate_physical_devices() }
        .map_err(|error| format!("enumerate Vulkan devices: {error}"))?;
    let mut best: Option<(u8, DeviceSelection)> = None;

    for pdev in devices {
        // SAFETY: pdev belongs to instance.
        let props = unsafe { instance.get_physical_device_properties(pdev) };
        if props.api_version < vk::API_VERSION_1_1 {
            continue;
        }
        // SAFETY: pdev belongs to instance.
        let queues = unsafe { instance.get_physical_device_queue_family_properties(pdev) };
        let Some(queue_family) = queues
            .iter()
            .position(|q| q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            .map(|idx| idx as u32)
        else {
            continue;
        };
        // SAFETY: pdev belongs to instance.
        let Ok(exts) = (unsafe { instance.enumerate_device_extension_properties(pdev) }) else {
            continue;
        };
        let has_ext = |target: &CStr| {
            exts.iter().any(|ext| {
                // SAFETY: Vulkan guarantees NUL-terminated ASCII extension names.
                unsafe { CStr::from_ptr(ext.extension_name.as_ptr()) == target }
            })
        };
        if !has_ext(khr::external_memory_fd::NAME) || !has_ext(ext::external_memory_dma_buf::NAME) {
            continue;
        }
        let has_drm_modifier =
            has_ext(ext::image_drm_format_modifier::NAME) && has_ext(khr::image_format_list::NAME);
        let export_modifiers = if has_drm_modifier {
            query_exportable_modifiers(instance, pdev, SLOT_FORMAT)
        } else {
            Vec::new()
        };
        let priority = match props.device_type {
            vk::PhysicalDeviceType::INTEGRATED_GPU => 3,
            vk::PhysicalDeviceType::DISCRETE_GPU => 2,
            vk::PhysicalDeviceType::VIRTUAL_GPU => 1,
            _ => 0,
        };
        let candidate = DeviceSelection {
            pdev,
            queue_family,
            has_drm_modifier,
            export_modifiers,
        };
        if best.as_ref().is_none_or(|(score, _)| priority > *score) {
            best = Some((priority, candidate));
        }
    }

    best.map(|(_, sel)| sel)
        .ok_or_else(|| "no Vulkan device supporting DMA-BUF export".to_owned())
}

fn query_exportable_modifiers(
    instance: &ash::Instance,
    pdev: vk::PhysicalDevice,
    format: vk::Format,
) -> Vec<u64> {
    let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
    let mut format_props = vk::FormatProperties2::default().push_next(&mut list);
    // SAFETY: query count first.
    unsafe {
        instance.get_physical_device_format_properties2(pdev, format, &mut format_props);
    }
    let count = list.drm_format_modifier_count as usize;
    if count == 0 {
        return Vec::new();
    }
    let mut props = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
    let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
        .drm_format_modifier_properties(&mut props);
    let mut format_props = vk::FormatProperties2::default().push_next(&mut list);
    // SAFETY: props holds count elements.
    unsafe {
        instance.get_physical_device_format_properties2(pdev, format, &mut format_props);
    }

    let required =
        vk::FormatFeatureFlags::COLOR_ATTACHMENT | vk::FormatFeatureFlags::TRANSFER_DST;
    let mut out = Vec::new();
    for entry in &props {
        if entry.drm_format_modifier_plane_count != 1
            || !entry.drm_format_modifier_tiling_features.contains(required)
        {
            continue;
        }
        let mut drm_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
            .drm_format_modifier(entry.drm_format_modifier)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let mut ext_info = vk::PhysicalDeviceExternalImageFormatInfo::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let info = vk::PhysicalDeviceImageFormatInfo2::default()
            .format(format)
            .ty(vk::ImageType::TYPE_2D)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_DST)
            .push_next(&mut drm_info)
            .push_next(&mut ext_info);
        let mut ext_props = vk::ExternalImageFormatProperties::default();
        let mut img_props = vk::ImageFormatProperties2::default().push_next(&mut ext_props);
        // SAFETY: chained structs remain alive across the query.
        let ok = unsafe {
            instance
                .get_physical_device_image_format_properties2(pdev, &info, &mut img_props)
                .is_ok()
        };
        if ok
            && ext_props
                .external_memory_properties
                .external_memory_features
                .contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE)
        {
            out.push(entry.drm_format_modifier);
        }
    }
    out
}
