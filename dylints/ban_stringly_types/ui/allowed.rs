#![allow(dead_code)]

#[derive(Clone, Copy, PartialEq)]
enum LinkMode {
    Hardlink,
    Copy,
}

struct Record {
    link_mode: LinkMode,
    fallback_mode: Option<LinkMode>,
    state: Vec<u8>,
    crate_name: String,
    message: &'static str,
    mode_flag: String,
}

fn open_set_checks(name: &str) -> bool {
    name.ends_with(".json") || name.contains("windows") || name == "linux"
}

fn describe_host() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

fn main() {
    let _ = open_set_checks(&describe_host()) && LinkMode::Hardlink == LinkMode::Copy;
}
