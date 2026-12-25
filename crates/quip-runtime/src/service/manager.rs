mod launchd;

use super::*;
use std::ffi::OsString;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Inspection {
    Ordinary,
    Running,
    Recovery,
}

pub(super) struct ManagerView {
    domain: Option<String>,
    pub state: ManagerState,
    pub enabled: Option<bool>,
    pub pid: Option<u32>,
    pub(super) program: Option<PathBuf>,
    pub(super) needs_reload: bool,
    pub(super) restart_paused: bool,
}

/// A service-manager client invocation for the user `uid` with `home`, with
/// the fixed environment every Quip service command runs with.
fn manager_command(
    platform: ServicePlatform,
    uid: u32,
    home: &Path,
    arguments: Vec<OsString>,
) -> ManagerCommand {
    let mut environment = vec![
        ("HOME".into(), home.as_os_str().to_owned()),
        ("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin".into()),
        ("LC_ALL".into(), "C".into()),
    ];
    let program = match platform {
        ServicePlatform::Launchd => "/bin/launchctl",
        ServicePlatform::Systemd => {
            let runtime = format!("/run/user/{uid}");
            environment.push(("XDG_RUNTIME_DIR".into(), runtime.clone().into()));
            environment.push((
                "DBUS_SESSION_BUS_ADDRESS".into(),
                format!("unix:path={runtime}/bus").into(),
            ));
            "/usr/bin/systemctl"
        }
    };
    ManagerCommand {
        program: program.into(),
        arguments,
        environment,
        working_directory: home.to_owned(),
        timeout: Duration::from_secs(15),
        max_output_bytes: 256 * 1024,
    }
}

async fn checked_command(
    runner: &dyn CommandRunner,
    command: ManagerCommand,
    operation: &'static str,
) -> ServiceResult<()> {
    let output = runner.run(command).await?;
    if output.code != Some(0) {
        return Err(ServiceError::ManagerCommand {
            operation,
            code: output.code,
        });
    }
    Ok(())
}

/// Unload the user service `service_id` registered by `file` and delete the
/// file, for a registration whose binding no Quip service command can reach
/// any more. A launchd job that is not loaded is only deleted. Nothing in
/// the service's config directory is touched.
pub(crate) async fn remove_stale_registration(
    runner: &dyn CommandRunner,
    platform: ServicePlatform,
    uid: u32,
    home: &Path,
    service_id: &str,
    file: &Path,
) -> ServiceResult<()> {
    let command = |arguments: &[&str]| {
        manager_command(
            platform,
            uid,
            home,
            arguments.iter().map(OsString::from).collect(),
        )
    };
    match platform {
        ServicePlatform::Launchd => {
            let registration = registered_service(platform, file)?
                .ok_or_else(|| ServiceError::Ownership("the registration disappeared".into()))?;
            let job = if utf8(&registration.contents)?.contains(BACKGROUND) {
                launchd::user(runner, uid, home, service_id).await?
            } else {
                launchd::select(runner, uid, home, service_id).await?
            };
            if let Some(output) = job.output {
                // A stale job may be retrying a launch from a path that moved.
                // Verify its identity even when its process cannot settle.
                let program = launchd_program(utf8(&output.stdout)?, file)?;
                if registration.label != service_id || program != registration.program {
                    return Err(ServiceError::Ownership(
                        "launchd loaded a different registration".into(),
                    ));
                }
                let target = format!("{}/{service_id}", job.domain);
                checked_command(runner, command(&["bootout", &target]), "bootout").await?;
            }
            delete_registration(file)
        }
        ServicePlatform::Systemd => {
            let unit = format!("{service_id}.service");
            checked_command(
                runner,
                command(&["--user", "disable", "--now", &unit]),
                "disable",
            )
            .await?;
            delete_registration(file)?;
            checked_command(runner, command(&["--user", "daemon-reload"]), "reload").await
        }
    }
}

