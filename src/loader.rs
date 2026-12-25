use eclipse_config::audio::Direction;

pub mod aaudio;
pub(crate) mod bc;
mod bc7;
pub mod bionic_env;
pub mod bionic_locale;
pub mod bionic_pthread;
pub mod bionic_sysconf;
#[cfg(target_arch = "aarch64")]
mod bionic_tls_slots;
pub mod dlfcn;
mod egl_seam;
pub mod elf;
pub mod engine;
pub(crate) mod etc2;
mod fault_registers;
pub mod frame_log;
pub mod init_run;
pub mod jni_mangle;
pub mod jni_register;
pub mod link;
#[cfg(test)]
pub(crate) mod log_capture;
pub mod looper;
pub mod map;
pub mod mediacodec;
pub mod module_registry;
pub mod native_provider;
pub mod ndk_registry;
pub mod opensl;
pub(crate) mod present_pacing;
pub mod reloc;
pub mod resolve;
pub mod stand_in;
mod text_overlay;
pub mod tls;
mod vk_etc2;
pub mod vk_overlay;
pub mod vulkan_wsi;

pub fn reopen_audio_streams(direction: Direction) {
    aaudio::reopen_streams(direction);
    match direction {
        Direction::Output => opensl::reopen_players(),
        Direction::Input => {}
    }
}
