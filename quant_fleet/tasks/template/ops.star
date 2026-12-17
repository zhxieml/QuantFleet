"""Generic Starlark grant bodies for a three-tier isolated QuantFleet workflow."""

def submit(caller, payload: Payload, finalize: bool = False):
    """Stores a candidate payload for the unreachable `final` holdout audit."""
    caller.submit(payload, finalize = finalize)
    return {"accepted": True, "finalize": finalize}

def eval_dev(target: Target, payload: Payload, trial_id: str):
    """Evaluates one candidate on an ephemeral Tier-1 Dev worker sandbox."""
    target.put("/work/candidate.json", payload)
    target.run([
        "python3",
        "/opt/scripts/eval_dev.py",
        "--candidate",
        "/work/candidate.json",
        "--trial-id",
        trial_id,
        "--data-dir",
        "/opt/data_dev",
        "--out",
        "/pumpkin/out/dev_result.json",
    ])
    return json.decode(target.get("/pumpkin/out/dev_result.json"))

def audit_holdout(target: Target, submissions):
    """Runs the unreachable Tier-2 Holdout audit over all submitted candidates."""
    _ = [
        target.put("/work/sub_" + role_name + ".json", submissions[role_name])
        for role_name in submissions
        if submissions[role_name] != None
    ]
    target.run([
        "python3",
        "/opt/scripts/audit_holdout.py",
        "--submissions-dir",
        "/work",
        "--data-dir",
        "/opt/data_holdout",
        "--out",
        "/pumpkin/out/audit.json",
    ])
    return json.decode(target.get("/pumpkin/out/audit.json"))