fn delete_registration(file: &Path) -> ServiceResult<()> {
    match std::fs::remove_file(file) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    if let Some(parent) = file.parent() {
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

impl ServiceManager {
    async fn command(
        &self,
        layout: &Layout,
        arguments: Vec<OsString>,
    ) -> ServiceResult<CommandOutput> {
        self.runner
            .run(manager_command(
                self.spec.platform,
                layout.identity.uid,
                &layout.identity.home,
                arguments,
            ))
            .await
    }

    pub(super) async fn checked(
        &self,
        layout: &Layout,
        operation: &'static str,
        arguments: Vec<OsString>,
    ) -> ServiceResult<()> {
        let output = self.command(layout, arguments).await?;
        if output.code != Some(0) {
            return Err(ServiceError::ManagerCommand {
                operation,
                code: output.code,
            });
        }
        Ok(())
    }

    pub(super) async fn launchd_service(
        &self,
        layout: &Layout,
        label: &str,
    ) -> ServiceResult<(bool, Option<CommandOutput>)> {
        // Legacy migration owns desktop agents only.
        let identity = &layout.identity;
        let job = launchd::gui(self.runner.as_ref(), identity.uid, &identity.home, label).await?;
        Ok((job.enabled, job.output))
    }

    pub(super) async fn inspect_manager(
        &self,
        layout: &Layout,
        manifest: Option<&Manifest>,
    ) -> ServiceResult<ManagerView> {
        match self.spec.platform {
            ServicePlatform::Launchd => {
                let identity = &layout.identity;
                let job = if manifest.is_some_and(|owner| owner.current.background()) {
                    launchd::user(
                        self.runner.as_ref(),
                        identity.uid,
                        &identity.home,
                        &identity.service_id,
                    )
                    .await?
                } else {
                    launchd::select(
                        self.runner.as_ref(),
                        identity.uid,
                        &identity.home,
                        &identity.service_id,
                    )
                    .await?
                };
                let mut view = match job.output {
                    Some(output) => {
                        launchd_view(utf8(&output.stdout)?, layout, manifest, job.enabled)?
                    }
                    None => ManagerView::unloaded_launchd(job.enabled),
                };
                view.domain = Some(job.domain);
                Ok(view)
            }
            ServicePlatform::Systemd => self.systemd_inspection(layout, Inspection::Ordinary).await,
        }
    }

    /// A pending systemd job can leave the old process and registration
    /// visible until the manager begins changing them.
    pub(super) async fn inspect_running(
        &self,
        layout: &Layout,
        owner: &Manifest,
    ) -> ServiceResult<ManagerView> {
        match self.spec.platform {
            ServicePlatform::Systemd => self.systemd_inspection(layout, Inspection::Running).await,
            ServicePlatform::Launchd => self.inspect_manager(layout, Some(owner)).await,
        }
    }

    pub(super) async fn check_offline_unit(
        &self,
        layout: &Layout,
        owner: &Manifest,
    ) -> ServiceResult<bool> {
        let view = self
            .systemd_inspection(layout, Inspection::Recovery)
            .await?;
        if view.state != ManagerState::Stopped
            || view.needs_reload
            || view.restart_paused
            || self.live(layout, Some(owner)).await?.is_some()
        {
            return Err(ServiceError::Busy(
                "recovery requires an idle systemd unit with no pending jobs".into(),
            ));
        }
        Ok(view.enabled == Some(true))
    }

    /// Inspect job, restart policy, process IDs and unit state together.
    /// Only an explicit offline operation may consider a retry delay.
    pub(super) async fn inspect_recovery(
        &self,
        layout: &Layout,
        owner: &Manifest,
    ) -> ServiceResult<ManagerView> {
        let view = self
            .systemd_inspection(layout, Inspection::Recovery)
            .await?;
        if !matches!(view.state, ManagerState::Stopped | ManagerState::Restarting)
            || view.enabled != Some(true)
            || self.live(layout, Some(owner)).await?.is_some()
        {
            return Err(ServiceError::Busy(
                "offline recovery requires an enabled unit with no live process".into(),
            ));
        }
        Ok(view)
    }

    pub(super) async fn require_settled(
        &self,
        layout: &Layout,
        owner: &Manifest,
    ) -> ServiceResult<()> {
        let view = self.inspect_recovery(layout, owner).await?;
        view.check_policy(owner, false)?;
        if view.state != ManagerState::Stopped {
            return Err(ServiceError::Busy(
                "systemd still has a retry scheduled".into(),
            ));
        }
        Ok(())
    }

    async fn systemd_inspection(
        &self,
        layout: &Layout,
        inspection: Inspection,
    ) -> ServiceResult<ManagerView> {
        let properties = "--property=LoadState,ActiveState,UnitFileState,MainPID,ControlPID,FragmentPath,DropInPaths,NeedDaemonReload";
        let mut args = vec![
            "--user".into(),
            "show".into(),
            unit(layout).into(),
            "--no-pager".into(),
        ];
        if inspection != Inspection::Ordinary {
            args.push("--all".into());
            args.push(format!("{properties},SubState,Job,Restart").into());
        } else {
            args.push(properties.into());
        }
        let output = self.command(layout, args).await?;
        if output.code != Some(0) {
            return Err(ServiceError::ManagerCommand {
                operation: "inspect",
                code: output.code,
            });
        }
        systemd_view(utf8(&output.stdout)?, layout, inspection)
    }

    pub(super) async fn reload_manager(&self, layout: &Layout) -> ServiceResult<()> {
        match self.spec.platform {
            ServicePlatform::Launchd => Ok(()),
            ServicePlatform::Systemd => {
                self.checked(
                    layout,
                    "reload",
                    vec!["--user".into(), "daemon-reload".into()],
                )
                .await
            }
        }
    }

    pub(super) async fn disable_manager(&self, layout: &Layout) -> ServiceResult<()> {
        match self.spec.platform {
            ServicePlatform::Launchd => {
                // During shutdown launchd may still report a departing PID or
                // a scheduled restart. Disable the owned registration first.
                // The lifecycle wait then handles those transient states.
                let domain = if required(layout)?.current.background() {
                    "user"
                } else {
                    "gui"
                };
                let id = &layout.identity;
                let target = format!("{domain}/{}/{}", id.uid, id.service_id);
                self.checked(layout, "disable", vec!["disable".into(), target.into()])
                    .await
            }
            ServicePlatform::Systemd => {
                self.checked(
                    layout,
                    "disable",
                    vec!["--user".into(), "disable".into(), unit(layout).into()],
                )
                .await
            }
        }
    }

    pub(super) async fn enable_manager(
        &self,
        layout: &Layout,
        manifest: &Manifest,
    ) -> ServiceResult<()> {
        let view = self.inspect_manager(layout, Some(manifest)).await?;
        view.check_activation(self.spec.platform, &manifest.current)?;
        match self.spec.platform {
            ServicePlatform::Launchd => {
                self.checked(
                    layout,
                    "enable",
                    vec!["enable".into(), view.target(layout).into()],
                )
                .await
            }
            ServicePlatform::Systemd => {
                self.checked(
                    layout,
                    "enable",
                    vec!["--user".into(), "enable".into(), unit(layout).into()],
                )
                .await
            }
        }
    }

    pub(super) async fn activate_manager(
        &self,
        layout: &Layout,
        manifest: &Manifest,
    ) -> ServiceResult<()> {
        let view = self.inspect_manager(layout, Some(manifest)).await?;
        view.check_activation(self.spec.platform, &manifest.current)?;
        match self.spec.platform {
            ServicePlatform::Launchd if view.state == ManagerState::Unloaded => {
                self.checked(
                    layout,
                    "bootstrap",
                    vec![
                        "bootstrap".into(),
                        view.domain().into(),
                        layout.identity.registration.clone().into_os_string(),
                    ],
                )
                .await
            }
            ServicePlatform::Launchd if view.state == ManagerState::Stopped => {
                self.checked(
                    layout,
                    "start",
                    vec!["kickstart".into(), view.target(layout).into()],
                )
                .await
            }
            ServicePlatform::Launchd => Ok(()),
            ServicePlatform::Systemd => {
                self.checked(
                    layout,
                    "start",
                    vec!["--user".into(), "start".into(), unit(layout).into()],
                )
                .await
            }
        }
    }

    pub(super) async fn unload_manager(
        &self,
        layout: &Layout,
        manifest: &Manifest,
    ) -> ServiceResult<()> {
        let view = self.inspect_manager(layout, Some(manifest)).await?;
        match view.state {
            ManagerState::Unloaded => return Ok(()),
            ManagerState::Running | ManagerState::Restarting => {
                return Err(ServiceError::Busy(
                    "refusing to unload a service with a live process".into(),
                ));
            }
            ManagerState::Stopped => {}
        }
        match self.spec.platform {
            ServicePlatform::Launchd => {
                self.checked(
                    layout,
                    "bootout",
                    vec!["bootout".into(), view.target(layout).into()],
                )
                .await
            }
            ServicePlatform::Systemd => {
                self.checked(
                    layout,
                    "stop",
                    vec!["--user".into(), "stop".into(), unit(layout).into()],
                )
                .await
            }
        }
    }
}

impl ManagerView {
    pub(super) fn background(&self) -> bool {
        self.domain
            .as_deref()
            .is_some_and(|domain| domain.starts_with("user/"))
    }

    fn domain(&self) -> &str {
        self.domain
            .as_deref()
            .expect("a launchd inspection selected a domain")
    }

    fn target(&self, layout: &Layout) -> String {
        format!("{}/{}", self.domain(), layout.identity.service_id)
    }

    pub(super) fn check_policy(&self, owner: &Manifest, paused: bool) -> ServiceResult<()> {
        lifecycle::check_enabled(self, owner)?;
        if self.restart_paused != paused {
            return Err(ServiceError::Ownership(
                "systemd loaded a different restart policy".into(),
            ));
        }
        Ok(())
    }

    fn unloaded_launchd(enabled: bool) -> Self {
        Self {
            domain: None,
            state: ManagerState::Unloaded,
            enabled: Some(enabled),
            pid: None,
            program: None,
            needs_reload: false,
            restart_paused: false,
        }
    }

    pub(super) fn check_session(&self, current: &Registration) -> ServiceResult<()> {
        if self.state == ManagerState::Unloaded && self.background() && !current.background() {
            return Err(ServiceError::Degraded(
                "this service requires a desktop login. Log in at the Mac or run `quip daemon install` followed by `quip start` over SSH to switch to a background service".into(),
            ));
        }
        Ok(())
    }

    pub(super) fn check_activation(
        &self,
        platform: ServicePlatform,
        current: &Registration,
    ) -> ServiceResult<()> {
        self.check_session(current)?;
        if self.needs_reload {
            return Err(ServiceError::Ownership(
                "systemd has a stale registration; reload the user manager before starting".into(),
            ));
        }
        if platform == ServicePlatform::Systemd && self.state == ManagerState::Unloaded {
            return Err(ServiceError::Ownership(
                "systemd has not loaded the owned registration".into(),
            ));
        }
        if self
            .program
            .as_ref()
            .is_some_and(|path| *path != current.executable)
        {
            return Err(ServiceError::Ownership(
                "launchd has not loaded the current executable generation".into(),
            ));
        }
        Ok(())
    }
}

fn launchd_view(
    output: &str,
    layout: &Layout,
    manifest: Option<&Manifest>,
    enabled: bool,
) -> ServiceResult<ManagerView> {
    parse_launchd_registration(output, &layout.identity.registration, enabled, manifest)
}

pub(super) fn parse_launchd_view(
    output: &str,
    registered_path: &Path,
    enabled: bool,
) -> ServiceResult<ManagerView> {
    parse_launchd_registration(output, registered_path, enabled, None)
}

fn launchd_field<'a>(output: &'a str, prefix: &str) -> Option<&'a str> {
    // Top-level fields use one tab; service dependencies have nested states.
    output
        .lines()
        .find_map(|line| line.strip_prefix('\t')?.strip_prefix(prefix))
}

