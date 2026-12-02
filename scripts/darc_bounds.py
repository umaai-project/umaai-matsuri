import json
import sys
from collections import defaultdict
from pathlib import Path

import numpy as np
import search_check as sc

NAMES = ("P50", "Mean", "P90", "P95", "P99")
LIMITS = {"P50": -100, "Mean": -100, "P95": 100, "P99": 0}


def load(path, seed0, pairs):
    decks = sc.ga.load_decks(Path("benchmark/decks/speed_build.csv"))
    umas = sc.allowed_umas(list(map(int, sc.DEFAULT_UMAS.split(","))), list(decks))
    period = len(umas) * 2 * len(sc.ga.SIRES)
    if not period or pairs < period or pairs % period:
        raise ValueError("正式块必须包含完整且均衡的场景周期")
    by_seed = {}
    for r in sc.read_rows(path):
        i = r["seed"] - seed0
        if not 0 <= i < pairs or r["check"] != "speed" or r["arm"] not in sc.ARMS:
            raise ValueError(f"外来行: {r}")
        scene = sc.scene_of(i, umas, ["main", "shadow"])
        if (r["uma"], r["deck"], r["sire"]) != (scene.uma, scene.deck, scene.sire):
            raise ValueError(f"场景错配: {r}")
        key = (i, r["arm"])
        if key in by_seed:
            raise ValueError(f"重复: {key}")
        by_seed[key] = r["score"]
    if len(by_seed) != 2 * pairs:
        raise ValueError(f"未完成: {len(by_seed)}/{2*pairs} 行；续跑，不能判定")
    strata = defaultdict(list)
    for i in range(pairs):
        strata[i % period].append([by_seed[i, arm] for arm in sc.ARMS])
    return [np.asarray(v, dtype=float) for v in strata.values()]


def delta(x):
    q = np.percentile(x, [50, 90, 95, 99], axis=0, method="linear")
    d = q[:, 1] - q[:, 0]
    return np.insert(d, 1, (x[:, 1] - x[:, 0]).mean())


def report(groups, b=50_000):
    rng = np.random.default_rng(42)
    observed = delta(np.concatenate(groups))
    boot = np.empty((b, len(NAMES)))
    for i in range(b):
        boot[i] = delta(np.concatenate([g[rng.integers(len(g), size=len(g))] for g in groups]))
    lower = dict(zip(NAMES, np.percentile(boot, 5, axis=0).tolist()))
    gates = {k: lower[k] > v for k, v in LIMITS.items()}
    return {"pairs": sum(map(len, groups)), "strata": len(groups), "bootstrap": b,
            "bootstrap_seed": 42, "delta": dict(zip(NAMES, observed.tolist())),
            "lower05": lower, "gates": gates, "all_four": all(gates.values())}


if __name__ == "__main__":
    path, seed, pairs = sys.argv[1:]
    print(json.dumps(report(load(Path(path), int(seed), int(pairs))), indent=2))
