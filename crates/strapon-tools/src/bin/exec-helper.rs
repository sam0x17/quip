fn main() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new("__exec-gate")) || args.next().is_some()
    {
        eprintln!("this is strapon's internal exec helper");
        std::process::exit(2);
    }
    if let Err(error) = strapon_tools::exec_shell_gate() {
        eprintln!("strapon exec gate failed before starting the command: {error}");
        std::process::exit(1);
    }
}
