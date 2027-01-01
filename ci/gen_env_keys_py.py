"""Generate Python and standalone fixture adapters from the Rust ``EnvKey`` registry (#2401).

The registry is the ``env_keys!`` table in
``crates/zccache-core/src/config/env_key.rs``, so the Python ``EnvKey`` enum
and the Rust one share a single source of truth.

Usage:
    python ci/gen_env_keys_py.py          # rewrite the module
    python ci/gen_env_keys_py.py --check  # exit 1 when it is stale
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import TypedDict

REPO = Path(__file__).resolve().parents[1]
REGISTRY = REPO / "crates" / "zccache-core" / "src" / "config" / "env_key.rs"
ENV_POLICY = REPO / "crates" / "zccache-core" / "src" / "config" / "env_policy.rs"
ENV_JSON = REPO / "docs" / "env.json"
MODULE = REPO / "ci" / "env_keys.py"
ENTRY = re.compile(r'^\s+(\w+) = "([^"]+)",$', re.MULTILINE)
POLICY_CONST_RE = re.compile(
    r'^(?:pub\s+)?const\s+(\w+)\s*:\s*&str\s*=\s*"([^"]+)";$', re.MULTILINE
)
POLICY_DECL_RE = re.compile(
    r"EnvironmentVariableDeclaration\s*\{\s*name:\s*(\w+),\s*kind:\s*EnvironmentVariableKind::(\w+),\s*help:\s*\"([^\"]+)\",\s*\}",
    re.MULTILINE | re.DOTALL,
)

HEADER = '''"""Typed environment keys, generated from the Rust registry -- do not edit.

