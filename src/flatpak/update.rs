use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, SystemTime};

use dbus::arg::{prop_cast, Dict, PropMap};
use dbus::blocking::Connection;
use dbus::message::MatchRule;

use crate::portal::{BusAddress, PortalError};
use crate::status::Progress;

const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const BUS_NAME: &str = "org.freedesktop.portal.Flatpak";
const OBJECT: &str = "/org/freedesktop/portal/Flatpak";
const PORTAL: &str = "org.freedesktop.portal.Flatpak";
const UPDATE_MONITOR: &str = "org.freedesktop.portal.Flatpak.UpdateMonitor";
const BUS: &str = "org.freedesktop.DBus";
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
const SIGNAL_WAIT: Duration = Duration::from_secs(60);
const SPAWN_LATEST_VERSION: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    UpToDate,
    Updated,
}

#[derive(Debug)]
pub enum UpdateError {
    Portal(PortalError),
    Failed { name: String, message: String },
    UnknownStatus(Option<u32>),
    Streams(io::Error),
    NonUtf8Environment(String),
}

impl fmt::Display for UpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Portal(error) => error.fmt(f),
            Self::Failed { name, message } => write!(f, "{message} ({name})"),
            Self::UnknownStatus(Some(status)) => {
                write!(f, "Flatpak reported the unknown update status {status}")
            }
            Self::UnknownStatus(None) => {
                f.write_str("Flatpak reported update progress without a status")
            }
            Self::Streams(error) => write!(
                f,
                "cannot pass the terminal on to the updated Eclipse: {error}"
            ),
            Self::NonUtf8Environment(name) => write!(
                f,
                "cannot pass {name} on to the updated Eclipse: its value is not UTF-8"
            ),
        }
    }
}

impl std::error::Error for UpdateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Portal(error) => Some(error),
            Self::Streams(error) => Some(error),
            Self::Failed { .. } | Self::UnknownStatus(_) | Self::NonUtf8Environment(_) => None,
        }
    }
}

