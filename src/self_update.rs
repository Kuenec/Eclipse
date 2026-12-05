use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::SystemTime;

use eclipse::flatpak::update::{self, Outcome, UpdateError};
use eclipse::graphics::launch_window::LaunchWindow;
use eclipse::portal::BusAddress;
use eclipse::status::StatusUpdate;

use crate::desktop_integration::Packaging;
use crate::instance_control::RUNTIME_DIR;
use crate::{
    owner_only_app_data_dir, window_graphics, window_title, LaunchCommand, LAUNCH_CHECK_BUDGET,
};

const STARTED_BY_UPDATE_ENV: &str = "ECLIPSE_STARTED_BY_UPDATE";
const CHECK_RECORD: &str = "eclipse-update-check";
const UPDATING: &str = "Updating Eclipse…";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartedBy {
    User,
    Update,
}

impl StartedBy {
    pub(crate) fn take_from_environment() -> Self {
        let started = match std::env::var_os(STARTED_BY_UPDATE_ENV) {
            Some(_) => Self::Update,
            None => Self::User,
        };
        unsafe { std::env::remove_var(STARTED_BY_UPDATE_ENV) };
        started
    }
}

type Update = JoinHandle<Result<Outcome, UpdateError>>;

pub(crate) fn update_before_launch(
    launch: &LaunchCommand,
    started_by: StartedBy,
) -> Option<ExitCode> {
    if started_by == StartedBy::Update || !launch.launches_in_window() {
        return None;
    }
    let app_id = match Packaging::detect() {
        Ok(Packaging::Flatpak { app_id }) => app_id,
        Ok(Packaging::Host) => return None,
        Err(error) => {
            eprintln!("eclipse: {error}");
            return None;
        }
    };
    let ended = check_record().and_then(|record| {
        let wanted = update::check_due(&record, SystemTime::now())
            || eclipse::gpu::nvidia_flatpak_driver_missing();
        if !wanted {
            return Ok(None);
        }
        install_update(launch, record, &app_id).map_err(|error| error.to_string())
    });
    ended.unwrap_or_else(|error| {
        eprintln!("eclipse: {}", update_failure(&error, &app_id));
        None
    })
}

fn update_failure(error: &str, app_id: &str) -> String {
    format!(
        "Eclipse could not update itself: {error}. To update it, run `flatpak update {app_id}`."
    )
}

fn check_record() -> Result<PathBuf, String> {
    let runtime_dir = owner_only_app_data_dir()?.join(RUNTIME_DIR);
    std::fs::create_dir_all(&runtime_dir)
        .map_err(|error| format!("cannot create {}: {error}", runtime_dir.display()))?;
    Ok(runtime_dir.join(CHECK_RECORD))
}

fn install_update(
    launch: &LaunchCommand,
    record: PathBuf,
    app_id: &str,
) -> Result<Option<ExitCode>, Box<dyn std::error::Error>> {
    let address = eclipse::portal::environment_bus_address()?;
    let (status, updates) = mpsc::channel();
    let (began, beginning) = mpsc::channel();
    let portal = address.clone();
    let update: Update = std::thread::Builder::new()
        .name("eclipse-update".to_owned())
        .spawn(move || {
            let mut shown = false;
            update::update(&portal, |progress| {
                if !shown {
                    shown = true;
                    began.send(()).ok();
                    status.send(StatusUpdate::Step(UPDATING.to_owned())).ok();
                }
                status.send(StatusUpdate::Progress(progress)).ok();
            })
        })?;
    let mut window = None;
    match beginning.recv_timeout(LAUNCH_CHECK_BUDGET) {
        Ok(()) => {
            println!("# {UPDATING}");
            match LaunchWindow::open(&window_title(), window_graphics(&eclipse_config::load())) {
                Ok(mut opened) => {
                    if opened.wait_for(&updates, &update).is_err() {
                        eprintln!(
                            "eclipse: the update window was closed, so Eclipse was not updated"
                        );
                        return Ok(Some(ExitCode::FAILURE));
                    }
                    window = Some(opened);
                }
                Err(error) => {
                    eprintln!("eclipse: cannot open a window to show the update: {error}");
                }
            }
        }
        Err(RecvTimeoutError::Disconnected) => {}
        Err(RecvTimeoutError::Timeout) => {
            eprintln!(
                "eclipse: Flatpak has not said within {} seconds whether an update exists, so \
                 Eclipse starts now and uses an update from its next start",
                LAUNCH_CHECK_BUDGET.as_secs()
            );
            let app_id = app_id.to_owned();
            std::thread::Builder::new()
                .name("eclipse-update-end".to_owned())
                .spawn(move || match concluded(update, &record) {
                    Ok(Outcome::UpToDate) => {}
                    Ok(Outcome::Updated) => {
                        println!("Eclipse updated itself; the new version starts next time");
                    }
                    Err(error) => {
                        eprintln!("eclipse: {}", update_failure(&error.to_string(), &app_id));
                    }
                })?;
            return Ok(None);
        }
    }
    match concluded(update, &record)? {
        Outcome::UpToDate => Ok(None),
        Outcome::Updated => Ok(start_newest(launch, window, &address)),
    }
}

fn concluded(update: Update, record: &Path) -> Result<Outcome, UpdateError> {
    let outcome = update
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
    if let Err(error) = update::record_check(record) {
        eprintln!(
            "eclipse: cannot record the update check in {}, so the next start checks again: \
             {error}",
            record.display()
        );
    }
    Ok(outcome)
}

fn start_newest(
    launch: &LaunchCommand,
    window: Option<LaunchWindow>,
    address: &BusAddress,
) -> Option<ExitCode> {
    match newest_started(launch, window, address) {
        Ok(()) => {
            println!("Eclipse updated itself and started again");
            Some(ExitCode::SUCCESS)
        }
        Err(error) => {
            eprintln!(
                "eclipse: Eclipse updated itself, but the new version could not be started, so \
                 this one runs until the next start: {error}"
            );
            None
        }
    }
}

fn newest_started(
    launch: &LaunchCommand,
    window: Option<LaunchWindow>,
    address: &BusAddress,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut newest = Command::new(std::env::current_exe()?);
    launch.restart(&mut newest);
    newest.env(STARTED_BY_UPDATE_ENV, "1");
    if let Some(mut window) = window {
        if let Some(token) = window.activation() {
            token.pass_to(&mut newest);
        }
        window.close();
    }
    Ok(update::start_newest(address, &newest)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_update_names_the_cause_and_the_flatpak_command() {
        assert_eq!(
            update_failure(
                "Application update not allowed (org.freedesktop.DBus.Error.AccessDenied)",
                "io.github.kuenec.Eclipse"
            ),
            "Eclipse could not update itself: Application update not allowed \
             (org.freedesktop.DBus.Error.AccessDenied). To update it, run `flatpak update \
             io.github.kuenec.Eclipse`."
        );
    }
}
