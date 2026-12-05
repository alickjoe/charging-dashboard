"""Provider-aware construction of OpenAI-style chat/completions requests.

``openai_compatible`` configs keep the exact legacy behaviour
(``{api_base}/chat/completions`` + static Bearer key, params untouched).
``genaihub`` configs get an Entra ID token, gateway routing and parameter
rewrites (docs/specs/genaihub-integration.md §4.3).
"""

from __future__ import annotations

import logging
import re

import httpx

from app.services.genaihub import token_manager
from app.services.genaihub.environments import get_env, tls_verify

logger = logging.getLogger(__name__)

GENAIHUB = "genaihub"

# Verified 2026-12-05 on QA: gaih-gpt-6* only accept the default temperature.
_NO_TEMPERATURE = re.compile(r"^gaih-gpt-6", re.I)
# Models that rejected ``temperature`` at runtime (learned from 400 responses).
_learned_no_temperature: set[str] = set()


def is_genaihub(cfg: dict) -> bool:
    return (cfg.get("provider") or "openai_compatible") == GENAIHUB


def client_verify(cfg: dict) -> bool:
    """TLS verification: GenAI Hub carries a corporate token, so verify by default."""
    return tls_verify() if is_genaihub(cfg) else False


def genaihub_chat_url(cfg: dict) -> str:
    base = get_env(cfg["genaihub_env"]).base_url
    model = cfg.get("model") or ""
    prefix = "/openai/v1" if model.lower().startswith("gaih-") else "/onprem/v1"
    return f"{base}{prefix}/chat/completions"


def _rewrite_genaihub_body(model: str, body: dict) -> dict:
    body = dict(body)
    if "max_tokens" in body:
        value = body.pop("max_tokens")
        body.setdefault("max_completion_tokens", value)
    if _NO_TEMPERATURE.search(model) or model in _learned_no_temperature:
        body.pop("temperature", None)
    return body


async def build_chat_request(cfg: dict, body: dict) -> tuple[str, dict, dict]:
    """Return ``(url, headers, json_body)`` for a decrypted llm_config row."""
    headers = {"Content-Type": "application/json"}
    if not is_genaihub(cfg):
        headers["Authorization"] = f"Bearer {cfg['api_key']}"
        return f"{cfg['api_base'].rstrip('/')}/chat/completions", headers, body
    token = await token_manager.get_token(cfg)
    headers["Authorization"] = f"Bearer {token}"
    return genaihub_chat_url(cfg), headers, _rewrite_genaihub_body(cfg.get("model") or "", body)


def _learn_from_400(model: str, text: str) -> bool:
    lower = text.lower()
    if "temperature" in lower and ("unsupported" in lower or "not support" in lower):
        if model not in _learned_no_temperature:
            _learned_no_temperature.add(model)
            logger.info("genaihub: model %s rejects temperature; dropping it", model)
            return True
    return False


async def send_chat(client: httpx.AsyncClient, cfg: dict, body: dict,
                    *, stream: bool = False) -> httpx.Response:
    """POST a chat request. With ``stream=True`` the caller must ``aclose()`` it.

    GenAI Hub only: a 401 drops the cached access token and retries once; a
    400 about an unsupported ``temperature`` retries once without it.
    """
    retried_auth = retried_param = False
    while True:
        url, headers, payload = await build_chat_request(cfg, body)
        request = client.build_request("POST", url, headers=headers, json=payload)
        resp = await client.send(request, stream=stream)
        if not is_genaihub(cfg):
            return resp
        if resp.status_code == 401 and not retried_auth:
            retried_auth = True
            await resp.aclose()
            token_manager.invalidate(cfg)
            continue
        if resp.status_code == 400 and not retried_param:
            text = (await resp.aread()).decode("utf-8", "replace")
            if _learn_from_400(cfg.get("model") or "", text):
                retried_param = True
                await resp.aclose()
                continue
        return resp


def error_detail(cfg: dict, resp: httpx.Response) -> str:
    """Human-readable error for a non-200 response (body must be read)."""
    try:
        data = resp.json()
        err = data.get("error", data) if isinstance(data, dict) else data
        detail = err.get("message") if isinstance(err, dict) else str(err)
    except Exception:  # noqa: BLE001
        detail = resp.text
    detail = (detail or "").strip()[:500]
    if not is_genaihub(cfg):
        return detail
    lower = detail.lower()
    if resp.status_code == 400 and "is not supported" in lower and "model" in lower:
        return f"模型名不在 GenAI Hub 部署中（应使用 gaih-* 部署名）：{detail}"
    if "function tools" in lower or ("tools" in lower and "not supported" in lower):
        return f"该模型在 chat/completions 上不支持工具调用，无法用于 AI 查询，请换用其他模型：{detail}"
    if resp.status_code == 410:
        return f"该模型已下线：{detail}"
    if resp.status_code == 401:
        return f"GenAI Hub token 无效（已自动刷新重试仍失败），请在 AI 配置页重新登录：{detail}"
    return detail
