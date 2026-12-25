"""Check files of made-up tasks (written.md): python check_written.py FILE.json ..."""

import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
from build_data import written_problems  # noqa: E402

bad = 0
for name in sys.argv[1:]:
    try:
        data = json.loads(Path(name).read_text(encoding="utf-8"))
        problems = written_problems(data)
        steps = sum(len(t["steps"]) for t in data["tasks"])
        print(
            f"{name}: {len(data['screens'])} screens, {len(data['tasks'])} tasks, {steps} steps, {len(problems)} problems"
        )
    except (ValueError, KeyError, TypeError) as exc:
        problems = [f"{type(exc).__name__}: {exc}"]
    for p in problems[:20]:
        print("  ", p)
    bad += bool(problems)
sys.exit(1 if bad else 0)