Regenerate with ``python ci/gen_env_keys_py.py`` after changing
``crates/zccache-core/src/config/env_key.rs``.
"""

from enum import Enum


class EnvKey(Enum):
    """Every registered environment variable; the value is its exact name."""

'''

# Black's default limit; longer members use Black's parenthesized form so
# formatting never rewrites the generated file.
LINE_LENGTH = 88


@dataclass(frozen=True, slots=True)
class RegistryEntry:
    """One `env_keys!` row: the Rust variant and the variable it names."""

    symbol: str
    name: str


@dataclass(frozen=True, slots=True)
class BooleanPolicy:
    """One `env_policy.rs` declaration."""

    default_on: bool
    help: str


def registry_entries(source: str) -> list[RegistryEntry]:
    start = source.index("env_keys! {")
    end = source.index("\n}\n", start)
    return sorted(
        (RegistryEntry(*row) for row in ENTRY.findall(source[start:end])),
        key=lambda entry: entry.name,
    )


def registry_names(source: str) -> list[str]:
    return [entry.name for entry in registry_entries(source)]


def _policy_metadata(policy_source: str) -> dict[str, BooleanPolicy]:
    const_map: dict[str, str] = {
        "COLOCATE_ENV": "ZCCACHE_COLOCATE",
        "QUIET_ENV": "ZCCACHE_QUIET",
    }
    for const_name, env_name in POLICY_CONST_RE.findall(policy_source):
        const_map[const_name] = env_name
    meta: dict[str, BooleanPolicy] = {}
    for const_name, kind, help_text in POLICY_DECL_RE.findall(policy_source):
        env_name = const_map.get(const_name)
        if env_name:
            meta[env_name] = BooleanPolicy(kind == "DefaultOnBoolean", help_text)
    return meta


_INTERNAL_PREFIXES = (
    "ZCCACHE_TEST_",
    "ZCCACHE_BENCH_",
    "ZCCACHE_BURST_",
    "ZCCACHE_SPAWN_STORM_",
    "ZCCACHE_WATCHDOG_TEST_",
    "ZCCACHE_OWNER_DEATH_",
    "ZCCACHE_KV_RETIREMENT_",
    "ZCCACHE_RETIREMENT_",
    "ZCCACHE_BUSY_FIXTURE_",
    "ZCCACHE_ISSUE_",
    "ZCCACHE_REQUIRE_",
    "ZCCACHE_REFLINK_E2E_",
    "ZCCACHE_PCH_TESTS_",
    "ZCCACHE_DYLINT_",
    "ZCCACHE_CLIENT_PID",
    "ZCCACHE_DAEMON_PID",
    "ZCCACHE_PARENT_PID",
    "ZCCACHE_INNER_TRACE",
    "ZCCACHE_HIT_TRACE",
    "ZCCACHE_EPHEMERAL_LOG",
    "ZCCACHE_PROFILE_",
    "PERSIST_BENCH_",
    "PERF_GUARD_",
)


class KeyKind(Enum):
    BOOLEAN = "boolean"
    INTEGER = "integer"
    PATH = "path"
    STRING = "string"


class Visibility(Enum):
    INTERNAL = "internal"
    PUBLIC = "public"


class Owner(Enum):
    OWNED = "owned"
    FOREIGN = "foreign"


class DeclarationWire(TypedDict):
    """A docs/env.json entry."""

    default: bool | None
    help: str
    kind: str
    name: str
    owner: str
    symbol: str
    type: str
    visibility: str


@dataclass(frozen=True, slots=True)
class Declaration:
    """One documented key. `symbol` is empty for a key outside the registry."""

    name: str
    kind: KeyKind
    visibility: Visibility
    help: str
    owner: Owner = Owner.OWNED
    symbol: str = ""
    default: bool | None = None

    def to_wire(self) -> DeclarationWire:
        return {
            "default": self.default,
            "help": self.help,
            "kind": self.kind.value,
            "name": self.name,
            "owner": self.owner.value,
            "symbol": self.symbol,
            "type": self.kind.value,
            "visibility": self.visibility.value,
        }


@dataclass(frozen=True, slots=True)
class ShellKey:
    """An owned key that only shell, PowerShell, Docker or workflow code uses."""

    name: str
    kind: KeyKind
    visibility: Visibility
    help: str

    def declaration(self) -> Declaration:
        return Declaration(self.name, self.kind, self.visibility, self.help)


# Neither Rust nor Python reads these, so they are not `EnvKey` variants. They
# are still owned keys, so GEN-035 needs them declared in docs/env.json. A key
# that gains a Rust or Python reader moves to the `env_keys!` table.
SHELL_KEYS = (
    ShellKey(
        "ZCCACHE_CACHE_WRITES",
        KeyKind.BOOLEAN,
        Visibility.INTERNAL,
        "Set by the wait-cache-pre-prune action: whether this job may save Actions caches.",
    ),
    ShellKey(
        "ZCCACHE_INSTALL_DIR",
        KeyKind.PATH,
        Visibility.PUBLIC,
        "Explicit install directory for install.sh and install.ps1.",
    ),
    ShellKey(
        "ZCCACHE_INSTALL_MODE",
        KeyKind.STRING,
        Visibility.PUBLIC,
        "Install scope for install.sh and install.ps1: `user` or `global`.",
    ),
    ShellKey(
        "ZCCACHE_INSTALL_REPO",
        KeyKind.STRING,
        Visibility.PUBLIC,
        "GitHub `owner/name` that install.sh and install.ps1 download from.",
    ),
    ShellKey(
        "ZCCACHE_INTEGRATION_FEATURES",
        KeyKind.STRING,
        Visibility.INTERNAL,
        "Cargo features that every integration.yml test command builds with.",
    ),
    ShellKey(
        "ZCCACHE_PROFILE_HZ",
        KeyKind.INTEGER,
        Visibility.INTERNAL,
        "Sampling frequency for the ci/docker/profile scripts.",
    ),
    ShellKey(
        "ZCCACHE_PROFILE_WORKLOAD",
        KeyKind.STRING,
        Visibility.INTERNAL,
        "Perf test that the ci/docker/profile scripts record.",
    ),
    ShellKey(
        "ZCCACHE_SHA",
        KeyKind.STRING,
        Visibility.INTERNAL,
        "zccache revision that the embedded-lifecycle perf scenario records.",
    ),
    ShellKey(
        "ZCCACHE_TEST_CACHE_DIR",
        KeyKind.PATH,
        Visibility.INTERNAL,
        "Isolated Soldr cache root for the self-tests in ci-check.yml.",
    ),
    ShellKey(
        "ZCCACHE_TEST_ISOLATED",
        KeyKind.BOOLEAN,
        Visibility.INTERNAL,
        "Set by the bosn gate image; ci/nextest_isolation_guard.sh accepts it.",
    ),
)

# GEN-035 accepts uppercase identifiers only. The registry's mixed-case names
# are foreign Windows variables, so docs/env.json leaves them out.
GEN_035_NAME = re.compile(r"[A-Z][A-Z0-9_]+")


def _classify_key(
    entry: RegistryEntry, policy: dict[str, BooleanPolicy]
) -> Declaration:
    name = entry.name
    owner = Owner.OWNED if name.startswith("ZCCACHE_") else Owner.FOREIGN
    if name == "ZCCACHE_" or name.startswith(_INTERNAL_PREFIXES):
        visibility = Visibility.INTERNAL
    elif owner is Owner.OWNED:
        visibility = Visibility.PUBLIC
    else:
        visibility = Visibility.INTERNAL

    policy_info = policy.get(name)
    default: bool | None = None
    if policy_info is not None:
        help_text = policy_info.help
        kind = KeyKind.BOOLEAN
        default = policy_info.default_on
    else:
        if name.endswith(
            ("_DIR", "_ROOT", "_FILE", "_PATH", "_HOME", "_WORKSPACE", "_BIN")
        ) or name in {
            "PATH",
            "HOME",
            "USERPROFILE",
            "LOCALAPPDATA",
            "SystemRoot",
            "SHELL",
            "OUT_DIR",
            "VIRTUAL_ENV",
        }:
            kind = KeyKind.PATH
        elif name.endswith(
            (
                "_MS",
                "_SECS",
                "_NS",
                "_BYTES",
                "_PERCENT",
                "_SIZE",
                "_WORKERS",
                "_THREADS",
                "_PID",
                "_N",
                "_PENDING",
                "_COMPILES",
                "_CONTEXTS",
                "_TRIALS",
                "_MB",
                "_FILES",
                "_PER_JOB",
            )
        ):
            kind = KeyKind.INTEGER
        elif name.endswith(
            (
                "_DISABLE",
                "_QUIET",
                "_FAST",
                "_ENABLED",
                "_VERBOSE",
                "_READONLY",
                "_VALIDATE",
                "_OPEN",
                "_REPLAY",
                "_BYPASS",
                "_WATCHDOG",
                "_CAPTURE",
                "_COLOCATE",
                "_PACK_ARTIFACTS",
                "_DIAG_CWD",
                "_CACHE_TEST_BINS",
                "_AUTO_INSTALL_SYMBOLS",
                "_SCAN_SYSTEM_HEADERS",
                "_GUARD",
                "_REQUIRED",
                "_BLAKE3",
                "_CHECKSUM",
                "_OFFLINE",
                "_ALLOW_UNPINNED",
                "_NO_CACHE",
                "_NO_SPAWN",
                "_NO_UNLOCK",
                "_NO_MODIFY_PATH",
                "_NO_COLOR",
                "_NO_FILE_WATCHING",
                "_NO_CRASH_HANDLER",
            )
        ) or name in {
            "CI",
            "NO_COLOR",
            "NO_FILE_WATCHING",
            "ZCCACHE_DISABLE_LINK_RETRY",
            "ZCCACHE_DISABLE_MTIME_FLOOR",
            "ZCCACHE_LINT_SKIP_EXTRA",
        }:
            kind = KeyKind.BOOLEAN
        else:
            kind = KeyKind.STRING
        help_text = (
            f"zccache environment variable `{name}`."
            if owner is Owner.OWNED
            else f"Foreign environment variable `{name}` read from or passed to child processes."
        )

    return Declaration(
        name=name,
        kind=kind,
        visibility=visibility,
        help=help_text,
        owner=owner,
        symbol=entry.symbol,
        default=default,
    )


def render_env_json(registry_source: str, policy_source: str) -> str:
    """Render GEN-035 `docs/env.json` from `env_key.rs`, `env_policy.rs` and SHELL_KEYS."""
    policy = _policy_metadata(policy_source)
    registered = registry_entries(registry_source)
    both = sorted(
        {key.name for key in SHELL_KEYS} & {entry.name for entry in registered}
    )
    if both:
        raise ValueError(f"remove from SHELL_KEYS, now in env_key.rs: {both}")
    declared = [
        _classify_key(entry, policy)
        for entry in registered
        if GEN_035_NAME.fullmatch(entry.name)
    ]
    declared.extend(key.declaration() for key in SHELL_KEYS)
    entries = [item.to_wire() for item in sorted(declared, key=lambda item: item.name)]
    return json.dumps({"keys": entries}, indent=2, sort_keys=True) + "\n"


def member(name: str) -> str:
    line = f'    {name} = "{name}"'
    if len(line) <= LINE_LENGTH:
        return line
    return f'    {name} = (\n        "{name}"\n    )'


def render(names: list[str]) -> str:
    return HEADER + "\n".join(member(name) for name in names) + "\n"


# The distribution and the standalone watcher must work without the ci package.
# Generate only the keys each package needs.
PACKAGE_KEYS = {
    "python/zccache/_env.py": ("PATH", "XDG_CACHE_HOME"),
    "python/zccache/watcher/_env.py": ("NO_FILE_WATCHING",),
    "crates/zccache-watcher/python/zccache/watcher/_env.py": ("NO_FILE_WATCHING",),
}


def package_adapter(keys: tuple[str, ...]) -> str:
    source = render(list(keys)).replace(
        "from enum import Enum", "import os\nfrom enum import Enum"
    )
    source += """
    def get(self, default: str = "") -> str:
        return os.environ.get(self.value, default)
