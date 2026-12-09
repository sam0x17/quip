fn main() {
    let mut args = std::env::args_os().skip(1);
    let action = args.next();
    let result = match (action.as_deref().and_then(|arg| arg.to_str()), args.next()) {
        (Some("__exec-gate"), None) => quip_tools::exec_shell_gate(),
        (Some("__shell-guard"), None) => quip_tools::run_shell_guard(),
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
