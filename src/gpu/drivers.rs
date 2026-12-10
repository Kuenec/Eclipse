use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{fs, io};

use eclipse_config::PciId;

use super::{flatpak_gl_extensions_dir, NVIDIA, SELECTION_OVERRIDES};
use crate::abi::Abi;

const VULKAN_DRIVER_FILES: &str = "VK_DRIVER_FILES";
const EGL_VENDOR_FILES: &str = "__EGL_VENDOR_LIBRARY_FILENAMES";
const DRIVER_CHOICES: [&str; 7] = [
    VULKAN_DRIVER_FILES,
    "VK_ICD_FILENAMES",
    "VK_ADD_DRIVER_FILES",
    "VK_LOADER_DRIVERS_SELECT",
    "VK_LOADER_DRIVERS_DISABLE",
    EGL_VENDOR_FILES,
    "__EGL_VENDOR_LIBRARY_DIRS",
];
const DRM_CLASS: &str = "/sys/class/drm";
const RENDER_NODE_PREFIX: &str = "renderD";
const NVIDIA_KERNEL_DRIVER_NAME: &str = "nvidia";
const NVIDIA_VULKAN_LIBRARY: &str = "libGLX_nvidia.so";
const NVIDIA_EGL_LIBRARY: &str = "libEGL_nvidia.so";
const DEFAULT_CONFIG_DIRS: &str = "/etc/xdg";
const DEFAULT_DATA_DIRS: &str = "/usr/local/share:/usr/share";
const SYSTEM_VULKAN_DRIVERS: &str = "/etc/vulkan/icd.d";
const VULKAN_DRIVERS_SUBDIR: &str = "vulkan/icd.d";
const EGL_VENDORS_SUBDIR: &str = "glvnd/egl_vendor.d";
const SYSTEM_EGL_VENDORS: [&str; 2] = ["/etc/glvnd/egl_vendor.d", "/usr/share/glvnd/egl_vendor.d"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NvidiaDrivers {
    vulkan_manifest: PathBuf,
    egl_vendor: PathBuf,
}

impl NvidiaDrivers {
    #[must_use]
    pub fn find(vulkan_device: Option<PciId>) -> Option<Self> {
        if chooses_drivers(|name| std::env::var_os(name)) {
            return None;
        }
        if vulkan_device.is_some_and(|device| u32::from(device.vendor) != NVIDIA) {
            return None;
        }
        let drivers = render_node_drivers(Path::new(DRM_CLASS)).ok()?;
        if !only_nvidia(&drivers) {
            return None;
        }
        let vulkan_dirs = vulkan_manifest_dirs(
            std::env::var_os("XDG_CONFIG_DIRS"),
            std::env::var_os("XDG_DATA_DIRS"),
        );
        Some(Self {
            vulkan_manifest: manifest_for(&vulkan_dirs, NVIDIA_VULKAN_LIBRARY)?,
            egl_vendor: manifest_for(&egl_vendor_dirs(Abi::HOST), NVIDIA_EGL_LIBRARY)?,
        })
    }

    pub fn apply(&self, command: &mut Command) {
        command
            .env(VULKAN_DRIVER_FILES, &self.vulkan_manifest)
            .env(EGL_VENDOR_FILES, &self.egl_vendor);
    }

    #[must_use]
    pub fn describe(&self) -> String {
        format!(
            "every GPU runs NVIDIA's driver, so Roblox loads only the Vulkan driver {} and the \
             EGL vendor {}",
            self.vulkan_manifest.display(),
            self.egl_vendor.display()
        )
    }
}

fn chooses_drivers(variable: impl Fn(&str) -> Option<OsString>) -> bool {
    DRIVER_CHOICES
        .iter()
        .chain(SELECTION_OVERRIDES.iter())
        .any(|name| variable(name).is_some_and(|value| !value.is_empty()))
}

fn render_node_drivers(drm: &Path) -> io::Result<Vec<OsString>> {
    let mut drivers = Vec::new();
    for entry in fs::read_dir(drm)? {
        let entry = entry?;
        if !entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(RENDER_NODE_PREFIX.as_bytes())
        {
            continue;
        }
        let driver = fs::read_link(entry.path().join("device").join("driver"))?;
        drivers.push(driver.file_name().unwrap_or_default().to_os_string());
    }
    Ok(drivers)
}

fn only_nvidia(drivers: &[OsString]) -> bool {
    !drivers.is_empty()
        && drivers
            .iter()
            .all(|driver| driver == NVIDIA_KERNEL_DRIVER_NAME)
}

fn vulkan_manifest_dirs(
    config_dirs: Option<OsString>,
    data_dirs: Option<OsString>,
) -> Vec<PathBuf> {
    let listed = |value: Option<OsString>, default: &str| {
        let value = value
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| default.into());
        std::env::split_paths(&value)
            .map(|dir| dir.join(VULKAN_DRIVERS_SUBDIR))
            .collect::<Vec<_>>()
    };
    let mut dirs = listed(config_dirs, DEFAULT_CONFIG_DIRS);
    dirs.push(PathBuf::from(SYSTEM_VULKAN_DRIVERS));
    dirs.extend(listed(data_dirs, DEFAULT_DATA_DIRS));
    dirs
}