fn launchd_program(output: &str, registered_path: &Path) -> ServiceResult<PathBuf> {
    let registered = launchd_field(output, "path = ").ok_or_else(|| {
        ServiceError::Ownership("launchd did not identify its registered file".into())
    })?;
    if Path::new(registered) != registered_path {
        return Err(ServiceError::Ownership(
            "launchd service refers to a different registration".into(),
        ));
    }
    launchd_field(output, "program = ")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| ServiceError::Ownership("launchd did not identify its program".into()))
}

fn parse_launchd_registration(
    output: &str,
    registered_path: &Path,
    enabled: bool,
    manifest: Option<&Manifest>,
) -> ServiceResult<ManagerView> {
    let field = |prefix: &str| launchd_field(output, prefix);
    let program = launchd_program(output, registered_path)?;
    // A scheduled launch is eligible for extra time only after we
    // establish which generation launchd is about to run.
    if let Some(manifest) = manifest {
        let recovering = matches!(
            manifest.pending.as_deref(),
            Some("installing" | "rolling_back")
        );
        let previous = recovering
            && manifest
                .previous
                .as_ref()
                .is_some_and(|prior| prior.executable == program);
        if manifest.current.executable != program && !previous {
            return Err(ServiceError::Ownership(
                "launchd program differs from the owned executable generation".into(),
            ));
        }
    }
    let pid = field("pid = ")
        .map(|value| manager_pid(value, "launchd"))
        .transpose()?
        .filter(|pid| *pid != 0);
    let state = match (field("state = "), pid) {
        (Some("running"), Some(_)) => ManagerState::Running,
        (Some("spawn scheduled"), None) => {
            // Include only the numeric top-level exit status. Other fields
            // in launchctl output can contain private launch arguments.
            let code = field("last exit code = ")
                .and_then(|value| value.parse::<i32>().ok())
                .filter(|code| *code != 0);
            let mut reason = "launchd has scheduled a daemon start".to_owned();
            if let Some(code) = code {
                reason.push_str(&format!(
                    " after the previous process exited with code {code}"
                ));
            }
            return Err(ServiceError::ManagerTransition(reason));
        }
        (Some("not running" | "waiting" | "exited"), None) => ManagerState::Stopped,
        (
            Some(
                "running" | "not running" | "waiting" | "exited" | "spawn scheduled" | "spawned"
                | "exit scheduled",
            ),
            _,
        ) => {
            return Err(ServiceError::ManagerTransition(
                "launchd is changing the service process".into(),
            ));
        }
        _ => {
            return Err(ServiceError::Degraded(
                "launchd service has an unrecognized state".into(),
            ));
        }
    };
    Ok(ManagerView {
        domain: None,
        state,
        enabled: Some(enabled),
        pid,
        program: Some(program),
        needs_reload: false,
        restart_paused: false,
    })
}

