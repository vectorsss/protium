# Wheels and PyPI

`pyprotium` is built with [maturin](https://www.maturin.rs/) and [PyO3](https://pyo3.rs/). One wheel
per platform works with every CPython from 3.9 on (`abi3`).

## Wheels

[pyprotium-wheels.yml](../.github/workflows/pyprotium-wheels.yml) builds wheels for Linux and macOS,
each on x86-64 and ARM, and a source package. It runs for a tag `pyprotium-v*`, or when it is
started by hand on GitHub. The settings are in `pyproject.toml`, under `[tool.cibuildwheel]`. The
tests in `python/tests` run with every wheel. On pull requests, only the wheel for Linux on x86-64
is built.

| Platform | Oldest version |
|---|---|
| Linux | glibc 2.28 (2018), or musl 1.2 |
| macOS | 10.12 on x86-64, 11 on ARM |

Wheels for x86-64 contain two libraries: one for every CPU, and `_pyprotium_avx2` for CPUs with
AVX2, which reads about 20 % faster, more or less depending on the data. `import pyprotium` chooses.
`build_avx2.py` compiles the second one into the package before the wheel is built:

```bash
python build_avx2.py --release && maturin build --release
```

The wheel is then in `target/wheels/`, and has 7 MB with both libraries.

## Publish on PyPI

`pyprotium` is not on PyPI yet. The job `publish` is there, but it fails until these steps are done:

1. On PyPI, add a [trusted publisher](https://docs.pypi.org/trusted-publishers/) for the project
   `pyprotium`: this repository, the workflow `pyprotium-wheels.yml` and the environment `pypi`. No
   password is needed then.
2. Set the same version in `python/pyproject.toml` and `python/Cargo.toml`, and describe the changes
   in the changelog.
3. Push the tag, which starts the workflow:

   ```bash
   git tag pyprotium-v0.1.0
   git push origin pyprotium-v0.1.0
   ```

A version on PyPI cannot be replaced. To try the steps first, add
`repository-url: https://test.pypi.org/legacy/` to the step `Publish`, and a trusted publisher on
[TestPyPI](https://test.pypi.org/).
