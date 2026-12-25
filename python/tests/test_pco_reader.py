"""pco_reader.py reads what pco writes, in every mode and with every delta encoding."""

import itertools

import numpy as np
import pytest

pytest.importorskip("pcodec")
from pcodec import ChunkConfig, DeltaSpec, ModeSpec, PagingSpec, wrapped

import pco_reader

DELTAS = {
    pco_reader.NO_DELTA: DeltaSpec.no_op(),
    pco_reader.CONSECUTIVE: DeltaSpec.try_consecutive(2),
    pco_reader.LOOKBACK: DeltaSpec.try_lookback(),
    pco_reader.CONV1: DeltaSpec.try_conv1(3),
}
INTEGER_MODES = {
    pco_reader.CLASSIC: ModeSpec.classic(),
    pco_reader.INT_MULT: ModeSpec.try_int_mult(10),
    pco_reader.DICT: ModeSpec.try_dict(),
}
FLOAT_MODES = {
    pco_reader.CLASSIC: ModeSpec.classic(),
    pco_reader.FLOAT_MULT: ModeSpec.try_float_mult(0.1),
    pco_reader.FLOAT_QUANT: ModeSpec.try_float_quant(4),
    pco_reader.DICT: ModeSpec.try_dict(),
}


def numbers(data_type, n):
    rng = np.random.default_rng(n)
    kind = np.dtype(f"{data_type[0]}{int(data_type[1:]) // 8}")
    if kind.kind == "f":
        yield rng.normal(size=n).astype(kind)
        yield (rng.integers(-500, 500, n) * 0.1).astype(kind)
        yield rng.integers(0, 256, n * kind.itemsize, dtype="u1").view(kind)
    else:
        limits = np.iinfo(kind)
        yield rng.integers(limits.min, limits.max, n, kind, endpoint=True)
        yield (rng.integers(0, 10, n) * 10 + (rng.random(n) < 0.1)).astype(kind)
        yield np.cumsum(rng.integers(-3, 4, n)).astype(kind)


def compare(compressor, data, data_type, mode, delta):
    """Reads what pco writes, and returns the mode and the delta encoding that it has used."""
    config = ChunkConfig(
        mode_spec=mode,
        delta_spec=delta,
        paging_spec=PagingSpec.equal_pages_up_to(700),
        enable_8_bit=True,
    )
    written = compressor.chunk_compressor(data, config)
    metadata = written.write_meta()
    # What follows belongs to something else, and must not be read.
    chunk = pco_reader.Chunk(metadata + b"\xff", data_type)
    assert chunk.length == len(metadata)
    start = 0
    for i, count in enumerate(written.n_per_page()):
        page = written.write_page(i)
        found, length = chunk.read_page(page + b"\xff", count)
        assert length == len(page)
        assert found.tobytes() == data[start : start + count].tobytes()
        start += count
    assert start == len(data)
    return chunk.mode, chunk.delta


def test_every_mode_and_delta_encoding():
    compressor = wrapped.FileCompressor()
    assert compressor.write_header() == bytes([4, 1])
    seen = set()
    for data_type, n in itertools.product(pco_reader.TYPES, (1, 2, 257, 1100)):
        modes = FLOAT_MODES if data_type[0] == "f" else INTEGER_MODES
        for data, mode, delta in itertools.product(numbers(data_type, n), modes, DELTAS):
            if delta == pco_reader.CONV1 and data_type.endswith("64"):
                continue  # does not exist
            seen.add(compare(compressor, data, data_type, modes[mode], DELTAS[delta]))
    # pco takes a simpler mode where the wanted one does not help, but not everywhere.
    assert seen == set(itertools.product(INTEGER_MODES | FLOAT_MODES, DELTAS))
