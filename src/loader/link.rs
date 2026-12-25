#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fmt;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::elf::{ElfError, ElfImage};
use super::map::{
    host_page_size, MapError, MapStats, MappedObject, PartialSymbolStats, SymbolRelocStats,
    TlsRelocStats,
};
use super::reloc::{Rela, RelocKind, SymbolResolver};
use super::resolve::{HostDlsymProvider, LoadedObjectProvider, Scope, ScopedResolver};
use super::tls::TlsLayout;
use crate::abi::Abi;
use crate::mapped_file::MappedFile;

#[derive(Debug)]
pub enum LinkError {
    MissingDependency {
        soname: String,
        needed_by: String,
    },

    ForeignAbi {
        object: String,
        abi: Abi,
        host: Abi,
    },

    UnsupportedTls {
        object: String,
        abi: Abi,
    },

    #[cfg(target_arch = "aarch64")]
    BionicTlsLayout,

    #[cfg(target_arch = "aarch64")]
    BionicStackGuard,

    Io {
        path: PathBuf,
        error: String,
    },

    Parse {
        object: String,
        error: ElfError,
    },

    Map {
        object: String,
        error: MapError,
    },

    DynStrings {
        object: String,
        error: ElfError,
    },
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingDependency { soname, needed_by } => write!(
                f,
                "dependency {soname:?} (needed by {needed_by:?}) not found on any search path"
            ),
            Self::ForeignAbi { object, abi, host } => write!(
                f,
                "{object} is built for {}; this host is {}",
                abi.label(),
                host.label()
            ),
            Self::UnsupportedTls { object, abi } => write!(
                f,
                "{object} has a PT_TLS segment, and Eclipse lays out static TLS only for x86-64 \
                 code, not {}",
                abi.label()
            ),
            #[cfg(target_arch = "aarch64")]
            Self::BionicTlsLayout => f.write_str(
                "this Eclipse build places its own thread-locals where Android code reads its \
                 stack canary; the build is broken",
            ),
            #[cfg(target_arch = "aarch64")]
            Self::BionicStackGuard => f.write_str(
                "Eclipse could not give Android code a random stack canary on this thread, so it \
                 runs no Android code",
            ),
            Self::Io { path, error } => write!(f, "reading {}: {error}", path.display()),
            Self::Parse { object, error } => write!(f, "decoding {object}: {error}"),
            Self::Map { object, error } => write!(f, "mapping {object}: {error}"),
            Self::DynStrings { object, error } => {
                write!(f, "reading dynamic strings of {object}: {error}")
            }
        }
    }
}

impl std::error::Error for LinkError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnresolvedSymbol {
    pub object: String,

    pub name: String,

    pub sym_index: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingDep {
    pub soname: String,

    pub needed_by: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RelocStats {
    pub relative_applied: usize,

    pub relr_applied: usize,

    pub glob_dat_applied: usize,

    pub jump_slot_applied: usize,

    pub abs64_applied: usize,

    pub tpoff64_applied: usize,

    pub irelative_deferred: usize,

    pub icache_sync: Duration,
}

impl RelocStats {
    fn accumulate(&mut self, map: MapStats, sym: SymbolRelocStats, tls: TlsRelocStats) {
        self.relative_applied += map.relative_applied;
        self.relr_applied += map.relr_applied;
        self.icache_sync += map.icache_sync;
        self.glob_dat_applied += sym.glob_dat_applied;
        self.jump_slot_applied += sym.jump_slot_applied;
        self.abs64_applied += sym.abs64_applied;
        self.tpoff64_applied += tls.tpoff64_applied;
    }
}

pub struct LoadedObject {
    pub soname: String,

    pub path: PathBuf,

    pub(crate) bytes: MappedFile,

    pub mapped: MappedObject,

    pub map_stats: MapStats,

    pub sym_stats: SymbolRelocStats,

    pub tls_stats: TlsRelocStats,
}

impl LoadedObject {
    pub fn image(&self) -> Result<ElfImage<'_>, ElfError> {
        ElfImage::parse(&self.bytes)
    }

    pub fn load_base(&self) -> u64 {
        self.mapped.load_base()
    }
}

pub struct LoadedImageSet {
    pub objects: Vec<LoadedObject>,

    pub tls_layout: TlsLayout,

    pub stats: RelocStats,

    pub unresolved: Vec<UnresolvedSymbol>,

    pub missing_deps: Vec<MissingDep>,

    pub relro_applied: usize,
}

impl LoadedImageSet {
    pub fn object(&self, soname: &str) -> Option<&LoadedObject> {
        self.objects.iter().find(|o| o.soname == soname)
    }

    pub fn relocate_object_symbols_partial(
        &mut self,
        soname: &str,
        scope: &Scope,
        page_size: u64,
    ) -> Result<PartialSymbolStats, LinkError> {
        let idx = self
            .objects
            .iter()
            .position(|o| o.soname == soname)
            .ok_or_else(|| LinkError::MissingDependency {
                soname: soname.to_string(),
                needed_by: "relocate_object_symbols_partial".to_string(),
            })?;

        let obj = &mut self.objects[idx];
        let LoadedObject {
            soname: obj_soname,
            bytes,
            mapped,
            ..
        } = obj;
        let img = ElfImage::parse(bytes).map_err(|error| LinkError::Parse {
            object: obj_soname.clone(),
            error,
        })?;
        mapped
            .relocate_symbols_partial(&img, scope, page_size)
            .map_err(|error| LinkError::Map {
                object: obj_soname.clone(),
                error,
            })
    }
}

pub struct Linker {
    search_paths: Vec<PathBuf>,
    host_fallback: bool,
    tolerate_missing_deps: bool,
}

impl Linker {
    pub fn new<I, P>(search_paths: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        Self {
            search_paths: search_paths.into_iter().map(Into::into).collect(),
            host_fallback: false,
            tolerate_missing_deps: false,
        }
    }

    pub fn with_host_fallback(mut self, enabled: bool) -> Self {
        self.host_fallback = enabled;
        self
    }

    pub fn with_tolerate_missing_deps(mut self, enabled: bool) -> Self {
        self.tolerate_missing_deps = enabled;
        self
    }

    pub fn load(&self, root_path: impl AsRef<Path>) -> Result<LoadedImageSet, LinkError> {
        #[cfg(target_arch = "aarch64")]
        {
            use super::bionic_tls_slots;
            if !bionic_tls_slots::at_thread_pointer() {
                return Err(LinkError::BionicTlsLayout);
            }
            if !bionic_tls_slots::stack_guard_seeded() {
                return Err(LinkError::BionicStackGuard);
            }
        }
        let page = host_page_size();
        let root_path = root_path.as_ref().to_path_buf();

        let mut objects: Vec<LoadedObject> = Vec::new();
        let mut loaded: HashMap<String, usize> = HashMap::new();

        let mut missing_deps: Vec<MissingDep> = Vec::new();

        let mut queue: Vec<PendingLoad> = vec![PendingLoad {
            path: root_path.clone(),
            requested: None,
        }];
        let mut head = 0usize;

        while head < queue.len() {
            let pending = queue[head].clone();
            head += 1;

            if let Some(req) = &pending.requested {
                if loaded.contains_key(req) {
                    continue;
                }
            }

            let (object, needed) = self.load_one(&pending, page)?;
            let soname = object.soname.clone();

            if loaded.contains_key(&soname) {
                continue;
            }
            let idx = objects.len();
            objects.push(object);
            loaded.insert(soname.clone(), idx);
            if let Some(req) = &pending.requested {
                loaded.entry(req.clone()).or_insert(idx);
            }

            for dep in &needed {
                if loaded.contains_key(dep) {
                    continue;
                }
                let Some(dep_path) = self.locate(dep) else {
                    if self.tolerate_missing_deps {
                        if !missing_deps.iter().any(|m| m.soname == *dep) {
                            missing_deps.push(MissingDep {
                                soname: dep.clone(),
                                needed_by: soname.clone(),
                            });
                        }
                        continue;
                    }
                    return Err(LinkError::MissingDependency {
                        soname: dep.clone(),
                        needed_by: soname.clone(),
                    });
                };
                queue.push(PendingLoad {
                    path: dep_path,
                    requested: Some(dep.clone()),
                });
            }
        }

        let mut scope = Scope::new();
        for obj in &objects {
            let img = obj.image().map_err(|error| LinkError::Parse {
                object: obj.soname.clone(),
                error,
            })?;
            scope.push(Box::new(LoadedObjectProvider::new(
                obj.load_base(),
                &img.dynsyms,
            )));
        }
        if self.host_fallback {
            scope.push(Box::new(HostDlsymProvider));
        }

        let mut tls_layout = TlsLayout::new();
        let mut own_tp_offset: HashMap<usize, i64> = HashMap::new();
        for (idx, obj) in objects.iter().enumerate() {
            let img = obj.image().map_err(|error| LinkError::Parse {
                object: obj.soname.clone(),
                error,
            })?;
            if let Some(tp_offset) = add_static_tls(&mut tls_layout, &obj.soname, &obj.bytes, &img)?
            {
                own_tp_offset.insert(idx, tp_offset);
            }
        }

        let mut stats = RelocStats::default();
        let mut unresolved: Vec<UnresolvedSymbol> = Vec::new();

        for idx in (0..objects.len()).rev() {
            let obj = &mut objects[idx];
            let soname = obj.soname.clone();
            let map_stats = obj.map_stats;
            let LoadedObject {
                bytes,
                mapped,
                sym_stats: obj_sym_stats,
                tls_stats: obj_tls_stats,
                ..
            } = obj;

            let img = ElfImage::parse(bytes).map_err(|error| LinkError::Parse {
                object: soname.clone(),
                error,
            })?;

            let relas = img.relocations().map_err(|error| LinkError::Parse {
                object: soname.clone(),
                error,
            })?;
            stats.irelative_deferred += relas
                .iter()
                .filter(|r| r.kind == RelocKind::IRelative)
                .count();

            let object_unresolved = enumerate_unresolved_strong(&relas, &img, &scope, &soname);

            let (sym_stats, tls_stats) = if object_unresolved.is_empty() {
                let sym_stats = mapped
                    .relocate_symbols(&img, &scope, page)
                    .map_err(|error| LinkError::Map {
                        object: soname.clone(),
                        error,
                    })?;

                let inner = ScopedResolver::new(&scope, &img.dynsyms);
                let tls_stats = mapped
                    .relocate_tls(
                        &img,
                        &inner,
                        &tls_layout,
                        own_tp_offset.get(&idx).copied(),
                        page,
                    )
                    .map_err(|error| LinkError::Map {
                        object: soname.clone(),
                        error,
                    })?;
                (sym_stats, tls_stats)
            } else {
                unresolved.extend(object_unresolved);
                (SymbolRelocStats::default(), TlsRelocStats::default())
            };

            stats.accumulate(map_stats, sym_stats, tls_stats);
            *obj_sym_stats = sym_stats;
            *obj_tls_stats = tls_stats;
        }

        let mut relro_applied = 0usize;
        for obj in &objects {
            let img = obj.image().map_err(|error| LinkError::Parse {
                object: obj.soname.clone(),
                error,
            })?;
            if let Some(relro) = img.relro {
                obj.mapped
                    .apply_relro(&relro, page)
                    .map_err(|error| LinkError::Map {
                        object: obj.soname.clone(),
                        error,
                    })?;
                relro_applied += 1;
            }
        }

        Ok(LoadedImageSet {
            objects,
            tls_layout,
            stats,
            unresolved,
            missing_deps,
            relro_applied,
        })
    }

