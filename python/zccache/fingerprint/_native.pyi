def hash_files(
    root: str,
    extensions: list[str],
    exclude_dirs: list[str],
) -> str: ...
def hash_files_glob(
    root: str,
    include: list[str],
    exclude: list[str],
) -> str: ...
def walk_and_hash(
    root: str,
    extensions: list[str],
    exclude_dirs: list[str],
) -> list[tuple[str, str]]: ...
