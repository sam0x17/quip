//! A Mac may have a per-user launchd domain without a graphical login.
//! Select the job before issuing a mutation. A failed mutation never
//! authorizes another command against a different domain.
use super::*;

pub(super) struct Job {
    pub domain: String,
    pub enabled: bool,
    pub output: Option<CommandOutput>,
}

fn enabled(disabled: &str, label: &str) -> ServiceResult<bool> {
    if !disabled.contains("disabled services = {") {
        return Err(ServiceError::Degraded(
            "unrecognized launchd disabled-state response".into(),
        ));
    }
    let prefix = format!("\"{label}\" => ");
    disabled
        .lines()
        .find_map(|line| line.trim().strip_prefix(&prefix))
        .map_or(Ok(true), |value| match value {
            "enabled" => Ok(true),
            "disabled" => Ok(false),
            _ => Err(ServiceError::Degraded(
                "unrecognized launchd enablement".into(),
            )),
        })
}

async fn inspect(
    runner: &dyn CommandRunner,
    uid: u32,
    home: &Path,
    label: &str,
    domain: String,
) -> ServiceResult<Job> {
    let command = |operation: &str, name: &str| {
        manager_command(
            ServicePlatform::Launchd,
            uid,
            home,
            vec![operation.into(), name.into()],
        )
    };
    let disabled = runner.run(command("print-disabled", &domain)).await?;
    if disabled.code != Some(0) {
        return Err(ServiceError::ManagerCommand {
            operation: "inspect disabled state",
            code: disabled.code,
        });
    }
    let enabled = enabled(utf8(&disabled.stdout)?, label)?;
    let output = runner
        .run(command("print", &format!("{domain}/{label}")))
        .await?;
    let output = match output.code {
        Some(0) => Some(output),
        // A failed lookup alone does not establish absence.
        Some(113)
            if utf8(&output.stderr)?.contains(&format!("Could not find service \"{label}\"")) =>
        {
            None
        }
        code => {
            return Err(ServiceError::ManagerCommand {
                operation: "inspect",
                code,
            });
        }
    };
    Ok(Job {
        domain,
        enabled,
        output,
    })
}

pub(super) async fn gui(
    runner: &dyn CommandRunner,
    uid: u32,
    home: &Path,
    label: &str,
) -> ServiceResult<Job> {
    inspect(runner, uid, home, label, format!("gui/{uid}")).await
}

pub(super) async fn user(
    runner: &dyn CommandRunner,
    uid: u32,
    home: &Path,
    label: &str,
) -> ServiceResult<Job> {
    inspect(runner, uid, home, label, format!("user/{uid}")).await
}

pub(super) async fn select(
    runner: &dyn CommandRunner,
    uid: u32,
    home: &Path,
    label: &str,
) -> ServiceResult<Job> {
    // Preserve the desktop installation. If a user logged in after a
    // headless launch, find the existing job before bootstrapping a new one.
    let desktop = match gui(runner, uid, home, label).await {
        Ok(job) if job.output.is_some() => return Ok(job),
        Ok(job) => Some(job),
        // launchctl EX_NO_DOMAIN when no graphical login exists.
        Err(ServiceError::ManagerCommand {
            operation: "inspect disabled state",
            code: Some(125),
        }) => None,
        Err(error) => return Err(error),
    };
    let user = user(runner, uid, home, label).await?;
    if let Some(desktop) = desktop
        && user.output.is_none()
    {
        return Ok(desktop);
    }
    Ok(user)
}