fn systemd_view(
    output: &str,
    layout: &Layout,
    inspection: Inspection,
) -> ServiceResult<ManagerView> {
    let value = |name: &str| {
        let prefix = format!("{name}=");
        let mut values = output.lines().filter_map(|line| line.strip_prefix(&prefix));
        let field = values
            .next()
            .ok_or_else(|| ServiceError::Degraded(format!("systemd omitted {name}")))?;
        if inspection != Inspection::Ordinary && values.next().is_some() {
            return Err(ServiceError::Ownership(format!("systemd repeated {name}")));
        }
        Ok(field)
    };
    if !value("DropInPaths")?.is_empty() {
        return Err(ServiceError::Ownership(
            "systemd has external drop-ins for this registration".into(),
        ));
    }
    let needs_reload = match value("NeedDaemonReload")? {
        "yes" => true,
        "no" => false,
        _ => {
            return Err(ServiceError::Degraded(
                "invalid systemd reload state".into(),
            ));
        }
    };
    let load = value("LoadState")?;
    let active = value("ActiveState")?;
    let pid = manager_pid(value("MainPID")?, "systemd")?;
    let control_pid = manager_pid(value("ControlPID")?, "systemd")?;
    let file = value("FragmentPath")?;
    let restart_paused = if inspection != Inspection::Ordinary {
        // With --all, systemctl prints an empty Job= when no job is scheduled.
        // The property must still be present exactly once.
        if !value("Job")?.is_empty()
            || !matches!(
                (inspection, active, value("SubState")?),
                (Inspection::Running, "active", "running")
                    | (Inspection::Recovery, "activating", "auto-restart")
                    | (Inspection::Recovery, "inactive", "dead")
                    | (Inspection::Recovery, "failed", "failed")
            )
        {
            return Err(ServiceError::ManagerTransition(
                "systemd has a job or an unsettled service state".into(),
            ));
        }
        match value("Restart")? {
            "on-failure" => false,
            "no" => true,
            _ => {
                return Err(ServiceError::Ownership(
                    "unexpected systemd restart policy".into(),
                ));
            }
        }
    } else {
        false
    };
    let state = if load == "not-found"
        && active == "inactive"
        && pid == 0
        && control_pid == 0
        && file.is_empty()
    {
        ManagerState::Unloaded
    } else {
        if load != "loaded" || Path::new(file) != layout.identity.registration {
            return Err(ServiceError::Ownership(
                "systemd service refers to an unexpected or masked registration".into(),
            ));
        }
        match (active, pid, control_pid) {
            ("active", 1.., 0) => ManagerState::Running,
            ("activating", 0, 0) if inspection == Inspection::Recovery => ManagerState::Restarting,
            ("inactive" | "failed", 0, 0) => ManagerState::Stopped,
            (
                "activating" | "deactivating" | "reloading" | "refreshing" | "active" | "inactive"
                | "failed",
                _,
                _,
            ) => {
                return Err(ServiceError::ManagerTransition(
                    "systemd is changing the service process".into(),
                ));
            }
            _ => {
                return Err(ServiceError::Degraded(
                    "systemd service has an unrecognized state".into(),
                ));
            }
        }
    };
    let enabled = match value("UnitFileState")? {
        "enabled" => Some(true),
        "disabled" => Some(false),
        "" if state == ManagerState::Unloaded => Some(false),
        _ => {
            return Err(ServiceError::Ownership(
                "systemd service has unsupported enablement or an external override".into(),
            ));
        }
    };
    Ok(ManagerView {
        domain: None,
        state,
        enabled,
        pid: (pid != 0).then_some(pid),
        program: None,
        needs_reload,
        restart_paused,
    })
}

