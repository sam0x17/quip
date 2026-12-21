use super::*;
use std::ffi::OsString;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Inspection {
    Ordinary,
    Recovery,
}

pub(super) struct ManagerView {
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
            let target = format!("gui/{uid}/{service_id}");
            let output = runner.run(command(&["print", &target])).await?;
            let loaded = match output.code {
                Some(0) => true,
                // A failed lookup alone does not establish absence.
                Some(113)
                    if utf8(&output.stderr)?
                        .contains(&format!("Could not find service \"{service_id}\"")) =>
                {
                    false
                }
                code => {
                    return Err(ServiceError::ManagerCommand {
                        operation: "inspect",
                        code,
                    });
                }
            };
            if loaded {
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
        let domain = format!("gui/{}", layout.identity.uid);
        // A failed lookup alone does not establish absence.
        let disabled = self
            .command(layout, vec!["print-disabled".into(), domain.clone().into()])
            .await?;
        if disabled.code != Some(0) {
            return Err(ServiceError::ManagerCommand {
                operation: "inspect disabled state",
                code: disabled.code,
            });
        }
        let disabled = utf8(&disabled.stdout)?;
        if !disabled.contains("disabled services = {") {
            return Err(ServiceError::Degraded(
                "unrecognized launchd disabled-state response".into(),
            ));
        }
        let prefix = format!("\"{label}\" => ");
        let enabled = disabled
            .lines()
            .find_map(|line| line.trim().strip_prefix(&prefix))
            .map(|value| match value {
                "enabled" => Ok(true),
                "disabled" => Ok(false),
                _ => Err(ServiceError::Degraded(
                    "unrecognized launchd enablement".into(),
                )),
            })
            .transpose()?
            .unwrap_or(true);
        let output = self
            .command(
                layout,
                vec!["print".into(), format!("{domain}/{label}").into()],
            )
            .await?;
        if output.code == Some(113)
            && utf8(&output.stderr)?.contains(&format!("Could not find service \"{label}\""))
        {
            return Ok((enabled, None));
        }
        if output.code != Some(0) {
            return Err(ServiceError::ManagerCommand {
                operation: "inspect",
                code: output.code,
            });
        }
        Ok((enabled, Some(output)))
    }

    pub(super) async fn inspect_manager(
        &self,
        layout: &Layout,
        manifest: Option<&Manifest>,
    ) -> ServiceResult<ManagerView> {
        match self.spec.platform {
            ServicePlatform::Launchd => {
                let (enabled, output) = self
                    .launchd_service(layout, &layout.identity.service_id)
                    .await?;
                match output {
                    Some(output) => launchd_view(utf8(&output.stdout)?, layout, manifest, enabled),
                    None => Ok(ManagerView::unloaded_launchd(enabled)),
                }
            }
            ServicePlatform::Systemd => self.systemd_inspection(layout, Inspection::Ordinary).await,
        }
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
        if inspection == Inspection::Recovery {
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
                self.checked(
                    layout,
                    "disable",
                    vec!["disable".into(), target(layout).into()],
                )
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
        self.inspect_manager(layout, Some(manifest))
            .await?
            .check_activation(self.spec.platform, &manifest.current)?;
        match self.spec.platform {
            ServicePlatform::Launchd => {
                self.checked(
                    layout,
                    "enable",
                    vec!["enable".into(), target(layout).into()],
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
                        format!("gui/{}", layout.identity.uid).into(),
                        layout.identity.registration.clone().into_os_string(),
                    ],
                )
                .await
            }
            ServicePlatform::Launchd if view.state == ManagerState::Stopped => {
                self.checked(
                    layout,
                    "start",
                    vec!["kickstart".into(), target(layout).into()],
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
        match self.inspect_manager(layout, Some(manifest)).await?.state {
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
                    vec!["bootout".into(), target(layout).into()],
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
            state: ManagerState::Unloaded,
            enabled: Some(enabled),
            pid: None,
            program: None,
            needs_reload: false,
            restart_paused: false,
        }
    }

    pub(super) fn check_activation(
        &self,
        platform: ServicePlatform,
        current: &Registration,
    ) -> ServiceResult<()> {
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

fn parse_launchd_registration(
    output: &str,
    registered_path: &Path,
    enabled: bool,
    manifest: Option<&Manifest>,
) -> ServiceResult<ManagerView> {
    // Top-level fields use one tab; service dependencies have nested states.
    let field = |prefix: &str| {
        output
            .lines()
            .find_map(|line| line.strip_prefix('\t')?.strip_prefix(prefix))
    };
    let registered = field("path = ").ok_or_else(|| {
        ServiceError::Ownership("launchd did not identify its registered file".into())
    })?;
    if Path::new(registered) != registered_path {
        return Err(ServiceError::Ownership(
            "launchd service refers to a different registration".into(),
        ));
    }
    let program = field("program = ")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| ServiceError::Ownership("launchd did not identify its program".into()))?;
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
        if inspection == Inspection::Recovery && values.next().is_some() {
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
    let restart_paused = if inspection == Inspection::Recovery {
        // With --all, systemctl prints an empty Job= when no job is scheduled.
        // The property must still be present exactly once.
        if !value("Job")?.is_empty()
            || !matches!(
                (active, value("SubState")?),
                ("activating", "auto-restart") | ("inactive", "dead") | ("failed", "failed")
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
fn target(layout: &Layout) -> String {
    format!("gui/{}/{}", layout.identity.uid, layout.identity.service_id)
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
