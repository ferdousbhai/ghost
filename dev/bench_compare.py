#!/usr/bin/env python3
"""Paired A/B regression verdict runner and evaluator (pure stdlib Python 3).

Ports the alternating paired-round regression algorithm from Pi Roam's
`bench/compare/{verdict.ts,report.ts,compare.ts}` and `bench/support/result.ts`:
- Alternating `base`/`head` paired rounds (default 5 full / 4 quick + up to 5 confirmation reruns).
- Paired deltas cancel shared machine load; flags regression only when the median paired move
  reaches its threshold the worse way AND at least `pairs - floor(pairs / 5)` rounds agree
  (e.g. 4/4, 4/5, 8/10).
- Fails hard (`over budget`, exit 1) when any head sample max exceeds `budget` regardless of base.
- Keeps `cold` rows separate (`decides=False`) so noisy cold starts never fail or stall a compare.
- Exit codes: 0 = clean, 1 = regression / over budget / incomplete / failed run, 2 = undecided.

Usage:
  dev/bench_compare.py --base-cmd '<cmd>' --head-cmd '<cmd>' [--name bench] [--rounds 5] [--quick] [--reruns 5] [--save out.jsonl]
  dev/bench_compare.py --input saved.jsonl
  dev/bench_compare.py --base-file base.jsonl --head-file head.jsonl [--name bench]
  dev/bench_compare.py --self-test
"""

from __future__ import annotations

import argparse
import dataclasses
import json
import math
import os
import shlex
import subprocess
import sys
import tempfile
import time
import unittest
from dataclasses import dataclass
from pathlib import Path
from typing import Any

UNITS = ("ms", "ns", "ops/s", "MiB", "bytes", "bytes/op", "count", "%", "score")

DEFAULT_THRESHOLDS: dict[str, dict[str, Any]] = {
    "ms": {"kind": "relative", "share": 0.1},
    "ns": {"kind": "relative", "share": 0.1},
    "ops/s": {"kind": "relative", "share": 0.1},
    "MiB": {"kind": "absolute", "amount": 0.5},
    "bytes": {"kind": "relative", "share": 0.1},
    "bytes/op": {"kind": "absolute", "amount": 8.0},
    "count": {"kind": "absolute", "amount": 0.0},
    "%": {"kind": "absolute", "amount": 1.0},
    "score": {"kind": "absolute", "amount": 0.01},
}

DEFAULT_BETTER: dict[str, str] = {
    "ms": "lower",
    "ns": "lower",
    "ops/s": "higher",
    "MiB": "lower",
    "bytes": "lower",
    "bytes/op": "lower",
    "count": "lower",
    "%": "higher",
    "score": "higher",
}

ROUNDS_FULL = 5
ROUNDS_QUICK = 4
DEFAULT_RERUNS = 5
DEFAULT_TIMEOUT_SECS = 20 * 60
REACH_TOLERANCE = 1e-9


@dataclass(frozen=True)
class Threshold:
    kind: str  # "relative" | "absolute"
    value: float  # share for relative, amount for absolute

    def to_dict(self) -> dict[str, Any]:
        if self.kind == "relative":
            return {"kind": "relative", "share": self.value}
        return {"kind": "absolute", "amount": self.value}


@dataclass(frozen=True)
class Metric:
    name: str
    unit: str
    better: str  # "lower" | "higher"
    median: float
    min: float
    max: float
    n: int
    threshold: Threshold
    cold: float | None = None
    budget: float | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "name": self.name,
            "unit": self.unit,
            "better": self.better,
            "median": self.median,
            "min": self.min,
            "max": self.max,
            "n": self.n,
            "threshold": self.threshold.to_dict(),
        }
        if self.cold is not None:
            out["cold"] = self.cold
        if self.budget is not None:
            out["budget"] = self.budget
        return out


@dataclass(frozen=True)
class BenchResult:
    bench: str
    metrics: tuple[Metric, ...]
    load_start: tuple[float, float, float] | None = None
    load_end: tuple[float, float, float] | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "format": 1,
            "bench": self.bench,
            "metrics": [m.to_dict() for m in self.metrics],
        }
        if self.load_start is not None and self.load_end is not None:
            out["load"] = {"start": list(self.load_start), "end": list(self.load_end)}
        return out


@dataclass(frozen=True)
class Round:
    base: BenchResult | None = None
    head: BenchResult | None = None


@dataclass(frozen=True)
class Spread:
    median: float
    min: float
    max: float
    rounds: int


@dataclass(frozen=True)
class Change:
    kind: str  # "relative" | "absolute"
    median: float
    worse: int
    better: int
    pairs: int


@dataclass(frozen=True)
class Verdict:
    kind: str
    budget: float | None = None
    base_missing: tuple[int, ...] = ()
    head_missing: tuple[int, ...] = ()


@dataclass(frozen=True)
class Row:
    bench: str
    metric: str
    unit: str
    decides: bool
    verdict: Verdict
    base: Spread | None = None
    head: Spread | None = None
    change: Change | None = None


@dataclass(frozen=True)
class Outcome:
    code: int  # 0 | 1 | 2
    lines: tuple[str, ...]


def is_finite_number(value: Any) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool) and math.isfinite(float(value))


