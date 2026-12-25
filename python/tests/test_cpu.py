"""The package has one library for every CPU and, in wheels for x86-64, a faster one."""

import importlib.util
import os
import re
import subprocess
import sys
from pathlib import Path

import pytest

import pyprotium
from pyprotium import _pyprotium

PYTHON = Path(__file__).resolve().parents[1]
HAS_BOTH = importlib.util.find_spec("pyprotium._pyprotium_avx2") is not None

WRITE = """
import sys
import numpy as np
import pyprotium

rng = np.random.default_rng(7)
data = {
    "id": np.arange(50_000, dtype=np.int64) * 3,
    "noise": rng.integers(-1000, 1000, 50_000, dtype=np.int32),
    "level": np.round(rng.normal(-95, 8, 50_000), 1),
    "real": rng.normal(size=50_000),
    "text": [f"cell-{i % 97}" for i in range(50_000)],
}
pyprotium.write_protium(sys.argv[1], data)
back = pyprotium.read_protium(sys.argv[1])
for name, values in data.items():
    assert np.array_equal(np.asarray(back[name]), np.asarray(values)), name
print(pyprotium._library.__name__)
"""


def written_with(path, disable):
    env = dict(os.environ, PYPROTIUM_DISABLE_AVX2=disable)
    run = subprocess.run(
        [sys.executable, "-c", WRITE, str(path)], env=env, capture_output=True, text=True
    )
    assert run.returncode == 0, run.stderr
    return run.stdout.strip(), path.read_bytes()


def test_the_library_fits_the_cpu(tmp_path):
    used, _ = written_with(tmp_path / "a", "0")
    faster = HAS_BOTH and _pyprotium.cpu_supports_avx2()
    assert used == ("pyprotium._pyprotium_avx2" if faster else "pyprotium._pyprotium")


def test_both_libraries_write_the_same_file(tmp_path):
    if not (HAS_BOTH and _pyprotium.cpu_supports_avx2()):
        pytest.skip("needs a package with both libraries and a CPU with AVX2")
    _, fast = written_with(tmp_path / "fast", "0")
    used, generic = written_with(tmp_path / "generic", "1")
    assert used == "pyprotium._pyprotium"
    assert fast == generic


def test_every_function_is_exported():
    functions = {n for n in dir(_pyprotium) if not n.startswith("_")}
    assert functions - {"cpu_supports_avx2"} == set(pyprotium.__all__)


def test_the_check_covers_the_compiled_features():
    source = PYTHON / "src" / "lib.rs"
    if not source.exists():
        pytest.skip("needs the source code")
    spec = importlib.util.spec_from_file_location("build_avx2", PYTHON / "build_avx2.py")
    build = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(build)
    checked = re.findall(r'is_x86_feature_detected!\("(\w+)"\)', source.read_text())
    assert sorted(checked) == sorted(build.FEATURES)
