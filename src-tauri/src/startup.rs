use std::ffi::OsStr;

use tauri_plugin_autostart::AutoLaunchManager;

pub const AUTOSTART_ARG: &str = "--autostart";

/// Whether this invocation should surface the main window.
pub fn should_show_window<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    !args
        .into_iter()
        .any(|arg| arg.as_ref() == OsStr::new(AUTOSTART_ARG))
}

pub trait Registration {
    fn enable(&self) -> Result<(), String>;
    fn disable(&self) -> Result<(), String>;
    fn is_enabled(&self) -> Result<bool, String>;
}

impl Registration for AutoLaunchManager {
    fn enable(&self) -> Result<(), String> {
        AutoLaunchManager::enable(self).map_err(|e| e.to_string())
    }

    fn disable(&self) -> Result<(), String> {
        AutoLaunchManager::disable(self).map_err(|e| e.to_string())
    }

    fn is_enabled(&self) -> Result<bool, String> {
        AutoLaunchManager::is_enabled(self).map_err(|e| e.to_string())
    }
}

pub fn registration_enabled(registration: &impl Registration) -> Result<bool, String> {
    registration
        .is_enabled()
        .map_err(|e| format!("Could not read the Windows startup registration: {e}"))
}

pub fn set_registration_enabled(
    registration: &impl Registration,
    enabled: bool,
) -> Result<bool, String> {
    let action = if enabled { "enable" } else { "disable" };
    let result = if enabled {
        registration.enable()
    } else {
        registration.disable()
    };
    result.map_err(|e| format!("Could not {action} launch at system startup: {e}"))?;

    let actual = registration_enabled(registration)?;
    if actual != enabled {
        return Err(format!(
            "Windows did not {action} the startup registration as requested"
        ));
    }
    Ok(actual)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[derive(Default)]
    struct FakeRegistration {
        enabled: Cell<bool>,
        fail_writes: bool,
        fail_reads: bool,
        ignore_writes: bool,
    }

    impl Registration for FakeRegistration {
        fn enable(&self) -> Result<(), String> {
            if self.fail_writes {
                return Err("write failed".to_string());
            }
            if !self.ignore_writes {
                self.enabled.set(true);
            }
            Ok(())
        }

        fn disable(&self) -> Result<(), String> {
            if self.fail_writes {
                return Err("write failed".to_string());
            }
            if !self.ignore_writes {
                self.enabled.set(false);
            }
            Ok(())
        }

        fn is_enabled(&self) -> Result<bool, String> {
            if self.fail_reads {
                Err("read failed".to_string())
            } else {
                Ok(self.enabled.get())
            }
        }
    }

    #[test]
    fn autostart_argument_keeps_the_window_hidden() {
        assert!(should_show_window(["clipster.exe"]));
        assert!(!should_show_window(["clipster.exe", AUTOSTART_ARG]));
        assert!(should_show_window(["clipster.exe", "--autostart-extra"]));
    }

    #[test]
    fn registration_enable_and_disable_roundtrip() {
        let registration = FakeRegistration::default();

        assert!(set_registration_enabled(&registration, true).unwrap());
        assert!(registration_enabled(&registration).unwrap());
        assert!(!set_registration_enabled(&registration, false).unwrap());
        assert!(!registration_enabled(&registration).unwrap());
    }

    #[test]
    fn registration_write_errors_are_reported() {
        let registration = FakeRegistration {
            fail_writes: true,
            ..Default::default()
        };

        let error = set_registration_enabled(&registration, true).unwrap_err();
        assert!(error.contains("Could not enable"));
        assert!(!registration.enabled.get());
    }

    #[test]
    fn registration_read_errors_are_reported() {
        let registration = FakeRegistration {
            fail_reads: true,
            ..Default::default()
        };

        let error = registration_enabled(&registration).unwrap_err();
        assert!(error.contains("Could not read"));
    }

    #[test]
    fn registration_state_must_match_the_request() {
        let registration = FakeRegistration {
            ignore_writes: true,
            ..Default::default()
        };

        let error = set_registration_enabled(&registration, true).unwrap_err();
        assert!(error.contains("did not enable"));
    }
}