def summary(values: list[float]) -> tuple[float, float, float, int]:
    """Upper-middle median, min, max, and count (matches Pi Roam `result.ts::summary`)."""
    if not values:
        raise ValueError("summary requires at least one value")
    ordered = sorted(values)
    return (ordered[len(ordered) // 2], ordered[0], ordered[-1], len(ordered))


def middle(values: list[float]) -> float:
    """Mean of the two middle values for an even count so verdicts stay direction-symmetric."""
    ordered = sorted(values)
    half = len(ordered) // 2
    if len(ordered) % 2 == 1:
        return ordered[half]
    return (ordered[half - 1] + ordered[half]) / 2.0


def agreeing(pairs: int) -> int:
    """Required agreeing worse rounds: all but 1 in 5 (4/4, 4/5, 8/10)."""
    return pairs - (pairs // 5)


def parse_threshold(raw: Any, unit: str) -> Threshold:
    if raw is None:
        raw = DEFAULT_THRESHOLDS.get(unit, {"kind": "relative", "share": 0.1})
    if not isinstance(raw, dict):
        raise ValueError("threshold must be an object")
    kind = raw.get("kind")
    if kind == "relative":
        val = raw.get("share")
    elif kind == "absolute":
        val = raw.get("amount")
    else:
        raise ValueError(f"unknown threshold kind {kind!r}")
    if not is_finite_number(val):
        raise ValueError("threshold value is not a finite number")
    return Threshold(kind=kind, value=float(val))


def parse_metric(raw: Any) -> Metric:
    if not isinstance(raw, dict) or not isinstance(raw.get("name"), str) or not raw["name"]:
        raise ValueError("a metric has no name")
    name = raw["name"]
    unit = raw.get("unit")
    if not isinstance(unit, str) or unit not in UNITS:
        raise ValueError(f"{name}: unknown unit {unit!r}")
    better = raw.get("better", DEFAULT_BETTER.get(unit))
    if better not in ("lower", "higher"):
        raise ValueError(f"{name}: unknown direction {better!r}")

    if "samples" in raw and raw["samples"] is not None:
        samples = raw["samples"]
        if not isinstance(samples, list) or not samples or not all(is_finite_number(x) for x in samples):
            raise ValueError(f"{name}: samples must be a non-empty list of finite numbers")
        med, mn, mx, n = summary([float(x) for x in samples])
    elif "value" in raw and "median" not in raw:
        if not is_finite_number(raw["value"]):
            raise ValueError(f"{name}: value is not a finite number")
        v = float(raw["value"])
        med, mn, mx, n = v, v, v, 1
    else:
        for field in ("median", "min", "max", "n"):
            if not is_finite_number(raw.get(field)):
                raise ValueError(f"{name}: {field} is not a finite number")
        med = float(raw["median"])
        mn = float(raw["min"])
        mx = float(raw["max"])
        n_raw = raw["n"]
        if isinstance(n_raw, float) and not n_raw.is_integer():
            raise ValueError(f"{name}: n must be a whole number")
        n = int(n_raw)
        if n < 1:
            raise ValueError(f"{name}: n must be >= 1")

    cold = raw.get("cold")
    if cold is not None:
        if not is_finite_number(cold):
            raise ValueError(f"{name}: cold is not a finite number")
        cold = float(cold)
    budget = raw.get("budget")
    if budget is not None:
        if not is_finite_number(budget):
            raise ValueError(f"{name}: budget is not a finite number")
        budget = float(budget)
    threshold = parse_threshold(raw.get("threshold"), unit)
    return Metric(
        name=name,
        unit=unit,
        better=better,
        median=med,
        min=mn,
        max=mx,
        n=n,
        threshold=threshold,
        cold=cold,
        budget=budget,
    )


def parse_load(raw: Any) -> tuple[tuple[float, float, float] | None, tuple[float, float, float] | None]:
    if raw is None:
        return (None, None)
    if not isinstance(raw, dict):
        raise ValueError("load must be an object")
    parsed: list[tuple[float, float, float]] = []
    for key in ("start", "end"):
        arr = raw.get(key)
        if not isinstance(arr, list) or len(arr) != 3 or not all(is_finite_number(v) for v in arr):
            raise ValueError(f"load.{key} must be 3 finite numbers")
        parsed.append((float(arr[0]), float(arr[1]), float(arr[2])))
    return (parsed[0], parsed[1])


def parse_result_obj(obj: Any, default_bench: str = "bench") -> BenchResult:
    if not isinstance(obj, dict):
        raise ValueError("not the result format")
    if "format" in obj and obj["format"] != 1:
        raise ValueError(f"unsupported result format {obj['format']!r}")
    metrics_raw = obj.get("metrics")
    if not isinstance(metrics_raw, list):
        raise ValueError("result has no metrics list")
    load_start, load_end = parse_load(obj.get("load"))
    seen: set[tuple[str, str]] = set()
    metrics: list[Metric] = []
    for item in metrics_raw:
        metric = parse_metric(item)
        key = (metric.name, metric.unit)
        if key in seen:
            raise ValueError(f"{metric.name} ({metric.unit}) recorded twice")
        seen.add(key)
        metrics.append(metric)
    bench = obj.get("bench") if isinstance(obj.get("bench"), str) and obj.get("bench") else default_bench
    return BenchResult(bench=bench, metrics=tuple(metrics), load_start=load_start, load_end=load_end)


def parse_result_text(text: str, default_bench: str = "bench") -> BenchResult:
    try:
        parsed = json.loads(text)
    except json.JSONDecodeError as exc:
        raise ValueError(f"not JSON: {exc}") from exc
    return parse_result_obj(parsed, default_bench=default_bench)


def _index_of(result: BenchResult | None) -> dict[tuple[str, str], Metric]:
    if result is None:
        return {}
    return {(m.name, m.unit): m for m in result.metrics}


def _spread(values: list[float]) -> Spread:
    med, mn, mx, n = summary(values)
    return Spread(median=med, min=mn, max=mx, rounds=n)


def _paired(pairs: list[tuple[float, float]], declared: Metric) -> Change:
    moves: list[float] = []
    for base_val, head_val in pairs:
        if declared.threshold.kind == "absolute":
            moves.append(head_val - base_val)
        elif base_val == 0.0:
            if head_val == 0.0:
                moves.append(0.0)
            else:
                moves.append(math.inf if head_val > 0.0 else -math.inf)
        else:
            moves.append(head_val / base_val - 1.0)
    sign = 1.0 if declared.better == "lower" else -1.0
    return Change(
        kind=declared.threshold.kind,
        median=middle(moves),
        worse=sum(1 for m in moves if sign * m > 0.0),
        better=sum(1 for m in moves if sign * m < 0.0),
        pairs=len(moves),
    )


def _judge(change: Change, declared: Metric) -> Verdict:
    limit = declared.threshold.value
    worse = change.median if declared.better == "lower" else -change.median

    def reaches(by: float) -> bool:
        return by > 0.0 and by >= limit - REACH_TOLERANCE

    if reaches(worse):
        return Verdict("regressed") if change.worse >= agreeing(change.pairs) else Verdict("inconclusive")
    if reaches(-worse):
        return Verdict("improved") if change.better >= agreeing(change.pairs) else Verdict("noisy")
    return Verdict("unchanged")


def _judge_values(values: list[tuple[float | None, float | None]], declared: Metric) -> tuple[Change | None, Verdict]:
    if all(h is None for _, h in values):
        return (None, Verdict("gone"))
    pairs = [(b, h) for b, h in values if b is not None and h is not None]
    if not pairs:
        return (None, Verdict("new"))
    change = _paired(pairs, declared)
    return (change, _judge(change, declared))


def _missing_rounds(side: list[tuple[bool, Metric | None]]) -> tuple[int, ...]:
    if not any(metric is not None for _, metric in side):
        return ()
    return tuple(i + 1 for i, (ran, metric) in enumerate(side) if ran and metric is None)


def _deciding_row(
    bench: str,
    declared: Metric,
    rounds: list[tuple[tuple[bool, Metric | None], tuple[bool, Metric | None]]],
) -> Row:
    values = [
        (b_m.median if b_m is not None else None, h_m.median if h_m is not None else None)
        for (_, b_m), (_, h_m) in rounds
    ]
    bases = [b for b, _ in values if b is not None]
    heads = [h for _, h in values if h is not None]
    base_spread = _spread(bases) if bases else None
    head_spread = _spread(heads) if heads else None

    head_metrics = [h_m for _, (_, h_m) in rounds if h_m is not None]
    if declared.budget is not None and head_metrics:
        worst = max(m.max for m in head_metrics)
        if worst > declared.budget:
            return Row(
                bench=bench,
                metric=declared.name,
                unit=declared.unit,
                decides=True,
                base=base_spread,
                head=head_spread,
                verdict=Verdict("over budget", budget=declared.budget),
            )

    base_missing = _missing_rounds([b for b, _ in rounds])
    head_missing = _missing_rounds([h for _, h in rounds])
    if base_missing or head_missing:
        return Row(
            bench=bench,
            metric=declared.name,
            unit=declared.unit,
            decides=True,
            base=base_spread,
            head=head_spread,
            verdict=Verdict("incomplete", base_missing=base_missing, head_missing=head_missing),
        )

    change, verdict = _judge_values(values, declared)
    return Row(
        bench=bench,
        metric=declared.name,
        unit=declared.unit,
        decides=True,
        base=base_spread,
        head=head_spread,
        change=change,
        verdict=verdict,
    )


def compare_bench(bench: str, rounds: list[Round]) -> list[Row]:
    indexed = [(_index_of(r.base), _index_of(r.head)) for r in rounds]
    declared: dict[tuple[str, str], Metric] = {}
    for side_idx in (1, 0):  # head first, then base-only
        for pair in indexed:
            for key, metric in pair[side_idx].items():
                if key not in declared:
                    declared[key] = metric

    rows: list[Row] = []
    for key, metric in declared.items():
        metric_rounds = [
            ((r.base is not None, indexed[i][0].get(key)), (r.head is not None, indexed[i][1].get(key)))
            for i, r in enumerate(rounds)
        ]
        rows.append(_deciding_row(bench, metric, metric_rounds))
        colds = [
            (b_m.cold if b_m is not None else None, h_m.cold if h_m is not None else None)
            for (_, b_m), (_, h_m) in metric_rounds
        ]
        if any(b is not None or h is not None for b, h in colds):
            bases = [b for b, _ in colds if b is not None]
            heads = [h for _, h in colds if h is not None]
            change, verdict = _judge_values(colds, metric)
            rows.append(
                Row(
                    bench=bench,
                    metric=f"{metric.name}, cold",
                    unit=metric.unit,
                    decides=False,
                    base=_spread(bases) if bases else None,
                    head=_spread(heads) if heads else None,
                    change=change,
                    verdict=verdict,
                )
            )
    return rows


def row_fails(row: Row) -> bool:
    return row.decides and row.verdict.kind in ("regressed", "over budget", "incomplete")


def row_undecided(row: Row) -> bool:
    return row.decides and row.verdict.kind in ("inconclusive", "gone")


def _unit_text(unit: str) -> str:
    return "" if unit == "count" else f" {unit}"


def _format_number(value: float) -> str:
    if not math.isfinite(value):
        if math.isinf(value):
            return "Infinity" if value > 0 else "-Infinity"
        return "NaN"
    if value.is_integer() or abs(value) >= 100.0:
        return f"{value:.0f}"
    # Three significant digits matching JS `Number.prototype.toPrecision(3)` without scientific notation for common ranges.
    return f"{value:.3g}"


def _signed(value: float, digits: int | None = None) -> str:
    text = _format_number(value) if digits is None else f"{value:.{digits}f}"
    return f"+{text}" if value > 0 else text


def _detail_of(verdict: Verdict, unit: str) -> str:
    if verdict.kind == "over budget" and verdict.budget is not None:
        return f" ({_format_number(verdict.budget)}{_unit_text(unit)})"
    if verdict.kind == "incomplete":
        sides = []
        if verdict.base_missing:
            sides.append(f"base: no value in rounds {', '.join(map(str, verdict.base_missing))}")
        if verdict.head_missing:
            sides.append(f"head: no value in rounds {', '.join(map(str, verdict.head_missing))}")
        return f" ({'; '.join(sides)})"
    return ""


def _verdict_text(row: Row) -> str:
    if row.verdict.kind == "noisy":
        return "better, rounds disagree"
    return f"{row.verdict.kind}{_detail_of(row.verdict, row.unit)}"


def _format_verdict(row: Row) -> str:
    if row.verdict.kind in ("regressed", "over budget", "incomplete", "inconclusive", "gone"):
        return f"**{row.verdict.kind.upper()}**{_detail_of(row.verdict, row.unit)}"
    return _verdict_text(row)


def _format_spread(value: Spread, unit: str) -> str:
    rng = "" if value.rounds == 1 else f" ({_format_number(value.min)} to {_format_number(value.max)})"
    return f"{_format_number(value.median)}{_unit_text(unit)}{rng}"


def _format_change(change: Change, unit: str) -> str:
    if change.kind == "relative":
        shown = f"{_signed(change.median * 100.0, 1)} %"
    else:
        shown = f"{_signed(change.median)}{_unit_text(unit)}"
    return f"{shown}, {change.worse} of {change.pairs} worse"


def format_rows(rows: list[Row]) -> str:
    lines = [
        "| bench | metric | base | head | change (paired) | verdict |",
        "| --- | --- | --- | --- | --- | --- |",
    ]
    for row in rows:
        base = "" if row.base is None else _format_spread(row.base, row.unit)
        head = "" if row.head is None else _format_spread(row.head, row.unit)
        change = "" if row.change is None else _format_change(row.change, row.unit)
        verdict = _format_verdict(row) if row.decides else f"{_verdict_text(row)} (cold: does not decide)"
        lines.append(f"| {row.bench} | {row.metric} | {base} | {head} | {change} | {verdict} |")
    return "\n".join(lines)


def outcome_of(rows: list[Row], failed_runs: list[str]) -> Outcome:
    failed = [row for row in rows if row_fails(row)]
    open_rows = [row for row in rows if row_undecided(row)]
    compared = any(row.decides and row.change is not None for row in rows)
    lines: list[str] = []
    lines.extend(f"FAILED: {run}" for run in failed_runs)
    lines.extend(f"{row.verdict.kind.upper()}: {row.bench} | {row.metric}{_detail_of(row.verdict, row.unit)}" for row in failed)
    lines.extend(f"INCONCLUSIVE: {row.bench} | {row.metric} ({row.verdict.kind})" for row in open_rows)
    if not compared:
        lines.append("INCONCLUSIVE: no metric was compared against the base")
    lines.append(f"{len(failed)} of {len(rows)} metrics failed, {len(open_rows)} undecided, {len(failed_runs)} runs failed")
    code = 1 if (failed or failed_runs) else (2 if (open_rows or not compared) else 0)
    return Outcome(code=code, lines=tuple(lines))


def _load_json_or_jsonl(path: Path) -> list[Any]:
    text = path.read_text(encoding="utf-8").strip()
    if not text:
        return []
    try:
        parsed = json.loads(text)
    except json.JSONDecodeError:
        items = []
        for lineno, line in enumerate(text.splitlines(), 1):
            stripped = line.strip()
            if not stripped:
                continue
            try:
                items.append(json.loads(stripped))
            except json.JSONDecodeError as exc:
                raise ValueError(f"{path}:{lineno}: invalid JSON: {exc}") from exc
        return items
    return parsed if isinstance(parsed, list) else [parsed]


def load_saved_rounds(path: Path, default_bench: str = "bench") -> dict[str, list[Round]]:
    records = _load_json_or_jsonl(path)
    benches: dict[str, list[Round]] = {}
    if len(records) == 1 and isinstance(records[0], dict):
        root = records[0]
        if isinstance(root.get("benches"), dict):
            for name, raw_rounds in root["benches"].items():
                if not isinstance(raw_rounds, list):
                    raise ValueError(f"benches.{name} must be a list of rounds")
                benches[str(name)] = [
                    Round(
                        base=parse_result_obj(r["base"], str(name)) if r.get("base") is not None else None,
                        head=parse_result_obj(r["head"], str(name)) if r.get("head") is not None else None,
                    )
                    for r in raw_rounds
                ]
            return benches
        if isinstance(root.get("rounds"), list):
            name = str(root.get("bench") or default_bench)
            benches[name] = [
                Round(
                    base=parse_result_obj(r["base"], name) if r.get("base") is not None else None,
                    head=parse_result_obj(r["head"], name) if r.get("head") is not None else None,
                )
                for r in root["rounds"]
            ]
            return benches

    for rec in records:
        if not isinstance(rec, dict):
            raise ValueError("each saved round entry must be a JSON object")
        if "base" in rec or "head" in rec:
            base_obj = rec.get("base")
            head_obj = rec.get("head")
            bench = str(
                rec.get("bench")
                or (head_obj.get("bench") if isinstance(head_obj, dict) else None)
                or (base_obj.get("bench") if isinstance(base_obj, dict) else None)
                or default_bench
            )
            base_res = parse_result_obj(base_obj, bench) if base_obj is not None else None
            head_res = parse_result_obj(head_obj, bench) if head_obj is not None else None
            benches.setdefault(bench, []).append(Round(base=base_res, head=head_res))
        else:
            raise ValueError("saved round object must contain 'base' and/or 'head'")
    return benches


def load_side_files(base_path: Path, head_path: Path, default_bench: str = "bench") -> dict[str, list[Round]]:
    base_items = [parse_result_obj(obj, default_bench) for obj in _load_json_or_jsonl(base_path)]
    head_items = [parse_result_obj(obj, default_bench) for obj in _load_json_or_jsonl(head_path)]
    by_bench_base: dict[str, list[BenchResult]] = {}
    by_bench_head: dict[str, list[BenchResult]] = {}
    for item in base_items:
        by_bench_base.setdefault(item.bench, []).append(item)
    for item in head_items:
        by_bench_head.setdefault(item.bench, []).append(item)
    names = list(dict.fromkeys([*by_bench_head.keys(), *by_bench_base.keys()]))
    benches: dict[str, list[Round]] = {}
    for name in names:
        bs = by_bench_base.get(name, [])
        hs = by_bench_head.get(name, [])
        count = max(len(bs), len(hs))
        benches[name] = [
            Round(base=bs[i] if i < len(bs) else None, head=hs[i] if i < len(hs) else None) for i in range(count)
        ]
    return benches


def run_side_cmd(
    cmd: str,
    *,
    bench: str,
    side: str,
    round_num: int,
    quick: bool,
    timeout_secs: int,
) -> tuple[BenchResult | None, str | None, float]:
    started = time.monotonic()
    with tempfile.TemporaryDirectory(prefix=f"ghost-bench-{side}-") as tmp:
        result_file = Path(tmp) / "result.json"
        env = os.environ.copy()
        env["TMPDIR"] = tmp
        env["BENCH_SIDE"] = side
        env["BENCH_ROUND"] = str(round_num)
        env["BENCH_QUICK"] = "1" if quick else "0"
        env["BENCH_JSON"] = str(result_file)
        try:
            proc = subprocess.run(
                cmd,
                shell=True,
                env=env,
                capture_output=True,
                text=True,
                timeout=timeout_secs,
            )
        except subprocess.TimeoutExpired:
            return (None, f"timed out after {timeout_secs} s", time.monotonic() - started)
        elapsed = time.monotonic() - started
        if proc.returncode != 0:
            tail = (proc.stderr or proc.stdout).strip().splitlines()[-10:]
            msg = f"exit {proc.returncode}" + (f": {' | '.join(tail)}" if tail else "")
            return (None, msg, elapsed)
        if result_file.exists():
            raw_text = result_file.read_text(encoding="utf-8")
        else:
            raw_text = proc.stdout.strip()
        if not raw_text:
            return (None, "command produced no JSON metrics", elapsed)
        try:
            parsed = parse_result_text(raw_text, default_bench=bench)
        except ValueError as exc:
            return (None, f"invalid results: {exc}", elapsed)
        return (parsed, None, elapsed)


def run_live_compare(
    base_cmd: str,
    head_cmd: str,
    *,
    bench: str,
    planned_rounds: int,
    reruns: int,
    quick: bool,
    timeout_secs: int,
    quiet: bool = False,
) -> tuple[list[Round], list[Row], list[str]]:
    rounds: list[Round] = []
    failures: list[str] = []
    failed = False

    def execute_round(round_idx: int, label: str) -> None:
        nonlocal failed
        if failed:
            return
        order = [("base", base_cmd), ("head", head_cmd)] if round_idx % 2 == 0 else [("head", head_cmd), ("base", base_cmd)]
        pair: dict[str, BenchResult | None] = {"base": None, "head": None}
        notes: list[str] = []
        for side, cmd in order:
            res, err, secs = run_side_cmd(
                cmd,
                bench=bench,
                side=side,
                round_num=round_idx + 1,
                quick=quick,
                timeout_secs=timeout_secs,
            )
            notes.append(f"{side} {secs:.1f} s" + (" (failed)" if err else ""))
            if err is not None:
                failure = f"{bench} ({side}, round {round_idx + 1}): {err}"
                failures.append(failure)
                failed = True
                break
            pair[side] = res
        rounds.append(Round(base=pair["base"], head=pair["head"]))
        if not quiet:
            load1 = os.getloadavg()[0] if hasattr(os, "getloadavg") else 0.0
            print(f"round {label} {bench}: {', '.join(notes)} (load {load1:.1f})", file=sys.stderr)

    for r in range(planned_rounds):
        execute_round(r, f"{r + 1}/{planned_rounds}")
        if failed:
            break

    rows = [] if failed else compare_bench(bench, rounds)
    confirming = False
    for extra in range(reruns):
        if failed:
            break
        if any(row.decides and row.verdict.kind == "regressed" for row in rows):
            confirming = True
        inconclusive = any(row.decides and row.verdict.kind == "inconclusive" for row in rows)
        if not confirming and not inconclusive:
            break
        execute_round(planned_rounds + extra, f"{planned_rounds + extra + 1} (rerun {extra + 1}/{reruns})")
        rows = [] if failed else compare_bench(bench, rounds)

    return (rounds, rows, failures)


def save_rounds_jsonl(path: Path, bench: str, rounds: list[Round]) -> None:
    with path.open("w", encoding="utf-8") as fh:
        for r in rounds:
            entry = {
                "bench": bench,
                "base": r.base.to_dict() if r.base is not None else None,
                "head": r.head.to_dict() if r.head is not None else None,
            }
            fh.write(json.dumps(entry) + "\n")


def _row_to_json(row: Row) -> dict[str, Any]:
    out: dict[str, Any] = {
        "bench": row.bench,
        "metric": row.metric,
        "unit": row.unit,
        "decides": row.decides,
        "verdict": {k: v for k, v in dataclasses.asdict(row.verdict).items() if v not in (None, ())},
    }
    if row.base is not None:
        out["base"] = dataclasses.asdict(row.base)
    if row.head is not None:
        out["head"] = dataclasses.asdict(row.head)
    if row.change is not None:
        out["change"] = dataclasses.asdict(row.change)
    return out


class BenchCompareSelfTest(unittest.TestCase):
    @staticmethod
    def _res(
        bench: str,
        name: str,
        val: float,
        *,
        unit: str = "ms",
        better: str = "lower",
        max_val: float | None = None,
        cold: float | None = None,
        budget: float | None = None,
        threshold: Threshold | None = None,
    ) -> BenchResult:
        th = threshold or parse_threshold(None, unit)
        m = Metric(
            name=name,
            unit=unit,
            better=better,
            median=val,
            min=val,
            max=val if max_val is None else max_val,
            n=10,
            threshold=th,
            cold=cold,
            budget=budget,
        )
        return BenchResult(bench=bench, metrics=(m,))

    def test_agreeing_rule(self) -> None:
        self.assertEqual([agreeing(n) for n in (1, 2, 3, 4, 5, 6, 9, 10, 15)], [1, 2, 3, 4, 4, 5, 8, 8, 12])

    def test_clean_unchanged_and_improved_exit_zero(self) -> None:
        # Shared machine load shifts both sides up in round 3, but paired deltas stay ~+2% (< 10%).
        pairs = [(100.0, 102.0), (105.0, 106.0), (180.0, 184.0), (98.0, 99.0), (101.0, 102.0)]
        rounds = [Round(self._res("lat", "turn", b), self._res("lat", "turn", h)) for b, h in pairs]
        rows = compare_bench("lat", rounds)
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0].verdict.kind, "unchanged")
        self.assertEqual(outcome_of(rows, []).code, 0)

        # Clear improvement (-20% in 5/5 rounds).
        imp_rounds = [Round(self._res("lat", "turn", 100.0), self._res("lat", "turn", 80.0)) for _ in range(5)]
        imp_rows = compare_bench("lat", imp_rounds)
        self.assertEqual(imp_rows[0].verdict.kind, "improved")
        self.assertEqual(outcome_of(imp_rows, []).code, 0)

        # Better median but rounds disagree -> "noisy", still clean exit 0.
        noisy_pairs = [(100.0, 60.0), (100.0, 65.0), (100.0, 80.0), (100.0, 105.0), (100.0, 104.0)]
        noisy_rows = compare_bench("lat", [Round(self._res("lat", "turn", b), self._res("lat", "turn", h)) for b, h in noisy_pairs])
        self.assertEqual(noisy_rows[0].verdict.kind, "noisy")
        self.assertEqual(outcome_of(noisy_rows, []).code, 0)

    def test_regression_relative_absolute_higher_is_better_and_float_boundary(self) -> None:
        # Exact +10% float boundary (`3.3 / 3.0 - 1.0 == 0.09999999999999987`), 4 of 5 worse -> regressed (exit 1).
        pairs = [(3.0, 3.3), (3.0, 3.3), (3.0, 3.3), (3.0, 3.3), (3.0, 2.9)]
        rows = compare_bench("lat", [Round(self._res("lat", "step", b), self._res("lat", "step", h)) for b, h in pairs])
        self.assertEqual(rows[0].verdict.kind, "regressed")
        self.assertEqual(outcome_of(rows, []).code, 1)

        # Absolute MiB threshold (+0.5 MiB) across 4/4 rounds -> regressed.
        mem_rounds = [Round(self._res("mem", "rss", 20.0, unit="MiB"), self._res("mem", "rss", 20.6, unit="MiB")) for _ in range(4)]
        mem_rows = compare_bench("mem", mem_rounds)
        self.assertEqual(mem_rows[0].verdict.kind, "regressed")
        self.assertEqual(outcome_of(mem_rows, []).code, 1)

        # Higher-is-better throughput drop (-15% in 4/5 rounds) -> regressed.
        tps_pairs = [(100.0, 85.0), (100.0, 84.0), (100.0, 85.0), (100.0, 86.0), (100.0, 101.0)]
        tps_rows = compare_bench(
            "tps",
            [Round(self._res("tps", "tok", b, unit="ops/s", better="higher"), self._res("tps", "tok", h, unit="ops/s", better="higher")) for b, h in tps_pairs],
        )
        self.assertEqual(tps_rows[0].verdict.kind, "regressed")
        self.assertEqual(outcome_of(tps_rows, []).code, 1)

        # Zero base: 0 -> 0 unchanged; 0 -> positive regressed.
        z0 = compare_bench("z", [Round(self._res("z", "t", 0.0), self._res("z", "t", 0.0)) for _ in range(4)])
        self.assertEqual(z0[0].verdict.kind, "unchanged")
        z1 = compare_bench("z", [Round(self._res("z", "t", 0.0), self._res("z", "t", 1.0)) for _ in range(4)])
        self.assertEqual(z1[0].verdict.kind, "regressed")

    def test_disagreement_gone_and_no_compared_metrics_exit_two(self) -> None:
        # Median delta is +15% (worse), but only 3 of 5 rounds are worse (< agreeing(5)=4) -> inconclusive (exit 2).
        pairs = [(100.0, 120.0), (100.0, 118.0), (100.0, 115.0), (100.0, 99.0), (100.0, 98.0)]
        rows = compare_bench("lat", [Round(self._res("lat", "turn", b), self._res("lat", "turn", h)) for b, h in pairs])
        self.assertEqual(rows[0].verdict.kind, "inconclusive")
        self.assertEqual(outcome_of(rows, []).code, 2)

        # Gone metric (present only in base) -> undecided (exit 2).
        gone_rows = compare_bench("lat", [Round(self._res("lat", "old", 10.0), BenchResult("lat", ())) for _ in range(4)])
        self.assertEqual(gone_rows[0].verdict.kind, "gone")
        self.assertEqual(outcome_of(gone_rows, []).code, 2)

        # Only new metrics (nothing compared against base) -> exit 2.
        new_rows = compare_bench("lat", [Round(BenchResult("lat", ()), self._res("lat", "fresh", 10.0)) for _ in range(4)])
        self.assertEqual(new_rows[0].verdict.kind, "new")
        self.assertEqual(outcome_of(new_rows, []).code, 2)

    def test_budget_breach_and_incomplete_fail_hard(self) -> None:
        # Head median improved (40 vs 50), yet one round's max is 56 > 55 budget -> over budget (exit 1).
        rounds = [
            Round(self._res("mem", "rss", 50.0, unit="MiB", budget=55.0), self._res("mem", "rss", 40.0, unit="MiB", max_val=42.0, budget=55.0)),
            Round(self._res("mem", "rss", 50.0, unit="MiB", budget=55.0), self._res("mem", "rss", 40.0, unit="MiB", max_val=56.0, budget=55.0)),
            Round(self._res("mem", "rss", 50.0, unit="MiB", budget=55.0), self._res("mem", "rss", 40.0, unit="MiB", max_val=41.0, budget=55.0)),
            Round(self._res("mem", "rss", 50.0, unit="MiB", budget=55.0), self._res("mem", "rss", 40.0, unit="MiB", max_val=40.0, budget=55.0)),
        ]
        rows = compare_bench("mem", rounds)
        self.assertEqual(rows[0].verdict.kind, "over budget")
        self.assertEqual(rows[0].verdict.budget, 55.0)
        self.assertEqual(outcome_of(rows, []).code, 1)

        # Exact equality with budget (55.0 <= 55.0) passes.
        ok_rounds = [
            Round(self._res("mem", "rss", 50.0, unit="MiB", budget=55.0), self._res("mem", "rss", 50.0, unit="MiB", max_val=55.0, budget=55.0))
            for _ in range(4)
        ]
        ok_rows = compare_bench("mem", ok_rounds)
        self.assertEqual(ok_rows[0].verdict.kind, "unchanged")
        self.assertEqual(outcome_of(ok_rows, []).code, 0)

        # Missing metric in round 2 on head -> incomplete (exit 1).
        inc_rounds = [
            Round(self._res("m", "x", 10.0), self._res("m", "x", 10.0)),
            Round(self._res("m", "x", 10.0), BenchResult("m", ())),
            Round(self._res("m", "x", 10.0), self._res("m", "x", 10.0)),
        ]
        inc_rows = compare_bench("m", inc_rounds)
        self.assertEqual(inc_rows[0].verdict.kind, "incomplete")
        self.assertEqual(inc_rows[0].verdict.head_missing, (2,))
        self.assertEqual(outcome_of(inc_rows, []).code, 1)

    def test_cold_row_is_separate_and_non_deciding(self) -> None:
        # Warm median is unchanged, cold regressed +50% in all 5 rounds -> cold row reports regressed,
        # decides=False, and overall outcome stays exit 0.
        rounds = [
            Round(self._res("boot", "ready", 100.0, cold=200.0), self._res("boot", "ready", 101.0, cold=300.0))
            for _ in range(5)
        ]
        rows = compare_bench("boot", rounds)
        self.assertEqual(len(rows), 2)
        self.assertTrue(rows[0].decides)
        self.assertEqual(rows[0].verdict.kind, "unchanged")
        self.assertFalse(rows[1].decides)
        self.assertEqual(rows[1].metric, "ready, cold")
        self.assertEqual(rows[1].verdict.kind, "regressed")
        self.assertEqual(outcome_of(rows, []).code, 0)
        table = format_rows(rows)
        self.assertIn("(cold: does not decide)", table)

    def test_live_alternating_runner_confirmation_reruns_and_saved_files(self) -> None:
        with tempfile.TemporaryDirectory(prefix="ghost-bench-selftest-") as tmp:
            tmp_dir = Path(tmp)
            log = tmp_dir / "order.log"
            helper = tmp_dir / "emit.py"
            helper.write_text(
                "import json, os, sys\n"
                "log_path, base_val, mode = sys.argv[1], float(sys.argv[2]), sys.argv[3]\n"
                "with open(log_path, 'a', encoding='utf-8') as f:\n"
                "    f.write(f\"{os.environ['BENCH_ROUND']}:{os.environ['BENCH_SIDE']}\\n\")\n"
                "payload = {'format': 1, 'bench': 'demo', 'metrics': [{'name': 'lat', 'unit': 'ms', 'samples': [base_val, base_val + 1.0, base_val]}]}\n"
                "if mode == 'file':\n"
                "    with open(os.environ['BENCH_JSON'], 'w', encoding='utf-8') as f:\n"
                "        json.dump(payload, f)\n"
                "else:\n"
                "    print(json.dumps(payload))\n",
                encoding="utf-8",
            )
            py = shlex.quote(sys.executable)
            hp = shlex.quote(str(helper))
            lp = shlex.quote(str(log))
            base_cmd = f"{py} {hp} {lp} 100 stdout"
            head_cmd = f"{py} {hp} {lp} 125 file"
            rounds, rows, failures = run_live_compare(
                base_cmd,
                head_cmd,
                bench="demo",
                planned_rounds=4,
                reruns=2,
                quick=True,
                timeout_secs=30,
                quiet=True,
            )
            self.assertEqual(failures, [])
            # 4 planned + 2 confirmation reruns = 6 rounds total; alternating base/head vs head/base each round.
            self.assertEqual(len(rounds), 6)
            self.assertEqual(rows[0].verdict.kind, "regressed")
            self.assertEqual(outcome_of(rows, failures).code, 1)
            order = log.read_text(encoding="utf-8").splitlines()
            self.assertEqual(
                order[:6],
                ["1:base", "1:head", "2:head", "2:base", "3:base", "3:head"],
            )

            # Save and reload JSONL round-trip.
            saved = Path(tmp) / "rounds.jsonl"
            save_rounds_jsonl(saved, "demo", rounds)
            reloaded = load_saved_rounds(saved)
            self.assertEqual(len(reloaded["demo"]), 6)
            self.assertEqual(compare_bench("demo", reloaded["demo"])[0].verdict.kind, "regressed")

            # Reload from separate base/head JSONL files.
            base_file = Path(tmp) / "base.jsonl"
            head_file = Path(tmp) / "head.jsonl"
            base_file.write_text("\n".join(json.dumps(r.base.to_dict()) for r in rounds if r.base) + "\n", encoding="utf-8")
            head_file.write_text("\n".join(json.dumps(r.head.to_dict()) for r in rounds if r.head) + "\n", encoding="utf-8")
            from_sides = load_side_files(base_file, head_file)
            self.assertEqual(compare_bench("demo", from_sides["demo"])[0].verdict.kind, "regressed")

    def test_cli_main_exit_codes_and_json_output(self) -> None:
        with tempfile.TemporaryDirectory(prefix="ghost-bench-cli-") as tmp:
            tmp_dir = Path(tmp)
            clean_file = tmp_dir / "clean.jsonl"
            clean_rounds = [Round(self._res("lat", "t", 100.0), self._res("lat", "t", 101.0)) for _ in range(4)]
            save_rounds_jsonl(clean_file, "lat", clean_rounds)
            inc_file = tmp_dir / "inc.jsonl"
            inc_pairs = [(100.0, 120.0), (100.0, 118.0), (100.0, 115.0), (100.0, 99.0), (100.0, 98.0)]
            save_rounds_jsonl(inc_file, "lat", [Round(self._res("lat", "t", b), self._res("lat", "t", h)) for b, h in inc_pairs])
            reg_file = tmp_dir / "reg.jsonl"
            save_rounds_jsonl(reg_file, "lat", [Round(self._res("lat", "t", 100.0), self._res("lat", "t", 125.0)) for _ in range(4)])

            # Suppress stdout from main() during self-test while verifying exit codes 0, 2, 1.
            import contextlib
            import io

            for path, expected in ((clean_file, 0), (inc_file, 2), (reg_file, 1)):
                buf = io.StringIO()
                with contextlib.redirect_stdout(buf):
                    code = main(["--input", str(path), "--json"])
                self.assertEqual(code, expected)
                parsed = json.loads(buf.getvalue())
                self.assertEqual(parsed["code"], expected)

    def test_validation_rejects_bad_results(self) -> None:
        with self.assertRaises(ValueError):
            parse_result_obj({"format": 1, "metrics": [{"name": "a", "unit": "ms", "value": True}]})
        with self.assertRaises(ValueError):
            parse_result_obj({"format": 1, "metrics": [{"name": "a", "unit": "ms", "value": float("nan")}]})
        with self.assertRaises(ValueError):
            parse_result_obj(
                {
                    "format": 1,
                    "metrics": [
                        {"name": "a", "unit": "ms", "value": 1.0},
                        {"name": "a", "unit": "ms", "value": 2.0},
                    ],
                }
            )


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Paired A/B benchmark regression verdict tool.")
    parser.add_argument("saved", nargs="?", type=Path, help="Optional saved paired-rounds JSON/JSONL file")
    parser.add_argument("--base-cmd", help="Shell command for base side outputting JSON metrics (stdout or $BENCH_JSON)")
    parser.add_argument("--head-cmd", help="Shell command for head side outputting JSON metrics (stdout or $BENCH_JSON)")
    parser.add_argument("--input", "--rounds-file", dest="rounds_file", type=Path, help="Evaluate saved paired rounds from a JSON or JSONL file")
    parser.add_argument("--base-file", type=Path, help="Evaluate saved base runs from a JSON or JSONL file")
    parser.add_argument("--head-file", type=Path, help="Evaluate saved head runs from a JSON or JSONL file")
    parser.add_argument("--name", default="bench", help="Benchmark name for live runs or unlabeled inputs (default: bench)")
    parser.add_argument("--rounds", dest="round_count", type=int, help=f"Planned paired rounds (default: {ROUNDS_FULL}, or {ROUNDS_QUICK} with --quick)")
    parser.add_argument("--quick", action="store_true", help=f"Quick mode ({ROUNDS_QUICK} planned rounds, BENCH_QUICK=1)")
    parser.add_argument("--reruns", type=int, default=DEFAULT_RERUNS, help=f"Max confirmation reruns (default: {DEFAULT_RERUNS})")
    parser.add_argument("--timeout", type=int, default=DEFAULT_TIMEOUT_SECS, help=f"Per-run timeout in seconds (default: {DEFAULT_TIMEOUT_SECS})")
    parser.add_argument("--save", type=Path, help="Save live captured paired rounds to a JSONL file")
    parser.add_argument("--json", action="store_true", help="Emit structured JSON summary to stdout")
    parser.add_argument("--self-test", action="store_true", help="Run built-in unit tests and exit")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(BenchCompareSelfTest)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if result.wasSuccessful() else 1

    rows: list[Row] = []
    failures: list[str] = []
    saved_input = args.rounds_file or args.saved

    try:
        if args.base_cmd or args.head_cmd:
            if not (args.base_cmd and args.head_cmd):
                print("bench_compare: provide both --base-cmd and --head-cmd", file=sys.stderr)
                return 2
            planned = args.round_count if args.round_count is not None else (ROUNDS_QUICK if args.quick else ROUNDS_FULL)
            if planned < 1:
                print("bench_compare: --rounds must be >= 1", file=sys.stderr)
                return 2
            if args.reruns < 0:
                print("bench_compare: --reruns must be >= 0", file=sys.stderr)
                return 2
            rounds, rows, failures = run_live_compare(
                args.base_cmd,
                args.head_cmd,
                bench=args.name,
                planned_rounds=planned,
                reruns=args.reruns,
                quick=args.quick,
                timeout_secs=args.timeout,
            )
            if args.save is not None:
                save_rounds_jsonl(args.save, args.name, rounds)
        elif saved_input is not None:
            benches = load_saved_rounds(saved_input, default_bench=args.name)
            for name, bench_rounds in benches.items():
                rows.extend(compare_bench(name, bench_rounds))
        elif args.base_file is not None or args.head_file is not None:
            if not (args.base_file and args.head_file):
                print("bench_compare: provide both --base-file and --head-file", file=sys.stderr)
                return 2
            benches = load_side_files(args.base_file, args.head_file, default_bench=args.name)
            for name, bench_rounds in benches.items():
                rows.extend(compare_bench(name, bench_rounds))
        else:
            print("bench_compare: specify --base-cmd/--head-cmd, --input, --base-file/--head-file, or --self-test", file=sys.stderr)
            return 2
    except (OSError, ValueError) as exc:
        print(f"bench_compare: {exc}", file=sys.stderr)
        return 1

    outcome = outcome_of(rows, failures)
    if args.json:
        payload = {
            "code": outcome.code,
            "lines": list(outcome.lines),
            "rows": [_row_to_json(row) for row in rows],
            "failedRuns": failures,
        }
        print(json.dumps(payload, indent=2))
    else:
        if rows:
            print(format_rows(rows))
            print()
        for line in outcome.lines:
            print(line)
    return outcome.code


if __name__ == "__main__":
    raise SystemExit(main())
