use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use ash::vk;
use ash::vk::Handle;

use super::{
    decoded_bytes, read_mapped, region_layout, Etc2Format, Placement, SlabPool,
    IDLE_SLAB_KEEP_BYTES,
};

const DECODE_SPV: &[u8] = include_bytes!("../../../shaders/etc2_decode.comp.spv");
const GROUP_BLOCKS: u32 = 8;
const WORD_BYTES: u64 = 4;
const PUSH_BYTES: u32 = 32;
const DECODE_SETS: u32 = 256;
const PREPARED_COMPRESSED_SLABS: usize = 1;
const PREPARED_DECODED_SLABS: usize = 4;
const COMPRESSED_IDLE_KEEP_BYTES: u64 = 64 * 1024 * 1024;

static UNSUBMITTED: AtomicUsize = AtomicUsize::new(0);

pub(super) fn any_unsubmitted() -> bool {
    UNSUBMITTED.load(Ordering::Acquire) > 0
}

pub(super) unsafe fn wait_for_decodes(device: &ash::Device, command_buffer: vk::CommandBuffer) {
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
struct DecodeRegion {
    src_offset: u32,
    src_layer_stride: u32,
    dst_offset: u32,
    dst_layer_stride: u32,
    blocks_per_row: u32,
    width: u32,
    height: u32,
    block_words: u32,
}

impl DecodeRegion {
    fn bytes(&self) -> [u8; PUSH_BYTES as usize] {
        let words = [
            self.src_offset,
            self.src_layer_stride,
            self.dst_offset,
            self.dst_layer_stride,
            self.blocks_per_row,
            self.width,
            self.height,
            self.block_words,
        ];
        let mut bytes = [0; PUSH_BYTES as usize];
        for (chunk, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
            chunk.copy_from_slice(&word.to_ne_bytes());
        }
        bytes
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Decode {
    region: DecodeRegion,
    groups: [u32; 3],
}

impl Decode {
    pub(super) fn new(
        format: Etc2Format,
        region: &vk::BufferImageCopy,
        compressed_offset: u64,
        decoded_offset: u64,
    ) -> Option<Self> {
        let layout = region_layout(format, region);
        let width = region.image_extent.width;
        let height = region.image_extent.height;
        let word = |bytes: u64| {
            bytes
                .is_multiple_of(WORD_BYTES)
                .then(|| u32::try_from(bytes / WORD_BYTES).ok())
                .flatten()
        };
        let decode_region = DecodeRegion {
            src_offset: word(compressed_offset)?,
            src_layer_stride: word(layout.layer_bytes as u64)?,
            dst_offset: word(decoded_offset)?,
            dst_layer_stride: width.checked_mul(height)?,
            blocks_per_row: u32::try_from(layout.blocks_per_row).ok()?,
            width,
            height,
            block_words: word(format.block_bytes() as u64)?,
        };
        Some(Self {
            region: decode_region,
            groups: [
                width.div_ceil(4).div_ceil(GROUP_BLOCKS),
                height.div_ceil(4).div_ceil(GROUP_BLOCKS),
                u32::try_from(layout.layers).ok()?,
            ],
        })
    }
}

pub(super) struct DecodePipeline {
    shader: vk::ShaderModule,
    set_layout: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    descriptors: vk::DescriptorPool,
}

impl DecodePipeline {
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
        let code = ash::util::read_spv(&mut std::io::Cursor::new(DECODE_SPV))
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
        blocks: vk::Buffer,
        texels: vk::Buffer,
    ) -> Result<vk::DescriptorSet, vk::Result> {
        let layouts = [self.set_layout];
        let set = unsafe {
            device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(self.descriptors)
                    .set_layouts(&layouts),
            )
        }?[0];
        let buffers = [blocks, texels].map(|buffer| {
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
            tracing::warn!(%error, "vk-etc2: freeing a decode descriptor set failed");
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
        decode: &Decode,
    ) {
        let [x, y, z] = decode.groups;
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
                &decode.region.bytes(),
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
pub(super) struct DecodeRelease {
    compressed: vk::Buffer,
    decoded: vk::Buffer,
    command_buffer: vk::CommandBuffer,
}

pub(super) struct DecodeStaged {
    pub(super) buffer: vk::Buffer,
    pub(super) offset: u64,
    pub(super) release: DecodeRelease,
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

pub(super) struct GpuDecoder {
    pipeline: DecodePipeline,
    compressed: SlabPool,
    decoded: SlabPool,
    sets: HashMap<(u64, u64), vk::DescriptorSet>,
    pools: HashMap<u32, vk::CommandPool>,
    pairings: HashMap<u64, Pairing>,
    owned: HashMap<u64, Owned>,
    compute_families: Vec<bool>,
}

impl GpuDecoder {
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
        let pipeline = unsafe { DecodePipeline::new(device, DECODE_SETS) }?;
        let mut compressed = SlabPool::new(
            Placement::Mapped,
            vk::BufferUsageFlags::STORAGE_BUFFER,
            COMPRESSED_IDLE_KEEP_BYTES,
        );
        let mut decoded = SlabPool::new(
            Placement::Device,
            vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC,
            IDLE_SLAB_KEEP_BYTES,
        );
        unsafe {
            compressed.prepare(device, memory, PREPARED_COMPRESSED_SLABS);
            decoded.prepare(device, memory, PREPARED_DECODED_SLABS);
        }
        Ok(Self {
            pipeline,
            compressed,
            decoded,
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
        self.decoded.capacity()
    }

    pub(super) fn slabs_added(&self) -> u64 {
        self.compressed.added + self.decoded.added
    }

    pub(super) unsafe fn stage(
        &mut self,
        device: &ash::Device,
        memory: &vk::PhysicalDeviceMemoryProperties,
        format: Etc2Format,
        region: &vk::BufferImageCopy,
        source: &[u8],
        recording: Recording,
    ) -> Option<DecodeStaged> {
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
        let decoded_len = decoded_bytes(format, region) as u64;
        let Some(decoded) = (unsafe { self.decoded.stage(device, memory, decoded_len) }) else {
            unsafe { self.release_slab(device, Placement::Mapped, compressed.slab) };
            return None;
        };
        let prepared =
            Decode::new(format, region, compressed.offset, decoded.offset).and_then(|decode| {
                let set = unsafe { self.set(device, compressed.slab, decoded.slab) }?;
                let ours = unsafe { self.recording(device, recording) }?;
                Some((decode, set, ours))
            });
        let Some((decode, set, ours)) = prepared else {
            unsafe {
                self.release_slab(device, Placement::Mapped, compressed.slab);
                self.release_slab(device, Placement::Device, decoded.slab);
            }
            return None;
        };
        let blocks = unsafe { std::slice::from_raw_parts_mut(mapped as *mut u8, source.len()) };
        read_mapped(source, blocks);
        unsafe { self.pipeline.record(device, ours, set, &decode) };
        if let Some(owned) = self.owned.get_mut(&ours.as_raw()) {
            owned.users += 1;
        }
        Some(DecodeStaged {
            buffer: decoded.slab,
            offset: decoded.offset,
            release: DecodeRelease {
                compressed: compressed.slab,
                decoded: decoded.slab,
                command_buffer: ours,
            },
        })
    }

    unsafe fn set(
        &mut self,
        device: &ash::Device,
        compressed: vk::Buffer,
        decoded: vk::Buffer,
    ) -> Option<vk::DescriptorSet> {
        let key = (compressed.as_raw(), decoded.as_raw());
        if let Some(&set) = self.sets.get(&key) {
            return Some(set);
        }
        let set = unsafe { self.pipeline.descriptor_set(device, compressed, decoded) }
            .inspect_err(|error| {
                tracing::warn!(%error, "vk-etc2: no descriptor set for an ETC2 decode");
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
                tracing::error!(%error, "vk-etc2: ending an ETC2 decode command buffer failed");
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

    pub(super) unsafe fn release(&mut self, device: &ash::Device, release: DecodeRelease) {
        unsafe {
            self.release_slab(device, Placement::Mapped, release.compressed);
            self.release_slab(device, Placement::Device, release.decoded);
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
            Placement::Device => &mut self.decoded,
        };
        let freed = unsafe { pool.release(device, slab) };
        for buffer in freed {
            let raw = buffer.as_raw();
            let stale: Vec<(u64, u64)> = self
                .sets
                .keys()
                .filter(|(compressed, decoded)| *compressed == raw || *decoded == raw)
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
            self.decoded.destroy(device);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::etc2::tests::noise;
    use super::super::decode_region;
    use super::*;
    use crate::graphics::headless_vulkan::HeadlessGpu;

    const COMPRESSED_OFFSET: u64 = 64;
    const DECODED_OFFSET: u64 = 128;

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

    fn gpu_decoded(
        gpu: &HeadlessGpu,
        pipeline: &DecodePipeline,
        format: Etc2Format,
        region: &vk::BufferImageCopy,
        blocks: &[u8],
        decoded_len: usize,
    ) -> Vec<u8> {
        let usage = vk::BufferUsageFlags::STORAGE_BUFFER;
        let (src, src_memory) = gpu.host_buffer(COMPRESSED_OFFSET + blocks.len() as u64, usage);
        let (dst, dst_memory) = gpu.host_buffer(DECODED_OFFSET + decoded_len as u64, usage);
        write(gpu, src_memory, COMPRESSED_OFFSET, blocks);
        write(
            gpu,
            dst_memory,
            0,
            &vec![0xA5; DECODED_OFFSET as usize + decoded_len],
        );
        let decode = Decode::new(format, region, COMPRESSED_OFFSET, DECODED_OFFSET)
            .expect("aligned offsets");
        let set = unsafe { pipeline.descriptor_set(&gpu.device, src, dst) }.expect("descriptors");
        gpu.run(&[], &[], |device, command_buffer| unsafe {
            pipeline.bind(device, command_buffer);
            pipeline.record(device, command_buffer, set, &decode);
        });
        unsafe { pipeline.free_set(&gpu.device, set) };
        let written = gpu.read(dst_memory, DECODED_OFFSET as usize + decoded_len);
        assert!(
            written[..DECODED_OFFSET as usize]
                .iter()
                .all(|&byte| byte == 0xA5),
            "the decoder wrote before its region"
        );
        written[DECODED_OFFSET as usize..].to_vec()
    }

    #[test]
    fn the_gpu_decoder_writes_the_same_texels_as_the_cpu_decoder() {
        let Some(gpu) = headless_gpu() else {
            return;
        };
        let pipeline = unsafe { DecodePipeline::new(&gpu.device, 4) }.expect("decode pipeline");
        for (format, width, height, row_texels, layers) in [
            (Etc2Format::Rgb8, 128, 128, 0, 1),
            (Etc2Format::Rgba8, 128, 128, 0, 1),
            (Etc2Format::Rgb8, 6, 5, 8, 1),
            (Etc2Format::Rgba8, 1, 1, 0, 1),
            (Etc2Format::Rgb8, 13, 7, 20, 2),
            (Etc2Format::Rgba8, 9, 17, 12, 3),
            (Etc2Format::Rgba8, 2, 2, 0, 1),
        ] {
            let region = region(width, height, row_texels, layers);
            let layout = region_layout(format, &region);
            let blocks = noise(layout.layer_bytes * layout.layers);
            let decoded_len = (width * height * 4 * layers) as usize;
            let mut cpu = vec![0; decoded_len];
            decode_region(format, &blocks, &region, &mut cpu);
            let gpu_texels = gpu_decoded(&gpu, &pipeline, format, &region, &blocks, decoded_len);
            let first_difference = cpu.iter().zip(&gpu_texels).position(|(a, b)| a != b);
            assert_eq!(
                first_difference, None,
                "{format:?} {width}x{height} rows of {row_texels} texels, {layers} layers"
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

    fn decoder(gpu: &HeadlessGpu) -> GpuDecoder {
        let families = unsafe {
            gpu.instance
                .get_physical_device_queue_family_properties(gpu.physical_device)
        };
        unsafe { GpuDecoder::new(&gpu.device, &gpu.memory_properties, &families) }.expect("decoder")
    }

    fn headless_gpu() -> Option<HeadlessGpu> {
        HeadlessGpu::new()
            .inspect_err(|error| eprintln!("SKIP: no headless Vulkan device ({error})"))
            .ok()
    }

    #[test]
    fn a_decode_submitted_before_the_engine_upload_fills_the_image_with_the_cpu_texels() {
        let Some(gpu) = headless_gpu() else {
            return;
        };
        let mut decoder = decoder(&gpu);
        let (width, height) = (37, 21);
        let format = Etc2Format::Rgba8;
        let region = region(width, height, 0, 1);
        let layout = region_layout(format, &region);
        let blocks = noise(layout.layer_bytes);
        let texel_bytes = (width * height * 4) as usize;
        let image = gpu.image(
            vk::Format::R8G8B8A8_UNORM,
            width,
            height,
            vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC,
        );
        let (readback, readback_memory) =
            gpu.host_buffer(texel_bytes as u64, vk::BufferUsageFlags::TRANSFER_DST);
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
            decoder.stage(
                device,
                &gpu.memory_properties,
                format,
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
            wait_for_decodes(device, command_buffer);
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
            decoder.end(device, command_buffer);
            decoder
                .submit_before(device, gpu.queue, &[command_buffer])
                .expect("decode submitted");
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
        assert!(decoder.pairings.is_empty(), "the decode was submitted once");
        let mut cpu = vec![0; texel_bytes];
        decode_region(format, &blocks, &region, &mut cpu);
        let uploaded = gpu.read(readback_memory, texel_bytes);
        assert_eq!(
            cpu.iter().zip(&uploaded).position(|(a, b)| a != b),
            None,
            "the image holds the CPU decoder's texels"
        );
        unsafe { decoder.release(device, staged.release) };
        assert!(
            decoder.owned.is_empty(),
            "the decode command buffer is freed"
        );
        engine.destroy(&gpu);
        unsafe { decoder.destroy(device) };
    }

    #[test]
    fn a_recording_reset_before_submission_is_freed_with_its_texels_and_never_submitted() {
        let Some(gpu) = headless_gpu() else {
            return;
        };
        let mut decoder = decoder(&gpu);
        let region = region(8, 8, 0, 1);
        let blocks = noise(region_layout(Etc2Format::Rgb8, &region).layer_bytes);
        let engine = EngineCommands::begin(&gpu);
        let device = &gpu.device;
        let staged = unsafe {
            decoder.stage(
                device,
                &gpu.memory_properties,
                Etc2Format::Rgb8,
                &region,
                &blocks,
                engine.recording(&gpu),
            )
        }
        .expect("staged on the GPU");
        unsafe { decoder.forget(device, &[engine.command_buffer]) };
        assert!(decoder.pairings.is_empty());
        assert_eq!(
            decoder.owned.len(),
            1,
            "its texels still hold the command buffer"
        );
        unsafe {
            decoder
                .submit_before(device, gpu.queue, &[engine.command_buffer])
                .expect("nothing to submit");
            decoder.release(device, staged.release);
        }
        assert!(decoder.owned.is_empty());
        let elsewhere = Recording {
            family: u32::MAX,
            ..engine.recording(&gpu)
        };
        let unsupported = unsafe {
            decoder.stage(
                device,
                &gpu.memory_properties,
                Etc2Format::Rgb8,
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
        unsafe { decoder.destroy(device) };
    }

    #[test]
    fn decodes_need_word_aligned_offsets() {
        let region = region(4, 4, 0, 1);
        assert!(Decode::new(Etc2Format::Rgb8, &region, 2, 0).is_none());
        assert!(Decode::new(Etc2Format::Rgb8, &region, 0, 6).is_none());
        let decode = Decode::new(Etc2Format::Rgba8, &region, 64, 128).expect("aligned");
        assert_eq!(decode.groups, [1, 1, 1]);
        assert_eq!(decode.region.src_offset, 16);
        assert_eq!(decode.region.dst_offset, 32);
        assert_eq!(decode.region.block_words, 4);
    }
}
