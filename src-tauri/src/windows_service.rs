//! Native Windows service interface for `patchbayd`.
//!
//! `patchbayd service install` registers one automatic service named `patchbayd` with the
//! Service Control Manager (SCM), with failure actions that restart it, and saves the daemon
//! options (`--data-dir`, `--listen`, `--ui-dir`, `--no-web`) in the service's command line.
//! The SCM starts `patchbayd service run`, which connects to it with the dispatcher, reports its
//! state back, and turns a stop or shutdown request into the same graceful shutdown as SIGTERM on
//! Unix. `service start|stop|restart|status|uninstall` manage it afterwards. The commands need an
//! elevated (Administrator) terminal; `service status` does not.
//!
//! A service has no console, so its tracing output goes to `<data folder>/logs/patchbayd.log`.

use std::path::Path;

use anyhow::Result;

/// The name the service is registered under with the SCM.
pub const SERVICE_NAME: &str = "patchbayd";
/// The name shown in `services.msc`.
pub const SERVICE_DISPLAY_NAME: &str = "Patchbay Daemon";
/// The description shown in `services.msc`.
pub const SERVICE_DESCRIPTION: &str =
    "Patchbay without a window: chats, Code sessions and the mesh, with a browser UI.";
/// The daemon's log file, relative to its data folder, when it runs as a service.
pub const LOG_FILE: &str = "logs/patchbayd.log";

/// Quotes one argument for a Windows command line (the rules `CommandLineToArgvW` and the Rust
/// standard library's Windows argument splitting undo), only when it needs quoting.
pub fn quote_windows_arg(arg: &str) -> String {
    let needs_quotes = arg.is_empty() || arg.chars().any(|c| matches!(c, ' ' | '\t' | '"' | '\n' | '\r'));
    if !needs_quotes {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            other => {
                out.push_str(&"\\".repeat(backslashes));
                out.push(other);
                backslashes = 0;
            }
        }
    }
    // Trailing backslashes must be doubled so they don't escape the closing quote.
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

/// The service's ImagePath: this executable, `service run`, then the daemon options to keep.
pub fn image_path(exe: &Path, daemon_args: &[String]) -> String {
    let mut parts = vec![
        exe.to_string_lossy().into_owned(),
        "service".to_owned(),
        "run".to_owned(),
    ];
    parts.extend(daemon_args.iter().cloned());
    parts.iter().map(|a| quote_windows_arg(a)).collect::<Vec<_>>().join(" ")
}

/// An SCM service state constant as people read it.
pub fn state_name(state: u32) -> &'static str {
    match state {
        1 => "stopped",
        2 => "start pending",
        3 => "stop pending",
        4 => "running",
        5 => "continue pending",
        6 => "pause pending",
        7 => "paused",
        _ => "unknown",
    }
}

/// An SCM start type constant as people read it.
pub fn start_type_name(start_type: u32) -> &'static str {
    match start_type {
        0 => "boot",
        1 => "system",
        2 => "automatic",
        3 => "manual",
        4 => "disabled",
        _ => "unknown",
    }
}

/// Install (or update) the `patchbayd` service, saving `daemon_args` in its command line.
/// With `start`, start it right away too.
pub fn install(daemon_args: &[String], start: bool) -> Result<()> {
    #[cfg(windows)]
    {
        imp::install(daemon_args, start)
    }
    #[cfg(not(windows))]
    {
        let _ = (daemon_args, start);
        unsupported()
    }
}

/// Stop and remove the `patchbayd` service. Its data folder is left alone.
pub fn uninstall() -> Result<()> {
    #[cfg(windows)]
    {
        imp::uninstall()
    }
    #[cfg(not(windows))]
    {
        unsupported()
    }
}

/// Start the installed `patchbayd` service and wait for it to be running.
pub fn start() -> Result<()> {
    #[cfg(windows)]
    {
        imp::start()
    }
    #[cfg(not(windows))]
    {
        unsupported()
    }
}

/// Stop the running `patchbayd` service and wait for it to stop.
pub fn stop() -> Result<()> {
    #[cfg(windows)]
    {
        imp::stop()
    }
    #[cfg(not(windows))]
    {
        unsupported()
    }
}

