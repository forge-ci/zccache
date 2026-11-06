# ban_std_process_outside_adapters

This lint bans `std::process::{Command, Child, ExitStatus}` in workspace code
so process *mechanism* is reached through the kernal-api capability that owns
it — contained child lifecycle, semantic command presentation, bounded output
capture and exit classification — instead of being re-derived at each call
site.

The approved platform adapters
(`crates/{zccache-ipc,zccache-daemon-core,zccache-cli-core,zccache}/src/platform.rs`)
are exempt: they are where a native child handle becomes a facade type, and
`crates/zccache/src/platform.rs` additionally keeps the documented Windows
`taskkill /T` tree-kill fallback. Everything else starts denied, with the
pre-existing call sites carried in `src/allowlist.txt` and burned down as
migrations land.

The capability source of truth is
`docs/architecture/kernal-api-migration.toml` (`kernel_capability` fields).