"""
    if "NO_FILE_WATCHING" in keys:
        source += """
    def set_value(self, value: str) -> None:
        os.environ[self.value] = value
"""
    return source


# The harness copies this fixture into an independent, dependency-free workspace.
FIXTURE = REPO / "perf/fixtures/embedded-mixed/env_key.rs"


def fixture_adapter(registry: str) -> str:
    names = dict(ENTRY.findall(registry))
    variants = ("CargoManifestDir", "CargoTargetDir", "Cc", "Cxx", "EmbeddedLanguage")
    members = "\n".join(f"    {variant}," for variant in variants)
    arms = "\n".join(f'            Self::{key} => "{names[key]}",' for key in variants)
    return f"""// Generated by ci/gen_env_keys_py.py from the zccache-core registry.
pub enum EnvKey {{
{members}
}}

impl EnvKey {{
    pub fn name(self) -> &'static str {{
        match self {{
{arms}
        }}
    }}

    pub fn var(self) -> Result<String, std::env::VarError> {{
        std::env::var(self.name())
    }}

    pub fn get_os(self) -> Option<std::ffi::OsString> {{
        std::env::var_os(self.name())
    }}
}}
"""


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("--check", action="store_true", help="fail when stale")
    args = parser.parse_args(argv)
    registry = REGISTRY.read_text(encoding="utf-8")
    policy = ENV_POLICY.read_text(encoding="utf-8")
    names = registry_names(registry)
    outputs = {
        MODULE: render(names),
        FIXTURE: fixture_adapter(registry),
        ENV_JSON: render_env_json(registry, policy),
    }
    for path, keys in PACKAGE_KEYS.items():
        unknown = set(keys).difference(names)
        if unknown:
            raise ValueError(f"unregistered keys for {path}: {sorted(unknown)}")
        outputs[REPO / path] = package_adapter(keys)
    for module, expected in outputs.items():
        if args.check:
            if not module.exists() or module.read_text(encoding="utf-8") != expected:
                print(
                    f"{module.relative_to(REPO)} is stale; run python ci/gen_env_keys_py.py"
                )
                return 1
        else:
            module.write_text(expected, encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())
