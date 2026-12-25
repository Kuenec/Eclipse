use std::ffi::c_void;
use std::fs::File;
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use rustix::mm::{mmap, mmap_anonymous, mprotect, munmap, MapFlags, MprotectFlags, ProtFlags};

use super::elf::{ElfError, ElfImage, LoadSegment, RelroSegment, PF_R, PF_W, PF_X};
use super::reloc::{self, RelocError, RelocImage, RelocKind, SymbolResolver};
use super::resolve::{Scope, ScopedResolver};
use super::tls::{TlsLayout, TlsResolver};
use crate::abi::Abi;

extern "C" {
    fn eclipse_sync_icache(begin: *mut c_void, end: *mut c_void);
}

#[derive(Debug)]
pub enum MapError {
    NoLoadSegments,

    SpanOverflow(&'static str),

    SegmentOutOfFile(u64),

    FileSizeExceedsMemSize(u64, u64),

    Os(rustix::io::Errno),

    Reloc(RelocError),

    UnsupportedRelocation {
        abi: Abi,
        kind: RelocKind,
        offset: u64,
    },

    SegmentsSharePage {
        page_size: u64,
        first: u64,
        second: u64,
    },

    RelocationDecode {
        table: &'static str,
        error: ElfError,
    },
}

impl std::fmt::Display for MapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoLoadSegments => write!(f, "ELF image has no PT_LOAD segments to map"),
            Self::SpanOverflow(what) => write!(f, "PT_LOAD layout arithmetic overflowed: {what}"),
            Self::SegmentOutOfFile(off) => {
                write!(
                    f,
                    "PT_LOAD at file offset {off:#x} extends past the file bytes"
                )
            }
            Self::FileSizeExceedsMemSize(fz, mz) => {
                write!(f, "PT_LOAD p_filesz {fz:#x} exceeds p_memsz {mz:#x}")
            }
            Self::Os(e) => write!(f, "memory-mapping syscall failed: {e}"),
            Self::Reloc(e) => write!(f, "base relocation failed: {e}"),
            Self::UnsupportedRelocation { abi, kind, offset } => write!(
                f,
                "{} relocation {kind} at {offset:#x} is not supported by the engine loader",
                abi.label()
            ),
            Self::SegmentsSharePage {
                page_size,
                first,
                second,
            } => write!(
                f,
                "the PT_LOAD segments at {first:#x} and {second:#x} have different permissions \
                 but share one {} KiB page of this kernel",
                page_size / 1024
            ),
            Self::RelocationDecode { table, error } => {
                write!(f, "decoding the {table} relocation table failed: {error}")
            }
        }
    }
}

impl std::error::Error for MapError {}

