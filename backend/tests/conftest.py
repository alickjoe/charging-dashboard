import os
import sys
import tempfile
from pathlib import Path

# Isolated SQLite DB + Fernet key; must be set before app modules import.
_tmp = tempfile.mkdtemp(prefix="adq-tests-")
os.environ.setdefault("DATA_DIR", _tmp)
os.environ.setdefault("AIDBQUERY_KEY_FILE", str(Path(_tmp) / "secret.key"))

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
