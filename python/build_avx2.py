"""Compile the library for CPUs with AVX2 and put it into the package, next to the library for
every CPU. Run it before `maturin build` to make a wheel for x86-64 that contains both:

    python build_avx2.py --release && maturin build --release

It passes its arguments on to maturin. On other CPUs, such as ARM, it does nothing.

`maturin develop` does not update this library, but `import pyprotium` prefers it. So delete
`python/pyprotium/_pyprotium_avx2.*` before you go on with `maturin develop`.
"""

import os
import platform
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path

# `cpu_supports_avx2` in src/lib.rs checks for the same features.
FEATURES = ["avx2", "bmi1", "bmi2", "lzcnt"]

HERE = Path(__file__).resolve().parent


def main():
    if platform.machine().lower() not in ("x86_64", "amd64"):
        print(f"{platform.machine()}: one library is enough")
        return
    flags = "-C target-feature=" + ",".join("+" + f for f in FEATURES)
    env = dict(
        os.environ,
        RUSTFLAGS=f"{os.environ.get('RUSTFLAGS', '')} {flags}".strip(),
        CARGO_TARGET_DIR=str(HERE / "target" / "avx2"),
    )
    with tempfile.TemporaryDirectory() as out:
        # `skip`: the tools that repair the final wheel must see the library as it was linked.
        command = [sys.executable, "-m", "maturin", "build", "--auditwheel", "skip", "--out", out]
        subprocess.run(command + sys.argv[1:], cwd=HERE, env=env, check=True)
        [wheel] = Path(out).glob("*.whl")
        with zipfile.ZipFile(wheel) as z:
            # `_pyprotium.abi3.so`, or `_pyprotium.pyd` on Windows.
            [library] = [n for n in z.namelist() if n.startswith("pyprotium/_pyprotium.")]
            name = library.replace("/_pyprotium.", "/_pyprotium_avx2.")
            target = HERE / "python" / name
            target.write_bytes(z.read(library))
    print(f"wrote {target}")


if __name__ == "__main__":
    main()
