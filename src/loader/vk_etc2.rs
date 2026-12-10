use super::etc2::{self, Etc2Format};

mod gpu;
use ash::vk;
use ash::vk::Handle;
use std::collections::HashMap;
use std::ffi::{c_void, CStr};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

pub(crate) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let on = std::env::var_os("ECLIPSE_ETC2_EMULATION").is_none_or(|v| v != "0");
        tracing::info!(on, "vk-etc2: ETC2 texture emulation");
        on
    })
}

static HOST_GET_FEATURES: AtomicU64 = AtomicU64::new(0);
static HOST_GET_FORMAT_PROPERTIES: AtomicU64 = AtomicU64::new(0);
static HOST_GET_IMAGE_FORMAT_PROPERTIES: AtomicU64 = AtomicU64::new(0);
static HOST_CREATE_IMAGE: AtomicU64 = AtomicU64::new(0);
static HOST_DESTROY_IMAGE: AtomicU64 = AtomicU64::new(0);
static HOST_CREATE_IMAGE_VIEW: AtomicU64 = AtomicU64::new(0);
static HOST_BIND_BUFFER_MEMORY: AtomicU64 = AtomicU64::new(0);
static HOST_DESTROY_BUFFER: AtomicU64 = AtomicU64::new(0);
static HOST_MAP_MEMORY: AtomicU64 = AtomicU64::new(0);
static HOST_UNMAP_MEMORY: AtomicU64 = AtomicU64::new(0);
static HOST_FREE_MEMORY: AtomicU64 = AtomicU64::new(0);
static HOST_CMD_COPY_BUFFER_TO_IMAGE: AtomicU64 = AtomicU64::new(0);
static HOST_CREATE_COMMAND_POOL: AtomicU64 = AtomicU64::new(0);
static HOST_DESTROY_COMMAND_POOL: AtomicU64 = AtomicU64::new(0);
static HOST_RESET_COMMAND_POOL: AtomicU64 = AtomicU64::new(0);
static HOST_ALLOCATE_COMMAND_BUFFERS: AtomicU64 = AtomicU64::new(0);
static HOST_FREE_COMMAND_BUFFERS: AtomicU64 = AtomicU64::new(0);
static HOST_BEGIN_COMMAND_BUFFER: AtomicU64 = AtomicU64::new(0);
static HOST_END_COMMAND_BUFFER: AtomicU64 = AtomicU64::new(0);
static HOST_RESET_COMMAND_BUFFER: AtomicU64 = AtomicU64::new(0);
static HOST_QUEUE_SUBMIT: AtomicU64 = AtomicU64::new(0);
static HOST_QUEUE_SUBMIT2: AtomicU64 = AtomicU64::new(0);
static HOST_QUEUE_SUBMIT2_KHR: AtomicU64 = AtomicU64::new(0);

const SLAB_BYTES: u64 = 16 * 1024 * 1024;
const PREPARED_TEXEL_SLABS: usize = 4;
const IDLE_SLAB_KEEP_BYTES: u64 = 256 * 1024 * 1024;
const REGION_ALIGN_BYTES: u64 = 64;
const MAX_DECODE_THREADS: usize = 4;
const BLOCKS_PER_DECODE_TASK: usize = 4096;
const BYTES_PER_MIB: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SlabSpace {
    capacity: u64,
    used: u64,
    regions: usize,
}

impl SlabSpace {
    fn next_offset(self) -> u64 {
        match self.regions {
            0 => 0,
            _ => self.used.next_multiple_of(REGION_ALIGN_BYTES),
        }
    }

    fn has_room(self, len: u64) -> bool {
        self.next_offset()
            .checked_add(len)
            .is_some_and(|end| end <= self.capacity)
    }

    fn is_idle(self) -> bool {
        self.regions == 0
    }

    fn reserve(&mut self, len: u64) -> Option<u64> {
        if !self.has_room(len) {
            return None;
        }
        let offset = self.next_offset();
        self.used = offset + len;
        self.regions += 1;
        Some(offset)
    }

    fn release(&mut self) {
        self.regions = self
            .regions
            .checked_sub(1)
            .expect("a released staging region was reserved");
    }
}

fn slab_with_room(spaces: impl Iterator<Item = SlabSpace>, len: u64) -> Option<usize> {
    let mut smallest_idle: Option<(usize, u64)> = None;
    for (index, space) in spaces.enumerate() {
        if !space.has_room(len) {
            continue;
        }
        if !space.is_idle() {
            return Some(index);
        }
        if smallest_idle.is_none_or(|(_, capacity)| space.capacity < capacity) {
            smallest_idle = Some((index, space.capacity));
        }
    }
    smallest_idle.map(|(index, _)| index)
}

fn surplus_idle_slab(
    spaces: impl Iterator<Item = SlabSpace> + Clone,
    keep_idle_bytes: u64,
) -> Option<usize> {
    let idle = spaces
        .clone()
        .enumerate()
        .filter(|(_, space)| space.is_idle());
    let idle_bytes: u64 = idle.clone().map(|(_, space)| space.capacity).sum();
    if idle_bytes <= keep_idle_bytes {
        return None;
    }
    idle.max_by_key(|(_, space)| space.capacity)
        .map(|(index, _)| index)
}

struct Slab {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    mapped: Option<usize>,
    space: SlabSpace,
}

#[derive(Clone, Copy, Debug)]
struct Staged {
    slab: vk::Buffer,
    offset: u64,
    mapped: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Placement {
    Mapped,
    Device,
}

struct SlabPool {
    slabs: Vec<Slab>,
    placement: Placement,
    usage: vk::BufferUsageFlags,
    keep_idle_bytes: u64,
    added: u64,
}

impl SlabPool {
    fn new(placement: Placement, usage: vk::BufferUsageFlags, keep_idle_bytes: u64) -> Self {
        Self {
            slabs: Vec::new(),
            placement,
            usage,
            keep_idle_bytes,
            added: 0,
        }
    }

    unsafe fn prepare(
        &mut self,
        device: &ash::Device,
        memory: &vk::PhysicalDeviceMemoryProperties,
        slabs: usize,
    ) {
        for _ in 0..slabs {
            match unsafe { allocate_slab(device, memory, SLAB_BYTES, self.placement, self.usage) } {
                Some(slab) => self.slabs.push(slab),
                None => break,
            }
        }
    }

    unsafe fn stage(
        &mut self,
        device: &ash::Device,
        memory: &vk::PhysicalDeviceMemoryProperties,
        len: u64,
    ) -> Option<Staged> {
        let index = match slab_with_room(self.slabs.iter().map(|slab| slab.space), len) {
            Some(index) => index,
            None => {
                let capacity = len.next_power_of_two().max(SLAB_BYTES);
                let slab =
                    unsafe { allocate_slab(device, memory, capacity, self.placement, self.usage)? };
                self.slabs.push(slab);
                self.added += 1;
                self.slabs.len() - 1
            }
        };
        let slab = &mut self.slabs[index];
        let offset = slab.space.reserve(len)?;
        Some(Staged {
            slab: slab.buffer,
            offset,
            mapped: slab.mapped.map(|base| base + offset as usize),
        })
    }

    unsafe fn release(&mut self, device: &ash::Device, buffer: vk::Buffer) -> Vec<vk::Buffer> {
        if let Some(slab) = self.slabs.iter_mut().find(|slab| slab.buffer == buffer) {
            slab.space.release();
        }
        let mut freed = Vec::new();
        while let Some(surplus) = surplus_idle_slab(
            self.slabs.iter().map(|slab| slab.space),
            self.keep_idle_bytes,
        ) {
            let slab = self.slabs.swap_remove(surplus);
            unsafe { free_slab(device, &slab) };
            freed.push(slab.buffer);
        }
        freed
    }

