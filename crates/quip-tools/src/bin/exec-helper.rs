fn main() {
    let mut args = std::env::args_os().skip(1);
    let action = args.next();
    let result = match (action.as_deref().and_then(|arg| arg.to_str()), args.next()) {
        (Some("__exec-gate"), None) => quip_tools::exec_shell_gate(),
        (Some("__shell-guard"), None) => quip_tools::run_shell_guard(),
        (Some(quip_tools::JOB_SPOOL_COMMAND), Some(limit)) => {
            match limit.to_str().and_then(|limit| limit.parse().ok()) {
                Some(limit) => quip_tools::run_job_spool(limit),
                None => Err(std::io::Error::other("invalid spool limit")),
            }
        }
        _ => {
            eprintln!("this is quip's internal exec helper");
            std::process::exit(2);
        }
    };
    if let Err(error) = result {
        eprintln!("quip exec helper failed: {error}");
        std::process::exit(1);
    }
}
