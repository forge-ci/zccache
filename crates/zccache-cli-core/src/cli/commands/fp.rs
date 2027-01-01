//! `zccache fp` subcommands — fingerprint check / mark / invalidate.

use std::path::Path;
use std::process::ExitCode;

use crate::cli::runtime::ensure_daemon;

#[allow(
    clippy::too_many_arguments,
    reason = "mirrors the fields of Request::FingerprintCheck"
)]
pub(crate) async fn cmd_fp_check(
    endpoint: &str,
    cache_file: &Path,
    cache_type: &str,
    root: &Path,
    ext: &[String],
    include: &[String],
    exclude: &[String],
    keys: &[String],
) -> ExitCode {
    if let Err(e) = ensure_daemon(endpoint).await {
        eprintln!("zccache fp: failed to start daemon: {e}");
        return ExitCode::from(2);
    }

    let request = crate::protocol::Request::FingerprintCheck {
        cache_file: cache_file.into(),
        cache_type: cache_type.to_string(),
        root: root.into(),
        extensions: ext.to_vec(),
        include_globs: include.to_vec(),
        exclude: exclude.to_vec(),
        keys: keys.to_vec(),
    };

    match crate::ipc::full_family_roundtrip(
        endpoint,
        &request,
        crate::ipc::DEFAULT_CLIENT_RECV_TIMEOUT,
    )
    .await
    {
        Ok(Some(crate::protocol::Response::FingerprintCheckResult {
            decision,
            reason,
            changed_files,
            keys_checked,
        })) => {
            if skip_ignored_keys(&decision, keys, keys_checked) {
                eprintln!("zccache fp: run (the running daemon is too old to compare --key)");
                ExitCode::SUCCESS
            } else if decision == "skip" {
                eprintln!("zccache fp: skip (no changes)");
                ExitCode::from(1)
            } else {
                let reason_str = reason.as_deref().unwrap_or("unknown");
                if changed_files.is_empty() {
                    eprintln!("zccache fp: run ({reason_str})");
                } else {
                    eprintln!(
                        "zccache fp: run ({reason_str}, {} file(s) changed)",
                        changed_files.len()
                    );
                }
                ExitCode::SUCCESS
            }
        }
        Ok(Some(crate::protocol::Response::Error { message })) => {
            eprintln!("zccache fp: daemon error: {message}");
            ExitCode::from(2)
        }
        Ok(other) => {
            eprintln!("zccache fp: unexpected response: {other:?}");
            ExitCode::from(2)
        }
        Err(e) => {
            eprintln!("zccache fp: recv error: {e}");
            ExitCode::from(2)
        }
    }
}

pub(crate) async fn cmd_fp_mark(
    endpoint: &str,
    cache_file: &Path,
    keys: &[String],
    success: bool,
) -> ExitCode {
    if let Err(e) = ensure_daemon(endpoint).await {
        eprintln!("zccache fp: failed to start daemon: {e}");
        return ExitCode::from(2);
    }

    let request = if success {
        crate::protocol::Request::FingerprintMarkSuccess {
            cache_file: cache_file.into(),
            keys: keys.to_vec(),
        }
    } else {
        crate::protocol::Request::FingerprintMarkFailure {
            cache_file: cache_file.into(),
            keys: keys.to_vec(),
        }
    };

    match crate::ipc::full_family_roundtrip(
        endpoint,
        &request,
        crate::ipc::DEFAULT_CLIENT_RECV_TIMEOUT,
    )
    .await
    {
        Ok(Some(crate::protocol::Response::FingerprintAck)) => {
            let label = if success {
                "mark-success"
            } else {
                "mark-failure"
            };
            eprintln!("zccache fp: {label}");
            ExitCode::SUCCESS
        }
        Ok(Some(crate::protocol::Response::Error { message })) => {
            eprintln!("zccache fp: daemon error: {message}");
            ExitCode::from(2)
        }
        Ok(other) => {
            eprintln!("zccache fp: unexpected response: {other:?}");
            ExitCode::from(2)
        }
        Err(e) => {
            eprintln!("zccache fp: recv error: {e}");
            ExitCode::from(2)
        }
    }
}

pub(crate) async fn cmd_fp_invalidate(endpoint: &str, cache_file: &Path) -> ExitCode {
    if let Err(e) = ensure_daemon(endpoint).await {
        eprintln!("zccache fp: failed to start daemon: {e}");
        return ExitCode::from(2);
    }

    let request = crate::protocol::Request::FingerprintInvalidate {
        cache_file: cache_file.into(),
    };

    match crate::ipc::full_family_roundtrip(
        endpoint,
        &request,
        crate::ipc::DEFAULT_CLIENT_RECV_TIMEOUT,
    )
    .await
    {
        Ok(Some(crate::protocol::Response::FingerprintAck)) => {
            eprintln!("zccache fp: invalidated");
            ExitCode::SUCCESS
        }
        Ok(Some(crate::protocol::Response::Error { message })) => {
            eprintln!("zccache fp: daemon error: {message}");
            ExitCode::from(2)
        }
        Ok(other) => {
            eprintln!("zccache fp: unexpected response: {other:?}");
            ExitCode::from(2)
        }
        Err(e) => {
            eprintln!("zccache fp: recv error: {e}");
            ExitCode::from(2)
        }
    }
}

/// True when a "skip" came from a daemon that did not compare this check's keys.
/// It may rest on a record of another tool version, so the check has to run.
fn skip_ignored_keys(decision: &str, keys: &[String], keys_checked: bool) -> bool {
    decision == "skip" && !keys.is_empty() && !keys_checked
}

#[cfg(test)]
mod tests {
    use super::skip_ignored_keys;

    #[test]
    fn a_skip_from_a_daemon_without_key_support_counts_only_without_keys() {
        let keys = ["tool 1.0".to_string()];
        assert!(skip_ignored_keys("skip", &keys, false));
        assert!(!skip_ignored_keys("skip", &keys, true));
        assert!(!skip_ignored_keys("skip", &[], false));
        assert!(!skip_ignored_keys("run", &keys, false));
    }
}
