"""Benchmark 回归：跑通每个任务的 solver，并用内置 DABench 列签名评分器对 gold 判分。

评分口径直接复用 `data_agent.assets.run_compare_to_gt.compare_csv`（列签名匹配，
忽略列名与行序，数值按 Decimal 2 位 ROUND_HALF_UP 归一），不另立标准。

判定：每个任务的 score 必须为 1.0。任务在临时目录里跑，避免把 prediction.csv
与 _schema_shown.flag 写回仓库。
"""

from __future__ import annotations

import shutil
import subprocess
import sys
from pathlib import Path

import pytest

from data_agent.assets.run_compare_to_gt import compare_csv

BENCH_DIR = Path(__file__).resolve().parents[1] / "benchmark"
TASKS_DIR = BENCH_DIR / "tasks"
GOLD_DIR = BENCH_DIR / "gold"

TASK_DIRS = sorted(p.parent for p in TASKS_DIR.glob("*/task.json"))


def test_benchmark_tasks_discovered() -> None:
    """任务集不能为空：空集会静默通过，等于没有门禁。"""
    assert TASK_DIRS, f"no benchmark tasks found under {TASKS_DIR}"


@pytest.mark.parametrize("task_dir", TASK_DIRS, ids=[p.name for p in TASK_DIRS])
def test_task_solver_matches_gold(task_dir: Path, tmp_path: Path) -> None:
    work = tmp_path / task_dir.name
    shutil.copytree(task_dir, work)

    proc = subprocess.run(
        [sys.executable, "workdir/solver.py"],
        cwd=work,
        capture_output=True,
        text=True,
        timeout=180,
    )
    assert proc.returncode == 0, (
        f"{task_dir.name}: solver 退出码 {proc.returncode}\n"
        f"--- stdout ---\n{proc.stdout[-2000:]}\n--- stderr ---\n{proc.stderr[-2000:]}"
    )

    pred = work / "workdir" / "prediction.csv"
    assert pred.exists(), (
        f"{task_dir.name}: 未生成 prediction.csv\n--- stdout ---\n{proc.stdout[-2000:]}"
    )

    gold = GOLD_DIR / f"{task_dir.name}.csv"
    assert gold.exists(), f"{task_dir.name}: 缺少 gold {gold}"

    result = compare_csv(gold, pred)
    assert result["score"] == 1.0, (
        f"{task_dir.name}: score={result['score']} "
        f"matched={result['matched_cols']} extra={result['extra_cols']} "
        f"pred={result['pred_cols']} gold={result['gold_cols']}"
    )