    fn capacity(&self) -> u64 {
        self.slabs.iter().map(|slab| slab.space.capacity).sum()
    }

    unsafe fn destroy(&mut self, device: &ash::Device) {
        for slab in self.slabs.drain(..) {
            unsafe { free_slab(device, &slab) };
        }
    }
}

#[derive(Default)]
struct UploadTotals {
    calls: u64,
    texel_bytes: u64,
    time: Duration,
    longest: Duration,
    gpu_regions: u64,
}

impl UploadTotals {
    fn record(&mut self, texel_bytes: u64, elapsed: Duration) {
        self.calls += 1;
        self.texel_bytes += texel_bytes;
        self.time += elapsed;
        self.longest = self.longest.max(elapsed);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CommandBufferOrigin {
    pool: u64,
    primary: bool,
}

#[derive(Default)]
struct Tracking {
    images: HashMap<u64, Etc2Format>,
    buffer_memory: HashMap<u64, (u64, u64)>,
    mappings: HashMap<u64, (usize, u64)>,
    decoded: HashMap<u64, Vec<Release>>,
    command_pools: HashMap<u64, u32>,
    command_buffers: HashMap<u64, CommandBufferOrigin>,
}

impl Tracking {
    fn recording(&self, command_buffer: vk::CommandBuffer) -> Option<gpu::Recording> {
        let origin = self.command_buffers.get(&command_buffer.as_raw())?;
        if !origin.primary {
            return None;
        }
        Some(gpu::Recording {
            command_buffer,
            family: *self.command_pools.get(&origin.pool)?,
        })
    }

    fn pool_command_buffers(&self, pool: vk::CommandPool) -> Vec<vk::CommandBuffer> {
        let pool = pool.as_raw();
        self.command_buffers
            .iter()
            .filter(|(_, origin)| origin.pool == pool)
            .map(|(&command_buffer, _)| vk::CommandBuffer::from_raw(command_buffer))
            .collect()
    }

    fn forget_pool(&mut self, pool: vk::CommandPool) -> Vec<vk::CommandBuffer> {
        let command_buffers = self.pool_command_buffers(pool);
        for command_buffer in &command_buffers {
            self.command_buffers.remove(&command_buffer.as_raw());
        }
        self.command_pools.remove(&pool.as_raw());
        command_buffers
    }
}

enum Release {
    Texels(vk::Buffer),
    Decode(gpu::DecodeRelease),
}

struct StagedCopy {
    buffer: vk::Buffer,
    offset: u64,
    release: Release,
}

struct Host {
    device: ash::Device,
    memory: vk::PhysicalDeviceMemoryProperties,
    texels: SlabPool,
    gpu: Option<gpu::GpuDecoder>,
    uploads: UploadTotals,
}

impl Host {
    unsafe fn stage(
        &mut self,
        format: Etc2Format,
        region: &vk::BufferImageCopy,
        source: &[u8],
        recording: Option<gpu::Recording>,
    ) -> Option<StagedCopy> {
        if let (Some(decoder), Some(recording)) = (self.gpu.as_mut(), recording) {
            let staged = unsafe {
                decoder.stage(
                    &self.device,
                    &self.memory,
                    format,
                    region,
                    source,
                    recording,
                )
            };
            if let Some(staged) = staged {
                self.uploads.gpu_regions += 1;
                return Some(StagedCopy {
                    buffer: staged.buffer,
                    offset: staged.offset,
                    release: Release::Decode(staged.release),
                });
            }
        }
        let len = decoded_bytes(format, region);
        let staged = unsafe { self.texels.stage(&self.device, &self.memory, len as u64)? };
        let Some(mapped) = staged.mapped else {
            unsafe { self.texels.release(&self.device, staged.slab) };
            return None;
        };
        let staging = unsafe { std::slice::from_raw_parts_mut(mapped as *mut u8, len) };
        decode_region(format, source, region, staging);
        Some(StagedCopy {
            buffer: staged.slab,
            offset: staged.offset,
            release: Release::Texels(staged.slab),
        })
    }

    unsafe fn release(&mut self, releases: Vec<Release>) {
        for release in releases {
            match release {
                Release::Texels(buffer) => {
                    unsafe { self.texels.release(&self.device, buffer) };
                }
                Release::Decode(release) => {
                    if let Some(decoder) = self.gpu.as_mut() {
                        unsafe { decoder.release(&self.device, release) };
                    }
                }
            }
        }
    }

    fn staging_bytes(&self) -> u64 {
        self.texels.capacity() + self.gpu.as_ref().map_or(0, gpu::GpuDecoder::host_bytes)
    }

    fn slabs_added(&self) -> u64 {
        self.texels.added + self.gpu.as_ref().map_or(0, gpu::GpuDecoder::slabs_added)
    }
}

static TRACKING: Mutex<Option<Tracking>> = Mutex::new(None);
static HOST: Mutex<Option<Host>> = Mutex::new(None);

fn with_tracking<R>(f: impl FnOnce(&mut Tracking) -> R) -> Option<R> {
    let mut guard = TRACKING.lock().ok()?;
    Some(f(guard.get_or_insert_with(Tracking::default)))
}

fn with_decoder(f: impl FnOnce(&mut gpu::GpuDecoder, &ash::Device)) {
    let Ok(mut host) = HOST.lock() else { return };
    if let Some(Host {
        gpu: Some(decoder),
        device,
        ..
    }) = host.as_mut()
    {
        f(decoder, device);
    }
}

fn forget_recordings(command_buffers: &[vk::CommandBuffer]) {
    if command_buffers.is_empty() || !gpu::any_unsubmitted() {
        return;
    }
    with_decoder(|decoder, device| unsafe { decoder.forget(device, command_buffers) });
}

fn store(slot: &AtomicU64, host: vk::PFN_vkVoidFunction) -> bool {
    let addr = host.map_or(0, |f| f as usize as u64);
    slot.store(addr, Ordering::Relaxed);
    addr != 0
}

fn load<F: Copy>(slot: &AtomicU64) -> Option<F> {
    match slot.load(Ordering::Relaxed) {
        0 => None,
        addr => Some(unsafe { std::mem::transmute_copy::<usize, F>(&(addr as usize)) }),
    }
}

macro_rules! shim {
    ($pfn:ty, $f:expr) => {
        Some(unsafe { std::mem::transmute::<$pfn, unsafe extern "system" fn()>($f) })
    };
}

pub(crate) fn intercept(
    name: &CStr,
    host: impl FnOnce() -> vk::PFN_vkVoidFunction,
) -> Option<vk::PFN_vkVoidFunction> {
    if !enabled() {
        return None;
    }
    let (slot, wrapper): (&AtomicU64, vk::PFN_vkVoidFunction) = match name.to_bytes() {
        b"vkGetPhysicalDeviceFeatures" => (
            &HOST_GET_FEATURES,
            shim!(
                vk::PFN_vkGetPhysicalDeviceFeatures,
                get_physical_device_features
            ),
        ),
        b"vkGetPhysicalDeviceFormatProperties" => (
            &HOST_GET_FORMAT_PROPERTIES,
            shim!(
                vk::PFN_vkGetPhysicalDeviceFormatProperties,
                get_format_properties
            ),
        ),
        b"vkGetPhysicalDeviceImageFormatProperties" => (
            &HOST_GET_IMAGE_FORMAT_PROPERTIES,
            shim!(
                vk::PFN_vkGetPhysicalDeviceImageFormatProperties,
                get_image_format_properties
            ),
        ),
        b"vkCreateImage" => (
            &HOST_CREATE_IMAGE,
            shim!(vk::PFN_vkCreateImage, create_image),
        ),
        b"vkDestroyImage" => (
            &HOST_DESTROY_IMAGE,
            shim!(vk::PFN_vkDestroyImage, destroy_image),
        ),
        b"vkCreateImageView" => (
            &HOST_CREATE_IMAGE_VIEW,
            shim!(vk::PFN_vkCreateImageView, create_image_view),
        ),
        b"vkBindBufferMemory" => (
            &HOST_BIND_BUFFER_MEMORY,
            shim!(vk::PFN_vkBindBufferMemory, bind_buffer_memory),
        ),
        b"vkDestroyBuffer" => (
            &HOST_DESTROY_BUFFER,
            shim!(vk::PFN_vkDestroyBuffer, destroy_buffer),
        ),
        b"vkMapMemory" => (&HOST_MAP_MEMORY, shim!(vk::PFN_vkMapMemory, map_memory)),
        b"vkUnmapMemory" => (
            &HOST_UNMAP_MEMORY,
            shim!(vk::PFN_vkUnmapMemory, unmap_memory),
        ),
        b"vkFreeMemory" => (&HOST_FREE_MEMORY, shim!(vk::PFN_vkFreeMemory, free_memory)),
        b"vkCmdCopyBufferToImage" => (
            &HOST_CMD_COPY_BUFFER_TO_IMAGE,
            shim!(vk::PFN_vkCmdCopyBufferToImage, cmd_copy_buffer_to_image),
        ),
        b"vkCreateCommandPool" => (
            &HOST_CREATE_COMMAND_POOL,
            shim!(vk::PFN_vkCreateCommandPool, create_command_pool),
        ),
        b"vkDestroyCommandPool" => (
            &HOST_DESTROY_COMMAND_POOL,
            shim!(vk::PFN_vkDestroyCommandPool, destroy_command_pool),
        ),
        b"vkResetCommandPool" => (
            &HOST_RESET_COMMAND_POOL,
            shim!(vk::PFN_vkResetCommandPool, reset_command_pool),
        ),
        b"vkAllocateCommandBuffers" => (
            &HOST_ALLOCATE_COMMAND_BUFFERS,
            shim!(vk::PFN_vkAllocateCommandBuffers, allocate_command_buffers),
        ),
        b"vkFreeCommandBuffers" => (
            &HOST_FREE_COMMAND_BUFFERS,
            shim!(vk::PFN_vkFreeCommandBuffers, free_command_buffers),
        ),
        b"vkBeginCommandBuffer" => (
            &HOST_BEGIN_COMMAND_BUFFER,
            shim!(vk::PFN_vkBeginCommandBuffer, begin_command_buffer),
        ),
        b"vkEndCommandBuffer" => (
            &HOST_END_COMMAND_BUFFER,
            shim!(vk::PFN_vkEndCommandBuffer, end_command_buffer),
        ),
        b"vkResetCommandBuffer" => (
            &HOST_RESET_COMMAND_BUFFER,
            shim!(vk::PFN_vkResetCommandBuffer, reset_command_buffer),
        ),
        b"vkQueueSubmit" => (
            &HOST_QUEUE_SUBMIT,
            shim!(vk::PFN_vkQueueSubmit, queue_submit),
        ),
        b"vkQueueSubmit2" => (
            &HOST_QUEUE_SUBMIT2,
            shim!(vk::PFN_vkQueueSubmit2, queue_submit2),
        ),
        b"vkQueueSubmit2KHR" => (
            &HOST_QUEUE_SUBMIT2_KHR,
            shim!(vk::PFN_vkQueueSubmit2, queue_submit2_khr),
        ),
        _ => return None,
    };
    if store(slot, host()) {
        Some(wrapper)
    } else {
        Some(None)
    }
}

pub(crate) fn strip_from_enabled_features(features: &mut vk::PhysicalDeviceFeatures) {
    if enabled() {
        features.texture_compression_etc2 = vk::FALSE;
    }
}

pub(crate) fn device_created(
    instance: vk::Instance,
    physical_device: vk::PhysicalDevice,
    device: vk::Device,
) {
    if !enabled() {
        return;
    }
    let Some(entry) = super::vulkan_wsi::host_entry() else {
        tracing::warn!("vk-etc2: no host Vulkan entry; ETC2 uploads will be skipped");
        return;
    };
    let gipa = entry.static_fn().get_instance_proc_addr;
    let Some(gdpa) = (unsafe { gipa(instance, c"vkGetDeviceProcAddr".as_ptr()) }) else {
        tracing::warn!("vk-etc2: host has no vkGetDeviceProcAddr; ETC2 uploads will be skipped");
        return;
    };
    let gdpa: vk::PFN_vkGetDeviceProcAddr = unsafe { std::mem::transmute(gdpa) };
    let missing = [c"vkGetPhysicalDeviceMemoryProperties"]
        .into_iter()
        .find(|name| unsafe { gipa(instance, name.as_ptr()) }.is_none())
        .or_else(|| {
            [
                c"vkCreateBuffer",
                c"vkDestroyBuffer",
                c"vkGetBufferMemoryRequirements",
                c"vkAllocateMemory",
                c"vkFreeMemory",
                c"vkBindBufferMemory",
                c"vkMapMemory",
            ]
            .into_iter()
            .find(|name| unsafe { gdpa(device, name.as_ptr()) }.is_none())
        });
    if let Some(name) = missing {
        tracing::warn!(
            ?name,
            "vk-etc2: host lacks a staging command; ETC2 uploads will be skipped"
        );
        return;
    }
    let instance = unsafe { ash::Instance::load(entry.static_fn(), instance) };
    let memory = unsafe { instance.get_physical_device_memory_properties(physical_device) };
    let families = unsafe { instance.get_physical_device_queue_family_properties(physical_device) };
    let device = unsafe { ash::Device::load(instance.fp_v1_0(), device) };
    let gpu = match unsafe { gpu::GpuDecoder::new(&device, &memory, &families) } {
        Ok(decoder) => {
            tracing::info!("vk-etc2: ETC2 textures are decoded on the GPU");
            Some(decoder)
        }
        Err(error) => {
            tracing::warn!(
                %error,
                "vk-etc2: the GPU decoder could not be built, so ETC2 textures are decoded on \
                 the CPU"
            );
            None
        }
    };
    let mut texels = SlabPool::new(
        Placement::Mapped,
        vk::BufferUsageFlags::TRANSFER_SRC,
        IDLE_SLAB_KEEP_BYTES,
    );
    if gpu.is_none() {
        unsafe { texels.prepare(&device, &memory, PREPARED_TEXEL_SLABS) };
    }
    let host = Host {
        device,
        memory,
        texels,
        gpu,
        uploads: UploadTotals::default(),
    };
    if let Ok(mut slot) = HOST.lock() {
        *slot = Some(host);
    }
}

pub(crate) fn device_destroyed() {
    with_tracking(std::mem::take);
    let Ok(mut host) = HOST.lock() else { return };
    let Some(mut host) = host.take() else { return };
    let uploads = &host.uploads;
    if uploads.calls > 0 {
        tracing::info!(
            uploads = uploads.calls,
            decoded_mib = uploads.texel_bytes / BYTES_PER_MIB,
            total_ms = uploads.time.as_millis() as u64,
            longest_us = uploads.longest.as_micros() as u64,
            staging_mib = host.staging_bytes() / BYTES_PER_MIB,
            slabs_added = host.slabs_added(),
            gpu_regions = uploads.gpu_regions,
            device_mib = host.gpu.as_ref().map_or(0, gpu::GpuDecoder::device_bytes) / BYTES_PER_MIB,
            "vk-etc2: ETC2 uploads on the Vulkan device Roblox destroyed"
        );
    }
    if let Some(mut decoder) = host.gpu.take() {
        unsafe { decoder.destroy(&host.device) };
    }
    unsafe { host.texels.destroy(&host.device) };
}

unsafe fn free_slab(device: &ash::Device, slab: &Slab) {
    unsafe {
        device.destroy_buffer(slab.buffer, None);
        device.free_memory(slab.memory, None);
    }
}

fn substitute(format: vk::Format) -> Option<(Etc2Format, vk::Format)> {
    let etc2 = Etc2Format::from_vk(format.as_raw())?;
    let srgb = matches!(
        format,
        vk::Format::ETC2_R8G8B8_SRGB_BLOCK | vk::Format::ETC2_R8G8B8A8_SRGB_BLOCK
    );
    Some((
        etc2,
        if srgb {
            vk::Format::R8G8B8A8_SRGB
        } else {
            vk::Format::R8G8B8A8_UNORM
        },
    ))
}

unsafe extern "system" fn get_physical_device_features(
    physical_device: vk::PhysicalDevice,
    p_features: *mut vk::PhysicalDeviceFeatures,
) {
    let Some(host) = load::<vk::PFN_vkGetPhysicalDeviceFeatures>(&HOST_GET_FEATURES) else {
        return;
    };
    unsafe { host(physical_device, p_features) };
    if let Some(features) = unsafe { p_features.as_mut() } {
        if features.texture_compression_etc2 == vk::FALSE {
            features.texture_compression_etc2 = vk::TRUE;
            static LOGGED: AtomicBool = AtomicBool::new(false);
            if !LOGGED.swap(true, Ordering::Relaxed) {
                tracing::info!("vk-etc2: advertising textureCompressionETC2 (decoded by Eclipse)");
            }
        }
    }
}

unsafe extern "system" fn get_format_properties(
    physical_device: vk::PhysicalDevice,
    format: vk::Format,
    p_properties: *mut vk::FormatProperties,
) {
    let Some(host) =
        load::<vk::PFN_vkGetPhysicalDeviceFormatProperties>(&HOST_GET_FORMAT_PROPERTIES)
    else {
        return;
    };
    let format = substitute(format).map_or(format, |(_, rgba)| rgba);
    unsafe { host(physical_device, format, p_properties) };
}

unsafe extern "system" fn get_image_format_properties(
    physical_device: vk::PhysicalDevice,
    format: vk::Format,
    image_type: vk::ImageType,
    tiling: vk::ImageTiling,
    usage: vk::ImageUsageFlags,
    flags: vk::ImageCreateFlags,
    p_properties: *mut vk::ImageFormatProperties,
) -> vk::Result {
    let Some(host) =
        load::<vk::PFN_vkGetPhysicalDeviceImageFormatProperties>(&HOST_GET_IMAGE_FORMAT_PROPERTIES)
    else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    let (format, flags) = match substitute(format) {
        Some((_, rgba)) => (
            rgba,
            flags & !vk::ImageCreateFlags::BLOCK_TEXEL_VIEW_COMPATIBLE,
        ),
        None => (format, flags),
    };
    unsafe {
        host(
            physical_device,
            format,
            image_type,
            tiling,
            usage,
            flags,
            p_properties,
        )
    }
}

unsafe extern "system" fn create_image(
    device: vk::Device,
    p_create_info: *const vk::ImageCreateInfo<'_>,
    p_allocator: *const vk::AllocationCallbacks<'_>,
    p_image: *mut vk::Image,
) -> vk::Result {
    let Some(host) = load::<vk::PFN_vkCreateImage>(&HOST_CREATE_IMAGE) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    let Some((etc2, rgba)) =
        (unsafe { p_create_info.as_ref() }).and_then(|info| substitute(info.format))
    else {
        return unsafe { host(device, p_create_info, p_allocator, p_image) };
    };
    let mut info = unsafe { *p_create_info };
    info.format = rgba;
    info.flags &= !vk::ImageCreateFlags::BLOCK_TEXEL_VIEW_COMPATIBLE;
    let r = unsafe { host(device, &info, p_allocator, p_image) };
    if r == vk::Result::SUCCESS {
        if let Some(image) = unsafe { p_image.as_ref() } {
            with_tracking(|t| t.images.insert(image.as_raw(), etc2));
        }
    }
    r
}

unsafe extern "system" fn destroy_image(
    device: vk::Device,
    image: vk::Image,
    p_allocator: *const vk::AllocationCallbacks<'_>,
) {
    with_tracking(|t| t.images.remove(&image.as_raw()));
    if let Some(host) = load::<vk::PFN_vkDestroyImage>(&HOST_DESTROY_IMAGE) {
        unsafe { host(device, image, p_allocator) };
    }
}

unsafe extern "system" fn create_image_view(
    device: vk::Device,
    p_create_info: *const vk::ImageViewCreateInfo<'_>,
    p_allocator: *const vk::AllocationCallbacks<'_>,
    p_view: *mut vk::ImageView,
) -> vk::Result {
    let Some(host) = load::<vk::PFN_vkCreateImageView>(&HOST_CREATE_IMAGE_VIEW) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    match (unsafe { p_create_info.as_ref() }).and_then(|info| substitute(info.format)) {
        Some((_, rgba)) => {
            let mut info = unsafe { *p_create_info };
            info.format = rgba;
            unsafe { host(device, &info, p_allocator, p_view) }
        }
        None => unsafe { host(device, p_create_info, p_allocator, p_view) },
    }
}

unsafe extern "system" fn bind_buffer_memory(
    device: vk::Device,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    offset: vk::DeviceSize,
) -> vk::Result {
    let Some(host) = load::<vk::PFN_vkBindBufferMemory>(&HOST_BIND_BUFFER_MEMORY) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    let r = unsafe { host(device, buffer, memory, offset) };
    if r == vk::Result::SUCCESS {
        with_tracking(|t| {
            t.buffer_memory
                .insert(buffer.as_raw(), (memory.as_raw(), offset))
        });
    }
    r
}

unsafe extern "system" fn destroy_buffer(
    device: vk::Device,
    buffer: vk::Buffer,
    p_allocator: *const vk::AllocationCallbacks<'_>,
) {
    if let Some(host) = load::<vk::PFN_vkDestroyBuffer>(&HOST_DESTROY_BUFFER) {
        unsafe { host(device, buffer, p_allocator) };
    }
    let decoded = with_tracking(|t| {
        t.buffer_memory.remove(&buffer.as_raw());
        t.decoded.remove(&buffer.as_raw())
    })
    .flatten();
    if let Some(releases) = decoded {
        if let Ok(mut host) = HOST.lock() {
            if let Some(host) = host.as_mut() {
                unsafe { host.release(releases) };
            }
        }
    }
}

unsafe extern "system" fn create_command_pool(
    device: vk::Device,
    p_create_info: *const vk::CommandPoolCreateInfo<'_>,
    p_allocator: *const vk::AllocationCallbacks<'_>,
    p_pool: *mut vk::CommandPool,
) -> vk::Result {
    let Some(host) = load::<vk::PFN_vkCreateCommandPool>(&HOST_CREATE_COMMAND_POOL) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    let r = unsafe { host(device, p_create_info, p_allocator, p_pool) };
    if r == vk::Result::SUCCESS {
        if let (Some(info), Some(pool)) = unsafe { (p_create_info.as_ref(), p_pool.as_ref()) } {
            with_tracking(|t| {
                t.command_pools
                    .insert(pool.as_raw(), info.queue_family_index)
            });
        }
    }
    r
}

unsafe extern "system" fn destroy_command_pool(
    device: vk::Device,
    pool: vk::CommandPool,
    p_allocator: *const vk::AllocationCallbacks<'_>,
) {
    let freed = with_tracking(|t| t.forget_pool(pool)).unwrap_or_default();
    forget_recordings(&freed);
    if let Some(host) = load::<vk::PFN_vkDestroyCommandPool>(&HOST_DESTROY_COMMAND_POOL) {
        unsafe { host(device, pool, p_allocator) };
    }
}

unsafe extern "system" fn reset_command_pool(
    device: vk::Device,
    pool: vk::CommandPool,
    flags: vk::CommandPoolResetFlags,
) -> vk::Result {
    let Some(host) = load::<vk::PFN_vkResetCommandPool>(&HOST_RESET_COMMAND_POOL) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    if gpu::any_unsubmitted() {
        let reset = with_tracking(|t| t.pool_command_buffers(pool)).unwrap_or_default();
        forget_recordings(&reset);
    }
    unsafe { host(device, pool, flags) }
}

unsafe extern "system" fn allocate_command_buffers(
    device: vk::Device,
    p_allocate_info: *const vk::CommandBufferAllocateInfo<'_>,
    p_command_buffers: *mut vk::CommandBuffer,
) -> vk::Result {
    let Some(host) = load::<vk::PFN_vkAllocateCommandBuffers>(&HOST_ALLOCATE_COMMAND_BUFFERS)
    else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    let r = unsafe { host(device, p_allocate_info, p_command_buffers) };
    if r == vk::Result::SUCCESS {
        if let Some(info) = unsafe { p_allocate_info.as_ref() } {
            let allocated = unsafe {
                std::slice::from_raw_parts(p_command_buffers, info.command_buffer_count as usize)
            };
            let origin = CommandBufferOrigin {
                pool: info.command_pool.as_raw(),
                primary: info.level == vk::CommandBufferLevel::PRIMARY,
            };
            with_tracking(|t| {
                for command_buffer in allocated {
                    t.command_buffers.insert(command_buffer.as_raw(), origin);
                }
            });
        }
    }
    r
}

unsafe extern "system" fn free_command_buffers(
    device: vk::Device,
    pool: vk::CommandPool,
    count: u32,
    p_command_buffers: *const vk::CommandBuffer,
) {
    let freed = if count == 0 || p_command_buffers.is_null() {
        &[][..]
    } else {
        unsafe { std::slice::from_raw_parts(p_command_buffers, count as usize) }
    };
    with_tracking(|t| {
        for command_buffer in freed {
            t.command_buffers.remove(&command_buffer.as_raw());
        }
    });
    forget_recordings(freed);
    if let Some(host) = load::<vk::PFN_vkFreeCommandBuffers>(&HOST_FREE_COMMAND_BUFFERS) {
        unsafe { host(device, pool, count, p_command_buffers) };
    }
}

unsafe extern "system" fn begin_command_buffer(
    command_buffer: vk::CommandBuffer,
    p_begin_info: *const vk::CommandBufferBeginInfo<'_>,
) -> vk::Result {
    let Some(host) = load::<vk::PFN_vkBeginCommandBuffer>(&HOST_BEGIN_COMMAND_BUFFER) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    forget_recordings(&[command_buffer]);
    unsafe { host(command_buffer, p_begin_info) }
}

unsafe extern "system" fn reset_command_buffer(
    command_buffer: vk::CommandBuffer,
    flags: vk::CommandBufferResetFlags,
) -> vk::Result {
    let Some(host) = load::<vk::PFN_vkResetCommandBuffer>(&HOST_RESET_COMMAND_BUFFER) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    forget_recordings(&[command_buffer]);
    unsafe { host(command_buffer, flags) }
}

unsafe extern "system" fn end_command_buffer(command_buffer: vk::CommandBuffer) -> vk::Result {
    let Some(host) = load::<vk::PFN_vkEndCommandBuffer>(&HOST_END_COMMAND_BUFFER) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    if gpu::any_unsubmitted() {
        with_decoder(|decoder, device| unsafe { decoder.end(device, command_buffer) });
    }
    unsafe { host(command_buffer) }
}

fn submit_decodes_before(queue: vk::Queue, command_buffers: &[vk::CommandBuffer]) {
    static FAILED: AtomicBool = AtomicBool::new(false);
    with_decoder(|decoder, device| {
        if let Err(error) = unsafe { decoder.submit_before(device, queue, command_buffers) } {
            if !FAILED.swap(true, Ordering::Relaxed) {
                tracing::error!(
                    %error,
                    "vk-etc2: submitting ETC2 decodes failed; those textures stay blank"
                );
            }
        }
    });
}

unsafe extern "system" fn queue_submit(
    queue: vk::Queue,
    submit_count: u32,
    p_submits: *const vk::SubmitInfo<'_>,
    fence: vk::Fence,
) -> vk::Result {
    let Some(host) = load::<vk::PFN_vkQueueSubmit>(&HOST_QUEUE_SUBMIT) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    if gpu::any_unsubmitted() && submit_count > 0 && !p_submits.is_null() {
        let submits = unsafe { std::slice::from_raw_parts(p_submits, submit_count as usize) };
        let command_buffers: Vec<vk::CommandBuffer> = submits
            .iter()
            .filter(|submit| submit.command_buffer_count > 0)
            .flat_map(|submit| unsafe {
                std::slice::from_raw_parts(
                    submit.p_command_buffers,
                    submit.command_buffer_count as usize,
                )
            })
            .copied()
            .collect();
        submit_decodes_before(queue, &command_buffers);
    }
    unsafe { host(queue, submit_count, p_submits, fence) }
}

unsafe fn submit2_command_buffers(
    submit_count: u32,
    p_submits: *const vk::SubmitInfo2<'_>,
) -> Vec<vk::CommandBuffer> {
    if submit_count == 0 || p_submits.is_null() {
        return Vec::new();
    }
    let submits = unsafe { std::slice::from_raw_parts(p_submits, submit_count as usize) };
    submits
        .iter()
        .filter(|submit| submit.command_buffer_info_count > 0)
        .flat_map(|submit| unsafe {
            std::slice::from_raw_parts(
                submit.p_command_buffer_infos,
                submit.command_buffer_info_count as usize,
            )
        })
        .map(|info| info.command_buffer)
        .collect()
}

unsafe extern "system" fn queue_submit2(
    queue: vk::Queue,
    submit_count: u32,
    p_submits: *const vk::SubmitInfo2<'_>,
    fence: vk::Fence,
) -> vk::Result {
    let Some(host) = load::<vk::PFN_vkQueueSubmit2>(&HOST_QUEUE_SUBMIT2) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    if gpu::any_unsubmitted() {
        submit_decodes_before(queue, &unsafe {
            submit2_command_buffers(submit_count, p_submits)
        });
    }
    unsafe { host(queue, submit_count, p_submits, fence) }
}

unsafe extern "system" fn queue_submit2_khr(
    queue: vk::Queue,
    submit_count: u32,
    p_submits: *const vk::SubmitInfo2<'_>,
    fence: vk::Fence,
) -> vk::Result {
    let Some(host) = load::<vk::PFN_vkQueueSubmit2>(&HOST_QUEUE_SUBMIT2_KHR) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    if gpu::any_unsubmitted() {
        submit_decodes_before(queue, &unsafe {
            submit2_command_buffers(submit_count, p_submits)
        });
    }
    unsafe { host(queue, submit_count, p_submits, fence) }
}

unsafe extern "system" fn map_memory(
    device: vk::Device,
    memory: vk::DeviceMemory,
    offset: vk::DeviceSize,
    size: vk::DeviceSize,
    flags: vk::MemoryMapFlags,
    pp_data: *mut *mut c_void,
) -> vk::Result {
    let Some(host) = load::<vk::PFN_vkMapMemory>(&HOST_MAP_MEMORY) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    let r = unsafe { host(device, memory, offset, size, flags, pp_data) };
    if r == vk::Result::SUCCESS {
        if let Some(&ptr) = unsafe { pp_data.as_ref() } {
            with_tracking(|t| t.mappings.insert(memory.as_raw(), (ptr as usize, offset)));
        }
    }
    r
}

unsafe extern "system" fn unmap_memory(device: vk::Device, memory: vk::DeviceMemory) {
    with_tracking(|t| t.mappings.remove(&memory.as_raw()));
    if let Some(host) = load::<vk::PFN_vkUnmapMemory>(&HOST_UNMAP_MEMORY) {
        unsafe { host(device, memory) };
    }
}

unsafe extern "system" fn free_memory(
    device: vk::Device,
    memory: vk::DeviceMemory,
    p_allocator: *const vk::AllocationCallbacks<'_>,
) {
    with_tracking(|t| t.mappings.remove(&memory.as_raw()));
    if let Some(host) = load::<vk::PFN_vkFreeMemory>(&HOST_FREE_MEMORY) {
        unsafe { host(device, memory, p_allocator) };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RegionLayout {
    blocks_per_row: usize,
    block_rows: usize,
    layer_bytes: usize,
    layers: usize,
}

fn region_layout(format: Etc2Format, region: &vk::BufferImageCopy) -> RegionLayout {
    let row_texels = match region.buffer_row_length {
        0 => region.image_extent.width,
        n => n,
    };
    let height_texels = match region.buffer_image_height {
        0 => region.image_extent.height,
        n => n,
    };
    let blocks_per_row = row_texels.div_ceil(4) as usize;
    let block_rows = height_texels.div_ceil(4) as usize;
    let layers = (region.image_subresource.layer_count as usize)
        .max(region.image_extent.depth as usize)
        .max(1);
    RegionLayout {
        blocks_per_row,
        block_rows,
        layer_bytes: blocks_per_row * block_rows * format.block_bytes(),
        layers,
    }
}

fn decoded_bytes(format: Etc2Format, region: &vk::BufferImageCopy) -> usize {
    let extent = region.image_extent;
    extent.width as usize * extent.height as usize * 4 * region_layout(format, region).layers
}

fn decode_region(
    format: Etc2Format,
    mapped: &[u8],
    region: &vk::BufferImageCopy,
    staging: &mut [u8],
) {
    let layout = region_layout(format, region);
    let width = region.image_extent.width;
    let layer_texel_bytes = staging.len() / layout.layers;
    if layout.layer_bytes == 0 || layer_texel_bytes == 0 {
        return;
    }
    let layers = mapped
        .chunks_exact(layout.layer_bytes)
        .zip(staging.chunks_exact_mut(layer_texel_bytes));
    for (mapped, staging) in layers {
        decode_layer(format, mapped, layout.blocks_per_row, width, staging);
    }
}

fn decode_threads() -> usize {
    static THREADS: OnceLock<usize> = OnceLock::new();
    *THREADS.get_or_init(|| {
        std::thread::available_parallelism()
            .map_or(1, NonZeroUsize::get)
            .min(MAX_DECODE_THREADS)
    })
}

fn decode_layer(
    format: Etc2Format,
    mapped: &[u8],
    blocks_per_row: usize,
    width: u32,
    staging: &mut [u8],
) {
    let block_rows_per_task = (BLOCKS_PER_DECODE_TASK / blocks_per_row).max(1);
    let mapped_task_bytes = block_rows_per_task * blocks_per_row * format.block_bytes();
    let staging_task_bytes = block_rows_per_task * 4 * width as usize * 4;
    let task_count = staging.len().div_ceil(staging_task_bytes);
    let tasks = Mutex::new(
        mapped
            .chunks(mapped_task_bytes)
            .zip(staging.chunks_mut(staging_task_bytes)),
    );
    let decode_tasks = || loop {
        let task = tasks.lock().unwrap_or_else(PoisonError::into_inner).next();
        let Some((mapped, staging)) = task else {
            break;
        };
        decode_block_rows(format, mapped, blocks_per_row, width, staging);
    };
    std::thread::scope(|scope| {
        for _ in 1..task_count.min(decode_threads()) {
            let spawned = std::thread::Builder::new()
                .name("eclipse-etc2".to_owned())
                .spawn_scoped(scope, decode_tasks);
            if let Err(error) = spawned {
                static LOGGED: AtomicBool = AtomicBool::new(false);
                if !LOGGED.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        %error,
                        "vk-etc2: cannot start an ETC2 decode thread; \
                         the uploading thread decodes alone"
                    );
                }
                break;
            }
        }
        decode_tasks();
    });
}

fn decode_block_rows(
    format: Etc2Format,
    mapped: &[u8],
    blocks_per_row: usize,
    width: u32,
    staging: &mut [u8],
) {
    let row_bytes = width as usize * 4;
    let mut block_row = vec![0u8; blocks_per_row * format.block_bytes()];
    let mut band = vec![0u8; 4 * row_bytes];
    let block_rows = mapped
        .chunks_exact(block_row.len())
        .zip(staging.chunks_mut(band.len()));
    for (mapped, staging) in block_rows {
        read_mapped(mapped, &mut block_row);
        let band = &mut band[..staging.len()];
        let height = (band.len() / row_bytes) as u32;
        etc2::decode(format, &block_row, blocks_per_row, width, height, band);
        staging.copy_from_slice(band);
    }
}

unsafe fn source_bytes<'a>(
    tracking: &Tracking,
    buffer: vk::Buffer,
    format: Etc2Format,
    region: &vk::BufferImageCopy,
) -> Option<&'a [u8]> {
    let &(memory, bind_offset) = tracking.buffer_memory.get(&buffer.as_raw())?;
    let &(base, map_offset) = tracking.mappings.get(&memory)?;
    let at = (bind_offset + region.buffer_offset).checked_sub(map_offset)?;
    let layout = region_layout(format, region);
    let len = layout.layer_bytes * layout.layers;
    Some(unsafe { std::slice::from_raw_parts((base + at as usize) as *const u8, len) })
}

fn slab_memory_type(
    memory: &vk::PhysicalDeviceMemoryProperties,
    type_bits: u32,
    placement: Placement,
) -> Option<u32> {
    let allowed = |i: &u32| type_bits & (1 << i) != 0;
    let flags = |i: u32| memory.memory_types[i as usize].property_flags;
    match placement {
        Placement::Mapped => {
            let coherent =
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            (0..memory.memory_type_count)
                .filter(allowed)
                .find(|&i| flags(i).contains(coherent))
        }
        Placement::Device => {
            let local = vk::MemoryPropertyFlags::DEVICE_LOCAL;
            (0..memory.memory_type_count)
                .filter(allowed)
                .find(|&i| {
                    flags(i).contains(local)
                        && !flags(i).contains(vk::MemoryPropertyFlags::HOST_VISIBLE)
                })
                .or_else(|| {
                    (0..memory.memory_type_count)
                        .filter(allowed)
                        .find(|&i| flags(i).contains(local))
                })
        }
    }
}

unsafe fn allocate_slab(
    device: &ash::Device,
    memory: &vk::PhysicalDeviceMemoryProperties,
    capacity: u64,
    placement: Placement,
    usage: vk::BufferUsageFlags,
) -> Option<Slab> {
    let info = vk::BufferCreateInfo::default()
        .size(capacity)
        .usage(usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    let buffer = unsafe { device.create_buffer(&info, None) }.ok()?;
    let requirements = unsafe { device.get_buffer_memory_requirements(buffer) };
    let Some(memory_type) = slab_memory_type(memory, requirements.memory_type_bits, placement)
    else {
        unsafe { device.destroy_buffer(buffer, None) };
        return None;
    };
    let allocate = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(memory_type);
    let Ok(memory) = (unsafe { device.allocate_memory(&allocate, None) }) else {
        unsafe { device.destroy_buffer(buffer, None) };
        return None;
    };
    let mut slab = Slab {
        buffer,
        memory,
        mapped: None,
        space: SlabSpace {
            capacity,
            ..SlabSpace::default()
        },
    };
    if unsafe { device.bind_buffer_memory(buffer, memory, 0) }.is_err() {
        unsafe { free_slab(device, &slab) };
        return None;
    }
    if placement == Placement::Mapped {
        match unsafe { device.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()) } {
            Ok(ptr) if !ptr.is_null() => slab.mapped = Some(ptr as usize),
            _ => {
                unsafe { free_slab(device, &slab) };
                return None;
            }
        }
    }
    Some(slab)
}

fn read_mapped(src: &[u8], dst: &mut [u8]) {
    assert_eq!(src.len(), dst.len());
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("sse4.1") {
        unsafe { stream_copy(src, dst) };
        return;
    }
    dst.copy_from_slice(src);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
unsafe fn stream_copy(src: &[u8], dst: &mut [u8]) {
    use std::arch::x86_64::{__m128i, _mm_storeu_si128, _mm_stream_load_si128};

    let head = src.as_ptr().align_offset(16).min(src.len());
    dst[..head].copy_from_slice(&src[..head]);
    let mut at = head;
    while at + 16 <= src.len() {
        unsafe {
            let line = _mm_stream_load_si128(src.as_ptr().add(at).cast::<__m128i>().cast_mut());
            _mm_storeu_si128(dst.as_mut_ptr().add(at).cast::<__m128i>(), line);
        }
        at += 16;
    }
    dst[at..].copy_from_slice(&src[at..]);
}

fn warn_once(flag: &AtomicBool, message: &str) {
    if !flag.swap(true, Ordering::Relaxed) {
        tracing::warn!("vk-etc2: {message}");
    }
}

unsafe extern "system" fn cmd_copy_buffer_to_image(
    command_buffer: vk::CommandBuffer,
    src_buffer: vk::Buffer,
    dst_image: vk::Image,
    dst_image_layout: vk::ImageLayout,
    region_count: u32,
    p_regions: *const vk::BufferImageCopy,
) {
    let Some(host_copy) = load::<vk::PFN_vkCmdCopyBufferToImage>(&HOST_CMD_COPY_BUFFER_TO_IMAGE)
    else {
        return;
    };
    let format = with_tracking(|t| t.images.get(&dst_image.as_raw()).copied()).flatten();
    let Some(format) = format else {
        return unsafe {
            host_copy(
                command_buffer,
                src_buffer,
                dst_image,
                dst_image_layout,
                region_count,
                p_regions,
            )
        };
    };
    if region_count == 0 || p_regions.is_null() {
        return;
    }
    let regions = unsafe { std::slice::from_raw_parts(p_regions, region_count as usize) };
    static UNMAPPED: AtomicBool = AtomicBool::new(false);
    static NO_STAGING: AtomicBool = AtomicBool::new(false);
    static UPLOADED: AtomicBool = AtomicBool::new(false);
    let started = Instant::now();
    let Some((sources, recording)) = with_tracking(|t| {
        let sources: Vec<Option<&[u8]>> = regions
            .iter()
            .map(|region| unsafe { source_bytes(t, src_buffer, format, region) })
            .collect();
        (sources, t.recording(command_buffer))
    }) else {
        return;
    };
    let mut copies = Vec::with_capacity(regions.len());
    let mut texel_bytes = 0;
    if let Ok(mut host) = HOST.lock() {
        if let Some(host) = host.as_mut() {
            for (region, source) in regions.iter().zip(sources) {
                let Some(source) = source else {
                    warn_once(
                        &UNMAPPED,
                        "an ETC2 upload's staging buffer is not mapped; that texture stays blank",
                    );
                    continue;
                };
                let Some(staged) = (unsafe { host.stage(format, region, source, recording) })
                else {
                    warn_once(
                        &NO_STAGING,
                        "no staging buffer for decoded ETC2 texels; that texture stays blank",
                    );
                    continue;
                };
                texel_bytes += decoded_bytes(format, region) as u64;
                copies.push((region, staged));
            }
            if copies
                .iter()
                .any(|(_, staged)| matches!(staged.release, Release::Decode(_)))
            {
                unsafe { gpu::wait_for_decodes(&host.device, command_buffer) };
            }
        }
    }
    let mut releases = Vec::with_capacity(copies.len());
    for (region, staged) in copies {
        let copy = vk::BufferImageCopy {
            buffer_offset: staged.offset,
            buffer_row_length: 0,
            buffer_image_height: 0,
            ..*region
        };
        unsafe {
            host_copy(
                command_buffer,
                staged.buffer,
                dst_image,
                dst_image_layout,
                1,
                &copy,
            )
        };
        releases.push(staged.release);
    }
    if !releases.is_empty() {
        with_tracking(|t| {
            t.decoded
                .entry(src_buffer.as_raw())
                .or_default()
                .extend(releases)
        });
        if !UPLOADED.swap(true, Ordering::Relaxed) {
            tracing::info!(?format, "vk-etc2: first ETC2 texture decoded and uploaded");
        }
    }
    if let Ok(mut host) = HOST.lock() {
        if let Some(host) = host.as_mut() {
            host.uploads.record(texel_bytes, started.elapsed());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::etc2::tests::noise;
    use super::*;

    fn region(
        width: u32,
        height: u32,
        row: u32,
        image_height: u32,
        layers: u32,
    ) -> vk::BufferImageCopy {
        vk::BufferImageCopy {
            buffer_offset: 0,
            buffer_row_length: row,
            buffer_image_height: image_height,
            image_subresource: vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: layers,
            },
            image_offset: vk::Offset3D::default(),
            image_extent: vk::Extent3D {
                width,
                height,
                depth: 1,
            },
        }
    }

    fn decoded(format: Etc2Format, mapped: &[u8], region: &vk::BufferImageCopy) -> Vec<u8> {
        let mut staging = vec![0u8; decoded_bytes(format, region)];
        decode_region(format, mapped, region, &mut staging);
        staging
    }

    fn space(capacity: u64, used: u64, regions: usize) -> SlabSpace {
        SlabSpace {
            capacity,
            used,
            regions,
        }
    }

    #[test]
    fn regions_pack_into_a_slab_at_aligned_offsets_until_it_is_full() {
        let mut slab = space(1024, 0, 0);
        assert_eq!(slab.reserve(100), Some(0));
        assert_eq!(slab.reserve(100), Some(128));
        assert_eq!(slab.reserve(768), Some(256));
        assert_eq!(slab.reserve(1), None);
        assert_eq!(slab, space(1024, 1024, 3));
    }

    #[test]
    fn a_slab_starts_over_once_every_region_is_released() {
        let mut slab = space(1024, 0, 0);
        assert_eq!(slab.reserve(600), Some(0));
        assert_eq!(slab.reserve(100), Some(640));
        slab.release();
        assert_eq!(slab.reserve(400), None);
        slab.release();
        assert_eq!(slab.reserve(1024), Some(0));
    }

    #[test]
    fn uploads_fill_a_slab_in_use_before_touching_an_idle_one() {
        let slabs = [space(1024, 0, 0), space(1024, 512, 2), space(1024, 1000, 1)];
        assert_eq!(slab_with_room(slabs.into_iter(), 256), Some(1));
        assert_eq!(slab_with_room(slabs.into_iter(), 600), Some(0));
    }

    #[test]
    fn an_idle_slab_is_chosen_by_the_smallest_capacity_that_fits() {
        let slabs = [space(4096, 0, 0), space(1024, 900, 0), space(2048, 0, 0)];
        assert_eq!(slab_with_room(slabs.into_iter(), 1000), Some(1));
        assert_eq!(slab_with_room(slabs.into_iter(), 1500), Some(2));
        assert_eq!(slab_with_room(slabs.into_iter(), 5000), None);
    }

    #[test]
    fn idle_slabs_beyond_the_keep_limit_are_given_up_largest_first() {
        let kept = [space(IDLE_SLAB_KEEP_BYTES, 0, 0), space(SLAB_BYTES, 0, 1)];
        assert_eq!(
            surplus_idle_slab(kept.into_iter(), IDLE_SLAB_KEEP_BYTES),
            None
        );
        let over = [
            space(SLAB_BYTES, 0, 0),
            space(2 * IDLE_SLAB_KEEP_BYTES, 0, 1),
            space(IDLE_SLAB_KEEP_BYTES, 0, 0),
            space(SLAB_BYTES, 0, 0),
        ];
        assert_eq!(
            surplus_idle_slab(over.into_iter(), IDLE_SLAB_KEEP_BYTES),
            Some(2)
        );
        assert_eq!(surplus_idle_slab(kept.into_iter(), SLAB_BYTES), Some(0));
    }

    #[test]
    fn device_slabs_prefer_memory_the_cpu_cannot_map() {
        let mut memory = vk::PhysicalDeviceMemoryProperties {
            memory_type_count: 3,
            ..Default::default()
        };
        let local = vk::MemoryPropertyFlags::DEVICE_LOCAL;
        let mapped = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        memory.memory_types[0].property_flags = local | mapped;
        memory.memory_types[1].property_flags = mapped;
        memory.memory_types[2].property_flags = local;
        assert_eq!(slab_memory_type(&memory, 0b111, Placement::Device), Some(2));
        assert_eq!(slab_memory_type(&memory, 0b011, Placement::Device), Some(0));
        assert_eq!(slab_memory_type(&memory, 0b110, Placement::Mapped), Some(1));
        assert_eq!(slab_memory_type(&memory, 0b100, Placement::Mapped), None);
    }

    #[test]
    fn upload_totals_keep_the_sum_and_the_longest_call() {
        let mut totals = UploadTotals::default();
        totals.record(4096, Duration::from_micros(300));
        totals.record(1024, Duration::from_micros(900));
        totals.record(16, Duration::from_micros(100));
        assert_eq!(totals.calls, 3);
        assert_eq!(totals.texel_bytes, 5136);
        assert_eq!(totals.time, Duration::from_micros(1300));
        assert_eq!(totals.longest, Duration::from_micros(900));
    }

    #[test]
    fn mapped_reads_copy_every_byte_at_any_alignment_and_length() {
        let data: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
        for start in 0..17 {
            for len in [0, 1, 15, 16, 17, 63, 64, 500, 1000 - start] {
                let src = &data[start..start + len];
                let mut copy = vec![0u8; len];
                read_mapped(src, &mut copy);
                assert_eq!(copy, src, "start {start} len {len}");
            }
        }
    }

    #[test]
    fn a_level_shared_between_decode_tasks_matches_one_pass_over_it() {
        for (format, width, height, row) in [
            (Etc2Format::Rgb8, 512, 512, 0),
            (Etc2Format::Rgba8, 1024, 256, 0),
            (Etc2Format::Rgba8, 301, 515, 320),
        ] {
            let region = region(width, height, row, 0, 1);
            let layout = region_layout(format, &region);
            assert!(layout.blocks_per_row * layout.block_rows > 2 * BLOCKS_PER_DECODE_TASK);
            let mapped = noise(layout.layer_bytes);
            let mut one_pass = vec![0u8; decoded_bytes(format, &region)];
            etc2::decode(
                format,
                &mapped,
                layout.blocks_per_row,
                width,
                height,
                &mut one_pass,
            );
            assert!(
                decoded(format, &mapped, &region) == one_pass,
                "{format:?} {width}x{height} row {row}"
            );
        }
    }

    #[test]
    fn decoded_size_counts_four_bytes_per_texel_in_every_layer() {
        assert_eq!(
            decoded_bytes(Etc2Format::Rgb8, &region(6, 5, 0, 0, 1)),
            6 * 5 * 4
        );
        assert_eq!(
            decoded_bytes(Etc2Format::Rgba8, &region(8, 8, 16, 12, 6)),
            8 * 8 * 4 * 6
        );
    }

    #[test]
    fn etc2_formats_are_backed_by_rgba8_in_the_same_colour_space() {
        assert_eq!(
            substitute(vk::Format::ETC2_R8G8B8_UNORM_BLOCK),
            Some((Etc2Format::Rgb8, vk::Format::R8G8B8A8_UNORM))
        );
        assert_eq!(
            substitute(vk::Format::ETC2_R8G8B8A8_SRGB_BLOCK),
            Some((Etc2Format::Rgba8, vk::Format::R8G8B8A8_SRGB))
        );
        assert_eq!(substitute(vk::Format::BC1_RGB_UNORM_BLOCK), None);
    }

    #[test]
    fn tightly_packed_regions_round_partial_blocks_up() {
        let layout = region_layout(Etc2Format::Rgb8, &region(6, 5, 0, 0, 1));
        assert_eq!(
            layout,
            RegionLayout {
                blocks_per_row: 2,
                block_rows: 2,
                layer_bytes: 32,
                layers: 1
            }
        );
    }

    #[test]
    fn buffer_row_length_and_image_height_set_the_block_grid() {
        let layout = region_layout(Etc2Format::Rgba8, &region(8, 8, 16, 12, 6));
        assert_eq!(layout.blocks_per_row, 4);
        assert_eq!(layout.block_rows, 3);
        assert_eq!(layout.layer_bytes, 4 * 3 * 16);
        assert_eq!(layout.layers, 6);
    }

    #[test]
    fn tiny_mips_still_take_one_whole_block() {
        let layout = region_layout(Etc2Format::Rgb8, &region(1, 1, 0, 0, 1));
        assert_eq!(layout.layer_bytes, 8);
        let src = (0xF0u64 << 56).to_be_bytes();
        assert_eq!(
            decoded(Etc2Format::Rgb8, &src, &region(1, 1, 0, 0, 1)),
            vec![255, 2, 2, 255]
        );
    }

    #[test]
    fn every_array_layer_is_decoded_into_its_own_slice() {
        let red = (0xF0u64 << 56).to_be_bytes();
        let blue = (0xFFu64 << 40).to_be_bytes();
        let src = [red, blue].concat();
        let texels = decoded(Etc2Format::Rgb8, &src, &region(4, 4, 0, 0, 2));
        assert_eq!(texels.len(), 2 * 4 * 4 * 4);
        assert_eq!(&texels[..4], &[255, 2, 2, 255]);
        assert_eq!(&texels[64..68], &[2, 2, 255, 255]);
    }
}
