#!/usr/bin/env python3
"""Offline shadow replay for Amber's pressure policies (plan M7).

Replays identical anonymized traces against several projected budgets and
reports what the advisory shadow policy *would* recommend. It never signals
a daemon, suspends a session, or reads live state: input is a JSON trace
file (or stdin with ``-``) supplied by the caller.

Trace schema (all sizes in KiB, times in monotonic milliseconds)::

    {
      "current_budget_kb": 12582912,
      "total_ram_kb": 33554432,            # optional, for the 6 GiB reserve
      "history": {"3": 524288},            # slot -> measured KiB reduction
      "samples": [
        {"at_ms": 10000000, "current_kb": 11000000,
         "panes": [{"name": "a", "slot": 3, "memory_kb": 900000,
                    "anon_kb": 800000, "last_user_ms": 0,
                    "last_used_ms": 0, "foreground": false,
                    "viewed": false, "protected": false,
                    "manually_frozen": false, "is_agent": true,
                    "shell_fallback": false, "pending": false,
                    "reading_complete": true, "snapshot_ok": true,
                    "recording_valid": true, "agent_idle_verified": true,
                    "child_work_outstanding": false}]}
      ]
    }

At 80% of a budget the critical line is 0.8 * budget (12.8 GiB for a 16 GiB
budget, 9.6 GiB for 12 GiB). A trace cannot prove how much a counterfactual
park would save; every estimate is capped at the pane's anonymous bytes and
labelled low-confidence unless a measured history entry exists.
"""

import argparse
import json
import sys

SHADOW_MIN_IDLE_MS = 15 * 60 * 1000
INTERACTION_WINDOW_MS = 5 * 60 * 1000
KIB = 1024
MIB = 1024 * KIB
GIB = 1024 * MIB

# First failing reason wins, in this order, so block counts are stable.
BLOCK_REASONS = (
    "slot_zero",
    "not_agent",
    "shell_fallback",
    "foreground",
    "viewed",
    "protected",
    "manually_frozen",
    "pending",
    "incomplete_reading",
    "snapshot_failed",
    "recording_invalid",
    "unverified_idle",
    "child_work",
    "recent_activity",
    "zero_estimate",
)


def parse_size(text):
    """Parse ``123``, ``512MiB`` or ``16GiB`` (KiB out). Bare numbers are KiB."""
    text = text.strip()
    for suffix, factor in (("GiB", GIB), ("MiB", MIB), ("KiB", KIB)):
        if text.endswith(suffix):
            return int(text[: -len(suffix)]) * factor
    return int(text)


def exclusion_reason(pane, now_ms):
    """Return the first shadow-exclusion reason for a pane, or None."""
    if int(pane.get("slot", 0)) < 1:
        return "slot_zero"
    if not pane.get("is_agent", False):
        return "not_agent"
    if pane.get("shell_fallback", False):
        return "shell_fallback"
    if pane.get("foreground", False):
        return "foreground"
    if pane.get("viewed", False):
        return "viewed"
    if pane.get("protected", False):
        return "protected"
    if pane.get("manually_frozen", False):
        return "manually_frozen"
    if pane.get("pending", False):
        return "pending"
    if not pane.get("reading_complete", False):
        return "incomplete_reading"
    if not pane.get("snapshot_ok", False):
        return "snapshot_failed"
    if not pane.get("recording_valid", False):
        return "recording_invalid"
    if not pane.get("agent_idle_verified", False):
        return "unverified_idle"
    if pane.get("child_work_outstanding", False):
        return "child_work"
    recent = max(int(pane.get("last_user_ms", 0)), int(pane.get("last_used_ms", 0)))
    if now_ms - recent < SHADOW_MIN_IDLE_MS:
        return "recent_activity"
    return None


