"""Typed environment access for zccache CI tooling (#2401, forge-ci/ci.yml#647).

Every read or write of the process environment, and every child environment
handed to ``subprocess``, goes through :class:`ci.env_keys.EnvKey`. The
key set is generated from the Rust registry (``crates/zccache-core/src/config/env_key.rs``)
so both languages agree on spelling.

This module is the reviewed adapter: it is the only place the ENV-002 ratchet
allows raw ``os.environ`` access.
"""

from __future__ import annotations

import os
from collections.abc import Iterable, Mapping
from typing import TypeVar, overload

from ci.env_keys import EnvKey

_T = TypeVar("_T")

__all__ = [
    "EnvKey",
    "child_env",
    "delete",
    "get",
    "is_off",
    "is_set",
    "is_truthy",
    "require",
    "set_value",
    "snapshot",
    "unset",
]

_TRUTHY_VALUES = frozenset({"1", "true", "yes", "on"})
_OFF_VALUES = frozenset({"0", "false", "no", "off"})


def is_truthy(value: str | None) -> bool:
    """Canonical boolean truthy parser: ``1``, ``true``, ``yes``, ``on``."""
    return (value or "").strip().lower() in _TRUTHY_VALUES


def is_off(value: str | None) -> bool:
    """Canonical boolean off parser: ``0``, ``false``, ``no``, ``off``."""
    return (value or "").strip().lower() in _OFF_VALUES


@overload
def get(key: EnvKey) -> str | None: ...


@overload
def get(key: EnvKey, default: str) -> str: ...


@overload
def get(key: EnvKey, default: None) -> str | None: ...


@overload
def get(key: EnvKey, default: _T) -> str | _T: ...


def get(key: EnvKey, default: object = None) -> object:
    """``os.environ.get(key, default)``."""
    return os.environ.get(key.value, default)


def require(key: EnvKey) -> str:
    """``os.environ[key]``: raises ``KeyError`` when unset."""
    return os.environ[key.value]


def is_set(key: EnvKey) -> bool:
    """``key in os.environ``."""
    return key.value in os.environ


def set_value(key: EnvKey, value: str) -> None:
    """``os.environ[key] = value``."""
    os.environ[key.value] = value


def unset(key: EnvKey) -> str | None:
    """``os.environ.pop(key, None)``: returns the removed value, if any."""
    return os.environ.pop(key.value, None)


def delete(key: EnvKey) -> None:
    """``del os.environ[key]``: raises ``KeyError`` when unset."""
    del os.environ[key.value]


def snapshot() -> dict[str, str]:
    """An immutable-by-convention copy of the whole process environment."""
    return dict(os.environ)


def child_env(
    base: Mapping[str, str] | None = None,
    *,
    values: Mapping[EnvKey, str] | None = None,
    remove: Iterable[EnvKey] = (),
    remove_case_insensitive: Iterable[EnvKey] = (),
) -> dict[str, str]:
    """A child-process environment: ``base`` (default: this process's
    environment) with typed ``values`` set and typed ``remove`` keys dropped."""
    env = dict(os.environ if base is None else base)
    for key in remove:
        env.pop(key.value, None)
    drop_upper = {key.value.upper() for key in remove_case_insensitive}
    if drop_upper:
        for existing in [k for k in env if k.upper() in drop_upper]:
            env.pop(existing, None)
    for key, value in (values or {}).items():
        env[key.value] = value
    return env
