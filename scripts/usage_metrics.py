"""Prompt cache measures over exported Usage Records (ADR 0203).

The offline scorers share these rules: one row for each attempt, no zero for an
unknown count, and a bound only with proof from the adapter.
"""

HIT_BASIS_POINTS = 9_500
PREVIOUS_INPUT_BASIS_POINTS = 9_999


def settled_attempts(records):
    """Use one durable usage row per attempt, keeping distinct retry IDs."""
    if records is None:
        return None
    unique = {}
    for index, record in enumerate(records):
        key = record.get("attempt_id") or index
        previous = unique.get(key)
        if previous is not None and previous != record:
            # A dispatched row can be followed by exactly one terminal state.
            # An unknown left by lease takeover cannot accept a late response.
            if (previous.get("outcome") != "dispatched" or record.get("outcome") == "dispatched"
                    or any(previous.get(k) != record.get(k) for k in
                           ("run_id", "purpose", "model_id", "model_version", "model_call_id",
                            "upstream_model", "requested_route"))):
                raise ValueError("conflicting inference attempt settlement")
        unique[key] = record
    return list(unique.values())


def pre_dispatch(record):
    """The witness can fill an absent rejection class but cannot overrule the ledger."""
    rejection = record.get("rejection_class")
    witness = (record.get("cache_diagnostic") or {}).get("pre_dispatch_rejection") is True
    return (record.get("outcome") == "rejected"
            and (rejection == "not_dispatched" or rejection is None and witness)
            and record.get("input_tokens") is None and record.get("cache_read_tokens") is None)


def settled_cache_evidence(record):
    """Reconcile late counts as in Evidence.with_usage without changing the exported witness."""
    evidence = record.get("cache_diagnostic") or {}
    if evidence.get("pre_dispatch_rejection") is True and not pre_dispatch(record):
        return {}
    read, size = record.get("cache_read_tokens"), record.get("input_tokens")
    if ((evidence.get("reused_tokens") or 0) > (read or 0)
            or read is not None and size is not None and read > size):
        evidence = dict(evidence, reused_tokens=None, eligible_tokens=None, eligible_upper_bound=None)
        if evidence.get("cause") == "provider_miss":
            evidence["cause"] = "unknown"
        return evidence
    if not evidence or read is None:
        return evidence
    eligible = evidence.get("eligible_tokens")
    intact = (evidence.get("cause") == "new_input" and not evidence.get("violation")
              and evidence.get("required_bytes") is not None
              and evidence.get("preserved_bytes") == evidence["required_bytes"])
    if read == 0:
        evidence = dict(evidence, reused_tokens=0)
    elif intact and size is not None and eligible is not None:
        if evidence.get("identical_input") is True and eligible == size:
            evidence = dict(evidence, reused_tokens=read)
        elif read == size and eligible <= size:
            evidence = dict(evidence, reused_tokens=eligible)
    reused = evidence.get("reused_tokens")
    if intact and evidence["required_bytes"] > 0 and reused is not None and eligible is not None and reused < eligible:
        evidence = dict(evidence, cause="provider_miss")
    return evidence


def validate_previous_inputs(records):
    """Cross-check the previous-input proxy against an entire dispatch-ordered inventory."""
    seen, latest = {}, {}
    for record in records:
        if pre_dispatch(record):
            continue
        run, purpose = record["run_id"], record["purpose"]
        call = record.get("model_call_id") if run is None else None
        chain = (run, purpose, call)
        diagnostic = settled_cache_evidence(record)
        # Several independent contracts can share Auxiliary within a Run.
        # Only the server witness distinguishes their individual roles.
        single = purpose != "auxiliary" or run is None and bool(call)
        if single and diagnostic.get("cause") == "initial" and chain in latest:
            raise ValueError("initial request hides a previous input")
        size = diagnostic.get("previous_input_tokens")
        if size is not None:
            link = diagnostic.get("previous")
            prior = seen.get(link) if isinstance(link, str) else None
            if (type(size) is not int or size < 0 or prior is None or diagnostic.get("cause") == "initial"
                    or type(prior.get("input_tokens")) is not int or prior["input_tokens"] != size
                    or prior["run_id"] != run or prior["purpose"] != purpose
                    or run is None and (not call or prior.get("model_call_id") != call)
                    or single and latest.get(chain) != link):
                raise ValueError("inconsistent previous input witness")
        seen[record["attempt_id"]] = record
        latest[chain] = record["attempt_id"]