/// Stop the service if it is running, then start it again.
pub fn restart() -> Result<()> {
    #[cfg(windows)]
    {
        imp::restart()
    }
    #[cfg(not(windows))]
    {
        unsupported()
    }
}

/// Print the service's state, start type, account and stored command line.
pub fn status() -> Result<()> {
    #[cfg(windows)]
    {
        imp::status()
    }
    #[cfg(not(windows))]
    {
        unsupported()
    }
}

/// Run `run` under the SCM as the `patchbayd` service. This is what `patchbayd service run` calls;
/// it blocks until the service stops, and errors unless the SCM started the process.
pub fn run_service<F>(run: F) -> Result<()>
where
    F: FnOnce() -> Result<()> + Send + 'static,
{
    #[cfg(windows)]
    {
        imp::run_service(run)
    }
    #[cfg(not(windows))]
    {
        let _ = run;
        unsupported()
    }
}

/// Resolves when the SCM asks the running service to stop (or Windows shuts down). Never resolves
/// outside a service, such as in a console run.
pub async fn stop_requested() {
    #[cfg(windows)]
    imp::stop_requested().await;
    #[cfg(not(windows))]
    std::future::pending::<()>().await;
}

#[cfg(not(windows))]
fn unsupported() -> Result<()> {
    Err(anyhow::anyhow!(
        "Windows service commands are only available on Windows"
    ))
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result, bail};
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_CALL_NOT_IMPLEMENTED, ERROR_FAILED_SERVICE_CONTROLLER_CONNECT,
        ERROR_INSUFFICIENT_BUFFER, ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_EXISTS,
        ERROR_SERVICE_MARKED_FOR_DELETE, ERROR_SERVICE_NOT_ACTIVE, ERROR_SERVICE_SPECIFIC_ERROR, NO_ERROR,
    };
    use windows_sys::Win32::System::Services::*;
    use windows_sys::core::PWSTR;

    use super::*;

    /// Longest `wait_for_state` waits for a start or stop to finish.
    const START_TIMEOUT: Duration = Duration::from_secs(60);
    const STOP_TIMEOUT: Duration = Duration::from_secs(120);
    /// How long the SCM should wait between our status reports while stopping.
    const STOP_WAIT_HINT: u32 = 60_000;

    type Entry = Box<dyn FnOnce() -> Result<()> + Send>;

    /// What `patchbayd service run` runs inside the SCM's service thread.
    static ENTRY: Mutex<Option<Entry>> = Mutex::new(None);
    /// The daemon's result, handed back from the service thread to `run_service`.
    static RESULT: Mutex<Option<Result<()>>> = Mutex::new(None);
    /// Flips to `true` on a stop or shutdown control, waking the daemon's shutdown path.
    static STOP: OnceLock<tokio::sync::watch::Sender<bool>> = OnceLock::new();
    static STATUS: Mutex<ServiceState> = Mutex::new(ServiceState {
        handle: 0,
        state: SERVICE_STOPPED,
        checkpoint: 0,
    });

    struct ServiceState {
        /// `SERVICE_STATUS_HANDLE` as a `usize` (raw pointers are not `Send`); 0 before registration.
        handle: usize,
        state: u32,
        checkpoint: u32,
    }

    /// RAII wrapper around an SCM handle.
    struct ScHandle(SC_HANDLE);
    impl Drop for ScHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: a non-null handle returned by the SCM API, closed exactly once.
                unsafe {
                    CloseServiceHandle(self.0);
                }
            }
        }
    }

    /// A UTF-16, NUL-terminated copy of `s` for the `*W` SCM calls.
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn with_access_hint(what: &str, err: std::io::Error) -> anyhow::Error {
        if err.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
            anyhow::anyhow!("{what}: access denied (run this command from an elevated Administrator terminal)")
        } else {
            anyhow::anyhow!("{what}: {err}")
        }
    }

    fn last_error(what: &str) -> anyhow::Error {
        with_access_hint(what, std::io::Error::last_os_error())
    }

    fn open_manager(access: u32) -> Result<ScHandle> {
        // SAFETY: null names the local computer and the local service database.
        let h = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), access) };
        if h.is_null() {
            return Err(last_error("opening the Windows service manager"));
        }
        Ok(ScHandle(h))
    }

    fn open_service(manager: &ScHandle, access: u32) -> Result<ScHandle> {
        let name = wide(SERVICE_NAME);
        // SAFETY: manager is open and name is NUL-terminated.
        let h = unsafe { OpenServiceW(manager.0, name.as_ptr(), access) };
        if h.is_null() {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) {
                return Err(anyhow::anyhow!(
                    "the patchbayd service is not installed (run `patchbayd service install` first)"
                ));
            }
            return Err(with_access_hint("opening the patchbayd service", err));
        }
        Ok(ScHandle(h))
    }

    fn query_status(handle: SC_HANDLE) -> Result<SERVICE_STATUS_PROCESS> {
        let mut status = SERVICE_STATUS_PROCESS::default();
        let mut needed = 0u32;
        // SAFETY: `status` is a full, writable struct of the size passed.
        let ok = unsafe {
            QueryServiceStatusEx(
                handle,
                SC_STATUS_PROCESS_INFO,
                (&mut status as *mut SERVICE_STATUS_PROCESS).cast::<u8>(),
                std::mem::size_of::<SERVICE_STATUS_PROCESS>() as u32,
                &mut needed,
            )
        };
        if ok == 0 {
            return Err(last_error("querying the patchbayd service status"));
        }
        Ok(status)
    }

    /// `(binary path, start type, account, display name)` of the service.
    fn query_config(handle: SC_HANDLE) -> Result<(String, u32, String, String)> {
        let mut needed = 0u32;
        // SAFETY: a size query with a null buffer and zero length is allowed.
        let ok = unsafe { QueryServiceConfigW(handle, std::ptr::null_mut(), 0, &mut needed) };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
                return Err(with_access_hint("reading the patchbayd service configuration", err));
            }
        }
        if needed == 0 {
            return Err(anyhow::anyhow!(
                "the Windows service manager returned no service configuration"
            ));
        }
        // Pointer fields in QUERY_SERVICE_CONFIGW want at least pointer alignment.
        let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
        // SAFETY: `buf` holds at least `needed` bytes.
        let ok = unsafe {
            QueryServiceConfigW(
                handle,
                buf.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>(),
                (buf.len() * 8) as u32,
                &mut needed,
            )
        };
        if ok == 0 {
            return Err(last_error("reading the patchbayd service configuration"));
        }
        // SAFETY: the successful call filled `buf` with QUERY_SERVICE_CONFIGW whose strings point
        // into the same buffer, which lives until the strings are copied below.
        let cfg = unsafe { &*(buf.as_ptr() as *const QUERY_SERVICE_CONFIGW) };
        // SAFETY: each non-null pointer is a NUL-terminated string inside `buf`.
        let (binary, account, display) = unsafe {
            (
                pwstr_string(cfg.lpBinaryPathName),
                pwstr_string(cfg.lpServiceStartName),
                pwstr_string(cfg.lpDisplayName),
            )
        };
        let account = if account.is_empty() {
            "LocalSystem".to_owned()
        } else {
            account
        };
        Ok((binary, cfg.dwStartType, account, display))
    }

    /// Copy a NUL-terminated UTF-16 string.
    ///
    /// # Safety
    ///
    /// `p` is null or points to a NUL-terminated UTF-16 string.
    unsafe fn pwstr_string(p: *const u16) -> String {
        if p.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        // SAFETY: the caller guarantees the string is NUL-terminated.
        while unsafe { *p.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: the caller guarantees the non-null pointer has at least `len` readable u16s.
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) })
    }

    fn set_description(service: SC_HANDLE) -> Result<()> {
        let text = wide(SERVICE_DESCRIPTION);
        let desc = SERVICE_DESCRIPTIONW {
            lpDescription: text.as_ptr() as PWSTR,
        };
        // SAFETY: the description points at a NUL-terminated string that outlives the call.
        let ok = unsafe {
            ChangeServiceConfig2W(
                service,
                SERVICE_CONFIG_DESCRIPTION,
                (&desc as *const SERVICE_DESCRIPTIONW).cast(),
            )
        };
        if ok == 0 {
            return Err(last_error("setting the patchbayd service description"));
        }
        Ok(())
    }

    fn set_failure_actions(service: SC_HANDLE) -> Result<()> {
        // Restart after 5 s, then 10 s, then 30 s; reset the count after a day of running.
        let mut actions = [
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 5_000,
            },
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 10_000,
            },
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 30_000,
            },
        ];
        let mut failure = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: 24 * 60 * 60,
            lpRebootMsg: std::ptr::null_mut(),
            lpCommand: std::ptr::null_mut(),
            cActions: actions.len() as u32,
            lpsaActions: actions.as_mut_ptr(),
        };
        // SAFETY: the struct and its actions array outlive the call.
        let ok = unsafe {
            ChangeServiceConfig2W(
                service,
                SERVICE_CONFIG_FAILURE_ACTIONS,
                (&mut failure as *mut SERVICE_FAILURE_ACTIONSW).cast(),
            )
        };
        if ok == 0 {
            return Err(last_error("setting the patchbayd service failure actions"));
        }
        // A daemon that exits with an error also counts as a failure, not only a crash.
        let flag = SERVICE_FAILURE_ACTIONS_FLAG {
            fFailureActionsOnNonCrashFailures: 1,
        };
        // SAFETY: `flag` is valid for the call.
        let ok = unsafe {
            ChangeServiceConfig2W(
                service,
                SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
                (&flag as *const SERVICE_FAILURE_ACTIONS_FLAG).cast(),
            )
        };
        if ok == 0 {
            return Err(last_error("setting the patchbayd service failure actions flag"));
        }
        Ok(())
    }

    fn wait_for_state(service: SC_HANDLE, wanted: u32, timeout: Duration, verb: &str) -> Result<()> {
        let started_at = Instant::now();
        let deadline = started_at + timeout;
        loop {
            let status = query_status(service)?;
            if status.dwCurrentState == wanted {
                if wanted == SERVICE_RUNNING {
                    println!("The {SERVICE_NAME} service is running (pid {}).", status.dwProcessId);
                } else if wanted == SERVICE_STOPPED {
                    println!("The {SERVICE_NAME} service is stopped.");
                }
                return Ok(());
            }
            // StartServiceW can return before the SCM has moved the service out of STOPPED; a
            // short grace avoids calling that a failed start.
            if wanted == SERVICE_RUNNING
                && status.dwCurrentState == SERVICE_STOPPED
                && started_at.elapsed() >= Duration::from_millis(500)
            {
                let code = if status.dwWin32ExitCode == ERROR_SERVICE_SPECIFIC_ERROR {
                    status.dwServiceSpecificExitCode
                } else {
                    status.dwWin32ExitCode
                };
                bail!(
                    "the {SERVICE_NAME} service stopped while starting (exit code {code}); see its log at <data folder>\\{LOG_FILE}"
                );
            }
            if Instant::now() >= deadline {
                bail!(
                    "timed out waiting for the {SERVICE_NAME} service to {verb} (state: {})",
                    state_name(status.dwCurrentState)
                );
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn start_handle(service: SC_HANDLE) -> Result<()> {
        let status = query_status(service)?;
        if status.dwCurrentState == SERVICE_RUNNING {
            println!(
                "The {SERVICE_NAME} service is already running (pid {}).",
                status.dwProcessId
            );
            return Ok(());
        }
        // SAFETY: `service` is open with SERVICE_START and no arguments are passed.
        let ok = unsafe { StartServiceW(service, 0, std::ptr::null()) };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_SERVICE_ALREADY_RUNNING as i32) {
                println!("The {SERVICE_NAME} service is already running.");
                return Ok(());
            }
            return Err(with_access_hint("starting the patchbayd service", err));
        }
        wait_for_state(service, SERVICE_RUNNING, START_TIMEOUT, "start")
    }

    fn stop_handle(service: SC_HANDLE) -> Result<()> {
        let status = query_status(service)?;
        if status.dwCurrentState == SERVICE_STOPPED {
            println!("The {SERVICE_NAME} service is not running.");
            return Ok(());
        }
        let mut ctrl = SERVICE_STATUS::default();
        // SAFETY: `service` is open with SERVICE_STOP and `ctrl` is a valid out-pointer.
        let ok = unsafe { ControlService(service, SERVICE_CONTROL_STOP, &mut ctrl) };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_SERVICE_NOT_ACTIVE as i32) {
                println!("The {SERVICE_NAME} service is not running.");
                return Ok(());
            }
            return Err(with_access_hint("stopping the patchbayd service", err));
        }
        wait_for_state(service, SERVICE_STOPPED, STOP_TIMEOUT, "stop")
    }

    pub fn install(daemon_args: &[String], start: bool) -> Result<()> {
        let exe = std::env::current_exe().context("finding the patchbayd executable")?;
        let image = image_path(&exe, daemon_args);
        let manager = open_manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)?;
        let name = wide(SERVICE_NAME);
        let display = wide(SERVICE_DISPLAY_NAME);
        let image_w = wide(&image);

        let (service, created) = {
            // SAFETY: every string is NUL-terminated and outlives the call; nulls mean
            // "no load-order group, tag, dependencies, account or password" (LocalSystem).
            let h = unsafe {
                CreateServiceW(
                    manager.0,
                    name.as_ptr(),
                    display.as_ptr(),
                    SERVICE_ALL_ACCESS,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    image_w.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                )
            };
            if !h.is_null() {
                (ScHandle(h), true)
            } else {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(ERROR_SERVICE_EXISTS as i32) {
                    return Err(with_access_hint("creating the patchbayd service", err));
                }
                let existing = open_service(&manager, SERVICE_ALL_ACCESS)?;
                // Update the command line and display name of an existing installation. A null
                // account and password leave whoever runs the service unchanged.
                // SAFETY: the strings are NUL-terminated and outlive the call.
                let ok = unsafe {
                    ChangeServiceConfigW(
                        existing.0,
                        SERVICE_NO_CHANGE,
                        SERVICE_AUTO_START,
                        SERVICE_ERROR_NORMAL,
                        image_w.as_ptr(),
                        std::ptr::null(),
                        std::ptr::null_mut(),
                        std::ptr::null(),
                        std::ptr::null(),
                        std::ptr::null(),
                        display.as_ptr(),
                    )
                };
                if ok == 0 {
                    return Err(last_error("updating the patchbayd service"));
                }
                (existing, false)
            }
        };

        set_description(service.0)?;
        set_failure_actions(service.0)?;
        let status = query_status(service.0)?;
        let running = status.dwCurrentState == SERVICE_RUNNING;
        if created {
            println!("Installed the {SERVICE_NAME} service (automatic start).");
        } else {
            println!("Updated the {SERVICE_NAME} service.");
        }
        if running {
            println!("The service is running; restart it (`patchbayd service restart`) to use the new settings.");
        }
        if start {
            start_handle(service.0)?;
        } else if !running {
            println!("Start it with `patchbayd service start`, or from services.msc.");
        }
        Ok(())
    }

    pub fn uninstall() -> Result<()> {
        let manager = open_manager(SC_MANAGER_CONNECT)?;
        let service = open_service(&manager, SERVICE_ALL_ACCESS)?;
        let status = query_status(service.0)?;
        if status.dwCurrentState != SERVICE_STOPPED {
            stop_handle(service.0)?;
        }
        // SAFETY: `service` is open with SERVICE_ALL_ACCESS (which includes DELETE) and stopped.
        let ok = unsafe { DeleteService(service.0) };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_SERVICE_MARKED_FOR_DELETE as i32) {
                println!("The {SERVICE_NAME} service is already marked for deletion.");
                return Ok(());
            }
            return Err(with_access_hint("deleting the patchbayd service", err));
        }
        println!("Uninstalled the {SERVICE_NAME} service. Its data folder was not changed.");
        Ok(())
    }

    pub fn start() -> Result<()> {
        let manager = open_manager(SC_MANAGER_CONNECT)?;
        let service = open_service(&manager, SERVICE_START | SERVICE_QUERY_STATUS)?;
        start_handle(service.0)
    }

    pub fn stop() -> Result<()> {
        let manager = open_manager(SC_MANAGER_CONNECT)?;
        let service = open_service(&manager, SERVICE_STOP | SERVICE_QUERY_STATUS)?;
        stop_handle(service.0)
    }

    pub fn restart() -> Result<()> {
        let manager = open_manager(SC_MANAGER_CONNECT)?;
        let service = open_service(&manager, SERVICE_START | SERVICE_STOP | SERVICE_QUERY_STATUS)?;
        stop_handle(service.0)?;
        start_handle(service.0)
    }

    pub fn status() -> Result<()> {
        let manager = open_manager(SC_MANAGER_CONNECT)?;
        let service = open_service(&manager, SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG)?;
        let status = query_status(service.0)?;
        let (binary, start_type, account, display) = query_config(service.0)?;
        println!("service: {SERVICE_NAME} ({display})");
        if status.dwCurrentState == SERVICE_RUNNING {
            println!(
                "state: {} (pid {})",
                state_name(status.dwCurrentState),
                status.dwProcessId
            );
        } else {
            println!("state: {}", state_name(status.dwCurrentState));
        }
        println!("start: {}", start_type_name(start_type));
        println!("account: {account}");
        println!("binary: {binary}");
        Ok(())
    }

    pub fn run_service<F>(run: F) -> Result<()>
    where
        F: FnOnce() -> Result<()> + Send + 'static,
    {
        *ENTRY.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(run));
        *RESULT.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let name = wide(SERVICE_NAME);
        let table = [
            SERVICE_TABLE_ENTRYW {
                lpServiceName: name.as_ptr() as PWSTR,
                lpServiceProc: Some(service_main),
            },
            SERVICE_TABLE_ENTRYW {
                lpServiceName: std::ptr::null_mut(),
                lpServiceProc: None,
            },
        ];
        // SAFETY: the table is NUL-terminated and lives until the call returns.
        let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_FAILED_SERVICE_CONTROLLER_CONNECT as i32) {
                return Err(anyhow::anyhow!(
                    "not running as a Windows service: install it with `patchbayd service install` and start it with `patchbayd service start`"
                ));
            }
            return Err(with_access_hint("connecting to the Windows service manager", err));
        }
        match RESULT.lock().unwrap_or_else(|e| e.into_inner()).take() {
            Some(result) => result,
            None => Ok(()),
        }
    }

    pub async fn stop_requested() {
        let Some(tx) = STOP.get() else {
            std::future::pending::<()>().await;
            return;
        };
        let mut rx = tx.subscribe();
        loop {
            if *rx.borrow_and_update() {
                return;
            }
            if rx.changed().await.is_err() {
                std::future::pending::<()>().await;
                return;
            }
        }
    }

    /// Report the service's state to the SCM (no-op before the handler is registered).
    fn report_status(state: u32, controls_accepted: u32, wait_hint: u32, specific_exit_code: u32) -> bool {
        // Lock kept across the call so a control handler can't report an older state after this one.
        let mut st = STATUS.lock().unwrap_or_else(|e| e.into_inner());
        st.state = state;
        st.checkpoint = if state == SERVICE_START_PENDING || state == SERVICE_STOP_PENDING {
            st.checkpoint.wrapping_add(1)
        } else {
            0
        };
        let handle = st.handle;
        let checkpoint = st.checkpoint;
        if handle == 0 {
            return false;
        }
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: controls_accepted,
            dwWin32ExitCode: if specific_exit_code == 0 {
                NO_ERROR
            } else {
                ERROR_SERVICE_SPECIFIC_ERROR
            },
            dwServiceSpecificExitCode: specific_exit_code,
            dwCheckPoint: checkpoint,
            dwWaitHint: wait_hint,
        };
        // SAFETY: the handle came from RegisterServiceCtrlHandlerExW and the status is a full,
        // valid struct. `st` stays locked until the report returns.
        let ok = unsafe { SetServiceStatus(handle as SERVICE_STATUS_HANDLE, &status) != 0 };
        drop(st);
        ok
    }

    /// Called by the SCM on its own thread for every control request.
    unsafe extern "system" fn service_handler(
        control: u32,
        _event_type: u32,
        _event_data: *mut c_void,
        _context: *mut c_void,
    ) -> u32 {
        match control {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
                // Report first, then wake the daemon: it may finish and report STOPPED at once.
                report_status(SERVICE_STOP_PENDING, 0, STOP_WAIT_HINT, 0);
                if let Some(tx) = STOP.get() {
                    let _ = tx.send_replace(true);
                }
                NO_ERROR
            }
            SERVICE_CONTROL_INTERROGATE => {
                let state = STATUS.lock().unwrap_or_else(|e| e.into_inner()).state;
                let controls = if state == SERVICE_RUNNING {
                    SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
                } else {
                    0
                };
                report_status(state, controls, 0, 0);
                NO_ERROR
            }
            _ => ERROR_CALL_NOT_IMPLEMENTED,
        }
    }

    /// The service entry point, called by the SCM on its own thread.
    unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
        // Ready before the handler is registered, so a stop that arrives at once is not missed.
        let _ = STOP.get_or_init(|| tokio::sync::watch::channel(false).0);
        let name = wide(SERVICE_NAME);
        // SAFETY: `name` is NUL-terminated and valid for the call, and the handler has the
        // required extern "system" ABI.
        let handle = unsafe { RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(service_handler), std::ptr::null()) };
        if handle.is_null() {
            let err = std::io::Error::last_os_error();
            *RESULT.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(Err(anyhow::anyhow!("registering the patchbayd service handler: {err}")));
            return;
        }
        {
            let mut st = STATUS.lock().unwrap_or_else(|e| e.into_inner());
            st.handle = handle as usize;
            st.state = SERVICE_START_PENDING;
            st.checkpoint = 0;
        }
        report_status(SERVICE_START_PENDING, 0, 30_000, 0);

        let entry = ENTRY.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(run) = entry else {
            report_status(SERVICE_STOPPED, 0, 0, 1);
            *RESULT.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(Err(anyhow::anyhow!("the patchbayd service entry point is missing")));
            return;
        };
        // The daemon takes work as soon as it is started; report RUNNING before blocking on it.
        // If startup fails, it returns at once and the STOPPED status below reports the failure.
        // A stop that arrived during startup already reported STOP_PENDING: keep that state.
        if !STOP.get().is_some_and(|tx| *tx.borrow()) {
            report_status(SERVICE_RUNNING, SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN, 0, 0);
        }
        let result = run();
        let code = if result.is_ok() { 0 } else { 1 };
        report_status(SERVICE_STOPPED, 0, 0, code);
        *RESULT.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_quoted_only_when_needed() {
        assert_eq!(quote_windows_arg("simple"), "simple");
        assert_eq!(quote_windows_arg("--data-dir"), "--data-dir");
        assert_eq!(quote_windows_arg(r"C:\patchbay\data"), r"C:\patchbay\data");
        assert_eq!(quote_windows_arg(""), r#""""#);
        assert_eq!(
            quote_windows_arg(r"C:\Program Files\Patchbay"),
            r#""C:\Program Files\Patchbay""#
        );
        assert_eq!(quote_windows_arg(r#"say "hi""#), r#""say \"hi\"""#);
        // Backslashes before a quote are doubled, and trailing ones before the closing quote too.
        assert_eq!(quote_windows_arg("a\\\"b"), r#""a\\\"b""#);
        assert_eq!(quote_windows_arg(r"C:\Program Files\"), r#""C:\Program Files\\""#);
    }

    #[test]
    fn image_path_runs_the_service_subcommand_with_the_daemon_options() {
        let exe = Path::new(r"C:\Program Files\Patchbay\patchbayd.exe");
        let args = [
            "--data-dir".to_owned(),
            r"C:\Program Data\Patchbay".to_owned(),
            "--no-web".to_owned(),
        ];
        assert_eq!(
            image_path(exe, &args),
            r#""C:\Program Files\Patchbay\patchbayd.exe" service run --data-dir "C:\Program Data\Patchbay" --no-web"#
        );
        assert_eq!(
            image_path(Path::new(r"C:\patchbayd.exe"), &[]),
            r"C:\patchbayd.exe service run"
        );
    }

    #[test]
    fn states_and_start_types_have_names() {
        assert_eq!(state_name(1), "stopped");
        assert_eq!(state_name(2), "start pending");
        assert_eq!(state_name(3), "stop pending");
        assert_eq!(state_name(4), "running");
        assert_eq!(state_name(5), "continue pending");
        assert_eq!(state_name(6), "pause pending");
        assert_eq!(state_name(7), "paused");
        assert_eq!(state_name(0), "unknown");
        assert_eq!(start_type_name(0), "boot");
        assert_eq!(start_type_name(1), "system");
        assert_eq!(start_type_name(2), "automatic");
        assert_eq!(start_type_name(3), "manual");
        assert_eq!(start_type_name(4), "disabled");
        assert_eq!(start_type_name(99), "unknown");
    }
}
