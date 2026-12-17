"""Saved results of runs whose inputs have not changed (card 6c2ab607, 2026-12-17).

A backtest repeated with the same settings on the same data gives the same result, yet every run used to compute
everything again in a fresh process: 31-34 s for Dynamic LCES #1 with every candle already saved (indicator library
import, coin list, candles, indicators). A run now first looks for the result of an identical earlier run.

"Identical" is everything a result depends on (``Run.key``):
- the request as sent, and today's local date (the settings' defaults read it);
- the newest closed candle of every timeframe the request uses (a newly closed candle is new data);
- the code: the content of rotation_lab, smithery and the indicator library, the numeric libraries' versions,
  the SMITHERY_/ROTATION_LAB_/thread/CUDA settings of the process;
- the data: the candle cache's data generation (``Cache.data_generation``), which triggers raise on every change
  to candles or rankings by any process.

A result is kept only when it was computed on complete data (``Run.keep``): no request failed, no ranking fell back
to another provider or a stale copy, no coin was skipped (``trouble``); no other process changed the data while it
ran; the newest candle had been closed for ``GRACE`` (a venue may still be publishing it: the loader asks for it
again, so must the next run); the cache is writable (never a frozen research set). Only an engine that names its
cache (``ROTATION_LAB_CACHE``, which the app always sets) uses it; ``ROTATION_LAB_RESULT_CACHE=0`` turns it off.
Files live beside the cache in ``results/``; older than two days or beyond the newest ``KEEP`` are deleted.

Only the standard library is imported here: a hit answers before pandas' heavier parts or the indicator library load.
"""

from __future__ import annotations

import datetime as dt
import gzip
import hashlib
import json
import os
import pickle
import sys
import threading
import time
from pathlib import Path
from typing import Any

GRACE = dt.timedelta(minutes=15)
KEEP = 100
MAX_AGE = dt.timedelta(days=2)
FORMAT = 1

_TF_SECONDS = {"1h": 3600, "4h": 4 * 3600, "12h": 12 * 3600, "1d": 86400}
_INTRADAY_CADENCES = {"1h", "4h", "12h"}
_LIBRARIES = ("numpy", "pandas", "torch", "numba", "numba-cuda", "scipy")
_ENV_PREFIXES = ("SMITHERY_", "ROTATION_LAB_", "QUANTSCRIPT_")
_ENV_NAMES = ("CUDA_VISIBLE_DEVICES", "OPENBLAS_NUM_THREADS", "OMP_NUM_THREADS", "MKL_NUM_THREADS")

_trouble = 0
_trouble_lock = threading.Lock()
_code: str | None = None


def utc_now() -> dt.datetime:
    return dt.datetime.now(dt.timezone.utc)


def trouble(_reason: str = "") -> None:
    """Note that a run of this process may have read incomplete data (a failed request, a fallback, a skipped
    coin): a run that saw this happen keeps no result."""
    global _trouble
    with _trouble_lock:
        _trouble += 1


def enabled() -> bool:
    """On in an engine that names its cache (the app always sets ROTATION_LAB_CACHE), unless turned off. A process
    on the package's default cache (tests, scripts) never saves results: its runs may stand on patched code."""
    return (bool(os.environ.get("ROTATION_LAB_CACHE", "").strip())
            and os.environ.get("ROTATION_LAB_RESULT_CACHE", "1").strip() != "0")


def timeframes(params: Any) -> set[str]:
    """Every candle timeframe a request reads: the cadence of each run config in it (fund members included),
    a Single Asset system's own timeframe, and always ``1d`` (rankings are daily)."""
    found = {"1d"}

    def walk(value: Any) -> None:
        if isinstance(value, dict):
            cadence = value.get("cadence")
            if isinstance(cadence, str):
                found.add(cadence if cadence in _INTRADAY_CADENCES else "1d")
            if value.get("mode") == "single_asset":
                single = value.get("singleAsset") or value.get("single_asset") or {}
                tf = str(single.get("timeframe", "1d")) if isinstance(single, dict) else "1d"
                found.add(tf if tf in _TF_SECONDS else "1d")
            for item in value.values():
                walk(item)
        elif isinstance(value, list):
            for item in value:
                walk(item)

    walk(params)
    return found