fn manager_pid(value: &str, manager: &str) -> ServiceResult<u32> {
    value
        .parse()
        .map_err(|_| ServiceError::Degraded(format!("invalid {manager} process identity")))
}

pub(super) fn utf8(bytes: &[u8]) -> ServiceResult<&str> {
    std::str::from_utf8(bytes)
        .map_err(|_| ServiceError::Degraded("service manager returned non-UTF-8 output".into()))
}
fn unit(layout: &Layout) -> String {
    format!("{}.service", layout.identity.service_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ownership::Identity;

    fn layout(platform: ServicePlatform) -> Layout {
        Layout {
            name: crate::binding::InstallationName::Strapon,
            identity: Identity {
                service_id: "io.strapon.daemon.fixture".into(),
                platform,
                uid: 501,
                state: "/home/sam/state".into(),
                config: "/home/sam/config".into(),
                home: "/home/sam".into(),
                registration: "/home/sam/agent services/owned.registration".into(),
            },
            directory: "/home/sam/config/service".into(),
            manifest: "/home/sam/config/service/owner.json".into(),
            stdout: "/home/sam/state/logs/stdout".into(),
            stderr: "/home/sam/state/logs/stderr".into(),
        }
    }

    fn registration(executable: &str) -> Registration {
        Registration {
            executable: executable.into(),
            contents: String::new(),
            digest: String::new(),
            installed: true,
            enabled: false,
            inhibited: true,
        }
    }

    #[derive(Default)]
    struct Launchctl {
        gui_error: Option<i32>,
        loaded: Option<&'static str>,
        fail_action: bool,
        actions: std::sync::Mutex<Vec<Vec<OsString>>>,
    }

    impl CommandRunner for Launchctl {
        fn run(&self, command: ManagerCommand) -> CommandFuture<'_> {
            Box::pin(async move {
                let args = command.arguments;
                let mut reply = CommandOutput {
                    code: Some(0),
                    stdout: vec![],
                    stderr: vec![],
                };
                let target = args[1].to_str().unwrap();
                let label = layout(ServicePlatform::Launchd).identity.service_id;
                match args[0].to_str().unwrap() {
                    "print-disabled" if target == "gui/501" && self.gui_error.is_some() => {
                        reply.code = self.gui_error;
                        reply.stderr = b"Domain does not support specified action".to_vec();
                    }
                    "print-disabled" => {
                        let state = if target == "user/501" {
                            "disabled"
                        } else {
                            "enabled"
                        };
                        reply.stdout =
                            format!("disabled services = {{\n\t\"{label}\" => {state}\n}}\n")
                                .into_bytes();
                    }
                    "print"
                        if self
                            .loaded
                            .is_some_and(|domain| target == format!("{domain}/{label}")) =>
                    {
                        reply.stdout = format!(
                            "\tpath = {}\n\tstate = not running\n\tprogram = /opt/current/quip\n",
                            layout(ServicePlatform::Launchd)
                                .identity
                                .registration
                                .display()
                        )
                        .into_bytes();
                    }
                    "print" => {
                        reply.code = Some(113);
                        reply.stderr = format!("Could not find service \"{label}\"\n").into_bytes();
                    }
                    _ => {
                        self.actions.lock().unwrap().push(args);
                        if self.fail_action {
                            reply.code = Some(125);
                        }
                    }
                }
                Ok(reply)
            })
        }
    }

    fn service(runner: Arc<Launchctl>, layout: &Layout) -> (ServiceManager, Manifest) {
        let manager = ServiceManager {
            spec: ServiceSpec {
                platform: ServicePlatform::Launchd,
                executable: "/opt/current/quip".into(),
                home: layout.identity.home.clone(),
                paths: RuntimePaths::new(&layout.identity.state, &layout.identity.config).unwrap(),
                uid: 501,
            },
            runner,
            lifecycle: None,
        };
        let owner = Manifest {
            application: layout.name.as_str().into(),
            version: 1,
            drained_generation: None,
            identity: layout.identity.clone(),
            generation: 1,
            current: registration("/opt/current/quip"),
            previous: None,
            pending: None,
            shutdown_ticket: None,
            operation_before: None,
        };
        (manager, owner)
    }

    #[tokio::test]
    async fn launchd_starts_in_the_user_domain_without_a_desktop() {
        let layout = layout(ServicePlatform::Launchd);
        for (gui_error, domain) in [(Some(125), "user/501"), (None, "gui/501")] {
            let runner = Arc::new(Launchctl {
                gui_error,
                ..Default::default()
            });
            let (manager, mut owner) = service(runner.clone(), &layout);
            if gui_error.is_some() {
                // Desktop-only service from an earlier graphical login.
                let error = manager.enable_manager(&layout, &owner).await.unwrap_err();
                assert!(error.to_string().contains("quip daemon install"));
                assert!(error.to_string().contains("quip start"));
                assert!(runner.actions.lock().unwrap().is_empty());
                owner.current.contents = BACKGROUND.into();
            }
            manager.activate_manager(&layout, &owner).await.unwrap();
            let commands = runner.actions.lock().unwrap();
            assert_eq!(commands.len(), 1);
            assert_eq!(commands[0][0], "bootstrap");
            assert_eq!(commands[0][1], domain);
            assert_eq!(commands[0][2], layout.identity.registration.as_os_str());
        }
    }

    #[tokio::test]
    async fn launchd_reloads_an_unloaded_background_agent_in_the_same_domain() {
        let layout = layout(ServicePlatform::Launchd);
        let runner = Arc::new(Launchctl::default());
        let (manager, mut owner) = service(runner.clone(), &layout);
        owner.current.contents = BACKGROUND.into();
        manager.activate_manager(&layout, &owner).await.unwrap();
        let commands = runner.actions.lock().unwrap();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0][0], "bootstrap");
        assert_eq!(commands[0][1], "user/501");
    }

    #[tokio::test]
    async fn launchd_keeps_the_user_job_after_a_desktop_login() {
        let layout = layout(ServicePlatform::Launchd);
        let runner = Arc::new(Launchctl {
            loaded: Some("user/501"),
            ..Default::default()
        });
        let (manager, owner) = service(runner.clone(), &layout);
        let view = manager
            .inspect_manager(&layout, Some(&owner))
            .await
            .unwrap();
        assert_eq!(view.enabled, Some(false));
        assert_eq!(view.state, ManagerState::Stopped);
        manager.enable_manager(&layout, &owner).await.unwrap();
        manager.activate_manager(&layout, &owner).await.unwrap();
        manager.unload_manager(&layout, &owner).await.unwrap();
        let commands = runner.actions.lock().unwrap();
        assert_eq!(commands.len(), 3);
        for (args, action) in commands.iter().zip(["enable", "kickstart", "bootout"]) {
            assert_eq!(args[0], action);
            assert_eq!(
                args[1],
                OsString::from(format!("user/501/{}", layout.identity.service_id))
            );
        }
    }

    #[tokio::test]
    async fn launchd_does_not_switch_domains_after_an_error_or_mutation() {
        let layout = layout(ServicePlatform::Launchd);
        for (gui_error, actions) in [(Some(5), 0), (None, 1)] {
            let runner = Arc::new(Launchctl {
                gui_error,
                fail_action: true,
                ..Default::default()
            });
            let (manager, owner) = service(runner.clone(), &layout);
            assert!(manager.activate_manager(&layout, &owner).await.is_err());
            assert_eq!(runner.actions.lock().unwrap().len(), actions);
        }
        let runner = Arc::new(Launchctl {
            loaded: Some("user/501"),
            ..Default::default()
        });
        let (manager, mut owner) = service(runner.clone(), &layout);
        owner.current = registration("/foreign/program");
        assert!(matches!(
            manager.activate_manager(&layout, &owner).await,
            Err(ServiceError::Ownership(_))
        ));
        assert!(runner.actions.lock().unwrap().is_empty());
    }

    #[test]
    fn launchd_requires_owned_program_and_uses_only_top_level_process_identity() {
        let layout = layout(ServicePlatform::Launchd);
        let mut manifest = Manifest {
            application: "strapon".into(),
            version: 1,
            drained_generation: None,
            identity: layout.identity.clone(),
            generation: 2,
            current: registration("/opt/tools/current/quip"),
            previous: Some(registration("/opt/tools/previous/quip")),
            pending: None,
            shutdown_ticket: None,
            operation_before: None,
        };
        let output = format!(
            "gui/501/example = {{\n\tpath = {}\n\tstate = running\n\tprogram = /opt/tools/current/quip\n\tpid = 101\n\tdependency = {{\n\t\tstate = active\n\t\tpid = 102\n\t}}\n}}\n",
            layout.identity.registration.display()
        );
        let view = launchd_view(&output, &layout, Some(&manifest), true).unwrap();
        assert_eq!(view.state, ManagerState::Running);
        assert_eq!(view.pid, Some(101));
        let previous = output.replace("/current/", "/previous/");
        assert!(matches!(
            launchd_view(&previous, &layout, Some(&manifest), false),
            Err(ServiceError::Ownership(_))
        ));
        manifest.pending = Some("rolling_back".into());
        let view = launchd_view(&previous, &layout, Some(&manifest), false).unwrap();
        assert!(matches!(
            view.check_activation(ServicePlatform::Launchd, &manifest.current),
            Err(ServiceError::Ownership(_))
        ));
        let exiting = output.replace("state = running", "state = exit scheduled");
        assert!(matches!(
            launchd_view(&exiting, &layout, Some(&manifest), false),
            Err(ServiceError::ManagerTransition(_))
        ));
        let foreign = exiting.replace("/current/", "/foreign/");
        assert!(matches!(
            launchd_view(&foreign, &layout, Some(&manifest), true),
            Err(ServiceError::Ownership(_))
        ));
        let missing_state = output.replace("\tstate = running\n", "");
        assert!(matches!(
            launchd_view(&missing_state, &layout, Some(&manifest), false),
            Err(ServiceError::Degraded(_))
        ));
    }

    #[test]
    fn systemd_refuses_overrides_and_stale_activation_but_can_inspect_for_rollback() {
        let layout = layout(ServicePlatform::Systemd);
        let output = format!(
            "LoadState=loaded\nActiveState=inactive\nFragmentPath={}\nDropInPaths=\nUnitFileState=disabled\nNeedDaemonReload=no\nMainPID=0\nControlPID=0\n",
            layout.identity.registration.display()
        );
        let current = registration("/opt/tools/current/quip");
        let view = systemd_view(&output, &layout, Inspection::Ordinary).unwrap();
        assert_eq!(view.state, ManagerState::Stopped);
        assert_eq!(view.pid, None);
        view.check_activation(ServicePlatform::Systemd, &current)
            .unwrap();
        let stale = output.replace("NeedDaemonReload=no", "NeedDaemonReload=yes");
        let view = systemd_view(&stale, &layout, Inspection::Ordinary).unwrap();
        assert_eq!(view.state, ManagerState::Stopped);
        assert!(matches!(
            view.check_activation(ServicePlatform::Systemd, &current),
            Err(ServiceError::Ownership(_))
        ));
        let overridden = output.replace("DropInPaths=", "DropInPaths=/tmp/override.conf");
        assert!(matches!(
            systemd_view(&overridden, &layout, Inspection::Ordinary),
            Err(ServiceError::Ownership(_))
        ));
        let running = output
            .replace("ActiveState=inactive", "ActiveState=active")
            .replace("MainPID=0", "MainPID=101");
        let view = systemd_view(&running, &layout, Inspection::Ordinary).unwrap();
        assert_eq!(view.state, ManagerState::Running);
        assert_eq!(view.pid, Some(101));
        let transitioning = running.replace("ActiveState=active", "ActiveState=deactivating");
        assert!(matches!(
            systemd_view(&transitioning, &layout, Inspection::Ordinary),
            Err(ServiceError::ManagerTransition(_))
        ));
    }

    #[test]
    fn running_inspection_requires_an_unambiguous_settled_service() {
        let layout = layout(ServicePlatform::Systemd);
        let output = format!(
            "LoadState=loaded\nActiveState=active\nSubState=running\nJob=\nRestart=on-failure\nFragmentPath={}\nDropInPaths=\nUnitFileState=enabled\nNeedDaemonReload=no\nMainPID=123\nControlPID=0\n",
            layout.identity.registration.display()
        );
        let running = systemd_view(&output, &layout, Inspection::Running).unwrap();
        assert_eq!(running.state, ManagerState::Running);
        assert_eq!(running.pid, Some(123));
        assert!(systemd_view(&output, &layout, Inspection::Recovery).is_err());
        for altered in [
            output.replace("MainPID=123", "MainPID=123\nMainPID=234"),
            output.replace("Job=", "Job=8"),
            output.replace("Job=", ""),
            output.replace("SubState=running", "SubState=exited"),
            output.replace("Restart=on-failure", "Restart=always"),
            output.replace("ControlPID=0", "ControlPID=34"),
        ] {
            assert!(systemd_view(&altered, &layout, Inspection::Running).is_err());
        }
    }

    #[test]
    fn only_a_pidless_automatic_retry_can_be_reviewed_for_offline_recovery() {
        let layout = layout(ServicePlatform::Systemd);
        let output = format!(
            "LoadState=loaded\nActiveState=activating\nSubState=auto-restart\nJob=\nRestart=on-failure\nFragmentPath={}\nDropInPaths=\nUnitFileState=enabled\nNeedDaemonReload=no\nMainPID=0\nControlPID=0\n",
            layout.identity.registration.display()
        );
        assert!(matches!(
            systemd_view(&output, &layout, Inspection::Ordinary),
            Err(ServiceError::ManagerTransition(_))
        ));
        assert_eq!(
            systemd_view(&output, &layout, Inspection::Recovery)
                .unwrap()
                .state,
            ManagerState::Restarting
        );
        for altered in [
            output.replace("MainPID=0", "MainPID=123"),
            output.replace("ControlPID=0", "ControlPID=456"),
            output.replace("Job=", "Job=8"),
            output.replace("Job=", "Job=0"),
            output.replace("Job=", "Job=\nJob="),
            output.replace("Job=", ""),
            output.replace("Restart=on-failure", "Restart=always"),
            output.replace("Restart=on-failure", ""),
            output.replace("DropInPaths=", "DropInPaths=/external.conf"),
            output.replace("FragmentPath=", "FragmentPath=/other"),
            output.replace("SubState=auto-restart", "SubState=start"),
            output.replace("ActiveState=activating", "ActiveState=deactivating"),
        ] {
            assert!(systemd_view(&altered, &layout, Inspection::Recovery).is_err());
        }
    }
}
