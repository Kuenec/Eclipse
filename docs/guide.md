# Eclipse user guide

Commands are run as `flatpak run io.github.kuenec.Eclipse <command>`.

## Install from your own files

```bash
flatpak run io.github.kuenec.Eclipse install ~/Downloads/base.apk ~/Downloads/split_config.x86_64.apk
```

This accepts the two APKs, a folder holding them, or an `.apks`, `.xapk` or `.apkm` bundle. Eclipse can read your Downloads folder. **Install from files** in Settings does the same without a terminal.

## Download from Google Play

`update --play` downloads Roblox from Google Play after a one-time `play-login`. Once you have signed in, automatic updates also check Google Play next to APKPure and install the newest release either offers.

> [!WARNING]
> Google may restrict accounts that use unofficial Play clients. Use a secondary account.

## Updating Eclipse

When Eclipse starts, it asks Flatpak for a newer Eclipse at most every six hours, and at once when your NVIDIA driver has no matching Flatpak driver. Flatpak installs what it finds, along with the GNOME runtime and GPU drivers that sit in the same installation, and Eclipse starts again in the new version. If Flatpak has not answered within three seconds, Roblox starts and the update is used from the next start.

The first time, your desktop asks whether Eclipse may update itself. `flatpak permission-set flatpak updates io.github.kuenec.Eclipse no` turns this off, and `yes` turns it on again. A release that needs new permissions is left to `flatpak update`.

## Browser Play button

If another app handles Roblox links, make Eclipse the default:

```bash
xdg-mime default io.github.kuenec.Eclipse.UrlHandler.desktop x-scheme-handler/roblox-player x-scheme-handler/roblox
```

## Voice chat

Voice chat uses the microphone chosen under **Audio** in Settings, or your system's default one. Roblox's own audio settings list it as Android audio output.

## Robux

Roblox for Android sells Robux and Premium only through Google Play, so buying them in Eclipse shows Roblox's "Please setup Google Play Store" message. Buy them at [roblox.com](https://www.roblox.com/upgrades/robux) in a browser.

## Controllers

