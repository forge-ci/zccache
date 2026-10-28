"""Export the shared, verified Rust fixture paths to subsequent Actions steps."""

import os
import sys

sys.path.insert(0, os.environ["GITHUB_WORKSPACE"])
from ci.rust_test_fixture import prepare  # noqa: E402


def main() -> None:
    env = os.environ.copy()
    prepare(env, env["RUNNER_TEMP"])
    with open(env["GITHUB_ENV"], "a", encoding="utf-8") as output:
        for key in ("RUSTUP_TOOLCHAIN", "ZCCACHE_TEST_RUSTC", "ZCCACHE_TEST_CARGO"):
            output.write(f"{key}={env[key]}\n")
    print("Prepared and verified the Soldr Rust fixtures")


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError) as error:
        print(f"Rust fixture preparation failed: {error}", file=sys.stderr)
        sys.exit(1)
