"""Freeze and score paired Native runs (ADR 0203).

This offline tool has no provider client. Supply the independent oracle and
complete Usage Record export for each Root Task, including descendants. Keep
the manifest digest outside the results directory before running either arm.
"""
import argparse
from collections import Counter, defaultdict
from fractions import Fraction
import hashlib
import json
import math
from pathlib import Path
import random
import re
import statistics

from fixed_task_evaluation import (HIT_BASIS_POINTS, PREVIOUS_INPUT_BASIS_POINTS, prefix_metrics, pre_dispatch,
                                   previous_input_pair, settled_attempts, settled_cache_evidence, validate_previous_inputs)

WORKLOADS = ("ocr", "long_coding", "short_coding", "research", "multi_agent",
             "exposure", "recovery", "goal")
ARMS = ("control", "candidate")
CRITICAL = ("authorization", "data_loss", "missing_page", "false_completion")
OBSERVATIONS = ("first", "continuation", "cross_run", "resumption")
SIZES = {"small": 5, "medium": 3, "book": 1, "books37": 1}
PROTOCOL = "adr0203-v1"
BOOTSTRAPS = 10000
MIN_CLUSTERS = 20


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def digest(value):
    data = json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"), allow_nan=False)
    return hashlib.sha256(data.encode()).hexdigest()


def integer(n, minimum=0):
    return type(n) is int and minimum <= n


def signature(value, size=64):
    return isinstance(value, str) and re.fullmatch("[0-9a-f]{%d}" % size, value)


def scorer_hash():
    files = [Path(__file__), Path(__file__).with_name("fixed_task_evaluation.py")]
    return digest([hashlib.sha256(p.read_bytes()).hexdigest() for p in files])


def freeze(plan, pilot=None):
    """One shared configuration, one inventory and balanced pair order per repeat."""
    require(plan["stage"] in ("pilot", "confirmation"), "unknown stage")
    require(all(signature(plan[arm], 40) for arm in ARMS) and plan["control"] != plan["candidate"],
            "pin two Git revisions")
    require(all(signature(plan[key]) for key in ("configuration_sha256", "environment_sha256")),
            "pin configuration and environment")
    require(all(integer(plan[key], 1) for key in ("budget_nanocredits", "concurrency", "seed")),
            "invalid campaign limits")
    require(isinstance(plan["exclusions"], dict) and all(plan["exclusions"].values()), "give exclusion reasons")
    roles = plan.get("ocr_roles", {})
    require(isinstance(roles, dict) and all(isinstance(agent, str) and agent.strip()
            and role in ("ocr", "orchestration") for agent, role in roles.items()), "invalid OCR role")
    routes = plan["routes"]
    require({"luna", "deepseek"} <= {r["family"] for r in routes.values()}, "missing initial model family")
    require({"automatic", "explicit"} <= {r["mode"] for r in routes.values()}, "missing cache mode")
    for name, route in routes.items():
        require(route["mode"] in ("automatic", "explicit", "unsupported") and route["adapter"]
                and route["model_version"] and route["model_id"], "unversioned route")
        require(isinstance(route.get("upstream_model"), str) and route["upstream_model"].strip()
                and "requested_route" in route and (route["requested_route"] is None
                or isinstance(route["requested_route"], str) and route["requested_route"].strip()),
                "pin the dispatch identity, including an explicit null for automatic routing")
        companions = route.get("companions", [])
        require(isinstance(companions, list) and all(r in routes and r != name for r in companions),
                "undeclared companion route")
        require(set(route["prices"]) == {"read", "write", "input", "output"}
                and all(integer(p) for p in route["prices"].values()), "freeze prices in nanocredits per token")
    tasks = plan["tasks"]
    require(set(WORKLOADS) == {t["workload"] for t in tasks.values()}, "incomplete workload mix")
    require({"small", "book", "books37"} <= {t["size"] for t in tasks.values() if t["workload"] == "ocr"},
            "stage OCR pages before a book and the collection")
    if plan["stage"] == "confirmation":
        require(pilot and pilot["stage"] == "pilot" and pilot["protocol"] == PROTOCOL
                and plan["pilot_sha256"] == digest(pilot) and plan.get("sample_rationale"),
                "confirmation needs pilot evidence and a fixed sample size rationale")
        require(pilot["design"] == design(plan), "configuration changed after pilot")
    else:
        require(pilot is None, "a pilot cannot reuse results")
    schedule, strata, sources = [], {}, {}
    rng = random.Random(plan["seed"])
    for task_id, task in sorted(tasks.items(), key=lambda kv: (list(SIZES).index(kv[1]["size"]), kv[0])):
        size, repeats = task["size"], task["repeats"]
        require(integer(repeats, SIZES[size]) and (size != "books37" or repeats == 1),
                "invalid repetition count")
        require(task["unit"] and task["stratum"] and signature(task["input_sha256"])
                and signature(task["oracle_sha256"]), "missing independent unit, stratum, input or oracle")
        require(size not in ("book", "books37") or task["workload"] == "ocr", "unexpected book case")
        require(strata.setdefault(task["unit"], task["stratum"]) == task["stratum"],
                "an independent unit cannot be split across strata")
        require(sources.setdefault(task["input_sha256"], task["unit"]) == task["unit"],
                "identical inputs cannot count as independent units")
        if pilot and size != "books37":
            require(task["unit"] not in pilot["units"] and task["input_sha256"] not in pilot["inputs"],
                    "pilot units cannot be scored again for confirmation")
        for route in sorted(routes):
            start = rng.randrange(2)
            for repeat in range(1, repeats + 1):
                for arm in (ARMS if (start + repeat) % 2 else ARMS[::-1]):
                    schedule.append(dict(task=task_id, route=route, repeat=repeat, arm=arm))
    return dict(protocol=PROTOCOL, plan=plan, schedule=schedule, scorer_sha256=scorer_hash())