def closes(tfs: set[str], now: dt.datetime) -> dict[str, tuple[str, float]]:
    """Per timeframe: the open of its newest closed candle (UTC) and the seconds since that candle closed."""
    epoch = now.timestamp()
    out: dict[str, tuple[str, float]] = {}
    for tf in sorted(tfs):
        step = _TF_SECONDS[tf]
        closed_at = epoch // step * step
        out[tf] = (dt.datetime.fromtimestamp(closed_at - step, dt.timezone.utc).isoformat(), epoch - closed_at)
    return out


def _digest_tree(digest, root: Path, suffixes: tuple[str, ...]) -> None:
    if not root.is_dir():
        digest.update(f"missing:{root}".encode())
        return
    # Path, size and modification time of every file: an edit, a copy or a checkout changes one of them, and
    # reading the ~900 files instead took 1.9 s of a run that should answer at once.
    entries: list[str] = []

    def walk(folder: str, prefix: str) -> None:
        with os.scandir(folder) as it:
            for entry in it:
                if entry.is_dir(follow_symlinks=False):
                    if entry.name not in ("__pycache__", "tests"):
                        walk(entry.path, f"{prefix}{entry.name}/")
                elif entry.name.endswith(suffixes):
                    stat = entry.stat()
                    entries.append(f"{prefix}{entry.name}|{stat.st_size}|{stat.st_mtime_ns}\n")

    walk(str(root), "")
    for line in sorted(entries):
        digest.update(line.encode())


def code_fingerprint() -> str:
    """The engine's code, the indicator library and what computes with them (once per process)."""
    global _code
    if _code is None:
        from importlib import metadata

        from smithery.workspace import indicators_dir

        digest = hashlib.sha256()
        package = Path(__file__).resolve().parent
        _digest_tree(digest, package, (".py",))
        _digest_tree(digest, package.parent / "smithery", (".py",))
        _digest_tree(digest, indicators_dir(), (".py", ".json"))
        versions = {}
        for name in _LIBRARIES:
            try:
                versions[name] = metadata.version(name)
            except metadata.PackageNotFoundError:
                versions[name] = None
        env = {k: v for k, v in os.environ.items() if k.startswith(_ENV_PREFIXES) or k in _ENV_NAMES}
        digest.update(json.dumps({"python": sys.version, "libraries": versions, "env": env}, sort_keys=True).encode())
        _code = digest.hexdigest()
    return _code


