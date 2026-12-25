"""Reads numbers that were compressed with pco, as docs/pco/format.md describes them.

It does not use pco, and so files stay readable without it. It is simple and slow.
"""

import struct

import numpy as np

# For every type: the bits of its latents, and those of the mantissa with the hidden one.
TYPES = {
    "u8": (8, 0), "u16": (16, 0), "u32": (32, 0), "u64": (64, 0),
    "i8": (8, 0), "i16": (16, 0), "i32": (32, 0), "i64": (64, 0),
    "f16": (16, 11), "f32": (32, 24), "f64": (64, 53),
}  # fmt: skip
CLASSIC, INT_MULT, FLOAT_MULT, FLOAT_QUANT, DICT = range(5)
NO_DELTA, CONSECUTIVE, LOOKBACK, CONV1 = range(4)
BATCH = 256


class Bits:
    """Bits that are read from the lowest one of each byte."""

    def __init__(self, data):
        self.data, self.at = bytes(data), 0

    def take(self, n):
        start, end = self.at, self.at + n
        assert end <= 8 * len(self.data), "the data ends too early"
        self.at = end
        value = int.from_bytes(self.data[start // 8 : (end + 7) // 8], "little")
        return value >> start % 8 & ((1 << n) - 1)

    def align(self):
        assert self.take(-self.at % 8) == 0


def signed(value, bits):
    """The integer that a raw value of a signed type stands for."""
    return value - (1 << bits - 1)


class Variable:
    """The bins and the tANS table of a latent variable."""

    def __init__(self, bits, size):
        self.size = size
        self.table_log = bits.take(4)
        assert self.table_log <= 14
        weights, self.bins = [], []
        for _ in range(bits.take(15)):
            weights.append(bits.take(self.table_log) + 1)
            self.bins.append((bits.take(size), bits.take(size.bit_length())))
        self.build_table(weights or [1])

    def build_table(self, weights):
        size = 1 << self.table_log
        assert sum(weights) == size
        stride = 3 * size // 5
        stride += stride % 2 == 0
        bin_of_state, step = [0] * size, 0
        for index, weight in enumerate(weights):
            for _ in range(weight):
                bin_of_state[stride * step % size] = index
                step += 1
        following = list(weights)
        self.table = []
        for index in bin_of_state:
            x = following[index]
            following[index] += 1
            count = self.table_log - (x.bit_length() - 1)
            self.table.append((index, count, (x << count) - size))

    def read_batch(self, bits, states, n):
        if n == 0:
            return []
        found = []
        for i in range(n):
            index, count, base = self.table[states[i % 4]]
            states[i % 4] = base + bits.take(count)
            found.append(self.bins[index])
        mask = (1 << self.size) - 1
        return [lower + bits.take(offset_bits) & mask for lower, offset_bits in found]


class Chunk:
    """The metadata of a chunk. `length` is the number of its bytes."""

    def __init__(self, data, data_type):
        bits = Bits(data)
        self.data_type = data_type
        self.size, self.mantissa = TYPES[data_type]
        self.read_mode(bits)
        self.read_delta(bits)
        self.variables = []
        if self.delta == LOOKBACK:
            self.variables.append(Variable(bits, 32))
        self.variables.append(Variable(bits, 32 if self.mode == DICT else self.size))
        if self.mode in (INT_MULT, FLOAT_MULT, FLOAT_QUANT):
            self.variables.append(Variable(bits, self.size))
        bits.align()
        self.length = bits.at // 8

    def read_mode(self, bits):
        self.mode = bits.take(4)
        assert self.mode <= DICT, "unknown mode"
        if self.mode in (INT_MULT, FLOAT_MULT):
            self.base = bits.take(self.size)
        elif self.mode == FLOAT_QUANT:
            self.k = bits.take(8)
        elif self.mode == DICT:
            count = bits.take(25)
            bits.align()
            self.dictionary = [bits.take(self.size) for _ in range(count)]

    def read_delta(self, bits):
        self.delta = bits.take(4)
        assert self.delta <= CONV1, "unknown delta encoding"
        self.state_count, self.secondary_has_delta = 0, False
        if self.delta == CONSECUTIVE:
            self.state_count = bits.take(3)
            self.secondary_has_delta = bool(bits.take(1))
        elif self.delta == LOOKBACK:
            self.window = 1 << bits.take(5) + 1
            self.state_count = 1 << bits.take(4)
            self.secondary_has_delta = bool(bits.take(1))
        elif self.delta == CONV1:
            self.quantization = bits.take(5)
            self.bias = signed(bits.take(64), 64)
            self.weights = [signed(bits.take(32), 32) for _ in range(bits.take(5) + 1)]
            self.state_count = len(self.weights)

    def read_page(self, data, n):
        """The `n` numbers of a page, and the number of its bytes."""
        bits = Bits(data)
        # The lookbacks come first and have no delta encoding.
        first = 1 if self.delta == LOOKBACK else 0
        has_delta = [False] * first + [self.delta != NO_DELTA, self.secondary_has_delta]
        has_delta = has_delta[: len(self.variables)]
        initial, states = [], []
        for variable, delta in zip(self.variables, has_delta):
            count = self.state_count if delta else 0
            initial.append([bits.take(variable.size) for _ in range(count)])
            states.append([bits.take(variable.table_log) for _ in range(4)])
        bits.align()

        latents = [[] for _ in self.variables]
        for left in range(n, 0, -BATCH):
            for i, variable in enumerate(self.variables):
                # The first numbers are in the state, and have neither deltas nor lookbacks.
                skipped = self.state_count if i < first or has_delta[i] else 0
                count = min(BATCH, max(0, left - skipped))
                latents[i] += variable.read_batch(bits, states[i], count)
        bits.align()

        lookbacks = latents[0] if first else None
        joined = []
        for variable, delta, state, values in list(
            zip(self.variables, has_delta, initial, latents)
        )[first:]:
            if delta:
                values = self.undo_delta(values, state, variable.size, lookbacks)
            assert len(values) >= n
            joined.append(values[:n])
        return self.numbers(joined), bits.at // 8

    def undo_delta(self, deltas, state, size, lookbacks):
        middle, mask = 1 << size - 1, (1 << size) - 1
        deltas = [delta ^ middle for delta in deltas]
        if self.delta == CONSECUTIVE:
            for value in reversed(state):
                sums = [value]
                for delta in deltas:
                    value = value + delta & mask
                    sums.append(value)
                deltas = sums
            return deltas
        if self.delta == LOOKBACK:
            values = [0] * (self.window - len(state)) + state
            for delta, lookback in zip(deltas, lookbacks):
                assert 0 < lookback <= self.window
                values.append(delta + values[-lookback] & mask)
            return values[self.window - len(state) :]
        values = list(state)
        for delta in deltas:
            total = self.bias
            for weight, value in zip(self.weights, values[-len(self.weights) :]):
                total += weight * value
            values.append(delta + (max(total, 0) >> self.quantization) & mask)
        return values

    def numbers(self, latents):
        """The numbers that the latents of the mode stand for."""
        middle, mask = 1 << self.size - 1, (1 << self.size) - 1
        kind = f"u{self.size // 8}"
        if self.mode == CLASSIC:
            ordered = latents[0]
        elif self.mode == DICT:
            ordered = [self.dictionary[i] for i in latents[0]]
        elif self.mode == INT_MULT:
            ordered = [a * self.base + b & mask for a, b in zip(*latents)]
        elif self.mode == FLOAT_MULT:
            base = self.from_ordered(np.array([self.base], kind))
            products = self.integers_as_floats(latents[0]) * base
            ordered = self.to_ordered(products)
            ordered = [a + (b ^ middle) & mask for a, b in zip(ordered, latents[1])]
        else:
            low = (1 << self.k) - 1
            ordered = [
                (a << self.k) + (b if a << self.k >= middle else low - b) for a, b in zip(*latents)
            ]
        return self.from_ordered(np.array(ordered, kind))

    def from_ordered(self, ordered):
        """Turns raw values into numbers. Their order is the same."""
        middle = ordered.dtype.type(1 << self.size - 1)
        if self.data_type[0] == "f":
            ordered = np.where(ordered & middle, ordered ^ middle, ~ordered)
        elif self.data_type[0] == "i":
            ordered = ordered ^ middle
        return ordered.view(f"{self.data_type[0]}{self.size // 8}")

    def to_ordered(self, floats):
        bits = floats.view(f"u{self.size // 8}")
        middle = bits.dtype.type(1 << self.size - 1)
        return np.where(bits & middle, ~bits, bits ^ middle).tolist()

    def integers_as_floats(self, latents):
        """Integers up to the first one that has no float after it, and then every float."""
        middle, exact = 1 << self.size - 1, 1 << self.mantissa
        code, of_bits = {16: ("<e", "<H"), 32: ("<f", "<I"), 64: ("<d", "<Q")}[self.size]
        [exact_bits] = struct.unpack(of_bits, struct.pack(code, float(exact)))
        result = []
        for latent in latents:
            sign, n = (0, latent - middle) if latent >= middle else (middle, middle - 1 - latent)
            if n < exact:
                [bits] = struct.unpack(of_bits, struct.pack(code, float(n)))
            else:
                bits = n - exact + exact_bits
            result.append(sign | bits)
        return np.array(result, f"u{self.size // 8}").view(f"f{self.size // 8}")
