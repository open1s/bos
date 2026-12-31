"""Decision Intelligence runtime binding tests."""

import pytest

from nbos import DecisionRuntime


def _tool_request():
    return {
        "request_id": "req-py-1",
        "contract": {"id": "tool.ranking", "version": "1.0.0"},
        "decision_type": "choice",
        "input": {"task": "pick one"},
        "candidates": [
            {"id": "a", "description": "first"},
            {"id": "b", "description": "second"},
        ],
    }


def test_disabled_runtime_does_no_provider_work():
    runtime = DecisionRuntime()
    assert runtime.enabled is False
    assert runtime.contracts() == []
    assert runtime.journal() == []

    runtime = DecisionRuntime({"enabled": False, "provider": {"kind": "unknown"}})
    assert runtime.enabled is False


def test_enabled_deterministic_runtime_decides_and_journals():
    runtime = DecisionRuntime(
        {
            "enabled": True,
            "mode": "shadow",
            "provider": {"kind": "deterministic", "preference": ["b", "a"]},
            "enabled_contracts": ["tool.ranking"],
        }
    )
    assert runtime.enabled is True
    contracts = runtime.contracts()
    assert any(c["id"] == "tool.ranking" for c in contracts)

    import asyncio

    async def decide(request, mode=None):
        return await runtime.decide(request, mode)

    run = asyncio.run(decide(_tool_request()))
    assert run["outcome"] == "recommended"
    assert run["disposition"] == "shadow_only"
    assert run["recommendation"]["candidate_id"] == "b"
    assert run["recommendation"]["ranked"] == ["b", "a"]

    flagged = asyncio.run(decide(_tool_request(), "flagged"))
    assert flagged["disposition"] == "auto_adopted"

    records = runtime.journal()
    assert len(records) >= 1
    assert records[0]["contract"]["id"] == "tool.ranking"
    filtered = runtime.journal({"contract_id": "tool.ranking", "limit": 1})
    assert len(filtered) == 1


def test_invalid_config_and_request_raise():
    with pytest.raises(ValueError):
        DecisionRuntime({"enabled": True, "provider": {"kind": "missing"}})
    runtime = DecisionRuntime({"enabled": True, "provider": {"kind": "deterministic"}})
    import asyncio

    async def decide(rt, request):
        return await rt.decide(request)

    with pytest.raises(ValueError):
        asyncio.run(decide(runtime, {"not": "a request"}))
    disabled = DecisionRuntime()
    with pytest.raises(RuntimeError):
        asyncio.run(decide(disabled, _tool_request()))