class Run:
    """One request: its key parts taken before it runs (``saved``), its result kept after it (``keep``)."""

    def __init__(self, method: str, params: Any, *, cache=None) -> None:
        """``cache``: the candle cache, or a function giving it (called only when saved results are on, so a
        process that has them off never opens a cache because of them)."""
        self.method = method
        self.params = params
        self.cache = None
        self.started = utc_now()
        if not enabled():
            return
        try:
            from .data.cache import Cache, get_default_cache

            if cache is None:
                cache = get_default_cache
            if not isinstance(cache, Cache) and callable(cache):
                cache = cache()
            if cache.read_only:
                return
            self.generation = cache.data_generation()
            self.identity = cache.data_identity()
            if self.generation is None or not self.identity:
                return
            self.own = cache.data_changes
            self.trouble = _trouble
            self.closes = closes(timeframes(params), self.started)
            self.today = dt.date.today().isoformat()
            self.code = code_fingerprint()
            self.cache = cache
        except Exception:  # noqa: BLE001 - a run never fails because of its saved results
            self.cache = None

    def key(self, generation: int) -> str:
        doc = {
            "format": FORMAT,
            "method": self.method,
            "params": self.params,
            "today": self.today,
            "closed": {tf: opened for tf, (opened, _) in self.closes.items()},
            "code": self.code,
            "cache": str(Path(self.cache.path).resolve()),
            "identity": self.identity,
            "generation": generation,
        }
        return hashlib.sha256(json.dumps(doc, sort_keys=True, default=str).encode()).hexdigest()

    def folder(self) -> Path:
        return Path(self.cache.path).resolve().parent / "results"

    def _file(self, generation: int, binary: bool) -> Path:
        return self.folder() / f"{self.method}-{self.key(generation)}.{'pkl' if binary else 'json'}.gz"

    def saved(self, *, binary: bool = False) -> tuple[Any, str] | None:
        """The result of an identical earlier run and when it was computed, or None."""
        if self.cache is None:
            return None
        path = self._file(self.generation, binary)
        try:
            with gzip.open(path, "rb") as fh:
                doc = pickle.load(fh) if binary else json.loads(fh.read().decode("utf-8"))
            return doc["result"], doc["computed_at"]
        except FileNotFoundError:
            return None
        except Exception:  # noqa: BLE001 - an unreadable file is a miss; it is replaced by the next keep()
            return None

    def why_not(self) -> str | None:
        """Why a finished run's result must not be kept, or None."""
        if self.cache is None:
            return "off"
        if _trouble != self.trouble:
            return "a request failed or data was incomplete"
        generation = self.cache.data_generation()
        if generation is None or generation - self.generation != self.cache.data_changes - self.own:
            return "another process changed the data"
        now = utc_now()
        current = closes(set(self.closes), now)
        if any(current[tf][0] != opened for tf, (opened, _) in self.closes.items()):
            return "a candle closed during the run"
        if any(seconds < GRACE.total_seconds() for _, seconds in current.values()):
            return "the newest candle closed only moments ago"
        return None

    def keep(self, result: Any, *, binary: bool = False, default=None) -> bool:
        """Save a finished run's result for identical later runs; False when it may not be kept (``why_not``).
        A JSON result is saved as the wire writes it (``default`` turns dates into text)."""
        try:
            if self.why_not() is not None:
                return False
            generation = self.cache.data_generation()
            folder = self.folder()
            folder.mkdir(parents=True, exist_ok=True)
            path = self._file(generation, binary)
            doc = {"computed_at": self.started.isoformat(timespec="seconds"), "result": result}
            temp = path.with_name(f"{path.name}.{os.getpid()}.{threading.get_ident()}.tmp")
            with gzip.open(temp, "wb", compresslevel=3) as fh:
                if binary:
                    pickle.dump(doc, fh, protocol=pickle.HIGHEST_PROTOCOL)
                else:
                    fh.write(json.dumps(doc, allow_nan=False, default=default).encode("utf-8"))
            os.replace(temp, path)
            prune(folder)
            return True
        except Exception:  # noqa: BLE001 - a result that cannot be saved is simply computed again next time
            return False


def prune(folder: Path, now: float | None = None) -> None:
    """Delete saved results older than MAX_AGE and all but the newest KEEP."""
    now = time.time() if now is None else now
    files = []
    for path in folder.glob("*.gz"):
        try:
            files.append((path.stat().st_mtime, path))
        except OSError:
            continue
    files.sort(reverse=True)
    for i, (mtime, path) in enumerate(files):
        if i >= KEEP or now - mtime > MAX_AGE.total_seconds():
            try:
                path.unlink()
            except OSError:
                pass
    for temp in folder.glob("*.tmp"):
        try:
            if now - temp.stat().st_mtime > 3600:
                temp.unlink()
        except OSError:
            pass


def clear(cache_path: Path) -> int:
    """Delete every saved result beside ``cache_path``; how many."""
    folder = Path(cache_path).resolve().parent / "results"
    count = 0
    for path in folder.glob("*.gz"):
        try:
            path.unlink()
            count += 1
        except OSError:
            pass
    return count
