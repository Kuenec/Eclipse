use super::bc::BcFormat;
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

static SUBSTITUTING: AtomicBool = AtomicBool::new(false);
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
const PREPARED_CPU_SLABS: usize = 4;
const IDLE_SLAB_KEEP_BYTES: u64 = 256 * 1024 * 1024;
const REGION_ALIGN_BYTES: u64 = 64;
const MAX_TRANSCODE_THREADS: usize = 4;
const BLOCKS_PER_TRANSCODE_TASK: usize = 4096;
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
    block_bytes: u64,
    time: Duration,
    longest: Duration,
    gpu_regions: u64,
}

impl UploadTotals {
    fn record(&mut self, block_bytes: u64, elapsed: Duration) {
        self.calls += 1;
        self.block_bytes += block_bytes;
        self.time += elapsed;
        self.longest = self.longest.max(elapsed);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BlockFormats {
    etc2: Etc2Format,
    bc: BcFormat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CommandBufferOrigin {
    pool: u64,
    primary: bool,
}

#[derive(Default)]
struct Tracking {
    images: HashMap<u64, BlockFormats>,
    buffer_memory: HashMap<u64, (u64, u64)>,
    mappings: HashMap<u64, (usize, u64)>,
    transcoded: HashMap<u64, Vec<Release>>,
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
    CpuBlocks(vk::Buffer),
    GpuBlocks(gpu::TranscodeRelease),
}

struct StagedCopy {
    buffer: vk::Buffer,
    offset: u64,
    release: Release,
}

struct Host {
    device: ash::Device,
    memory: vk::PhysicalDeviceMemoryProperties,
    cpu_blocks: SlabPool,
    gpu: Option<gpu::GpuTranscoder>,
    uploads: UploadTotals,
}

impl Host {
    unsafe fn stage(
        &mut self,
        formats: BlockFormats,
        region: &vk::BufferImageCopy,
        source: &[u8],
        recording: Option<gpu::Recording>,
    ) -> Option<StagedCopy> {
        if let (Some(transcoder), Some(recording)) = (self.gpu.as_mut(), recording) {
            let staged = unsafe {
                transcoder.stage(
                    &self.device,
                    &self.memory,
                    formats,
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
                    release: Release::GpuBlocks(staged.release),
                });
            }
        }
        let len = transcoded_bytes(formats, region);
        let staged = unsafe {
            self.cpu_blocks
                .stage(&self.device, &self.memory, len as u64)?
        };
        let Some(mapped) = staged.mapped else {
            unsafe { self.cpu_blocks.release(&self.device, staged.slab) };
            return None;
        };
        let staging = unsafe { std::slice::from_raw_parts_mut(mapped as *mut u8, len) };
        transcode_region(formats, source, region, staging);
        Some(StagedCopy {
            buffer: staged.slab,
            offset: staged.offset,
            release: Release::CpuBlocks(staged.slab),
        })
    }

    unsafe fn release(&mut self, releases: Vec<Release>) {
        for release in releases {
            match release {
                Release::CpuBlocks(buffer) => {
                    unsafe { self.cpu_blocks.release(&self.device, buffer) };
                }
                Release::GpuBlocks(release) => {
                    if let Some(transcoder) = self.gpu.as_mut() {
                        unsafe { transcoder.release(&self.device, release) };
                    }
                }
            }
        }
    }

    fn staging_bytes(&self) -> u64 {
        self.cpu_blocks.capacity() + self.gpu.as_ref().map_or(0, gpu::GpuTranscoder::host_bytes)
    }

    fn slabs_added(&self) -> u64 {
        self.cpu_blocks.added + self.gpu.as_ref().map_or(0, gpu::GpuTranscoder::slabs_added)
    }
}

static TRACKING: Mutex<Option<Tracking>> = Mutex::new(None);
static HOST: Mutex<Option<Host>> = Mutex::new(None);

fn with_tracking<R>(f: impl FnOnce(&mut Tracking) -> R) -> Option<R> {
    let mut guard = TRACKING.lock().ok()?;
    Some(f(guard.get_or_insert_with(Tracking::default)))
}

fn with_transcoder(f: impl FnOnce(&mut gpu::GpuTranscoder, &ash::Device)) {
    let Ok(mut host) = HOST.lock() else { return };
    if let Some(Host {
        gpu: Some(transcoder),
        device,
        ..
    }) = host.as_mut()
    {
        f(transcoder, device);
    }
}

fn forget_recordings(command_buffers: &[vk::CommandBuffer]) {
    if command_buffers.is_empty() || !gpu::any_unsubmitted() {
        return;
    }
    with_transcoder(|transcoder, device| unsafe { transcoder.forget(device, command_buffers) });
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

fn needs_emulation(features: &vk::PhysicalDeviceFeatures) -> bool {
    features.texture_compression_etc2 == vk::FALSE && features.texture_compression_bc == vk::TRUE
}

fn emulated(physical_device: vk::PhysicalDevice) -> bool {
    if !enabled() {
        return false;
    }
    let Some(host) = load::<vk::PFN_vkGetPhysicalDeviceFeatures>(&HOST_GET_FEATURES) else {
        return false;
    };
    let mut features = vk::PhysicalDeviceFeatures::default();
    unsafe { host(physical_device, &mut features) };
    needs_emulation(&features)
}

pub(crate) fn enable_stored_formats(
    physical_device: vk::PhysicalDevice,
    features: &mut vk::PhysicalDeviceFeatures,
) {
    if emulated(physical_device) {
        features.texture_compression_etc2 = vk::FALSE;
        features.texture_compression_bc = vk::TRUE;
    }
}

pub(crate) fn device_created(
    instance: vk::Instance,
    physical_device: vk::PhysicalDevice,
    device: vk::Device,
) {
    if !emulated(physical_device) {
        return;
    }
    SUBSTITUTING.store(true, Ordering::Relaxed);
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
    let gpu = match unsafe { gpu::GpuTranscoder::new(&device, &memory, &families) } {
        Ok(transcoder) => {
            tracing::info!("vk-etc2: ETC2 textures are transcoded on the GPU");
            Some(transcoder)
        }
        Err(error) => {
            tracing::warn!(
                %error,
                "vk-etc2: the GPU transcoder could not be built, so ETC2 textures are transcoded on \
                 the CPU"
            );
            None
        }
    };
    let mut cpu_blocks = SlabPool::new(
        Placement::Mapped,
        vk::BufferUsageFlags::TRANSFER_SRC,
        IDLE_SLAB_KEEP_BYTES,
    );
    if gpu.is_none() {
        unsafe { cpu_blocks.prepare(&device, &memory, PREPARED_CPU_SLABS) };
    }
    let host = Host {
        device,
        memory,
        cpu_blocks,
        gpu,
        uploads: UploadTotals::default(),
    };
    if let Ok(mut slot) = HOST.lock() {
        *slot = Some(host);
    }
}

pub(crate) fn device_destroyed() {
    SUBSTITUTING.store(false, Ordering::Relaxed);
    with_tracking(std::mem::take);
    let Ok(mut host) = HOST.lock() else { return };
    let Some(mut host) = host.take() else { return };
    let uploads = &host.uploads;
    if uploads.calls > 0 {
        tracing::info!(
            uploads = uploads.calls,
            transcoded_mib = uploads.block_bytes / BYTES_PER_MIB,
            total_ms = uploads.time.as_millis() as u64,
            longest_us = uploads.longest.as_micros() as u64,
            staging_mib = host.staging_bytes() / BYTES_PER_MIB,
            slabs_added = host.slabs_added(),
            gpu_regions = uploads.gpu_regions,
            device_mib = host
                .gpu
                .as_ref()
                .map_or(0, gpu::GpuTranscoder::device_bytes)
                / BYTES_PER_MIB,
            "vk-etc2: ETC2 uploads on the Vulkan device Roblox destroyed"
        );
    }
    if let Some(mut transcoder) = host.gpu.take() {
        unsafe { transcoder.destroy(&host.device) };
    }
    unsafe { host.cpu_blocks.destroy(&host.device) };
}

unsafe fn free_slab(device: &ash::Device, slab: &Slab) {
    unsafe {
        device.destroy_buffer(slab.buffer, None);
        device.free_memory(slab.memory, None);
    }
}

fn substitute(format: vk::Format) -> Option<(BlockFormats, vk::Format)> {
    let etc2 = Etc2Format::from_vk(format.as_raw())?;
    let srgb = matches!(
        format,
        vk::Format::ETC2_R8G8B8_SRGB_BLOCK | vk::Format::ETC2_R8G8B8A8_SRGB_BLOCK
    );
    let (bc, stored) = match (etc2, srgb) {
        (Etc2Format::Rgb8, false) => (BcFormat::Bc7, vk::Format::BC7_UNORM_BLOCK),
        (Etc2Format::Rgb8, true) => (BcFormat::Bc1, vk::Format::BC1_RGB_SRGB_BLOCK),
        (Etc2Format::Rgba8, false) => (BcFormat::Bc3, vk::Format::BC3_UNORM_BLOCK),
        (Etc2Format::Rgba8, true) => (BcFormat::Bc3, vk::Format::BC3_SRGB_BLOCK),
    };
    Some((BlockFormats { etc2, bc }, stored))
}

fn substitute_on_device(format: vk::Format) -> Option<(BlockFormats, vk::Format)> {
    SUBSTITUTING
        .load(Ordering::Relaxed)
        .then(|| substitute(format))
        .flatten()
}

fn substitute_on(
    physical_device: vk::PhysicalDevice,
    format: vk::Format,
) -> Option<(BlockFormats, vk::Format)> {
    emulated(physical_device)
        .then(|| substitute(format))
        .flatten()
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
        if needs_emulation(features) {
            features.texture_compression_etc2 = vk::TRUE;
            static LOGGED: AtomicBool = AtomicBool::new(false);
            if !LOGGED.swap(true, Ordering::Relaxed) {
                tracing::info!(
                    "vk-etc2: advertising textureCompressionETC2 (stored as BC by Eclipse)"
                );
            }
        } else if features.texture_compression_etc2 == vk::FALSE {
            static WARNED: AtomicBool = AtomicBool::new(false);
            warn_once(
                &WARNED,
                "the GPU stores neither ETC2 nor BC textures, so Roblox keeps its half-size \
                 textures",
            );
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
    let format = substitute_on(physical_device, format).map_or(format, |(_, stored)| stored);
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
    let format = substitute_on(physical_device, format).map_or(format, |(_, stored)| stored);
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
    let Some((formats, stored)) =
        (unsafe { p_create_info.as_ref() }).and_then(|info| substitute_on_device(info.format))
    else {
        return unsafe { host(device, p_create_info, p_allocator, p_image) };
    };
    let mut info = unsafe { *p_create_info };
    info.format = stored;
    let r = unsafe { host(device, &info, p_allocator, p_image) };
    if r == vk::Result::SUCCESS {
        if let Some(image) = unsafe { p_image.as_ref() } {
            with_tracking(|t| t.images.insert(image.as_raw(), formats));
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
    match (unsafe { p_create_info.as_ref() }).and_then(|info| substitute_on_device(info.format)) {
        Some((_, stored)) => {
            let mut info = unsafe { *p_create_info };
            info.format = stored;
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
    let transcoded = with_tracking(|t| {
        t.buffer_memory.remove(&buffer.as_raw());
        t.transcoded.remove(&buffer.as_raw())
    })
    .flatten();
    if let Some(releases) = transcoded {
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
        with_transcoder(|transcoder, device| unsafe { transcoder.end(device, command_buffer) });
    }
    unsafe { host(command_buffer) }
}

fn submit_transcodes_before(queue: vk::Queue, command_buffers: &[vk::CommandBuffer]) {
    static FAILED: AtomicBool = AtomicBool::new(false);
    with_transcoder(|transcoder, device| {
        if let Err(error) = unsafe { transcoder.submit_before(device, queue, command_buffers) } {
            if !FAILED.swap(true, Ordering::Relaxed) {
                tracing::error!(
                    %error,
                    "vk-etc2: submitting ETC2 transcodes failed; those textures stay blank"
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
        submit_transcodes_before(queue, &command_buffers);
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
        submit_transcodes_before(queue, &unsafe {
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
        submit_transcodes_before(queue, &unsafe {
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
    blocks_wide: usize,
    blocks_high: usize,
}

impl RegionLayout {
    fn transcoded_layer_bytes(&self, bc: BcFormat) -> usize {
        self.blocks_wide * self.blocks_high * bc.block_bytes()
    }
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
        blocks_wide: region.image_extent.width.div_ceil(4) as usize,
        blocks_high: region.image_extent.height.div_ceil(4) as usize,
    }
}

fn transcoded_bytes(formats: BlockFormats, region: &vk::BufferImageCopy) -> usize {
    let layout = region_layout(formats.etc2, region);
    layout.transcoded_layer_bytes(formats.bc) * layout.layers
}

fn transcode_region(
    formats: BlockFormats,
    mapped: &[u8],
    region: &vk::BufferImageCopy,
    staging: &mut [u8],
) {
    let layout = region_layout(formats.etc2, region);
    let transcoded_layer_bytes = layout.transcoded_layer_bytes(formats.bc);
    if layout.layer_bytes == 0 || transcoded_layer_bytes == 0 {
        return;
    }
    let layers = mapped
        .chunks_exact(layout.layer_bytes)
        .zip(staging.chunks_exact_mut(transcoded_layer_bytes));
    for (mapped, staging) in layers {
        transcode_layer(formats, mapped, &layout, staging);
    }
}

fn transcode_threads() -> usize {
    static THREADS: OnceLock<usize> = OnceLock::new();
    *THREADS.get_or_init(|| {
        std::thread::available_parallelism()
            .map_or(1, NonZeroUsize::get)
            .min(MAX_TRANSCODE_THREADS)
    })
}

fn transcode_layer(
    formats: BlockFormats,
    mapped: &[u8],
    layout: &RegionLayout,
    staging: &mut [u8],
) {
    let block_rows_per_task = (BLOCKS_PER_TRANSCODE_TASK / layout.blocks_per_row).max(1);
    let mapped_task_bytes =
        block_rows_per_task * layout.blocks_per_row * formats.etc2.block_bytes();
    let staging_task_bytes = block_rows_per_task * layout.blocks_wide * formats.bc.block_bytes();
    let task_count = staging.len().div_ceil(staging_task_bytes);
    let tasks = Mutex::new(
        mapped
            .chunks(mapped_task_bytes)
            .zip(staging.chunks_mut(staging_task_bytes)),
    );
    let transcode_tasks = || loop {
        let task = tasks.lock().unwrap_or_else(PoisonError::into_inner).next();
        let Some((mapped, staging)) = task else {
            break;
        };
        transcode_block_rows(formats, mapped, layout, staging);
    };
    std::thread::scope(|scope| {
        for _ in 1..task_count.min(transcode_threads()) {
            let spawned = std::thread::Builder::new()
                .name("eclipse-etc2".to_owned())
                .spawn_scoped(scope, transcode_tasks);
            if let Err(error) = spawned {
                static LOGGED: AtomicBool = AtomicBool::new(false);
                if !LOGGED.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        %error,
                        "vk-etc2: cannot start an ETC2 transcode thread; \
                         the uploading thread transcodes alone"
                    );
                }
                break;
            }
        }
        transcode_tasks();
    });
}

fn transcode_block_rows(
    formats: BlockFormats,
    mapped: &[u8],
    layout: &RegionLayout,
    staging: &mut [u8],
) {
    let mut block_row = vec![0u8; layout.blocks_per_row * formats.etc2.block_bytes()];
    let block_rows = mapped
        .chunks_exact(block_row.len())
        .zip(staging.chunks_exact_mut(layout.blocks_wide * formats.bc.block_bytes()));
    for (mapped, staging) in block_rows {
        read_mapped(mapped, &mut block_row);
        etc2::transcode(formats.etc2, formats.bc, &block_row, staging);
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
    let formats = with_tracking(|t| t.images.get(&dst_image.as_raw()).copied()).flatten();
    let Some(formats) = formats else {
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
            .map(|region| unsafe { source_bytes(t, src_buffer, formats.etc2, region) })
            .collect();
        (sources, t.recording(command_buffer))
    }) else {
        return;
    };
    let mut copies = Vec::with_capacity(regions.len());
    let mut block_bytes = 0;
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
                let Some(staged) = (unsafe { host.stage(formats, region, source, recording) })
                else {
                    warn_once(
                        &NO_STAGING,
                        "no staging buffer for a transcoded ETC2 upload; that texture stays blank",
                    );
                    continue;
                };
                block_bytes += transcoded_bytes(formats, region) as u64;
                copies.push((region, staged));
            }
            if copies
                .iter()
                .any(|(_, staged)| matches!(staged.release, Release::GpuBlocks(_)))
            {
                unsafe { gpu::wait_for_transcodes(&host.device, command_buffer) };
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
            t.transcoded
                .entry(src_buffer.as_raw())
                .or_default()
                .extend(releases)
        });
        if !UPLOADED.swap(true, Ordering::Relaxed) {
            tracing::info!(
                ?formats,
                "vk-etc2: first ETC2 texture transcoded and uploaded"
            );
        }
    }
    if let Ok(mut host) = HOST.lock() {
        if let Some(host) = host.as_mut() {
            host.uploads.record(block_bytes, started.elapsed());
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

    pub(super) const RGB_AS_BC1: BlockFormats = BlockFormats {
        etc2: Etc2Format::Rgb8,
        bc: BcFormat::Bc1,
    };
    pub(super) const RGB_AS_BC7: BlockFormats = BlockFormats {
        etc2: Etc2Format::Rgb8,
        bc: BcFormat::Bc7,
    };
    pub(super) const RGBA_AS_BC3: BlockFormats = BlockFormats {
        etc2: Etc2Format::Rgba8,
        bc: BcFormat::Bc3,
    };

    fn transcoded(formats: BlockFormats, mapped: &[u8], region: &vk::BufferImageCopy) -> Vec<u8> {
        let mut staging = vec![0u8; transcoded_bytes(formats, region)];
        transcode_region(formats, mapped, region, &mut staging);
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
        assert_eq!(totals.block_bytes, 5136);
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
    fn a_level_shared_between_transcode_tasks_matches_one_pass_over_it() {
        for (formats, width, height, row) in [
            (RGB_AS_BC1, 512, 512, 0),
            (RGB_AS_BC7, 512, 512, 0),
            (RGBA_AS_BC3, 1024, 256, 0),
            (RGBA_AS_BC3, 301, 515, 320),
        ] {
            let region = region(width, height, row, 0, 1);
            let layout = region_layout(formats.etc2, &region);
            assert!(layout.blocks_per_row * layout.block_rows > 2 * BLOCKS_PER_TRANSCODE_TASK);
            let mapped = noise(layout.layer_bytes);
            let mut one_pass = vec![0u8; transcoded_bytes(formats, &region)];
            let block_rows = mapped
                .chunks_exact(layout.blocks_per_row * formats.etc2.block_bytes())
                .zip(one_pass.chunks_exact_mut(layout.blocks_wide * formats.bc.block_bytes()));
            for (etc2_row, stored_row) in block_rows {
                etc2::transcode(formats.etc2, formats.bc, etc2_row, stored_row);
            }
            assert!(
                transcoded(formats, &mapped, &region) == one_pass,
                "{formats:?} {width}x{height} row {row}"
            );
        }
    }

    #[test]
    fn a_transcoded_upload_takes_one_bc_block_for_each_etc2_block() {
        let level = region(2048, 2048, 0, 0, 1);
        for (formats, etc2_bytes_per_stored_byte) in
            [(RGB_AS_BC1, 1), (RGBA_AS_BC3, 1), (RGB_AS_BC7, 2)]
        {
            assert_eq!(
                transcoded_bytes(formats, &level),
                region_layout(formats.etc2, &level).layer_bytes * etc2_bytes_per_stored_byte,
                "{formats:?}"
            );
        }
        assert_eq!(
            transcoded_bytes(RGB_AS_BC1, &region(6, 5, 0, 0, 1)),
            2 * 2 * 8
        );
        assert_eq!(
            transcoded_bytes(RGB_AS_BC7, &region(6, 5, 8, 0, 1)),
            2 * 2 * 16
        );
        assert_eq!(
            transcoded_bytes(RGBA_AS_BC3, &region(8, 8, 16, 12, 6)),
            2 * 2 * 16 * 6
        );
    }

    #[test]
    fn etc2_formats_are_stored_as_bc_formats_of_the_same_colour_space() {
        for (etc2, stored) in [
            (
                vk::Format::ETC2_R8G8B8_UNORM_BLOCK,
                (RGB_AS_BC7, vk::Format::BC7_UNORM_BLOCK),
            ),
            (
                vk::Format::ETC2_R8G8B8_SRGB_BLOCK,
                (RGB_AS_BC1, vk::Format::BC1_RGB_SRGB_BLOCK),
            ),
            (
                vk::Format::ETC2_R8G8B8A8_UNORM_BLOCK,
                (RGBA_AS_BC3, vk::Format::BC3_UNORM_BLOCK),
            ),
            (
                vk::Format::ETC2_R8G8B8A8_SRGB_BLOCK,
                (RGBA_AS_BC3, vk::Format::BC3_SRGB_BLOCK),
            ),
        ] {
            assert_eq!(substitute(etc2), Some(stored));
        }
        assert_eq!(substitute(vk::Format::BC1_RGB_UNORM_BLOCK), None);
    }

    #[test]
    fn only_a_gpu_without_etc2_that_stores_bc_is_emulated() {
        let features = |etc2: bool, bc: bool| vk::PhysicalDeviceFeatures {
            texture_compression_etc2: etc2.into(),
            texture_compression_bc: bc.into(),
            ..Default::default()
        };
        assert!(needs_emulation(&features(false, true)));
        assert!(!needs_emulation(&features(true, true)));
        assert!(!needs_emulation(&features(true, false)));
        assert!(!needs_emulation(&features(false, false)));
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
                layers: 1,
                blocks_wide: 2,
                blocks_high: 2,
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
        assert_eq!((layout.blocks_wide, layout.blocks_high), (2, 2));
    }

    #[test]
    fn padding_blocks_at_the_end_of_each_row_are_left_out() {
        let red = (0xF0u64 << 56).to_be_bytes();
        let blue = (0xFFu64 << 40).to_be_bytes();
        let src = [red, blue, blue, blue, red, red].concat();
        let stored = [red, blue].map(|etc2| {
            let mut block = [0u8; 8];
            etc2::transcode(Etc2Format::Rgb8, BcFormat::Bc1, &etc2, &mut block);
            block
        });
        assert_eq!(
            transcoded(RGB_AS_BC1, &src, &region(4, 8, 12, 0, 1)),
            stored.concat()
        );
    }

    #[test]
    fn tiny_mips_still_take_one_whole_block() {
        let layout = region_layout(Etc2Format::Rgb8, &region(1, 1, 0, 0, 1));
        assert_eq!(layout.layer_bytes, 8);
        let src = (0xF0u64 << 56).to_be_bytes();
        let mut block = [0u8; 8];
        etc2::transcode(Etc2Format::Rgb8, BcFormat::Bc1, &src, &mut block);
        assert_eq!(transcoded(RGB_AS_BC1, &src, &region(1, 1, 0, 0, 1)), block);
    }

    #[test]
    fn every_array_layer_is_transcoded_into_its_own_slice() {
        let red = (0xF0u64 << 56).to_be_bytes();
        let blue = (0xFFu64 << 40).to_be_bytes();
        let src = [red, blue].concat();
        let blocks = transcoded(RGB_AS_BC7, &src, &region(4, 4, 0, 0, 2));
        let stored = [red, blue].map(|etc2| {
            let mut block = [0u8; 16];
            etc2::transcode(Etc2Format::Rgb8, BcFormat::Bc7, &etc2, &mut block);
            block
        });
        assert_ne!(stored[0], stored[1]);
        assert_eq!(blocks, stored.concat());
    }
}