    fn load_one(
        &self,
        pending: &PendingLoad,
        page: u64,
    ) -> Result<(LoadedObject, Vec<String>), LinkError> {
        let unreadable = |error: std::io::Error| LinkError::Io {
            path: pending.path.clone(),
            error: error.to_string(),
        };
        let file = File::open(&pending.path).map_err(unreadable)?;
        let bytes = MappedFile::whole(&file).map_err(unreadable)?;

        let ident = pending.requested.clone().unwrap_or_else(|| {
            pending
                .path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| pending.path.display().to_string())
        });

        let img = ElfImage::parse(&bytes).map_err(|error| LinkError::Parse {
            object: ident.clone(),
            error,
        })?;
        if img.abi != Abi::HOST {
            return Err(LinkError::ForeignAbi {
                object: ident,
                abi: img.abi,
                host: Abi::HOST,
            });
        }

        let soname = img
            .soname()
            .map_err(|error| LinkError::DynStrings {
                object: ident.clone(),
                error,
            })?
            .or_else(|| pending.requested.clone())
            .unwrap_or_else(|| ident.clone());

        let needed = img.needed().map_err(|error| LinkError::DynStrings {
            object: soname.clone(),
            error,
        })?;

        let (mapped, map_stats) = MappedObject::map_and_relocate(&img, &file, &bytes, page)
            .map_err(|error| LinkError::Map {
                object: soname.clone(),
                error,
            })?;

        drop(img);

        Ok((
            LoadedObject {
                soname,
                path: pending.path.clone(),
                bytes,
                mapped,
                map_stats,
                sym_stats: SymbolRelocStats::default(),
                tls_stats: TlsRelocStats::default(),
            },
            needed,
        ))
    }

    fn locate(&self, soname: &str) -> Option<PathBuf> {
        if soname.contains('/') {
            let p = PathBuf::from(soname);
            if p.exists() {
                return Some(p);
            }
        }
        for dir in &self.search_paths {
            let candidate = dir.join(soname);
            if candidate.exists() {
                return Some(candidate);
            }
        }
        None
    }
}

#[derive(Clone)]
struct PendingLoad {
    path: PathBuf,
    requested: Option<String>,
}

fn enumerate_unresolved_strong(
    relas: &[Rela],
    img: &ElfImage<'_>,
    scope: &Scope,
    object_soname: &str,
) -> Vec<UnresolvedSymbol> {
    let resolver = ScopedResolver::new(scope, &img.dynsyms);
    let mut out = Vec::new();
    for r in relas {
        if !r.kind.writes_symbol_address() {
            continue;
        }

        if resolver.resolve_symbol(r.sym_index).is_none() {
            let name = img
                .dynsyms
                .get(r.sym_index as usize)
                .map(|s| s.name.clone())
                .unwrap_or_default();
            out.push(UnresolvedSymbol {
                object: object_soname.to_string(),
                name,
                sym_index: r.sym_index,
            });
        }
    }
    out
}

fn add_static_tls(
    layout: &mut TlsLayout,
    object: &str,
    file: &[u8],
    img: &ElfImage<'_>,
) -> Result<Option<i64>, LinkError> {
    let Some(tls) = img.tls else {
        return Ok(None);
    };
    match img.abi {
        Abi::X86_64 => {}
        Abi::Arm64V8a => {
            return Err(LinkError::UnsupportedTls {
                object: object.to_string(),
                abi: img.abi,
            })
        }
    }
    let tdata_off = img
        .vaddr_to_off(tls.vaddr)
        .map_err(|error| LinkError::Parse {
            object: object.to_string(),
            error,
        })?;
    let module =
        MappedObjectTls::add(layout, &tls, file, tdata_off as u64, img).map_err(|error| {
            LinkError::Map {
                object: object.to_string(),
                error,
            }
        })?;
    Ok(Some(module.tp_offset))
}

struct MappedObjectTls;

impl MappedObjectTls {
    fn add(
        layout: &mut TlsLayout,
        tls: &super::elf::TlsSegment,
        file: &[u8],
        tdata_off: u64,
        img: &ElfImage<'_>,
    ) -> Result<super::tls::TlsModule, MapError> {
        layout
            .add_module(tls, file, tdata_off, &img.dynsyms)
            .map_err(|e| MapError::SpanOverflow(tls_err_static(&e)))
    }
}

