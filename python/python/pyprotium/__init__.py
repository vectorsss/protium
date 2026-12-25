"""Python bindings for the Protium columnar compression library.

Wheels for x86-64 contain the compiled library twice: `_pyprotium` runs on every CPU, and
`_pyprotium_avx2` is faster but needs a CPU with AVX2, like most since 2015. The faster one is
used if the CPU supports it. Both write the same files. To use the other one, set the
environment variable `PYPROTIUM_DISABLE_AVX2=1` before the import.
"""

import importlib as _importlib
import os as _os

from . import _pyprotium as _library

if _library.cpu_supports_avx2() and _os.environ.get("PYPROTIUM_DISABLE_AVX2", "0") in ("", "0"):
    try:
        _library = _importlib.import_module("._pyprotium_avx2", __name__)
    except ModuleNotFoundError:
        pass  # Built from source, where one library is enough.

compress = _library.compress
decompress = _library.decompress
write_protium = _library.write_protium
read_protium = _library.read_protium
write_table = _library.write_table
optimize_schema = _library.optimize_schema
read_table = _library.read_table

__all__ = [
    "compress",
    "decompress",
    "write_protium",
    "read_protium",
    "write_table",
    "optimize_schema",
    "read_table",
]
