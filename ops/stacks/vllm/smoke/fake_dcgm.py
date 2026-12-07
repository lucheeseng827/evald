"""A stand-in for NVIDIA's dcgm-exporter in the stack's smoke test, where there is no GPU: a
/metrics on :9400 with two GPUs' utilisation series, under dcgm-exporter 4.9.0's names and labels
(etc/default-counters.csv at 4.9.0). The collector's filter keeps them, and `evald latency
--server-state` reads the graphics engine's busy share."""
import random
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

GPUS = [
    ("0", "GPU-8d6f1c52-3a0e-4b7d-9c21-5e4f6a7b8c90", "00000000:18:00.0"),
    ("1", "GPU-1f2e3d4c-5b6a-4978-8695-a4b3c2d1e0f9", "00000000:2A:00.0"),
]
FIELDS = [
    ("DCGM_FI_DEV_GPU_UTIL_RATIO", "GPU utilization as a ratio."),
    ("DCGM_FI_DEV_MEMORY_UTIL_RATIO", "Memory utilization as a ratio."),
    ("DCGM_FI_PROF_GR_ENGINE_UTIL_RATIO", "Ratio of time the graphics engine is active."),
    ("DCGM_FI_PROF_TENSOR_UTIL_RATIO", "Ratio of cycles the tensor (HMMA) pipe is active."),
    ("DCGM_FI_PROF_DRAM_UTIL_RATIO", "Ratio of cycles the device memory interface is active."),
]


def exposition():
    lines = []
    for name, help_text in FIELDS:
        lines += [f"# HELP {name} {help_text}", f"# TYPE {name} gauge"]
        for gpu, uuid, bus in GPUS:
            labels = (f'gpu="{gpu}",UUID="{uuid}",pci_bus_id="{bus}",device="nvidia{gpu}",'
                      f'modelName="NVIDIA H100 80GB HBM3",Hostname="smoke-gpu-node"')
            lines.append(f"{name}{{{labels}}} {random.uniform(0.2, 0.9):.4f}")
    return "\n".join(lines) + "\n"


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_GET(self):
        body = exposition().encode() if self.path == "/metrics" else b"{}"
        self.send_response(200 if self.path in ("/metrics", "/health") else 404)
        self.send_header("content-type", "text/plain; version=0.0.4")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


ThreadingHTTPServer(("0.0.0.0", 9400), H).serve_forever()
