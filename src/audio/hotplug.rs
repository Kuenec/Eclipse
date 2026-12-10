use std::io::{self, BufRead as _, BufReader, Read as _};
use std::process::{Child, ChildStdout, Stdio};

use eclipse_config::audio::{DeviceList, DeviceName, Direction, SoundDevices};
use eclipse_config::SettingKey;
use serde::Deserialize;

use super::{chosen_target, noun, pactl_command, parse_json, query, LOG_TARGET, PACTL};

const FOLLOWER_THREAD: &str = "eclipse-sound-devices";

struct DeviceChanges {
    pactl: Child,
    events: io::Lines<BufReader<ChildStdout>>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum EventKind {
    New,
    Change,
    Remove,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Facility {
    Sink,
    Source,
    Server,
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
struct ServerEvent {
    event: EventKind,
    on: Facility,
}

impl ServerEvent {
    fn moves_devices(&self) -> bool {
        match (self.event, self.on) {
            (EventKind::New | EventKind::Remove, Facility::Sink | Facility::Source)
            | (EventKind::Change, Facility::Server) => true,
            (EventKind::Change, Facility::Sink | Facility::Source)
            | (EventKind::New | EventKind::Remove, Facility::Server)
            | (_, Facility::Other) => false,
        }
    }

    fn may_unpin_streams(&self, direction: Direction) -> bool {
        match (self.event, self.on) {
            (EventKind::Change, Facility::Server) => true,
            (EventKind::Remove, Facility::Sink) => direction == Direction::Output,
            (EventKind::Remove, Facility::Source) => direction == Direction::Input,
            (EventKind::New | EventKind::Change, Facility::Sink | Facility::Source)
            | (EventKind::New | EventKind::Remove, Facility::Server)
            | (_, Facility::Other) => false,
        }
    }
}

impl DeviceChanges {
    fn subscribe() -> Result<Self, String> {
        let mut command = pactl_command(&["subscribe"]);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut pactl = command
            .spawn()
            .map_err(|error| format!("cannot run `{PACTL} subscribe`: {error}"))?;
        let stdout = pactl
            .stdout
            .take()
            .expect("pactl's stdout is piped at spawn");
        Ok(Self {
            pactl,
            events: BufReader::new(stdout).lines(),
        })
    }

    fn next(&mut self) -> Result<ServerEvent, String> {
        loop {
            let line = match self.events.next() {
                Some(Ok(line)) => line,
                Some(Err(error)) => {
                    return Err(format!("cannot read `{PACTL} subscribe`: {error}"))
                }
                None => return Err(self.ended()),
            };
            let event: ServerEvent = parse_json(line.as_bytes(), "subscribe")?;
            if event.moves_devices() {
                return Ok(event);
            }
        }
    }

    fn ended(&mut self) -> String {
        let status = match self.pactl.wait() {
            Ok(status) => status.to_string(),
            Err(error) => format!("cannot wait for it: {error}"),
        };
        let mut said = String::new();
        if let Some(stderr) = self.pactl.stderr.as_mut() {
            if let Err(error) = stderr.read_to_string(&mut said) {
                said = format!("cannot read its error output: {error}");
            }
        }
        match said.trim() {
            "" => format!("`{PACTL} subscribe` ended ({status})"),
            said => format!("`{PACTL} subscribe` ended ({status}): {said}"),
        }
    }
}

impl Drop for DeviceChanges {
    fn drop(&mut self) {
        if let Ok(Some(_)) = self.pactl.try_wait() {
            return;
        }
        if let Err(error) = self.pactl.kill().and_then(|()| self.pactl.wait()) {
            tracing::debug!(target: LOG_TARGET, %error, "cannot stop `{PACTL} subscribe`");
        }
    }
}

pub fn watch_devices(
    mut listed: impl FnMut(&SoundDevices) -> io::Result<()>,
) -> Result<(), String> {
    let mut changes = DeviceChanges::subscribe()?;
    let mut devices = query()?.devices;
    let mut shown = |devices: &SoundDevices| {
        listed(devices).map_err(|error| format!("cannot print the sound devices: {error}"))
    };
    shown(&devices)?;
    loop {
        changes.next()?;
        let now = query()?.devices;
        if now != devices {
            shown(&now)?;
            devices = now;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    Missing,
    Listed,
    SystemDefault,
}

impl Standing {
    fn of(list: &DeviceList, name: &DeviceName) -> Self {
        match (list.find(name), &list.system_default) {
            (None, _) => Self::Missing,
            (Some(_), Some(default)) if default == name => Self::SystemDefault,
            (Some(_), _) => Self::Listed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pinning {
    Pinned,
    MaybeUnpinned,
}

impl Pinning {
    fn seen(standing: Standing) -> Self {
        match standing {
            Standing::Listed => Self::Pinned,
            Standing::Missing | Standing::SystemDefault => Self::MaybeUnpinned,
        }
    }
}

struct ChosenDevice {
    direction: Direction,
    name: DeviceName,
    pinning: Pinning,
}

impl ChosenDevice {
    fn new(direction: Direction, name: DeviceName, devices: &SoundDevices) -> Self {
        let pinning = Pinning::seen(Standing::of(devices.of(direction), &name));
        Self {
            direction,
            name,
            pinning,
        }
    }

    fn heard(&mut self, event: &ServerEvent) {
        if event.may_unpin_streams(self.direction) {
            self.pinning = Pinning::MaybeUnpinned;
        }
    }

    fn reopens_streams(&mut self, devices: &SoundDevices) -> bool {
        let was = self.pinning;
        self.pinning = Pinning::seen(Standing::of(devices.of(self.direction), &self.name));
        was == Pinning::MaybeUnpinned && self.pinning == Pinning::Pinned
    }
}

fn chosen_targets() -> Vec<(Direction, DeviceName)> {
    Direction::ALL
        .into_iter()
        .filter_map(|direction| Some((direction, chosen_target(direction)?)))
        .collect()
}

pub fn follow_chosen_devices(reopen: fn(Direction)) {
    let chosen = chosen_targets();
    if chosen.is_empty() {
        return;
    }
    let follower = std::thread::Builder::new()
        .name(FOLLOWER_THREAD.to_owned())
        .spawn(move || {
            if let Err(error) = follow(chosen, reopen) {
                tracing::warn!(
                    target: LOG_TARGET,
                    "Roblox stops following the chosen sound devices: {error}"
                );
            }
        });
    if let Err(error) = follower {
        tracing::warn!(
            target: LOG_TARGET,
            "Roblox cannot follow the chosen sound devices: {error}"
        );
    }
}

fn follow(chosen: Vec<(Direction, DeviceName)>, reopen: fn(Direction)) -> Result<(), String> {
    let mut changes = DeviceChanges::subscribe()?;
    let devices = query()?.devices;
    let mut chosen: Vec<ChosenDevice> = chosen
        .into_iter()
        .map(|(direction, name)| ChosenDevice::new(direction, name, &devices))
        .collect();
    loop {
        let event = changes.next()?;
        for device in &mut chosen {
            device.heard(&event);
        }
        let devices = match query() {
            Ok(server) => server.devices,
            Err(error) => {
                tracing::warn!(
                    target: LOG_TARGET,
                    "Eclipse cannot list the sound devices after a change: {error}"
                );
                continue;
            }
        };
        for device in &mut chosen {
            if device.reopens_streams(&devices) {
                tracing::info!(
                    target: LOG_TARGET,
                    "Roblox reopens its {} on {} \"{}\"",
                    noun(device.direction),
                    SettingKey::audio_device(device.direction).name(),
                    device.name
                );
                reopen(device.direction);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use eclipse_config::audio::SoundDevice;

    use super::*;

    fn name(name: &str) -> DeviceName {
        DeviceName::parse(name).expect("a device name")
    }

    fn list(names: &[&str], system_default: &str) -> DeviceList {
        DeviceList {
            devices: names
                .iter()
                .map(|device| SoundDevice {
                    name: name(device),
                    description: (*device).to_owned(),
                    monitor: false,
                })
                .collect(),
            system_default: Some(name(system_default)),
        }
    }

    #[test]
    fn only_devices_coming_or_going_and_default_changes_move_devices() {
        let moving: Vec<&str> = [
            r#"{"index":57,"event":"new","on":"sink"}"#,
            r#"{"index":57,"event":"change","on":"sink"}"#,
            r#"{"index":58,"event":"remove","on":"source"}"#,
            r#"{"index":4294967295,"event":"change","on":"server"}"#,
            r#"{"index":12,"event":"new","on":"sink-input"}"#,
            r#"{"index":3,"event":"remove","on":"card"}"#,
        ]
        .into_iter()
        .filter(|line| {
            serde_json::from_str::<ServerEvent>(line)
                .expect("a pactl event")
                .moves_devices()
        })
        .collect();
        assert_eq!(
            moving,
            [
                r#"{"index":57,"event":"new","on":"sink"}"#,
                r#"{"index":58,"event":"remove","on":"source"}"#,
                r#"{"index":4294967295,"event":"change","on":"server"}"#,
            ]
        );
    }

    #[test]
    fn a_chosen_device_is_missing_listed_or_the_system_default() {
        let headset = name("headset");
        assert_eq!(
            Standing::of(&list(&["speakers"], "speakers"), &headset),
            Standing::Missing
        );
        assert_eq!(
            Standing::of(&list(&["speakers", "headset"], "speakers"), &headset),
            Standing::Listed
        );
        assert_eq!(
            Standing::of(&list(&["speakers", "headset"], "headset"), &headset),
            Standing::SystemDefault
        );
    }

    #[test]
    fn removed_devices_and_default_changes_may_unpin_the_streams() {
        let events = [
            r#"{"index":57,"event":"new","on":"sink"}"#,
            r#"{"index":57,"event":"change","on":"sink"}"#,
            r#"{"index":57,"event":"remove","on":"sink"}"#,
            r#"{"index":58,"event":"remove","on":"source"}"#,
            r#"{"index":4294967295,"event":"change","on":"server"}"#,
            r#"{"index":12,"event":"remove","on":"sink-input"}"#,
        ];
        let unpinning = |direction| -> Vec<&str> {
            events
                .into_iter()
                .filter(|line| event(line).may_unpin_streams(direction))
                .collect()
        };
        assert_eq!(
            unpinning(Direction::Output),
            [
                r#"{"index":57,"event":"remove","on":"sink"}"#,
                r#"{"index":4294967295,"event":"change","on":"server"}"#,
            ]
        );
        assert_eq!(
            unpinning(Direction::Input),
            [
                r#"{"index":58,"event":"remove","on":"source"}"#,
                r#"{"index":4294967295,"event":"change","on":"server"}"#,
            ]
        );
    }

    const DEFAULTS_CHANGED: &str = r#"{"index":4294967295,"event":"change","on":"server"}"#;

    fn event(line: &str) -> ServerEvent {
        serde_json::from_str(line).expect("a pactl event")
    }

    fn outputs(names: &[&str], system_default: &str) -> SoundDevices {
        SoundDevices {
            outputs: list(names, system_default),
            inputs: list(&["microphone"], "microphone"),
        }
    }

    #[test]
    fn streams_reopen_when_the_chosen_device_returns_or_stops_being_the_default() {
        let missing = outputs(&["speakers"], "speakers");
        let listed = outputs(&["speakers", "headset"], "speakers");
        let default = outputs(&["speakers", "headset"], "headset");
        let mut chosen = ChosenDevice::new(Direction::Output, name("headset"), &listed);
        let reopened: Vec<bool> = [
            &listed, &missing, &missing, &listed, &listed, &default, &default, &listed, &listed,
        ]
        .into_iter()
        .map(|devices| chosen.reopens_streams(devices))
        .collect();
        assert_eq!(
            reopened,
            [false, false, false, true, false, false, false, true, false]
        );
    }

    #[test]
    fn streams_reopen_after_a_default_change_no_query_saw() {
        let listed = outputs(&["speakers", "headset"], "speakers");
        let mut chosen = ChosenDevice::new(Direction::Output, name("headset"), &listed);
        chosen.heard(&event(DEFAULTS_CHANGED));
        chosen.heard(&event(DEFAULTS_CHANGED));
        assert!(chosen.reopens_streams(&listed));
        assert!(!chosen.reopens_streams(&listed));
    }

    #[test]
    fn streams_reopen_after_the_chosen_device_left_and_returned_between_queries() {
        let listed = outputs(&["speakers", "headset"], "speakers");
        let mut chosen = ChosenDevice::new(Direction::Output, name("headset"), &listed);
        chosen.heard(&event(r#"{"index":57,"event":"remove","on":"source"}"#));
        chosen.heard(&event(r#"{"index":59,"event":"new","on":"sink"}"#));
        assert!(!chosen.reopens_streams(&listed));
        chosen.heard(&event(r#"{"index":57,"event":"remove","on":"sink"}"#));
        chosen.heard(&event(r#"{"index":60,"event":"new","on":"sink"}"#));
        assert!(chosen.reopens_streams(&listed));
    }
}
