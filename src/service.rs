//! Windows service: keeps this PC reachable before anyone logs in.
//!
//! The service itself runs as LocalSystem in session 0, which has no screen.
//! It starts a helper, `magicremote service host`, in the session shown on
//! the monitor (the console session), with the LocalSystem account. That
//! helper is a normal host, except that its capture and input threads follow
//! the desktop that has the input: the logon screen, the lock screen, UAC
//! prompts and the user's desktop. When the console session changes (log
//! out, switch user) or the helper stops, the service starts a new one.
//!
//! The settings (key, password, paired devices, cloud bridge) live in
//! `%ProgramData%\MagicRemote`, readable only by LocalSystem, administrators
//! and the person who installed the service, so the app and the service
//! share one identity.

use std::path::PathBuf;

/// Marks the shared folder as in use; removed on uninstall.
const MARKER: &str = "service-installed";

/// `%ProgramData%\MagicRemote`.
pub fn shared_dir() -> PathBuf {
    let base = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("MagicRemote")
}

/// The service's settings folder, when the service is installed and this
/// account may use it.
pub fn shared_dir_if_usable() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let dir = shared_dir();
    // Opening for writing fails for accounts the folder is not shared with.
    std::fs::OpenOptions::new()
        .append(true)
        .open(dir.join(MARKER))
        .ok()?;
    Some(dir)
}

/// Log file for the service and its helper (they have no console).
pub fn log_file(name: &str) -> Option<std::fs::File> {
    if !cfg!(windows) {
        return None;
    }
    let dir = shared_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(name);
    // Keep it small: start over past 2 MB.
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 2 << 20) {
        let _ = std::fs::rename(&path, path.with_extension("old.log"));
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()
}

/// What the app shows about the service.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    /// Not Windows.
    Unsupported,
    NotInstalled,
    Stopped,
    /// Starting, stopping, or running.
    Running,
}

#[cfg(not(windows))]
mod imp {
    use anyhow::{Result, bail};

    const ONLY_WINDOWS: &str = "the background service exists only on Windows";

