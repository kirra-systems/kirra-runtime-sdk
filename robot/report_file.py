"""Atomically replace a local dashboard report."""
import json
import os
from pathlib import Path
import tempfile


def publish(path, report):
    with tempfile.NamedTemporaryFile(mode="w", dir=path.parent, delete=False) as f:
        try:
            json.dump(report, f, allow_nan=False)
            f.flush()
            os.chmod(f.name, 0o640)
            os.replace(f.name, path)
        finally:
            Path(f.name).unlink(missing_ok=True)
