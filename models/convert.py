"""Makes models/boxes from the published Aether v6 nano. Needs Xcode's coremlcompiler.

curl -LO https://huggingface.co/minpeter/aether/resolve/main/aether-v6-nano.onnx
uv run --python 3.12 --with torch==2.7.0 --with torchvision --with coremltools --with onnx --with onnxsim --with onnx2torch --with onnxruntime \
  models/convert.py aether-v6-nano.onnx models/boxes

The model keeps counting in 32 bits and only its weights are stored in 8: in 16 bits it finds fewer controls on the processor.
"""
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

import coremltools as ct
import coremltools.optimize.coreml as optimize
import numpy as np
import onnx
import onnxruntime
import onnxsim
import torch
from coremltools.converters.mil.frontend.torch.torch_op_registry import _TORCH_OPS_REGISTRY as OPS
from onnx import numpy_helper
from onnx2torch import convert
from onnx2torch.node_converters.registry import add_converter
from onnx2torch.utils.common import OperationConverterResult, onnx_mapping_from_node

SIDE = 640


class GridSample(torch.nn.Module):
    def __init__(self, padding: str, corners: bool):
        super().__init__()
        self.padding, self.corners = padding, corners

    def forward(self, image, grid):
        return torch.nn.functional.grid_sample(image, grid, mode="bilinear", padding_mode=self.padding, align_corners=self.corners)


@add_converter(operation_type="GridSample", version=16)
def _(node, graph):
    module = GridSample(node.attributes.get("padding_mode", "zeros"), bool(node.attributes.get("align_corners", 0)))
    return OperationConverterResult(torch_module=module, onnx_mapping=onnx_mapping_from_node(node))


# coremltools knows these only by their other name.
for new, old in (("less", "lt"), ("greater", "gt"), ("less_equal", "le"), ("greater_equal", "ge"), ("divide", "div"), ("true_divide", "div"),
                 ("multiply", "mul"), ("subtract", "sub"), ("not_equal", "ne"), ("absolute", "abs"), ("clip", "clamp"), ("broadcast_to", "expand")):
    if OPS.get_func(new) is None and OPS.get_func(old) is not None:
        OPS.set_func_by_name(OPS.get_func(old), new)


def main(source: str, to: Path) -> None:
    model, ok = onnxsim.simplify(onnx.load(source), overwrite_input_shapes={"pixel_values": [1, 3, SIDE, SIDE]})
    assert ok
    # onnx2torch takes no limit that is open on one side.
    for name, value in (("LOWEST", -3.4e38), ("HIGHEST", 3.4e38)):
        model.graph.initializer.append(numpy_helper.from_array(np.array(value, np.float32), name))
    for node in model.graph.node:
        if node.op_type == "Clip":
            given = [*node.input, "", ""][:3]
            node.ClearField("input")
            node.input.extend([given[0], given[1] or "LOWEST", given[2] or "HIGHEST"])
    example = torch.rand(1, 3, SIDE, SIDE)
    with torch.no_grad():
        traced = torch.jit.trace(convert(model).eval(), example, check_trace=False)
    full = ct.convert(traced, inputs=[ct.TensorType(name="pixels", shape=example.shape)],
                      outputs=[ct.TensorType(name=name, dtype=np.float32) for name in ("logits", "boxes")],
                      minimum_deployment_target=ct.target.macOS14, compute_precision=ct.precision.FLOAT32, skip_model_load=True)
    weights = optimize.OpLinearQuantizerConfig(mode="linear_symmetric", dtype="int8", granularity="per_channel", weight_threshold=512)
    small = optimize.linear_quantize_weights(full, optimize.OptimizationConfig(global_config=weights))
    small.author, small.license = "minpeter", "Apache-2.0"
    small.short_description = "Aether v6 nano: where the controls in a screenshot are. Converted for Core ML, weights in 8 bits."
    with tempfile.TemporaryDirectory() as folder:
        small.save(f"{folder}/boxes.mlpackage")
        subprocess.run(["xcrun", "coremlcompiler", "compile", f"{folder}/boxes.mlpackage", folder], check=True, stdout=subprocess.DEVNULL)
        for name in ("coremldata.bin", "metadata.json", "model.mil", "weights/weight.bin"):
            (to / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(f"{folder}/boxes.mlmodelc/{name}", to / name)
        # Last, because coremltools crashes when it changes a model after it has run one.
        full.save(f"{folder}/full.mlpackage")
        wanted = onnxruntime.InferenceSession(model.SerializeToString()).run(None, {"pixel_values": example.numpy()})
        answer = ct.models.MLModel(f"{folder}/full.mlpackage", compute_units=ct.ComputeUnit.CPU_ONLY).predict({"pixels": example.numpy()})
        mine, theirs = (np.concatenate([a[0], b[0]], 1) for a, b in ((answer["logits"], answer["boxes"]), wanted))
        # Two boxes that are as good as each other may change places.
        off = float(np.abs(mine[:, None] - theirs[None]).max(-1).min(1).max())
        assert off < 1e-3, f"the converted model answers differently, by {off}"
        print(f"converted; before the weights were shrunk the answers differed by {off:.1e}")


main(sys.argv[1], Path(sys.argv[2]))