def design(plan):
    return digest(dict({k: plan[k] for k in (*ARMS, "routes", "configuration_sha256",
                                            "environment_sha256", "concurrency")},
                       ocr_roles=plan.get("ocr_roles", {})))


def distance(expected, actual):
    """Myers bit-vector Levenshtein distance over Unicode code points."""
    if not expected:
        return len(actual)
    masks = defaultdict(int)
    for i, char in enumerate(expected):
        masks[char] |= 1 << i
    score = len(expected)
    top = 1 << (score - 1)
    pos, neg = ~0, 0
    for char in actual:
        eq = masks.get(char, 0)
        x = eq | neg
        same = (((eq & pos) + pos) ^ pos) | eq
        up = neg | ~(same | pos)
        down = pos & same
        score += bool(up & top) - bool(down & top)
        up = (up << 1) | 1
        pos = (down << 1) | ~(x | up)
        neg = up & x
    return score


def ocr(reference, delivered):
    for entries in (reference, delivered):
        require(isinstance(entries, list)
                and all(isinstance(p, dict) and isinstance(p.get("page"), str) and p["page"].strip()
                        and isinstance(p.get("text"), str) for p in entries),
                "each OCR page needs an immutable identity and a transcription string")
    pages = [p["page"] for p in reference]
    require(pages and len(set(pages)) == len(pages), "expected unique ordered page identities")
    verified = pages == [p["page"] for p in delivered]
    chars = sum(len(p["text"]) for p in reference)
    require(chars > 0, "empty OCR ground truth")
    errors = sum(distance(r["text"], d["text"]) for r, d in zip(reference, delivered)) if verified else None
    return dict(characters=chars, edits=errors, pages_verified=verified)


