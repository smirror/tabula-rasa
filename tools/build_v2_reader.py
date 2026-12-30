"""Build the isolated b9f5377 exporter, never linking it to the current crate."""

import argparse
import os
import shutil
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
LEGACY = "b9f5377f75d069def9a88e75e51b041863e38c93"


def build(root, *, with_cli=False):
    """Use only disposable paths. Build the unmodified oracle before adding the adapter."""
    archive = root / "legacy.tar"
    checkout = root / "legacy"
    checkout.mkdir()
    env = dict(
        os.environ,
        TMPDIR=str(root),
        CARGO_TARGET_DIR=str(root / "target"),
        CARGO_BUILD_BUILD_DIR=str(root / "build"),
        CARGO_PROFILE_DEV_DEBUG="0",
        GIT_NO_REPLACE_OBJECTS="1",
    )
    subprocess.run(
        ["git", "archive", "-o", archive, LEGACY], cwd=ROOT, env=env, check=True
    )
    subprocess.run(["tar", "-xf", archive], cwd=checkout, check=True)

    def binary(name):
        subprocess.run(
            ["cargo", "build", "--locked", "--offline", "-j1", "--bin", name],
            cwd=checkout,
            env=env,
            check=True,
        )
        return root / "target/debug" / name

    if with_cli:
        binary("tabula-rasa")
    # The adapter needs the old crate's pub(crate) connection. Leave the old
    # storage code, dependency manifest and lockfile entirely unchanged.
    src = checkout / "src"
    shutil.copyfile(ROOT / "tools/legacy_v2_export.rs", src / "legacy_v2_export.rs")
    with (src / "lib.rs").open("a") as lib:
        lib.write("\npub mod legacy_v2_export;\n")
    (src / "bin").mkdir(exist_ok=True)
    (src / "bin/tabula-v2-export.rs").write_text("""fn main() -> anyhow::Result<()> {
    let path = std::env::args_os().nth(1).ok_or_else(|| anyhow::anyhow!("missing private snapshot"))?;
    tabula_rasa::legacy_v2_export::export(std::path::Path::new(&path))
}
""")
    return binary("tabula-v2-export")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--scratch", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    if os.path.lexists(args.output):
        parser.error("output already exists")
    with tempfile.TemporaryDirectory(
        dir=args.scratch.resolve(strict=True), prefix="build-v2-"
    ) as tmp:
        reader = build(Path(tmp))
        with reader.open("rb") as src, args.output.open("xb") as dst:
            shutil.copyfileobj(src, dst)
            dst.flush()
            os.fchmod(dst.fileno(), 0o700)


if __name__ == "__main__":
    main()
