# /// script
# requires-python = "==3.12.*"
# dependencies = [
#   "onnx2tf", "tensorflow", "tf-keras", "onnx", "onnx-graphsurgeon",
#   "sng4onnx", "onnxsim", "onnxruntime", "ai-edge-litert", "psutil",
# ]
# ///
"""Converts `selfie_segmenter.onnx` to the bundled pure-standard LiteRT `.tflite`.

    uv run to_tflite.py

Keeps NCHW `[1, 3, 256, 256] -> [1, 1, 256, 256]` with `SignatureDefs` and
verifies numerical parity against ONNX Runtime.
"""

import tempfile
from pathlib import Path

import numpy as np
import onnx2tf
import onnxruntime as ort
from ai_edge_litert.interpreter import Interpreter

HERE = Path(__file__).parent
SRC = HERE / "selfie_segmenter.onnx"
DST = HERE / "selfie_segmenter.tflite"


def main() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        out = Path(tmp) / "out"
        onnx2tf.convert(
            input_onnx_file_path=str(SRC),
            output_folder_path=str(out),
            keep_ncw_or_nchw_or_ncdhw_input_names=["image"],
            output_signaturedefs=True,
            verbosity="error",
        )
        (out / "selfie_segmenter_float32.tflite").replace(DST)

    interp = Interpreter(model_path=str(DST))
    sigs = interp.get_signature_list()
    assert sigs, "selfie_segmenter.tflite must contain SignatureDefs for LiteRT"
    interp.allocate_tensors()
    x = np.random.default_rng(0).uniform(0.0, 1.0, (1, 3, 256, 256)).astype(np.float32)
    want = ort.InferenceSession(str(SRC), providers=["CPUExecutionProvider"]).run(None, {"image": x})[0]
    interp.set_tensor(interp.get_input_details()[0]["index"], x)
    interp.invoke()
    got = interp.get_tensor(interp.get_output_details()[0]["index"])
    diff = float(np.max(np.abs(want - got)))
    print(f"OK {DST.name} ({DST.stat().st_size / 1024:.1f} KB) sigs={sigs} max_diff={diff:.2e}")
    assert diff < 1e-4, f"parity diff too large: {diff}"


if __name__ == "__main__":
    main()