def estimate(pane, history):
    """Return (estimated_reclaimable_kb, confidence), capped at anon bytes."""
    cap = pane.get("anon_kb")
    if cap is None:
        cap = int(pane.get("memory_kb", 0))
    measured = history.get(str(pane.get("slot")))
    if measured is None:
        return int(cap), "low_estimate"
    return min(int(cap), int(measured)), "measured"


def recommend_sample(sample, budget_kb, history):
    """Smallest shadow set reaching the headroom under one projected budget."""
    now_ms = int(sample["at_ms"])
    if budget_kb <= 0:
        return [], 0
    needed_kb = max(0, int(sample["current_kb"]) - (budget_kb * 80) // 100)
    if needed_kb == 0:
        return [], 0
    ranked = []
    for pane in sample["panes"]:
        if exclusion_reason(pane, now_ms) is not None:
            continue
        amount, confidence = estimate(pane, history)
        if amount <= 0:
            continue
        idle_ms = now_ms - max(
            int(pane.get("last_user_ms", 0)), int(pane.get("last_used_ms", 0))
        )
        ranked.append(
            (-amount, -idle_ms, int(pane["slot"]), pane["name"], amount, confidence)
        )
    ranked.sort()
    recommendations = []
    projected_kb = 0
    for _neg_amount, _neg_idle, slot, name, amount, confidence in ranked:
        if projected_kb >= needed_kb:
            break
        projected_kb += amount
        recommendations.append(
            {
                "name": name,
                "slot": slot,
                "estimated_reclaimable_kb": amount,
                "confidence": confidence,
            }
        )
    return recommendations, needed_kb


def block_counts(sample):
    """Count excluded panes per reason for one sample (budget-independent)."""
    now_ms = int(sample["at_ms"])
    counts = {reason: 0 for reason in BLOCK_REASONS}
    for pane in sample["panes"]:
        reason = exclusion_reason(pane, now_ms)
        if reason is None:
            amount, _ = estimate(pane, {})
            if amount <= 0:
                reason = "zero_estimate"
        if reason is not None:
            counts[reason] += 1
    return counts


def interactions_within_5min(samples, sample_index, recommended_slots):
    """Approximate post-recommendation interaction from later samples.

    A recommended pane counts as interacted when a later sample inside the
    five-minute window shows newer user/output activity for its slot. This
    is a trace-observable proxy, not proof of causation.
    """
    if not recommended_slots:
        return 0
    start = samples[sample_index]
    start_ms = int(start["at_ms"])
    before = {
        int(p["slot"]): max(int(p.get("last_user_ms", 0)), int(p.get("last_used_ms", 0)))
        for p in start["panes"]
    }
    interacted = set()
    for later in samples[sample_index + 1 :]:
        if int(later["at_ms"]) - start_ms > INTERACTION_WINDOW_MS:
            break
        for pane in later["panes"]:
            slot = int(pane.get("slot", 0))
            if slot in recommended_slots:
                activity = max(
                    int(pane.get("last_user_ms", 0)), int(pane.get("last_used_ms", 0))
                )
                if activity > before.get(slot, 0):
                    interacted.add(slot)
    return len(interacted)


def validate_trace(trace):
    if not isinstance(trace, dict):
        raise ValueError("trace must be a JSON object")
    samples = trace.get("samples")
    if not isinstance(samples, list):
        raise ValueError("trace.samples must be a list")
    for index, sample in enumerate(samples):
        if not isinstance(sample, dict) or "at_ms" not in sample or "current_kb" not in sample:
            raise ValueError(f"sample {index} needs at_ms and current_kb")
        if not isinstance(sample.get("panes"), list):
            raise ValueError(f"sample {index}.panes must be a list")
        for pane in sample["panes"]:
            if not isinstance(pane, dict) or "name" not in pane or "slot" not in pane:
                raise ValueError(f"sample {index} pane needs name and slot")
    return samples


def replay(trace, budgets):
    """Replay a validated trace against (label, budget_kb) pairs."""
    samples = validate_trace(trace)
    history = trace.get("history") or {}
    aggregate_blocks = {reason: 0 for reason in BLOCK_REASONS}
    aggregate_interactions = 0
    low_estimate_recommendations = 0
    total_recommendations = 0
    report_samples = []
    for index, sample in enumerate(samples):
        for reason, count in block_counts(sample).items():
            aggregate_blocks[reason] += count
        per_budget = {}
        slots_by_budget = {}
        for label, budget_kb in budgets:
            recommendations, needed_kb = recommend_sample(sample, budget_kb, history)
            per_budget[label] = {
                "budget_kb": budget_kb,
                "needed_kb": needed_kb,
                "recommended_kb": sum(r["estimated_reclaimable_kb"] for r in recommendations),
                "recommendations": recommendations,
            }
            slots_by_budget[label] = {r["slot"] for r in recommendations}
            total_recommendations += len(recommendations)
            low_estimate_recommendations += sum(
                1 for r in recommendations if r["confidence"] == "low_estimate"
            )
        # Interaction is reported once, against the union of slot picks, so
        # budgets are not double-counted in the headline number.
        union_slots = set().union(*slots_by_budget.values()) if slots_by_budget else set()
        aggregate_interactions += interactions_within_5min(samples, index, union_slots)
        report_samples.append(
            {
                "at_ms": int(sample["at_ms"]),
                "current_kb": int(sample["current_kb"]),
                "budgets": per_budget,
            }
        )
    return {
        "budgets_kb": {label: budget for label, budget in budgets},
        "samples": report_samples,
        "aggregate": {
            "protection_blocks": aggregate_blocks,
            "interactions_within_5min": aggregate_interactions,
            "recommendations": total_recommendations,
            "low_confidence_recommendations": low_estimate_recommendations,
        },
        "notes": [
            "Shadow only: no session was signalled or suspended.",
            "A trace cannot prove how much a counterfactual park would save.",
            "Interaction within five minutes is a trace-observable proxy.",
        ],
    }


def resolve_budgets(trace, requested, reserve_kb, total_ram_kb):
    budgets = []
    for item in requested:
        if item == "current":
            current = trace.get("current_budget_kb")
            if not current:
                raise ValueError("--budgets current requires trace.current_budget_kb")
            budgets.append(("current", int(current)))
        elif item == "reserve":
            total = total_ram_kb or trace.get("total_ram_kb")
            if not total:
                raise ValueError("reserve budget requires --total-ram-kb or trace.total_ram_kb")
            budgets.append(("reserve", max(0, int(total) - reserve_kb)))
        else:
            budgets.append((item, parse_size(item)))
    return budgets


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("trace", help="trace JSON path, or - for stdin")
    parser.add_argument(
        "--budgets",
        default="current,16GiB,12GiB",
        help="comma list: current, reserve, or a size such as 16GiB (KiB if bare)",
    )
    parser.add_argument("--reserve-kib", type=int, default=6 * GIB)
    parser.add_argument("--total-ram-kib", type=int, default=0)
    parser.add_argument("--output", help="also write the JSON report here")
    args = parser.parse_args(argv)
    try:
        raw = sys.stdin.read() if args.trace == "-" else open(args.trace, encoding="utf-8").read()
        trace = json.loads(raw)
        budgets = resolve_budgets(
            trace,
            [part.strip() for part in args.budgets.split(",") if part.strip()],
            args.reserve_kib,
            args.total_ram_kib,
        )
        report = replay(trace, budgets)
    except (OSError, ValueError, KeyError, TypeError) as error:
        print(f"bench-pressure: {error}", file=sys.stderr)
        return 2
    text = json.dumps(report, indent=2)
    if args.output:
        try:
            with open(args.output, "w", encoding="utf-8") as handle:
                handle.write(text + "\n")
        except OSError as error:
            print(f"bench-pressure: {error}", file=sys.stderr)
            return 2
    print(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
