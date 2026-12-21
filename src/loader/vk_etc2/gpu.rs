use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use ash::vk;
use ash::vk::Handle;

use super::{
    read_mapped, region_layout, transcoded_bytes, BcFormat, BlockFormats, Placement, SlabPool,
    IDLE_SLAB_KEEP_BYTES,
};

const TRANSCODE_SPV: &[u8] = include_bytes!("../../../shaders/etc2_to_bc.comp.spv");
const GROUP_BLOCKS: u32 = 8;
const WORD_BYTES: u64 = 4;
const PUSH_BYTES: u32 = 36;
const TRANSCODE_SETS: u32 = 256;
const PREPARED_COMPRESSED_SLABS: usize = 1;
const PREPARED_TRANSCODED_SLABS: usize = 4;
const COMPRESSED_IDLE_KEEP_BYTES: u64 = 64 * 1024 * 1024;

static UNSUBMITTED: AtomicUsize = AtomicUsize::new(0);

pub(super) fn any_unsubmitted() -> bool {
    UNSUBMITTED.load(Ordering::Acquire) > 0
}

pub(super) unsafe fn wait_for_transcodes(device: &ash::Device, command_buffer: vk::CommandBuffer) {
    let barrier = vk::MemoryBarrier::default()
        .src_access_mask(vk::AccessFlags::SHADER_WRITE)
        .dst_access_mask(vk::AccessFlags::TRANSFER_READ);
    unsafe {
        device.cmd_pipeline_barrier(
            command_buffer,
            vk::PipelineStageFlags::COMPUTE_SHADER,
            vk::PipelineStageFlags::TRANSFER,
            vk::DependencyFlags::empty(),
            &[barrier],
            &[],
            &[],
        );
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TranscodeRegion {
    src_offset: u32,
    src_layer_stride: u32,
    dst_offset: u32,
    dst_layer_stride: u32,
    src_blocks_per_row: u32,
    blocks_wide: u32,
    blocks_high: u32,
    etc2_block_words: u32,
    bc_format: u32,
}

const fn shader_bc_format(bc: BcFormat) -> u32 {
    match bc {
        BcFormat::Bc1 => 0,
        BcFormat::Bc3 => 1,
        BcFormat::Bc7 => 2,
    }
}

impl TranscodeRegion {
    fn bytes(&self) -> [u8; PUSH_BYTES as usize] {
        let words = [
            self.src_offset,
            self.src_layer_stride,
            self.dst_offset,
            self.dst_layer_stride,
            self.src_blocks_per_row,
            self.blocks_wide,
            self.blocks_high,
            self.etc2_block_words,
            self.bc_format,
        ];
        let mut bytes = [0; PUSH_BYTES as usize];
        for (chunk, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
            chunk.copy_from_slice(&word.to_ne_bytes());
        }
        bytes
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Transcode {
    region: TranscodeRegion,
    groups: [u32; 3],
}

impl Transcode {
    pub(super) fn new(
        formats: BlockFormats,
        region: &vk::BufferImageCopy,
        compressed_offset: u64,
        transcoded_offset: u64,
    ) -> Option<Self> {
        let layout = region_layout(formats.etc2, region);
        let blocks_wide = u32::try_from(layout.blocks_wide).ok()?;
        let blocks_high = u32::try_from(layout.blocks_high).ok()?;
        let word = |bytes: u64| {
            bytes
                .is_multiple_of(WORD_BYTES)
                .then(|| u32::try_from(bytes / WORD_BYTES).ok())
                .flatten()
        };
        let transcode_region = TranscodeRegion {
            src_offset: word(compressed_offset)?,
            src_layer_stride: word(layout.layer_bytes as u64)?,
            dst_offset: word(transcoded_offset)?,
            dst_layer_stride: word(layout.transcoded_layer_bytes(formats.bc) as u64)?,
            src_blocks_per_row: u32::try_from(layout.blocks_per_row).ok()?,
            blocks_wide,
            blocks_high,
            etc2_block_words: word(formats.etc2.block_bytes() as u64)?,
            bc_format: shader_bc_format(formats.bc),
        };
        Some(Self {
            region: transcode_region,
            groups: [
                blocks_wide.div_ceil(GROUP_BLOCKS),
                blocks_high.div_ceil(GROUP_BLOCKS),
                u32::try_from(layout.layers).ok()?,
            ],
        })
    }
}

pub(super) struct TranscodePipeline {
    shader: vk::ShaderModule,
    set_layout: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    descriptors: vk::DescriptorPool,
}

impl TranscodePipeline {
    pub(super) unsafe fn new(device: &ash::Device, sets: u32) -> Result<Self, vk::Result> {
        let mut built = Self {
            shader: vk::ShaderModule::null(),
            set_layout: vk::DescriptorSetLayout::null(),
            layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            descriptors: vk::DescriptorPool::null(),
        };
        match unsafe { built.create(device, sets) } {
            Ok(()) => Ok(built),
            Err(error) => {
                unsafe { built.destroy(device) };
                Err(error)
            }
        }
    }

    unsafe fn create(&mut self, device: &ash::Device, sets: u32) -> Result<(), vk::Result> {
        let code = ash::util::read_spv(&mut std::io::Cursor::new(TRANSCODE_SPV))
            .map_err(|_| vk::Result::ERROR_INVALID_SHADER_NV)?;
        self.shader = unsafe {
            device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)
        }?;
        let bindings = [0, 1].map(|binding| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(binding)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
        });
        self.set_layout = unsafe {
            device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )
        }?;
        let push = [vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::COMPUTE)
            .size(PUSH_BYTES)];
        let set_layouts = [self.set_layout];
        self.layout = unsafe {
            device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&set_layouts)
                    .push_constant_ranges(&push),
                None,
            )
        }?;
        let stage = vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::COMPUTE)
            .module(self.shader)
            .name(c"main");
        let info = vk::ComputePipelineCreateInfo::default()
            .stage(stage)
            .layout(self.layout);
        self.pipeline =
            unsafe { device.create_compute_pipelines(vk::PipelineCache::null(), &[info], None) }
                .map_err(|(_, error)| error)?[0];
        let sizes = [vk::DescriptorPoolSize::default()
            .ty(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(sets * 2)];
        self.descriptors = unsafe {
            device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET)
                    .max_sets(sets)
                    .pool_sizes(&sizes),
                None,
            )
        }?;
        Ok(())
    }

    pub(super) unsafe fn descriptor_set(
        &self,
        device: &ash::Device,
        etc2_blocks: vk::Buffer,
        bc_blocks: vk::Buffer,
    ) -> Result<vk::DescriptorSet, vk::Result> {
        let layouts = [self.set_layout];
        let set = unsafe {
            device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(self.descriptors)
                    .set_layouts(&layouts),
            )
        }?[0];
        let buffers = [etc2_blocks, bc_blocks].map(|buffer| {
            [vk::DescriptorBufferInfo::default()
                .buffer(buffer)
                .range(vk::WHOLE_SIZE)]
        });
        let writes = [0, 1].map(|binding| {
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(binding)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&buffers[binding as usize])
        });
        unsafe { device.update_descriptor_sets(&writes, &[]) };
        Ok(set)
    }

    pub(super) unsafe fn free_set(&self, device: &ash::Device, set: vk::DescriptorSet) {
        if let Err(error) = unsafe { device.free_descriptor_sets(self.descriptors, &[set]) } {
            tracing::warn!(%error, "vk-etc2: freeing a transcode descriptor set failed");
        }
    }

    pub(super) unsafe fn bind(&self, device: &ash::Device, command_buffer: vk::CommandBuffer) {
        unsafe {
            device.cmd_bind_pipeline(
                command_buffer,
                vk::PipelineBindPoint::COMPUTE,
                self.pipeline,
            );
        }
    }

    pub(super) unsafe fn record(
        &self,
        device: &ash::Device,
        command_buffer: vk::CommandBuffer,
        set: vk::DescriptorSet,
        transcode: &Transcode,
    ) {
        let [x, y, z] = transcode.groups;
        unsafe {
            device.cmd_bind_descriptor_sets(
                command_buffer,
                vk::PipelineBindPoint::COMPUTE,
                self.layout,
                0,
                &[set],
                &[],
            );
            device.cmd_push_constants(
                command_buffer,
                self.layout,
                vk::ShaderStageFlags::COMPUTE,
                0,
                &transcode.region.bytes(),
            );
            device.cmd_dispatch(command_buffer, x, y, z);
        }
    }

    pub(super) unsafe fn destroy(&self, device: &ash::Device) {
        unsafe {
            device.destroy_descriptor_pool(self.descriptors, None);
            device.destroy_pipeline(self.pipeline, None);
            device.destroy_pipeline_layout(self.layout, None);
            device.destroy_descriptor_set_layout(self.set_layout, None);
            device.destroy_shader_module(self.shader, None);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Recording {
    pub(super) command_buffer: vk::CommandBuffer,
    pub(super) family: u32,
}

#[derive(Debug)]
pub(super) struct TranscodeRelease {
    compressed: vk::Buffer,
    transcoded: vk::Buffer,
    command_buffer: vk::CommandBuffer,
}

pub(super) struct TranscodeStaged {
    pub(super) buffer: vk::Buffer,
    pub(super) offset: u64,
    pub(super) release: TranscodeRelease,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Recording,
    Ended,
}

#[derive(Clone, Copy, Debug)]
struct Pairing {
    ours: vk::CommandBuffer,
    phase: Phase,
}

struct Owned {
    pool: vk::CommandPool,
    users: usize,
}

pub(super) struct GpuTranscoder {
    pipeline: TranscodePipeline,
    compressed: SlabPool,
    transcoded: SlabPool,
    sets: HashMap<(u64, u64), vk::DescriptorSet>,
    pools: HashMap<u32, vk::CommandPool>,
    pairings: HashMap<u64, Pairing>,
    owned: HashMap<u64, Owned>,
    compute_families: Vec<bool>,
}

impl GpuTranscoder {
    pub(super) unsafe fn new(
        device: &ash::Device,
        memory: &vk::PhysicalDeviceMemoryProperties,
        families: &[vk::QueueFamilyProperties],
    ) -> Result<Self, vk::Result> {
        let compute_families: Vec<bool> = families
            .iter()
            .map(|family| family.queue_flags.contains(vk::QueueFlags::COMPUTE))
            .collect();
        if !compute_families.contains(&true) {
            return Err(vk::Result::ERROR_FEATURE_NOT_PRESENT);
        }
        let pipeline = unsafe { TranscodePipeline::new(device, TRANSCODE_SETS) }?;
        let mut compressed = SlabPool::new(
            Placement::Mapped,
            vk::BufferUsageFlags::STORAGE_BUFFER,
            COMPRESSED_IDLE_KEEP_BYTES,
        );
        let mut transcoded = SlabPool::new(
            Placement::Device,
            vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC,
            IDLE_SLAB_KEEP_BYTES,
        );
        unsafe {
            compressed.prepare(device, memory, PREPARED_COMPRESSED_SLABS);
            transcoded.prepare(device, memory, PREPARED_TRANSCODED_SLABS);
        }
        Ok(Self {
            pipeline,
            compressed,
            transcoded,
            sets: HashMap::new(),
            pools: HashMap::new(),
            pairings: HashMap::new(),
            owned: HashMap::new(),
            compute_families,
        })
    }

    pub(super) fn host_bytes(&self) -> u64 {
        self.compressed.capacity()
    }

    pub(super) fn device_bytes(&self) -> u64 {
        self.transcoded.capacity()
    }

    pub(super) fn slabs_added(&self) -> u64 {
        self.compressed.added + self.transcoded.added
    }

    pub(super) unsafe fn stage(
        &mut self,
        device: &ash::Device,
        memory: &vk::PhysicalDeviceMemoryProperties,
        formats: BlockFormats,
        region: &vk::BufferImageCopy,
        source: &[u8],
        recording: Recording,
    ) -> Option<TranscodeStaged> {
        let computes = self
            .compute_families
            .get(recording.family as usize)
            .copied()
            .unwrap_or(false);
        if !computes {
            return None;
        }
        let compressed = unsafe { self.compressed.stage(device, memory, source.len() as u64) }?;
        let Some(mapped) = compressed.mapped else {
            unsafe { self.release_slab(device, Placement::Mapped, compressed.slab) };
            return None;
        };
        let transcoded_len = transcoded_bytes(formats, region) as u64;
        let Some(transcoded) = (unsafe { self.transcoded.stage(device, memory, transcoded_len) })
        else {
            unsafe { self.release_slab(device, Placement::Mapped, compressed.slab) };
            return None;
        };
        let prepared = Transcode::new(formats, region, compressed.offset, transcoded.offset)
            .and_then(|transcode| {
                let set = unsafe { self.set(device, compressed.slab, transcoded.slab) }?;
                let ours = unsafe { self.recording(device, recording) }?;
                Some((transcode, set, ours))
            });
        let Some((transcode, set, ours)) = prepared else {
            unsafe {
                self.release_slab(device, Placement::Mapped, compressed.slab);
                self.release_slab(device, Placement::Device, transcoded.slab);
            }
            return None;
        };
        let blocks = unsafe { std::slice::from_raw_parts_mut(mapped as *mut u8, source.len()) };
        read_mapped(source, blocks);
        unsafe { self.pipeline.record(device, ours, set, &transcode) };
        if let Some(owned) = self.owned.get_mut(&ours.as_raw()) {
            owned.users += 1;
        }
        Some(TranscodeStaged {
            buffer: transcoded.slab,
            offset: transcoded.offset,
            release: TranscodeRelease {
                compressed: compressed.slab,
                transcoded: transcoded.slab,
                command_buffer: ours,
            },
        })
    }

    unsafe fn set(
        &mut self,
        device: &ash::Device,
        compressed: vk::Buffer,
        transcoded: vk::Buffer,
    ) -> Option<vk::DescriptorSet> {
        let key = (compressed.as_raw(), transcoded.as_raw());
        if let Some(&set) = self.sets.get(&key) {
            return Some(set);
        }
        let set = unsafe { self.pipeline.descriptor_set(device, compressed, transcoded) }
            .inspect_err(|error| {
                tracing::warn!(%error, "vk-etc2: no descriptor set for an ETC2 transcode");
            })
            .ok()?;
        self.sets.insert(key, set);
        Some(set)
    }

    unsafe fn recording(
        &mut self,
        device: &ash::Device,
        recording: Recording,
    ) -> Option<vk::CommandBuffer> {
        let key = recording.command_buffer.as_raw();
        match self.pairings.get(&key) {
            Some(pairing) if pairing.phase == Phase::Recording => return Some(pairing.ours),
            Some(_) => unsafe { self.forget_one(device, key) },
            None => {}
        }
        let pool = match self.pools.get(&recording.family) {
            Some(&pool) => pool,
            None => {
                let info = vk::CommandPoolCreateInfo::default()
                    .flags(vk::CommandPoolCreateFlags::TRANSIENT)
                    .queue_family_index(recording.family);
                let pool = unsafe { device.create_command_pool(&info, None) }.ok()?;
                self.pools.insert(recording.family, pool);
                pool
            }
        };
        let allocate = vk::CommandBufferAllocateInfo::default()
            .command_pool(pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        let ours = unsafe { device.allocate_command_buffers(&allocate) }.ok()?[0];
        let begin = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        if unsafe { device.begin_command_buffer(ours, &begin) }.is_err() {
            unsafe { device.free_command_buffers(pool, &[ours]) };
            return None;
        }
        unsafe { self.pipeline.bind(device, ours) };
        self.owned.insert(ours.as_raw(), Owned { pool, users: 0 });
        self.pairings.insert(
            key,
            Pairing {
                ours,
                phase: Phase::Recording,
            },
        );
        UNSUBMITTED.fetch_add(1, Ordering::AcqRel);
        Some(ours)
    }

    pub(super) unsafe fn end(&mut self, device: &ash::Device, command_buffer: vk::CommandBuffer) {
        let key = command_buffer.as_raw();
        let Some(pairing) = self.pairings.get_mut(&key) else {
            return;
        };
        if pairing.phase != Phase::Recording {
            return;
        }
        match unsafe { device.end_command_buffer(pairing.ours) } {
            Ok(()) => pairing.phase = Phase::Ended,
            Err(error) => {
                tracing::error!(%error, "vk-etc2: ending an ETC2 transcode command buffer failed");
                unsafe { self.forget_one(device, key) };
            }
        }
    }

    pub(super) unsafe fn submit_before(
        &mut self,
        device: &ash::Device,
        queue: vk::Queue,
        command_buffers: &[vk::CommandBuffer],
    ) -> Result<(), vk::Result> {
        let mut ours = Vec::new();
        for command_buffer in command_buffers {
            let key = command_buffer.as_raw();
            if let Some(pairing) = self.pairings.get(&key).copied() {
                if pairing.phase == Phase::Ended {
                    self.pairings.remove(&key);
                    UNSUBMITTED.fetch_sub(1, Ordering::AcqRel);
                    ours.push(pairing.ours);
                }
            }
        }
        if ours.is_empty() {
            return Ok(());
        }
        let batch = vk::SubmitInfo::default().command_buffers(&ours);
        unsafe { device.queue_submit(queue, &[batch], vk::Fence::null()) }
    }

    pub(super) unsafe fn forget(
        &mut self,
        device: &ash::Device,
        command_buffers: &[vk::CommandBuffer],
    ) {
        for command_buffer in command_buffers {
            unsafe { self.forget_one(device, command_buffer.as_raw()) };
        }
    }

    unsafe fn forget_one(&mut self, device: &ash::Device, key: u64) {
        if let Some(pairing) = self.pairings.remove(&key) {
            UNSUBMITTED.fetch_sub(1, Ordering::AcqRel);
            unsafe { self.free_unused(device, pairing.ours) };
        }
    }

    unsafe fn free_unused(&mut self, device: &ash::Device, ours: vk::CommandBuffer) {
        let unused = self
            .owned
            .get(&ours.as_raw())
            .is_some_and(|owned| owned.users == 0);
        if !unused {
            return;
        }
        if let Some(owned) = self.owned.remove(&ours.as_raw()) {
            unsafe { device.free_command_buffers(owned.pool, &[ours]) };
        }
    }

    pub(super) unsafe fn release(&mut self, device: &ash::Device, release: TranscodeRelease) {
        unsafe {
            self.release_slab(device, Placement::Mapped, release.compressed);
            self.release_slab(device, Placement::Device, release.transcoded);
        }
        let ours = release.command_buffer;
        let Some(owned) = self.owned.get_mut(&ours.as_raw()) else {
            return;
        };
        owned.users = owned.users.saturating_sub(1);
        if owned.users > 0 {
            return;
        }
        let paired = self
            .pairings
            .iter()
            .find(|(_, pairing)| pairing.ours == ours)
            .map(|(&key, _)| key);
        match paired {
            Some(key) => unsafe { self.forget_one(device, key) },
            None => unsafe { self.free_unused(device, ours) },
        }
    }

    unsafe fn release_slab(
        &mut self,
        device: &ash::Device,
        placement: Placement,
        slab: vk::Buffer,
    ) {
        let pool = match placement {
            Placement::Mapped => &mut self.compressed,
            Placement::Device => &mut self.transcoded,
        };
        let freed = unsafe { pool.release(device, slab) };
        for buffer in freed {
            let raw = buffer.as_raw();
            let stale: Vec<(u64, u64)> = self
                .sets
                .keys()
                .filter(|(compressed, transcoded)| *compressed == raw || *transcoded == raw)
                .copied()
                .collect();
            for key in stale {
                if let Some(set) = self.sets.remove(&key) {
                    unsafe { self.pipeline.free_set(device, set) };
                }
            }
        }
    }

    pub(super) unsafe fn destroy(&mut self, device: &ash::Device) {
        UNSUBMITTED.fetch_sub(self.pairings.len(), Ordering::AcqRel);
        self.pairings.clear();
        self.owned.clear();
        self.sets.clear();
        unsafe {
            for (_, pool) in self.pools.drain() {
                device.destroy_command_pool(pool, None);
            }
            self.pipeline.destroy(device);
            self.compressed.destroy(device);
            self.transcoded.destroy(device);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::bc::tests::stored_texels;
    use super::super::super::etc2::tests::noise;
    use super::super::tests::{RGBA_AS_BC3, RGB_AS_BC1, RGB_AS_BC7};
    use super::super::{substitute, transcode_region};
    use super::*;
    use crate::graphics::headless_vulkan::HeadlessGpu;

    const COMPRESSED_OFFSET: u64 = 64;
    const TRANSCODED_OFFSET: u64 = 128;

    fn region(width: u32, height: u32, row_texels: u32, layers: u32) -> vk::BufferImageCopy {
        vk::BufferImageCopy {
            buffer_offset: 0,
            buffer_row_length: row_texels,
            buffer_image_height: 0,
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

    fn write(gpu: &HeadlessGpu, memory: vk::DeviceMemory, offset: u64, bytes: &[u8]) {
        unsafe {
            let ptr = gpu
                .device
                .map_memory(
                    memory,
                    offset,
                    bytes.len() as vk::DeviceSize,
                    vk::MemoryMapFlags::empty(),
                )
                .expect("vkMapMemory");
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
            gpu.device.unmap_memory(memory);
        }
    }

    fn gpu_transcoded(
        gpu: &HeadlessGpu,
        pipeline: &TranscodePipeline,
        formats: BlockFormats,
        region: &vk::BufferImageCopy,
        blocks: &[u8],
        transcoded_len: usize,
    ) -> Vec<u8> {
        let usage = vk::BufferUsageFlags::STORAGE_BUFFER;
        let (src, src_memory) = gpu.host_buffer(COMPRESSED_OFFSET + blocks.len() as u64, usage);
        let (dst, dst_memory) = gpu.host_buffer(TRANSCODED_OFFSET + transcoded_len as u64, usage);
        write(gpu, src_memory, COMPRESSED_OFFSET, blocks);
        write(
            gpu,
            dst_memory,
            0,
            &vec![0xA5; TRANSCODED_OFFSET as usize + transcoded_len],
        );
        let transcode = Transcode::new(formats, region, COMPRESSED_OFFSET, TRANSCODED_OFFSET)
            .expect("aligned offsets");
        let set = unsafe { pipeline.descriptor_set(&gpu.device, src, dst) }.expect("descriptors");
        gpu.run(&[], &[], |device, command_buffer| unsafe {
            pipeline.bind(device, command_buffer);
            pipeline.record(device, command_buffer, set, &transcode);
        });
        unsafe { pipeline.free_set(&gpu.device, set) };
        let written = gpu.read(dst_memory, TRANSCODED_OFFSET as usize + transcoded_len);
        assert!(
            written[..TRANSCODED_OFFSET as usize]
                .iter()
                .all(|&byte| byte == 0xA5),
            "the transcoder wrote before its region"
        );
        written[TRANSCODED_OFFSET as usize..].to_vec()
    }

    #[test]
    fn the_gpu_transcoder_writes_the_same_blocks_as_the_cpu_transcoder() {
        let Some(gpu) = headless_gpu() else {
            return;
        };
        let pipeline =
            unsafe { TranscodePipeline::new(&gpu.device, 4) }.expect("transcode pipeline");
        for (formats, width, height, row_texels, layers) in [
            (RGB_AS_BC1, 128, 128, 0, 1),
            (RGBA_AS_BC3, 128, 128, 0, 1),
            (RGB_AS_BC7, 128, 128, 0, 1),
            (RGB_AS_BC1, 6, 5, 8, 1),
            (RGBA_AS_BC3, 1, 1, 0, 1),
            (RGB_AS_BC7, 13, 7, 20, 2),
            (RGBA_AS_BC3, 9, 17, 12, 3),
            (RGB_AS_BC7, 2, 2, 0, 1),
        ] {
            let region = region(width, height, row_texels, layers);
            let layout = region_layout(formats.etc2, &region);
            let blocks = noise(layout.layer_bytes * layout.layers);
            let transcoded_len = transcoded_bytes(formats, &region);
            let mut cpu = vec![0; transcoded_len];
            transcode_region(formats, &blocks, &region, &mut cpu);
            let gpu_blocks =
                gpu_transcoded(&gpu, &pipeline, formats, &region, &blocks, transcoded_len);
            let first_difference = cpu.iter().zip(&gpu_blocks).position(|(a, b)| a != b);
            assert_eq!(
                first_difference, None,
                "{formats:?} {width}x{height} rows of {row_texels} texels, {layers} layers"
            );
        }
        unsafe { pipeline.destroy(&gpu.device) };
    }

    fn layout_barrier(
        device: &ash::Device,
        command_buffer: vk::CommandBuffer,
        image: vk::Image,
        from: vk::ImageLayout,
        to: vk::ImageLayout,
    ) {
        let barrier = vk::ImageMemoryBarrier::default()
            .old_layout(from)
            .new_layout(to)
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::TRANSFER_READ | vk::AccessFlags::TRANSFER_WRITE)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(image)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            });
        unsafe {
            device.cmd_pipeline_barrier(
                command_buffer,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[barrier],
            );
        }
    }

    struct EngineCommands {
        pool: vk::CommandPool,
        command_buffer: vk::CommandBuffer,
    }

    impl EngineCommands {
        fn begin(gpu: &HeadlessGpu) -> Self {
            let info = vk::CommandPoolCreateInfo::default()
                .flags(vk::CommandPoolCreateFlags::TRANSIENT)
                .queue_family_index(gpu.queue_family);
            let pool = unsafe { gpu.device.create_command_pool(&info, None) }.expect("pool");
            let allocate = vk::CommandBufferAllocateInfo::default()
                .command_pool(pool)
                .level(vk::CommandBufferLevel::PRIMARY)
                .command_buffer_count(1);
            let command_buffer =
                unsafe { gpu.device.allocate_command_buffers(&allocate) }.expect("buffer")[0];
            let begin = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            unsafe { gpu.device.begin_command_buffer(command_buffer, &begin) }.expect("begin");
            Self {
                pool,
                command_buffer,
            }
        }

        fn recording(&self, gpu: &HeadlessGpu) -> Recording {
            Recording {
                command_buffer: self.command_buffer,
                family: gpu.queue_family,
            }
        }

        fn destroy(self, gpu: &HeadlessGpu) {
            unsafe { gpu.device.destroy_command_pool(self.pool, None) };
        }
    }

    fn transcoder(gpu: &HeadlessGpu) -> GpuTranscoder {
        let families = unsafe {
            gpu.instance
                .get_physical_device_queue_family_properties(gpu.physical_device)
        };
        unsafe { GpuTranscoder::new(&gpu.device, &gpu.memory_properties, &families) }
            .expect("transcoder")
    }

    fn headless_gpu() -> Option<HeadlessGpu> {
        HeadlessGpu::new()
            .inspect_err(|error| eprintln!("SKIP: no headless Vulkan device ({error})"))
            .ok()
    }

    #[test]
    fn a_transcode_submitted_before_the_engine_upload_fills_the_image_with_the_cpu_blocks() {
        let Some(gpu) = headless_gpu() else {
            return;
        };
        let mut transcoder = transcoder(&gpu);
        let (width, height) = (37, 21);
        let formats = RGBA_AS_BC3;
        let region = region(width, height, 0, 1);
        let layout = region_layout(formats.etc2, &region);
        let blocks = noise(layout.layer_bytes);
        let block_bytes = transcoded_bytes(formats, &region);
        let image = gpu.image(
            vk::Format::BC3_UNORM_BLOCK,
            width,
            height,
            vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC,
        );
        let (readback, readback_memory) =
            gpu.host_buffer(block_bytes as u64, vk::BufferUsageFlags::TRANSFER_DST);
        let engine = EngineCommands::begin(&gpu);
        let device = &gpu.device;
        let command_buffer = engine.command_buffer;
        layout_barrier(
            device,
            command_buffer,
            image,
            vk::ImageLayout::UNDEFINED,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
        );
        let staged = unsafe {
            transcoder.stage(
                device,
                &gpu.memory_properties,
                formats,
                &region,
                &blocks,
                engine.recording(&gpu),
            )
        }
        .expect("staged on the GPU");
        let upload = vk::BufferImageCopy {
            buffer_offset: staged.offset,
            ..region
        };
        let readback_region = vk::BufferImageCopy {
            buffer_row_length: 0,
            ..region
        };
        unsafe {
            wait_for_transcodes(device, command_buffer);
            device.cmd_copy_buffer_to_image(
                command_buffer,
                staged.buffer,
                image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[vk::BufferImageCopy {
                    buffer_row_length: 0,
                    ..upload
                }],
            );
        }
        layout_barrier(
            device,
            command_buffer,
            image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
        );
        unsafe {
            device.cmd_copy_image_to_buffer(
                command_buffer,
                image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                readback,
                &[readback_region],
            );
            device.end_command_buffer(command_buffer).expect("end");
            transcoder.end(device, command_buffer);
            transcoder
                .submit_before(device, gpu.queue, &[command_buffer])
                .expect("transcode submitted");
            let fence = device
                .create_fence(&vk::FenceCreateInfo::default(), None)
                .expect("fence");
            let engine_buffers = [command_buffer];
            device
                .queue_submit(
                    gpu.queue,
                    &[vk::SubmitInfo::default().command_buffers(&engine_buffers)],
                    fence,
                )
                .expect("engine submitted");
            device
                .wait_for_fences(&[fence], true, u64::MAX)
                .expect("engine done");
            device.destroy_fence(fence, None);
        }
        assert!(
            transcoder.pairings.is_empty(),
            "the transcode was submitted once"
        );
        let mut cpu = vec![0; block_bytes];
        transcode_region(formats, &blocks, &region, &mut cpu);
        let uploaded = gpu.read(readback_memory, block_bytes);
        assert_eq!(
            cpu.iter().zip(&uploaded).position(|(a, b)| a != b),
            None,
            "the image holds the CPU transcoder's blocks"
        );
        unsafe { transcoder.release(device, staged.release) };
        assert!(
            transcoder.owned.is_empty(),
            "the transcode command buffer is freed"
        );
        engine.destroy(&gpu);
        unsafe { transcoder.destroy(device) };
    }

    #[test]
    fn a_recording_reset_before_submission_is_freed_with_its_blocks_and_never_submitted() {
        let Some(gpu) = headless_gpu() else {
            return;
        };
        let mut transcoder = transcoder(&gpu);
        let region = region(8, 8, 0, 1);
        let blocks = noise(region_layout(RGB_AS_BC1.etc2, &region).layer_bytes);
        let engine = EngineCommands::begin(&gpu);
        let device = &gpu.device;
        let staged = unsafe {
            transcoder.stage(
                device,
                &gpu.memory_properties,
                RGB_AS_BC1,
                &region,
                &blocks,
                engine.recording(&gpu),
            )
        }
        .expect("staged on the GPU");
        unsafe { transcoder.forget(device, &[engine.command_buffer]) };
        assert!(transcoder.pairings.is_empty());
        assert_eq!(
            transcoder.owned.len(),
            1,
            "its blocks still hold the command buffer"
        );
        unsafe {
            transcoder
                .submit_before(device, gpu.queue, &[engine.command_buffer])
                .expect("nothing to submit");
            transcoder.release(device, staged.release);
        }
        assert!(transcoder.owned.is_empty());
        let elsewhere = Recording {
            family: u32::MAX,
            ..engine.recording(&gpu)
        };
        let unsupported = unsafe {
            transcoder.stage(
                device,
                &gpu.memory_properties,
                RGB_AS_BC1,
                &region,
                &blocks,
                elsewhere,
            )
        };
        assert!(
            unsupported.is_none(),
            "a queue family without compute keeps the CPU path"
        );
        engine.destroy(&gpu);
        unsafe { transcoder.destroy(device) };
    }

    #[test]
    fn the_gpu_reads_stored_blocks_as_the_texels_their_encoder_chose() {
        const SIDE: u32 = 64;
        const DECODER_ROUNDING_LATITUDE: i32 = 9;
        let Some(gpu) = headless_gpu() else {
            return;
        };
        let region = region(SIDE, SIDE, 0, 1);
        let transfers = vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC;
        for (formats, stored_format, tolerance) in [
            (
                RGB_AS_BC1,
                vk::Format::BC1_RGB_UNORM_BLOCK,
                DECODER_ROUNDING_LATITUDE,
            ),
            (
                RGBA_AS_BC3,
                vk::Format::BC3_UNORM_BLOCK,
                DECODER_ROUNDING_LATITUDE,
            ),
            (RGB_AS_BC7, vk::Format::BC7_UNORM_BLOCK, 0),
        ] {
            let etc2 = noise(region_layout(formats.etc2, &region).layer_bytes);
            let mut stored = vec![0; transcoded_bytes(formats, &region)];
            transcode_region(formats, &etc2, &region, &mut stored);
            let (upload, upload_memory) =
                gpu.host_buffer(stored.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC);
            write(&gpu, upload_memory, 0, &stored);
            let texel_bytes = (SIDE * SIDE * 4) as usize;
            let (readback, readback_memory) =
                gpu.host_buffer(texel_bytes as u64, vk::BufferUsageFlags::TRANSFER_DST);
            let blocks = gpu.image(stored_format, SIDE, SIDE, transfers);
            let texels = gpu.image(vk::Format::R8G8B8A8_UNORM, SIDE, SIDE, transfers);
            let whole = [
                vk::Offset3D::default(),
                vk::Offset3D {
                    x: SIDE as i32,
                    y: SIDE as i32,
                    z: 1,
                },
            ];
            let blit = vk::ImageBlit {
                src_subresource: region.image_subresource,
                src_offsets: whole,
                dst_subresource: region.image_subresource,
                dst_offsets: whole,
            };
            gpu.run(&[], &[], |device, command_buffer| unsafe {
                for image in [blocks, texels] {
                    layout_barrier(
                        device,
                        command_buffer,
                        image,
                        vk::ImageLayout::UNDEFINED,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    );
                }
                device.cmd_copy_buffer_to_image(
                    command_buffer,
                    upload,
                    blocks,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[region],
                );
                layout_barrier(
                    device,
                    command_buffer,
                    blocks,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                );
                device.cmd_blit_image(
                    command_buffer,
                    blocks,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    texels,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[blit],
                    vk::Filter::NEAREST,
                );
                layout_barrier(
                    device,
                    command_buffer,
                    texels,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                );
                device.cmd_copy_image_to_buffer(
                    command_buffer,
                    texels,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    readback,
                    &[region],
                );
            });
            let read = gpu.read(readback_memory, texel_bytes);
            let blocks_per_row = (SIDE / 4) as usize;
            let stored_blocks = stored.chunks_exact(formats.bc.block_bytes()).enumerate();
            for (block, stored_block) in stored_blocks {
                let chosen = stored_texels(formats.bc, stored_block);
                let (bx, by) = (block % blocks_per_row, block / blocks_per_row);
                for (i, chosen) in chosen.iter().enumerate() {
                    let (x, y) = (bx * 4 + i % 4, by * 4 + i / 4);
                    let at = (y * SIDE as usize + x) * 4;
                    let read = &read[at..at + 4];
                    let off = (0..4)
                        .map(|c| (i32::from(read[c]) - i32::from(chosen[c])).abs())
                        .fold(0, i32::max);
                    assert!(
                        off <= tolerance,
                        "{formats:?} texel {x},{y}: the GPU reads {read:?}, not {chosen:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_stored_texture_needs_at_most_twice_the_memory_roblox_counts() {
        let Some(gpu) = headless_gpu() else {
            return;
        };
        let (side, levels) = (2048u32, 12);
        for (etc2, stored_bytes_per_counted_byte) in [
            (vk::Format::ETC2_R8G8B8_SRGB_BLOCK, 1),
            (vk::Format::ETC2_R8G8B8_UNORM_BLOCK, 2),
            (vk::Format::ETC2_R8G8B8A8_SRGB_BLOCK, 1),
            (vk::Format::ETC2_R8G8B8A8_UNORM_BLOCK, 1),
        ] {
            let (formats, stored) = substitute(etc2).expect("an emulated format");
            let info = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(stored)
                .extent(vk::Extent3D {
                    width: side,
                    height: side,
                    depth: 1,
                })
                .mip_levels(levels)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::OPTIMAL)
                .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST)
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::UNDEFINED);
            let image = unsafe { gpu.device.create_image(&info, None) }.expect("stored image");
            let needed = unsafe { gpu.device.get_image_memory_requirements(image) }.size;
            unsafe { gpu.device.destroy_image(image, None) };
            let etc2_bytes: u64 = (0..levels)
                .map(|level| {
                    let blocks = u64::from((side >> level).max(1).div_ceil(4));
                    blocks * blocks * formats.etc2.block_bytes() as u64
                })
                .sum();
            let allowed = stored_bytes_per_counted_byte * (etc2_bytes + etc2_bytes / 4);
            assert!(
                needed <= allowed,
                "{etc2:?} is stored in {needed} bytes but Roblox counts {etc2_bytes}"
            );
        }
    }

    #[test]
    fn transcodes_need_word_aligned_offsets() {
        let region = region(4, 4, 0, 1);
        assert!(Transcode::new(RGB_AS_BC1, &region, 2, 0).is_none());
        assert!(Transcode::new(RGB_AS_BC1, &region, 0, 6).is_none());
        let transcode = Transcode::new(RGBA_AS_BC3, &region, 64, 128).expect("aligned");
        assert_eq!(transcode.groups, [1, 1, 1]);
        assert_eq!(transcode.region.src_offset, 16);
        assert_eq!(transcode.region.dst_offset, 32);
        assert_eq!(transcode.region.etc2_block_words, 4);
    }
}
