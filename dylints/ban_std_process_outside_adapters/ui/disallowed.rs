fn main() {
    let mut command = std::process::Command::new("clang");
    let _status: Option<std::process::ExitStatus> = None;
    let _ = command.arg("--version");
}