impl From<RelocError> for MapError {
    fn from(e: RelocError) -> Self {
        Self::Reloc(e)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MapStats {
    pub segments_mapped: usize,

    pub relative_applied: usize,

    pub relr_applied: usize,

    pub skipped_by_type: usize,

    pub icache_sync: Duration,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SymbolRelocStats {
    pub glob_dat_applied: usize,

    pub jump_slot_applied: usize,

    pub abs64_applied: usize,

    pub resolved_nonnull: usize,

    pub deferred: usize,
}

impl SymbolRelocStats {
    pub fn total_applied(&self) -> usize {
        self.glob_dat_applied + self.jump_slot_applied + self.abs64_applied
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TlsRelocStats {
    pub tpoff64_applied: usize,

    pub deferred: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PartialSymbolStats {
    pub applied_nonnull: usize,

    pub applied_weak_zero: usize,

    pub unresolved_strong: usize,

    pub unresolved: Vec<String>,
}

const HUGE_PAGE_BYTES: usize = 2 * 1024 * 1024;

fn page_floor(addr: u64, page: u64) -> u64 {
    addr & !(page - 1)
}

fn page_ceil(addr: u64, page: u64) -> Option<u64> {
    addr.checked_add(page - 1).map(|a| a & !(page - 1))
}

fn page_span(seg: &LoadSegment, page: u64) -> Result<(u64, u64), MapError> {
    let end = seg
        .vaddr
        .checked_add(seg.mem_size)
        .ok_or(MapError::SpanOverflow("vaddr + memsz"))?;
    let end = page_ceil(end, page).ok_or(MapError::SpanOverflow("segment end ceil"))?;
    Ok((page_floor(seg.vaddr, page), end))
}

fn reject_shared_pages(loads: &[LoadSegment], page: u64) -> Result<(), MapError> {
    for (index, first) in loads.iter().enumerate() {
        let (first_start, first_end) = page_span(first, page)?;
        for second in &loads[index + 1..] {
            let (second_start, second_end) = page_span(second, page)?;
            if first.flags != second.flags && first_start < second_end && second_start < first_end {
                return Err(MapError::SegmentsSharePage {
                    page_size: page,
                    first: first.vaddr,
                    second: second.vaddr,
                });
            }
        }
    }
    Ok(())
}

fn stays_as_in_the_file(seg: &LoadSegment, page: u64) -> bool {
    seg.flags & PF_W == 0
        && seg.file_size == seg.mem_size
        && seg.vaddr % page == seg.file_offset % page
}

fn code_fits_huge_pages(seg: &LoadSegment, page: u64) -> bool {
    let huge_page = HUGE_PAGE_BYTES as u64;
    seg.flags & PF_X != 0
        && stays_as_in_the_file(seg, page)
        && seg.file_size >= huge_page
        && seg.vaddr % huge_page == seg.file_offset % huge_page
}

fn reserve_span(span: usize, page: u64) -> Result<NonNull<u8>, MapError> {
    let page = usize::try_from(page).map_err(|_| MapError::SpanOverflow("page as usize"))?;
    let alignment = if span >= HUGE_PAGE_BYTES {
        HUGE_PAGE_BYTES
    } else {
        page
    };
    let padding = alignment - page;
    let reserved = span
        .checked_add(padding)
        .ok_or(MapError::SpanOverflow("span + alignment"))?;
    let start = unsafe {
        mmap_anonymous(
            std::ptr::null_mut(),
            reserved,
            ProtFlags::empty(),
            MapFlags::PRIVATE,
        )
    }
    .map_err(MapError::Os)?
    .cast::<u8>();
    let before = start.align_offset(alignment);
    let after = padding - before;
    unsafe {
        let base = start.add(before);
        if before > 0 {
            munmap(start.cast(), before).map_err(MapError::Os)?;
        }
        if after > 0 {
            munmap(base.add(span).cast(), after).map_err(MapError::Os)?;
        }
        NonNull::new(base).ok_or(MapError::Os(rustix::io::Errno::NOMEM))
    }
}

fn prot_of(flags: u32) -> ProtFlags {
    let mut p = ProtFlags::empty();
    if flags & PF_R != 0 {
        p |= ProtFlags::READ;
    }
    if flags & PF_W != 0 {
        p |= ProtFlags::WRITE;
    }
    if flags & PF_X != 0 {
        p |= ProtFlags::EXEC;
    }
    p
}

pub struct MappedObject {
    base: NonNull<u8>,

    span: usize,

    static_tls_offset: i64,
}

unsafe impl Send for MappedObject {}
unsafe impl Sync for MappedObject {}

impl MappedObject {
    pub fn map_and_relocate(
        img: &ElfImage<'_>,
        file: &File,
        bytes: &[u8],
        page_size: u64,
    ) -> Result<(Self, MapStats), MapError> {
        if img.loads.is_empty() {
            return Err(MapError::NoLoadSegments);
        }

        let mut max_end: u64 = 0;
        for s in &img.loads {
            if s.file_size > s.mem_size {
                return Err(MapError::FileSizeExceedsMemSize(s.file_size, s.mem_size));
            }
            let end = s
                .vaddr
                .checked_add(s.mem_size)
                .ok_or(MapError::SpanOverflow("vaddr + memsz"))?;
            max_end = max_end.max(end);
        }
        reject_shared_pages(&img.loads, page_size)?;
        let span_u64 = page_ceil(max_end, page_size).ok_or(MapError::SpanOverflow("memsz ceil"))?;
        let span =
            usize::try_from(span_u64).map_err(|_| MapError::SpanOverflow("span as usize"))?;
        if span == 0 {
            return Err(MapError::NoLoadSegments);
        }

        let base = reserve_span(span, page_size)?;
        let load_base = base.as_ptr() as u64;

        let mut obj = MappedObject {
            base,
            span,
            static_tls_offset: 0,
        };

        for seg in &img.loads {
            if stays_as_in_the_file(seg, page_size) {
                obj.map_segment(file, bytes.len(), seg, page_size)?;
            } else {
                obj.copy_segment(bytes, seg, page_size)?;
            }
        }

        let relas = img
            .relocations()
            .map_err(|error| MapError::RelocationDecode {
                table: "RELA",
                error,
            })?;
        let relr = img.relr().map_err(|error| MapError::RelocationDecode {
            table: "RELR",
            error,
        })?;

        let mut stats = MapStats {
            segments_mapped: img.loads.len(),
            ..Default::default()
        };

        let mut relative: Vec<reloc::Rela> = Vec::new();
        for r in &relas {
            if r.kind == RelocKind::Relative {
                relative.push(*r);
            } else {
                stats.skipped_by_type += 1;
            }
        }
        stats.relative_applied = relative.len();

        stats.relr_applied = count_relr_targets(&relr);

        let relr_runtime: Vec<u64> = relr
            .iter()
            .map(|&w| {
                if w & 1 == 0 {
                    w.wrapping_add(load_base)
                } else {
                    w
                }
            })
            .collect();

        {
            let base_addr = load_base;
            let tls_off = obj.static_tls_offset;

            let bytes = unsafe { obj.image_bytes() };
            let mut image = reloc::SliceImage::new(img.abi, base_addr, tls_off, bytes);
            reloc::apply_rela(&mut image, &NullResolver, &relative)?;
            reloc::apply_relr(&mut image, &relr_runtime)?;
        }

        let icache_start = Instant::now();
        for seg in img.loads.iter().filter(|seg| seg.flags & PF_X != 0) {
            obj.sync_instruction_cache(seg)?;
        }
        stats.icache_sync = icache_start.elapsed();

        for seg in &img.loads {
            obj.protect_segment(seg, page_size)?;
        }
        for seg in &img.loads {
            if code_fits_huge_pages(seg, page_size) {
                obj.gather_into_huge_pages(seg, page_size)?;
            }
        }

        Ok((obj, stats))
    }

    pub fn relocate_symbols(
        &mut self,
        img: &ElfImage<'_>,
        scope: &Scope,
        page_size: u64,
    ) -> Result<SymbolRelocStats, MapError> {
        let relas = img
            .relocations()
            .map_err(|error| MapError::RelocationDecode {
                table: "RELA",
                error,
            })?;
        let mut symbol_relas: Vec<reloc::Rela> = Vec::new();
        let mut stats = SymbolRelocStats::default();
        for r in &relas {
            match r.kind {
                RelocKind::GlobDat => {
                    stats.glob_dat_applied += 1;
                    symbol_relas.push(*r);
                }
                RelocKind::JumpSlot => {
                    stats.jump_slot_applied += 1;
                    symbol_relas.push(*r);
                }
                RelocKind::Abs64 => {
                    stats.abs64_applied += 1;
                    symbol_relas.push(*r);
                }
                RelocKind::TpOff64 | RelocKind::IRelative => stats.deferred += 1,

                RelocKind::None | RelocKind::Relative => {}

                kind @ RelocKind::Unsupported(_) => {
                    return Err(MapError::UnsupportedRelocation {
                        abi: img.abi,
                        kind,
                        offset: r.offset,
                    })
                }
            }
        }

        let resolver = ScopedResolver::new(scope, &img.dynsyms);
        let load_base = self.load_base();
        let tls_off = self.static_tls_offset;

        for seg in &img.loads {
            self.mprotect_segment_pages(seg, page_size, ProtFlags::READ | ProtFlags::WRITE)?;
        }

        let resolved_nonnull = {
            let bytes = unsafe { self.image_bytes() };
            let mut image = reloc::SliceImage::new(img.abi, load_base, tls_off, bytes);
            reloc::apply_rela(&mut image, &resolver, &symbol_relas)?;

            let mut nonnull = 0usize;
            for r in &symbol_relas {
                let off = usize::try_from(r.offset)
                    .map_err(|_| MapError::SpanOverflow("reloc offset as usize"))?;
                if image.read_u64(off)? != 0 {
                    nonnull += 1;
                }
            }
            nonnull
        };
        stats.resolved_nonnull = resolved_nonnull;

        self.restore_protection(img, page_size)?;

        Ok(stats)
    }

    pub fn relocate_symbols_partial(
        &mut self,
        img: &ElfImage<'_>,
        scope: &Scope,
        page_size: u64,
    ) -> Result<PartialSymbolStats, MapError> {
        let relas = img
            .relocations()
            .map_err(|error| MapError::RelocationDecode {
                table: "RELA",
                error,
            })?;

        let resolver = ScopedResolver::new(scope, &img.dynsyms);
        let mut to_apply: Vec<reloc::Rela> = Vec::new();
        let mut stats = PartialSymbolStats::default();
        let mut unresolved_names: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        for r in &relas {
            match r.kind {
                RelocKind::GlobDat | RelocKind::JumpSlot | RelocKind::Abs64 => {
                    match resolver.resolve_symbol(r.sym_index) {
                        Some(0) => {
                            stats.applied_weak_zero += 1;
                            to_apply.push(*r);
                        }
                        Some(_) => {
                            stats.applied_nonnull += 1;
                            to_apply.push(*r);
                        }
                        None => {
                            stats.unresolved_strong += 1;
                            let name = img
                                .dynsyms
                                .get(r.sym_index as usize)
                                .map(|s| s.name.clone())
                                .unwrap_or_default();
                            if !name.is_empty() {
                                unresolved_names.insert(name);
                            }
                        }
                    }
                }
                RelocKind::None | RelocKind::Relative => {}
                kind @ (RelocKind::TpOff64 | RelocKind::IRelative | RelocKind::Unsupported(_)) => {
                    return Err(MapError::UnsupportedRelocation {
                        abi: img.abi,
                        kind,
                        offset: r.offset,
                    })
                }
            }
        }
        stats.unresolved = unresolved_names.into_iter().collect();

        let load_base = self.load_base();
        let tls_off = self.static_tls_offset;

        for seg in &img.loads {
            self.mprotect_segment_pages(seg, page_size, ProtFlags::READ | ProtFlags::WRITE)?;
        }
        {
            let bytes = unsafe { self.image_bytes() };
            let mut image = reloc::SliceImage::new(img.abi, load_base, tls_off, bytes);
            for r in &to_apply {
                reloc::apply_one(&mut image, &resolver, r)?;
            }
        }
        self.restore_protection(img, page_size)?;

        Ok(stats)
    }

    pub fn relocate_tls<R: reloc::SymbolResolver>(
        &mut self,
        img: &ElfImage<'_>,
        inner: &R,
        layout: &TlsLayout,
        own_tp_offset: Option<i64>,
        page_size: u64,
    ) -> Result<TlsRelocStats, MapError> {
        let relas = img
            .relocations()
            .map_err(|error| MapError::RelocationDecode {
                table: "RELA",
                error,
            })?;
        let mut tls_relas: Vec<reloc::Rela> = Vec::new();
        let mut stats = TlsRelocStats::default();
        for r in &relas {
            match r.kind {
                RelocKind::TpOff64 => {
                    stats.tpoff64_applied += 1;
                    tls_relas.push(*r);
                }
                RelocKind::IRelative => stats.deferred += 1,

                RelocKind::None
                | RelocKind::Relative
                | RelocKind::GlobDat
                | RelocKind::JumpSlot
                | RelocKind::Abs64 => {}

                kind @ RelocKind::Unsupported(_) => {
                    return Err(MapError::UnsupportedRelocation {
                        abi: img.abi,
                        kind,
                        offset: r.offset,
                    })
                }
            }
        }

        if tls_relas.is_empty() {
            return Ok(stats);
        }

        let resolver = TlsResolver::new(inner, &img.dynsyms, layout, own_tp_offset);
        let load_base = self.load_base();

        for seg in &img.loads {
            self.mprotect_segment_pages(seg, page_size, ProtFlags::READ | ProtFlags::WRITE)?;
        }

        {
            let bytes = unsafe { self.image_bytes() };
            let mut image = reloc::SliceImage::new(img.abi, load_base, 0, bytes);
            reloc::apply_rela(&mut image, &resolver, &tls_relas)?;
        }

        self.restore_protection(img, page_size)?;

        Ok(stats)
    }

    fn map_segment(
        &mut self,
        file: &File,
        file_len: usize,
        seg: &LoadSegment,
        page_size: u64,
    ) -> Result<(), MapError> {
        let in_file = seg
            .file_offset
            .checked_add(seg.file_size)
            .is_some_and(|end| end <= file_len as u64);
        if !in_file {
            return Err(MapError::SegmentOutOfFile(seg.file_offset));
        }
        let (pages, len) = self.pages_of(seg, page_size)?;
        if len == 0 {
            return Ok(());
        }
        unsafe {
            mmap(
                pages,
                len,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::PRIVATE | MapFlags::FIXED,
                file,
                page_floor(seg.file_offset, page_size),
            )
        }
        .map_err(MapError::Os)?;
        Ok(())
    }

    fn gather_into_huge_pages(&self, seg: &LoadSegment, page_size: u64) -> Result<(), MapError> {
        let (code, len) = self.pages_of(seg, page_size)?;
        if unsafe { libc::madvise(code, len, libc::MADV_COLLAPSE) } != 0 {
            tracing::debug!(
                error = %std::io::Error::last_os_error(),
                "the kernel keeps this library's code in small pages"
            );
        }
        Ok(())
    }

    fn copy_segment(
        &mut self,
        file: &[u8],
        seg: &LoadSegment,
        page_size: u64,
    ) -> Result<(), MapError> {
        let seg_off = usize::try_from(seg.vaddr)
            .map_err(|_| MapError::SpanOverflow("segment offset as usize"))?;

        self.mprotect_segment_pages(seg, page_size, ProtFlags::READ | ProtFlags::WRITE)?;

        let filesz = usize::try_from(seg.file_size)
            .map_err(|_| MapError::SpanOverflow("filesz as usize"))?;
        if filesz == 0 {
            return Ok(());
        }
        let file_off = usize::try_from(seg.file_offset)
            .map_err(|_| MapError::SpanOverflow("file_offset as usize"))?;
        let file_end = file_off
            .checked_add(filesz)
            .ok_or(MapError::SpanOverflow("file_offset + filesz"))?;
        let src = file
            .get(file_off..file_end)
            .ok_or(MapError::SegmentOutOfFile(seg.file_offset))?;

        let dst = unsafe {
            let end = seg_off
                .checked_add(filesz)
                .ok_or(MapError::SpanOverflow("seg_off + filesz"))?;
            if end > self.span {
                return Err(MapError::SpanOverflow("segment past span"));
            }
            std::slice::from_raw_parts_mut(self.base.as_ptr().add(seg_off), filesz)
        };
        dst.copy_from_slice(src);
        Ok(())
    }

    fn sync_instruction_cache(&self, seg: &LoadSegment) -> Result<(), MapError> {
        let start = usize::try_from(seg.vaddr)
            .map_err(|_| MapError::SpanOverflow("text offset as usize"))?;
        let end = usize::try_from(seg.file_size)
            .ok()
            .and_then(|len| start.checked_add(len))
            .filter(|&end| end <= self.span)
            .ok_or(MapError::SpanOverflow("text range past span"))?;
        unsafe {
            eclipse_sync_icache(
                self.base.as_ptr().add(start).cast(),
                self.base.as_ptr().add(end).cast(),
            );
        }
        Ok(())
    }

    fn restore_protection(&self, img: &ElfImage<'_>, page_size: u64) -> Result<(), MapError> {
        for seg in &img.loads {
            self.protect_segment(seg, page_size)?;
        }
        if let Some(relro) = img.relro {
            self.apply_relro(&relro, page_size)?;
        }
        Ok(())
    }

    fn protect_segment(&self, seg: &LoadSegment, page_size: u64) -> Result<(), MapError> {
        let prot = prot_of(seg.flags);
        self.mprotect_segment_pages(seg, page_size, prot)
    }

    fn mprotect_segment_pages(
        &self,
        seg: &LoadSegment,
        page_size: u64,
        prot: ProtFlags,
    ) -> Result<(), MapError> {
        let (pages, len) = self.pages_of(seg, page_size)?;
        if len == 0 {
            return Ok(());
        }
        unsafe { mprotect(pages, len, mprotect_flags(prot)) }.map_err(MapError::Os)
    }

    fn pages_of(
        &self,
        seg: &LoadSegment,
        page_size: u64,
    ) -> Result<(*mut c_void, usize), MapError> {
        let (start, end) = page_span(seg, page_size)?;
        let offset = usize::try_from(start)
            .map_err(|_| MapError::SpanOverflow("segment offset as usize"))?;
        let len = usize::try_from(end - start)
            .map_err(|_| MapError::SpanOverflow("segment length as usize"))?;
        if offset.checked_add(len).is_none_or(|end| end > self.span) {
            return Err(MapError::SpanOverflow("segment past span"));
        }
        Ok((unsafe { self.base.as_ptr().add(offset) }.cast(), len))
    }

    pub fn apply_relro(&self, relro: &RelroSegment, page_size: u64) -> Result<(), MapError> {
        let prot_start = page_floor(relro.vaddr, page_size);
        let end_unaligned = relro
            .vaddr
            .checked_add(relro.mem_size)
            .ok_or(MapError::SpanOverflow("relro vaddr + memsz"))?;

        let prot_end = page_floor(end_unaligned, page_size);
        if prot_end <= prot_start {
            return Ok(());
        }
        let off = usize::try_from(prot_start)
            .map_err(|_| MapError::SpanOverflow("relro offset as usize"))?;
        let len = usize::try_from(prot_end - prot_start)
            .map_err(|_| MapError::SpanOverflow("relro len as usize"))?;
        if off.checked_add(len).map(|e| e > self.span).unwrap_or(true) {
            return Err(MapError::SpanOverflow("relro range past span"));
        }

        unsafe {
            mprotect(
                self.base.as_ptr().add(off).cast(),
                len,
                mprotect_flags(ProtFlags::READ),
            )
        }
        .map_err(MapError::Os)
    }

    pub fn load_base(&self) -> u64 {
        self.base.as_ptr() as u64
    }

    pub fn span(&self) -> usize {
        self.span
    }

    pub fn read_u64(&self, off: usize) -> Result<u64, MapError> {
        let end = off
            .checked_add(8)
            .ok_or(MapError::SpanOverflow("read offset + 8"))?;
        if end > self.span {
            return Err(MapError::SpanOverflow("read past span"));
        }

        let bytes = unsafe { std::slice::from_raw_parts(self.base.as_ptr().add(off), 8) };
        Ok(u64::from_le_bytes(bytes.try_into().expect("8-byte slice")))
    }

    pub(crate) unsafe fn image_bytes(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.base.as_ptr(), self.span) }
    }
}

impl Drop for MappedObject {
    fn drop(&mut self) {
        let _ = unsafe { munmap(self.base.as_ptr().cast(), self.span) };
    }
}

fn mprotect_flags(prot: ProtFlags) -> MprotectFlags {
    let mut m = MprotectFlags::empty();
    if prot.contains(ProtFlags::READ) {
        m |= MprotectFlags::READ;
    }
    if prot.contains(ProtFlags::WRITE) {
        m |= MprotectFlags::WRITE;
    }
    if prot.contains(ProtFlags::EXEC) {
        m |= MprotectFlags::EXEC;
    }
    m
}

struct NullResolver;
impl reloc::SymbolResolver for NullResolver {
    fn resolve_symbol(&self, _i: u32) -> Option<u64> {
        None
    }
    fn resolve_tls_offset(&self, _i: u32) -> Option<u64> {
        None
    }
}

fn count_relr_targets(entries: &[u64]) -> usize {
    let mut n = 0usize;
    for &entry in entries {
        if entry & 1 == 0 {
            n += 1;
        } else {
            n += (entry >> 1).count_ones() as usize;
        }
    }
    n
}

pub fn host_page_size() -> u64 {
    rustix::param::page_size() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loader::elf::tests::{host_library, put_phdr, ProgramHeader};
    use crate::loader::elf::{ElfImage, PF_R, PF_W, PF_X};
    use crate::loader::link::tests::file_holding;

    const FIXTURE_FILE: &str = "elf-fixture";
    const PAGE: u64 = 0x1000;
    const PH_OFF: usize = 0x40;
    const DYN_OFF: u64 = 0x200;
    const SYM_OFF: u64 = 0x3d0;
    const HASH_OFF: u64 = 0x3f0;
    const RELA_OFF: u64 = 0x300;
    const RELR_OFF: u64 = 0x380;
    const STR_OFF: u64 = 0x3c0;

    const RELA_TARGET: u64 = 0x1000;
    const RELR_TARGET: u64 = 0x1008;
    const DATA_FILE_OFF: u64 = 0x1000;
    const DATA_FILESZ: u64 = 0x40;
    const DATA_MEMSZ: u64 = 0x80;
    const FILE_SIZE: usize = 0x1040;

    const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
    const ELFCLASS64: u8 = 2;
    const ELFDATA2LSB: u8 = 1;
    const EI_CLASS: usize = 4;
    const EI_DATA: usize = 5;
    const ET_DYN: u16 = 3;
    const EHDR_SIZE: usize = 64;
    const PHDR_SIZE: usize = 56;
    const DYN_SIZE: usize = 16;
    const PT_LOAD: u32 = 1;
    const PT_DYNAMIC: u32 = 2;
    const PT_GNU_RELRO: u32 = 0x6474_e552;
    const DT_NULL: i64 = 0;
    const DT_RELA: i64 = 7;
    const DT_RELASZ: i64 = 8;
    const DT_RELAENT: i64 = 9;
    const DT_RELR: i64 = 36;
    const DT_RELRSZ: i64 = 35;
    const DT_RELRENT: i64 = 37;
    const DT_STRTAB: i64 = 5;
    const DT_STRSZ: i64 = 10;
    const DT_HASH: i64 = 4;
    const DT_SYMTAB: i64 = 6;
    const DT_SYMENT: i64 = 11;
    const SYM_ENT: u64 = 24;
    const RELA_ENT: u64 = 24;

    fn put_u16(buf: &mut [u8], off: usize, v: u16) {
        buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
    }
    fn put_u32(buf: &mut [u8], off: usize, v: u32) {
        buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn put_u64(buf: &mut [u8], off: usize, v: u64) {
        buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }

    fn put_dyn(buf: &mut [u8], slot: usize, tag: i64, val: u64) {
        let off = DYN_OFF as usize + slot * DYN_SIZE;
        put_u64(buf, off, tag as u64);
        put_u64(buf, off + 8, val);
    }

    const TEXT_MARK_OFF: usize = 0x100;
    const TEXT_MARK: u64 = 0xdead_beef_cafe_babe;

    const RELA_ADDEND: i64 = 0x1234;
    const RELR_SEED: u64 = 0x40;

    fn build_two_segment_fixture() -> Vec<u8> {
        let mut buf = vec![0u8; FILE_SIZE];

        buf[0..4].copy_from_slice(&ELF_MAGIC);
        buf[EI_CLASS] = ELFCLASS64;
        buf[EI_DATA] = ELFDATA2LSB;
        buf[6] = 1;
        put_u16(&mut buf, 16, ET_DYN);
        put_u16(&mut buf, 18, Abi::HOST.elf_machine());
        put_u32(&mut buf, 20, 1);
        put_u64(&mut buf, 32, PH_OFF as u64);
        put_u16(&mut buf, 52, EHDR_SIZE as u16);
        put_u16(&mut buf, 54, PHDR_SIZE as u16);
        put_u16(&mut buf, 56, 3);

        put_phdr(
            &mut buf,
            0,
            &ProgramHeader {
                p_type: PT_LOAD,
                p_flags: PF_R | PF_X,
                p_offset: 0,
                p_vaddr: 0,
                p_filesz: PAGE,
                p_memsz: PAGE,
                p_align: PAGE,
            },
        );
        put_phdr(
            &mut buf,
            1,
            &ProgramHeader {
                p_type: PT_LOAD,
                p_flags: PF_R | PF_W,
                p_offset: DATA_FILE_OFF,
                p_vaddr: 0x1000,
                p_filesz: DATA_FILESZ,
                p_memsz: DATA_MEMSZ,
                p_align: PAGE,
            },
        );
        put_phdr(
            &mut buf,
            2,
            &ProgramHeader {
                p_type: PT_DYNAMIC,
                p_flags: PF_R | PF_W,
                p_offset: DYN_OFF,
                p_vaddr: DYN_OFF,
                p_filesz: 0x100,
                p_memsz: 0x100,
                p_align: 8,
            },
        );

        let mut slot = 0;
        let mut d = |buf: &mut [u8], tag: i64, val: u64| {
            put_dyn(buf, slot, tag, val);
            slot += 1;
        };
        d(&mut buf, DT_RELA, RELA_OFF);
        d(&mut buf, DT_RELASZ, RELA_ENT);
        d(&mut buf, DT_RELAENT, RELA_ENT);
        d(&mut buf, DT_RELR, RELR_OFF);
        d(&mut buf, DT_RELRSZ, 8);
        d(&mut buf, DT_RELRENT, 8);
        d(&mut buf, DT_SYMTAB, SYM_OFF);
        d(&mut buf, DT_SYMENT, SYM_ENT);
        d(&mut buf, DT_STRTAB, STR_OFF);
        d(&mut buf, DT_STRSZ, 1);
        d(&mut buf, DT_HASH, HASH_OFF);
        d(&mut buf, DT_NULL, 0);

        put_u32(&mut buf, HASH_OFF as usize, 1);
        put_u32(&mut buf, HASH_OFF as usize + 4, 1);

        put_u64(&mut buf, RELA_OFF as usize, RELA_TARGET);
        put_u64(
            &mut buf,
            RELA_OFF as usize + 8,
            u64::from(RelocKind::Relative.encode(Abi::HOST)),
        );
        put_u64(&mut buf, RELA_OFF as usize + 16, RELA_ADDEND as u64);

        put_u64(&mut buf, RELR_OFF as usize, RELR_TARGET);

        buf[STR_OFF as usize] = 0;

        put_u64(&mut buf, TEXT_MARK_OFF, TEXT_MARK);

        put_u64(&mut buf, RELR_TARGET as usize, RELR_SEED);

        buf
    }

    fn build_relro_fixture() -> Vec<u8> {
        let mut buf = build_two_segment_fixture();
        put_u16(&mut buf, 56, 4);

        put_phdr(
            &mut buf,
            3,
            &ProgramHeader {
                p_type: PT_GNU_RELRO,
                p_flags: PF_R,
                p_offset: 0x1000,
                p_vaddr: 0x1000,
                p_filesz: PAGE,
                p_memsz: PAGE,
                p_align: 1,
            },
        );
        buf
    }

    fn map_from_file(
        img: &ElfImage<'_>,
        bytes: &[u8],
        page_size: u64,
    ) -> Result<(MappedObject, MapStats), MapError> {
        let file = file_holding(FIXTURE_FILE, bytes);
        MappedObject::map_and_relocate(img, &file, bytes, page_size)
    }

    fn read_word(obj: &mut MappedObject, vaddr: u64) -> u64 {
        let bytes = unsafe { obj.image_bytes() };
        let off = vaddr as usize;
        u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap())
    }

    #[test]
    fn maps_segments_and_zeroes_bss() {
        let buf = build_two_segment_fixture();
        let img = ElfImage::parse(&buf).expect("fixture parses");
        assert_eq!(img.loads.len(), 2);

        let (mut obj, stats) = map_from_file(&img, &buf, PAGE).expect("map+relocate");
        assert_eq!(stats.segments_mapped, 2);

        assert_eq!(read_word(&mut obj, TEXT_MARK_OFF as u64), TEXT_MARK);

        for off in (DATA_FILESZ..DATA_MEMSZ).step_by(8) {
            assert_eq!(read_word(&mut obj, 0x1000 + off), 0, "bss word at {off:#x}");
        }
    }

    #[test]
    fn relative_reloc_rewrites_target_with_base() {
        let buf = build_two_segment_fixture();
        let img = ElfImage::parse(&buf).unwrap();
        let (mut obj, stats) = map_from_file(&img, &buf, PAGE).unwrap();

        assert_eq!(stats.relative_applied, 1);
        let base = obj.load_base();

        let got = read_word(&mut obj, RELA_TARGET);
        assert_eq!(got, base.wrapping_add(RELA_ADDEND as u64));

        assert!(
            got >= base && got < base + obj.span() as u64,
            "RELATIVE target {got:#x} must be inside [{base:#x}, {:#x})",
            base + obj.span() as u64
        );
    }

    #[test]
    fn relr_reloc_adds_base_to_seeded_word() {
        let buf = build_two_segment_fixture();
        let img = ElfImage::parse(&buf).unwrap();
        let (mut obj, stats) = map_from_file(&img, &buf, PAGE).unwrap();

        assert_eq!(stats.relr_applied, 1);
        let base = obj.load_base();

        let got = read_word(&mut obj, RELR_TARGET);
        assert_eq!(got, base.wrapping_add(RELR_SEED));
        assert!(got >= base && got < base + obj.span() as u64);
    }

    #[test]
    fn segments_sharing_a_page_are_rejected() {
        let buf = build_two_segment_fixture();
        let img = ElfImage::parse(&buf).expect("fixture parses");
        assert_ne!(img.loads[0].flags, img.loads[1].flags);
        assert_eq!(img.loads[1].vaddr - img.loads[0].vaddr, 0x1000);

        let err = map_from_file(&img, &buf, 0x4000)
            .err()
            .expect("RX and RW segments in one 16 KiB page must not map");
        assert!(
            matches!(
                err,
                MapError::SegmentsSharePage {
                    page_size: 0x4000,
                    first: 0,
                    second: 0x1000,
                }
            ),
            "unexpected error {err}"
        );
        assert_eq!(
            err.to_string(),
            "the PT_LOAD segments at 0x0 and 0x1000 have different permissions but share one \
             16 KiB page of this kernel"
        );

        map_from_file(&img, &buf, PAGE).expect("4 KiB pages keep them apart");
    }

    #[test]
    fn page_rounding_span_is_correct() {
        let buf = build_two_segment_fixture();
        let img = ElfImage::parse(&buf).unwrap();
        let (obj, _) = map_from_file(&img, &buf, PAGE).unwrap();
        assert_eq!(obj.span(), 0x2000);
    }

    #[test]
    fn no_load_segments_is_typed_err() {
        let mut buf = vec![0u8; EHDR_SIZE];
        buf[0..4].copy_from_slice(&ELF_MAGIC);
        buf[EI_CLASS] = ELFCLASS64;
        buf[EI_DATA] = ELFDATA2LSB;
        put_u16(&mut buf, 16, ET_DYN);
        put_u16(&mut buf, 18, Abi::HOST.elf_machine());
        put_u64(&mut buf, 32, PH_OFF as u64);
        put_u16(&mut buf, 54, PHDR_SIZE as u16);
        put_u16(&mut buf, 56, 0);
        let img = ElfImage::parse(&buf).unwrap();
        assert!(matches!(
            map_from_file(&img, &buf, PAGE),
            Err(MapError::NoLoadSegments)
        ));
    }

    #[test]
    fn drop_unmaps_without_leak() {
        let buf = build_two_segment_fixture();
        let img = ElfImage::parse(&buf).unwrap();
        for _ in 0..256 {
            let (obj, _) = map_from_file(&img, &buf, PAGE).unwrap();
            assert_eq!(obj.span(), 0x2000);
            drop(obj);
        }
    }

    #[test]
    fn apply_relro_hardens_region_and_keeps_it_readable() {
        let buf = build_relro_fixture();
        let img = ElfImage::parse(&buf).expect("relro fixture parses");
        assert!(img.relro.is_some(), "fixture declares PT_GNU_RELRO");
        let relro = img.relro.unwrap();
        assert_eq!(relro.vaddr, 0x1000);
        assert_eq!(relro.mem_size, PAGE);

        let (mut obj, stats) = map_from_file(&img, &buf, PAGE).expect("map+base-relocate");
        assert_eq!(stats.relative_applied, 1);
        let base = obj.load_base();

        obj.apply_relro(&relro, PAGE).expect("apply_relro succeeds");

        assert_eq!(read_word(&mut obj, RELA_TARGET), base + RELA_ADDEND as u64);

        assert_eq!(read_word(&mut obj, RELR_TARGET), RELR_SEED + base);
    }

    struct Mapping {
        permissions: String,
        file: Option<String>,
    }

    fn mapping_at(addr: u64) -> Mapping {
        let maps = std::fs::read_to_string("/proc/self/maps").expect("read /proc/self/maps");
        maps.lines()
            .find_map(|line| {
                let mut fields = line.split_whitespace();
                let (start, end) = fields.next()?.split_once('-')?;
                let start = u64::from_str_radix(start, 16).ok()?;
                let end = u64::from_str_radix(end, 16).ok()?;
                (start..end).contains(&addr).then(|| Mapping {
                    permissions: fields.next().expect("permissions")[..3].to_owned(),
                    file: fields.nth(3).map(str::to_owned),
                })
            })
            .expect("address is mapped")
    }

    #[test]
    fn code_is_mapped_from_the_library_file_and_data_is_a_private_copy() {
        let buf = build_two_segment_fixture();
        let img = ElfImage::parse(&buf).expect("fixture parses");
        let (mut obj, _) = map_from_file(&img, &buf, PAGE).expect("map+relocate");
        obj.relocate_symbols(&img, &Scope::new(), PAGE)
            .expect("symbol relocation");

        let code = mapping_at(obj.load_base());
        assert_eq!(code.permissions, "r-x");
        assert_eq!(code.file, Some(format!("/memfd:{FIXTURE_FILE}")));

        let data = mapping_at(obj.load_base() + DATA_FILE_OFF);
        assert_eq!(data.permissions, "rw-");
        assert_eq!(data.file, None);
    }

    #[test]
    fn a_read_only_segment_longer_than_its_file_bytes_ends_in_zeroes() {
        const CODE_FILESZ: u64 = 0x800;
        let mut buf = build_two_segment_fixture();
        put_u64(&mut buf, PH_OFF + 32, CODE_FILESZ);
        buf[CODE_FILESZ as usize..DATA_FILE_OFF as usize].fill(0xcc);
        let img = ElfImage::parse(&buf).expect("fixture parses");
        let (mut obj, _) = map_from_file(&img, &buf, PAGE).expect("map+relocate");

        assert_eq!(read_word(&mut obj, TEXT_MARK_OFF as u64), TEXT_MARK);
        assert_eq!(read_word(&mut obj, CODE_FILESZ), 0);
    }

    #[test]
    fn only_code_that_lines_up_with_the_file_is_gathered_into_huge_pages() {
        let huge_page = HUGE_PAGE_BYTES as u64;
        let code = LoadSegment {
            file_offset: huge_page + PAGE,
            vaddr: PAGE,
            file_size: huge_page,
            mem_size: huge_page,
            flags: PF_R | PF_X,
            align: PAGE,
        };
        assert!(code_fits_huge_pages(&code, PAGE));

        let shifted = LoadSegment {
            file_offset: huge_page + 2 * PAGE,
            ..code
        };
        let short = LoadSegment {
            file_size: huge_page - PAGE,
            mem_size: huge_page - PAGE,
            ..code
        };
        let constants = LoadSegment {
            flags: PF_R,
            ..code
        };
        for segment in [shifted, short, constants] {
            assert!(!code_fits_huge_pages(&segment, PAGE), "{segment:?}");
        }
    }

    #[test]
    fn a_library_of_a_huge_page_or_more_starts_on_a_huge_page_boundary() {
        let mut buf = build_two_segment_fixture();
        put_u64(&mut buf, PH_OFF + PHDR_SIZE + 40, HUGE_PAGE_BYTES as u64);
        let img = ElfImage::parse(&buf).expect("fixture parses");
        let objects: Vec<MappedObject> = (0..4)
            .map(|_| map_from_file(&img, &buf, PAGE).expect("map+relocate").0)
            .collect();
        for obj in &objects {
            assert_eq!(obj.load_base() % HUGE_PAGE_BYTES as u64, 0);
            assert_eq!(obj.span(), HUGE_PAGE_BYTES + DATA_FILE_OFF as usize);
        }
    }

    #[test]
    fn later_symbol_relocation_passes_keep_relro_read_only() {
        let buf = build_relro_fixture();
        let img = ElfImage::parse(&buf).expect("relro fixture parses");
        let relro = img.relro.expect("fixture declares PT_GNU_RELRO");
        let (mut obj, _) = map_from_file(&img, &buf, PAGE).expect("map");
        obj.apply_relro(&relro, PAGE).expect("apply_relro");
        let relro_page = obj.load_base() + relro.vaddr;
        assert_eq!(mapping_at(relro_page).permissions, "r--");

        obj.relocate_symbols_partial(&img, &Scope::new(), PAGE)
            .expect("partial symbol relocation");
        assert_eq!(mapping_at(relro_page).permissions, "r--");

        obj.relocate_symbols(&img, &Scope::new(), PAGE)
            .expect("symbol relocation");
        assert_eq!(mapping_at(relro_page).permissions, "r--");
    }

    fn fixture_with_relocation_type(r_type: u32) -> Vec<u8> {
        let mut buf = build_two_segment_fixture();
        put_u64(&mut buf, RELA_OFF as usize + 8, u64::from(r_type));
        buf
    }

    fn relocation_types_no_symbol_pass_applies() -> &'static [u32] {
        const R_X86_64_COPY: u32 = 5;
        const R_X86_64_DTPMOD64: u32 = 16;
        const R_X86_64_DTPOFF64: u32 = 17;
        const R_X86_64_TPOFF64: u32 = 18;
        const R_X86_64_PC64: u32 = 24;
        const R_X86_64_TLSDESC: u32 = 36;
        const R_X86_64_IRELATIVE: u32 = 37;
        const R_AARCH64_PREL64: u32 = 260;
        const R_AARCH64_COPY: u32 = 1024;
        const R_AARCH64_TLS_DTPMOD: u32 = 1028;
        const R_AARCH64_TLS_DTPREL: u32 = 1029;
        const R_AARCH64_TLS_TPREL: u32 = 1030;
        const R_AARCH64_TLSDESC: u32 = 1031;
        const R_AARCH64_IRELATIVE: u32 = 1032;
        match Abi::HOST {
            Abi::X86_64 => &[
                R_X86_64_COPY,
                R_X86_64_DTPMOD64,
                R_X86_64_DTPOFF64,
                R_X86_64_TPOFF64,
                R_X86_64_TLSDESC,
                R_X86_64_IRELATIVE,
                R_X86_64_PC64,
            ],
            Abi::Arm64V8a => &[
                R_AARCH64_COPY,
                R_AARCH64_TLS_DTPMOD,
                R_AARCH64_TLS_DTPREL,
                R_AARCH64_TLS_TPREL,
                R_AARCH64_TLSDESC,
                R_AARCH64_IRELATIVE,
                R_AARCH64_PREL64,
            ],
        }
    }

    #[test]
    fn partial_symbol_relocation_rejects_relocation_types_it_does_not_apply() {
        for &r_type in relocation_types_no_symbol_pass_applies() {
            let buf = fixture_with_relocation_type(r_type);
            let img = ElfImage::parse(&buf).expect("fixture parses");
            let (mut obj, stats) = map_from_file(&img, &buf, PAGE).expect("map");
            assert_eq!(stats.skipped_by_type, 1);

            let err = obj
                .relocate_symbols_partial(&img, &Scope::new(), PAGE)
                .expect_err("unsupported relocation must fail the load");

            let MapError::UnsupportedRelocation { abi, kind, offset } = err else {
                panic!("type {r_type}: unexpected error {err}");
            };
            assert_eq!(
                (abi, kind, offset),
                (
                    Abi::HOST,
                    RelocKind::decode(Abi::HOST, r_type).expect("a 16-bit type number"),
                    RELA_TARGET
                )
            );
            assert_eq!(read_word(&mut obj, RELA_TARGET), 0);
        }
    }

    #[test]
    fn full_relocation_passes_reject_relocation_types_neither_applies() {
        let unsupported = relocation_types_no_symbol_pass_applies()
            .iter()
            .map(|&r_type| {
                let kind = RelocKind::decode(Abi::HOST, r_type).expect("a 16-bit type number");
                (r_type, kind)
            })
            .filter(|(_, kind)| matches!(kind, RelocKind::Unsupported(_)));
        for (r_type, kind) in unsupported {
            let buf = fixture_with_relocation_type(r_type);
            let img = ElfImage::parse(&buf).expect("fixture parses");
            let (mut obj, _) = map_from_file(&img, &buf, PAGE).expect("map");

            let symbols = obj
                .relocate_symbols(&img, &Scope::new(), PAGE)
                .expect_err("the symbol pass must refuse a relocation no pass applies");
            let tls = obj
                .relocate_tls(&img, &NullResolver, &TlsLayout::new(), None, PAGE)
                .expect_err("the TLS pass must refuse a relocation no pass applies");
            for err in [symbols, tls] {
                let MapError::UnsupportedRelocation {
                    abi,
                    kind: found,
                    offset,
                } = err
                else {
                    panic!("type {r_type}: unexpected error {err}");
                };
                assert_eq!((abi, found, offset), (Abi::HOST, kind, RELA_TARGET));
            }
            assert_eq!(read_word(&mut obj, RELA_TARGET), 0);
        }
    }

    #[test]
    fn partial_symbol_relocation_accepts_none_relocations() {
        let buf = fixture_with_relocation_type(RelocKind::None.encode(Abi::HOST));
        let img = ElfImage::parse(&buf).expect("fixture parses");
        let (mut obj, _) = map_from_file(&img, &buf, PAGE).expect("map");

        obj.relocate_symbols_partial(&img, &Scope::new(), PAGE)
            .expect("a NONE relocation is a no-op");
    }

    #[test]
    fn relocation_decode_failures_keep_the_decoder_error() {
        const DT_ANDROID_RELA: i64 = 0x6000_0011;
        const DT_ANDROID_RELASZ: i64 = 0x6000_0012;
        const APS2_OFF: u64 = 0x400;
        const DT_NULL_SLOT: usize = 11;

        let mut buf = build_two_segment_fixture();
        buf[APS2_OFF as usize..APS2_OFF as usize + 4].copy_from_slice(b"APS1");
        put_dyn(&mut buf, DT_NULL_SLOT, DT_ANDROID_RELA, APS2_OFF);
        put_dyn(&mut buf, DT_NULL_SLOT + 1, DT_ANDROID_RELASZ, 8);
        put_dyn(&mut buf, DT_NULL_SLOT + 2, DT_NULL, 0);
        let img = ElfImage::parse(&buf).expect("fixture parses");

        let err = map_from_file(&img, &buf, PAGE)
            .err()
            .expect("a bad APS2 stream must fail the load");
        assert!(
            err.to_string().contains("bad APS2 magic"),
            "unexpected message: {err}"
        );
        assert!(matches!(
            err,
            MapError::RelocationDecode {
                table: "RELA",
                error: ElfError::BadAndroidMagic(_),
            }
        ));

        let mut buf = build_two_segment_fixture();
        put_dyn(&mut buf, 3, DT_RELR, 0x9000);
        let img = ElfImage::parse(&buf).expect("fixture parses");
        let err = map_from_file(&img, &buf, PAGE)
            .err()
            .expect("an unmapped DT_RELR must fail the load");
        assert!(matches!(
            err,
            MapError::RelocationDecode {
                table: "RELR",
                error: ElfError::UnmappedVaddr(0x9000),
            }
        ));
    }

    #[test]
    fn nonzero_first_load_vaddr_places_everything_at_bias_plus_vaddr() {
        const SHIFT: u64 = 0x10000;
        let mut buf = build_two_segment_fixture();
        for ph in 0..3 {
            let off = PH_OFF + ph * PHDR_SIZE + 16;
            let vaddr = u64::from_le_bytes(buf[off..off + 8].try_into().unwrap());
            put_u64(&mut buf, off, vaddr + SHIFT);
        }
        for (slot, tag, vaddr) in [
            (0, DT_RELA, RELA_OFF),
            (3, DT_RELR, RELR_OFF),
            (6, DT_SYMTAB, SYM_OFF),
            (8, DT_STRTAB, STR_OFF),
            (10, DT_HASH, HASH_OFF),
        ] {
            put_dyn(&mut buf, slot, tag, vaddr + SHIFT);
        }
        put_u64(&mut buf, RELA_OFF as usize, RELA_TARGET + SHIFT);
        put_u64(&mut buf, RELA_OFF as usize + 16, SHIFT + RELA_ADDEND as u64);
        put_u64(&mut buf, RELR_OFF as usize, RELR_TARGET + SHIFT);
        put_u64(&mut buf, RELR_TARGET as usize, SHIFT + RELR_SEED);
        let img = ElfImage::parse(&buf).expect("shifted fixture parses");
        assert_eq!(img.loads[0].vaddr, SHIFT);

        let (mut obj, stats) = map_from_file(&img, &buf, PAGE).expect("map+relocate");
        assert_eq!((stats.relative_applied, stats.relr_applied), (1, 1));
        obj.relocate_symbols(&img, &Scope::new(), PAGE)
            .expect("symbol relocation");

        let bias = obj.load_base();
        let word = |vaddr: u64| unsafe { ((bias + vaddr) as *const u64).read() };
        assert_eq!(word(SHIFT + TEXT_MARK_OFF as u64), TEXT_MARK);
        assert_eq!(word(SHIFT + RELA_TARGET), bias + SHIFT + RELA_ADDEND as u64);
        assert_eq!(word(SHIFT + RELR_TARGET), bias + SHIFT + RELR_SEED);
        assert_eq!(
            obj.read_u64((SHIFT + RELA_TARGET) as usize)
                .expect("read by vaddr"),
            bias + SHIFT + RELA_ADDEND as u64
        );
    }

    #[test]
    fn apply_relro_subpage_region_is_a_clean_noop() {
        let buf = build_two_segment_fixture();
        let img = ElfImage::parse(&buf).unwrap();
        let (obj, _) = map_from_file(&img, &buf, PAGE).unwrap();

        let tiny = RelroSegment {
            vaddr: 0x1000,
            mem_size: 0x40,
        };
        obj.apply_relro(&tiny, PAGE)
            .expect("sub-page relro is a no-op Ok");
    }

    #[test]
    fn count_relr_targets_matches_encoding() {
        let data_bits = 0b1011u64;
        let bitmap = (data_bits << 1) | 1;
        assert_eq!(count_relr_targets(&[0x1000, bitmap]), 1 + 3);

        assert_eq!(count_relr_targets(&[]), 0);
    }

    #[test]
    fn real_libm_maps_and_base_relocates() {
        let Some(path) = host_library("libm.so.6") else {
            eprintln!("real_libm_maps_and_base_relocates: no host libm.so.6; skipping");
            return;
        };
        let bytes = std::fs::read(&path).expect("read libm bytes");
        let path = path.display();
        let img = ElfImage::parse(&bytes).unwrap_or_else(|e| panic!("parse {path}: {e}"));
        let page = host_page_size();

        let (mut obj, stats) =
            map_from_file(&img, &bytes, page).unwrap_or_else(|e| panic!("map {path}: {e}"));

        let base = obj.load_base();
        let span = obj.span() as u64;
        assert!(
            span > 0 && base != 0,
            "mapping must succeed with a real base"
        );
        assert_eq!(stats.segments_mapped, img.loads.len());

        let relas = img.relocations().unwrap();
        let mut checked_relative = 0usize;
        {
            let image = unsafe { obj.image_bytes() };
            for r in &relas {
                if r.kind != RelocKind::Relative {
                    continue;
                }
                let off = r.offset as usize;
                let word = u64::from_le_bytes(image[off..off + 8].try_into().unwrap());
                assert!(
                    word >= base && word < base + span,
                    "RELATIVE @ {:#x} → {word:#x} not in [{base:#x}, {:#x})",
                    r.offset,
                    base + span
                );
                checked_relative += 1;
            }
        }

        let relr = img.relr().unwrap();
        let relr_count = count_relr_targets(&relr);

        eprintln!(
            "real_libm_maps_and_base_relocates: {path} — segments={} RELATIVE_applied={} RELR_applied={} skipped_by_type={} (verified {checked_relative} RELATIVE targets in-object)",
            stats.segments_mapped, stats.relative_applied, stats.relr_applied, stats.skipped_by_type,
        );
        assert_eq!(stats.relative_applied, checked_relative);
        assert_eq!(stats.relr_applied, relr_count);
    }

    #[test]
    fn real_libm_resolves_and_applies_symbol_relocations() {
        use super::super::resolve::{
            HostDlsymProvider, LoadedObjectProvider, Scope, SymbolProvider,
        };

        let Some(path) = host_library("libm.so.6") else {
            eprintln!(
                "real_libm_resolves_and_applies_symbol_relocations: no host libm.so.6; skipping"
            );
            return;
        };
        let bytes = std::fs::read(&path).expect("read libm bytes");
        let path = path.display();
        let img = ElfImage::parse(&bytes).unwrap_or_else(|e| panic!("parse {path}: {e}"));
        let page = host_page_size();

        let (mut obj, sym_stats) = {
            let (obj, map_stats) =
                map_from_file(&img, &bytes, page).expect("map+base-relocate libm");
            let base = obj.load_base();

            let mut scope = Scope::new();
            scope
                .push(Box::new(LoadedObjectProvider::new(base, &img.dynsyms)))
                .push(Box::new(HostDlsymProvider));
            let mut obj = obj;
            let relocated = obj.relocate_symbols(&img, &scope, page);
            let refused = img
                .relocations()
                .expect("decode libm relocations")
                .into_iter()
                .find(|r| matches!(r.kind, RelocKind::Unsupported(_)));
            if let Some(refused) = refused {
                let err = relocated.expect_err("libm has a relocation no pass applies");
                assert!(
                    matches!(
                        err,
                        MapError::UnsupportedRelocation { abi, kind, offset }
                            if abi == img.abi && kind == refused.kind && offset == refused.offset
                    ),
                    "{path}: unexpected error {err}"
                );
                assert!(
                    matches!(refused.kind, RelocKind::Unsupported(1028..=1031)),
                    "{path}: only AArch64 TLS relocations are expected to be refused, not {}",
                    refused.kind
                );
                return;
            }
            let sym_stats = relocated.unwrap_or_else(|e| panic!("symbol relocate {path}: {e}"));
            assert_eq!(
                sym_stats.total_applied() + sym_stats.deferred,
                map_stats.skipped_by_type,
                "every base-deferred reloc is applied or deferred"
            );
            (obj, sym_stats)
        };

        let base = obj.load_base();
        let span = obj.span() as u64;

        let relas = img.relocations().unwrap();
        let mut scope = Scope::new();
        scope
            .push(Box::new(LoadedObjectProvider::new(base, &img.dynsyms)))
            .push(Box::new(HostDlsymProvider));
        let mut strong_count = 0usize;
        let mut weak_zero_count = 0usize;
        let mut total_symbol = 0usize;
        {
            let image = unsafe { obj.image_bytes() };
            for r in &relas {
                if !r.kind.writes_symbol_address() {
                    continue;
                }
                total_symbol += 1;
                let off = r.offset as usize;
                let word = u64::from_le_bytes(image[off..off + 8].try_into().unwrap());

                let sym = &img.dynsyms[r.sym_index as usize];
                let scope_hit = scope.resolve(&sym.name);
                if scope_hit.is_some() {
                    assert_ne!(word, 0, "resolved {} wrote a null slot", sym.name);
                    strong_count += 1;

                    if let Some(off_in_obj) = LoadedObjectProvider::new(base, &img.dynsyms)
                        .resolve(&sym.name)
                        .map(|s| s.addr)
                    {
                        if off_in_obj == word {
                            assert!(
                                word >= base && word < base + span,
                                "self-defined {} → {word:#x} not in [{base:#x}, {:#x})",
                                sym.name,
                                base + span
                            );
                        }
                    }
                } else {
                    assert_eq!(
                        sym.bind, 2,
                        "STRONG symbol {} was unresolved (would be a typed error)",
                        sym.name
                    );
                    assert_eq!(word, 0, "weak-undef {} must be 0", sym.name);
                    weak_zero_count += 1;
                }
            }
        }

        eprintln!(
            "real_libm_resolves_and_applies_symbol_relocations: {path} — total_symbol_relocs={total_symbol} \
             GLOB_DAT={} JUMP_SLOT={} ABS64={} resolved_nonnull={} weak_undef_zero={} deferred(TPOFF64/IRELATIVE)={} \
             (strong_resolved={strong_count})",
            sym_stats.glob_dat_applied,
            sym_stats.jump_slot_applied,
            sym_stats.abs64_applied,
            sym_stats.resolved_nonnull,
            weak_zero_count,
            sym_stats.deferred,
        );

        assert_eq!(strong_count + weak_zero_count, total_symbol);
        assert_eq!(sym_stats.total_applied(), total_symbol);
        assert_eq!(sym_stats.resolved_nonnull, strong_count);
        assert!(
            total_symbol > 0,
            "host libm must exercise symbol relocation"
        );
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn real_libm_applies_tpoff64_through_libc_tls_layout() {
        use super::super::resolve::{HostDlsymProvider, LoadedObjectProvider, Scope};
        use super::super::tls::TlsLayout;

        let (Some(libm_path), Some(libc_path)) =
            (host_library("libm.so.6"), host_library("libc.so.6"))
        else {
            eprintln!(
                "real_libm_applies_tpoff64_through_libc_tls_layout: no host libm/libc; skipping"
            );
            return;
        };
        let (libm_path, libc_path) = (libm_path.display(), libc_path.display());

        let page = host_page_size();

        let libc_bytes = std::fs::read(libc_path.to_string()).expect("read libc bytes");
        let libc_img =
            ElfImage::parse(&libc_bytes).unwrap_or_else(|e| panic!("parse {libc_path}: {e}"));
        let libc_tls = libc_img
            .tls
            .expect("libc.so.6 must have a PT_TLS (it defines errno/etc.)");
        let tdata_off = libc_img
            .vaddr_to_off(libc_tls.vaddr)
            .expect("libc PT_TLS vaddr maps to a file offset");
        let mut tls_layout = TlsLayout::new();
        tls_layout
            .add_module(&libc_tls, &libc_bytes, tdata_off as u64, &libc_img.dynsyms)
            .unwrap_or_else(|e| panic!("layout libc TLS: {e}"));

        let errno_sym = libc_img
            .dynsyms
            .iter()
            .find(|s| s.name == "errno" && s.shndx != 0 && s.sym_type == 6)
            .expect("libc defines a TLS `errno`");
        let memsz = libc_tls.mem_size;
        let align = libc_tls.align.max(1);
        let offset_1 = memsz.div_ceil(align) * align;
        let expected_errno_tp = -(offset_1 as i64) + errno_sym.value as i64;
        assert_eq!(
            tls_layout.tp_offset_of("errno"),
            Some(expected_errno_tp),
            "TlsLayout's errno tp-offset must match the variant-II hand computation"
        );

        let libm_bytes = std::fs::read(libm_path.to_string()).expect("read libm bytes");
        let libm_img =
            ElfImage::parse(&libm_bytes).unwrap_or_else(|e| panic!("parse {libm_path}: {e}"));

        let (mut obj, map_stats) =
            map_from_file(&libm_img, &libm_bytes, page).expect("map+base-relocate libm");
        let base = obj.load_base();

        let mut scope = Scope::new();
        scope
            .push(Box::new(LoadedObjectProvider::new(base, &libm_img.dynsyms)))
            .push(Box::new(HostDlsymProvider));
        let sym_stats = obj
            .relocate_symbols(&libm_img, &scope, page)
            .expect("symbol relocate libm");

        let inner = ScopedResolver::new(&scope, &libm_img.dynsyms);

        let tls_stats = obj
            .relocate_tls(&libm_img, &inner, &tls_layout, None, page)
            .expect("tls relocate libm");

        let relas = libm_img.relocations().unwrap();
        let expected_tpoff64 = relas
            .iter()
            .filter(|rela| rela.kind == RelocKind::TpOff64)
            .count();
        let expected_irelative = relas
            .iter()
            .filter(|rela| rela.kind == RelocKind::IRelative)
            .count();
        assert_eq!(
            tls_stats.tpoff64_applied, expected_tpoff64,
            "every libm TPOFF64 relocation applies"
        );
        assert_eq!(
            tls_stats.deferred, expected_irelative,
            "every libm IRELATIVE relocation remains deferred"
        );

        let tpoff = relas
            .iter()
            .find(|r| r.kind == RelocKind::TpOff64)
            .expect("libm has a TPOFF64");
        let sym_name = libm_img.dynsyms[tpoff.sym_index as usize].name.clone();
        let expected = expected_errno_tp.wrapping_add(tpoff.addend) as u64;
        let written = {
            let image = unsafe { obj.image_bytes() };
            let off = tpoff.offset as usize;
            u64::from_le_bytes(image[off..off + 8].try_into().unwrap())
        };
        assert_eq!(
            written, expected,
            "TPOFF64 for {sym_name} wrote {written:#x}, expected tp_offset+addend {expected:#x}"
        );

        let total_relocs = relas.len();
        let applied =
            map_stats.relative_applied + sym_stats.total_applied() + tls_stats.tpoff64_applied;

        assert_eq!(
            applied + tls_stats.deferred,
            total_relocs,
            "every libm .rela relocation is applied or intentionally deferred: {applied} applied and {} deferred of {total_relocs}",
            tls_stats.deferred
        );

        eprintln!(
            "real_libm_applies_tpoff64_through_libc_tls_layout: {libm_path} — TPOFF64 sym={sym_name} \
             tp_offset={expected_errno_tp:#x} (errno st_value={:#x}, libc PT_TLS memsz={memsz:#x} align={align:#x}) \
             written={written:#x} addend={} — libm fully relocated modulo ifunc (IRELATIVE deferred={})",
            errno_sym.value, tpoff.addend, tls_stats.deferred,
        );
    }

    fn build_load0_filesz_overrun_fixture(bad_filesz: u64) -> Vec<u8> {
        let mut buf = build_two_segment_fixture();

        let needed = bad_filesz as usize;
        if buf.len() < needed {
            buf.resize(needed, 0);
        }

        let ph0 = PH_OFF;
        put_u64(&mut buf, ph0 + 32, bad_filesz);

        buf
    }

    #[test]
    fn filesz_greater_than_memsz_is_typed_err_no_fault() {
        let buf = build_load0_filesz_overrun_fixture(0x1800);
        let img = ElfImage::parse(&buf).expect("fixture still parses (header/phdr valid)");
        assert!(img.loads[0].file_size > img.loads[0].mem_size);
        match map_from_file(&img, &buf, PAGE) {
            Err(MapError::FileSizeExceedsMemSize(fz, mz)) => {
                assert_eq!(fz, 0x1800);
                assert_eq!(mz, PAGE);
            }
            Err(other) => panic!("expected FileSizeExceedsMemSize, got {other}"),
            Ok(_) => panic!("expected FileSizeExceedsMemSize, mapping unexpectedly succeeded"),
        }
    }

    #[test]
    fn filesz_one_byte_over_memsz_is_rejected() {
        let buf = build_load0_filesz_overrun_fixture(PAGE + 1);
        let img = ElfImage::parse(&buf).unwrap();
        assert!(matches!(
            map_from_file(&img, &buf, PAGE),
            Err(MapError::FileSizeExceedsMemSize(_, _))
        ));
    }

    #[test]
    fn filesz_equal_to_memsz_still_maps() {
        let buf = build_load0_filesz_overrun_fixture(PAGE);
        let img = ElfImage::parse(&buf).unwrap();
        let (obj, stats) = map_from_file(&img, &buf, PAGE).expect("filesz==memsz is legal");
        assert_eq!(stats.segments_mapped, 2);
        assert_eq!(obj.span(), 0x2000);
    }

    #[test]
    fn vaddr_plus_memsz_overflow_is_typed_err() {
        let mut buf = build_two_segment_fixture();
        let ph1 = PH_OFF + PHDR_SIZE;
        put_u64(&mut buf, ph1 + 16, u64::MAX - 0x10);
        put_u64(&mut buf, ph1 + 32, 0);
        put_u64(&mut buf, ph1 + 40, 0x1000);
        let img = ElfImage::parse(&buf).unwrap();
        assert!(matches!(
            map_from_file(&img, &buf, PAGE),
            Err(MapError::SpanOverflow(_))
        ));
    }

    #[test]
    fn absurdly_huge_span_refuses_rather_than_mmaps() {
        let mut buf = build_two_segment_fixture();
        let ph1 = PH_OFF + PHDR_SIZE;
        put_u64(&mut buf, ph1 + 16, 0x1000);
        put_u64(&mut buf, ph1 + 32, 0);
        put_u64(&mut buf, ph1 + 40, 1u64 << 62);
        let img = ElfImage::parse(&buf).unwrap();
        match map_from_file(&img, &buf, PAGE) {
            Err(MapError::SpanOverflow(_)) | Err(MapError::Os(_)) => {}
            Err(other) => panic!("absurd span must refuse with a span/os error, got {other}"),
            Ok(_) => panic!("absurd span must refuse, mapping unexpectedly succeeded"),
        }
    }

    #[test]
    fn segment_filesz_past_file_bytes_is_typed_err() {
        let mut buf = build_two_segment_fixture();
        let ph1 = PH_OFF + PHDR_SIZE;
        put_u64(&mut buf, ph1 + 8, 0x1000);
        put_u64(&mut buf, ph1 + 32, 0x4000);
        put_u64(&mut buf, ph1 + 40, 0x4000);
        let img = ElfImage::parse(&buf).unwrap();
        assert!(matches!(
            map_from_file(&img, &buf, PAGE),
            Err(MapError::SegmentOutOfFile(_))
        ));
    }
}
