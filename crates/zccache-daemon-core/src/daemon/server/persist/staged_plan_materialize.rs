//! Requested-path delivery for the owned staging plan.
use super::super::{materialize_independent_with_mode_scoped, OutputScope, SharedState};
use super::*;

impl StagedCompilePlan {
    fn materialize_scoped_with_retirer(
        &self,
        scope: &OutputScope,
        mode: MaterializationMode,
        retirer: Option<&crate::daemon::server::PrivateRootRetirer>,
    ) -> io::Result<StagedMaterializationStats> {
        let stats = self.materialize_without_cleanup_scoped_with_retirer(scope, mode, retirer)?;
        self.cleanup()
            .map_err(|error| materialization_error(error, stats))?;
        Ok(stats)
    }

    /// Materialize the requested outputs while retaining the private staging
    /// root for a detached durable publisher. The caller must keep this plan
    /// alive until publication has consumed every staged source.
    fn materialize_without_cleanup_scoped_with_retirer(
        &self,
        scope: &OutputScope,
        mode: MaterializationMode,
        retirer: Option<&crate::daemon::server::PrivateRootRetirer>,
    ) -> io::Result<StagedMaterializationStats> {
        let mut stats = StagedMaterializationStats::default();
        let requested_outputs = self
            .outputs
            .iter()
            .map(|output| output.requested.clone())
            .collect::<Vec<_>>();
        for (fault_index, output) in self.outputs.iter().enumerate() {
            // rustc's metadata notification is its immutability boundary. Keep
            // the inode and mtime already handed to a pipelined dependent;
            // durable publication still reads this output's staged source.
            if self.materialized_metadata.contains(&output.requested) {
                continue;
            }
            #[cfg(not(test))]
            let _ = fault_index;
            #[cfg(test)]
            {
                inject_staged_fault(
                    output.requested.as_path(),
                    StagedFaultPoint::MaterializeOutput(fault_index),
                )
                .map_err(|error| materialization_error(error, stats))?;
            }
            if output.role == StagedOutputRole::OptionalSidecar {
                match std::fs::symlink_metadata(output.staged.as_path()) {
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        return Err(materialization_error(
                            io::Error::new(
                                error.kind(),
                                format_materialization_failure(&self.root, output, &error),
                            ),
                            stats,
                        ));
                    }
                }
            }
            if output.role == StagedOutputRole::Directory {
                let destination = scope
                    .output(output.requested.as_path())
                    .map_err(|error| materialization_error(error, stats))?;
                if let Some(parent) = output.requested.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|error| materialization_error(error, stats))?;
                }
                let copied_bytes = super::super::copy_directory_tree_transactional(
                    output.staged.as_path(),
                    destination.as_ref(),
                    retirer,
                )
                .map_err(|error| {
                    materialization_error(
                        io::Error::new(
                            error.kind(),
                            format_materialization_failure(&self.root, output, &error),
                        ),
                        stats,
                    )
                })?;
                stats.copy_count = stats.copy_count.saturating_add(1);
                stats.copy_bytes = stats.copy_bytes.saturating_add(copied_bytes);
                continue;
            }
            let destination = scope
                .output(output.requested.as_path())
                .map_err(|error| materialization_error(error, stats))?;
            if let Some(parent) = output.requested.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| materialization_error(error, stats))?;
            }
            let output_stats = materialize_independent_with_mode_scoped(
                output.staged.as_path(),
                &destination,
                mode,
            )
            .map_err(|error| {
                materialization_error(
                    io::Error::new(
                        error.kind(),
                        format_materialization_failure(&self.root, output, &error),
                    ),
                    stats,
                )
            })?;
            stats.reflink_count = stats
                .reflink_count
                .saturating_add(output_stats.reflink_count);
            stats.copy_count = stats.copy_count.saturating_add(output_stats.copy_count);
            stats.copy_bytes = stats.copy_bytes.saturating_add(output_stats.copy_bytes);
            if output.role == StagedOutputRole::Depfile {
                rehydrate_logical_depfile_scoped(&destination, &requested_outputs)
                    .map_err(|error| materialization_error(error, stats))?;
            }
        }
        Ok(stats)
    }
    pub(in crate::daemon::server) fn materialize_for_state(
        &self,
        state: &SharedState,
        mode: MaterializationMode,
    ) -> std::io::Result<StagedMaterializationStats> {
        let retirer = state.staging.retirer();
        self.materialize_scoped_with_retirer(
            &OutputScope::for_state(state)?,
            mode,
            retirer.as_ref(),
        )
    }
    #[cfg(test)]
    pub(in crate::daemon::server) fn materialize(
        &self,
        mode: MaterializationMode,
    ) -> std::io::Result<StagedMaterializationStats> {
        self.materialize_scoped_with_retirer(&OutputScope::unrestricted_for_test(), mode, None)
    }

    pub(in crate::daemon::server) fn materialize_without_cleanup_for_state(
        &self,
        state: &SharedState,
        mode: MaterializationMode,
    ) -> std::io::Result<StagedMaterializationStats> {
        let retirer = state.staging.retirer();
        self.materialize_without_cleanup_scoped_with_retirer(
            &OutputScope::for_state(state)?,
            mode,
            retirer.as_ref(),
        )
    }
    #[cfg(test)]
    pub(in crate::daemon::server) fn materialize_without_cleanup(
        &self,
        mode: MaterializationMode,
    ) -> std::io::Result<StagedMaterializationStats> {
        self.materialize_without_cleanup_scoped_with_retirer(
            &OutputScope::unrestricted_for_test(),
            mode,
            None,
        )
    }
}

fn format_materialization_failure(
    root: &NormalizedPath,
    output: &StagedOutputPlan,
    error: &io::Error,
) -> String {
    const MAX_REPORTED_ENTRIES: usize = 32;
    let staging_state = match std::fs::read_dir(root.as_path()) {
        Ok(entries) => {
            let mut names = entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            names.sort();
            let total = names.len();
            if total > MAX_REPORTED_ENTRIES {
                names.truncate(MAX_REPORTED_ENTRIES);
                format!(
                    "produced outputs were: [{}, ... ({} total)]",
                    names.join(", "),
                    total
                )
            } else {
                format!("produced outputs were: [{}]", names.join(", "))
            }
        }
        Err(read_error) if read_error.kind() == io::ErrorKind::NotFound => {
            format!("staging directory missing: {}", root.display())
        }
        Err(read_error) => {
            format!(
                "staging directory unreadable ({}): {read_error}",
                root.display()
            )
        }
    };
    format!(
        "{} -> {} (payload declared as {}; {}): {error}",
        output.staged.display(),
        output.requested.display(),
        output.role.label(),
        staging_state,
    )
}