def validate_rows(frozen, rows, fingerprint):
    require(digest(frozen) == fingerprint and frozen["protocol"] == PROTOCOL, "manifest digest mismatch")
    require(frozen["scorer_sha256"] == scorer_hash(), "frozen scorer changed")
    require(len(rows) == len(frozen["schedule"]), "missing or extra scheduled results")
    units, attempts = set(), set()
    denominators = {}
    plan = frozen["plan"]
    for job, row in zip(frozen["schedule"], rows):
        require(row["job"] == job and row["fingerprint"] == fingerprint, "result has no matching scheduled slot")
        case = plan["tasks"][job["task"]]
        route = plan["routes"][job["route"]]
        require(row["entry_point"] == "native" and row["revision"] == plan[job["arm"]]
                and row["input_sha256"] == case["input_sha256"], "wrong entry point, revision or input")
        require(isinstance(row["runs"], dict) and row["root"] and row["root"] in row["runs"]
                and all(isinstance(k, str) and k and isinstance(v, str) and v for k, v in row["runs"].items())
                and units.isdisjoint(row["runs"]), "missing or reused Run")
        units.update(row["runs"])
        records = settled_attempts(row["records"])
        ids = [r["attempt_id"] for r in records]
        require(all(isinstance(i, str) and i for i in ids) and sorted(ids) == sorted(row["attempts"])
                and attempts.isdisjoint(ids), "attempt inventory mismatch")
        require(ids or (row.get("no_dispatch") and not row["quality"]["verified"]),
                "missing Usage Record inventory")
        attempts.update(ids)
        # The Memory operation journal supplies provenance for calls made
        # outside a Stint. Source Runs are evidence, never extra charge rows.
        sources = row.get("memory_sources", {})
        require(isinstance(sources, dict)
                and set(sources) == {r["attempt_id"] for r in records if r["run_id"] is None},
                "missing or unrelated Memory source inventory")
        for owners in sources.values():
            require(isinstance(owners, list) and owners and all(isinstance(r, str) and r in row["runs"]
                                                               for r in owners)
                    and len(owners) == len(set(owners)), "ambiguous Memory provenance")
        root_dispatched = False
        for record in records:
            require((record["run_id"] in row["runs"] or record["run_id"] is None and record["purpose"] == "auxiliary")
                    and record["purpose"] in ("main", "summary", "auxiliary"),
                    "invalid attribution")
            actual = record.get("route", job["route"])
            require(actual == job["route"] or actual in route.get("companions", []), "undeclared companion model")
            model = plan["routes"][actual]
            require((record["model_id"], record["model_version"]) == (model["model_id"], model["model_version"]),
                    "model drift")
            # Both fields come from the Usage Record at dispatch. An upstream
            # response may use another alias or omit its identity entirely.
            require(all(k in record and record[k] == model[k] for k in ("upstream_model", "requested_route")),
                    "dispatch identity differs from the frozen route")
            require(record["outcome"] in ("completed", "rejected", "dispatched", "unknown"), "unknown outcome")
            for key in ("input_tokens", "output_tokens", "cache_read_tokens", "cache_write_tokens",
                        "reasoning_tokens", "cost_nanocredits"):
                require(record.get(key) is None or integer(record[key]), "invalid usage")
            if pre_dispatch(record):
                require(not any(record.get(k) for k in ("cost_nanocredits", "output_tokens", "cache_write_tokens",
                                                        "reasoning_tokens")), "billed pre-dispatch rejection")
                continue
            if actual == job["route"] and record["run_id"] == row["root"] and record["purpose"] == "main":
                root_dispatched = True
            require(record["observation"] in OBSERVATIONS, "unknown observation type")
            reused = (record.get("cache_diagnostic") or {}).get("reused_tokens")
            require(reused is None or integer(reused) and reused <= (record.get("cache_read_tokens") or 0),
                    "attribution exceeds observed reads")
            if record["observation"] == "cross_run":
                require(integer(record.get("cross_run_tokens"), 1)
                        and record["cross_run_tokens"] <= (record.get("cache_read_tokens") or 0),
                        "require observed cross-Run read count")
        q = row["quality"]
        require(q["oracle_sha256"] == case["oracle_sha256"] and set(q["critical"]) == set(CRITICAL)
                and all(type(v) is bool for v in [q["completed"], q["verified"], q["retrieved"], *q["critical"].values()]),
                "missing independent judgment or safety check")
        require(not q["verified"] or q["completed"] and q["retrieved"], "unverified delivery")
        validate_previous_inputs(records)
        require(not q["verified"] or root_dispatched, "missing primary route for verified Root Task")
        require(integer(q["checks"], 1) and integer(q["correct"]) and q["checks"] >= q["correct"],
                "invalid structural score")
        if case["workload"] == "ocr":
            require(type(q["pages_verified"]) is bool and integer(q["characters"], 1)
                    and (integer(q["edits"]) or not q["pages_verified"] and q["edits"] is None),
                    "missing OCR check")
            require(q["pages_verified"] or not q["verified"], "missing required pages")
        expected = (q["checks"], q.get("characters"))
        require(denominators.setdefault(job["task"], expected) == expected, "changed oracle denominator")
        for key in ("elapsed_ms", "provider_ms", "local_us", "shadow_us", "storage_bytes"):
            require(row[key] is None or integer(row[key]), "invalid measurement")
        yield dict(row, case=case, routes=plan["routes"], records=records, ocr_roles=plan.get("ocr_roles", {}))


