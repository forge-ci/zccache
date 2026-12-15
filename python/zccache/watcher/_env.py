"""Typed environment keys, generated from the Rust registry -- do not edit.

Regenerate with ``python ci/gen_env_keys_py.py`` after changing
``crates/zccache-core/src/config/env_key.rs``.
"""

import os
from enum import Enum


class EnvKey(Enum):
    """Every registered environment variable; the value is its exact name."""

    NO_FILE_WATCHING = "NO_FILE_WATCHING"

    def get(self, default: str = "") -> str:
        return os.environ.get(self.value, default)

    def set_value(self, value: str) -> None:
        os.environ[self.value] = value