fn egl_vendor_dirs(abi: Abi) -> Vec<PathBuf> {
    SYSTEM_EGL_VENDORS
        .iter()
        .map(PathBuf::from)
        .chain([flatpak_gl_extensions_dir(abi).join(EGL_VENDORS_SUBDIR)])
        .collect()
}

fn manifest_for(dirs: &[PathBuf], library: &str) -> Option<PathBuf> {
    dirs.iter().find_map(|dir| {
        let mut manifests: Vec<PathBuf> = fs::read_dir(dir)
            .ok()?
            .filter_map(|entry| Some(entry.ok()?.path()))
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .collect();
        manifests.sort();
        manifests
            .into_iter()
            .find(|path| manifest_library(path).is_some_and(|name| name.starts_with(library)))
    })
}

fn manifest_library(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let manifest: serde_json::Value = serde_json::from_str(&text).ok()?;
    let library = Path::new(manifest.get("ICD")?.get("library_path")?.as_str()?);
    Some(library.file_name()?.to_str()?.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!("egd-{tag}-{}", std::process::id()));
            fs::remove_dir_all(&root).ok();
            fs::create_dir_all(&root).unwrap();
            Self(root)
        }

        fn manifest(&self, dir: &str, name: &str, library: &str) -> PathBuf {
            let dir = self.0.join(dir);
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join(name);
            let manifest = serde_json::json!({
                "file_format_version": "1.0.1",
                "ICD": { "library_path": library },
            });
            fs::write(&path, manifest.to_string()).unwrap();
            path
        }

        fn render_node(&self, node: &str, driver: &str) {
            let device = self.0.join(node).join("device");
            fs::create_dir_all(&device).unwrap();
            std::os::unix::fs::symlink(
                format!("../../../../bus/pci/drivers/{driver}"),
                device.join("driver"),
            )
            .unwrap();
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    #[test]
    fn render_nodes_report_their_kernel_drivers_and_other_nodes_are_skipped() {
        let drm = Scratch::new("drm");
        drm.render_node("renderD128", "nvidia");
        drm.render_node("renderD129", "amdgpu");
        fs::create_dir_all(drm.0.join("card0")).unwrap();
        fs::write(drm.0.join("version"), "drm 1.1.0").unwrap();
        let mut drivers = render_node_drivers(&drm.0).unwrap();
        drivers.sort();
        assert_eq!(drivers, ["amdgpu", "nvidia"]);
    }

    #[test]
    fn only_a_machine_whose_every_gpu_runs_nvidias_driver_counts() {
        let names = |names: &[&str]| names.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(only_nvidia(&names(&["nvidia"])));
        assert!(only_nvidia(&names(&["nvidia", "nvidia"])));
        assert!(!only_nvidia(&names(&[])));
        assert!(!only_nvidia(&names(&["nvidia", "i915"])));
        assert!(!only_nvidia(&names(&["nouveau"])));
    }

    #[test]
    fn any_driver_or_device_choice_in_the_environment_is_left_alone() {
        assert!(!chooses_drivers(|_| None));
        assert!(!chooses_drivers(|_| Some(OsString::new())));
        for name in [
            "VK_DRIVER_FILES",
            "__EGL_VENDOR_LIBRARY_DIRS",
            "DRI_PRIME",
            "__NV_PRIME_RENDER_OFFLOAD",
        ] {
            assert!(
                chooses_drivers(|asked| (asked == name).then(|| OsString::from("1"))),
                "{name}"
            );
        }
    }

    #[test]
    fn vulkan_manifests_are_searched_where_the_loader_searches() {
        assert_eq!(
            vulkan_manifest_dirs(None, None),
            [
                "/etc/xdg/vulkan/icd.d",
                "/etc/vulkan/icd.d",
                "/usr/local/share/vulkan/icd.d",
                "/usr/share/vulkan/icd.d"
            ]
            .map(PathBuf::from)
        );
        assert_eq!(
            vulkan_manifest_dirs(
                Some("/app/etc/xdg:/etc/xdg".into()),
                Some("/app/share:/usr/share".into())
            ),
            [
                "/app/etc/xdg/vulkan/icd.d",
                "/etc/xdg/vulkan/icd.d",
                "/etc/vulkan/icd.d",
                "/app/share/vulkan/icd.d",
                "/usr/share/vulkan/icd.d"
            ]
            .map(PathBuf::from)
        );
    }

    #[test]
    fn egl_vendors_are_searched_in_glvnds_and_the_flatpak_gl_directories() {
        assert_eq!(
            egl_vendor_dirs(Abi::X86_64),
            [
                "/etc/glvnd/egl_vendor.d",
                "/usr/share/glvnd/egl_vendor.d",
                "/usr/lib/x86_64-linux-gnu/GL/glvnd/egl_vendor.d"
            ]
            .map(PathBuf::from)
        );
    }

    #[test]
    fn the_first_directory_naming_the_library_supplies_its_manifest() {
        let dirs = Scratch::new("manifests");
        dirs.manifest("first", "lvp_icd.x86_64.json", "libvulkan_lvp.so");
        fs::write(dirs.0.join("first").join("broken.json"), "{").unwrap();
        let wanted = dirs.manifest("second", "nvidia_icd.json", "libGLX_nvidia.so.0");
        dirs.manifest("third", "nvidia_icd.json", "/opt/nvidia/libGLX_nvidia.so.0");
        let searched = ["missing", "first", "second", "third"].map(|dir| dirs.0.join(dir));
        assert_eq!(manifest_for(&searched, NVIDIA_VULKAN_LIBRARY), Some(wanted));
        assert_eq!(manifest_for(&searched[..2], NVIDIA_VULKAN_LIBRARY), None);
        let absolute = dirs.0.join("third").join("nvidia_icd.json");
        assert_eq!(
            manifest_for(&searched[3..], NVIDIA_VULKAN_LIBRARY),
            Some(absolute)
        );
    }

    #[test]
    fn the_client_is_given_exactly_the_found_manifests() {
        let drivers = NvidiaDrivers {
            vulkan_manifest: PathBuf::from("/usr/share/vulkan/icd.d/nvidia_icd.json"),
            egl_vendor: PathBuf::from("/usr/share/glvnd/egl_vendor.d/10_nvidia.json"),
        };
        let mut client = Command::new("eclipse");
        drivers.apply(&mut client);
        let mut set: Vec<_> = client
            .get_envs()
            .map(|(name, value)| (name.to_owned(), value.map(ToOwned::to_owned)))
            .collect();
        set.sort();
        assert_eq!(
            set,
            [
                (
                    OsString::from("VK_DRIVER_FILES"),
                    Some(OsString::from("/usr/share/vulkan/icd.d/nvidia_icd.json"))
                ),
                (
                    OsString::from("__EGL_VENDOR_LIBRARY_FILENAMES"),
                    Some(OsString::from(
                        "/usr/share/glvnd/egl_vendor.d/10_nvidia.json"
                    ))
                ),
            ]
        );
    }
}
