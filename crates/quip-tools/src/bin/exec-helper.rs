fn main() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new("__exec-gate")) || args.next().is_some()
    {
        eprintln!("this is quip's internal exec helper");
        std::process::exit(2);
    }
    if let Err(error) = quip_tools::exec_shell_gate() {
        eprintln!("quip exec gate failed before starting the command: {error}");
        std::process::exit(1);
    }
}