fn tls_err_static(e: &super::tls::TlsError) -> &'static str {
    use super::tls::TlsError;
    match e {
        TlsError::BadAlign(_) => "PT_TLS p_align not a power of two",
        TlsError::FileLargerThanMem(_, _) => "PT_TLS filesz exceeds memsz",
        TlsError::Overflow(_) => "static-TLS layout arithmetic overflow",
        TlsError::TdataOutOfFile(_) => "PT_TLS .tdata past file bytes",
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::loader::elf::tests::{host_lib_dirs, host_library, put_phdr, ProgramHeader};
    use crate::loader::elf::{PF_R, PF_W, PF_X};
    use std::io::Write;

    const PAGE: u64 = 0x1000;
    const STB_WEAK: u8 = 2;
    const PH_OFF: usize = 0x40;
    const DYN_OFF: u64 = 0x200;
    const RELA_OFF: u64 = 0x400;
    const SYM_OFF: u64 = 0x600;
    const STR_OFF: u64 = 0x800;
    const HASH_OFF: u64 = 0xe00;
    const GLOB_TARGET: u64 = 0xc00;
    const IMG_SIZE: usize = 0x2000;

    const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
    const ELFCLASS64: u8 = 2;
    const ELFDATA2LSB: u8 = 1;
    const EI_CLASS: usize = 4;
    const EI_DATA: usize = 5;
    const ET_DYN: u16 = 3;
    const EHDR_SIZE: usize = 64;
    const PHDR_SIZE: usize = 56;
    const DYN_SIZE: usize = 16;
    const SYM_SIZE: usize = 24;
    const PT_LOAD: u32 = 1;
    const PT_DYNAMIC: u32 = 2;
    const DT_NULL: i64 = 0;
    const DT_NEEDED: i64 = 1;
    const DT_RELA: i64 = 7;
    const DT_RELASZ: i64 = 8;
    const DT_RELAENT: i64 = 9;
    const DT_STRTAB: i64 = 5;
    const DT_STRSZ: i64 = 10;
    const DT_HASH: i64 = 4;
    const DT_SYMTAB: i64 = 6;
    const DT_SYMENT: i64 = 11;
    const DT_SONAME: i64 = 14;
    const DT_INIT: i64 = 12;
    const DT_INIT_ARRAY: i64 = 25;
    const DT_INIT_ARRAYSZ: i64 = 27;
    const RELA_ENT: u64 = 24;
    const INIT_ARRAY_OFF: u64 = 0x1800;
    const INIT_STUB_OFF: u64 = 0x1900;
    const TLS_OFF: u64 = 0x1c00;
    const MOVABS_RAX: [u8; 2] = [0x48, 0xb8];
    const JMP_RAX: [u8; 2] = [0xff, 0xe0];
    const LDR_X16_PLUS_8_BR_X16: [u8; 8] = [0x50, 0x00, 0x00, 0x58, 0x00, 0x02, 0x1f, 0xd6];

    fn put_u16(buf: &mut [u8], off: usize, v: u16) {
        buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
    }
    fn put_u32(buf: &mut [u8], off: usize, v: u32) {
        buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn put_u64(buf: &mut [u8], off: usize, v: u64) {
        buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn build_so(
        soname: &str,
        needed: &[&str],
        export: Option<&str>,
        import: Option<&str>,
    ) -> Vec<u8> {
        let mut buf = vec![0u8; IMG_SIZE];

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
        put_u16(&mut buf, 56, 2);

        put_phdr(
            &mut buf,
            0,
            &ProgramHeader {
                p_type: PT_LOAD,
                p_flags: PF_R | PF_W | PF_X,
                p_offset: 0,
                p_vaddr: 0,
                p_filesz: IMG_SIZE as u64,
                p_memsz: IMG_SIZE as u64,
                p_align: PAGE,
            },
        );
        put_phdr(
            &mut buf,
            1,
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

        let mut strtab = vec![0u8];
        let name_off = |strtab: &mut Vec<u8>, s: &str| -> u64 {
            let off = strtab.len() as u64;
            strtab.extend_from_slice(s.as_bytes());
            strtab.push(0);
            off
        };
        let soname_off = name_off(&mut strtab, soname);
        let needed_offs: Vec<u64> = needed.iter().map(|n| name_off(&mut strtab, n)).collect();
        let export_off = export.map(|e| name_off(&mut strtab, e));
        let import_off = import.map(|i| name_off(&mut strtab, i));
        let strsz = strtab.len() as u64;
        buf[STR_OFF as usize..STR_OFF as usize + strtab.len()].copy_from_slice(&strtab);

        let mut sym_count = 1u64;
        let mut export_index = 0u32;
        let mut import_index = 0u32;
        if let Some(eo) = export_off {
            let s = SYM_OFF as usize + (sym_count as usize) * SYM_SIZE;
            put_u32(&mut buf, s, eo as u32);
            buf[s + 4] = (1 << 4) | 2;
            put_u16(&mut buf, s + 6, 1);
            put_u64(&mut buf, s + 8, 0x1500);
            export_index = sym_count as u32;
            sym_count += 1;
        }
        if let Some(io) = import_off {
            let s = SYM_OFF as usize + (sym_count as usize) * SYM_SIZE;
            put_u32(&mut buf, s, io as u32);
            buf[s + 4] = (1 << 4) | 2;
            put_u16(&mut buf, s + 6, 0);
            import_index = sym_count as u32;
            sym_count += 1;
        }
        let _ = export_index;

        let rela_count = if import.is_some() { 1 } else { 0 };
        if import.is_some() {
            put_u64(&mut buf, RELA_OFF as usize, GLOB_TARGET);
            let r_info =
                ((import_index as u64) << 32) | u64::from(RelocKind::GlobDat.encode(Abi::HOST));
            put_u64(&mut buf, RELA_OFF as usize + 8, r_info);
            put_u64(&mut buf, RELA_OFF as usize + 16, 0);
        }

        let mut slot = 0usize;
        let mut d = |buf: &mut [u8], tag: i64, val: u64| {
            let off = DYN_OFF as usize + slot * DYN_SIZE;
            put_u64(buf, off, tag as u64);
            put_u64(buf, off + 8, val);
            slot += 1;
        };
        d(&mut buf, DT_SONAME, soname_off);
        for no in &needed_offs {
            d(&mut buf, DT_NEEDED, *no);
        }
        d(&mut buf, DT_SYMTAB, SYM_OFF);
        d(&mut buf, DT_SYMENT, SYM_SIZE as u64);
        d(&mut buf, DT_STRTAB, STR_OFF);
        d(&mut buf, DT_STRSZ, strsz);
        d(&mut buf, DT_HASH, HASH_OFF);
        if rela_count > 0 {
            d(&mut buf, DT_RELA, RELA_OFF);
            d(&mut buf, DT_RELASZ, RELA_ENT * rela_count);
            d(&mut buf, DT_RELAENT, RELA_ENT);
        }
        d(&mut buf, DT_NULL, 0);

        assert!(SYM_OFF as usize + (sym_count as usize) * SYM_SIZE <= STR_OFF as usize);
        put_u32(&mut buf, HASH_OFF as usize, 1);
        put_u32(&mut buf, HASH_OFF as usize + 4, sym_count as u32);
        buf
    }

    fn append_dynamic(buf: &mut [u8], entries: &[(i64, u64)]) {
        let null_slot = (0..)
            .find(|slot| {
                let off = DYN_OFF as usize + slot * DYN_SIZE;
                u64::from_le_bytes(buf[off..off + 8].try_into().unwrap()) == DT_NULL as u64
            })
            .expect("fixture dynamic table is DT_NULL-terminated");
        for (slot, &(tag, val)) in (null_slot..).zip(entries.iter().chain(&[(DT_NULL, 0)])) {
            let off = DYN_OFF as usize + slot * DYN_SIZE;
            put_u64(buf, off, tag as u64);
            put_u64(buf, off + 8, val);
        }
    }

    fn jump_stub(abi: Abi, target: u64) -> Vec<u8> {
        let target = target.to_le_bytes();
        match abi {
            Abi::X86_64 => [&MOVABS_RAX[..], &target, &JMP_RAX].concat(),
            Abi::Arm64V8a => [&LDR_X16_PLUS_8_BR_X16[..], &target].concat(),
        }
    }

    pub(crate) fn build_so_with_constructors(
        soname: &str,
        init_target: Option<u64>,
        init_array: &[u64],
    ) -> Vec<u8> {
        let mut buf = build_so(soname, &[], None, None);
        let mut dynamic = Vec::new();
        if let Some(target) = init_target {
            let stub = jump_stub(Abi::HOST, target);
            let start = INIT_STUB_OFF as usize;
            buf[start..start + stub.len()].copy_from_slice(&stub);
            dynamic.push((DT_INIT, INIT_STUB_OFF));
        }
        for (index, &entry) in init_array.iter().enumerate() {
            put_u64(&mut buf, INIT_ARRAY_OFF as usize + index * 8, entry);
        }
        dynamic.push((DT_INIT_ARRAY, INIT_ARRAY_OFF));
        dynamic.push((DT_INIT_ARRAYSZ, 8 * init_array.len() as u64));
        append_dynamic(&mut buf, &dynamic);
        buf
    }

    pub(crate) fn build_so_with_unmapped_init_array(soname: &str) -> Vec<u8> {
        let mut buf = build_so(soname, &[], None, None);
        append_dynamic(
            &mut buf,
            &[(DT_INIT_ARRAY, 2 * IMG_SIZE as u64), (DT_INIT_ARRAYSZ, 8)],
        );
        buf
    }

    pub(crate) fn file_holding(name: &str, bytes: &[u8]) -> File {
        let fd = rustix::fs::memfd_create(name, rustix::fs::MemfdFlags::CLOEXEC)
            .unwrap_or_else(|e| panic!("create a memfd for {name}: {e}"));
        let mut file = File::from(fd);
        file.write_all(bytes)
            .unwrap_or_else(|e| panic!("stage {name} in a memfd: {e}"));
        file
    }

    pub(crate) fn write_so(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        let mut f = std::fs::File::create(&path).expect("create fixture .so");
        f.write_all(bytes).expect("write fixture .so");
        path
    }

    pub(crate) fn temp_dir(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "eclipse-link-test-{tag}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&p).expect("create temp dir");
        p
    }

    #[test]
    fn root_with_one_dep_resolves_cross_object_symbol() {
        let dir = temp_dir("crossobj");
        let root = build_so("root.so", &["dep.so"], None, Some("shared_fn"));
        let dep = build_so("dep.so", &[], Some("shared_fn"), None);
        let root_path = write_so(&dir, "root.so", &root);
        write_so(&dir, "dep.so", &dep);

        let linker = Linker::new([dir.clone()]);
        let set = linker.load(&root_path).expect("link succeeds");

        assert_eq!(set.objects.len(), 2, "root + dep");
        assert_eq!(set.objects[0].soname, "root.so");
        assert_eq!(set.objects[1].soname, "dep.so");
        assert!(set.unresolved.is_empty(), "no unresolved strong symbols");
        assert_eq!(set.stats.glob_dat_applied, 1);

        let dep_base = set.object("dep.so").unwrap().load_base();
        let root_obj = &set.objects[0];
        let got = read_word(root_obj, GLOB_TARGET);
        assert_eq!(got, dep_base.wrapping_add(0x1500));

        std::fs::remove_dir_all(&dir).ok();
    }

    fn read_word(obj: &LoadedObject, vaddr: u64) -> u64 {
        obj.mapped
            .read_u64(vaddr as usize)
            .expect("GOT slot is within the mapped region")
    }

    #[test]
    fn diamond_dedups_shared_dependency() {
        let dir = temp_dir("diamond");
        let a = build_so("A.so", &["B.so", "C.so"], None, None);
        let b = build_so("B.so", &["D.so"], None, None);
        let c = build_so("C.so", &["D.so"], None, None);
        let d = build_so("D.so", &[], Some("d_sym"), None);
        let a_path = write_so(&dir, "A.so", &a);
        write_so(&dir, "B.so", &b);
        write_so(&dir, "C.so", &c);
        write_so(&dir, "D.so", &d);

        let linker = Linker::new([dir.clone()]);
        let set = linker.load(&a_path).expect("link succeeds");

        assert_eq!(set.objects.len(), 4, "A,B,C,D — D deduped to one");
        let sonames: Vec<&str> = set.objects.iter().map(|o| o.soname.as_str()).collect();
        assert_eq!(sonames.iter().filter(|s| **s == "D.so").count(), 1);

        assert_eq!(sonames, vec!["A.so", "B.so", "C.so", "D.so"]);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn missing_dependency_is_typed_error() {
        let dir = temp_dir("missing");
        let root = build_so("root.so", &["nonexistent.so"], None, None);
        let root_path = write_so(&dir, "root.so", &root);

        let linker = Linker::new([dir.clone()]);
        match linker.load(&root_path) {
            Err(LinkError::MissingDependency { soname, needed_by }) => {
                assert_eq!(soname, "nonexistent.so");
                assert_eq!(needed_by, "root.so");
            }
            Err(other) => panic!("expected MissingDependency, got {other:?}"),
            Ok(_) => panic!("expected MissingDependency error, but load succeeded"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn dependency_order_is_deterministic_bfs() {
        let dir = temp_dir("order");
        let root = build_so("root.so", &["X.so", "Y.so"], None, None);
        let x = build_so("X.so", &["Z.so"], None, None);
        let y = build_so("Y.so", &[], None, None);
        let z = build_so("Z.so", &[], None, None);
        let root_path = write_so(&dir, "root.so", &root);
        write_so(&dir, "X.so", &x);
        write_so(&dir, "Y.so", &y);
        write_so(&dir, "Z.so", &z);

        let linker = Linker::new([dir.clone()]);
        for _ in 0..5 {
            let set = linker.load(&root_path).expect("link succeeds");
            let sonames: Vec<&str> = set.objects.iter().map(|o| o.soname.as_str()).collect();
            assert_eq!(sonames, vec!["root.so", "X.so", "Y.so", "Z.so"]);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn cycle_does_not_re_enter() {
        let dir = temp_dir("cycle");
        let p = build_so("P.so", &["Q.so"], None, None);
        let q = build_so("Q.so", &["P.so"], None, None);
        let p_path = write_so(&dir, "P.so", &p);
        write_so(&dir, "Q.so", &q);

        let linker = Linker::new([dir.clone()]);
        let set = linker.load(&p_path).expect("link terminates on a cycle");
        let sonames: Vec<&str> = set.objects.iter().map(|o| o.soname.as_str()).collect();
        assert_eq!(sonames, vec!["P.so", "Q.so"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unresolved_strong_is_recorded_not_fabricated() {
        let dir = temp_dir("unresolved");
        let root = build_so("root.so", &[], None, Some("missing_sym"));
        let root_path = write_so(&dir, "root.so", &root);

        let linker = Linker::new([dir.clone()]);
        let set = linker
            .load(&root_path)
            .expect("load still succeeds; gap recorded");
        assert_eq!(set.unresolved.len(), 1);
        assert_eq!(set.unresolved[0].object, "root.so");
        assert_eq!(set.unresolved[0].name, "missing_sym");

        assert_eq!(set.stats.glob_dat_applied, 0);
        assert_eq!(read_word(&set.objects[0], GLOB_TARGET), 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn tolerate_missing_deps_records_instead_of_erroring() {
        let dir = temp_dir("tolerate");

        let root = build_so(
            "root.so",
            &["env_a.so", "env_b.so"],
            None,
            Some("missing_sym"),
        );
        let root_path = write_so(&dir, "root.so", &root);

        let strict = Linker::new([dir.clone()]);
        match strict.load(&root_path) {
            Err(LinkError::MissingDependency { soname, needed_by }) => {
                assert!(soname == "env_a.so" || soname == "env_b.so");
                assert_eq!(needed_by, "root.so");
            }
            Err(other) => panic!("strict mode: expected MissingDependency, got {other:?}"),
            Ok(_) => panic!("strict mode must error on a missing dep, but load succeeded"),
        }

        let tolerant = Linker::new([dir.clone()])
            .with_host_fallback(false)
            .with_tolerate_missing_deps(true);
        let set = tolerant
            .load(&root_path)
            .expect("root-only load succeeds despite absent deps");
        assert_eq!(set.objects.len(), 1, "only the root mapped");
        assert_eq!(set.objects[0].soname, "root.so");

        assert_eq!(set.missing_deps.len(), 2, "{:?}", set.missing_deps);
        let names: Vec<&str> = set.missing_deps.iter().map(|m| m.soname.as_str()).collect();
        assert!(names.contains(&"env_a.so") && names.contains(&"env_b.so"));
        for m in &set.missing_deps {
            assert_eq!(m.needed_by, "root.so");
        }

        assert_eq!(set.unresolved.len(), 1);
        assert_eq!(set.unresolved[0].name, "missing_sym");
        assert_eq!(set.stats.glob_dat_applied, 0);
        assert_eq!(read_word(&set.objects[0], GLOB_TARGET), 0);

        assert!(set.objects[0].map_stats.segments_mapped > 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn drop_unmaps_whole_graph_without_leak() {
        let dir = temp_dir("dropleak");
        let root = build_so("root.so", &["dep.so"], None, Some("shared_fn"));
        let dep = build_so("dep.so", &[], Some("shared_fn"), None);
        let root_path = write_so(&dir, "root.so", &root);
        write_so(&dir, "dep.so", &dep);

        let linker = Linker::new([dir.clone()]);
        for _ in 0..128 {
            let set = linker.load(&root_path).expect("link");
            assert_eq!(set.objects.len(), 2);
            drop(set);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn linker_rejects_a_foreign_abi_image() {
        let dir = temp_dir("foreign-abi");
        let foreign = Abi::HOST.other();
        let mut so = build_so("foreign.so", &[], None, None);
        put_u16(&mut so, 18, foreign.elf_machine());
        let path = write_so(&dir, "foreign.so", &so);

        let err = Linker::new([dir.clone()])
            .load(&path)
            .err()
            .expect("an image built for another machine must not load");
        assert!(
            matches!(
                &err,
                LinkError::ForeignAbi { object, abi, host }
                    if object == "foreign.so" && *abi == foreign && *host == Abi::HOST
            ),
            "unexpected error {err}"
        );
        assert_eq!(
            err.to_string(),
            format!(
                "foreign.so is built for {}; this host is {}",
                foreign.label(),
                Abi::HOST.label()
            )
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    fn build_so_with_tls(abi: Abi) -> Vec<u8> {
        const PT_TLS: u32 = 7;
        let mut buf = build_so("tls.so", &[], None, None);
        put_u16(&mut buf, 18, abi.elf_machine());
        put_u16(&mut buf, 56, 3);
        put_phdr(
            &mut buf,
            2,
            &ProgramHeader {
                p_type: PT_TLS,
                p_flags: PF_R,
                p_offset: TLS_OFF,
                p_vaddr: TLS_OFF,
                p_filesz: 0x10,
                p_memsz: 0x20,
                p_align: 0x10,
            },
        );
        buf
    }

    #[test]
    fn aarch64_pt_tls_is_rejected() {
        let x86_64 = build_so_with_tls(Abi::X86_64);
        let img = ElfImage::parse(&x86_64).expect("x86-64 TLS fixture parses");
        assert_eq!(
            add_static_tls(&mut TlsLayout::new(), "tls.so", &x86_64, &img)
                .expect("x86-64 static TLS is laid out"),
            Some(-0x20)
        );

        let arm64 = build_so_with_tls(Abi::Arm64V8a);
        let img = ElfImage::parse(&arm64).expect("ARM64 TLS fixture parses");
        let err = add_static_tls(&mut TlsLayout::new(), "tls.so", &arm64, &img)
            .expect_err("ARM64 static TLS must be refused");
        assert!(
            matches!(
                &err,
                LinkError::UnsupportedTls { object, abi: Abi::Arm64V8a } if object == "tls.so"
            ),
            "unexpected error {err}"
        );
        assert_eq!(
            err.to_string(),
            "tls.so has a PT_TLS segment, and Eclipse lays out static TLS only for x86-64 code, \
             not ARM64"
        );
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn real_libc_static_tls_is_refused_on_aarch64() {
        let Some(libm_path) = host_library("libm.so.6") else {
            eprintln!("real_libc_static_tls_is_refused_on_aarch64: no host libm.so.6; skipping");
            return;
        };
        let search: Vec<PathBuf> = host_lib_dirs().into_iter().filter(|p| p.exists()).collect();

        let err = Linker::new(search)
            .with_host_fallback(false)
            .load(&libm_path)
            .err()
            .expect("glibc's libc.so.6 carries PT_TLS");
        assert!(
            matches!(
                &err,
                LinkError::UnsupportedTls { object, abi: Abi::Arm64V8a } if object == "libc.so.6"
            ),
            "unexpected error {err}"
        );
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn real_libm_graph_links_and_relocates() {
        let Some(libm_path) = host_library("libm.so.6") else {
            eprintln!("real_libm_graph_links_and_relocates: no host libm.so.6; skipping");
            return;
        };
        let search: Vec<PathBuf> = host_lib_dirs().into_iter().filter(|p| p.exists()).collect();

        let linker = Linker::new(search).with_host_fallback(false);
        let set = linker
            .load(&libm_path)
            .unwrap_or_else(|e| panic!("link libm graph: {e}"));

        let sonames: Vec<&str> = set.objects.iter().map(|o| o.soname.as_str()).collect();
        eprintln!(
            "real_libm_graph: objects={sonames:?} stats={:?} unresolved={}",
            set.stats,
            set.unresolved.len()
        );
        assert_eq!(set.objects[0].soname, "libm.so.6", "root is libm");
        assert!(
            set.object("libc.so.6").is_some(),
            "libc.so.6 loaded as a dep"
        );

        let ld_count = sonames.iter().filter(|s| s.starts_with("ld-linux")).count();
        assert_eq!(ld_count, 1, "ld-linux deduped to one object: {sonames:?}");

        for obj in &set.objects {
            assert!(obj.load_base() != 0, "{}: real base", obj.soname);
            assert!(
                obj.map_stats.segments_mapped > 0,
                "{}: segments",
                obj.soname
            );
        }

        let libm = &set.objects[0];
        let libm_unresolved: Vec<&UnresolvedSymbol> = set
            .unresolved
            .iter()
            .filter(|u| u.object == "libm.so.6")
            .collect();
        assert!(
            libm_unresolved.is_empty(),
            "libm must have no unresolved strong symbols: {libm_unresolved:?}"
        );

        let libm_image = libm.image().expect("parse mapped libm");
        let libm_relas = libm_image.relocations().expect("decode libm relocations");
        let expected_symbol_relocs = libm_relas
            .iter()
            .filter(|rela| rela.kind.writes_symbol_address())
            .count();
        assert!(
            expected_symbol_relocs > 0,
            "host libm must exercise symbol relocation"
        );
        assert_eq!(
            libm.sym_stats.total_applied(),
            expected_symbol_relocs,
            "every libm symbol relocation applies: {:?}",
            libm.sym_stats
        );

        let expected_tpoff64 = libm_relas
            .iter()
            .filter(|rela| rela.kind == RelocKind::TpOff64)
            .count();
        assert_eq!(
            libm.tls_stats.tpoff64_applied, expected_tpoff64,
            "every libm TPOFF64 applies via the multi-module TLS layout"
        );

        let errno_off = set.tls_layout.tp_offset_of("errno");
        assert!(
            errno_off.is_some_and(|v| v < 0),
            "errno tp-relative offset must be negative (variant-II): {errno_off:?}"
        );

        let expected_irelative = set
            .objects
            .iter()
            .map(|object| {
                let image = object.image().expect("parse linked object");
                image
                    .relocations()
                    .expect("decode linked object relocations")
                    .iter()
                    .filter(|rela| rela.kind == RelocKind::IRelative)
                    .count()
            })
            .sum::<usize>();
        assert_eq!(
            set.stats.irelative_deferred, expected_irelative,
            "every graph IRELATIVE is recorded as deferred: {:?}",
            set.stats
        );

        drop(set);
    }

    fn roblox_native_libs_apk() -> Option<PathBuf> {
        crate::apk::ApkSetPaths::from_env()
            .expect("ECLIPSE_ROBLOX_APK must name an APK or a directory holding base.apk")
            .map(|paths| paths.native_libs().to_path_buf())
    }

    fn staged_apk_library(apk: &mut crate::apk::Apk, filename: &str) -> (File, PathBuf) {
        use std::os::fd::AsRawFd;

        let entry = format!("lib/{}/{filename}", crate::abi::Abi::HOST.android_name());
        let bytes = apk
            .read_entry(&entry)
            .unwrap_or_else(|e| panic!("read {entry} from APK: {e}"));
        let staged = file_holding(filename, &bytes);
        let path = PathBuf::from(format!("/proc/self/fd/{}", staged.as_raw_fd()));
        (staged, path)
    }

    #[test]
    fn real_libroblox_maps_base_relocates_and_honors_relro_root_only() {
        let Some(apk_path) = roblox_native_libs_apk() else {
            eprintln!("real_libroblox_maps_...: no Roblox APK; skipping");
            return;
        };

        let mut apk = crate::apk::Apk::open(&apk_path).expect("open Roblox APK");
        let (_staged, so_path) = staged_apk_library(&mut apk, "libroblox.so");

        let linker = Linker::new(Vec::<PathBuf>::new())
            .with_host_fallback(false)
            .with_tolerate_missing_deps(true);

        let t0 = std::time::Instant::now();
        let set = linker
            .load(&so_path)
            .unwrap_or_else(|e| panic!("root-only map+base-relocate of libroblox: {e}"));
        let elapsed = t0.elapsed();

        assert_eq!(set.objects.len(), 1, "root-only: only libroblox is mapped");
        let obj = &set.objects[0];
        assert_eq!(obj.soname, "libroblox.so");

        let img = obj.image().expect("re-parse libroblox image");
        assert!(!img.loads.is_empty(), "libroblox has PT_LOAD segments");
        assert_eq!(
            obj.map_stats.segments_mapped,
            img.loads.len(),
            "every libroblox PT_LOAD segment is mapped"
        );
        let base = obj.load_base();
        let span = obj.mapped.span() as u64;

        let page = host_page_size();
        let max_end = img
            .loads
            .iter()
            .map(|s| s.vaddr + s.mem_size)
            .max()
            .expect("loads");
        assert_eq!(
            span,
            max_end.div_ceil(page) * page,
            "the reservation starts at vaddr 0 and ends at the page-rounded end of the last PT_LOAD"
        );

        for seg in &img.loads {
            if seg.mem_size > seg.file_size && seg.mem_size > 0 {
                let last = (seg.vaddr + seg.mem_size - 1) as usize;
                let last_aligned = last & !7;
                let w = obj.mapped.read_u64(last_aligned).expect("read bss tail");

                assert_eq!(
                    w, 0,
                    "bss tail of segment vaddr={:#x} must be zero",
                    seg.vaddr
                );
            }
        }

        let relas = img.relocations().expect("decode relocations");
        let relatives: Vec<&Rela> = relas
            .iter()
            .filter(|r| r.kind == RelocKind::Relative)
            .collect();
        assert!(!relatives.is_empty(), "libroblox has RELATIVE relocations");
        assert_eq!(
            set.stats.relative_applied,
            relatives.len(),
            "every decoded RELATIVE reloc is applied"
        );
        assert_eq!(
            obj.map_stats.relative_applied,
            relatives.len(),
            "per-object RELATIVE count matches"
        );

        let mut addends_in_range = 0usize;
        let mut offsets_in_range = 0usize;
        let mut sampled = 0usize;
        let mut sample_values_in_range = 0usize;
        for (i, r) in relatives.iter().enumerate() {
            if (r.addend as u64) < span {
                addends_in_range += 1;
            }
            let off = r.offset as usize;
            if off + 8 <= set.objects[0].mapped.span() {
                offsets_in_range += 1;
                if i % 64 == 0 {
                    let v = obj.mapped.read_u64(off).expect("read relocated slot");
                    sampled += 1;
                    if (base..base + span).contains(&v) {
                        sample_values_in_range += 1;
                    }
                }
            }
        }
        assert_eq!(
            addends_in_range,
            relatives.len(),
            "every RELATIVE addend points within the object [0, span)"
        );
        assert_eq!(
            offsets_in_range,
            relatives.len(),
            "every RELATIVE slot lies inside the mapping"
        );
        assert_eq!(
            sample_values_in_range, sampled,
            "every sampled relocated slot value lands in [base, base+span)"
        );

        assert!(
            img.relro.is_some(),
            "libroblox declares PT_GNU_RELRO (the doc-confirmed region)"
        );
        assert_eq!(
            set.relro_applied, 1,
            "the one PT_GNU_RELRO region was hardened read-only after relocation"
        );

        let count_kind = |kind: RelocKind| relas.iter().filter(|r| r.kind == kind).count();
        let glob_dat = count_kind(RelocKind::GlobDat);
        let abs64 = count_kind(RelocKind::Abs64);
        let jump_slot = count_kind(RelocKind::JumpSlot);
        let symbol_relocs = glob_dat + abs64 + jump_slot;
        assert!(glob_dat > 0, "libroblox has GLOB_DAT relocs");
        assert!(jump_slot > 0, "libroblox has JUMP_SLOT relocs");
        assert_eq!(
            relatives.len() + symbol_relocs,
            relas.len(),
            "every libroblox reloc is RELATIVE, GLOB_DAT, ABS64 or JUMP_SLOT"
        );

        assert_eq!(
            set.stats.glob_dat_applied + set.stats.jump_slot_applied + set.stats.abs64_applied,
            0,
            "no symbol reloc applied in root-only mode (deps absent)"
        );
        assert!(
            relas
                .iter()
                .filter(|r| r.kind.writes_symbol_address())
                .all(|r| img
                    .dynsyms
                    .get(r.sym_index as usize)
                    .is_some_and(|s| !s.name.is_empty())),
            "every symbol reloc binds a decoded, named dynsym"
        );
        let mut strong_import_relocs: Vec<(u32, &str)> = relas
            .iter()
            .filter(|r| r.kind.writes_symbol_address())
            .filter_map(|r| {
                let sym = &img.dynsyms[r.sym_index as usize];
                let strong_import = sym.shndx == 0 && sym.bind != STB_WEAK;
                strong_import.then_some((r.sym_index, sym.name.as_str()))
            })
            .collect();
        strong_import_relocs.sort_unstable();
        assert!(
            !strong_import_relocs.is_empty(),
            "libroblox has strong imports"
        );
        let mut recorded: Vec<(u32, &str)> = set
            .unresolved
            .iter()
            .map(|u| (u.sym_index, u.name.as_str()))
            .collect();
        recorded.sort_unstable();
        assert_eq!(
            recorded, strong_import_relocs,
            "each strong-import reloc is recorded unresolved under its own symbol (not faked)"
        );
        for u in &set.unresolved {
            assert_eq!(u.object, "libroblox.so");
        }
        eprintln!(
            "libroblox deferred symbol relocs: {} recorded unresolved (of {symbol_relocs}: {glob_dat} GLOB_DAT + {abs64} ABS64 + {jump_slot} JUMP_SLOT)",
            set.unresolved.len()
        );

        let needed = img.needed().expect("decode DT_NEEDED");
        let mut missing: Vec<&str> = set.missing_deps.iter().map(|m| m.soname.as_str()).collect();
        missing.sort_unstable();
        let mut expected_missing: Vec<&str> = needed.iter().map(String::as_str).collect();
        expected_missing.sort_unstable();
        assert_eq!(
            missing, expected_missing,
            "every bionic DT_NEEDED is recorded as missing (env-provided)"
        );
        for dep in ["libc.so", "libm.so", "libdl.so", "liblog.so"] {
            assert!(
                missing.contains(&dep),
                "missing-dep surface must include {dep}: {missing:?}"
            );
        }

        eprintln!(
            "real_libroblox root-only: span={span:#x} (~{} MiB) segments={} RELATIVE_applied={} (all in-range; {sampled} slots sampled) RELR_applied={} RELRO_applied={} symbol_relocs_deferred={symbol_relocs} unresolved_recorded={} missing_deps={} reloc_wall_time={:?}",
            span / (1024 * 1024),
            obj.map_stats.segments_mapped,
            set.stats.relative_applied,
            set.stats.relr_applied,
            set.relro_applied,
            set.unresolved.len(),
            set.missing_deps.len(),
            elapsed,
        );

        drop(set);
    }

    #[test]
    fn real_libroblox_bionic_env_resolves_categorizes_and_partially_applies() {
        use crate::loader::bionic_env::import_census::{categorize_imports, ImportCategory};
        use crate::loader::bionic_env::BionicEnv;

        let Some(apk_path) = roblox_native_libs_apk() else {
            eprintln!("real_libroblox_bionic_env_...: no Roblox APK; skipping");
            return;
        };

        let mut apk = crate::apk::Apk::open(&apk_path).expect("open Roblox APK");
        let (_staged, so_path) = staged_apk_library(&mut apk, "libroblox.so");

        let linker = Linker::new(Vec::<PathBuf>::new())
            .with_host_fallback(false)
            .with_tolerate_missing_deps(true);
        let mut set = linker
            .load(&so_path)
            .unwrap_or_else(|e| panic!("root-only map+base-relocate of libroblox: {e}"));
        assert_eq!(set.objects.len(), 1, "root-only: only libroblox is mapped");
        let page = host_page_size();

        let base = set.objects[0].load_base();
        let img = set.objects[0].image().expect("re-parse libroblox");
        let dynsyms = img.dynsyms.clone();

        let all_relas = img.relocations().expect("decode libroblox relocations");
        drop(img);

        let bionic = BionicEnv::with_host_baseline(true, false);

        let mut full_scope = Scope::new();
        full_scope.push(Box::new(LoadedObjectProvider::new(base, &dynsyms)));
        for p in bionic.into_providers() {
            full_scope.push(p);
        }

        let report = categorize_imports(&all_relas, &dynsyms, &full_scope);

        eprintln!(
            "\n=== libroblox UND import categorization (total={}) ===",
            report.total
        );
        eprintln!("{:<14} {:>9} {:>11}", "category", "resolved", "unresolved");
        let mut total_resolved = 0usize;
        let mut total_unresolved = 0usize;
        for (cat, (res, unres)) in &report.category_counts {
            eprintln!("{cat:<14} {res:>9} {unres:>11}");
            total_resolved += res;
            total_unresolved += unres;
        }
        eprintln!(
            "{:<14} {:>9} {:>11}",
            "TOTAL", total_resolved, total_unresolved
        );
        eprintln!(
            "host-resolved (baseline): {} | work-list (Eclipse-native): {}",
            report.resolved_count(),
            report.unresolved_count()
        );

        eprintln!(
            "\n--- Eclipse-bionic-native WORK-LIST ({} unresolved-strong, by category) ---",
            report.unresolved_count()
        );
        let worklist: std::collections::BTreeSet<&str> =
            report.host_unresolved.iter().map(String::as_str).collect();
        for (cat, names) in &report.by_category {
            let in_wl: Vec<&str> = names
                .iter()
                .map(String::as_str)
                .filter(|n| worklist.contains(n))
                .collect();
            if !in_wl.is_empty() {
                eprintln!("[{cat}] ({}) {}", in_wl.len(), in_wl.join(", "));
            }
        }

        assert!(report.total > 0, "libroblox has imports");
        let uncategorized = report
            .by_category
            .get(ImportCategory::Uncategorized.label());
        assert!(
            uncategorized.is_none(),
            "every libroblox import falls into a known category: {uncategorized:?}"
        );

        for cat in ["ndk-android", "media-ndk", "audio", "liblog"] {
            if let Some((res, _unres)) = report.category_counts.get(cat) {
                assert_eq!(
                    *res, 0,
                    "category {cat} has no host equivalent → 0 host-resolved"
                );
            }
        }

        let stats = set
            .relocate_object_symbols_partial("libroblox.so", &full_scope, page)
            .expect("partial symbol relocation of libroblox");
        eprintln!(
            "\npartial symbol apply: applied_nonnull={} applied_weak_zero={} unresolved_strong={} (work-list names={})",
            stats.applied_nonnull,
            stats.applied_weak_zero,
            stats.unresolved_strong,
            stats.unresolved.len(),
        );

        let obj = &set.objects[0];
        let resolver_scope = &full_scope;

        let mut checked_nonnull = 0usize;
        for r in &all_relas {
            if !r.kind.writes_symbol_address() {
                continue;
            }

            let name = dynsyms
                .get(r.sym_index as usize)
                .map(|s| s.name.as_str())
                .unwrap_or("");
            if name.is_empty() {
                continue;
            }
            let resolved = resolver_scope.resolve(name).map(|s| s.addr);
            if let Some(addr) = resolved {
                if addr != 0 {
                    let off = r.offset as usize;
                    if off + 8 <= obj.mapped.span() {
                        let slot = obj.mapped.read_u64(off).expect("read GOT slot");
                        assert_ne!(
                            slot, 0,
                            "applied GOT/PLT slot for resolved symbol {name} must be non-null"
                        );
                        checked_nonnull += 1;
                    }
                }
            }
        }
        eprintln!("verified {checked_nonnull} applied GOT/PLT slots hold a non-null host address");

        assert!(
            stats.applied_nonnull > 0,
            "the host MUST resolve a non-trivial subset (libc/m/pthread) — pipeline proof"
        );
        assert!(
            checked_nonnull > 0,
            "at least one applied slot was verified non-null"
        );

        let mut apply_worklist = stats.unresolved.clone();
        apply_worklist.sort();
        let mut cat_worklist = report.host_unresolved.clone();
        cat_worklist.sort();
        assert_eq!(
            apply_worklist, cat_worklist,
            "the partial apply's unresolved-strong set must equal the categorization work-list"
        );

        assert!(
            !cat_worklist.is_empty(),
            "the Eclipse-bionic-native work-list must be non-empty (NDK/media/audio/log)"
        );

        drop(set);
    }

    #[test]
    fn real_libroblox_eclipse_natives_fully_resolve_all_imports() {
        use crate::loader::bionic_env::import_census::categorize_imports;
        use crate::loader::bionic_env::BionicEnv;
        use crate::loader::native_provider::EclipseNativeProvider;
        use crate::loader::resolve::{HostDlsymProvider, SymbolProvider};

        let Some(apk_path) = roblox_native_libs_apk() else {
            eprintln!("real_libroblox_eclipse_natives_resolve_liblox_libc_ndk_media_and_audio: no Roblox APK; skipping");
            return;
        };

        let mut apk = crate::apk::Apk::open(&apk_path).expect("open Roblox APK");
        let (_staged, so_path) = staged_apk_library(&mut apk, "libroblox.so");

        let linker = Linker::new(Vec::<PathBuf>::new())
            .with_host_fallback(false)
            .with_tolerate_missing_deps(true);
        let mut set = linker
            .load(&so_path)
            .unwrap_or_else(|e| panic!("root-only map+base-relocate of libroblox: {e}"));
        let page = host_page_size();

        let base = set.objects[0].load_base();
        let img = set.objects[0].image().expect("re-parse libroblox");
        let dynsyms = img.dynsyms.clone();
        let all_relas = img.relocations().expect("decode libroblox relocations");
        drop(img);

        let mut baseline_scope = Scope::new();
        baseline_scope.push(Box::new(LoadedObjectProvider::new(base, &dynsyms)));
        for p in BionicEnv::with_host_baseline(true, false).into_providers() {
            baseline_scope.push(p);
        }
        let baseline = categorize_imports(&all_relas, &dynsyms, &baseline_scope);

        let mut eclipse_scope = Scope::new();
        eclipse_scope.push(Box::new(LoadedObjectProvider::new(base, &dynsyms)));
        for p in BionicEnv::with_host_baseline(true, true).into_providers() {
            eclipse_scope.push(p);
        }
        let with_eclipse = categorize_imports(&all_relas, &dynsyms, &eclipse_scope);

        eprintln!(
            "work-list: host-baseline={} | with-Eclipse-natives={}",
            baseline.unresolved_count(),
            with_eclipse.unresolved_count()
        );

        assert!(
            baseline.unresolved_count() > 0,
            "the host baseline leaves a non-empty bionic-only work-list"
        );

        assert_eq!(
            with_eclipse.unresolved_count(),
            0,
            "Eclipse natives shrink the work-list to 0 (FULL resolution, including the variadic liblog C shim)"
        );

        let eclipse_only = EclipseNativeProvider::with_bionic_natives();
        let host_only = HostDlsymProvider;
        let newly_resolved: std::collections::BTreeSet<&str> = baseline
            .host_unresolved
            .iter()
            .map(String::as_str)
            .filter(|n| !with_eclipse.host_unresolved.iter().any(|m| m == n))
            .collect();
        eprintln!(
            "Eclipse-native newly-resolved ({}): {:?}",
            newly_resolved.len(),
            newly_resolved
        );
        assert_eq!(
            newly_resolved.len(),
            baseline.unresolved_count(),
            "every host-baseline work-list import moves to Eclipse-resolved (FULL resolution)"
        );

        for category in ["liblog", "ndk-android", "media-ndk", "audio"] {
            for name in baseline.by_category.get(category).into_iter().flatten() {
                let eclipse = eclipse_only
                    .resolve(name)
                    .unwrap_or_else(|| panic!("{name} ({category}) must resolve to Eclipse"));
                assert_eq!(
                    eclipse_scope.resolve(name).map(|s| s.addr),
                    Some(eclipse.addr),
                    "{name} ({category}) must resolve to the Eclipse-native address"
                );
            }
        }
        for name in &newly_resolved {
            let e = eclipse_only
                .resolve(name)
                .unwrap_or_else(|| panic!("Eclipse provider must own {name}"));
            assert!(e.addr != 0, "Eclipse native {name} address is non-null");

            let scoped = eclipse_scope
                .resolve(name)
                .unwrap_or_else(|| panic!("full Eclipse scope resolves {name}"));
            assert_eq!(
                scoped.addr, e.addr,
                "{name} must resolve to the Eclipse-native address (Eclipse tier wins over host)"
            );

            assert!(
                host_only.resolve(name).is_none(),
                "{name} is a bionic-only name the host glibc does not export"
            );
        }

        for shadowed in [
            "dl_iterate_phdr",
            "dladdr",
            "sigaltstack",
            "getaddrinfo",
            "freeaddrinfo",
            "gai_strerror",
            "getnameinfo",
            "strerror_r",
            "mallinfo",
            "newlocale",
        ] {
            let e = eclipse_only
                .resolve(shadowed)
                .unwrap_or_else(|| panic!("Eclipse provider must own {shadowed}"));
            let scoped = eclipse_scope
                .resolve(shadowed)
                .unwrap_or_else(|| panic!("full Eclipse scope resolves {shadowed}"));
            assert_eq!(
                scoped.addr, e.addr,
                "{shadowed} must resolve to the ECLIPSE address, never fall through to host \
                 glibc (core 1223806: the host walk is blind to Eclipse-mapped modules)"
            );
            assert!(
                host_only.resolve(shadowed).is_some(),
                "{shadowed} is host-shadowed (glibc exports it) — the pin above is load-bearing"
            );
        }

        let stats = set
            .relocate_object_symbols_partial("libroblox.so", &eclipse_scope, page)
            .expect("partial symbol relocation with Eclipse natives");
        eprintln!(
            "Eclipse-native partial apply: applied_nonnull={} applied_weak_zero={} unresolved_strong={} (work-list={})",
            stats.applied_nonnull, stats.applied_weak_zero, stats.unresolved_strong, stats.unresolved.len(),
        );

        assert_eq!(
            stats.unresolved.len(),
            0,
            "applied work-list is 0 (FULL resolution — no unresolved-strong symbols remain)"
        );
        assert_eq!(
            stats.unresolved_strong, 0,
            "no unresolved-strong symbol relocations remain"
        );

        let symbol_relocs: Vec<&Rela> = all_relas
            .iter()
            .filter(|r| r.kind.writes_symbol_address())
            .collect();
        let weak_zero_relocs = symbol_relocs
            .iter()
            .filter(|r| {
                let sym = &dynsyms[r.sym_index as usize];
                match eclipse_scope.resolve(&sym.name) {
                    Some(found) => found.addr == 0,
                    None => sym.bind == STB_WEAK,
                }
            })
            .count();
        assert_eq!(
            stats.applied_nonnull + stats.applied_weak_zero,
            symbol_relocs.len(),
            "FULL resolution fills every GOT/PLT slot"
        );
        assert_eq!(
            stats.applied_weak_zero, weak_zero_relocs,
            "only unresolvable weak imports are bound to zero"
        );

        let obj = &set.objects[0];
        let mut checked_eclipse_slots = 0usize;
        for r in &all_relas {
            if !r.kind.writes_symbol_address() {
                continue;
            }
            let name = dynsyms
                .get(r.sym_index as usize)
                .map(|s| s.name.as_str())
                .unwrap_or("");
            if !newly_resolved.contains(name) {
                continue;
            }
            let expected = eclipse_only.resolve(name).expect("eclipse addr").addr;
            let off = r.offset as usize;
            if off + 8 <= obj.mapped.span() {
                let slot = obj.mapped.read_u64(off).expect("read GOT slot");

                let want = match (r.kind, Abi::HOST) {
                    (RelocKind::Abs64, _) | (_, Abi::Arm64V8a) => {
                        expected.wrapping_add(r.addend as u64)
                    }
                    (_, Abi::X86_64) => expected,
                };
                assert_eq!(
                    slot, want,
                    "GOT slot for Eclipse native {name} must hold the Eclipse address"
                );
                checked_eclipse_slots += 1;
            }
        }
        eprintln!("verified {checked_eclipse_slots} GOT slots hold Eclipse-native addresses");
        assert!(
            checked_eclipse_slots > 0,
            "at least one Eclipse-native GOT slot was verified"
        );

        drop(set);
    }

    #[test]
    fn real_boot_path_loadlibrary_libs_fully_resolve() {
        use crate::loader::bionic_env::BionicEnv;

        let Some(apk_path) = roblox_native_libs_apk() else {
            eprintln!("real_boot_path_loadlibrary_libs_fully_resolve: no Roblox APK; skipping");
            return;
        };

        let mut apk = crate::apk::Apk::open(&apk_path).expect("open Roblox APK");
        let filenames = apk
            .native_lib_filenames(crate::abi::Abi::HOST)
            .expect("list the Roblox APK's native libs");
        let boot_path_libs: Vec<&String> = filenames
            .iter()
            .filter(|f| {
                *f == "libbacktrace-native.so"
                    || *f == "libsurface_util_jni.so"
                    || f.starts_with("libzstd-jni")
            })
            .collect();
        assert!(
            boot_path_libs
                .iter()
                .any(|f| *f == "libbacktrace-native.so"),
            "the APK must carry libbacktrace-native.so (the lib whose loadLibrary proved fatal)"
        );

        for filename in boot_path_libs {
            let (_staged, so_path) = staged_apk_library(&mut apk, filename);

            let linker = Linker::new(Vec::<PathBuf>::new())
                .with_host_fallback(false)
                .with_tolerate_missing_deps(true);
            let mut set = linker
                .load(&so_path)
                .unwrap_or_else(|e| panic!("root-only map+base-relocate of {filename}: {e}"));
            let page = host_page_size();
            let base = set.objects[0].load_base();
            let soname = set.objects[0].soname.clone();
            let dynsyms = {
                let img = set.objects[0].image().expect("re-parse boot-path lib");
                img.dynsyms.clone()
            };
            let mut scope = Scope::new();
            scope.push(Box::new(LoadedObjectProvider::new(base, &dynsyms)));
            for p in BionicEnv::with_host_baseline(true, true).into_providers() {
                scope.push(p);
            }
            let stats = set
                .relocate_object_symbols_partial(&soname, &scope, page)
                .unwrap_or_else(|e| panic!("partial symbol relocation of {filename}: {e}"));
            eprintln!(
                "{filename}: applied_nonnull={} weak_zero={} unresolved_strong={} ({:?})",
                stats.applied_nonnull,
                stats.applied_weak_zero,
                stats.unresolved_strong,
                stats.unresolved
            );

            let boot_global_resolvable = [
                "deflate",
                "deflateEnd",
                "deflateInit2_",
                "deflateInit_",
                "inflate",
                "inflateEnd",
                "inflateInit_",
                "zError",
            ];
            let leaked: Vec<&String> = stats
                .unresolved
                .iter()
                .filter(|n| !boot_global_resolvable.contains(&n.as_str()))
                .collect();
            assert!(
                leaked.is_empty(),
                "{filename} has unresolved strong import(s) the BOOT cannot resolve either: \
                 {leaked:?} — its System.loadLibrary would fall through to the apkenv shim \
                 linker (fatal NULL _r_debug_ptr write, core 866509). Provide the missing \
                 native(s) in the Eclipse provider tier."
            );
            drop(set);
        }
    }

    struct EveryNameAt(u64);

    impl crate::loader::resolve::SymbolProvider for EveryNameAt {
        fn resolve(&self, _name: &str) -> Option<crate::loader::resolve::ResolvedSym> {
            Some(crate::loader::resolve::ResolvedSym { addr: self.0 })
        }
    }

    #[test]
    fn arm64_split_libraries_relocate_with_four_kinds() {
        const SYMBOL: u64 = 0x7f00_dead_0000;
        let Some(split) = std::env::var_os("ECLIPSE_ROBLOX_ARM64_SPLIT") else {
            eprintln!(
                "SKIP: set ECLIPSE_ROBLOX_ARM64_SPLIT to Roblox's split_config.arm64_v8a.apk"
            );
            return;
        };

        let mut apk = crate::apk::Apk::open(Path::new(&split)).expect("open the ARM64 split");
        crate::apk::signature::verify_roblox_signature(apk.file())
            .expect("Roblox's certificate signs the ARM64 split");
        let filenames = apk
            .native_lib_filenames(Abi::Arm64V8a)
            .expect("list the ARM64 libraries");
        assert!(
            filenames.iter().any(|f| f == "libroblox.so"),
            "the split carries libroblox.so: {filenames:?}"
        );

        let page = host_page_size();
        let mut scope = Scope::new();
        scope.push(Box::new(EveryNameAt(SYMBOL)));
        for filename in &filenames {
            let entry = format!("lib/{}/{filename}", Abi::Arm64V8a.android_name());
            let bytes = apk
                .read_entry(&entry)
                .unwrap_or_else(|e| panic!("read {entry}: {e}"));
            let img = ElfImage::parse(&bytes).unwrap_or_else(|e| panic!("parse {filename}: {e}"));

            assert_eq!(img.abi, Abi::Arm64V8a, "{filename}");
            assert!(
                img.loads.iter().all(|seg| seg.align >= 0x4000),
                "{filename}: every PT_LOAD is aligned to 16 KiB or more"
            );
            assert!(img.tls.is_none(), "{filename}: no PT_TLS");
            let relas = img
                .relocations()
                .unwrap_or_else(|e| panic!("decode {filename} relocations: {e}"));
            if let Some(other) = relas.iter().find(|r| {
                !matches!(
                    r.kind,
                    RelocKind::Relative
                        | RelocKind::GlobDat
                        | RelocKind::JumpSlot
                        | RelocKind::Abs64
                )
            }) {
                panic!(
                    "{filename}: relocation {} at {:#x}",
                    other.kind, other.offset
                );
            }

            let file = file_holding(filename, &bytes);
            let (mut mapped, map_stats) = MappedObject::map_and_relocate(&img, &file, &bytes, page)
                .unwrap_or_else(|e| panic!("map {filename}: {e}"));
            let sym_stats = mapped
                .relocate_symbols(&img, &scope, page)
                .unwrap_or_else(|e| panic!("symbol-relocate {filename}: {e}"));
            assert_eq!(
                map_stats.relative_applied + sym_stats.total_applied(),
                relas.len(),
                "{filename}: every relocation applies"
            );
            assert_eq!(sym_stats.resolved_nonnull, sym_stats.total_applied());
            for rela in relas.iter().filter(|r| r.kind.writes_symbol_address()) {
                let slot = mapped
                    .read_u64(rela.offset as usize)
                    .expect("read a symbol slot");
                assert_eq!(
                    slot,
                    SYMBOL.wrapping_add(rela.addend as u64),
                    "{filename}: {} slot {:#x} holds S + A",
                    rela.kind,
                    rela.offset
                );
            }

            if filename == "libroblox.so" {
                assert!(img.dyn_info.bind_now(), "libroblox.so: BIND_NOW");
                assert!(
                    img.dyn_info.android_rela.is_some(),
                    "libroblox.so: DT_ANDROID_RELA"
                );
            }
            eprintln!(
                "{filename}: RELATIVE {} GLOB_DAT {} JUMP_SLOT {} ABS64 {} RELR {}",
                map_stats.relative_applied,
                sym_stats.glob_dat_applied,
                sym_stats.jump_slot_applied,
                sym_stats.abs64_applied,
                map_stats.relr_applied
            );
        }
    }

    #[test]
    fn module_registry_enumerates_loader_mapped_and_host_modules() {
        use crate::loader::module_registry::{walk_support, ModuleRecord};

        let dir = temp_dir("phdrwalk");
        let so = build_so("phdrwalk.so", &[], Some("walk_export"), None);
        let so_path = write_so(&dir, "phdrwalk.so", &so);
        let linker = Linker::new(Vec::<PathBuf>::new());
        let set = linker.load(&so_path).expect("map the fixture");
        let obj = &set.objects[0];
        let img = obj.image().expect("re-parse the fixture");
        let rec = ModuleRecord::for_image(
            &obj.path,
            &obj.bytes,
            &img.dynsyms,
            obj.load_base(),
            obj.mapped.span() as u64,
        )
        .expect("derive the registry record");

        assert_eq!(rec.phdr_addr(), obj.load_base() + 0x40);
        assert_eq!(rec.phnum(), 2);

        let records = [rec];
        let (rc, seen) = walk_support::collect(&records);
        assert_eq!(rc, 0, "a never-stopping walk returns 0");
        let ours = seen
            .iter()
            .find(|s| s.addr == obj.load_base())
            .expect("the loader-mapped module must be enumerated");
        assert_eq!(ours.phnum, 2, "dlpi_phnum is the image's phdr count");
        assert!(
            ours.name.ends_with("phdrwalk.so"),
            "dlpi_name is the loaded path (got {})",
            ours.name
        );
        assert_eq!(
            ours.size,
            std::mem::size_of::<crate::loader::module_registry::BionicDlPhdrInfo>(),
            "the size argument versions the full bionic API-30+ struct"
        );
        assert_eq!(
            ours.first_p_type, 1,
            "dlpi_phdr points at the MAPPED phdr table (entry 0 is the fixture's PT_LOAD)"
        );
        assert!(
            seen.iter().any(|s| s.addr != obj.load_base()),
            "the host delegation must enumerate at least one host module"
        );

        let (rc, calls) = walk_support::stop_after_first(&records);
        assert_eq!(rc, 7, "the callback's nonzero rc is the walk's return");
        assert_eq!(calls, 1, "the walk stops at the first nonzero rc");

        drop(set);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn self_cycle_terminates_loading_once() {
        let dir = temp_dir("selfcycle");
        let a = build_so("A.so", &["A.so"], None, None);
        let a_path = write_so(&dir, "A.so", &a);
        let linker = Linker::new([dir.clone()]);
        let set = linker.load(&a_path).expect("self-cycle terminates");
        let sonames: Vec<&str> = set.objects.iter().map(|o| o.soname.as_str()).collect();
        assert_eq!(sonames, vec!["A.so"], "A loaded exactly once");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn deep_dependency_chain_terminates_without_stack_overflow() {
        let dir = temp_dir("deepchain");
        const DEPTH: usize = 64;
        let mut root_path = None;
        for i in 0..DEPTH {
            let name = format!("L{i}.so");
            let next = format!("L{}.so", i + 1);
            let needed: Vec<&str> = if i + 1 < DEPTH {
                vec![next.as_str()]
            } else {
                vec![]
            };
            let so = build_so(&name, &needed, None, None);
            let p = write_so(&dir, &name, &so);
            if i == 0 {
                root_path = Some(p);
            }
        }
        let linker = Linker::new([dir.clone()]);
        let set = linker
            .load(root_path.as_ref().unwrap())
            .expect("deep chain links");
        assert_eq!(
            set.objects.len(),
            DEPTH,
            "every link in the chain loaded once"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn malformed_dependency_object_is_typed_parse_error() {
        let dir = temp_dir("malformeddep");
        let root = build_so("root.so", &["dep.so"], None, None);
        let root_path = write_so(&dir, "root.so", &root);

        write_so(&dir, "dep.so", &vec![0xABu8; 512]);
        let linker = Linker::new([dir.clone()]);
        match linker.load(&root_path) {
            Err(LinkError::Parse { object, .. }) => assert_eq!(object, "dep.so"),
            Err(other) => panic!("expected Parse error for the malformed dep, got {other:?}"),
            Ok(_) => panic!("a garbage dep must not link successfully"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn dependency_with_bad_segment_layout_is_typed_map_error() {
        let dir = temp_dir("badseg");
        let root = build_so("root.so", &["dep.so"], None, None);
        let root_path = write_so(&dir, "root.so", &root);

        let mut dep = build_so("dep.so", &[], None, None);

        let memsz = u64::from_le_bytes(dep[PH_OFF + 40..PH_OFF + 48].try_into().unwrap());
        put_u64(&mut dep, PH_OFF + 32, memsz + PAGE);
        write_so(&dir, "dep.so", &dep);
        let linker = Linker::new([dir.clone()]);
        match linker.load(&root_path) {
            Err(LinkError::Map { object, error }) => {
                assert_eq!(object, "dep.so");
                assert!(
                    matches!(error, MapError::FileSizeExceedsMemSize(_, _)),
                    "expected FileSizeExceedsMemSize, got {error}"
                );
            }
            Err(other) => panic!("expected Map error for the bad-layout dep, got {other:?}"),
            Ok(_) => panic!("a filesz>memsz dep must not map successfully"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}