impl From<PortalError> for UpdateError {
    fn from(error: PortalError) -> Self {
        Self::Portal(error)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Running,
    Empty,
    Done,
    Failed,
}

impl Status {
    const fn from_wire(status: u32) -> Option<Self> {
        Some(match status {
            0 => Self::Running,
            1 => Self::Empty,
            2 => Self::Done,
            3 => Self::Failed,
            _ => return None,
        })
    }
}

struct Report {
    status: Option<u32>,
    progress: Option<Progress>,
    error: Option<String>,
    error_message: Option<String>,
}

impl Report {
    fn read(info: &PropMap) -> Self {
        let number = |key| prop_cast::<u32>(info, key).copied();
        let text = |key| prop_cast::<String>(info, key).cloned();
        let progress = match (number("op"), number("n_ops"), number("progress")) {
            (Some(part), Some(parts), Some(percent)) => Some(Progress::Installation {
                part,
                parts,
                percent,
            }),
            _ => None,
        };
        Self {
            status: number("status"),
            progress,
            error: text("error"),
            error_message: text("error_message"),
        }
    }
}

pub fn check_due(record: &Path, now: SystemTime) -> bool {
    let Ok(checked) = std::fs::metadata(record).and_then(|record| record.modified()) else {
        return true;
    };
    now.duration_since(checked)
        .map_or(true, |elapsed| elapsed >= CHECK_INTERVAL)
}

pub fn record_check(record: &Path) -> io::Result<()> {
    std::fs::File::create(record).map(drop)
}

pub fn update(
    address: &BusAddress,
    mut installing: impl FnMut(Progress),
) -> Result<Outcome, UpdateError> {
    let connection = connect(address)?;
    let (monitor,): (dbus::Path<'static>,) = call(
        &connection,
        OBJECT,
        PORTAL,
        "CreateUpdateMonitor",
        (PropMap::new(),),
    )?;
    let (reported, reports) = mpsc::channel();
    connection
        .add_match(
            MatchRule::new_signal(UPDATE_MONITOR, "Progress")
                .with_sender(BUS_NAME)
                .with_path(monitor.clone()),
            move |(info,): (PropMap,), _: &Connection, _: &dbus::Message| {
                reported.send(Report::read(&info)).is_ok()
            },
        )
        .map_err(|cause| PortalError::Call {
            interface: BUS,
            method: "AddMatch",
            cause,
        })?;
    call::<(), _>(
        &connection,
        &monitor,
        UPDATE_MONITOR,
        "Update",
        ("", PropMap::new()),
    )?;
    loop {
        for report in reports.try_iter() {
            let status = report
                .status
                .and_then(Status::from_wire)
                .ok_or(UpdateError::UnknownStatus(report.status))?;
            match status {
                Status::Running => {
                    if let Some(progress) = report.progress {
                        installing(progress);
                    }
                }
                Status::Empty => return Ok(Outcome::UpToDate),
                Status::Done => return Ok(Outcome::Updated),
                Status::Failed => {
                    return Err(UpdateError::Failed {
                        name: report.error.unwrap_or_default(),
                        message: report.error_message.unwrap_or_default(),
                    })
                }
            }
        }
        connection
            .process(SIGNAL_WAIT)
            .map_err(PortalError::Receive)?;
    }
}

pub fn start_newest(address: &BusAddress, eclipse: &Command) -> Result<(), UpdateError> {
    let connection = connect(address)?;
    let argv: Vec<Vec<u8>> = std::iter::once(eclipse.get_program())
        .chain(eclipse.get_args())
        .map(byte_string)
        .collect();
    let environment = eclipse
        .get_envs()
        .filter_map(|(name, value)| Some((name, value?)))
        .map(|(name, value)| {
            let name = name.to_string_lossy();
            match value.to_str() {
                Some(value) => Ok((name.into_owned(), value.to_owned())),
                None => Err(UpdateError::NonUtf8Environment(name.into_owned())),
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    let [input, output, errors] = standard_streams().map_err(UpdateError::Streams)?;
    let (_pid,): (u32,) = call(
        &connection,
        OBJECT,
        PORTAL,
        "Spawn",
        (
            byte_string(OsStr::new("")),
            argv,
            Dict::new([(0_u32, &input), (1_u32, &output), (2_u32, &errors)]),
            Dict::new(
                environment
                    .iter()
                    .map(|(name, value)| (name.as_str(), value.as_str())),
            ),
            SPAWN_LATEST_VERSION,
            PropMap::new(),
        ),
    )?;
    Ok(())
}

fn standard_streams() -> io::Result<[OwnedFd; 3]> {
    Ok([
        io::stdin().as_fd().try_clone_to_owned()?,
        io::stdout().as_fd().try_clone_to_owned()?,
        io::stderr().as_fd().try_clone_to_owned()?,
    ])
}

fn byte_string(text: &OsStr) -> Vec<u8> {
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    bytes
}

fn connect(address: &BusAddress) -> Result<Connection, PortalError> {
    Connection::new_address(address.as_str()).map_err(|cause| PortalError::Connect {
        address: address.clone(),
        cause,
    })
}

fn call<R: dbus::arg::ReadAll, A: dbus::arg::AppendAll>(
    connection: &Connection,
    object: &str,
    interface: &'static str,
    method: &'static str,
    args: A,
) -> Result<R, PortalError> {
    connection
        .with_proxy(BUS_NAME, object, CALL_TIMEOUT)
        .method_call(interface, method, args)
        .map_err(|cause| PortalError::Call {
            interface,
            method,
            cause,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record_checked(tag: &str, ago: Duration) -> (std::path::PathBuf, SystemTime) {
        let record = std::env::temp_dir().join(format!("eu-{tag}-{}", std::process::id()));
        let checked = SystemTime::now() - ago;
        std::fs::File::create(&record)
            .and_then(|file| file.set_modified(checked))
            .unwrap();
        (record, checked)
    }

    #[test]
    fn a_check_is_due_six_hours_after_the_recorded_one() {
        let (record, checked) = record_checked("due", Duration::from_secs(60));
        assert!(!check_due(
            &record,
            checked + CHECK_INTERVAL - Duration::from_secs(1)
        ));
        assert!(check_due(&record, checked + CHECK_INTERVAL));
        std::fs::remove_file(record).unwrap();
    }

    #[test]
    fn a_check_is_due_without_a_record_or_with_one_from_the_future() {
        let (record, checked) = record_checked("none", Duration::ZERO);
        assert!(check_due(&record, checked - Duration::from_secs(60)));
        std::fs::remove_file(&record).unwrap();
        assert!(check_due(&record, SystemTime::now()));
    }

    #[test]
    fn recording_a_check_moves_the_next_one_six_hours_on() {
        let (record, _) = record_checked("again", CHECK_INTERVAL);
        assert!(check_due(&record, SystemTime::now()));
        record_check(&record).unwrap();
        assert!(!check_due(&record, SystemTime::now()));
        std::fs::remove_file(record).unwrap();
    }

    #[test]
    fn progress_is_read_only_when_the_portal_names_every_part() {
        let entry = |key: &str, value: u32| {
            (
                key.to_owned(),
                dbus::arg::Variant(Box::new(value) as Box<dyn dbus::arg::RefArg>),
            )
        };
        let running = PropMap::from([
            entry("status", 0),
            entry("op", 1),
            entry("n_ops", 3),
            entry("progress", 40),
        ]);
        let report = Report::read(&running);
        assert_eq!(report.status, Some(0));
        assert_eq!(
            report.progress,
            Some(Progress::Installation {
                part: 1,
                parts: 3,
                percent: 40
            })
        );
        let empty = Report::read(&PropMap::from([entry("status", 1)]));
        assert_eq!((empty.status, empty.progress), (Some(1), None));
    }

    #[test]
    fn byte_strings_end_with_the_nul_glib_expects() {
        assert_eq!(byte_string(OsStr::new("run")), b"run\0");
        assert_eq!(byte_string(OsStr::new("")), b"\0");
    }
}
