#![allow(dead_code)]

type Alias = String;

struct Record {
    status: String,
    link_mode: &'static str,
    driver_kind: Option<String>,
    backend: Option<&'static str>,
    outcome: std::borrow::Cow<'static, str>,
    target_triple: Alias,
}

fn triple_checks(triple: &str) -> bool {
    triple.contains("pc-windows")
        || triple.ends_with("-msvc")
        || triple.starts_with("aarch64-")
        || triple == "x86_64-unknown-linux-gnu"
        || match triple {
            "aarch64-apple-darwin" | "x86_64-apple-darwin" => true,
            _ => false,
        }
}

fn host_checks() -> bool {
    std::env::consts::OS == "windows"
        || std::env::consts::ARCH.starts_with("x86")
        || match std::env::consts::FAMILY {
            "unix" => true,
            _ => false,
        }
}

fn main() {
    let _ = triple_checks("x") && host_checks();
}
