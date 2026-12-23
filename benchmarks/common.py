"""Helpers shared by the benchmark driver, its standalone worker scripts and the heap viewer."""
import contextlib
import hashlib
import json
import os
import shlex
import subprocess

MIB = 1 << 20


@contextlib.contextmanager
def replacing(path):
    """A file to write, which then takes the place of `path`: other processes may be using the old one, or writing one too."""
    partial = path.with_name(f"{path.name}.{os.getpid()}")
    try:
        yield partial
        partial.replace(path)
    finally:
        partial.unlink(missing_ok=True)


def write_json(path, value):
    with replacing(path) as partial:
        partial.write_text(json.dumps(value, indent=2, allow_nan=False) + "\n")


def file_sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def build_c(source, output, *options):
    """Build a C file with the compiler in $CC."""
    output.parent.mkdir(parents=True, exist_ok=True)
    with replacing(output) as partial:
        subprocess.run([*shlex.split(os.environ.get("CC", "cc")), "-O2", str(source), "-o", str(partial), *options], check=True)
    return output


def megabytes(value: float) -> str:
    return f"{value / MIB:.1f}"


def table(title: str, columns: list[str], rows: list[list], note: str = "") -> None:
    if not rows:
        return
    rows = [[str(cell) for cell in row] for row in rows]
    widths = [max(len(row[i]) for row in [columns, *rows]) for i in range(len(columns))]
    print(f"\n{title}")
    for row in [columns, *rows]:
        print("  " + "  ".join(cell.ljust(width) if i == 0 else cell.rjust(width)
                               for i, (cell, width) in enumerate(zip(row, widths))))
    if note:
        print(f"  {note}")