    pub fn install() -> Result<()> {
        bail!(ONLY_WINDOWS)
    }
    pub fn uninstall() -> Result<()> {
        bail!(ONLY_WINDOWS)
    }
    pub fn status() -> Result<()> {
        bail!(ONLY_WINDOWS)
    }
    pub fn run() -> Result<()> {
        bail!(ONLY_WINDOWS)
    }
    pub fn state() -> super::State {
        super::State::Unsupported
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::{OsStr, OsString};
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result, bail};
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_TIMEOUT};
    use windows::Win32::Security::*;
    use windows::Win32::System::JobObjects::*;
    use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
    use windows::Win32::System::Threading::*;
    use windows::core::{PCWSTR, PWSTR};
    use windows_service::service::*;
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
    use windows_service::{define_windows_service, service_dispatcher};

    use super::{MARKER, State, shared_dir};
    use crate::{auth, devices, tls};

    pub const SERVICE_NAME: &str = "MagicRemote";
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const FIREWALL_RULE: &str = "Magic Remote (service)";

    fn installed_exe() -> PathBuf {
        let base = std::env::var_os("ProgramFiles")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
        base.join("Magic Remote").join("magicremote.exe")
    }

    fn admin_manager() -> Result<ServiceManager> {
        ServiceManager::local_computer(
            None::<&str>,
            ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
        )
        .map_err(|e| match &e {
            windows_service::Error::Winapi(io) if io.raw_os_error() == Some(5) => {
                anyhow::anyhow!("this needs administrator rights: run it as administrator")
            }
            _ => anyhow::Error::new(e).context("cannot open the Windows service manager"),
        })
    }

    pub fn state() -> State {
        let Ok(m) = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        else {
            return State::NotInstalled;
        };
        let Ok(s) = m.open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS) else {
            return State::NotInstalled;
        };
        match s.query_status().map(|st| st.current_state) {
            Ok(ServiceState::Stopped) | Err(_) => State::Stopped,
            Ok(_) => State::Running,
        }
    }

    fn stop_and_wait(svc: &windows_service::service::Service) {
        if svc
            .query_status()
            .is_ok_and(|s| s.current_state == ServiceState::Stopped)
        {
            return;
        }
        let _ = svc.stop();
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(20) {
            if svc
                .query_status()
                .is_ok_and(|s| s.current_state == ServiceState::Stopped)
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    fn hidden(program: &str) -> Command {
        let mut c = Command::new(program);
        c.creation_flags(CREATE_NO_WINDOW);
        c
    }

    /// Only LocalSystem, administrators and the person installing may read
    /// the folder: it holds this PC's private key.
    fn lock_down(dir: &Path) -> Result<()> {
        let user = match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
            (Ok(d), Ok(u)) if !d.is_empty() => format!("{d}\\{u}"),
            (_, Ok(u)) => u,
            _ => String::new(),
        };
        let mut c = hidden("icacls");
        c.arg(dir)
            .args(["/inheritance:r", "/grant:r", "*S-1-5-18:(OI)(CI)F"])
            .args(["/grant:r", "*S-1-5-32-544:(OI)(CI)F"]);
        if !user.is_empty() && !user.eq_ignore_ascii_case("NT AUTHORITY\\SYSTEM") {
            c.args(["/grant:r", &format!("{user}:(OI)(CI)M")]);
        }
        c.args(["/T", "/C", "/Q"]);
        let out = c.output().context("cannot run icacls")?;
        if !out.status.success() {
            bail!(
                "cannot set the permissions of {}: {}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout).trim()
            );
        }
        Ok(())
    }

    fn copy_files(from: &Path, to: &Path) -> Result<usize> {
        let mut n = 0;
        let Ok(entries) = std::fs::read_dir(from) else {
            return Ok(0);
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_file()
                && e.file_name() != MARKER
                && !e.file_name().to_string_lossy().ends_with(".log")
            {
                std::fs::copy(&p, to.join(e.file_name()))
                    .with_context(|| format!("cannot copy {}", p.display()))?;
                n += 1;
            }
        }
        Ok(n)
    }

    fn firewall(program: Option<&Path>) {
        let _ = hidden("netsh")
            .raw_arg(format!(
                "advfirewall firewall delete rule name=\"{FIREWALL_RULE}\""
            ))
            .output();
        if let Some(p) = program {
            let ok = hidden("netsh")
                .raw_arg(format!(
                    "advfirewall firewall add rule name=\"{FIREWALL_RULE}\" dir=in action=allow \
                     protocol=UDP profile=any enable=yes program=\"{}\"",
                    p.display()
                ))
                .output()
                .is_ok_and(|o| o.status.success());
            if !ok {
                eprintln!(
                    "Warning: could not open Windows Firewall for {}; other PCs may not reach this one.",
                    p.display()
                );
            }
        }
    }

    pub fn install() -> Result<()> {
        let manager = admin_manager()?;
        let all = ServiceAccess::QUERY_STATUS
            | ServiceAccess::START
            | ServiceAccess::STOP
            | ServiceAccess::CHANGE_CONFIG;
        let existing = manager.open_service(SERVICE_NAME, all).ok();
        if let Some(svc) = &existing {
            stop_and_wait(svc);
        }

        // A fixed place for the program, so the service keeps working if
        // the downloaded file is moved or deleted.
        let target = installed_exe();
        let me = std::env::current_exe()?;
        let same = std::fs::canonicalize(&me).ok() == std::fs::canonicalize(&target).ok();
        if !same {
            std::fs::create_dir_all(target.parent().unwrap())?;
            let mut tries = 0;
            loop {
                match std::fs::copy(&me, &target) {
                    Ok(_) => break,
                    // The old helper may still be closing.
                    Err(_) if tries < 20 => {
                        tries += 1;
                        std::thread::sleep(Duration::from_millis(250));
                    }
                    Err(e) => {
                        return Err(e)
                            .with_context(|| format!("cannot copy to {}", target.display()));
                    }
                }
            }
        }

        // Settings shared by the service and the person installing it: the
        // same key (so paired PCs keep working), password and devices.
        let shared = shared_dir();
        let first_time = !shared.join(MARKER).exists();
        std::fs::create_dir_all(&shared)?;
        lock_down(&shared)?;
        if first_time {
            let mine = tls::user_config_dir()?;
            if mine != shared {
                copy_files(&mine, &shared)?;
            }
        }
        std::fs::write(shared.join(MARKER), b"")?;

        let info = ServiceInfo {
            name: OsString::from(SERVICE_NAME),
            display_name: OsString::from("Magic Remote"),
            service_type: ServiceType::OWN_PROCESS,
            start_type: ServiceStartType::AutoStart,
            error_control: ServiceErrorControl::Normal,
            executable_path: target.clone(),
            launch_arguments: vec![OsString::from("service"), OsString::from("run")],
            dependencies: vec![],
            account_name: None, // LocalSystem
            account_password: None,
        };
        let svc = match existing {
            Some(s) => {
                s.change_config(&info)?;
                s
            }
            None => manager
                .create_service(&info, all)
                .context("cannot create the service")?,
        };
        let _ = svc.set_description(
            "Lets paired PCs reach this one with Magic Remote, also before logging in.",
        );
        let _ = svc.update_failure_actions(ServiceFailureActions {
            reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(86400)),
            reboot_msg: None,
            command: None,
            actions: Some(vec![
                ServiceAction {
                    action_type: ServiceActionType::Restart,
                    delay: Duration::from_secs(5),
                };
                3
            ]),
        });
        firewall(Some(&target));
        svc.start(&[] as &[&OsStr])
            .context("the service was installed but did not start")?;

        println!("Magic Remote now starts with Windows, before anyone logs in.");
        println!("Settings shared with the service: {}", shared.display());
        let settings = auth::load(&shared);
        if settings.access_hash.is_none() && devices::list(&shared).is_empty() {
            println!(
                "Note: there is no fixed password and no paired device yet. Set one with \
                 `magicremote set-password` or pair a PC, or nobody will be able to log in."
            );
        }
        if settings.approve_new {
            println!(
                "Note: \"ask before letting in new devices\" is on. Before login nobody can \
                 answer, so only paired devices get in then."
            );
        }
        Ok(())
    }

    pub fn uninstall() -> Result<()> {
        let manager = admin_manager()?;
        match manager.open_service(
            SERVICE_NAME,
            ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE,
        ) {
            Ok(svc) => {
                stop_and_wait(&svc);
                svc.delete().context("cannot remove the service")?;
            }
            Err(_) => println!("The service was not installed."),
        }
        firewall(None);

        // Give the settings back to the person's own folder, then remove
        // the shared copy (it holds the private key).
        let shared = shared_dir();
        if shared.join(MARKER).exists() {
            let _ = std::fs::remove_file(shared.join(MARKER));
            let mine = tls::user_config_dir()?;
            if mine != shared {
                copy_files(&shared, &mine)?;
                let _ = std::fs::remove_dir_all(&shared);
            }
        }
        let target = installed_exe();
        let me = std::env::current_exe()
            .ok()
            .and_then(|p| std::fs::canonicalize(p).ok());
        if me != std::fs::canonicalize(&target).ok() {
            let _ = std::fs::remove_file(&target);
            let _ = std::fs::remove_dir(target.parent().unwrap());
        }
        println!("Magic Remote no longer starts with Windows.");
        Ok(())
    }

    pub fn status() -> Result<()> {
        let text = match state() {
            State::Running => "running: this PC is reachable also before login",
            State::Stopped => "installed but stopped",
            State::NotInstalled => "not installed",
            State::Unsupported => "not available",
        };
        println!("Magic Remote service: {text}");
        if state() != State::NotInstalled {
            let dir = shared_dir();
            println!("Settings: {}", dir.display());
            println!(
                "Logs: {} and {}",
                dir.join("service.log").display(),
                dir.join("host.log").display()
            );
        }
        Ok(())
    }

    // ---- The service itself ----

    define_windows_service!(ffi_service_main, service_main);

    /// Called by Windows (`magicremote service run`), never by people.
    pub fn run() -> Result<()> {
        service_dispatcher::start(SERVICE_NAME, ffi_service_main)
            .context("this command is started by Windows; use `magicremote service install`")
    }

    fn service_main(_args: Vec<OsString>) {
        if let Err(e) = run_service() {
            tracing::error!("service stopped: {e:#}");
        }
    }

    enum Event {
        Stop,
        SessionChanged,
    }

    fn run_service() -> Result<()> {
        let (tx, rx) = mpsc::channel();
        let handler = move |control| match control {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                let _ = tx.send(Event::Stop);
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::SessionChange(_) => {
                let _ = tx.send(Event::SessionChanged);
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        };
        let status = service_control_handler::register(SERVICE_NAME, handler)?;
        let report = |state, accept| {
            let _ = status.set_service_status(ServiceStatus {
                service_type: ServiceType::OWN_PROCESS,
                current_state: state,
                controls_accepted: accept,
                exit_code: ServiceExitCode::Win32(0),
                checkpoint: 0,
                wait_hint: Duration::from_secs(10),
                process_id: None,
            });
        };
        report(
            ServiceState::Running,
            ServiceControlAccept::STOP
                | ServiceControlAccept::SHUTDOWN
                | ServiceControlAccept::SESSION_CHANGE,
        );
        tracing::info!("service started");

        let exe = std::env::current_exe()?;
        // Helpers die with the service, even if it crashes.
        let job = Job::new();
        let mut child: Option<Helper> = None;
        let mut last_start = Instant::now() - Duration::from_secs(60);
        let mut backoff = Duration::from_secs(2);
        loop {
            match rx.recv_timeout(Duration::from_secs(2)) {
                Ok(Event::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Ok(Event::SessionChanged) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            let session = unsafe { WTSGetActiveConsoleSessionId() };
            if let Some(c) = &child {
                if c.session != session {
                    tracing::info!("console session {} -> {session}", c.session);
                    child.take().unwrap().kill();
                } else if c.exited() {
                    tracing::warn!("helper in session {session} stopped");
                    child = None;
                    // Ran for a while: it was not a crash loop.
                    if last_start.elapsed() > Duration::from_secs(60) {
                        backoff = Duration::from_secs(2);
                    } else {
                        backoff = (backoff * 2).min(Duration::from_secs(60));
                    }
                }
            }
            // 0xFFFFFFFF: no session attached to the monitor right now.
            if child.is_none() && session != u32::MAX && last_start.elapsed() >= backoff {
                last_start = Instant::now();
                match Helper::start(&exe, session, job.as_ref()) {
                    Ok(h) => {
                        tracing::info!("helper started in session {session}");
                        child = Some(h);
                    }
                    Err(e) => {
                        tracing::error!("cannot start the helper in session {session}: {e:#}")
                    }
                }
            }
        }

        report(ServiceState::StopPending, ServiceControlAccept::empty());
        if let Some(c) = child {
            c.kill();
        }
        tracing::info!("service stopped");
        report(ServiceState::Stopped, ServiceControlAccept::empty());
        Ok(())
    }

    /// A job object that kills its processes when the service goes away.
    struct Job(HANDLE);

    impl Job {
        fn new() -> Option<Job> {
            unsafe {
                let job = CreateJobObjectW(None, PCWSTR::null()).ok()?;
                let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const _,
                    std::mem::size_of_val(&info) as u32,
                )
                .ok()?;
                Some(Job(job))
            }
        }
    }

    /// The host helper running in a user session.
    struct Helper {
        process: HANDLE,
        session: u32,
    }

    impl Helper {
        /// Starts `magicremote service host` as LocalSystem in `session`.
        fn start(exe: &Path, session: u32, job: Option<&Job>) -> Result<Helper> {
            unsafe {
                let mut own = HANDLE::default();
                OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_DUPLICATE
                        | TOKEN_QUERY
                        | TOKEN_ASSIGN_PRIMARY
                        | TOKEN_ADJUST_DEFAULT
                        | TOKEN_ADJUST_SESSIONID,
                    &mut own,
                )
                .context("OpenProcessToken")?;
                let mut token = HANDLE::default();
                let dup = DuplicateTokenEx(
                    own,
                    TOKEN_ALL_ACCESS,
                    None,
                    SecurityImpersonation,
                    TokenPrimary,
                    &mut token,
                );
                let _ = CloseHandle(own);
                dup.context("DuplicateTokenEx")?;
                let result = (|| -> Result<Helper> {
                    SetTokenInformation(
                        token,
                        TokenSessionId,
                        &session as *const u32 as *const _,
                        4,
                    )
                    .context("SetTokenInformation")?;
                    let mut desktop: Vec<u16> = "winsta0\\default\0".encode_utf16().collect();
                    let si = STARTUPINFOW {
                        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
                        lpDesktop: PWSTR(desktop.as_mut_ptr()),
                        ..Default::default()
                    };
                    let mut cmd: Vec<u16> = format!("\"{}\" service host", exe.display())
                        .encode_utf16()
                        .chain([0])
                        .collect();
                    let mut pi = PROCESS_INFORMATION::default();
                    CreateProcessAsUserW(
                        Some(token),
                        PCWSTR::null(),
                        Some(PWSTR(cmd.as_mut_ptr())),
                        None,
                        None,
                        false,
                        PROCESS_CREATION_FLAGS(CREATE_NO_WINDOW),
                        None,
                        PCWSTR::null(),
                        &si,
                        &mut pi,
                    )
                    .context("CreateProcessAsUserW")?;
                    let _ = CloseHandle(pi.hThread);
                    if let Some(job) = job {
                        let _ = AssignProcessToJobObject(job.0, pi.hProcess);
                    }
                    Ok(Helper {
                        process: pi.hProcess,
                        session,
                    })
                })();
                let _ = CloseHandle(token);
                result
            }
        }

        fn exited(&self) -> bool {
            unsafe { WaitForSingleObject(self.process, 0) != WAIT_TIMEOUT }
        }

        fn kill(self) {
            unsafe {
                let _ = TerminateProcess(self.process, 0);
                let _ = WaitForSingleObject(self.process, 5000);
                let _ = CloseHandle(self.process);
            }
        }
    }
}

pub use imp::{install, run, state, status, uninstall};

/// Install and uninstall run hidden when started from the app: keep their
/// errors where the app can point to.
pub fn logged(r: anyhow::Result<()>) -> anyhow::Result<()> {
    if let Err(e) = &r
        && let Some(mut f) = log_file("service.log")
    {
        use std::io::Write;
        let _ = writeln!(f, "error: {e:#}");
    }
    r
}

/// The helper the service starts in the console session: a host that uses
/// the shared settings and follows the logon/lock/UAC desktops.
pub fn run_host() -> anyhow::Result<()> {
    crate::tls::use_config_dir(shared_dir());
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(crate::host::run(crate::host::HostOptions {
        bind: std::net::IpAddr::from([0, 0, 0, 0]),
        port: crate::proto::DEFAULT_PORT,
        password: None,
        fps: 30,
        bitrate_kbps: 8000,
        paired_only: false,
        no_upnp: false,
        no_bridge: false,
        status: None,
        guard: Default::default(),
        approvals: None,
    }))
}