Controllers need Flatpak 1.16 or newer. On older Flatpak, run `flatpak override --user --device=all io.github.kuenec.Eclipse`. A controller SDL does not recognize needs an [SDL mapping](https://wiki.libsdl.org/SDL3/SDL_HINT_GAMECONTROLLERCONFIG): `flatpak override --user --env=SDL_GAMECONTROLLERCONFIG="<mapping>" io.github.kuenec.Eclipse`. Eclipse can read input devices for controllers, which includes keyboards if your user is in the `input` group. To remove that access, run `flatpak override --user --nodevice=input io.github.kuenec.Eclipse`; to only turn controllers off, set `allow_gamepad_permission` to `false`.

## ARM

Eclipse's 64-bit ARM build is not published and has not been tested with Roblox yet. To try it, download the `eclipse-aarch64.flatpak` artifact of a release tag's [Flatpak run](https://github.com/Kuenec/Eclipse/actions/workflows/flatpak.yml) while signed in to GitHub and install it with `flatpak install --user eclipse-aarch64.flatpak`, or build it from source as [CONTRIBUTING.md](../CONTRIBUTING.md) describes. It needs a Linux kernel with 4 KiB memory pages, which Raspberry Pi 4, RK3588 boards and Snapdragon X laptops use. On a Raspberry Pi 5, add `kernel=kernel8.img` to `/boot/firmware/config.txt` and reboot. Apple Silicon kernels use 16 KiB pages, which Eclipse does not support yet. The GPU needs a Vulkan or OpenGL ES driver, such as Mesa's Turnip, V3DV or PanVK. To install from your own files, use `split_config.arm64_v8a.apk` in place of `split_config.x86_64.apk`.

## Variable refresh rate

On Wayland, Eclipse marks its game window as a game, which compositors such as Hyprland (`misc:vrr = 3`) use to turn on variable refresh rate in fullscreen.

## Display scale

Roblox's interface follows the scale your desktop gives Eclipse's launch window. After you move Eclipse to a monitor with another scale, the interface changes size at its next launch.

## Light and dark

Eclipse tells Roblox whether your desktop prefers a dark appearance each time it starts.

## Settings

| Key | Default | Effect |
|---|---|---|
| `fflags` | `{}` | Fast Flags passed to Roblox |
| `touch_mode` | `"off"` | `"on"` sends clicks and touchscreen fingers as touch and shows Roblox's mobile UI; `"fake-off"` does the same with the desktop UI; with `"off"`, a touchscreen's first finger acts as the mouse |
| `graphics_optimization_mode` | `"balanced"` | `"performance"` pins Eclipse to physical cores |
| `enable_gamemode` | `true` | Turns on GameMode while Roblox runs, if GameMode is installed |
| `allow_gamepad_permission` | `true` | `false` turns controllers off |
| `audio_output_device` | `"default"` | The speakers or headphones Roblox plays to, named as `pactl list short sinks` names them |
| `audio_input_device` | `"default"` | The microphone Roblox records from, named as `pactl list short sources` names it |
| `roblox_auto_update` | `true` | `false` stops launches from updating Roblox; `update` and `run --check-update` still do |
| `close_on_leave` | `"browser"` | Closes Eclipse when you leave an experience that a link started; `true` closes it after any experience, `false` never |
| `server_location_indicator_enabled` | `false` | Shows where the Roblox server is in the window title and a notification. ipinfo.io receives the server's address and sees your IP address |
| `vulkan_device` | `null` | The GPU Roblox and Eclipse render on, as `"vendor:device"` from `lspci -nn`, such as `"10de:2f04"`; `null` prefers a discrete GPU |
| `use_opengl` | `false` | `true` makes Roblox draw with OpenGL ES instead of Vulkan, which Eclipse also does when it finds no usable Vulkan GPU; on X11, OpenGL ES is capped at the monitor's refresh rate |
| `unfocused_fps_limit` | `null` | Caps Roblox at 1 to 240 frames per second while another window has focus; while its window is hidden or minimized, Roblox draws at most 5. Neither applies with OpenGL ES |

The settings window, `config set KEY VALUE` and `config unset KEY` change one key and keep every other key and value as written.

## Files

Eclipse keeps its files in `~/.var/app/io.github.kuenec.Eclipse/`:

| What | Where |
|---|---|
| Settings | `config/eclipse/config.json` |
| Roblox | `data/eclipse/roblox/` |
| Game data | `data/eclipse/app-data/` |
| Logs of the last five launches and their bug reports | `data/eclipse/app-data/logs/` |
| Roblox's cache, trimmed above 512 MiB | `cache/eclipse/client-cache/` |
| The experience you are in, for stream tools | `data/eclipse/app-data/runtime/session.json`, removed when you leave |
| Captures | `~/Pictures/Roblox/`, or `data/eclipse/app-data/Pictures/` until `xdg-user-dirs-update` sets your Pictures folder |

## Safety

- Eclipse only runs files signed by Roblox Corporation (certificate SHA-256 `44932ea35a17a267372d71b54d1a0cb3da0dca5113e94406ae2fe18090ba1477`), and it never downloads an older version. It keeps the previous Roblox until a new one has been played and closed once: if the new one fails to start twice, Eclipse goes back to it, and `rollback` goes back to it by hand.
- A newer Roblox is installed once the [scheduled test](https://github.com/Kuenec/Eclipse/actions/workflows/roblox.yml) has started it with the released Eclipse, or as soon as Roblox stops accepting the installed version. Eclipse reads the tested versions from this repository's `compatibility` branch and installs the newest Roblox if it cannot. `update` does not wait.
- It never modifies the game. The only Fast Flags it sets on its own are `FFlagGameBasicSettingsFramerateCap5`, which shows Roblox's frame rate menu, `FFlagDisableLegacyRatingPrompt`, which turns off Roblox's "Are you enjoying Roblox?" prompt, and `DFIntBatchThumbnailMinWaitMs` and `DFIntBatchThumbnailMaxWaitMs` at 300, which keep thumbnail requests under Roblox's rate limit; it sets no texture flags.