def previous_input_pair(record, evidence):
    """Observed reads against the whole previous input. No token-range attribution."""
    prior = evidence.get("previous_input_tokens")
    if prior is not None and (type(prior) is not int or prior < 0):
        raise ValueError("invalid previous input count")
    if evidence.get("cause") == "initial" and evidence.get("previous") is None and prior is None:
        return 0, 0, None, None
    read = record.get("cache_read_tokens")
    size = record.get("input_tokens")
    if (not evidence.get("previous") or evidence.get("cause") == "initial"
            or (read is not None and size is not None and read > size)):
        return None, None, None, None
    # Surplus reads can include a resubmitted response or a different
    # cache entry. They cannot pay for a shortfall on another pair.
    return min(read, prior) if None not in (read, prior) else None, prior, None, size


def prefix_metrics(records):
    """ADR 0203. Bounds require proof from the adapter, never an estimate."""
    observations = []
    for record in records or ():
        if pre_dispatch(record):
            continue
        observations.append((record, settled_cache_evidence(record)))

    def ratio(pairs, basis_points):
        numerator = denominator = allowance = unknown = unread = optional = 0
        bounded = True
        for read, size, limit, read_cap in pairs:
            for count in (read, size, limit, read_cap):
                if count is not None and (type(count) is not int or count < 0):
                    raise ValueError("invalid cache evidence count")
            if limit is not None and any(value is not None and value > limit for value in (read, size)):
                raise ValueError("cache count exceeds its proven upper bound")
            if size is not None and read is not None:
                if read > size:
                    raise ValueError("cache evidence exceeds its denominator")
                numerator += read
                denominator += size
            elif size != 0:
                unknown += 1
                upper = size if size is not None else limit
                if upper is None:
                    bounded = False
                else:
                    allowance += upper
                    if read_cap is not None:
                        # Total reads constrain attribution, but only a known
                        # denominator forces the unread portion to be present.
                        difference = max(0, upper - read_cap)
                        unread += difference
                        if size is None:
                            optional += difference
        total = denominator + allowance
        best_reads = numerator + allowance - unread
        best_total = total - optional
        lower = numerator / total if bounded and total else None
        upper = best_reads / best_total if bounded and best_total else None
        verdict = "insufficient"
        if lower is not None and denominator and numerator * 10_000 >= basis_points * total:
            verdict = "pass"
        elif (bounded and best_total and best_reads * 10_000 < basis_points * best_total
              or basis_points == 10_000 and numerator < denominator):
            verdict = "miss"
        return {"numerator": numerator, "denominator": denominator, "unknown": unknown,
                "rate": numerator / denominator if denominator and not unknown else None,
                "lower_bound": lower, "upper_bound": upper, "verdict": verdict}

    preservation = ratio(((d.get("preserved_bytes"), d.get("required_bytes"), None, None)
                          for _, d in observations), 10_000)
    if any(d.get("violation") is True for _, d in observations):
        preservation["verdict"] = "miss"
    return {
        "hit": ratio(((r.get("cache_read_tokens"), r.get("input_tokens"), d.get("input_upper_bound"), None)
                      for r, d in observations), HIT_BASIS_POINTS),
        "previous_input": ratio((previous_input_pair(r, d) for r, d in observations), PREVIOUS_INPUT_BASIS_POINTS),
        "reuse": ratio(((d.get("reused_tokens"), d.get("eligible_tokens"), d.get("eligible_upper_bound"),
                         r.get("cache_read_tokens")) for r, d in observations), 9_900),
        "preservation": preservation,
    }
