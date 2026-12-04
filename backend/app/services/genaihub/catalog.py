"""GenAI Hub model catalog (``GET /modelcatalog/deployments``)."""

from __future__ import annotations

import re
import time

import httpx

from .environments import get_env, tls_verify

CACHE_TTL_S = 300

# Not usable through /chat/completions or known to be retired (410).
_EXCLUDE_NAME = re.compile(
    r"(embedding|realtime|transcribe|audio|image|ocr|rerank|document|decision|codex)", re.I)
_DEPRECATED = {"gaih-o3", "gaih-o4-mini", "gaih-codex-mini", "gaih-o1", "gaih-o3-mini"}
# Verified 2026-12-05: these reject function tools (and temperature != 1) on
# /chat/completions, so they cannot drive the SQL agent.
_NO_TOOLS = re.compile(r"^gaih-gpt-6", re.I)

_cache: dict[str, tuple[float, list[dict]]] = {}


def _truthy(value) -> bool:
    return str(value).lower() == "true"


def filter_deployments(raw: list[dict]) -> list[dict]:
    models: list[dict] = []
    for item in raw if isinstance(raw, list) else []:
        name = str(item.get("name") or "")
        props = item.get("properties") or {}
        caps = props.get("capabilities") or {}
        kind = str(item.get("type") or "")
        if not name or kind == "ai-foundry-anthropic" or name.lower().startswith("gaih-claude"):
            continue
        if not _truthy(caps.get("chatCompletion")):
            continue
        if props.get("provisioningState") not in (None, "Succeeded"):
            continue
        if name in _DEPRECATED or _EXCLUDE_NAME.search(name):
            continue
        max_out = caps.get("maxOutputToken")
        models.append({
            "name": name,
            "onprem": kind == "external",
            "supports_tools": not _NO_TOOLS.search(name),
            "max_output_tokens": int(max_out) if str(max_out or "").isdigit() else None,
        })
    models.sort(key=lambda m: (m["onprem"], not m["supports_tools"], m["name"]))
    return models


async def list_models(env_key: str, access_token: str, use_cache: bool = True) -> list[dict]:
    hit = _cache.get(env_key)
    if use_cache and hit and time.time() - hit[0] < CACHE_TTL_S:
        return hit[1]
    env = get_env(env_key)
    async with httpx.AsyncClient(timeout=30, verify=tls_verify()) as client:
        resp = await client.get(
            f"{env.base_url}/modelcatalog/deployments",
            headers={"Authorization": f"Bearer {access_token}"},
        )
    resp.raise_for_status()
    models = filter_deployments(resp.json())
    _cache[env_key] = (time.time(), models)
    return models


def supports_tools(model: str) -> bool:
    return not _NO_TOOLS.search(model or "")


def validate_model_name(model: str) -> str | None:
    """Return an error message for names that can never work, else None."""
    if (model or "").strip().lower().startswith("gaih-claude"):
        return "本期 GenAI Hub 只支持 OpenAI 兼容模型，Claude（gaih-claude-*）暂不支持"
    return None