def metric_groups(entries, key, expected=(), reducer=prefix_metrics):
    by_key = defaultdict(list)
    for name in expected:
        by_key[name] = []
    for entry in entries:
        by_key[key(entry)].append(entry[0])
    return {name: reducer(group) for name, group in sorted(by_key.items())}


def complete_sum(items):
    values = list(items)
    return sum(values) if values and None not in values else None


def reuse_limits(records):
    """Separate the loss forced by shorter inputs from the unexplained remainder."""
    dispatched = [r for r in records if not pre_dispatch(r)]
    pairs = [previous_input_pair(r, settled_cache_evidence(r)) for r in dispatched]
    previous = complete_sum(size for _, size, _, _ in pairs)
    capped = complete_sum(read for read, _, _, _ in pairs)
    # An initial dispatch has no preceding input. Actual hits there still
    # count. Other cache entries and resubmitted output can also contribute.
    def maximum(size, current):
        if size == 0:
            return 0
        return min(size, current) if None not in (size, current) else None

    possible = complete_sum(maximum(size, current) for _, size, _, current in pairs)
    inputs = complete_sum(r.get("input_tokens") for r in dispatched)
    reads = complete_sum(r.get("cache_read_tokens") for r in dispatched)

    def gap(total, observed, basis_points):
        if not total or observed is None:
            return None
        return max(0, (total * basis_points + 9_999) // 10_000 - observed)

    return dict(previous_input_ceiling=possible / previous if previous and possible is not None else None,
                shorter_input_loss=previous - possible if previous and possible is not None else None,
                remaining_loss=possible - capped if previous and None not in (possible, capped) else None,
                previous_input_gap=gap(previous, capped, PREVIOUS_INPUT_BASIS_POINTS),
                hit_gap=gap(inputs, reads, HIT_BASIS_POINTS),
                reads_needed_beyond_previous_input=gap(inputs, possible, HIT_BASIS_POINTS))


def costs(record, prices):
    i, o, read, write, reason = (record.get(k) for k in
                                 ("input_tokens", "output_tokens", "cache_read_tokens",
                                  "cache_write_tokens", "reasoning_tokens"))
    require(o is None or reason is None or reason <= o, "reasoning is part of output")
    reference = None
    if i is not None:
        require((read or 0) + (write or 0) <= i, "overlapping cache counts")
    if None not in (i, o, read, write):
        reference = ((i - read - write) * prices["input"] + read * prices["read"]
                     + write * prices["write"] + o * prices["output"])
    return {"actual": record.get("cost_nanocredits"), "tokens": complete_sum([i, o]), "reference": reference}


def completion_latency(rows, tail=False):
    times = [row["elapsed_ms"] for row in rows if row["quality"]["verified"]]
    if not times or not all(times) or (tail and len(times) < 20):
        return None
    return sorted(times)[math.ceil(.95 * len(times)) - 1] if tail else statistics.median(times)


def charge_totals(items):
    return {key: complete_sum(item[key] for item in items) for key in ("actual", "tokens", "reference")}


def route_outcomes(rows):
    """Group the whole Task by scheduled route, pricing each attempt on its own route."""
    charges, first = [], []
    for row in rows:
        for record in row["records"]:
            if pre_dispatch(record):
                continue
            route = record.get("route", row["job"]["route"])
            price = costs(record, row["routes"][route]["prices"])
            charges.append(price)
            if (record["run_id"] == row["root"] and record["purpose"] == "main"
                    and record["observation"] == "first"):
                first.append(price)
    totals = charge_totals(charges)
    verified = sum(row["quality"]["verified"] for row in rows)
    return dict(scheduled=len(rows), verified=verified, attempts=len(charges), charges=totals,
                per_verified={k: v / verified if verified and v is not None else None for k, v in totals.items()},
                first_main=dict(attempts=len(first), charges=charge_totals(first)),
                median_ms=completion_latency(rows), p95_ms=completion_latency(rows, True),
                provider_ms=complete_sum(row["provider_ms"] for row in rows))


def primary_routes(rows):
    by_route = defaultdict(list)
    for row in rows:
        by_route[row["job"]["route"]].append(row)
    results = {}
    for route, tasks in by_route.items():
        workloads = defaultdict(list)
        for task in tasks:
            workloads[task["case"]["workload"]].append(task)
        results[route] = dict(route_outcomes(tasks),
                              by_workload={k: route_outcomes(group) for k, group in workloads.items()})
    return results


def cache_breakdown(billed, *, pool_roles=False):
    """Group only after validating previous-input links against the full ledger.

    A cause identifies a recorded rewrite. Other causes do not prove the
    absence of image eviction. A route alone cannot identify a Reader.
    """
    groups = defaultdict(list)
    for record, row in billed:
        workload = row["case"]["workload"]
        agent = row["runs"][record["run_id"]] if record["run_id"] is not None else None
        route = record.get("route", row["job"]["route"])
        role = row["ocr_roles"].get(agent, "unknown") if workload == "ocr" else None
        if pool_roles:
            if workload == "ocr":
                groups[row["case"]["size"], route, role].append((record, row))
        else:
            cause = settled_cache_evidence(record).get("cause") or "unknown"
            groups[workload, route, role, record["purpose"], agent, cause].append((record, row))

    fields = ("size", "route", "role") if pool_roles else (
        "workload", "route", "role", "purpose", "agent", "cause")
    result = []
    for key in sorted(groups, key=lambda key: tuple(value or "" for value in key)):
        records = [record for record, _ in groups[key]]
        charges = [costs(record, row["route"]["prices"]) for record, row in groups[key]]
        missing = Counter()
        for record in records:
            evidence = settled_cache_evidence(record)
            if evidence.get("eligible_tokens") is None:
                missing["denominator" if evidence else "diagnostic"] += 1
            elif evidence["eligible_tokens"] and evidence.get("reused_tokens") is None:
                missing["attribution"] += 1
        result.append(dict(zip(fields, key), attempts=len(records), metrics=prefix_metrics(records),
                           missing_eligibility=missing, reuse_limits=reuse_limits(records),
                           charges=charge_totals(charges)))
    return result


def summarize(rows):
    entries = [(r, dict(row, route=row["routes"][r.get("route", row["job"]["route"])]))
               for row in rows for r in row["records"]]
    billed = [(r, row) for r, row in entries if not pre_dispatch(r)]
    owned = [(r, row) for r, row in entries if r["run_id"] is not None]
    supported = [(r, row) for r, row in entries if row["route"]["mode"] != "unsupported"]
    unsupported = [(r, row) for r, row in entries if row["route"]["mode"] == "unsupported"]
    routes = rows[0]["routes"]

    def model_key(route):
        return route["model_id"] + "@" + route["model_version"]

    workloads = metric_groups(supported, lambda e: e[1]["case"]["workload"], WORKLOADS)
    all_routes = metric_groups(entries, lambda e: e[0].get("route", e[1]["job"]["route"]), routes)
    models = metric_groups(supported, lambda e: model_key(e[0]),
                           (model_key(r) for r in routes.values() if r["mode"] != "unsupported"))
    supported_records = [r for r, _ in supported]
    pooled = prefix_metrics(supported_records)
    limits = dict(supported=reuse_limits(supported_records),
                  by_supported_model=metric_groups(supported, lambda e: model_key(e[0]), models, reuse_limits))
    effective = prefix_metrics([r for r, _ in entries])
    targets = {}
    for metric in ("hit", "previous_input", "reuse", "preservation"):
        # Provider rates apply to the supported mix and every supported model.
        # The Harness contract applies to every route, even without caching.
        groups = [effective, *all_routes.values()] if metric == "preservation" else [pooled, *models.values()]
        decisions = {group[metric]["verdict"] for group in groups}
        targets[metric] = "miss" if "miss" in decisions else "pass" if decisions == {"pass"} else "insufficient"
    rates = [workloads.get(k, {}).get("hit", {}).get("rate") for k in WORKLOADS]
    diagnostics = [settled_cache_evidence(r) for r, _ in billed]
    totals = [costs(r, row["route"]["prices"]) for r, row in billed]
    charges = charge_totals(totals)
    storage = complete_sum(row["storage_bytes"] for row in rows)
    return dict(scheduled=len(rows), operational_pairs=sum(row["case"]["size"] == "books37" for row in rows),
                completed=sum(row["quality"]["completed"] for row in rows),
                delivered=sum(row["quality"]["retrieved"] for row in rows),
                verified=sum(row["quality"]["verified"] for row in rows),
                attempts=len(entries), pre_dispatch=len(entries) - len(billed),
                diagnostics=sum(bool(d) for d in diagnostics),
                no_dispatch=sum(not any(not pre_dispatch(r) for r in row["records"]) for row in rows),
                supported=pooled, effective=effective, targets=targets, reuse_limits=limits,
                unsupported=prefix_metrics([r for r, _ in unsupported]), by_workload=workloads,
                by_route=all_routes, by_supported_model=models, by_primary_route=primary_routes(rows),
                by_model=metric_groups(entries, lambda e: model_key(e[0]), map(model_key, routes.values())),
                cache_breakdown=cache_breakdown(billed),
                ocr_by_role=cache_breakdown(billed, pool_roles=True),
                by_purpose=metric_groups(entries, lambda e: e[0]["purpose"]),
                by_agent=metric_groups(owned, lambda e: e[1]["runs"][e[0]["run_id"]]),
                by_run=metric_groups(owned, lambda e: e[0]["run_id"]),
                by_observation=metric_groups(billed, lambda e: e[0]["observation"]),
                by_cause=metric_groups(billed, lambda e: settled_cache_evidence(e[0]).get("cause", "unknown")),
                unweighted_hit=statistics.fmean(rates) if None not in rates else None,
                observed_cross_run_tokens=sum(r["cross_run_tokens"] for r, _ in billed
                                              if r["observation"] == "cross_run"),
                causes=Counter(d.get("cause", "unknown") for d in diagnostics),
                lost_tokens={c: complete_sum(d.get("lost_tokens") for d in diagnostics if d.get("cause") == c)
                             for c in ("head_rebase", "compaction", "image_compaction")},
                uncertainty_output_tokens=complete_sum(0 if d.get("cause") == "initial"
                                                       else d.get("uncertain_output_tokens") for d in diagnostics),
                tokens={k: dict(known=sum(r.get(k) or 0 for r, _ in billed),
                                unknown=sum(r.get(k) is None for r, _ in billed))
                        for k in ("input_tokens", "cache_read_tokens", "cache_write_tokens",
                                  "output_tokens", "reasoning_tokens")},
                bytes_per_thousand_attempts=storage * 1000 / len(entries) if entries and storage is not None else None,
                charges=charges)


def comparison(control, candidate, limit=100, higher=False):
    verdict = "insufficient"
    if control is not None and candidate is not None:
        accepts = candidate * 100 >= control * limit if higher else candidate * 100 <= control * limit
        verdict = "pass" if accepts else "miss"
    # Round only the displayed quotient, never the acceptance comparison.
    return dict(control=float(control) if isinstance(control, Fraction) else control,
                candidate=float(candidate) if isinstance(candidate, Fraction) else candidate,
                verdict=verdict)


def performance(arms, concurrency):
    def throughput(arm):
        # Campaign wall time cannot be recovered by summing concurrent durations.
        events = Counter()
        for row in arms[arm]:
            interval = row.get("active_interval_ms")
            if interval is None:
                return None
            left, right = interval
            require(integer(left) and integer(right, left + 1), "invalid active interval")
            if right - left != row["elapsed_ms"]:
                return None
            events[left] += 1
            events[right] -= 1
        active = previous = elapsed = 0
        for instant, change in sorted(events.items()):
            if active:
                elapsed += instant - previous
            active += change
            if active > concurrency:
                return None
            previous = instant
        successes = sum(r["quality"]["verified"] for r in arms[arm])
        return Fraction(successes * 1000, elapsed) if elapsed and successes else None

    rows = arms["candidate"]
    return dict(median_ms=comparison(*(completion_latency(arms[arm]) for arm in ARMS), 105),
                p95_ms=comparison(*(completion_latency(arms[arm], True) for arm in ARMS), 110),
                throughput=comparison(*(throughput(arm) for arm in ARMS), 95, higher=True),
                provider_ms={arm: complete_sum(r["provider_ms"] for r in arms[arm]) for arm in ARMS},
                shadow=comparison(complete_sum(r["local_us"] or None for r in rows),
                                  complete_sum(r["shadow_us"] or None for r in rows), 103))


def paired_bound(rows, metric, seed, confirmation):
    """Equal-weight independent units. Resample pairs, preserving strata and all within-unit dependence."""
    clusters = defaultdict(lambda: defaultdict(lambda: [0, 0]))
    for row in rows:
        case, q = row["case"], row["quality"]
        if case["size"] == "books37" or metric == "cer" and case["workload"] != "ocr":
            continue
        numerator, total = {"cer": (q.get("edits"), q.get("characters")),
                            "success": (q["verified"], 1),
                            "fidelity": (q["correct"], q["checks"])}[metric]
        if numerator is None:
            return dict(verdict="insufficient", bound_pp=None)
        pair = clusters[(case["stratum"], case["unit"])][row["job"]["arm"]]
        pair[0] += numerator
        pair[1] += total
    strata = defaultdict(list)
    for (stratum, _), arms in clusters.items():
        scores = {arm: Fraction(100 * n, d) for arm, (n, d) in arms.items()}
        strata[stratum].append(scores["candidate"] - scores["control"])
    diffs = [d for group in strata.values() for d in group]
    count = len(diffs)
    result = dict(units=count, delta_pp=float(statistics.mean(diffs)) if diffs else None,
                  stdev_pp=statistics.stdev(diffs) if count > 1 else None, bound_pp=None, verdict="insufficient")
    if not confirmation or count < MIN_CLUSTERS or any(len(group) < 2 for group in strata.values()):
        return result
    if not any(min(group) < max(group) for group in strata.values()):
        # A degenerate resample provides no variance estimate. For the two
        # bounded scores use a distribution-free lower bound instead.
        if metric == "cer":
            return result
        bound = result["delta_pp"] - 200 * math.sqrt(math.log(20) / (2 * count))
    else:
        rng = random.Random(seed)
        # Floating-point subtraction can turn identical losses into a
        # nondegenerate sample and certify an exact five-point regression.
        # Scale once and resample integer totals without rounding any bound.
        scale = math.lcm(*(d.denominator for d in diffs))
        groups = [[d.numerator * (scale // d.denominator) for d in group] for group in strata.values()]
        samples = sorted(sum(sum(rng.choices(group, k=len(group))) for group in groups)
                         for _ in range(BOOTSTRAPS))
        index = BOOTSTRAPS * 95 // 100 if metric == "cer" else BOOTSTRAPS // 20 - 1
        bound = Fraction(samples[index], count * scale)
    passed = {"success": bound > -5, "cer": bound <= Fraction(1, 5), "fidelity": bound >= -1}[metric]
    return dict(result, bound_pp=float(bound), verdict="pass" if passed else "miss")


def quality(rows, arms, plan):
    evidence = {m: paired_bound(rows, m, plan["seed"], plan["stage"] == "confirmation")
                for m in ("success", "cer", "fidelity")}
    verdicts = {s["verdict"] for s in evidence.values()}
    counts = {}
    for arm in ARMS:
        values = [row["quality"] for row in arms[arm]]
        critical = Counter({name: sum(q["critical"][name] for q in values) for name in CRITICAL})
        critical["missing_page"] = sum(q["critical"]["missing_page"] or q.get("pages_verified") is False
                                       for q in values)
        counts[arm] = dict(critical=critical, failures=sum(not q["verified"] for q in values),
                           errors=sum(q["checks"] - q["correct"] for q in values),
                           checks=sum(q["checks"] for q in values),
                           edits=complete_sum(q["edits"] for q in values if "edits" in q),
                           characters=sum(q.get("characters", 0) for q in values))
    if any(sum(counts[arm]["critical"].values()) for arm in ARMS) or "miss" in verdicts:
        verdict = "miss"
    else:
        verdict = "pass" if verdicts == {"pass"} else "insufficient"
    return dict(verdict=verdict, counts=counts, **evidence)


def score(frozen, rows, fingerprint):
    plan = frozen["plan"]
    rows = list(validate_rows(frozen, rows, fingerprint))
    arms = {arm: [row for row in rows if row["job"]["arm"] == arm] for arm in ARMS}
    reports = {arm: summarize(values) for arm, values in arms.items()}
    cost = {}
    for name in ("actual", "tokens", "reference"):
        per_completion = []
        for report in reports.values():
            value = report["charges"][name]
            n = report["verified"]
            per_completion.append(Fraction(value, n) if n and value is not None else None)
        cost[name] = comparison(*per_completion)
        if name == "actual":
            cost["savings_goal"] = comparison(per_completion[0] or None, per_completion[1], 70)
    charges = [r.get("cost_nanocredits") for row in rows for r in row["records"] if not pre_dispatch(r)]
    known = sum(c for c in charges if c is not None)
    unknown = charges.count(None)
    limit = plan["budget_nanocredits"]
    budget = dict(limit_nanocredits=limit, known_nanocredits=known, unknown=unknown,
                  verdict="miss" if known > limit else "insufficient" if unknown else "pass")
    return dict(protocol=PROTOCOL, stage=plan["stage"], design=design(plan), fingerprint=fingerprint,
                units=sorted({t["unit"] for t in plan["tasks"].values()}),
                inputs=sorted({t["input_sha256"] for t in plan["tasks"].values()}),
                arms=reports, budget=budget, cost=cost, quality=quality(rows, arms, plan),
                performance=performance(arms, plan["concurrency"]))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    register = commands.add_parser("freeze")
    register.add_argument("plan", type=Path)
    register.add_argument("manifest", type=Path)
    register.add_argument("--pilot", type=Path)
    report = commands.add_parser("score")
    report.add_argument("manifest", type=Path)
    report.add_argument("results", type=Path)
    report.add_argument("--fingerprint", required=True)
    cer = commands.add_parser("ocr")
    cer.add_argument("reference", type=Path)
    cer.add_argument("delivered", type=Path)
    args = parser.parse_args(argv)

    def load(path):
        return json.loads(path.read_text(encoding="utf-8"))

    if args.command == "freeze":
        manifest = freeze(load(args.plan), load(args.pilot) if args.pilot else None)
        with args.manifest.open("x", encoding="utf-8") as output:
            json.dump(manifest, output, indent=2, sort_keys=True)
        print(digest(manifest))
        return
    if args.command == "score":
        result = score(load(args.manifest), load(args.results), args.fingerprint)
    else:
        result = ocr(load(args.reference), load(args.delivered))
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
