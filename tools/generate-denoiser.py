#!/usr/bin/env python3
"""Packs DeepFilterNet3's weights for `crates/discord-voice/src/audio/deepfilter.rs`.

Usage: generate-denoiser.py <folder with enc.onnx, erb_dec.onnx, df_dec.onnx> <output file>

The folder is the unpacked `models/DeepFilterNet3_onnx.tar.gz` of
https://github.com/Rikorose/DeepFilterNet (MIT OR Apache-2.0). The output is every weight as
little-endian f16, in the order the Rust loader takes them, with nothing between them.
Needs numpy and onnx.
"""
import sys
from pathlib import Path

import numpy as np
import onnx
from onnx import numpy_helper

CHANNELS = 64


def graph(folder, name):
    model = onnx.load(str(Path(folder) / f"{name}.onnx")).graph
    values = {i.name: numpy_helper.to_array(i) for i in model.initializer}
    for node in model.node:
        if node.op_type == "Constant":
            values[node.output[0]] = numpy_helper.to_array(node.attribute[0].t)
    return model.node, values


def main(folder, output):
    packed = []

    def put(array, shape):
        assert array.shape == shape, (array.shape, shape)
        packed.append(np.ascontiguousarray(array, dtype=np.float32).ravel())

    def layers(name):
        """The weight arrays of each convolution, linear layer and GRU, in graph order."""
        nodes, values = graph(folder, name)
        found = {"Conv": [], "ConvTranspose": [], "Einsum": [], "GRU": [], "MatMul": []}
        order = []
        for node in nodes:
            if node.op_type in found:
                item = [values[i] for i in node.input[1:4] if i in values]
                if node.op_type == "MatMul":
                    item.append(next(v for k, v in values.items() if k.endswith("fc.0.bias") or k.endswith("fc_a.0.bias")))
                found[node.op_type].append(item)
                order.append((node.op_type, item))
        return found, [item for kind, item in order if kind.startswith("Conv")]

    def separable(depthwise, pointwise):
        put(depthwise[0].reshape(CHANNELS, -1), (CHANNELS, depthwise[0].size // CHANNELS))
        put(pointwise[0][:, :, 0, 0], (CHANNELS, CHANNELS))
        put(pointwise[1], (CHANNELS,))

    def skip(layer):
        put(layer[0].reshape(CHANNELS), (CHANNELS,))
        put(layer[1], (CHANNELS,))

    def gru(layer):
        # One column per input, so the step adds scaled columns.
        put(layer[0][0].T, (256, 768))
        put(layer[1][0].T, (256, 768))
        put(layer[2][0], (1536,))

    kinds, conv = layers("enc")
    put(conv[0][0][:, 0].reshape(CHANNELS, 9), (CHANNELS, 9))
    put(conv[0][1], (CHANNELS,))
    for at in (1, 3, 5, 7, 9):
        separable(conv[at], conv[at + 1])
    put(kinds["Einsum"][0][0], (32, 96, 16))
    put(kinds["Einsum"][1][0], (16, 32, 16))
    gru(kinds["GRU"][0])
    put(kinds["Einsum"][2][0], (16, 16, 32))
    put(kinds["MatMul"][0][0][:, 0], (512,))
    put(kinds["MatMul"][0][1], (1,))

    kinds, conv = layers("erb_dec")
    put(kinds["Einsum"][0][0], (16, 32, 16))
    gru(kinds["GRU"][0])
    gru(kinds["GRU"][1])
    put(kinds["Einsum"][1][0], (16, 16, 32))
    for at in (0, 3, 6):
        skip(conv[at])
        separable(conv[at + 1], conv[at + 2])
    skip(conv[9])
    put(conv[10][0].reshape(CHANNELS, 3), (CHANNELS, 3))
    put(conv[10][1], (1,))

    kinds, conv = layers("df_dec")
    put(kinds["Einsum"][0][0], (8, 64, 32))
    gru(kinds["GRU"][0])
    gru(kinds["GRU"][1])
    put(kinds["Einsum"][1][0], (16, 32, 16))
    put(conv[0][0][:, :, :, 0].transpose(0, 2, 1), (10, 5, 32))
    put(conv[1][0][:, :, 0, 0], (10, 10))
    put(conv[1][1], (10,))
    put(kinds["Einsum"][2][0], (16, 16, 60))

    weights = np.concatenate(packed)
    halves = weights.astype("<f2")
    assert np.isfinite(halves).all()
    Path(output).write_bytes(halves.tobytes())
    error = np.abs(halves.astype(np.float32) - weights).max()
    print(f"{weights.size} weights, {halves.nbytes} bytes, largest rounding error {error:.2e}")


if __name__ == "__main__":
    main(*sys.argv[1:3])
