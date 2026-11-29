import sys
import tomllib
from pathlib import Path

import tomli_w

n = int(sys.argv[1])
if n < 1:
    raise SystemExit("search_n must be positive")
data = Path("data")
with (data / "matsuri_config.toml").open("rb") as f:
    base = tomllib.load(f)
assert (data / "distilled.toml").is_file()
assert base["decks"]["default"]["comp"] == [2, 1, 1, 0, 1]
assert "darc" in base["search"], "checkout lacks D-ARC"
for name, enabled in [("A0", False), ("A2", True)]:
    search = dict(base["search"])
    search.update(search_n=n, threads=1, train=True, advice=True, event=True,
                  pt_favor_rate=base["decks"]["default"]["trainer"]["pt_favor_rate"])
    search["darc"] = dict(base["search"]["darc"], enabled=enabled, alpha=0.15,
                          lambda_max=0.4, k=3.0, z0=0.5, delta=200.0,
                          mu=8.0, min_history=3)
    (data / f"darc-{name}.toml").write_text(
        tomli_w.dumps(dict(base, search=search)), encoding="utf-8")
